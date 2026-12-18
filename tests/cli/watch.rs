//! End-to-end integration tests for `silt run -w` (watch mode).
//!
//! These tests drive `watch_and_rerun` through the real binary: they spawn
//! `silt run -w <file.silt>`, capture stdout in a background reader thread,
//! mutate files on disk, and assert that the subprocess reruns (or does not)
//! as expected. The unit tests in `src/watch.rs` drive the watch loop with
//! scripted events and a scripted command; these tests cover the real OS
//! watcher and child process.
//!
//! An edit is made as soon as the previous run's output is seen: the
//! watcher compares file contents with what they were when the command
//! started, so no edit has to wait for a window to pass. Output is
//! collected by polling a shared buffer with a bounded total timeout, so
//! tests do not hang if watch mode misbehaves.

#![cfg(feature = "watch")]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A freshly created per-test temp directory under the system temp dir.
/// Deleted on drop so tests clean up even if they panic.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("silt_watch_tests_{pid}_{prefix}_{n}"));
        // If a stale directory from a previous run with the same pid/name
        // exists, clear it so tests start from a clean slate.
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        TempDir { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// RAII handle around a spawned `silt -w` subprocess that collects its
/// stdout into a shared buffer on a background thread. Kills the child,
/// and the program it runs, on drop so tests never leak processes, even
/// on panic (a process group on Unix, the process tree on Windows).
struct WatchProc {
    child: Child,
    stdout: Arc<Mutex<Vec<u8>>>,
}

impl WatchProc {
    /// Spawn `silt run -w <file>` with piped stdout and start a reader
    /// thread that drains stdout into `self.stdout` until EOF.
    fn spawn(file: &Path) -> Self {
        let dir = file.parent().expect("a file has a directory");
        Self::spawn_with(&["run", "-w", &file.to_string_lossy()], dir)
    }

    /// Spawn `silt <args>` in the directory `cwd`.
    fn spawn_with(args: &[&str], cwd: &Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_silt"));
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // The watcher and the program it runs share a process group of
        // their own, which drop kills whole: the program does not
        // outlive the test.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn().expect("failed to spawn silt -w");

        let stdout = Arc::new(Mutex::new(Vec::<u8>::new()));
        let mut child_stdout = child.stdout.take().expect("piped stdout");
        let stdout_clone = Arc::clone(&stdout);
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match child_stdout.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut guard = stdout_clone.lock().unwrap();
                        guard.extend_from_slice(&buf[..n]);
                    }
                    Err(_) => break,
                }
            }
        });

        WatchProc { child, stdout }
    }

    /// Snapshot of stdout collected so far.
    fn stdout_snapshot(&self) -> String {
        let guard = self.stdout.lock().unwrap();
        String::from_utf8_lossy(&guard).into_owned()
    }

    /// Poll `stdout_snapshot` until `pred(snapshot)` returns true or
    /// `timeout` elapses. Returns the matching snapshot, or panics with a
    /// helpful message on timeout.
    fn wait_until<F>(&self, label: &str, timeout: Duration, mut pred: F) -> String
    where
        F: FnMut(&str) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let snap = self.stdout_snapshot();
            if pred(&snap) {
                return snap;
            }
            if Instant::now() >= deadline {
                panic!(
                    "watch test timed out waiting for: {label}\n\
                     ── stdout so far ──\n{snap}\n──────────────────"
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for WatchProc {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Ok(pid) = libc::pid_t::try_from(self.child.id()) {
            // SAFETY: kill(2) with a negative pid signals the process
            // group the watcher leads (set up in `spawn_with`).
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
        }
        // Windows has no process groups to signal: end the watcher's
        // process tree, the program it runs included, which would
        // otherwise keep the stdout pipe open.
        #[cfg(windows)]
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &self.child.id().to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Count how many times `needle` appears in `haystack`.
fn count_occurrences(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    let mut count = 0;
    let mut start = 0;
    while let Some(idx) = haystack[start..].find(needle) {
        count += 1;
        start += idx + needle.len();
    }
    count
}

/// A tiny "hello world"-style silt program that prints `marker` so tests
/// can key off a unique string per test run.
fn program_printing(marker: &str) -> String {
    format!("fn main() {{\n  println(\"{marker}\")\n}}\n")
}

// ── 1. Initial run executes the file and prints its output ─────────

#[test]
fn watch_initial_run_prints_output() {
    let dir = TempDir::new("initial");
    let file = dir.path().join("main.silt");
    fs::write(&file, program_printing("first-run-marker-abc")).unwrap();

    let proc = WatchProc::spawn(&file);

    proc.wait_until(
        "initial run output 'first-run-marker-abc'",
        Duration::from_secs(10),
        |snap| snap.contains("first-run-marker-abc"),
    );
}

// ── 2. Modifying the watched file triggers a rerun ─────────────────

#[test]
fn watch_rerun_on_modification() {
    let dir = TempDir::new("rerun");
    let file = dir.path().join("main.silt");
    fs::write(&file, program_printing("before-edit-xyz")).unwrap();

    let proc = WatchProc::spawn(&file);

    // Wait for initial run to print its marker.
    proc.wait_until(
        "initial 'before-edit-xyz'",
        Duration::from_secs(10),
        |snap| snap.contains("before-edit-xyz"),
    );

    // Modify the file with new content.
    fs::write(&file, program_printing("after-edit-xyz")).unwrap();

    // Wait for the post-edit marker to appear.
    let snap = proc.wait_until("rerun 'after-edit-xyz'", Duration::from_secs(10), |snap| {
        snap.contains("after-edit-xyz")
    });

    // Sanity: the first marker is still present (watch mode didn't wipe
    // the stdout pipe) and the new marker really did come from a rerun,
    // not from the initial output.
    assert!(
        snap.contains("before-edit-xyz"),
        "original output should still be present in stdout history:\n{snap}"
    );
}

// ── 3. Creating an UNRELATED (non-.silt) file does not trigger a rerun ─

#[test]
fn watch_ignores_non_silt_changes() {
    let dir = TempDir::new("ignore");
    let file = dir.path().join("main.silt");
    fs::write(&file, program_printing("only-once-qqq")).unwrap();

    let proc = WatchProc::spawn(&file);

    // Wait for initial run.
    proc.wait_until("initial 'only-once-qqq'", Duration::from_secs(10), |snap| {
        snap.contains("only-once-qqq")
    });

    let initial_count = count_occurrences(&proc.stdout_snapshot(), "only-once-qqq");
    assert_eq!(
        initial_count, 1,
        "expected exactly one initial print, got {initial_count}"
    );

    // Create and then modify a file of the same directory that is not a
    // file of the program. Its events are ignored.
    let txt = dir.path().join("notes.txt");
    fs::write(&txt, "some notes").unwrap();
    thread::sleep(Duration::from_millis(200));
    fs::write(&txt, "updated notes").unwrap();

    // Wait a generous window to give the watcher a chance to misbehave.
    // If watch mode were wrongly triggering on .txt changes, the program
    // would rerun and we'd see `only-once-qqq` a second time.
    thread::sleep(Duration::from_millis(1500));

    let final_count = count_occurrences(&proc.stdout_snapshot(), "only-once-qqq");
    assert_eq!(
        final_count,
        1,
        "non-.silt file change must not trigger a rerun (saw {final_count} prints):\n{}",
        proc.stdout_snapshot()
    );
}

// ── 4. A syntax error does not crash watch mode; next valid edit recovers ─

#[test]
fn watch_recovers_from_syntax_error() {
    let dir = TempDir::new("recover");
    let file = dir.path().join("main.silt");
    fs::write(&file, program_printing("good-v1-mno")).unwrap();

    let proc = WatchProc::spawn(&file);

    // Wait for initial run to succeed.
    proc.wait_until("initial 'good-v1-mno'", Duration::from_secs(10), |snap| {
        snap.contains("good-v1-mno")
    });

    // Edit to a syntactically invalid program. Watch mode should print a
    // parse error (to stderr, which we're discarding) but keep running.
    fs::write(&file, "fn { this is not valid silt !!!").unwrap();

    // Give watch mode time to observe the broken file and attempt to run it.
    // We can't easily assert on the error message (stderr is /dev/null), but
    // we *can* verify the subprocess is still alive by issuing another valid
    // edit and observing that it is picked up.
    thread::sleep(Duration::from_millis(800));

    // Now write a valid program again with a fresh marker.
    fs::write(&file, program_printing("good-v2-pqr")).unwrap();

    // The recovered valid file should be executed — its marker should show up.
    proc.wait_until(
        "recovered 'good-v2-pqr' after syntax error",
        Duration::from_secs(10),
        |snap| snap.contains("good-v2-pqr"),
    );
}

// ── 5. A change reloads a program that never ends ─────────────────

/// A program that prints `marker` and then never ends.
fn endless_program_printing(marker: &str) -> String {
    format!(
        "import time\n\nfn spin() {{\n  time.sleep(time.ms(50))\n  spin()\n}}\n\nfn main() {{\n  println(\"{marker}\")\n  spin()\n}}\n"
    )
}

#[test]
fn watch_kills_a_running_program_on_change() {
    let dir = TempDir::new("kill");
    let file = dir.path().join("main.silt");
    fs::write(&file, endless_program_printing("endless-v1")).unwrap();

    let proc = WatchProc::spawn(&file);
    proc.wait_until("first 'endless-v1'", Duration::from_secs(10), |snap| {
        snap.contains("endless-v1")
    });

    // The first run never ends: only killing it lets the edit run.
    fs::write(&file, endless_program_printing("endless-v2")).unwrap();
    proc.wait_until(
        "'endless-v2' after the running program was killed",
        Duration::from_secs(10),
        |snap| snap.contains("endless-v2"),
    );
}

/// SIGTERM to the watcher alone stops the program it runs too: nothing
/// of the watcher's process group is left.
#[cfg(unix)]
#[test]
fn watch_terminated_stops_its_running_program() {
    let dir = TempDir::new("sigterm");
    let file = dir.path().join("main.silt");
    fs::write(&file, endless_program_printing("endless")).unwrap();

    let mut proc = WatchProc::spawn(&file);
    proc.wait_until("'endless'", Duration::from_secs(10), |snap| {
        snap.contains("endless")
    });
    let pid = libc::pid_t::try_from(proc.child.id()).expect("a pid");
    // SAFETY: signals the watcher, our child.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let status = proc.child.wait().expect("the watcher ends");
    // It dies of the signal, as its parent should see.
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(libc::SIGTERM)
    );
    // The watcher leads its process group (see `spawn_with`); once its
    // program is gone too, signalling the group finds no process.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // SAFETY: signal 0 only checks that the group has a process.
        let alive = unsafe { libc::kill(-pid, 0) } == 0;
        if !alive {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the program the watcher ran outlived the watcher"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// After its program ended on its own, SIGTERM ends the watcher by the
/// signal (its handler signals no stale child).
#[cfg(unix)]
#[test]
fn watch_terminated_after_its_program_ended() {
    let dir = TempDir::new("sigterm-done");
    let file = dir.path().join("main.silt");
    fs::write(&file, "fn main() { println(\"done-once\") }\n").unwrap();

    let mut proc = WatchProc::spawn(&file);
    proc.wait_until("'done-once'", Duration::from_secs(10), |snap| {
        snap.contains("done-once")
    });
    // Let the watcher see that its program finished.
    thread::sleep(Duration::from_millis(500));
    let pid = libc::pid_t::try_from(proc.child.id()).expect("a pid");
    // SAFETY: signals the watcher, our child.
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    let status = proc.child.wait().expect("the watcher ends");
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(libc::SIGTERM)
    );
}

// ── 6. A change to an imported module reruns ─────────────────────

#[test]
fn watch_reruns_on_a_change_to_an_imported_module() {
    let dir = TempDir::new("import");
    fs::write(
        dir.path().join("silt.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let main = src.join("main.silt");
    fs::write(
        &main,
        "import util\n\nfn main() {\n  println(util.marker())\n}\n",
    )
    .unwrap();
    let util = src.join("util.silt");
    fs::write(&util, "pub fn marker() {\n  \"util-v1\"\n}\n").unwrap();

    let proc = WatchProc::spawn(&main);
    proc.wait_until("first 'util-v1'", Duration::from_secs(10), |snap| {
        snap.contains("util-v1")
    });

    fs::write(&util, "pub fn marker() {\n  \"util-v2\"\n}\n").unwrap();
    proc.wait_until("rerun 'util-v2'", Duration::from_secs(10), |snap| {
        snap.contains("util-v2")
    });
}

// ── 7. `silt test --watch` reruns when a test file is added ──────────

#[test]
fn watch_test_reruns_when_a_test_file_is_added() {
    let dir = TempDir::new("newtest");
    fs::write(
        dir.path().join("a_test.silt"),
        "fn test_a() {\n  println(\"test-a-ran\")\n}\n",
    )
    .unwrap();

    let proc = WatchProc::spawn_with(&["test", "-w"], dir.path());
    proc.wait_until("first 'test-a-ran'", Duration::from_secs(10), |snap| {
        snap.contains("test-a-ran")
    });

    fs::write(
        dir.path().join("b_test.silt"),
        "fn test_b() {\n  println(\"test-b-ran\")\n}\n",
    )
    .unwrap();
    proc.wait_until(
        "'test-b-ran' after b_test.silt was created",
        Duration::from_secs(10),
        |snap| snap.contains("test-b-ran"),
    );
}

#[test]
fn watch_test_in_a_directory_with_no_tests_wakes_for_the_first() {
    let dir = TempDir::new("notests");
    let proc = WatchProc::spawn_with(&["test", "-w"], dir.path());
    // The first run finds no test files; then one is created.
    thread::sleep(Duration::from_millis(500));
    fs::write(
        dir.path().join("a_test.silt"),
        "fn test_a() {\n  println(\"first-test-ran\")\n}\n",
    )
    .unwrap();
    proc.wait_until("'first-test-ran'", Duration::from_secs(10), |snap| {
        snap.contains("first-test-ran")
    });
}

// ── 8. One silt.toml edit reruns once ─────────────────────────────────

#[test]
fn watch_one_manifest_edit_reruns_once() {
    let dir = TempDir::new("manifest");
    let manifest = dir.path().join("silt.toml");
    fs::write(
        &manifest,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    let main = src.join("main.silt");
    fs::write(&main, endless_program_printing("manifest-run")).unwrap();

    let proc = WatchProc::spawn(&main);
    proc.wait_until("first 'manifest-run'", Duration::from_secs(10), |snap| {
        snap.contains("manifest-run")
    });

    // A new version: the command rewrites silt.lock for it, and that
    // rewrite must not count as a second change.
    fs::write(
        &manifest,
        "[package]\nname = \"app\"\nversion = \"0.1.1\"\n",
    )
    .unwrap();
    proc.wait_until("second 'manifest-run'", Duration::from_secs(10), |snap| {
        count_occurrences(snap, "manifest-run") >= 2
    });
    thread::sleep(Duration::from_millis(1500));
    let runs = count_occurrences(&proc.stdout_snapshot(), "manifest-run");
    assert_eq!(
        runs,
        2,
        "one manifest edit must rerun once:\n{}",
        proc.stdout_snapshot()
    );
}

// ── 9. `silt check --watch` of a package reruns on every file it checks ─

/// A package with `src/main.silt`, a module `src/tool.silt` that main
/// does not import, and a test file `tests/a_test.silt`, each written by
/// `files`.
fn package_with(dir: &Path, files: &[(&str, &str)]) {
    fs::write(
        dir.join("silt.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    for (path, text) in files {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// `silt check` of a package checks its test files and the modules main
/// does not import, so `silt check --watch` reruns when one changes.
/// FAILS on the base: only the files of `src/main.silt`'s analysis were
/// watched.
#[test]
fn watch_check_of_a_package_reruns_on_its_test_files_and_other_modules() {
    let dir = TempDir::new("checkpkg");
    package_with(
        dir.path(),
        &[
            ("src/main.silt", "fn main() {\n  println(\"ok\")\n}\n"),
            ("src/tool.silt", "fn main() {\n  tool_v1\n}\n"),
            ("tests/a_test.silt", "fn test_a() {\n  test_v1\n}\n"),
        ],
    );
    let proc = WatchProc::spawn_with(&["check", "-w", "--format", "json"], dir.path());
    proc.wait_until("first run", Duration::from_secs(10), |snap| {
        snap.contains("test_v1") && snap.contains("tool_v1")
    });

    let test = dir.path().join("tests").join("a_test.silt");
    fs::write(&test, "fn test_a() {\n  test_v2\n}\n").unwrap();
    proc.wait_until(
        "rerun after the test file changed",
        Duration::from_secs(10),
        |snap| snap.contains("test_v2"),
    );
    let tool = dir.path().join("src").join("tool.silt");
    fs::write(&tool, "fn main() {\n  tool_v2\n}\n").unwrap();
    proc.wait_until(
        "rerun after the module changed",
        Duration::from_secs(10),
        |snap| snap.contains("tool_v2"),
    );
}

/// `silt check` of a package finds its test files and programs when it
/// starts, so `silt check --watch` reruns when one is created. FAILS on
/// the base: the files found at the start were all that was watched.
#[test]
fn watch_check_of_a_package_reruns_on_a_new_test_file_and_program() {
    let dir = TempDir::new("checknew");
    package_with(
        dir.path(),
        &[
            ("src/main.silt", "fn main() {\n  println(\"ok\")\n}\n"),
            ("tests/a_test.silt", "fn test_a() {\n  test_v1\n}\n"),
        ],
    );
    let proc = WatchProc::spawn_with(&["check", "-w", "--format", "json"], dir.path());
    proc.wait_until("first run", Duration::from_secs(10), |snap| {
        snap.contains("test_v1")
    });

    let test = dir.path().join("tests").join("b_test.silt");
    fs::write(&test, "fn test_b() {\n  new_test_v1\n}\n").unwrap();
    proc.wait_until(
        "rerun after a test file was created",
        Duration::from_secs(10),
        |snap| snap.contains("new_test_v1"),
    );
    let program = dir.path().join("src").join("other.silt");
    fs::write(&program, "fn main() {\n  new_program_v1\n}\n").unwrap();
    proc.wait_until(
        "rerun after a program was created",
        Duration::from_secs(10),
        |snap| snap.contains("new_program_v1"),
    );
}

/// A `tests/` made after `silt check --watch` of a package started is
/// found: a test file written in it later is checked.
#[test]
fn watch_check_of_a_package_finds_a_tests_directory_made_later() {
    let dir = TempDir::new("checktestsdir");
    package_with(
        dir.path(),
        &[("src/main.silt", "fn main() {\n  main_v1\n}\n")],
    );
    let proc = WatchProc::spawn_with(&["check", "-w", "--format", "json"], dir.path());
    proc.wait_until("first run", Duration::from_secs(10), |snap| {
        snap.contains("main_v1")
    });

    let tests = dir.path().join("tests");
    fs::create_dir_all(&tests).unwrap();
    thread::sleep(Duration::from_millis(1500));
    fs::write(
        tests.join("a_test.silt"),
        "fn test_a() {\n  late_test_v1\n}\n",
    )
    .unwrap();
    proc.wait_until(
        "rerun after a test file was written in the new tests/",
        Duration::from_secs(10),
        |snap| snap.contains("late_test_v1"),
    );
}

/// `silt check` and `silt test` of a package read every test file the
/// walk of the package finds, in `examples/` too: a test file written
/// there, in a directory made after the watch started, is read. `main`
/// is the program (beside a test file `tests/a_test.silt`), whose first
/// run shows `first`; the new test file is `test`, whose run shows
/// `marker`.
fn reruns_on_a_test_file_made_in_examples(args: &[&str], runs: [&str; 4]) {
    let [main, first, test, marker] = runs;
    let dir = TempDir::new(&format!("examples_{}", args[0]));
    package_with(
        dir.path(),
        &[
            ("src/main.silt", main),
            (
                "tests/a_test.silt",
                "fn test_a() {\n  println(\"first-test-ran\")\n}\n",
            ),
        ],
    );
    let proc = WatchProc::spawn_with(args, dir.path());
    proc.wait_until("first run", Duration::from_secs(10), |snap| {
        snap.contains(first)
    });

    let deep = dir.path().join("examples").join("deep");
    fs::create_dir_all(&deep).unwrap();
    thread::sleep(Duration::from_millis(1500));
    fs::write(deep.join("x_test.silt"), test).unwrap();
    proc.wait_until(
        "rerun after a test file was written in examples/deep/",
        Duration::from_secs(10),
        |snap| snap.contains(marker),
    );
}

#[test]
fn watch_check_of_a_package_reruns_on_a_test_file_made_in_examples() {
    reruns_on_a_test_file_made_in_examples(
        &["check", "-w", "--format", "json"],
        [
            "fn main() {\n  main_v1\n}\n",
            "main_v1",
            "fn test_x() {\n  example_check_v1\n}\n",
            "example_check_v1",
        ],
    );
}

#[test]
fn watch_test_of_a_package_reruns_on_a_test_file_made_in_examples() {
    reruns_on_a_test_file_made_in_examples(
        &["test", "-w"],
        [
            "fn main() {\n  println(\"ok\")\n}\n",
            "first-test-ran",
            "fn test_x() {\n  println(\"example-test-ran\")\n}\n",
            "example-test-ran",
        ],
    );
}

/// Directories the watcher cannot watch (here: ones it may not read) are
/// said on stderr in one line, how many and the first, and the watch goes
/// on. A rerun that finds the same ones does not say them again (FAILS
/// on the base: one line a run).
#[cfg(target_os = "linux")]
#[test]
fn watch_says_unwatchable_directories_in_one_line() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("unwatchable");
    package_with(
        dir.path(),
        &[("src/main.silt", "fn main() {\n  println(\"ok\")\n}\n")],
    );
    let locked: Vec<PathBuf> = ["a", "b"]
        .iter()
        .map(|name| dir.path().join("examples").join(name))
        .collect();
    for path in &locked {
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    }
    // (A user who may read anything, such as root, has nothing to see.)
    let privileged = fs::read_dir(&locked[0]).is_ok();
    let out = TempDir::new("unwatchable_err");
    let err = out.path().join("stderr.txt");
    let mut child = Command::new(env!("CARGO_BIN_EXE_silt"))
        .args(["check", "-w"])
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(fs::File::create(&err).unwrap()))
        .spawn()
        .unwrap();
    let runs = |count: usize| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline
            && !fs::read_to_string(&err)
                .is_ok_and(|text| text.matches("Watching for changes").count() >= count)
        {
            thread::sleep(Duration::from_millis(50));
        }
    };
    runs(1);
    fs::write(
        dir.path().join("src/main.silt"),
        "fn main() {\n  println(\"again\")\n}\n",
    )
    .unwrap();
    runs(2);
    let _ = child.kill();
    let _ = child.wait();
    for path in &locked {
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    if privileged {
        return;
    }
    let text = fs::read_to_string(&err).unwrap();
    assert_eq!(text.matches("Watching for changes").count(), 2, "{text}");
    let lines: Vec<&str> = (text.lines())
        .filter(|line| line.starts_with("watch error:"))
        .collect();
    assert_eq!(lines.len(), 1, "{text}");
    assert!(
        lines[0].starts_with("watch error: cannot watch 2 directories (the first: "),
        "{text}"
    );
    assert!(lines[0].contains("examples"), "{text}");
}

/// `silt check` of a directory that is no package checks the `.silt`
/// files under it, so `silt check --watch` of it reruns when one is
/// created. FAILS on the base.
#[test]
fn watch_check_of_a_directory_reruns_on_a_new_file() {
    let dir = TempDir::new("checkdir");
    let files = dir.path().join("files");
    fs::create_dir_all(&files).unwrap();
    fs::write(files.join("a.silt"), "fn main() {\n  file_a_v1\n}\n").unwrap();
    let proc = WatchProc::spawn_with(&["check", "-w", "--format", "json", "files"], dir.path());
    proc.wait_until("first run", Duration::from_secs(10), |snap| {
        snap.contains("file_a_v1")
    });

    fs::write(files.join("b.silt"), "fn main() {\n  file_b_v1\n}\n").unwrap();
    proc.wait_until(
        "rerun after a file was created",
        Duration::from_secs(10),
        |snap| snap.contains("file_b_v1"),
    );
}

/// `silt test` checks its package first, the modules main does not
/// import too, so `silt test --watch` reruns when one changes. FAILS on
/// the base: only the analysis of `src/main.silt` and of the test files
/// was watched.
#[test]
fn watch_test_reruns_on_a_module_of_its_package() {
    let dir = TempDir::new("testpkg");
    package_with(
        dir.path(),
        &[
            ("src/main.silt", "fn main() {\n  println(\"ok\")\n}\n"),
            ("src/tool.silt", "pub fn one() {\n  1\n}\n"),
            (
                "tests/a_test.silt",
                "fn test_a() {\n  println(\"package-test-ran\")\n}\n",
            ),
        ],
    );
    let proc = WatchProc::spawn_with(&["test", "-w"], dir.path());
    proc.wait_until("first run", Duration::from_secs(10), |snap| {
        snap.contains("package-test-ran")
    });

    let tool = dir.path().join("src").join("tool.silt");
    fs::write(&tool, "pub fn one() {\n  2\n}\n").unwrap();
    proc.wait_until(
        "rerun after the module changed",
        Duration::from_secs(10),
        |snap| count_occurrences(snap, "package-test-ran") >= 2,
    );
}

// ── 10. count_occurrences sanity check ──────────────────────────────

#[test]
fn count_occurrences_helper_is_correct() {
    assert_eq!(count_occurrences("", "x"), 0);
    assert_eq!(count_occurrences("xxxx", ""), 0);
    assert_eq!(count_occurrences("abcabcabc", "abc"), 3);
    assert_eq!(count_occurrences("aaaa", "aa"), 2); // non-overlapping
    assert_eq!(count_occurrences("hello world", "o"), 2);
}
