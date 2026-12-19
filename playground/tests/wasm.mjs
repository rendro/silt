// The playground as a page runs it: the wasm module, one thread, the
// page's clock. Run after `wasm-pack build --target web`:
//
//   node tests/wasm.mjs [pkg]
//
// Each program gets a module of its own, as a page gives one to each
// run that follows a trap.

import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const pkg = resolve(process.argv[2] ?? 'pkg');
const glue = pathToFileURL(resolve(pkg, 'silt_playground.js')).href;
const bytes = await readFile(resolve(pkg, 'silt_playground_bg.wasm'));

let loads = 0;
async function load() {
  const mod = await import(`${glue}?${loads++}`);
  await mod.default({ module_or_path: bytes });
  return mod;
}

let failed = 0;
async function test(name, body) {
  try {
    await body(await load());
    console.log(`ok    ${name}`);
  } catch (e) {
    failed++;
    console.log(`FAIL  ${name}\n${String(e.stack ?? e).replace(/^/gm, '      ')}`);
  }
}

/// Run `source`; a trap fails the test with the panic's message.
function run(mod, source) {
  try {
    return JSON.parse(mod.run(source));
  } catch (e) {
    throw new Error(`the run trapped: ${mod.panic_message() || e}`);
  }
}

await test('the version is silt\'s', (mod) => {
  assert.match(mod.version(), /^\d+\.\d+\.\d+$/);
});

await test('a program runs', (mod) => {
  const ran = run(mod, 'import list\nfn main() {\n  1..3 |> list.each { n -> println(n) }\n}\n');
  assert.deepEqual(ran, { diagnostics: '', output: '1\n2\n3\n', error: '', ok: true });
});

await test('tasks run on the thread that waits for them', (mod) => {
  const ran = run(mod, `import channel
import list
import task

fn main() {
  let ch = channel.new(10)
  task.join(
    [
      { -> channel.each(ch) { msg -> println("w1: {msg}") } },
      { -> channel.each(ch) { msg -> println("w2: {msg}") } },
      { ->
        list.each(1..6) { n -> channel.send(ch, n) }
        channel.close(ch)
      },
    ],
  )
}
`);
  assert.equal(ran.ok, true, ran.error);
  const lines = ran.output.trim().split('\n');
  assert.deepEqual(lines.map((line) => line.slice(4)).sort(), ['1', '2', '3', '4', '5', '6']);
});

await test('a sleep outside a task moves the clock on and does not wait', (mod) => {
  const started = Date.now();
  const ran = run(mod, `import time

fn main() {
  let before = time.now()
  time.sleep(time.hours(1))
  println(time.since(before, time.now()))
}
`);
  // The clock moves on by the hour, plus the real time the program took
  // to run, which a Duration now shows to the nanosecond (1h0m0.001s).
  assert.match(ran.output, /^1h(0m0\.\d+s)?\n$/, ran.error);
  assert.ok(Date.now() - started < 30_000);
});

await test('a sleep in a task ends: the clock lets the time pass', (mod) => {
  const ran = run(mod, `import task
import time

fn main() {
  task.join(
    [
      { ->
        time.sleep(time.hours(1))
        println("slept")
      },
    ],
  )
  println("joined")
}
`);
  assert.deepEqual([ran.output, ran.error], ['slept\njoined\n', '']);
});

await test('a wait with a timeout ends at its deadline', (mod) => {
  const ran = run(mod, `import channel
import task
import time

fn main() {
  let ch = channel.new(0)
  println(channel.receive_timeout(ch, time.ms(500)))
  println(task.deadline(time.ms(50)) { -> time.sleep(time.hours(1)) })
  println(task.deadline(time.ms(50)) { -> 7 })
}
`);
  assert.deepEqual(
    [ran.output, ran.error],
    ['Empty\nNone\nSome(7)\n', ''],
  );
});

await test('a helper that still sleeps when the body returns is stopped', (mod) => {
  const ran = run(mod, `import task
import time

fn main() {
  let sleeper = { ->
    time.sleep(time.minutes(5))
    println("late")
  }
  task.background([sleeper]) { -> println("main is done") }
}
`);
  assert.deepEqual([ran.output, ran.error], ['main is done\n', '']);
});

await test('a deadlock is reported', (mod) => {
  const ran = run(mod, 'import channel\nfn main() {\n  let ch = channel.new(0)\n  println(channel.receive(ch))\n}\n');
  assert.equal(ran.ok, false);
  assert.match(ran.error, /^error\[runtime\]: deadlock on main thread: channel receive with no counterparty\n --> main\.silt:4:11/);
});

