//! The playground's functions, run on the machine that builds them. What
//! differs in a browser (one thread, the page's clock) is tested there:
//! `tests/wasm.mjs`.

use std::time::Duration;

use silt::testing::SystemClock;
use silt_playground::{PageClock, STEP_BUDGET, TOKEN_KINDS, check, complete, format, run, tokens};

fn run_it(source: &str) -> silt_playground::Run {
    run(source, SystemClock, STEP_BUDGET)
}

/// A runaway recursion ends with the playground's frame budget, not
/// silt's own.
#[test]
fn a_runaway_recursion_ends_at_the_playgrounds_frame_budget() {
    let ran = run_it(
        "deep fn deep(n: Int) -> Int {\n  1 + deep(n + 1)\n}\nfn main() {\n  println(deep(0))\n}\n",
    );
    assert!(!ran.ok);
    assert!(
        ran.error.starts_with(
            "error[runtime]: stack overflow: call frames take more than 32 MiB; this task holds 32 MiB"
        ),
        "{}",
        ran.error
    );
}

#[test]
fn a_program_runs_and_its_output_is_collected() {
    let ran = run_it("import list\nfn main() {\n  list.each(1..3) { n -> println(n) }\n}\n");
    assert_eq!(ran.output, "1\n2\n3\n");
    assert_eq!(
        (ran.diagnostics.as_str(), ran.error.as_str(), ran.ok),
        ("", "", true)
    );
}

/// The url module is pure computation: the playground has it.
#[test]
fn the_url_module_runs_in_the_playground() {
    let ran = run_it(
        "import url\nfn main() {\n  match url.parse(\"HTTPS://ann:pw@H:443/a/../b\") {\n    \
         Ok(u) -> println(\"{u} {url.to_string(u)}\")\n    Err(e) -> println(e)\n  }\n}\n",
    );
    assert_eq!(ran.output, "https://***@h/b https://ann:pw@h/b\n");
    assert!(ran.ok, "{}{}", ran.diagnostics, ran.error);
}

#[test]
fn a_static_error_is_reported_as_silt_run_reports_it_and_nothing_runs() {
    let ran = run_it("fn main() {\n  println(\"before\")\n  list.length([1])\n}\n");
    assert!(!ran.ok);
    assert_eq!(ran.output, "");
    assert!(
        ran.diagnostics
            .starts_with("error[type]: module 'list' is not imported\n --> main.silt:3:3"),
        "{}",
        ran.diagnostics
    );
    assert!(
        ran.diagnostics.contains("help: add `import list`"),
        "{}",
        ran.diagnostics
    );
}

/// The diagnostics come in the order `silt run` prints them: by line, the
/// errors of a line before its warnings. FAIL on the base: in the order
/// of finding (the undefined names first, the warnings last).
#[test]
fn the_diagnostics_come_in_source_order_as_silt_run_prints_them() {
    let ran = run_it(
        "import list\n\nfn main() {\n  let unused = 1\n  println(yy)\n  let w = true / 1\n  \
         println(zz)\n}\n",
    );
    let places: Vec<&str> = (ran.diagnostics.lines())
        .filter_map(|line| line.strip_prefix(" --> main.silt:"))
        .collect();
    assert_eq!(
        places,
        ["1:1", "4:7", "5:11", "6:11", "6:7", "7:11"],
        "{}",
        ran.diagnostics
    );
    let order: Vec<u32> =
        (check("import list\n\nfn main() {\n  let unused = 1\n  println(yy)\n}\n").iter())
            .map(|problem| problem.from)
            .collect();
    assert!(order.windows(2).all(|pair| pair[0] <= pair[1]), "{order:?}");
}

#[test]
fn a_runtime_error_keeps_what_was_printed_before_it() {
    let ran =
        run_it("fn main() {\n  println(\"before\")\n  let zero = 0\n  println(1 / zero)\n}\n");
    assert!(!ran.ok);
    assert_eq!(ran.output, "before\n");
    assert!(ran.error.starts_with("error[runtime]: "), "{}", ran.error);
    assert!(ran.error.contains(" --> main.silt:4:"), "{}", ran.error);
}

#[test]
fn a_main_that_returns_err_has_failed() {
    let ran = run_it("fn main() {\n  Err(\"no\")\n}\n");
    assert!(!ran.ok);
    // The program's message to its user, as `silt run` writes it: one
    // line, no place of silt's.
    assert_eq!(ran.error, "error: no");
}

