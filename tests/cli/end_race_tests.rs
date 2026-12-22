//! Orders of the end of a program that once gave the wrong result, forced
//! by events in a build with `test-hooks` (no time is waited for); each
//! hook says on stderr that it ran.
//!
//! `SILT_TEST_END_RACE`: the program's thread drops the tasks that still
//! wait (a stream that one of them held to the end is let go, and the
//! stop of its stage is deferred), and a worker that has just ended the
//! last task runs that stop, after its slice, before the failures are
//! taken. The stop cancelled the stage and dismissed its failure: exit 0
//! and no report.
//!
//! `SILT_TEST_STOP_RACE`: a stop that was just deferred is taken by a
//! thread that counts for nothing, as a worker after its slice takes
//! one, and runs only once a look at the tasks has found it pending. The
//! task that let go of the stream stopped counting with the stop not yet
//! run, and the program's thread was told "deadlock on main thread" while
//! the stop was to wake it.

#![cfg(feature = "test-hooks")]

use std::process::{Command, Stdio};

/// `silt run` of `source` with the variable `hook` set:
/// (status, stdout, stderr).
fn run_with(name: &str, source: &str, hook: &str) -> (Option<i32>, String, String) {
    let path =
        std::env::temp_dir().join(format!("silt_end_race_{name}_{}.silt", std::process::id()));
    std::fs::write(&path, source).expect("write temp file");
    let out = Command::new(env!("CARGO_BIN_EXE_silt"))
        .arg("run")
        .arg(&path)
        .env("NO_COLOR", "1")
        .env_remove("SILT_TEST_END_RACE")
        .env_remove("SILT_TEST_STOP_RACE")
        .env(hook, "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn silt");
    let _ = std::fs::remove_file(&path);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A task holds the stream `b` to the end, and a stage of it fails
/// (tests/golden/concurrency/streams/
/// wave7_s1__a_failure_the_next_stage_raised_is_reported_once). The task
/// is the function of a `stream.from_fn` that holds its own stream, so
/// that it is not stopped when `main` lets go of that: it waits at the
/// end, and is dropped with `b`, which has failed by then.
const HELD_TO_THE_END: &str = r#"import channel
import stream
import time

fn main() {
  let src = stream.from_list([1, 2, 3])
  let a = stream.map(src) { x -> 10 / (x - 2) }
  let b = stream.buffered(a, 4)
  let never: Channel(Int) = channel.new(0)
  let hand: Channel(Channel(Int)) = channel.new(1)
  let holds = stream.from_fn { _ ->
    let _mine = channel.receive(hand)
    let _ = channel.receive(never)
    let _ = b
  }
  channel.send(hand, holds)
  time.sleep(time.ms(200))
  println("done")
}
"#;

#[test]
fn a_stop_that_runs_after_the_end_dismisses_no_failure() {
    let (code, stdout, stderr) = run_with("held", HELD_TO_THE_END, "SILT_TEST_END_RACE");
    assert_eq!(stdout, "done\n");
    assert!(
        stderr.contains("silt test hook: the deferred stops ran after the end"),
        "the hook did not run; stderr: {stderr}"
    );
    assert!(
        stderr.contains("a `stream.buffered` stage failed and its output was never read"),
        "no report; stderr: {stderr}"
    );
    assert_eq!(code, Some(1), "stderr: {stderr}");
}

/// A task (a piece of `task.map`) lets go of the stream `s`, and main
/// waits in `task.map` for the stop of its stage, as a call waits for
/// the stages of the streams its tasks let go of
/// (fix/rv-zb/probes/g2_stop_at_start_many.silt, once). The task lets go
/// of `s` when the stage has said that it is inside its function, where
/// it waits for ever: nothing but its stop ends that wait. (A stage that
/// has not begun, or waits to be asked, ends by itself when its output is
/// gone, and then nobody waits for the stop.) While the stop is pending
/// main is not deadlocked.
const LEFT_BY_A_TASK: &str = r#"import channel
import stream
import task

fn main() {
  let _ = task.map([1], 1) { _ ->
    let never: Channel(Int) = channel.new(0)
    let inside: Channel(Int) = channel.new(1)
    let one = channel.new(1)
    channel.send(one, 1)
    let s = stream.map(one) { x ->
      channel.send(inside, x)
      let _ = channel.receive(never)
      x
    }
    let _ = channel.try_receive(s)
    let _ = channel.receive(inside)
    ()
  }
  println("stopped")
}
"#;

#[test]
fn a_stop_taken_by_a_thread_that_counts_for_nothing_is_waited_for() {
    let (code, stdout, stderr) = run_with("task_end", LEFT_BY_A_TASK, "SILT_TEST_STOP_RACE");
    assert!(
        stderr.contains("silt test hook: a thread that counts for nothing runs the stops"),
        "the hook did not run; stderr: {stderr}"
    );
    assert!(!stderr.contains("deadlock"), "stderr: {stderr}");
    assert_eq!(stdout, "stopped\n", "stderr: {stderr}");
    assert_eq!(code, Some(0), "stderr: {stderr}");
}

/// `main` leaves a stream a stage of which has failed.
const LEFT_BY_MAIN: &str = r#"import stream
import time

fn main() {
  let a = stream.from_list([1, 2, 3]) |> stream.map { x -> 10 / (x - 2) }
  let _b = stream.buffered(a, 4)
  time.sleep(time.ms(200))
  println("done")
}
"#;

/// The end of the program waits for no stop that another thread has taken:
/// the hook's thread never runs this one. The failure is dismissed all the
/// same, as the stream is let go of, not as its stage is stopped.
#[test]
fn a_failure_in_a_left_stream_needs_no_stop_to_be_dismissed() {
    let (code, stdout, stderr) = run_with("left_by_main", LEFT_BY_MAIN, "SILT_TEST_STOP_RACE");
    assert_eq!(stdout, "done\n", "stderr: {stderr}");
    assert_eq!(stderr, "");
    assert_eq!(code, Some(0));
}