await test('a program that loops for ever is ended', (mod) => {
  const ran = run(mod, 'fn spin(n) {\n  spin(n + 1)\n}\n\nfn main() {\n  println("start")\n  spin(0)\n}\n');
  assert.equal(ran.ok, false);
  assert.equal(ran.output, 'start\n');
  assert.match(ran.error, /the step budget is used up/);
  assert.match(ran.error, /note: the playground ends a program after \d+ steps/);
});

await test('deep recursion is a runtime error, not a trap', (mod) => {
  const ran = run(mod, `deep fn depth(n) {
  match n {
    0 -> 0
    _ -> 1 + depth(n - 1)
  }
}

fn main() {
  println(depth(100000000))
}
`);
  assert.match(ran.error, /^error\[runtime\]: stack overflow: call frames take more than 32 MiB/);
});

await test('the page gives the time and the randomness', (mod) => {
  const ran = run(mod, `import crypto
import math
import time
import uuid

fn main() {
  println(math.random() < 1.0)
  println(uuid.v4() != uuid.v4())
  println(crypto.random_bytes(16) != crypto.random_bytes(16))
  println(time.today())
}
`);
  const today = new Date().toISOString().slice(0, 10);
  assert.deepEqual([ran.output, ran.error], [`true\ntrue\ntrue\n${today}\n`, '']);
});

