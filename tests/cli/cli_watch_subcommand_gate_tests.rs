//! Round-67 audit regression: `--watch` must reject non-runnable
//! invocations up front rather than entering an infinite watch loop.
//!
//! Before the fix, the following invocations would all enter the
//! watcher and silently sit there waiting for file changes:
//!
//!   - `silt --watch`           (no subcommand at all)
//!   - `silt repl --watch`      (interactive — rerun makes no sense)
//!   - `silt update --watch`    (one-shot lockfile regeneration)
//!   - `silt init --watch`      (one-shot scaffold creation)
//!   - `silt lsp --watch`       (long-running stdio server)
//!   - `silt add --watch`       (one-shot manifest mutation)
//!   - `silt self-update --watch` (one-shot binary upgrade)
//!   - `silt fmt --watch`       (rewrite-in-place; rerun = thrash)
//!   - `silt asdfasdf --watch`  (unknown subcommand)
//!
//! Only `run`, `check`, `disasm`, and `test` have meaningful
//! re-execute-on-save semantics.
//!
//! This test does NOT require the `watch` feature to be enabled at
//! build time — without it, the dispatcher rejects `--watch` with a
//! different error message and exits 1, which still satisfies the
//! "didn't enter the loop" guarantee.

use std::process::Command;
use std::time::Duration;

fn silt_cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_silt"))
}

/// Run `silt` with the given args, kill it after `timeout` if it
/// hasn't exited (which would indicate the watch loop entered), and
/// return (exit-code-or-None, stdout, stderr, timed_out).
fn run_with_timeout(args: &[&str], timeout: Duration) -> (Option<i32>, String, String, bool) {
    run_in(std::path::Path::new("."), args, timeout)
}

/// [`run_with_timeout`] in the directory `dir`.
fn run_in(
    dir: &std::path::Path,
    args: &[&str],
    timeout: Duration,
) -> (Option<i32>, String, String, bool) {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = silt_cmd()
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn silt");

    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = String::new();
                let mut stderr = String::new();
                if let Some(mut s) = child.stdout.take() {
                    let _ = s.read_to_string(&mut stdout);
                }
                if let Some(mut s) = child.stderr.take() {
                    let _ = s.read_to_string(&mut stderr);
                }
                return (status.code(), stdout, stderr, false);
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    let mut stdout = String::new();
                    let mut stderr = String::new();
                    if let Some(mut s) = child.stdout.take() {
                        let _ = s.read_to_string(&mut stdout);
                    }
                    if let Some(mut s) = child.stderr.take() {
                        let _ = s.read_to_string(&mut stderr);
                    }
                    return (None, stdout, stderr, true);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("try_wait failed: {e}"),
        }
    }
}

/// Helper: assert the gate fired — process exited non-zero quickly,
/// did NOT print the watcher's `[watch]` banner, and stderr mentions
/// the gate's error message (or, if watch feature is off, that
/// rejection's message).
fn assert_gate_rejection(args: &[&str]) {
    let (code, stdout, stderr, timed_out) = run_with_timeout(args, Duration::from_secs(5));

    assert!(
        !timed_out,
        "args {args:?} entered the watch loop (process did not exit within 5s).\nstdout={stdout}\nstderr={stderr}"
    );
    assert_eq!(
        code,
        Some(1),
        "args {args:?} must exit 1 from the gate, got code={code:?}\nstdout={stdout}\nstderr={stderr}"
    );
    // The `[watch] Watching for changes...` banner is the unmistakable
    // sign the loop was entered. The gate must fire BEFORE that prints.
    assert!(
        !stdout.contains("[watch]") && !stderr.contains("[watch]"),
        "args {args:?} entered the watch loop (`[watch]` banner appeared).\nstdout={stdout}\nstderr={stderr}"
    );
}

#[test]
fn watch_alone_with_no_subcommand_is_rejected() {
    // `silt --watch` (no subcommand at all). Pre-fix this entered
    // the watcher with an empty argv, reran nothing, and looped.
    assert_gate_rejection(&["--watch"]);
}

#[test]
fn watch_alone_short_form_is_rejected() {
    // `silt -w` — short form of the same bug.
    assert_gate_rejection(&["-w"]);
}

#[test]
fn watch_with_repl_is_rejected() {
    assert_gate_rejection(&["repl", "--watch"]);
}

