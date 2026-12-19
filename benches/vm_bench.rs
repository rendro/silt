//! Silt VM benchmarks.
//!
//! Run with: cargo bench --bench vm_bench
//!
//! Each benchmark compiles a Silt program once, then runs it `ITERATIONS` times
//! and reports the average. This measures VM execution, not compilation.

use silt::session::Program;
use std::time::{Duration, Instant};

const ITERATIONS: u32 = 100;

// ── Helpers ─────────────────────────────────────────────────────────

fn compile(source: &str) -> Program {
    silt::testing::compile_str(source).expect("compile error")
}

fn run_once(program: &Program) {
    silt::testing::vm::Vm::new(silt::HostIo::process())
        .run_program(program)
        .expect("runtime error")
}

fn bench(name: &str, source: &str) -> Duration {
    let script = compile(source);

    // Warmup
    for _ in 0..3 {
        run_once(&script);
    }

    let start = Instant::now();
    for _ in 0..ITERATIONS {
        run_once(&script);
    }
    let elapsed = start.elapsed();
    let per_iter = elapsed / ITERATIONS;

    println!("{name:40} {per_iter:>10.2?}  ({ITERATIONS} iterations)");
    per_iter
}

/// As [`bench`], with the processor time of the process (user and
/// system, every thread) per run beside the wall time.
fn bench_cpu(name: &str, source: &str) {
    const RUNS: u32 = 20;
    let script = compile(source);
    run_once(&script);
    let (start, cpu) = (Instant::now(), cpu_time());
    for _ in 0..RUNS {
        run_once(&script);
    }
    let wall = start.elapsed() / RUNS;
    match (cpu, cpu_time()) {
        (Some(before), Some(after)) => {
            let cpu = (after - before) / RUNS;
            println!("{name:40} {wall:>10.2?}  cpu {cpu:>10.2?}  ({RUNS} iterations)");
        }
        _ => println!("{name:40} {wall:>10.2?}  ({RUNS} iterations)"),
    }
}

/// The processor time the process has used, user and system.
#[cfg(unix)]
fn cpu_time() -> Option<Duration> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage writes the whole struct when it returns 0.
    let usage = unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
            return None;
        }
        usage.assume_init()
    };
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    Some(time(usage.ru_utime) + time(usage.ru_stime))
}

#[cfg(not(unix))]
fn cpu_time() -> Option<Duration> {
    None
}

/// The program of benches/collections.silt that `kind` names, run on
/// `n` elements.
fn collections_program(kind: &str, n: usize) -> String {
    file_program(include_str!("collections.silt"), kind, n)
}

/// The program of benches/counting.silt that counts to `n` by the
/// function `kind`.
fn counting_program(kind: &str, n: usize) -> String {
    file_program(include_str!("counting.silt"), kind, n)
}

/// The functions of `source`, a file of benches/ whose `main` runs the
/// one its arguments name, and a `main` that runs `kind` on `n`.
fn file_program(source: &str, kind: &str, n: usize) -> String {
    let body = source
        .split("\nfn main()")
        .next()
        .expect("the file has a main");
    format!("{body}\nfn main() {{\n  let _ = {kind}({n})\n}}\n")
}

fn bench_compile(name: &str, source: &str) -> Duration {
    // Warmup
    for _ in 0..3 {
        compile(source);
    }

    let start = Instant::now();
    for _ in 0..ITERATIONS {
        compile(source);
    }
    let elapsed = start.elapsed();
    let per_iter = elapsed / ITERATIONS;

    println!("{name:40} {per_iter:>10.2?}  ({ITERATIONS} iterations)");
    per_iter
}

// ── Main ────────────────────────────────────────────────────────────

