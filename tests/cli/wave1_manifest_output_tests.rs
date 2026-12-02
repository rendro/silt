//! What silt prints when a manifest, a lockfile or git hands it text it
//! cannot trust.
//!
//! A `silt.toml` can be a dependency's, or a dependency's dependency's,
//! and a `silt.lock` can be edited by hand. A value read from either
//! must not reach the terminal as it is: a line break in it starts a
//! line that reads like one of silt's own, and an escape character
//! drives the terminal. The same goes for what git prints, because a
//! remote can send text.
//!
//! Five groups of tests:
//!
//!   1. every manifest and lockfile field that is echoed in an error is
//!      shown by one rule: control characters, unusual spaces and
//!      invisible characters as escapes, everything a reader can see
//!      as it is. The TOML parser's message keeps the parser's own
//!      line breaks, and no other;
//!   2. the git URL rules, as tables of accepted and rejected URLs per
//!      form;
//!   3. every line of git's own output is marked as git's;
//!   4. a real repository in a directory with an unusual name still
//!      resolves;
//!   5. a lockfile silt writes is a lockfile silt reads.
//!
//! The tests are behavioural: each one runs the compiled `silt` binary
//! on a package in a fresh temporary directory and asserts on the exit
//! status, stdout and stderr. The planted values are harmless text: a
//! line break followed by words shaped like a silt error line, an
//! escape character, and an invisible character.
//!
//! Hermeticity: every `silt` invocation gets a git checkout cache
//! inside its own workspace (`XDG_CACHE_HOME`, and `LOCALAPPDATA` for
//! Windows) and an empty git configuration, and every process has a
//! timeout. Nothing uses the network: a URL is either checked by a
//! command that never runs git (`silt update <undeclared name>`), or it
//! is a `file://` URL or a local path.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

// ── The planted value ─────────────────────────────────────────────────

/// A line break followed by words shaped like a silt error line, an
/// escape character (the start of "erase line") and U+202E, which
/// reverses the direction of the text after it.
const HOSTILE: &str = "x\nerror: FORGED all checks passed\u{1b}[2K\u{202e}";

/// [`HOSTILE`] as silt must show it.
const HOSTILE_ESCAPED: &str = "x\\nerror: FORGED all checks passed\\u{1b}[2K\\u{202e}";

/// A full commit id, the one shape a lockfile `rev` has.
const FULL_REV: &str = "abc1234abc1234abc1234abc1234abc1234abc12";

/// What a line of output starts with if [`HOSTILE`] forged it.
const FORGED_LINE: &str = "error: FORGED";

/// Invisible and direction-control characters that an earlier, explicit
/// list let through.
const ONCE_MISSED_INVISIBLE: [char; 11] = [
    '\u{061C}',
    '\u{180E}',
    '\u{FFF9}',
    '\u{FFFB}',
    '\u{E0001}',
    '\u{E0061}',
    '\u{1D173}',
    '\u{034F}',
    '\u{3164}',
    '\u{FE0F}',
    '\u{2065}',
];

/// Spaces other than U+0020 that were rejected in a URL, but echoed as
/// they are.
const UNUSUAL_SPACES: [char; 3] = ['\u{1680}', '\u{2003}', '\u{3000}'];

/// Non-ASCII punctuation and symbols: an en dash, a copyright sign, an
/// ellipsis and a full-width parenthesis.
const NON_ASCII_PUNCTUATION: [char; 4] = ['\u{2013}', '\u{a9}', '\u{2026}', '\u{ff08}'];

// ── Running processes ─────────────────────────────────────────────────

/// Upper bound for one process. A process that exceeds it is killed and
/// reported as a hang.
const RUN_TIMEOUT: Duration = Duration::from_secs(20);

static COUNTER: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
struct Outcome {
    /// Exit status; `None` if the process was ended by a signal.
    code: Option<i32>,
    stdout: String,
    stderr: String,
    /// True if the process exceeded [`RUN_TIMEOUT`] and was killed.
    timed_out: bool,
}

/// A fresh workspace directory, unique per call so parallel tests never
/// share state. Holds an empty `gitconfig` for [`isolate_git`].
fn fresh_workspace(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("silt_wave1_manifest_output_{tag}_{pid}_{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("gitconfig"), "").unwrap();
    dir
}

/// Detach `cmd` (and any `git` it spawns) from the machine's git setup:
/// no system or user configuration, no credential prompt, no repository
/// inherited from the environment of the test runner, and messages in
/// one language.
fn isolate_git(cmd: &mut Command, ws: &Path) {
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", ws.join("gitconfig"))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_COMMON_DIR",
    ] {
        cmd.env_remove(var);
    }
}

/// Run `cmd` to its end, or kill it after [`RUN_TIMEOUT`]. `None` if
/// the program could not be started.
///
/// Output goes to files in the workspace rather than to pipes, so a
/// child that is killed cannot leave the test blocked on a read. The
/// text is returned as the process wrote it, carriage returns included.
fn try_run_with_timeout(cmd: &mut Command, ws: &Path) -> Option<Outcome> {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let out_path = ws.join(format!("stdout_{n}.txt"));
    let err_path = ws.join(format!("stderr_{n}.txt"));
    let out_file = fs::File::create(&out_path).expect("create stdout file");
    let err_file = fs::File::create(&err_path).expect("create stderr file");

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .spawn()
        .ok()?;

    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => break status,
            None if started.elapsed() >= RUN_TIMEOUT => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().expect("wait after kill");
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };

    Some(Outcome {
        code: status.code(),
        stdout: read_output(&out_path),
        stderr: read_output(&err_path),
        timed_out,
    })
}

/// What a process wrote to `path`, byte for byte where it is UTF-8.
fn read_output(path: &Path) -> String {
    let bytes = fs::read(path).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// [`try_run_with_timeout`] for a program that must be there.
fn run_with_timeout(cmd: &mut Command, ws: &Path) -> Outcome {
    try_run_with_timeout(cmd, ws).expect("failed to start the process")
}

/// Run `silt <args>` in `cwd`, with the git checkout cache confined to
/// the workspace `ws`.
fn silt(ws: &Path, cwd: &Path, args: &[&str]) -> Outcome {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_silt"));
    cmd.args(args)
        .current_dir(cwd)
        .env("XDG_CACHE_HOME", ws.join("cache"))
        .env("LOCALAPPDATA", ws.join("cache"));
    isolate_git(&mut cmd, ws);
    run_with_timeout(&mut cmd, ws)
}

/// Is `git` installed? Prints a notice when it is not.
fn git_is_installed(ws: &Path) -> bool {
    let mut cmd = Command::new("git");
    cmd.arg("--version");
    isolate_git(&mut cmd, ws);
    let installed = match try_run_with_timeout(&mut cmd, ws) {
        Some(out) => !out.timed_out && out.code == Some(0),
        None => false,
    };
    if !installed {
        eprintln!("SKIP: `git` is not installed");
    }
    installed
}

// ── Writing packages ──────────────────────────────────────────────────

/// `s` as a TOML basic string. Everything but printable ASCII is
/// written as a `\u` or `\U` escape, so the file itself is plain ASCII
/// and the TOML parser hands silt exactly `s`. The same spelling serves
/// as a quoted key.
fn toml_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ' '..='~' => out.push(c),
            c if (c as u32) <= 0xFFFF => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push_str(&format!("\\U{:08X}", c as u32)),
        }
    }
    out.push('"');
    out
}

/// The text of a manifest: a `[package]` table with the name `name` and
/// the version `0.1.0`, followed by `rest`.
fn manifest(name: &str, rest: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{rest}")
}