#[test]
fn watch_with_init_is_rejected() {
    assert_gate_rejection(&["init", "--watch"]);
}

#[test]
fn watch_with_lsp_is_rejected() {
    assert_gate_rejection(&["lsp", "--watch"]);
}

#[test]
fn watch_with_update_is_rejected() {
    assert_gate_rejection(&["update", "--watch"]);
}

#[test]
fn watch_with_add_is_rejected() {
    assert_gate_rejection(&["add", "--watch", "foo", "--path", "../foo"]);
}

#[test]
fn watch_with_self_update_is_rejected() {
    assert_gate_rejection(&["self-update", "--watch"]);
}

#[test]
fn watch_with_fmt_is_rejected() {
    // `silt fmt --watch` would rewrite files in place on every save,
    // which is a feedback loop. Rerunning fmt makes no sense.
    assert_gate_rejection(&["fmt", "--watch"]);
}

#[test]
fn watch_with_unknown_subcommand_is_rejected() {
    // `silt asdfasdf --watch` — subcommand isn't on any allowlist
    // and isn't a known silt subcommand. Reject up front.
    assert_gate_rejection(&["asdfasdf", "--watch"]);
}

#[cfg(feature = "watch")]
#[test]
fn watch_gate_error_names_runnable_subcommands() {
    // The error message must list the subcommands that DO support
    // `--watch` so the user knows the right path forward.
    let (_code, _stdout, stderr, _timed_out) =
        run_with_timeout(&["repl", "--watch"], Duration::from_secs(5));
    assert!(
        stderr.contains("--watch") && stderr.contains("run"),
        "gate error must mention --watch and the runnable subcommands; got: {stderr}"
    );
}