await test('what a page cannot do is an Err, not a trap', (mod) => {
  const ran = run(mod, 'import io\nfn main() {\n  println(io.read_file("notes.txt"))\n}\n');
  assert.equal(ran.ok, true, ran.error);
  assert.match(ran.output, /^Err\(/);
});

await test('a task that fails is the failure of its call', (mod) => {
  const ran = run(mod, 'import task\nfn main() {\n  println("main runs")\n  task.join([{ -> panic("in the task") }])\n  println("not reached")\n}\n');
  assert.equal(ran.ok, false);
  assert.equal(ran.output, 'main runs\n');
  assert.match(ran.error, /^error\[runtime\]: panic: in the task/);
});

await test('check, format, complete and tokens answer', (mod) => {
  const source = 'fn main() {\n  nowhere\n}\n';
  const problems = JSON.parse(mod.check(source));
  assert.equal(problems.length, 1);
  assert.deepEqual([problems[0].from, problems[0].to, problems[0].severity], [14, 21, 'error']);

  assert.deepEqual(JSON.parse(mod.format('fn main(){println( 1 )}')), { Ok: 'fn main() {\n  println(1)\n}\n' });
  assert.match(JSON.parse(mod.format('fn main( {')).Err, /^error\[parse\]: /);

  const names = JSON.parse(mod.complete(source));
  assert.ok(names.some((item) => item.label === 'list.map' && item.kind === 'function'));
  assert.ok(names.some((item) => item.label === 'main' && item.kind === 'function'));

  const kinds = JSON.parse(mod.token_kinds());
  const tokens = Array.from(mod.tokens('fn main() { 1 } -- é'));
  const texts = [];
  for (let i = 0; i < tokens.length; i += 3) {
    texts.push(['fn main() { 1 } -- é'.slice(tokens[i], tokens[i + 1]), kinds[tokens[i + 2]]]);
  }
  assert.deepEqual(texts, [
    ['fn', 'keyword'],
    ['main', 'function'],
    ['(', 'punctuation'],
    [')', 'punctuation'],
    ['{', 'punctuation'],
    ['1', 'number'],
    ['}', 'punctuation'],
    ['-- é', 'comment'],
  ]);
});

await test('a string holds at most a million bytes in a page', (mod) => {
  const ran = run(mod, 'import string\nfn main() {\n  println(string.length(string.repeat("ab", 400_000)))\n  println(string.length(string.repeat("ab", 600_000)))\n}\n');
  assert.equal(ran.ok, false);
  assert.equal(ran.output, '800000\n');
  assert.match(ran.error, /string\.repeat: result would exceed maximum string size \(1200000 bytes > 1000000 limit\)/);
});

await test('the output stops at a million bytes with a runtime error', (mod) => {
  const ran = run(mod, 'import list\nfn main() {\n  list.each(1..200_000) { n -> println("line {n} of many") }\n}\n');
  assert.equal(ran.ok, false);
  assert.ok(ran.output.length <= 1_000_000);
  assert.match(ran.error, /cannot write to stdout: the playground shows at most 1000000 bytes of output/);
});

// The stops of streams: one thread runs every task, and the stops that a
// task, a park or a deadline leaves are run on it too (a stop that nobody
// ran held every look at the tasks, and the program waited for ever).
await test('streams left, closed and cut short stop their stages', (mod) => {
  const ran = run(mod, `import channel
import list
import stream
import task
import time

fn main() {
  -- Left by main inside a loop, and by tasks: the call waits for the
  -- stops of the stages its tasks let go of.
  1..20 |> list.each { _ ->
    let never: Channel(Int) = channel.new(0)
    let mine = stream.map(never) { x -> x }
    let _ = channel.try_receive(mine)
    let left: Channel(Int) = channel.new(1)
    let leaver = { ->
      let gone: Channel(Int) = channel.new(0)
      let s = stream.map(gone) { x -> x }
      let _ = channel.try_receive(s)
      channel.send(left, 1)
    }
    task.background([leaver]) { ->
      let _ = channel.receive(left)
    }
  }
  println("left: stopped 20 times")
  -- Closed at once.
  let c = channel.new(3)
  let s = c |> stream.buffered(4) |> stream.map { x -> x }
  let _ = channel.try_receive(s)
  channel.close(s)
  channel.send(c, 1)
  channel.send(c, 2)
  channel.send(c, 3)
  channel.close(c)
  println("closed: the input still holds {stream.length(c)} of 3")
  -- Cut short.
  println(stream.repeat(7) |> stream.take(3) |> stream.collect)
  println(stream.first(stream.repeat(8)))
  -- Held by a task that its deadline ends.
  let r = task.deadline(time.ms(5)) { ->
    let held = stream.repeat(1) |> stream.map { x -> x }
    let never: Channel(Int) = channel.new(0)
    let _ = channel.receive(never)
    held
  }
  match r {
    Some(_) -> println("ran out")
    None -> println("ended: None")
  }
  -- A deadline that ends a function of a task lets go of the stream it
  -- held: the deadline returns when the stage's stop has run.
  let done: Channel(String) = channel.new(1)
  let holder = { ->
    let r = task.deadline(time.ms(5)) { ->
      let never2: Channel(Int) = channel.new(0)
      let held = stream.map(never2) { x -> x }
      let _ = channel.try_receive(held)
      let _ = channel.receive(never2)
      held
    }
    match r {
      Some(_) -> channel.send(done, "ran out")
      None -> channel.send(done, "None")
    }
  }
  task.background([holder]) { ->
    match channel.receive(done) {
      Some(text) -> println(text)
      None -> ()
    }
  }
  -- A failure in a stream main leaves is not reported.
  let a = stream.from_list([1, 2, 3]) |> stream.map { x -> 10 / (x - 2) }
  let _b = stream.buffered(a, 4)
  println("done")
}
`);
  assert.equal(ran.error, '');
  assert.equal(ran.output, 'left: stopped 20 times\nclosed: the input still holds 3 of 3\n[7, 7, 7]\nSome(8)\nended: None\nNone\ndone\n');
  assert.equal(ran.ok, true);
});

await test('a task that takes from a full stream, then waits for what its source does next', (mod) => {
  // One thread: the program's thread runs the tasks while it waits. A
  // task's take at its park must not hold the source back on that
  // thread's list, which nobody lets go of while it waits.
  const ran = run(mod, `import channel
import list
import option
import stream
import task
import time

fn counting(log: Channel(Int)) -> Channel(Int) {
  stream.unfold(1) { n ->
    channel.send(log, n)
    Some((n, n + 1))
  }
}

-- The 17 numbers the source makes before it waits for room.
fn made_ahead(log: Channel(Int)) {
  list.each(1..17) { _ -> let _ = channel.receive(log) }
}

fn select_one(s: Channel(Int)) -> Int {
  match channel.select([channel.Recv(s)]) {
    channel.Received(_, Some(v)) -> v
    _ -> 0
  }
}

fn read_one(name: String) -> String {
  let log = channel.new(100)
  let s = counting(log)
  made_ahead(log)
  let first = select_one(s)
  let next = channel.receive(log) |> option.unwrap_or(0)
  "{name}: took {first}, then the source made {next}"
}

fn main() {
  task.join([{ -> println(read_one("join")) }])
  match task.first_ok([{ -> Ok(read_one("first_ok")) }, { -> Err("no") }]) {
    Ok(line) -> println(line)
    Err(e) -> println(e)
  }
  match task.deadline(time.seconds(5)) { -> read_one("deadline") } {
    Some(line) -> println(line)
    None -> println("deadline: None")
  }
}
`);
  assert.equal(ran.error, '');
  assert.equal(
    ran.output,
    'join: took 1, then the source made 18\nfirst_ok: took 1, then the source made 18\ndeadline: took 1, then the source made 18\n',
  );
  assert.equal(ran.ok, true);
});

console.log(failed === 0 ? '\nall passed' : `\n${failed} failed`);
process.exit(failed === 0 ? 0 : 1);