#[test]
fn a_display_impl_of_mains_err_that_fails_is_noted() {
    let ran = run_it(
        "type E { a: Int }\n\
         trait Display for E {\n  fn display(self) -> String { panic(\"display panics\") }\n}\n\
         fn main() -> Result((), E) {\n  Err(E { a: 1 })\n}\n",
    );
    assert!(!ran.ok);
    // The structure, and the note of the impl that failed, as `silt
    // run` writes them.
    assert_eq!(
        ran.error,
        "error: E { a: 1 }\nnote: the Display impl of E failed: panic: display panics \
         (main.silt:3:32)"
    );
    // An impl that works is shown as it was.
    let ran = run_it(
        "type E { a: Int }\n\
         trait Display for E {\n  fn display(self) -> String { \"E number {self.a}\" }\n}\n\
         fn main() -> Result((), E) {\n  Err(E { a: 1 })\n}\n",
    );
    assert_eq!(ran.error, "error: E number 1");
}

#[test]
fn a_program_without_main_is_an_error_of_run_and_not_of_check() {
    let source = "fn helper() -> Int {\n  1\n}\n\nlet one = helper()\n";
    let ran = run_it(source);
    assert!(!ran.ok);
    assert!(ran.diagnostics.contains("main"), "{}", ran.diagnostics);
    assert_eq!(check(source), vec![]);
}

#[test]
fn check_takes_the_program_as_silt_check_does_where_a_test_function_is_no_test() {
    // `silt check` and `silt run` take this program; only `silt test`
    // asks a test function to take no parameters.
    let source = "fn test_adds(x: Int) {\n  println(x)\n}\n\nfn main() {\n  test_adds(1)\n}\n";
    assert_eq!(check(source), vec![]);
    assert!(run_it(source).ok);
}

#[test]
fn a_program_that_loops_for_ever_is_ended_by_the_step_budget() {
    let ran = run(
        "fn spin(n) {\n  spin(n + 1)\n}\nfn main() {\n  println(\"start\")\n  spin(0)\n}\n",
        SystemClock,
        50_000,
    );
    assert!(!ran.ok);
    assert_eq!(ran.output, "start\n");
    assert!(
        ran.error.contains("the step budget is used up"),
        "{}",
        ran.error
    );
    assert!(
        ran.error
            .contains("the playground ends a program after 50000 steps"),
        "{}",
        ran.error
    );
}

/// `process.exit` ends the run with its code: 0 is a program that
/// ended well, another code one that failed, also when a task calls it.
#[test]
fn process_exit_ends_the_run_with_its_code() {
    let ran = run_it("import process\nfn main() {\n  print(\"before\")\n  process.exit(0)\n}\n");
    assert_eq!(
        (ran.output.as_str(), ran.error.as_str(), ran.ok),
        ("before", "", true)
    );
    let ran = run_it(
        "import process\nimport task\nfn main() {\n  task.join([{ -> process.exit(3) }])\n}\n",
    );
    assert_eq!(
        (ran.output.as_str(), ran.error.as_str(), ran.ok),
        ("", "the program exited with code 3", false)
    );
}

#[test]
fn a_task_that_fails_is_the_failure_of_its_call() {
    let ran = run_it(
        "import task\nfn main() {\n  println(\"main runs\")\n  task.join([{ -> panic(\"in the task\") }])\n  println(\"not reached\")\n}\n",
    );
    assert!(!ran.ok, "{ran:?}");
    assert_eq!(ran.output, "main runs\n", "{ran:?}");
    assert!(ran.error.contains("panic: in the task"), "{ran:?}");
}

/// A fixed time of day: 2026-10-05T12:00:00Z.
fn noon() -> f64 {
    1_791_201_600_000.0
}

#[test]
fn a_sleep_moves_the_page_clock_on_instead_of_waiting() {
    let source = r#"
import time
import result
fn main() {
  time.sleep(time.minutes(90))
  println(time.now() |> time.to_datetime(0) |> time.format("%H:%M") |> result.unwrap_or(""))
}
"#;
    let started = std::time::Instant::now();
    let ran = run(source, PageClock::new(noon), STEP_BUDGET);
    assert_eq!(ran.output, "13:30\n", "{ran:?}");
    assert!(started.elapsed() < Duration::from_secs(60));
}