/// `-w` or `--watch` as the value of a value flag is that flag's value,
/// as `--filter=-w` is, and `--watch` is read where the command reads
/// its flags: one reading of the command line. FAIL on the base: a scan
/// before the command's own took `-w` for `--watch` and left
/// "--filter requires a pattern" (and `silt add` refused a path `-w`
/// as a `--watch` it does not support).
#[test]
fn the_value_of_a_value_flag_is_never_watch() {
    let dir = std::env::temp_dir().join(format!("silt_watch_value_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a_test.silt"), "fn test_one() {\n  ()\n}\n").unwrap();
    for (args, expected) in [
        (
            &["test", "--filter", "-w"][..],
            "no test matches --filter '-w'",
        ),
        (
            &["test", "--filter", "--watch"],
            "no test matches --filter '--watch'",
        ),
        (&["test", "--filter=-w"], "no test matches --filter '-w'"),
    ] {
        let out = silt_cmd().args(args).current_dir(&dir).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stderr.contains(expected) || stdout.contains(expected),
            "{args:?}: expected {expected:?}\nstdout={stdout}\nstderr={stderr}"
        );
        assert!(!stderr.contains("requires a pattern"), "{args:?}: {stderr}");
    }
    let out = silt_cmd()
        .args(["add", "lib", "--path", "-w"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("--watch"),
        "silt add took the path -w for --watch: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A runnable subcommand with an argument it refuses (an unknown flag, a
/// second file) is refused with `--watch` as without it, before anything
/// is watched. FAIL on the base: the first run printed "unknown flag" and
/// the watcher then waited for a change for ever.
#[cfg(feature = "watch")]
#[test]
fn watch_refuses_what_the_subcommand_refuses() {
    for args in [
        &["check", "--watch", "--nope", "main.silt"][..],
        &["check", "--nope", "--watch", "main.silt"],
        &["run", "--watch", "--nope", "main.silt"],
        &["run", "-w", "a.silt", "b.silt"],
        &["test", "--watch", "--nope"],
        &["disasm", "--watch", "--nope", "main.silt"],
    ] {
        assert_gate_rejection(args);
        let (_, _, stderr, _) = run_with_timeout(args, Duration::from_secs(5));
        assert!(
            stderr.contains("unknown flag '--nope'")
                || stderr.contains("unexpected extra argument 'b.silt'"),
            "{args:?}: {stderr}"
        );
    }
}

/// `--watch` before a command that takes it is refused with the command
/// to write: the command's name, then the other arguments in their
/// places, the flag once; written, it watches. Before another command, or
/// a flag of `silt` itself, the flag is one it does not support. FAIL on
/// the first commit of #608: "--watch requires a runnable subcommand".
#[cfg(feature = "watch")]
#[test]
fn watch_before_its_command_names_the_command_to_write() {
    let dir = std::env::temp_dir().join(format!("silt_watch_before_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // (A relative path: the temporary directory's own path may hold a
    // character no pasted command holds as it stands, `~` on Windows.)
    std::fs::write(dir.join("x.silt"), "fn main() {\n  println(\"ran x\")\n}\n").unwrap();
    for (args, command) in [
        (&["-w", "run", "x.silt"][..], "run -w x.silt"),
        (&["--watch", "run", "x.silt"], "run --watch x.silt"),
        (&["-w", "-w", "check", "x.silt"], "check -w x.silt"),
    ] {
        let (code, _, stderr, _) = run_in(&dir, args, Duration::from_secs(5));
        assert_eq!(code, Some(1), "{args:?}: {stderr}");
        let said = format!("Did you mean 'silt {command}'?");
        assert!(
            stderr.contains(&said),
            "{args:?}: expected {said:?} in {stderr}"
        );
        // The command it names watches: it runs until it is stopped.
        let written: Vec<&str> = command.split(' ').collect();
        let (_, stdout, stderr, timed_out) = run_in(&dir, &written, Duration::from_secs(4));
        assert!(
            timed_out,
            "silt {command} did not watch:\n{stdout}\n{stderr}"
        );
        let all = format!("{stdout}{stderr}");
        assert!(all.contains("[watch]"), "silt {command}:\n{all}");
        if written[0] == "run" {
            assert!(stdout.contains("ran x"), "silt {command}:\n{all}");
        }
    }
    for (args, expected) in [
        (
            &["-w", "help"][..],
            "error: silt help: does not support --watch",
        ),
        (
            &["-w", "--version"],
            "error: silt --version: does not support --watch",
        ),
        (
            &["--watch", "fmt"],
            "error: silt fmt: does not support --watch",
        ),
    ] {
        let (code, _, stderr, _) = run_with_timeout(args, Duration::from_secs(5));
        assert_eq!(code, Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--watch` before its command, where the command line it would write
/// is refused by the command itself: the command's own error is told,
/// and no command is suggested. `silt help --watch` is refused as of
/// `silt help`. FAILS on the base (R16 TL-9, TL-11): "Did you mean 'silt
/// run -w --jobs x.silt'?", a command that says "unknown flag '--jobs'",
/// and "silt --help: does not support --watch".
#[cfg(feature = "watch")]
#[test]
fn watch_before_its_command_suggests_only_a_command_that_is_taken() {
    let dir = std::env::temp_dir().join(format!("silt_watch_taken_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("x.silt"), "fn main() {\n  ()\n}\n").unwrap();
    for (args, said) in [
        (
            &["-w", "run", "--jobs", "x.silt"][..],
            "error: silt run: unknown flag '--jobs'\n",
        ),
        (
            &["-w", "check", "--format"],
            "error: silt check: --format requires 'json'\n",
        ),
        (
            &["-w", "test", "--bogus"],
            "error: silt test: unknown flag '--bogus'\n",
        ),
        (
            &["-w", "disasm", "a.silt", "b.silt"],
            "error: silt disasm: unexpected extra argument 'b.silt'\n",
        ),
    ] {
        let (code, _, stderr, timed_out) = run_in(&dir, args, Duration::from_secs(5));
        assert!(!timed_out, "{args:?}: {stderr}");
        assert_eq!(code, Some(1), "{args:?}: {stderr}");
        assert!(stderr.starts_with(said), "{args:?}: {stderr}");
        assert!(
            !stderr.contains("--watch is a flag of"),
            "{args:?}: {stderr}"
        );
    }
    for args in [
        &["help", "--watch"][..],
        &["help", "-w"],
        &["help", "-w", "run"],
    ] {
        let (code, _, stderr, _) = run_with_timeout(args, Duration::from_secs(5));
        assert_eq!(code, Some(1), "{args:?}: {stderr}");
        assert_eq!(
            stderr,
            "error: silt help: does not support --watch (only run, check, test, disasm do)\n",
            "{args:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