fn main() {
    println!();
    println!("═══════════════════════════════════════════════════════════════");
    println!("  Silt VM Benchmarks");
    println!("═══════════════════════════════════════════════════════════════");
    println!();

    // ── Compilation ─────────────────────────────────────────────────
    println!("── Compilation ────────────────────────────────────────────────");

    bench_compile(
        "compile: hello world",
        r#"
fn main() { println("hello") }
    "#,
    );

    bench_compile("compile: 100-line program", &generate_large_program(100));

    println!();

    // ── Recursion & TCO ─────────────────────────────────────────────
    println!("── Recursion & TCO ────────────────────────────────────────────");

    bench(
        "tco: countdown 1M",
        r#"
fn countdown(n) {
  match n {
    0 -> 0
    _ -> countdown(n - 1)
  }
}
fn main() { let _ = countdown(1000000) }
    "#,
    );

    bench(
        "tco: sum 100K",
        r#"
fn sum(n, acc) {
  match n {
    0 -> acc
    _ -> sum(n - 1, acc + n)
  }
}
fn main() { let _ = sum(100000, 0) }
    "#,
    );

    bench(
        "recursion: fibonacci(25)",
        r#"
deep fn fib(n) {
  match n {
    0 -> 0
    1 -> 1
    _ -> fib(n - 1) + fib(n - 2)
  }
}
fn main() { let _ = fib(25) }
    "#,
    );

    // A function that gives a variant, matched at once: the variant is
    // made where its constructor is, not called (`run::constructed`).
    bench(
        "calls: returns Ok(VI(n)) 200K",
        r#"
type V {
  VI(Int),
  VN,
}
fn give(n: Int) -> Result(V, String) {
  Ok(VI(n))
}
fn walk(n: Int, acc: Int) -> Int {
  match n {
    0 -> acc
    _ -> match give(n) {
      Ok(VI(k)) -> walk(n - 1, acc + k)
      _ -> acc
    }
  }
}
fn main() { let _ = walk(200000, 0) }
    "#,
    );

    println!();

    // ── Collections ─────────────────────────────────────────────────
    println!("── Collections ────────────────────────────────────────────────");

    bench(
        "list: map 10K",
        r#"
import list
fn main() {
  let _ = 1..10001
  |> list.map { x -> x * 2 }
  |> list.length
}
    "#,
    );

    bench(
        "list: filter 10K",
        r#"
import list
fn main() {
  let _ = 1..10001
  |> list.filter { x -> x % 2 == 0 }
  |> list.length
}
    "#,
    );

    bench(
        "list: fold 10K",
        r#"
import list
fn main() {
  let _ = 1..10001
  |> list.fold(0) { acc, x -> acc + x }
}
    "#,
    );

    bench(
        "list: map+filter+fold 10K",
        r#"
import list
fn main() {
  let _ = 1..10001
  |> list.map { x -> x * 2 }
  |> list.filter { x -> x % 3 == 0 }
  |> list.fold(0) { acc, x -> acc + x }
}
    "#,
    );

    bench(
        "list: sort_by 5K",
        r#"
import list
fn main() {
  let xs = list.reverse(1..5001)
  let _ = list.sort_by(xs, { x -> x })
  |> list.length
}
    "#,
    );

    bench(
        "list: flatten nested",
        r#"
import list
fn main() {
  let xs = list.map(1..101) { i -> list.map(1..101) { j -> i * 100 + j } }
  let _ = list.flatten(xs) |> list.length
}
    "#,
    );

    println!();

    // ── String operations ───────────────────────────────────────────
    println!("── Strings ────────────────────────────────────────────────────");

    bench(
        "string: split+join 1K",
        r#"
import string
import list
fn main() {
  let s = string.join(list.map(1..1001) { n -> "{n}" }, ",")
  let _ = string.split(s, ",") |> list.length
}
    "#,
    );

    bench(
        "string: interpolation 10K",
        r#"
import list
fn main() {
  let _ = list.map(1..10001) { n ->
    "item-{n}"
  } |> list.length
}
    "#,
    );

    // ── Regex operations ────────────────────────────────────────────
    println!("── Regex ──────────────────────────────────────────────────────");

    bench(
        "regex: is_match 1K (compiled once)",
        r#"
import regex
import list
fn main() -> Result((), regex.RegexError) {
  let digits = regex.compile("\\d+")?
  let _ = list.fold(1..1001, 0) { acc, n ->
    match regex.is_match("{n}", digits) {
      true -> acc + 1
      false -> acc
    }
  }
  Ok(())
}
    "#,
    );

    bench(
        "regex: find_all 1K",
        r#"
import regex
import list
fn main() -> Result((), regex.RegexError) {
  let digits = regex.compile("[0-9]+")?
  let _ = list.map(1..1001) { n ->
    regex.find_all("abc{n}def{n}ghi", digits) |> list.length
  } |> list.fold(0) { acc, x -> acc + x }
  Ok(())
}
    "#,
    );

    bench(
        "regex: replace 1K",
        r#"
import regex
import list
fn main() -> Result((), regex.RegexError) {
  let vowel = regex.compile("[aeiou]")?
  let _ = list.map(1..1001) { n ->
    regex.replace("hello world {n}", vowel, "_")
  } |> list.length
  Ok(())
}
    "#,
    );

    println!();

    // ── Pattern matching ────────────────────────────────────────────
    println!("── Pattern matching ───────────────────────────────────────────");

    bench(
        "match: simple 100K",
        r#"
import list
fn classify(n) {
  match n % 4 {
    0 -> "a"
    1 -> "b"
    2 -> "c"
    _ -> "d"
  }
}
fn main() {
  let _ = list.map(1..100001) { n -> classify(n) } |> list.length
}
    "#,
    );

    bench(
        "match: nested ADT 50K",
        r#"
import list
type Expr { Num(Int), Add(Expr, Expr) }
fn eval(e) {
  match e {
    Num(n) -> n
    Add(a, b) -> eval(a) + eval(b)
  }
}
fn main() {
  let _ = list.map(1..50001) { n ->
    eval(Add(Num(n), Add(Num(1), Num(2))))
  } |> list.fold(0) { acc, x -> acc + x }
}
    "#,
    );

    bench(
        "match: or-pattern 100K",
        r#"
import list
fn is_vowel(s) {
  match s {
    "a" | "e" | "i" | "o" | "u" -> true
    _ -> false
  }
}
fn main() {
  let _ = list.map(1..100001) { n ->
    match n % 5 {
      0 -> is_vowel("a")
      1 -> is_vowel("b")
      2 -> is_vowel("e")
      3 -> is_vowel("x")
      _ -> is_vowel("i")
    }
  } |> list.length
}
    "#,
    );

    println!();

    // ── Closures & higher-order ─────────────────────────────────────
    println!("── Closures & higher-order ─────────────────────────────────────");

    bench(
        "closure: capture + call 100K",
        r#"
import list
fn make_adder(n) {
  { x -> x + n }
}
fn main() {
  let add5 = make_adder(5)
  let _ = list.map(1..100001) { n -> add5(n) }
  |> list.fold(0) { acc, x -> acc + x }
}
    "#,
    );

    bench(
        "closure: nested composition",
        r#"
import list
fn compose(f, g) {
  { x -> f(g(x)) }
}
fn main() {
  let double = { x -> x * 2 }
  let inc = { x -> x + 1 }
  let double_then_inc = compose(inc, double)
  let _ = list.map(1..50001) { n -> double_then_inc(n) }
  |> list.fold(0) { acc, x -> acc + x }
}
    "#,
    );

    println!();

    // ── Maps & sets ─────────────────────────────────────────────────
    println!("── Maps & sets ────────────────────────────────────────────────");

    bench(
        "map: build+lookup 1K",
        r#"
import list
import map
fn main() {
  let m = list.fold(1..1001, #{}) { acc, n ->
    map.set(acc, "{n}", n)
  }
  let _ = list.fold(1..1001, 0) { acc, n ->
    match map.get(m, "{n}") {
      Some(v) -> acc + v
      None -> acc
    }
  }
}
    "#,
    );

    println!();

    // ── Collections built by updates ────────────────────────────────
    // Each 2K row builds a collection of 2,000 elements one update at a
    // time, the old version still held: what a fold or a self call does.
    // The 200K rows hold it nowhere else.
    // The read rows walk 10,000 elements. benches/collections.silt
    // runs the same programs at any size, one process per run.
    println!("── Collections built by updates ───────────────────────────────");

    for (name, kind, n) in [
        ("collections: prepend 2K", "prepend", 2_000),
        ("collections: list.append 2K", "append", 2_000),
        ("collections: list.set 2K", "listset", 2_000),
        ("collections: map.set 2K", "mapset", 2_000),
        // (A list nothing else holds grows in place at either end: the
        // three take about as long.)
        ("collections: prepend 200K", "prepend", 200_000),
        ("collections: list.prepend 200K", "lprepend", 200_000),
        ("collections: list.append 200K", "append", 200_000),
        ("collections: set.insert 2K", "setins", 2_000),
        ("collections: walk by rest 10K", "walk", 10_000),
        ("collections: list.get 10K", "getall", 10_000),
        ("collections: map.get 10K", "mapget", 10_000),
        ("collections: map.each 10K", "mapeach", 10_000),
        ("collections: map.filter 10K", "mapfilter", 10_000),
    ] {
        bench(name, &collections_program(kind, n));
    }

    println!();

    // ── Counting ────────────────────────────────────────────────────
    // Each row counts to 1,000,000 by one way of counting.
    // benches/counting.silt runs the same programs to any count, one
    // process per run.
    println!("── Counting ───────────────────────────────────────────────────");

    for (name, kind) in [
        ("counting: self tail call 1M", "by_self_call"),
        ("counting: capturing closure 1M", "by_closure"),
        ("counting: mutual tail calls 1M", "by_mutual_calls"),
        ("counting: list.fold over a range 1M", "by_fold"),
        ("counting: fold, function with a bound 1M", "by_fold_bound"),
        ("counting: list.each over a range 1M", "by_each"),
        ("counting: fold_until over a range 1M", "by_fold_until"),
    ] {
        bench(name, &counting_program(kind, 1_000_000));
    }

    println!();

    // ── Concurrency ─────────────────────────────────────────────────
    println!("── Concurrency ────────────────────────────────────────────────");

    // Concurrency benchmarks use fewer iterations due to thread overhead
    {
        let source = r#"
import channel
import task
import list
fn main() {
  let ch = channel.new(10000)
  -- Pre-fill the channel, then read back (avoids cross-thread blocking)
  list.each(1..10000) { n -> channel.send(ch, n) }
  channel.close(ch)
  let take = { acc ->
    match channel.receive(ch) {
      Some(n) -> take(acc + n)
      None -> acc
    }
  }
  let _ = take(0)
}
        "#;
        bench("channel: send/receive 10K", source);
    }

    {
        let source = r#"
import task
import list
fn main() {
  let _ = task.map(1..11, 10) { n -> n * n }
  |> list.fold(0) { acc, x -> acc + x }
}
        "#;
        bench("task: map of 10", source);
    }

    {
        // Pre-fill channels, then select — no cross-thread blocking
        let source = r#"
import channel
import list
fn main() {
  let ch1 = channel.new(1000)
  let ch2 = channel.new(1000)
  list.each(1..501) { n -> channel.send(ch1, n) }
  list.each(1..501) { n -> channel.send(ch2, n * 10) }
  channel.close(ch1)
  channel.close(ch2)

  let take = { acc, done ->
    match done {
      2 -> acc
      _ -> {
        let result = channel.select([channel.Recv(ch1), channel.Recv(ch2)])
        match result {
          channel.Received(_, Some(n)) -> take(acc + n, done)
          channel.Received(_, None) -> take(acc, done + 1)
          _ -> acc
        }
      }
    }
  }
  let _ = take(0, 0)
}
        "#;
        bench("channel.select: 2ch x 500 msg", source);
    }

    // A stream source and the fold that reads it are two tasks that
    // hand values over: the rows give the processor time with the
    // wall time, which a wait that spins instead of sleeping shows. The
    // list row is the same work in one task.
    for kind in ["stream", "list"] {
        let source = r#"
import list
import stream
import string
fn work(i: Int) -> Int {
  string.split("a b c d e f g h {i}", " ") |> list.map { w -> string.length(string.to_upper(w)) } |> list.sum
}
fn main() {
  let _ = match "KIND" {
    "stream" -> stream.from_range(1, 20000) |> stream.fold(0) { acc, i -> acc + work(i) }
    _ -> list.fold(1..20000, 0) { acc, i -> acc + work(i) }
  }
}
        "#
        .replace("KIND", kind);
        bench_cpu(&format!("{kind}: fold of 20K, cpu"), &source);
    }

    println!();

    // ── Traits ──────────────────────────────────────────────────────
    println!("── Traits ─────────────────────────────────────────────────────");

    const SCORE: &str = r#"
trait Score { fn score(self) -> Int }
type P { n: Int }
trait Score for P { fn score(self) -> Int { self.n } }
type Bx(a) { Bx(a) }
trait Score for Bx(a) where a: Score {
  fn score(self) -> Int { match self { Bx(x) -> Score.score(x) + 1 } }
}
"#;

    bench(
        "trait: bounded call 200K",
        &format!(
            r#"{SCORE}
fn total(x: a, n: Int, acc: Int) -> Int where a: Score {{
  match n {{
    0 -> acc
    _ -> total(x, n - 1, acc + Score.score(x))
  }}
}}
fn main() {{ let _ = total(P {{ n: 1 }}, 200000, 0) }}
"#
        ),
    );

    bench(
        "trait: call on a known type 200K",
        &format!(
            r#"{SCORE}
fn total(n: Int, acc: Int) -> Int {{
  match n {{
    0 -> acc
    _ -> total(n - 1, acc + Score.score(P {{ n: 1 }}))
  }}
}}
fn main() {{ let _ = total(200000, 0) }}
"#
        ),
    );

    bench(
        "trait: polymorphic recursion 1K x 20",
        &format!(
            r#"{SCORE}
import list
fn nest(x: a, n: Int) -> Int where a: Score {{
  match n {{
    0 -> Score.score(x)
    _ -> nest(Bx(x), n - 1)
  }}
}}
fn main() {{ let _ = list.fold(1..20, 0) {{ acc, _ -> acc + nest(P {{ n: 1 }}, 1000) }} }}
"#
        ),
    );

    bench(
        "trait: bounded fn as a value 50K",
        &format!(
            r#"{SCORE}
import list
fn twice(x: a) -> Int where a: Score {{ Score.score(x) * 2 }}
fn main() {{
  let ps = list.map(1..50000) {{ n -> P {{ n: n }} }}
  let _ = list.length(list.map(ps, twice))
}}
"#
        ),
    );

    println!();

    // ── Arithmetic ──────────────────────────────────────────────────
    println!("── Arithmetic ─────────────────────────────────────────────────");

    bench(
        "int: arithmetic 1M ops",
        r#"
fn compute(n, acc) {
  match n {
    0 -> acc
    _ -> compute(n - 1, acc + n * n - n / 2)
  }
}
fn main() { let _ = compute(1000000, 0) }
    "#,
    );

    bench(
        "float: arithmetic 100K ops",
        r#"
import float
fn compute(n, acc) {
  match n == 0 {
    true -> acc
    false -> compute(n - 1, acc + 1.5 * 2.3 + 0.7)
  }
}
fn main() { let _ = compute(100000, 0.0) }
    "#,
    );

    println!();
    println!("═══════════════════════════════════════════════════════════════");
    println!("  Done.");
    println!("═══════════════════════════════════════════════════════════════");
}

// ── Helpers ─────────────────────────────────────────────────────────

fn generate_large_program(num_fns: usize) -> String {
    let mut s = String::new();
    for i in 0..num_fns {
        s.push_str(&format!("fn f{i}(x) {{ x + {i} }}\n"));
    }
    s.push_str("fn main() { let _ = f0(1) }\n");
    s
}