#[test]
fn check_gives_offsets_in_utf16_code_units() {
    // `é` is two bytes and one unit; `😀` is four bytes and two units.
    let source = "-- é😀\nfn main() {\n  nowhere\n}\n";
    let problems = check(source);
    assert_eq!(problems.len(), 1, "{problems:?}");
    let utf16: Vec<u16> = source.encode_utf16().collect();
    let name: Vec<u16> = "nowhere".encode_utf16().collect();
    let from = utf16.windows(name.len()).position(|w| w == name).unwrap() as u32;
    assert_eq!((problems[0].from, problems[0].to), (from, from + 7));
    assert_eq!(problems[0].severity, "error");
    assert!(problems[0].message.contains("nowhere"), "{problems:?}");
}

#[test]
fn check_puts_the_help_under_the_message() {
    let problems = check("fn main() {\n  list.length([1])\n}\n");
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(
        problems[0].message,
        "module 'list' is not imported\nhelp: add `import list` at the top of the file"
    );
}

#[test]
fn format_formats_and_reports_what_is_no_program() {
    assert_eq!(
        format("fn main(){println( 1 )}\n").as_deref(),
        Ok("fn main() {\n  println(1)\n}\n")
    );
    let refused = format("fn main( {\n").unwrap_err();
    assert!(refused.starts_with("error[parse]: "), "{refused}");
    assert!(refused.contains(" --> main.silt:1:"), "{refused}");
}

#[test]
fn complete_offers_keywords_builtins_and_what_the_text_declares() {
    let source = "type Shape {\n  Circle(Int),\n  Square(Int),\n}\nlet limit = 3\nfn area(s) {\n  s\n}\nfn main() {\n  are\n}\n";
    let items = complete(source);
    let kind_of = |label: &str| {
        items
            .iter()
            .find(|item| item.label == label)
            .map(|item| item.kind)
    };
    assert_eq!(kind_of("match"), Some("keyword"));
    assert_eq!(kind_of("true"), Some("keyword"));
    assert_eq!(kind_of("println"), Some("function"));
    assert_eq!(kind_of("Ok"), Some("constructor"));
    assert_eq!(kind_of("list"), Some("module"));
    assert_eq!(kind_of("list.map"), Some("function"));
    assert_eq!(kind_of("math.pi"), Some("constant"));
    assert_eq!(kind_of("channel.Message"), Some("constructor"));
    assert_eq!(kind_of("Shape"), Some("type"));
    assert_eq!(kind_of("Circle"), Some("constructor"));
    assert_eq!(kind_of("limit"), Some("variable"));
    assert_eq!(kind_of("area"), Some("function"));
    // This build has no network: what it cannot run it does not offer.
    assert_eq!(kind_of("http.get"), None);
    assert_eq!(kind_of("tcp"), None);
}

/// Bare, what a program can write without an import: the prelude's
/// types and traits too, and no module's variant, which needs its
/// module (`time.Monday`). FAILS on the base: `Monday` and `Get`
/// offered bare, no `Int`, `Option` or `Display`.
#[test]
fn complete_offers_bare_what_the_prelude_holds() {
    let items = complete("fn main() {\n  1\n}\n");
    let kind_of = |label: &str| {
        items
            .iter()
            .find(|item| item.label == label)
            .map(|item| item.kind)
    };
    for (label, kind) in [
        ("Int", "type"),
        ("Option", "type"),
        ("Display", "type"),
        ("Some", "constructor"),
        ("println", "function"),
    ] {
        assert_eq!(kind_of(label), Some(kind), "{label}");
    }
    for bare in ["Monday", "Get", "Message"] {
        assert_eq!(kind_of(bare), None, "{bare}");
    }
    assert_eq!(kind_of("time.Monday"), Some("constructor"));
    // Each name once.
    let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(labels.iter().filter(|l| **l == "println").count(), 1);
}

/// What the text sees is offered as the REPL offers it: an item it
/// imports, an enum's variant under its type, each name a destructuring
/// `let` binds.
#[test]
fn complete_offers_what_the_text_imports_and_binds() {
    let source = "import list.{ fold }\ntype Shape {\n  Circle(Int),\n}\nlet (lo, hi) = (1, 2)\nfn main() {\n  fo\n}\n";
    let items = complete(source);
    let kind_of = |label: &str| {
        items
            .iter()
            .find(|item| item.label == label)
            .map(|item| item.kind)
    };
    assert_eq!(kind_of("fold"), Some("function"));
    assert_eq!(kind_of("Shape.Circle"), Some("constructor"));
    assert_eq!(kind_of("lo"), Some("variable"));
    assert_eq!(kind_of("hi"), Some("variable"));
    // A builtin constant reached through an import is a constant, as
    // the catalogue's `math.pi` is.
    let items = complete("import math.{ pi }\nimport math as mm\nfn main() {\n  pi\n}\n");
    let kind_of = |label: &str| {
        items
            .iter()
            .find(|item| item.label == label)
            .map(|item| item.kind)
    };
    assert_eq!(kind_of("math.pi"), Some("constant"));
    assert_eq!(kind_of("pi"), Some("constant"));
    assert_eq!(kind_of("mm.pi"), Some("constant"));
    assert_eq!(kind_of("mm.sqrt"), Some("function"));
    // Each name once.
    let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(labels.iter().filter(|l| **l == "main").count(), 1);
}