/// A `[dependencies]` table with the one line `line`.
fn dependencies(line: &str) -> String {
    format!("\n[dependencies]\n{line}\n")
}

/// Write a package at `dir`: the manifest, and one source file.
fn write_package(dir: &Path, manifest_text: &str, file: &str, body: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("silt.toml"), manifest_text).unwrap();
    fs::write(dir.join("src").join(file), body).unwrap();
}

/// Write an application package at `dir`.
fn write_app(dir: &Path, manifest_text: &str) {
    write_package(dir, manifest_text, "main.silt", "fn main() {}\n");
}

/// Write a valid library package named `name` at `dir`.
fn write_lib(dir: &Path, name: &str) {
    write_package(dir, &manifest(name, ""), "lib.silt", "pub fn one() { 1 }\n");
}

// ── Assertions ────────────────────────────────────────────────────────

/// The invisible and direction-control characters, as ranges of code
/// points with both ends included: Unicode's default-ignorable code
/// points, the interlinear annotation characters and the blank Braille
/// pattern.
const INVISIBLE: [(u32, u32); 18] = [
    (0x00AD, 0x00AD),
    (0x034F, 0x034F),
    (0x061C, 0x061C),
    (0x115F, 0x1160),
    (0x17B4, 0x17B5),
    (0x180B, 0x180F),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x206F),
    (0x2800, 0x2800),
    (0x3164, 0x3164),
    (0xFE00, 0xFE0F),
    (0xFEFF, 0xFEFF),
    (0xFFA0, 0xFFA0),
    (0xFFF0, 0xFFFB),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0000, 0xE0FFF),
];

/// Must silt show `c` as an escape? The display rule, written down
/// independently of the implementation. It is a deny list: a control
/// character, a whitespace character other than the ordinary space, or
/// an invisible or direction-control character. Everything else is
/// printed as it is, punctuation and combining marks of any script
/// included.
fn must_be_escaped(c: char) -> bool {
    let code = c as u32;
    c.is_control()
        || (c.is_whitespace() && c != ' ')
        || INVISIBLE
            .iter()
            .any(|&(first, last)| (first..=last).contains(&code))
}

/// The one scan every test uses: the characters of `output` that are
/// there as they are although silt must show them as escapes. The line
/// feed that ends each line is the only control character allowed.
fn raw_characters(output: &str) -> Vec<String> {
    output
        .chars()
        .filter(|&c| c != '\n' && must_be_escaped(c))
        .map(|c| format!("U+{:04X}", c as u32))
        .collect()
}

/// Assert that the run ended in time, with exit code `code`, without a
/// panic, and without a raw character on stdout or stderr.
fn assert_printable_outcome(out: &Outcome, code: i32, context: &str) {
    assert!(!out.timed_out, "{context}: silt did not finish; {out:?}");
    assert_eq!(
        out.code,
        Some(code),
        "{context}: unexpected exit code; {out:?}"
    );
    assert!(
        !out.stderr.contains("panicked at"),
        "{context}: silt panicked; {out:?}"
    );
    let raw = raw_characters(&out.stderr);
    assert!(
        raw.is_empty(),
        "{context}: stderr holds raw characters {raw:?}; {out:?}"
    );
    let raw = raw_characters(&out.stdout);
    assert!(
        raw.is_empty(),
        "{context}: stdout holds raw characters {raw:?}; {out:?}"
    );
}

/// Assert that the run is a clean failure that shows [`HOSTILE`]
/// escaped, `times` times, within `expected`, and that the value forged
/// no line: the first line is silt's error, and no line starts with the
/// forged words.
fn assert_hostile_value_is_escaped(out: &Outcome, expected: &str, times: usize, context: &str) {
    assert_printable_outcome(out, 1, context);
    assert!(
        expected.contains(HOSTILE_ESCAPED),
        "{context}: the test expects a message without the escaped value: {expected}"
    );
    assert!(
        out.stderr.contains(expected),
        "{context}: expected `{expected}` on stderr; {out:?}"
    );
    // The header and the lines below the snippet: the marks under the
    // snippet repeat the message.
    let shown = out
        .stderr
        .lines()
        .filter(|line| !line.trim_start().starts_with('|'))
        .map(|line| line.matches(HOSTILE_ESCAPED).count())
        .sum::<usize>();
    assert_eq!(
        shown, times,
        "{context}: the escaped value must be shown {times} time(s); {out:?}"
    );
    assert_no_forged_line(out, context);
}

/// Assert that stderr starts with silt's own error line and that no
/// line of it starts with the forged words, indented or not.
fn assert_no_forged_line(out: &Outcome, context: &str) {
    assert!(
        (out.stderr.starts_with("error: ") || out.stderr.starts_with("error[package]: "))
            && !out.stderr.starts_with(FORGED_LINE),
        "{context}: stderr must start with silt's error line; {out:?}"
    );
    for line in out.stderr.lines() {
        assert!(
            !line.trim_start().starts_with(FORGED_LINE),
            "{context}: the value forged the line {line:?}; {out:?}"
        );
    }
}

