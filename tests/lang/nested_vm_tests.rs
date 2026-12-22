//! A host function that runs a silt program in a `Vm` of its own, on the
//! thread that called it: each of the two programs is counted, waits and
//! deadlocks for itself.

use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use silt::session::{Builtins, Config, Entry, HostModule, LockPolicy, ProjectSetup, Session};
use silt::testing::{ValueInside, run_with_host};
use silt::{Buffer, HostIo, Value, Vm};

/// A host module whose `eval` runs a program that may call `eval` too,
/// `depth` levels deep.
fn nest(depth: usize) -> HostModule {
    HostModule::new("nest").fn1("fn eval(src: String) -> String", move |src: String| {
        eval(&src, depth - 1).unwrap_or_else(|error| error)
    })
}

/// What the program `src` prints, or its error.
fn eval(src: &str, depth: usize) -> Result<String, String> {
    let mut session = Session::new(Config {
        project: ProjectSetup::None,
        lock: LockPolicy::ReadOnly,
        host: vec![nest(depth)],
        builtins: Builtins::All,
    });
    let file = session.set_overlay(Path::new("inner.silt"), src.to_string());
    let program = (session.compile(file, Entry::Main))
        .map_err(|errors| errors.iter().map(|d| session.render(d)).collect::<String>())?;
    let out = Buffer::new();
    let mut vm = Vm::new(HostIo::buffer(&out));
    let result = vm.run_program(&program).map_err(|e| e.message);
    vm.stop_tasks();
    result.map(|()| out.contents())
}

/// The value that `source` gives, within a minute.
fn run(source: &str, depth: usize) -> Result<Value, String> {
    let source = source.to_string();
    let (done, ended) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(run_with_host(&[("main.silt", &source)], vec![nest(depth)]));
    });
    (ended.recv_timeout(Duration::from_secs(60))).expect("the programs end")
}

/// Programs that need the scheduler, with what each prints or fails with.
/// (No quote and no backslash: they are written into the text of others.)
const INNER: &[(&str, &str)] = &[
    (
        "import task
fn main() { println(task.map([1, 2, 3], 2) { x -> x * 2 }) }",
        "[2, 4, 6]\n",
    ),
    (
        "import task
import time
fn main() { println(task.map([1, 2], 2) { x -> { time.sleep(time.ms(1))
 x + 1 } }) }",
        "[2, 3]\n",
    ),
    (
        "import channel
import task
fn main() {
  let ch: Channel(Int) = channel.new(0)
  task.background([{ -> channel.send(ch, 7) }]) { -> println(channel.receive(ch)) }
}",
        "Some(7)\n",
    ),
    (
        "import stream
fn main() { println(stream.from_range(1, 4) |> stream.map { x -> x * x } |> stream.collect) }",
        "[1, 4, 9, 16]\n",
    ),
    (
        "import channel
fn main() {
  let ch: Channel(Int) = channel.new(0)
  println(channel.receive(ch))
}",
        "deadlock on main thread: channel receive with no counterparty",
    ),
];

/// `text` as a silt string literal.
fn literal(text: &str) -> String {
    let text = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{}\"", text.replace('{', "\\{").replace('\n', "\\n"))
}

/// The inner program was judged by the count of the outer one: a false
/// deadlock, or a wait without end where nobody could send.
#[test]
fn a_program_in_a_vm_of_a_host_function_runs_as_on_its_own() {
    for (inner, expected) in INNER {
        let inner = literal(inner);
        let source = format!(
            "import host
import nest
import task
fn main() {{
  let of_main = nest.eval({inner})
  let of_pieces = task.map([1, 2, 3], 2) {{ _ -> nest.eval({inner}) }}
  host.give([of_main, ..of_pieces])
}}"
        );
        for _ in 0..3 {
            let expected = Value::list(vec![Value::string(*expected); 4]);
            assert_eq!(run(&source, 1), Ok(expected), "{inner}");
        }
    }
}

/// Two levels deep the same holds.
#[test]
fn a_program_two_levels_deep_runs_as_on_its_own() {
    for (inner, expected) in INNER {
        let middle = format!(
            "import list
import nest
import task
fn main() {{ list.each(task.map([1], 1) {{ _ -> nest.eval({}) }}) {{ text -> print(text) }} }}",
            literal(inner)
        );
        let source = format!(
            "import host
import nest
fn main() {{ host.give(nest.eval({})) }}",
            literal(&middle)
        );
        assert_eq!(run(&source, 2), Ok(Value::string(*expected)), "{inner}");
    }
}

/// After the inner program the thread runs the outer one's code again:
/// its tasks run, and its own deadlock is found.
#[test]
fn the_program_around_it_goes_on() {
    let inner = literal(INNER[0].0);
    let after = |rest: &str| {
        format!(
            "import channel
import host
import nest
import task
fn main() {{
  let _ = nest.eval({inner})
  {rest}
}}"
        )
    };
    for _ in 0..3 {
        assert_eq!(
            run(&after("host.give(task.map([1, 2], 2) { x -> x + 1 })"), 1),
            Ok(Value::list(vec![Value::Int(2), Value::Int(3)]))
        );
        let stuck = "let ch: Channel(Int) = channel.new(0)
  host.give(channel.receive(ch))";
        let error = run(&after(stuck), 1).expect_err("a deadlock");
        assert!(error.contains("deadlock on main thread"), "{error}");
    }
}