#[test]
fn tokens_are_the_lexers_with_utf16_offsets() {
    let source =
        "-- é😀\nlet s = \"a{1}b\" {- c -}\nfn f(x: Int) { x |> g }\nlet r = Ok(println(Shape))\n";
    let utf16: Vec<u16> = source.encode_utf16().collect();
    let flat = tokens(source);
    assert_eq!(flat.len() % 3, 0);
    let got: Vec<(String, &str)> = flat
        .chunks(3)
        .map(|t| {
            let text = String::from_utf16(&utf16[t[0] as usize..t[1] as usize]).unwrap();
            (text, TOKEN_KINDS[t[2] as usize])
        })
        .collect();
    let want = [
        ("-- é😀", "comment"),
        ("let", "keyword"),
        ("=", "punctuation"),
        ("\"a{", "string"),
        ("1", "number"),
        ("}b\"", "string"),
        ("{- c -}", "comment"),
        ("fn", "keyword"),
        ("f", "function"),
        ("(", "punctuation"),
        (":", "punctuation"),
        ("Int", "type"),
        (")", "punctuation"),
        ("{", "punctuation"),
        ("|>", "operator"),
        ("}", "punctuation"),
        ("let", "keyword"),
        ("=", "punctuation"),
        ("Ok", "constructor"),
        ("(", "punctuation"),
        ("println", "builtin"),
        ("(", "punctuation"),
        ("Shape", "type"),
        (")", "punctuation"),
        (")", "punctuation"),
    ];
    let got: Vec<(&str, &str)> = got
        .iter()
        .map(|(text, kind)| (text.as_str(), *kind))
        .collect();
    assert_eq!(got, want);
}

/// The playground's manifest names serde_json's features itself: without
/// `float_roundtrip` `json.parse` reads a neighbour of some floats.
#[test]
fn json_parse_reads_the_float_nearest_to_the_text() {
    let ran = run_it(
        "import json\nfn main() {\n  println(json.parse(\"1887.9235451973186\", Float))\n  println(json.parse(\"-3.2551760159481355e-13\", json.Value))\n}\n",
    );
    assert_eq!(
        ran.output,
        "Ok(1887.9235451973186)\nOk(Float(-0.00000000000032551760159481355))\n",
        "{ran:?}"
    );
}

#[test]
fn a_text_with_errors_has_tokens_too() {
    let flat = tokens("let x = \"open\nfn § main");
    assert!(
        flat.chunks(3)
            .any(|t| TOKEN_KINDS[t[2] as usize] == "keyword")
    );
}

/// A run keeps at most `OUTPUT_LIMIT` bytes of output: a `println` past
/// them is a runtime error, and what was printed before stays.
#[test]
fn the_output_stops_at_its_limit_with_a_runtime_error() {
    let ran = run_it(
        "import list\nfn main() {\n  list.each(1..200_000) { n -> println(\"line {n} of many\") }\n}\n",
    );
    assert!(!ran.ok);
    assert!(ran.output.len() <= silt_playground::OUTPUT_LIMIT);
    assert!(ran.output.starts_with("line 1 of many\nline 2 of many\n"));
    assert!(
        ran.error.contains(
            "cannot write to stdout: the playground shows at most 1000000 bytes of output"
        ),
        "{}",
        ran.error
    );
    // (What goes to stderr past it is dropped: the program runs on.)
    let ran = run_it(
        "import io\nimport list\nfn main() {\n  list.each(1..200_000) { n -> io.eprintln(\"line {n} of many\") }\n  println(\"done\")\n}\n",
    );
    assert!(!ran.ok, "{ran:?}");
    assert!(
        ran.error.contains("cannot write to stdout"),
        "{}",
        ran.error
    );
}