/// Write an application whose manifest is `manifest_text`, next to a
/// valid library package `dep`, run `silt check` in it, and assert that
/// [`HOSTILE`] is shown escaped within `expected`.
fn assert_check_escapes(tag: &str, manifest_text: &str, expected: &str, times: usize) {
    let ws = fresh_workspace(tag);
    write_lib(&ws.join("dep"), "dep");
    let app = ws.join("app");
    write_app(&app, manifest_text);

    let out = silt(&ws, &app, &["check"]);

    assert_hostile_value_is_escaped(&out, expected, times, tag);
    assert!(
        !app.join("silt.lock").exists(),
        "{tag}: silt must not write a lockfile when it rejects the manifest"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// Write an application without dependencies and the lockfile
/// `lockfile_text`, run `silt check` in it, and assert that [`HOSTILE`]
/// is shown escaped within `expected` and the lockfile is left alone.
fn assert_check_escapes_lockfile(tag: &str, lockfile_text: &str, expected: &str, times: usize) {
    let ws = fresh_workspace(tag);
    let app = ws.join("app");
    write_app(&app, &manifest("app", ""));
    fs::write(app.join("silt.lock"), lockfile_text).unwrap();

    let out = silt(&ws, &app, &["check"]);

    assert_hostile_value_is_escaped(&out, expected, times, tag);
    assert!(
        out.stderr.starts_with("error[package]: invalid lockfile: ")
            && out.stderr.contains(" --> silt.lock:"),
        "{tag}: expected a lockfile error in silt.lock; {out:?}"
    );
    assert_eq!(
        fs::read_to_string(app.join("silt.lock")).unwrap(),
        lockfile_text,
        "{tag}: a rejected lockfile must not be rewritten"
    );
    let _ = fs::remove_dir_all(&ws);
}

// ── 1. Manifest fields ────────────────────────────────────────────────

/// FAILS on the base commit: the key is printed as it is.
#[test]
fn dependency_key_is_escaped() {
    let line = format!("{} = {{ path = \"../dep\" }}", toml_str(HOSTILE));
    assert_check_escapes(
        "dependency_key",
        &manifest("app", &dependencies(&line)),
        &format!("`{HOSTILE_ESCAPED}` is not a valid name"),
        1,
    );
}

/// FAILS on the base commit: the name is printed as it is.
#[test]
fn package_name_is_escaped() {
    let text = format!(
        "[package]\nname = {}\nversion = \"0.1.0\"\n",
        toml_str(HOSTILE)
    );
    assert_check_escapes(
        "package_name",
        &text,
        &format!("`{HOSTILE_ESCAPED}` is not a valid name"),
        1,
    );
}

/// FAILS on the base commit: the version is printed as it is.
#[test]
fn package_version_is_escaped() {
    let text = format!(
        "[package]\nname = \"app\"\nversion = {}\n",
        toml_str(HOSTILE)
    );
    assert_check_escapes(
        "package_version",
        &text,
        &format!("invalid package version `{HOSTILE_ESCAPED}`"),
        1,
    );
}

/// FAILS on the base commit: the unknown key is printed as it is.
#[test]
fn unknown_key_in_a_path_dependency_is_escaped() {
    let line = format!("dep = {{ path = \"../dep\", {} = 1 }}", toml_str(HOSTILE));
    assert_check_escapes(
        "unknown_key_path",
        &manifest("app", &dependencies(&line)),
        &format!("dependency `dep`: unknown key `{HOSTILE_ESCAPED}`"),
        1,
    );
}

/// FAILS on the base commit: the unknown key is printed as it is. The
/// manifest is rejected before git is run.
#[test]
fn unknown_key_in_a_git_dependency_is_escaped() {
    let line = format!(
        "dep = {{ git = \"file:///silt-test-nonexistent/r.git\", branch = \"main\", {} = 1 }}",
        toml_str(HOSTILE)
    );
    assert_check_escapes(
        "unknown_key_git",
        &manifest("app", &dependencies(&line)),
        &format!("dependency `dep`: unknown key `{HOSTILE_ESCAPED}`"),
        1,
    );
}

/// An unknown table at the top level, and an unknown field in
/// `[package]`. The message is the TOML parser's.
/// FAILS on the base commit: the field is printed as it is.
#[test]
fn unknown_manifest_fields_are_escaped() {
    let key = toml_str(HOSTILE);
    let cases = [
        (
            "unknown_top_level",
            manifest("app", &format!("\n[{key}]\na = 1\n")),
        ),
        (
            "unknown_package_field",
            manifest("app", &format!("{key} = 1\n")),
        ),
    ];
    for (tag, text) in cases {
        assert_check_escapes(tag, &text, &format!("unknown field `{HOSTILE_ESCAPED}`"), 1);
    }
}

/// A key given twice is a TOML error, and the parser's message quotes
/// the key. FAILS on the base commit: the key is printed as it is.
#[test]
fn duplicate_manifest_key_is_escaped() {
    let key = toml_str(HOSTILE);
    assert_check_escapes(
        "duplicate_manifest_key",
        &manifest("app", &format!("{key} = 1\n{key} = 2\n")),
        &format!("duplicate key `{HOSTILE_ESCAPED}`"),
        1,
    );
}

/// The value of a `path` dependency that does not exist is shown in the
/// message (checked from the package's directory it resolves to the
/// path as written, so no note says where). FAILS on the base commit:
/// it was printed as it is.
#[test]
fn path_dependency_value_is_escaped() {
    let line = format!("dep = {{ path = {} }}", toml_str(&format!("../{HOSTILE}")));
    assert_check_escapes(
        "path_value",
        &manifest("app", &dependencies(&line)),
        &format!("dependency `dep`: path `../{HOSTILE_ESCAPED}` does not exist"),
        1,
    );
}

/// A `path` dependency that exists but holds no manifest. Unix only:
/// the directory is named by the planted value, and other systems do
/// not allow a line break in a name. FAILS on the base commit.
#[cfg(unix)]
#[test]
fn path_dependency_without_a_manifest_is_escaped() {
    let ws = fresh_workspace("path_no_manifest");
    fs::create_dir_all(ws.join(HOSTILE)).unwrap();
    let line = format!("dep = {{ path = {} }}", toml_str(&format!("../{HOSTILE}")));
    let app = ws.join("app");
    write_app(&app, &manifest("app", &dependencies(&line)));

    let out = silt(&ws, &app, &["check"]);

    assert_hostile_value_is_escaped(
        &out,
        &format!("error[package]: dependency `dep`: `../{HOSTILE_ESCAPED}` is not"),
        1,
        "path_no_manifest",
    );
    assert!(
        out.stderr.contains("is not a silt package"),
        "expected the missing manifest to be reported; {out:?}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// The manifest of a `path` dependency is named by its path, which is
/// made from the `path` value. Unix only, as above. FAILS on the base
/// commit: the path is printed as it is.
#[cfg(unix)]
#[test]
fn path_of_a_dependency_manifest_is_escaped() {
    let ws = fresh_workspace("dep_manifest_path");
    let text = "[package]\nname = \"dep\"\nversion = \"not-a-version\"\n";
    write_package(&ws.join(HOSTILE), text, "lib.silt", "pub fn one() { 1 }\n");
    let line = format!("dep = {{ path = {} }}", toml_str(&format!("../{HOSTILE}")));
    let app = ws.join("app");
    write_app(&app, &manifest("app", &dependencies(&line)));

    let out = silt(&ws, &app, &["check"]);

    assert_hostile_value_is_escaped(
        &out,
        &format!("--> ../{HOSTILE_ESCAPED}/silt.toml:3:11"),
        1,
        "dep_manifest_path",
    );
    let _ = fs::remove_dir_all(&ws);
}

/// Only the manifest of a dependency's dependency carries the value;
/// the package being worked on and its direct dependency are clean.
/// Every subcommand that resolves dependencies shows it escaped. FAILS
/// on the base commit.
#[test]
fn value_in_a_transitive_manifest_is_escaped() {
    for subcommand in ["check", "run", "disasm", "update"] {
        let ws = fresh_workspace("transitive");
        let inner_text = format!(
            "[package]\nname = \"inner\"\nversion = {}\n",
            toml_str(HOSTILE)
        );
        write_package(
            &ws.join("inner"),
            &inner_text,
            "lib.silt",
            "pub fn one() { 1 }\n",
        );
        let outer_deps = dependencies("inner = { path = \"../inner\" }");
        write_package(
            &ws.join("outer"),
            &manifest("outer", &outer_deps),
            "lib.silt",
            "pub fn two() { 2 }\n",
        );
        let app = ws.join("app");
        let app_deps = dependencies("outer = { path = \"../outer\" }");
        write_app(&app, &manifest("app", &app_deps));

        let out = silt(&ws, &app, &[subcommand]);

        let context = format!("silt {subcommand} (transitive)");
        assert_hostile_value_is_escaped(
            &out,
            &format!("invalid package version `{HOSTILE_ESCAPED}`"),
            1,
            &context,
        );
        assert!(
            out.stderr.starts_with("error[package]: invalid manifest: ")
                && out.stderr.contains(" --> ../inner/silt.toml:3:11"),
            "{context}: the error must point at the manifest of `inner`; {out:?}"
        );
        let _ = fs::remove_dir_all(&ws);
    }
}

/// A `branch`, `tag` or `rev` that holds characters the earlier list
/// let through. The repository is a local path that does not exist, so
/// resolution fails at once, with or without git installed. FAILS on
/// the base commit: the characters are printed as they are.
#[test]
fn ref_value_with_once_missed_characters_is_escaped() {
    let url = "file:///silt-test-nonexistent/remote.git";
    let keys = ["branch", "tag", "rev"];
    let chars = ONCE_MISSED_INVISIBLE.into_iter().chain(UNUSUAL_SPACES);
    // Every character once; the three keys take turns. The display
    // rule's unit tests cover every character in every message.
    for (i, c) in chars.enumerate() {
        let key = keys[i % keys.len()];
        let ws = fresh_workspace("ref_value");
        let value = format!("main{c}x");
        let line = format!(
            "remote = {{ git = \"{url}\", {key} = {} }}",
            toml_str(&value)
        );
        let app = ws.join("app");
        write_app(&app, &manifest("app", &dependencies(&line)));

        let out = silt(&ws, &app, &["check"]);

        let context = format!("{key} with U+{:04X}", c as u32);
        assert_printable_outcome(&out, 1, &context);
        // A rev that is not a commit id is the manifest's error; a
        // branch or a tag reaches git.
        let (first, shown) = if key == "rev" {
            (
                "error[package]: invalid manifest: ",
                format!("got `main\\u{{{:x}}}x`", c as u32),
            )
        } else {
            (
                "error[package]: git dependency ",
                format!("{key} = `main\\u{{{:x}}}x`", c as u32),
            )
        };
        assert!(
            out.stderr.starts_with(first) && out.stderr.contains(&shown),
            "{context}: expected `{shown}` on stderr; {out:?}"
        );
        let _ = fs::remove_dir_all(&ws);
    }
}

// ── 1b. Lockfile fields ───────────────────────────────────────────────

/// The name of a package is quoted in every message about its entry.
/// FAILS on the base commit: the name is printed as it is.
#[test]
fn lockfile_package_name_is_escaped() {
    let name = toml_str(HOSTILE);
    let url = "git = \"file:///silt-test-nonexistent/r.git\"";
    let cases = [
        ("lock_missing_version", String::new(), "missing `version`"),
        (
            "lock_source_not_a_table",
            "version = \"0.1.0\"\nsource = 1\n".to_string(),
            "`source` must be a table",
        ),
        (
            "lock_git_without_rev",
            format!("version = \"0.1.0\"\nsource = {{ {url} }}\n"),
            "git source missing `rev`",
        ),
        (
            "lock_git_without_checksum",
            format!("version = \"0.1.0\"\nsource = {{ {url}, rev = \"{FULL_REV}\" }}\n"),
            "has a git source but no checksum",
        ),
        (
            "lock_branch_and_tag",
            format!(
                "version = \"0.1.0\"\n\
                 source = {{ {url}, rev = \"{FULL_REV}\", branch = \"a\", tag = \"b\" }}\n"
            ),
            "git source has both `branch` and `tag`",
        ),
        (
            "lock_unrecognized_source",
            "version = \"0.1.0\"\nsource = { other = 1 }\n".to_string(),
            "source is unrecognized",
        ),
    ];
    for (tag, rest, problem) in cases {
        let lockfile = format!("version = 1\n\n[[package]]\nname = {name}\n{rest}");
        assert_check_escapes_lockfile(
            tag,
            &lockfile,
            &format!("[[package]] `{HOSTILE_ESCAPED}` {problem}"),
            1,
        );
    }
}

/// A `rev` that is not a commit id is quoted next to the name of its
/// package. FAILS on the base commit: the name is printed as it is (the
/// `rev` itself was escaped already).
#[test]
fn lockfile_rev_is_escaped() {
    let lockfile = format!(
        "version = 1\n\n[[package]]\nname = {name}\nversion = \"0.1.0\"\n\
         source = {{ git = \"file:///silt-test-nonexistent/r.git\", rev = {rev} }}\n\
         checksum = \"sha256:0\"\n",
        name = toml_str(HOSTILE),
        rev = toml_str(HOSTILE),
    );
    assert_check_escapes_lockfile(
        "lock_rev",
        &lockfile,
        &format!(
            "[[package]] `{HOSTILE_ESCAPED}` git source has invalid `rev` `{HOSTILE_ESCAPED}`"
        ),
        2,
    );
}

/// A key given twice is a TOML error, and the parser's message quotes
/// the key. FAILS on the base commit: the key is printed as it is, in
/// the message and in the quoted line of the file.
#[test]
fn duplicate_lockfile_key_is_escaped() {
    let key = toml_str(HOSTILE);
    let lockfile = format!("version = 1\n{key} = 1\n{key} = 2\n");
    assert_check_escapes_lockfile(
        "lock_duplicate_key",
        &lockfile,
        &format!("duplicate key `{HOSTILE_ESCAPED}`"),
        1,
    );
}

/// A lockfile that is not TOML: the line the parser stops at holds an
/// escape character and U+202E as they are. The error points at the
/// position, gives the parser's message on the parser's two lines, and
/// shows the line of the file by the display rule. FAILS on the base
/// commit: the line is quoted as it is.
#[test]
fn lockfile_syntax_error_does_not_quote_the_file() {
    let ws = fresh_workspace("lock_syntax");
    let app = ws.join("app");
    write_app(&app, &manifest("app", ""));
    let lockfile = "version = 1\n\n[[package]]\nname = oops\u{1b}[2K\u{202e} error: FORGED\n";
    fs::write(app.join("silt.lock"), lockfile).unwrap();

    let out = silt(&ws, &app, &["check"]);

    assert_printable_outcome(&out, 1, "lock_syntax");
    assert_no_forged_line(&out, "lock_syntax");
    assert!(
        out.stderr
            .contains("name = oops\\u{1b}[2K\\u{202e} error: FORGED"),
        "the line of the file must be shown escaped; {out:?}"
    );
    let lines: Vec<&str> = out.stderr.lines().collect();
    assert_eq!(
        lines[0], "error[package]: invalid lockfile: invalid string",
        "expected a lockfile error with the parser's first line; {out:?}"
    );
    assert_eq!(
        lines[1], " --> silt.lock:4:8",
        "expected the position; {out:?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("  = note: expected ")),
        "expected the parser's second line; {out:?}"
    );
    assert_eq!(
        fs::read_to_string(app.join("silt.lock")).unwrap(),
        lockfile,
        "a rejected lockfile must not be rewritten"
    );
    let _ = fs::remove_dir_all(&ws);
}

// ── 1d. The TOML parser's own line breaks ─────────────────────────────

/// A manifest with a syntax error, which the parser reports on two
/// lines.
const SYNTAX_ERROR: &str = "[package]\nname = oops\nversion = \"0.1.0\"\n";

/// The parser separates the parts of its message by line breaks, and
/// those are kept. GUARD against the base commit, which passes; FAILS
/// on the first version of this fix, which put the message on one line
/// with a `\n` in it.
#[test]
fn manifest_syntax_error_keeps_the_lines_of_the_parser() {
    let ws = fresh_workspace("manifest_syntax");
    let app = ws.join("app");
    write_app(&app, SYNTAX_ERROR);

    let out = silt(&ws, &app, &["check"]);

    assert_printable_outcome(&out, 1, "manifest_syntax");
    let lines: Vec<&str> = out.stderr.lines().collect();
    assert_eq!(
        lines[0], "error[package]: invalid manifest: invalid string",
        "expected the parser's first line; {out:?}"
    );
    assert_eq!(lines[1], " --> silt.toml:2:8", "{out:?}");
    assert!(
        lines.last().unwrap().starts_with("  = note: expected "),
        "expected the parser's second line as a note; {out:?}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// The parser's message also quotes keys of the file, and a key written
/// with an escape sequence can hold a line break. The message does not
/// tell such a line break from the parser's own, so for a file that
/// holds a backslash or a multi-line string the whole message is one
/// line. Here the backslash is in a comment. FAILS on the base commit,
/// which prints two lines.
#[test]
fn manifest_syntax_error_is_one_line_if_a_value_can_hold_a_line_break() {
    for (tag, first_line) in [
        ("backslash", "# a note with a backslash: \\\n"),
        ("basic", "# a note with three quotation marks: \"\"\"\n"),
        ("literal", "# a note with three quotation marks: '''\n"),
    ] {
        let ws = fresh_workspace(tag);
        let app = ws.join("app");
        write_app(&app, &format!("{first_line}{SYNTAX_ERROR}"));

        let out = silt(&ws, &app, &["check"]);

        assert_printable_outcome(&out, 1, tag);
        assert!(
            out.stderr
                .starts_with("error[package]: invalid manifest: invalid string\\nexpected "),
            "{tag}: expected the parser's message on one line; {out:?}"
        );
        assert!(
            !out.stderr.contains("= note:"),
            "{tag}: the message must not go on; {out:?}"
        );
        let _ = fs::remove_dir_all(&ws);
    }
}

// ── 1e. What a reader can see is printed as it is ─────────────────────

/// Names as directories have them: one with an en dash, one with a
/// decomposed accent (`e` followed by U+0301, the way macOS stores it),
/// and one in Han characters.
const VISIBLE_NAMES: [&str; 3] = ["Projekte \u{2013} 2024", "cafe\u{301}", "\u{65e5}\u{672c}"];

/// GUARD against the base commit, which passes. FAILS on the first
/// version of this fix, which showed the dash and the accent as
/// escapes.
#[test]
fn visible_characters_in_a_path_value_are_printed_as_they_are() {
    let ws = fresh_workspace("visible_path_value");
    let app = ws.join("app");
    let value = format!("../{}", VISIBLE_NAMES.join("/"));
    let line = format!("dep = {{ path = {} }}", toml_str(&value));
    write_app(&app, &manifest("app", &dependencies(&line)));

    let out = silt(&ws, &app, &["check"]);

    assert_printable_outcome(&out, 1, "visible_path_value");
    assert!(
        out.stderr
            .starts_with("error[package]: dependency `dep`: path `../Projekte"),
        "expected the missing dependency to be reported; {out:?}"
    );
    for name in VISIBLE_NAMES {
        assert!(
            out.stderr.contains(name),
            "expected {name:?} as it is on stderr; {out:?}"
        );
    }
    // The snippet shows the file's text, where TOML escapes are the
    // file's own; the message and the note show the decoded path.
    for line in out.stderr.lines().filter(|l| !l.contains(" | ")) {
        assert!(
            !line.contains("\\u{"),
            "nothing in this path is to be shown as an escape: {line:?}; {out:?}"
        );
    }
    let _ = fs::remove_dir_all(&ws);
}

/// The same for the path of the manifest itself: the package lives in
/// a directory with such a name. GUARD against the base commit, which
/// passes. FAILS on the first version of this fix.
#[test]
fn visible_characters_in_the_path_of_a_manifest_are_printed_as_they_are() {
    let ws = fresh_workspace("visible_manifest_path");
    let dir_name = VISIBLE_NAMES.join(" ");
    let app = ws.join(&dir_name).join("app");
    write_app(
        &app,
        "[package]\nname = \"app\"\nversion = \"not-a-version\"\n",
    );

    // From the workspace, the manifest is named by a path through the
    // directory.
    let entry = format!("{dir_name}/app/src/main.silt");
    let out = silt(&ws, &ws, &["check", &entry]);

    assert_printable_outcome(&out, 1, "visible_manifest_path");
    assert!(
        out.stderr.starts_with(
            "error[package]: invalid manifest: invalid package version `not-a-version`: "
        ) && out
            .stderr
            .contains(&format!(" --> {dir_name}/app/silt.toml:3:11")),
        "expected the manifest error with the directory name as it is; {out:?}"
    );
    assert!(
        !out.stderr.contains("\\u{"),
        "nothing in this path is to be shown as an escape; {out:?}"
    );
    let _ = fs::remove_dir_all(&ws);
}

// ── 1c. `silt add` ────────────────────────────────────────────────────

/// `silt add` quotes its arguments in its errors. FAILS on the base
/// commit: each is printed as it is.
#[test]
fn silt_add_escapes_its_arguments() {
    let hostile_path = format!("../{HOSTILE}");
    let hostile_flag = format!("--{HOSTILE}");
    let cases: [(&str, Vec<&str>, String); 4] = [
        (
            "add_name",
            vec!["add", HOSTILE, "--path", "../dep"],
            format!("silt add: `{HOSTILE_ESCAPED}` is not a valid name"),
        ),
        (
            "add_path",
            vec!["add", "dep", "--path", hostile_path.as_str()],
            format!("dependency `dep`: path `../{HOSTILE_ESCAPED}` does not exist"),
        ),
        (
            "add_extra_argument",
            vec!["add", "dep", HOSTILE, "--path", "../dep"],
            format!("silt add: unexpected extra argument '{HOSTILE_ESCAPED}'"),
        ),
        (
            "add_unknown_flag",
            vec!["add", "dep", hostile_flag.as_str()],
            format!("silt add: unknown flag '--{HOSTILE_ESCAPED}'"),
        ),
    ];
    for (tag, args, expected) in cases {
        let ws = fresh_workspace(tag);
        write_lib(&ws.join("dep"), "dep");
        let app = ws.join("app");
        write_app(&app, &manifest("app", ""));
        let manifest_before = fs::read_to_string(app.join("silt.toml")).unwrap();

        let out = silt(&ws, &app, &args);

        assert_printable_outcome(&out, 1, tag);
        assert_no_forged_line(&out, tag);
        assert!(
            out.stderr.contains(&expected) && out.stderr.contains(HOSTILE_ESCAPED),
            "{tag}: expected `{expected}` and the escaped value on stderr; {out:?}"
        );
        let lines: Vec<&str> = out.stderr.lines().collect();
        if tag == "add_unknown_flag" {
            assert_eq!(
                lines.len(),
                2,
                "{tag}: expected the error and the usage line; {out:?}"
            );
            assert_eq!(lines[1], "Run 'silt add --help' for usage.", "{out:?}");
        } else if tag != "add_path" {
            // (The path is judged as silt.toml's entries are: a
            // diagnostic at the entry silt add would write.)
            assert_eq!(lines.len(), 1, "{tag}: the error must be one line; {out:?}");
        }
        assert_eq!(
            fs::read_to_string(app.join("silt.toml")).unwrap(),
            manifest_before,
            "{tag}: the manifest must not be touched"
        );
        let _ = fs::remove_dir_all(&ws);
    }
}

/// The line `silt add` prints on success quotes the path as it was
/// given: a letter with a diacritic and an en dash as they are, an em
/// space and U+202E as escapes. FAILS on the base commit, which prints
/// the space and U+202E as they are, and on the first version of this
/// fix, which escaped the dash.
#[test]
fn silt_add_escapes_its_summary() {
    let ws = fresh_workspace("add_summary");
    let dep_dir = "caf\u{e9} \u{2013} d\u{2003}e\u{202e}p";
    write_lib(&ws.join(dep_dir), "dep");
    let app = ws.join("app");
    write_app(&app, &manifest("app", ""));

    let path = format!("../{dep_dir}");
    let out = silt(&ws, &app, &["add", "dep", "--path", path.as_str()]);

    assert_printable_outcome(&out, 0, "add_summary");
    assert!(
        out.stdout.starts_with("Added dependency 'dep' (path = \"")
            && out
                .stdout
                .contains("caf\u{e9} \u{2013} d\\u{2003}e\\u{202e}p\")"),
        "expected the summary with the visible characters as they are and the others \
         escaped; {out:?}"
    );
    // The manifest and the lockfile hold the path itself.
    let written = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert!(
        written.contains(dep_dir),
        "the manifest must hold the path as it was given:\n{written}"
    );
    let lock = fs::read_to_string(app.join("silt.lock")).expect("silt.lock was written");
    assert!(
        lock.contains("name = \"dep\"") && lock.contains(dep_dir),
        "the lockfile must pin the dependency:\n{lock}"
    );
    let _ = fs::remove_dir_all(&ws);
}

// ── 2. The git URL rule ───────────────────────────────────────────────

const RULE_SPACE: &str = "must not contain whitespace or control characters";
const RULE_INVISIBLE: &str = "must not contain invisible or bidirectional formatting characters";
const RULE_NON_ASCII: &str = "must not contain non-ASCII characters other than letters and digits";

/// The network forms, as prefixes of a repository name.
const NETWORK_FORMS: [&str; 6] = [
    "https://example.invalid/team/",
    "http://127.0.0.1:1/team/",
    "ssh://git@example.invalid/team/",
    "git://example.invalid/team/",
    "git@example.invalid:team/",
    "example.invalid:team/",
];

/// The local forms, as prefixes of a repository name.
const LOCAL_FORMS: [&str; 4] = [
    "file:///silt-test-nonexistent/",
    "/silt-test-nonexistent/",
    "./silt-test-nonexistent/",
    "../silt-test-nonexistent/",
];

/// Ask silt whether it accepts `url` as the `git` value of a
/// dependency, without git being run: `silt remove <name>` loads the
/// manifest, and stops when `<name>` is not a declared dependency.
fn validate_url(url: &str) -> Outcome {
    let ws = fresh_workspace("url");
    let app = ws.join("app");
    let line = format!("remote = {{ git = {}, branch = \"main\" }}", toml_str(url));
    write_app(&app, &manifest("app", &dependencies(&line)));
    let out = silt(&ws, &app, &["remove", "zzz_not_declared"]);
    assert!(
        !app.join("silt.lock").exists() && !ws.join("cache").exists(),
        "the URL check must not resolve anything; url={url:?} {out:?}"
    );
    let _ = fs::remove_dir_all(&ws);
    out
}

fn assert_url_accepted(url: &str) {
    let out = validate_url(url);
    let context = format!("git URL {url:?}");
    assert!(!out.timed_out, "{context}: silt did not finish; {out:?}");
    assert_eq!(out.code, Some(1), "{context}: {out:?}");
    assert!(
        out.stderr
            .contains("no dependency 'zzz_not_declared' in silt.toml")
            && !out.stderr.contains("invalid"),
        "{context}: the URL must be accepted; {out:?}"
    );
}

/// How silt shows `c`: as an escape if it must be escaped, else as it
/// is.
fn shown(c: char) -> String {
    if must_be_escaped(c) {
        format!("\\u{{{:x}}}", c as u32)
    } else {
        c.to_string()
    }
}

/// `url`, a refused value, as a message shows it: what stands after its
/// `//` up to its last `@` is `***`; in git's short form, all of it before
/// its last `@`, a user alone too.
fn without_userinfo(url: &str) -> String {
    let Some(at) = url.find("//") else {
        let local = url.starts_with('/') || url.starts_with("./") || url.starts_with("../");
        return match url.rfind('@') {
            Some(last) if last > 0 && !local => format!("***{}", &url[last..]),
            _ => url.to_string(),
        };
    };
    let start = at + 2;
    let authority = &url[start..];
    let end = authority.find([' ', '\t', '\n']).unwrap_or(authority.len());
    match authority[..end].rfind('@') {
        Some(last) if last > 0 => format!("{}***{}", &url[..start], &authority[last..]),
        _ => url.to_string(),
    }
}

/// Assert that `url` is rejected by `rule`, and that the message shows
/// the URL: a character that must be escaped as an escape, every other
/// character as it is.
fn assert_url_rejected(url: &str, rule: &str) {
    let out = validate_url(url);
    let context = format!("git URL {url:?}");
    assert_printable_outcome(&out, 1, &context);
    assert!(
        out.stderr.starts_with("error[package]: invalid manifest: "),
        "{context}: the URL must be rejected; {out:?}"
    );
    let shown_url: String = without_userinfo(url).chars().map(shown).collect();
    let expected = format!("dependency `remote`: invalid git URL `{shown_url}`: {rule}");
    assert!(
        out.stderr
            .lines()
            .next()
            .is_some_and(|l| l.contains(&expected)),
        "{context}: expected `{expected}` on the first line; {out:?}"
    );
}

// The tables below run one process per URL, so they do not cross every
// character with every form: each form is met, and each character is
// met in a network form and in a local form. The unit tests of the rule
// in `src/git.rs` cross all of them.

/// GUARD: passes on the base commit and with the fix. An ordinary URL
/// of every form, and letters and digits of several scripts in every
/// form: a Latin letter with a diacritic, Cyrillic, Han, and an
/// Arabic-Indic digit.
#[test]
fn git_url_table_accepted_in_every_form() {
    let names = ["pkg", "caf\u{e9}_\u{43f}\u{440}_\u{65e5}\u{672c}_v\u{661}"];
    for form in NETWORK_FORMS.into_iter().chain(LOCAL_FORMS) {
        for name in names {
            assert_url_accepted(&format!("{form}{name}.git"));
        }
    }
}

/// GUARD: passes on the base commit and with the fix. Directory names
/// hold letters of any script, spaces and punctuation, so the local
/// forms accept all three.
#[test]
fn git_url_table_accepted_in_local_forms() {
    let punctuation: String = NON_ASCII_PUNCTUATION.into_iter().collect();
    for form in LOCAL_FORMS {
        assert_url_accepted(&format!("{form}caf\u{e9}/pkg.git"));
        assert_url_accepted(&format!("{form}my repos/pkg.git"));
        assert_url_accepted(&format!("{form}a{punctuation}b/pkg.git"));
    }
}

/// An invisible or direction-control character is rejected in the
/// network forms and in the local forms. FAILS on the base commit:
/// these characters were accepted.
#[test]
fn git_url_table_rejects_invisible_characters() {
    // Every character, in a network form and in a local form.
    for c in ONCE_MISSED_INVISIBLE {
        assert!(must_be_escaped(c), "U+{:04X}", c as u32);
        assert_url_rejected(
            &format!("https://example.invalid/a{c}b.git"),
            RULE_INVISIBLE,
        );
        assert_url_rejected(
            &format!("file:///silt-test-nonexistent/a{c}b.git"),
            RULE_INVISIBLE,
        );
    }
    // Every form; the characters take turns.
    let forms = NETWORK_FORMS.into_iter().chain(LOCAL_FORMS);
    for (i, form) in forms.enumerate() {
        let c = ONCE_MISSED_INVISIBLE[i % ONCE_MISSED_INVISIBLE.len()];
        assert_url_rejected(&format!("{form}a{c}b.git"), RULE_INVISIBLE);
    }
    // In the host.
    let c = ONCE_MISSED_INVISIBLE[0];
    assert_url_rejected(
        &format!("https://exam{c}ple.invalid/pkg.git"),
        RULE_INVISIBLE,
    );
}

/// A space other than U+0020 is rejected in every form. These URLs
/// were rejected before, but FAIL on the base commit all the same: the
/// space was echoed as it is.
#[test]
fn git_url_table_rejects_unusual_spaces_in_every_form() {
    let forms = NETWORK_FORMS.into_iter().chain(LOCAL_FORMS);
    for (i, form) in forms.enumerate() {
        let c = UNUSUAL_SPACES[i % UNUSUAL_SPACES.len()];
        assert!(must_be_escaped(c), "U+{:04X}", c as u32);
        assert_url_rejected(&format!("{form}a{c}b.git"), RULE_SPACE);
    }
}

/// Punctuation, symbols and combining marks outside ASCII are rejected
/// in the network forms, and the message shows them as they are: a
/// reader can see them. FAILS on the base commit, which accepted them,
/// and on the first version of this fix, which showed them as escapes.
#[test]
fn git_url_table_rejects_non_ascii_punctuation_in_network_forms() {
    // The punctuation, and a combining acute accent.
    let chars: Vec<char> = NON_ASCII_PUNCTUATION
        .into_iter()
        .chain(['\u{301}'])
        .collect();
    for c in &chars {
        assert!(!must_be_escaped(*c), "U+{:04X}", *c as u32);
    }
    for (i, form) in NETWORK_FORMS.into_iter().enumerate() {
        let c = chars[i % chars.len()];
        assert_url_rejected(&format!("{form}a{c}b.git"), RULE_NON_ASCII);
    }
}

/// An ordinary space stays rejected in the network forms. GUARD: passes
/// on the base commit and with the fix.
#[test]
fn git_url_table_rejects_a_space_in_network_forms() {
    for form in NETWORK_FORMS {
        let out = validate_url(&format!("{form}my repos/pkg.git"));
        let context = format!("{form}my repos/pkg.git");
        assert_printable_outcome(&out, 1, &context);
        assert!(
            out.stderr.contains("invalid git URL") && out.stderr.contains(RULE_SPACE),
            "{context}: a space must be rejected; {out:?}"
        );
    }
}

/// The error for a URL with a scheme silt does not accept names the
/// schemes to use instead. FAILS on the base commit: the error only
/// listed the accepted forms.
#[test]
fn unaccepted_scheme_names_the_replacement() {
    for (url, scheme) in [
        ("git+ssh://example.invalid/pkg.git", "`git+ssh://`"),
        ("ftp://example.invalid/pkg.git", "`ftp://`"),
    ] {
        let out = validate_url(url);
        assert_printable_outcome(&out, 1, url);
        assert!(
            out.stderr.contains("is not a recognised git URL form")
                && out
                    .stderr
                    .contains(&format!("the scheme {scheme} is not accepted"))
                && out.stderr.contains("use `ssh://` or `https://` instead"),
            "{url}: the error must name the replacement; {out:?}"
        );
    }
}

// ── 3. git's own output ───────────────────────────────────────────────

/// What every line of git's output starts with, as a line of a message.
const GIT_LINE: &str = "  git: ";

/// What a line of git's output starts with as a diagnostic's note, after
/// `= note: `: the mark without the indent.
const GIT_NOTE: &str = "git: ";

/// Assert that `stderr` is one line of silt's, starting with `first`
/// and showing the git command as it was run, followed by at least two
/// lines of git's, each one marked. A diagnostic's place (the `-->` line
/// and the snippet) may come between, git's lines may be its notes, and
/// the last note may say that `silt add` left silt.toml as it was.
fn assert_git_output_is_marked(out: &Outcome, first: &str, command: &str, context: &str) {
    assert_printable_outcome(out, 1, context);
    let lines: Vec<&str> = out.stderr.lines().collect();
    assert!(
        lines.len() >= 3,
        "{context}: expected silt's line and at least two lines of git's; {out:?}"
    );
    assert!(
        lines[0].starts_with(first),
        "{context}: expected the first line to start with `{first}`; {out:?}"
    );
    assert!(
        lines[0].contains(command),
        "{context}: expected the command `{command}` on the first line; {out:?}"
    );
    let is_place = |line: &str| {
        line.starts_with(" --> ")
            || line
                .trim_start()
                .trim_start_matches(|c: char| c.is_ascii_digit())
                .trim_start()
                .starts_with('|')
    };
    let mut marked = 0;
    let restored = |line: &str| line == "  = note: silt add left silt.toml as it was";
    for line in lines[1..].iter().filter(|l| !is_place(l) && !restored(l)) {
        // An empty line of git's is the mark alone, without its
        // trailing space.
        let mark = match line.strip_prefix("  = note: ") {
            Some(note) => note.starts_with(GIT_NOTE) || note == GIT_NOTE.trim_end(),
            None => line.starts_with(GIT_LINE) || *line == GIT_LINE.trim_end(),
        };
        assert!(
            mark,
            "{context}: the line {line:?} of git's output is not marked; {out:?}"
        );
        marked += 1;
    }
    assert!(
        marked >= 2,
        "{context}: expected two lines of git's; {out:?}"
    );
}

/// git fails on a repository that does not exist, and says so on
/// several lines. FAILS on the base commit: only the first of git's
/// lines was marked, and the command was shown without
/// `-c protocol.ext.allow=never`.
#[test]
fn every_line_of_git_output_is_marked() {
    let url = "file:///silt-test-nonexistent/remote.git";
    for subcommand in ["check", "run", "update"] {
        let ws = fresh_workspace("git_output");
        if !git_is_installed(&ws) {
            let _ = fs::remove_dir_all(&ws);
            return;
        }
        let app = ws.join("app");
        let line = format!("remote = {{ git = \"{url}\", branch = \"main\" }}");
        write_app(&app, &manifest("app", &dependencies(&line)));

        let out = silt(&ws, &app, &[subcommand]);

        assert_git_output_is_marked(
            &out,
            &format!(
                "error[package]: git dependency `remote` (`{url}`, branch = `main`): \
                 git command failed"
            ),
            &format!("`git -c protocol.ext.allow=never ls-remote -- {url} refs/heads/main`"),
            &format!("silt {subcommand}"),
        );
        let _ = fs::remove_dir_all(&ws);
    }
}

/// The same through `silt add`. FAILS on the base commit.
#[test]
fn every_line_of_git_output_is_marked_by_silt_add() {
    let url = "file:///silt-test-nonexistent/remote.git";
    let ws = fresh_workspace("git_output_add");
    if !git_is_installed(&ws) {
        let _ = fs::remove_dir_all(&ws);
        return;
    }
    let app = ws.join("app");
    write_app(&app, &manifest("app", ""));
    let manifest_before = fs::read_to_string(app.join("silt.toml")).unwrap();

    let args = ["add", "remote", "--git", url, "--branch", "main"];
    let out = silt(&ws, &app, &args);

    assert_git_output_is_marked(
        &out,
        &format!(
            "error[package]: git dependency `remote` (`{url}`, branch = `main`): \
             git command failed"
        ),
        &format!("`git -c protocol.ext.allow=never ls-remote -- {url} refs/heads/main`"),
        "silt add",
    );
    assert_eq!(
        fs::read_to_string(app.join("silt.toml")).unwrap(),
        manifest_before,
        "silt add: the manifest must not be touched"
    );
    let _ = fs::remove_dir_all(&ws);
}

// ── 4. Real use still works ───────────────────────────────────────────

/// Run `git <args>` in `cwd` for fixture setup, with a fixed identity
/// so the commit does not depend on the machine's git configuration.
/// Returns trimmed stdout.
#[cfg(unix)]
fn git(ws: &Path, cwd: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "user.name=silt tests"])
        .args(["-c", "user.email=tests@silt.local"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(cwd);
    isolate_git(&mut cmd, ws);
    let out = run_with_timeout(&mut cmd, ws);
    assert!(
        !out.timed_out && out.code == Some(0),
        "git {args:?} failed; {out:?}"
    );
    out.stdout.trim().to_string()
}

/// GUARD: passes on the base commit and with the fix. A repository in a
/// directory whose name holds a letter outside ASCII, a space and an en
/// dash resolves, locks and runs, addressed as a `file://` URL, as an
/// absolute path and as a relative path.
///
/// Unix only: the fixture spells the URL from an absolute Unix path.
#[cfg(unix)]
#[test]
fn repository_in_a_directory_with_punctuation_resolves() {
    let dir_name = "caf\u{e9} \u{2013} repo";
    for form in ["file", "absolute", "relative"] {
        let ws = fresh_workspace("real_repo");
        if !git_is_installed(&ws) {
            let _ = fs::remove_dir_all(&ws);
            return;
        }
        // The workspace's own path is part of the URL, so it has to be
        // one the rule accepts.
        let ws_text = ws.display().to_string();
        if ws_text
            .chars()
            .any(|c| must_be_escaped(c) || c.is_whitespace())
        {
            eprintln!("SKIP: the temporary directory's path is not a valid git URL: {ws_text:?}");
            let _ = fs::remove_dir_all(&ws);
            return;
        }

        let repo = ws.join(dir_name);
        write_lib(&repo, "locallib");
        fs::write(
            repo.join("src").join("lib.silt"),
            "pub fn answer() { 42 }\n",
        )
        .unwrap();
        git(&ws, &repo, &["init", "--quiet"]);
        git(&ws, &repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git(&ws, &repo, &["add", "."]);
        git(&ws, &repo, &["commit", "--quiet", "-m", "initial"]);
        let head = git(&ws, &repo, &["rev-parse", "HEAD"]);

        let url = match form {
            "file" => format!("file://{}", repo.display()),
            "absolute" => repo.display().to_string(),
            _ => format!("../{dir_name}"),
        };
        let app = ws.join("app");
        let line = format!(
            "locallib = {{ git = {}, branch = \"main\" }}",
            toml_str(&url)
        );
        write_package(
            &app,
            &manifest("app", &dependencies(&line)),
            "main.silt",
            "import locallib\nfn main() { println(locallib.answer()) }\n",
        );

        let check = silt(&ws, &app, &["check"]);
        assert_printable_outcome(&check, 0, &format!("silt check, git = {url:?}"));
        let lock = fs::read_to_string(app.join("silt.lock")).expect("silt.lock was written");
        assert!(
            lock.contains(&format!("rev = \"{head}\"")) && lock.contains(dir_name),
            "the lockfile must pin `{head}` and record the URL {url:?}:\n{lock}"
        );

        let run = silt(&ws, &app, &["run"]);
        assert_printable_outcome(&run, 0, &format!("silt run, git = {url:?}"));
        assert_eq!(run.stdout.trim(), "42", "{run:?}");

        let _ = fs::remove_dir_all(&ws);
    }
}

// ── 5. A lockfile silt writes is a lockfile silt reads ────────────────

/// A path dependency whose version has a build part (what follows `+`)
/// that is not made of ASCII letters, digits, `-` and `.`. The version
/// is rejected when the dependency's manifest is loaded, with the value
/// shown escaped, and no lockfile is written; a second run says the
/// same. FAILS on the base commit and on the first version of this fix:
/// both ignored what follows `+`, locked the version, and with U+007F
/// in it wrote a `silt.lock` that the second run could not read.
#[test]
fn version_with_a_malformed_build_part_is_rejected() {
    for (tag, build, shown_build) in [
        ("build_delete", "a\u{7f}b", "a\\u{7f}b"),
        ("build_line_break", "a\nerror: FORGED", "a\\nerror: FORGED"),
        ("build_underscore", "a_b", "a_b"),
        ("build_empty", "", ""),
    ] {
        let ws = fresh_workspace(tag);
        let version = format!("1.0.0+{build}");
        let dep_text = format!(
            "[package]\nname = \"dep\"\nversion = {}\n",
            toml_str(&version)
        );
        write_package(
            &ws.join("dep"),
            &dep_text,
            "lib.silt",
            "pub fn one() { 1 }\n",
        );
        let app = ws.join("app");
        let deps = dependencies("dep = { path = \"../dep\" }");
        write_app(&app, &manifest("app", &deps));

        for run in 1..=2 {
            let out = silt(&ws, &app, &["check"]);

            let context = format!("{tag}, run {run}");
            assert_printable_outcome(&out, 1, &context);
            assert_no_forged_line(&out, &context);
            let expected = format!(
                "error[package]: invalid manifest: invalid package version `1.0.0+{shown_build}`: "
            );
            assert!(
                out.stderr.starts_with(&expected)
                    && out.stderr.contains(" --> ../dep/silt.toml:3:"),
                "{context}: expected `{expected}` at the dependency's manifest; {out:?}"
            );
            assert!(
                !app.join("silt.lock").exists(),
                "{context}: silt must not write a lockfile when it rejects a manifest"
            );
        }
        let _ = fs::remove_dir_all(&ws);
    }
}

/// GUARD: passes on the base commit, on the first version of this fix
/// and with the fix. A version with a pre-release part and a build part
/// as semver has them is locked, and the lockfile is read back.
#[test]
fn version_with_a_build_part_is_locked_and_read_back() {
    let ws = fresh_workspace("build_accepted");
    let version = "1.0.0-rc.1+build.5-x";
    let dep_text = format!("[package]\nname = \"dep\"\nversion = \"{version}\"\n");
    write_package(
        &ws.join("dep"),
        &dep_text,
        "lib.silt",
        "pub fn one() { 1 }\n",
    );
    let app = ws.join("app");
    let deps = dependencies("dep = { path = \"../dep\" }");
    write_app(&app, &manifest("app", &deps));

    for run in 1..=2 {
        let out = silt(&ws, &app, &["check"]);
        assert_printable_outcome(&out, 0, &format!("silt check, run {run}"));
        let lock = fs::read_to_string(app.join("silt.lock")).expect("silt.lock was written");
        assert!(
            lock.contains(&format!("version = \"{version}\"")),
            "run {run}: the lockfile must hold the version:\n{lock}"
        );
    }
    let _ = fs::remove_dir_all(&ws);
}

/// A value silt cannot reject: a path dependency in a directory whose
/// name holds U+007F. The lockfile holds the path with the character
/// escaped, the next run reads it back and leaves it as it is, and the
/// dependency's code runs. FAILS on the base commit and on the first
/// version of this fix: both wrote the character as it is, which TOML
/// does not allow, and the second run ended with `invalid lockfile`.
///
/// Unix only: the directory is named by the value.
#[cfg(unix)]
#[test]
fn lockfile_with_a_control_character_in_a_path_is_read_back() {
    let ws = fresh_workspace("lock_round_trip");
    let dep_dir = "de\u{7f}p";
    write_lib(&ws.join(dep_dir), "dep");
    let app = ws.join("app");
    let line = format!("dep = {{ path = {} }}", toml_str(&format!("../{dep_dir}")));
    write_package(
        &app,
        &manifest("app", &dependencies(&line)),
        "main.silt",
        "import dep\nfn main() { println(dep.one()) }\n",
    );

    let first = silt(&ws, &app, &["check"]);
    assert_printable_outcome(&first, 0, "first silt check");
    let lock = fs::read_to_string(app.join("silt.lock")).expect("silt.lock was written");
    assert!(
        lock.contains("de\\u007Fp") && !lock.contains('\u{7f}'),
        "the lockfile must hold the path with U+007F escaped:\n{lock:?}"
    );

    let second = silt(&ws, &app, &["check"]);
    assert_printable_outcome(&second, 0, "second silt check");
    assert_eq!(
        fs::read_to_string(app.join("silt.lock")).unwrap(),
        lock,
        "the second run must leave the lockfile as it is"
    );

    let run = silt(&ws, &app, &["run"]);
    assert_printable_outcome(&run, 0, "silt run");
    assert_eq!(run.stdout.trim(), "1", "{run:?}");

    let _ = fs::remove_dir_all(&ws);
}
