//! End-to-end tests for `silt remove <name>`: the dependency leaves
//! silt.toml (whose other text is kept) and silt.lock (with what only
//! it needed), and the mistakes are refused with nothing changed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn silt_cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_silt"))
}

fn fresh_workspace(prefix: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("silt_remove_tests_{prefix}_{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A package at `dir` with `manifest` as its silt.toml and the source
/// file `file` (`main.silt` or `lib.silt`).
fn write_package(dir: &Path, manifest: &str, file: &str, body: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("silt.toml"), manifest).unwrap();
    fs::write(dir.join("src").join(file), body).unwrap();
}

fn silt(dir: &Path, args: &[&str]) -> Output {
    silt_cmd().args(args).current_dir(dir).output().unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The names of a lockfile's packages, in its order.
fn locked_names(lock: &str) -> Vec<String> {
    lock.lines()
        .filter_map(|line| line.strip_prefix("name = \""))
        .map(|rest| rest.trim_end_matches('"').to_string())
        .collect()
}

/// app depends on `calc` and `util`; `calc` depends on `deep`, which
/// nothing else needs.
fn workspace_with_two_deps(prefix: &str) -> (PathBuf, PathBuf) {
    let ws = fresh_workspace(prefix);
    let app = ws.join("app");
    write_package(
        &ws.join("deep"),
        "[package]\nname = \"deep\"\nversion = \"0.1.0\"\n",
        "lib.silt",
        "pub fn one() { 1 }\n",
    );
    write_package(
        &ws.join("calc"),
        "[package]\nname = \"calc\"\nversion = \"0.1.0\"\n\n[dependencies]\ndeep = { path = \"../deep\" }\n",
        "lib.silt",
        "import deep\npub fn two() { deep.one() + 1 }\n",
    );
    write_package(
        &ws.join("util"),
        "[package]\nname = \"util\"\nversion = \"0.1.0\"\n",
        "lib.silt",
        "pub fn three() { 3 }\n",
    );
    write_package(
        &app,
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n\
         # the deps of the app\n[dependencies]\n\
         calc = { path = \"../calc\" } # math\n\
         util = { path = \"../util\" }\n",
        "main.silt",
        "import util\nfn main() { println(util.three()) }\n",
    );
    let out = silt(&app, &["run"]);
    assert!(out.status.success(), "setup run failed: {}", stderr(&out));
    (ws, app)
}

#[test]
fn test_remove_drops_the_dependency_from_silt_toml_and_silt_lock() {
    let (ws, app) = workspace_with_two_deps("drops");
    let lock_before = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert_eq!(locked_names(&lock_before), ["app", "calc", "deep", "util"]);

    let out = silt(&app, &["remove", "calc"]);
    assert!(out.status.success(), "silt remove failed: {}", stderr(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Removed dependency 'calc'\n"
    );

    // The rest of silt.toml is as it was, its comment included.
    assert_eq!(
        fs::read_to_string(app.join("silt.toml")).unwrap(),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n\
         # the deps of the app\n[dependencies]\n\
         util = { path = \"../util\" }\n"
    );
    // `deep`, which only `calc` needed, is gone from the lock too.
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert_eq!(locked_names(&lock), ["app", "util"], "lock: {lock}");
    let out = silt(&app, &["run"]);
    assert!(
        out.status.success(),
        "run after remove failed: {}",
        stderr(&out)
    );
    let _ = fs::remove_dir_all(&ws);
}

/// `silt remove` and `silt add` keep the line ending of a silt.toml
/// whose lines end in CRLF: only the dependency's line changes. FAIL on
/// the base: the whole file was written back with LF endings.
#[test]
fn remove_and_add_keep_a_crlf_manifest_crlf() {
    let (ws, app) = workspace_with_two_deps("crlf");
    let lf = fs::read_to_string(app.join("silt.toml")).unwrap();
    fs::write(app.join("silt.toml"), lf.replace('\n', "\r\n")).unwrap();

    let out = silt(&app, &["remove", "calc"]);
    assert!(out.status.success(), "silt remove failed: {}", stderr(&out));
    let kept = "[package]\r\nname = \"app\"\r\nversion = \"0.1.0\"\r\n\r\n\
                # the deps of the app\r\n[dependencies]\r\n\
                util = { path = \"../util\" }\r\n";
    assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), kept);

    let out = silt(&app, &["add", "deep", "--path", "../deep"]);
    assert!(out.status.success(), "silt add failed: {}", stderr(&out));
    assert_eq!(
        fs::read_to_string(app.join("silt.toml")).unwrap(),
        format!("{kept}deep = {{ path = \"../deep\" }}\r\n")
    );
    let _ = fs::remove_dir_all(&ws);
}

/// `silt remove` and `silt add` rewrite only the dependency's line of a
/// silt.toml whose lines end in CRLF and in LF: every other line keeps
/// its bytes, and a line added ends as the first line does. FAILS on the
/// base (R16 TL-12): every line was written with the first line's
/// ending.
#[test]
fn remove_and_add_keep_each_other_line_of_a_mixed_manifest() {
    let (ws, app) = workspace_with_two_deps("mixed");
    let lf = fs::read_to_string(app.join("silt.toml")).unwrap();
    // CRLF on every line of the [package] table, LF below it.
    let (package, rest) = lf.split_at(lf.find("\n\n").unwrap() + 1);
    let mixed = format!("{}{rest}", package.replace('\n', "\r\n"));
    fs::write(app.join("silt.toml"), &mixed).unwrap();

    let out = silt(&app, &["remove", "calc"]);
    assert!(out.status.success(), "silt remove failed: {}", stderr(&out));
    let kept = "[package]\r\nname = \"app\"\r\nversion = \"0.1.0\"\r\n\n\
                # the deps of the app\n[dependencies]\n\
                util = { path = \"../util\" }\n";
    assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), kept);

    let out = silt(&app, &["add", "deep", "--path", "../deep"]);
    assert!(out.status.success(), "silt add failed: {}", stderr(&out));
    assert_eq!(
        fs::read_to_string(app.join("silt.toml")).unwrap(),
        format!("{kept}deep = {{ path = \"../deep\" }}\r\n")
    );
    // The first line in LF: the line added ends in LF, the CRLF lines
    // stay.
    fs::write(app.join("silt.toml"), kept.replacen("\r\n", "\n", 1)).unwrap();
    let out = silt(&app, &["add", "deep", "--path", "../deep"]);
    assert!(out.status.success(), "silt add failed: {}", stderr(&out));
    assert_eq!(
        fs::read_to_string(app.join("silt.toml")).unwrap(),
        format!(
            "{}deep = {{ path = \"../deep\" }}\n",
            kept.replacen("\r\n", "\n", 1)
        )
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_remove_of_an_undeclared_name_changes_nothing() {
    let (ws, app) = workspace_with_two_deps("undeclared");
    let manifest = fs::read_to_string(app.join("silt.toml")).unwrap();
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();

    let out = silt(&app, &["remove", "deep"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        "error: silt remove: no dependency 'deep' in silt.toml\n"
    );
    assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), manifest);
    assert_eq!(fs::read_to_string(app.join("silt.lock")).unwrap(), lock);
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_remove_takes_exactly_one_name() {
    let (ws, app) = workspace_with_two_deps("usage");
    for args in [&["remove"][..], &["remove", "calc", "util"]] {
        let out = silt(&app, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(
            stderr(&out),
            "error: silt remove: expected the name of one dependency: silt remove <name>\n\
             Run 'silt remove --help' for usage.\n",
            "{args:?}"
        );
    }
    let _ = fs::remove_dir_all(&ws);
}

/// `silt remove` takes no flag but `--help`: any other is refused as
/// unknown, `--watch` with the commands that take it, wherever it
/// stands. FAIL on the base of #608 for `--path` and `--bogus` (and on
/// its first commit for `-w`): "expected the name of one dependency".
#[test]
fn test_remove_refuses_every_flag() {
    let (ws, app) = workspace_with_two_deps("flags");
    let unknown = |flag: &str| {
        format!("error: silt remove: unknown flag '{flag}'\nRun 'silt remove --help' for usage.\n")
    };
    let watch = "error: silt remove: does not support --watch (only run, check, test, disasm do)\n\
                 Run 'silt remove --help' for usage.\n";
    for (args, expected) in [
        (&["remove", "--path"][..], unknown("--path")),
        (&["remove", "calc", "--bogus"], unknown("--bogus")),
        (&["remove", "-w"], watch.to_string()),
        (&["remove", "--watch"], watch.to_string()),
        (&["remove", "calc", "-w"], watch.to_string()),
        (&["remove", "-w", "calc"], watch.to_string()),
        // `--` is no flag: `silt remove` runs no program to pass
        // arguments to (FAILS on the base, R16 TL-11: "unknown flag '--'").
        (
            &["remove", "--"],
            "error: silt remove: unexpected extra argument '--'\n\
             Run 'silt remove --help' for usage.\n"
                .to_string(),
        ),
        (
            &["remove", "calc", "--"],
            "error: silt remove: unexpected extra argument '--'\n\
             Run 'silt remove --help' for usage.\n"
                .to_string(),
        ),
    ] {
        let out = silt(&app, args);
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert_eq!(stderr(&out), expected, "{args:?}");
    }
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_remove_outside_a_package_is_refused() {
    let ws = fresh_workspace("outside");
    let out = silt(&ws, &["remove", "calc"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        stderr(&out),
        "error: silt remove: must be run inside a silt package (no silt.toml found in this \
         directory or any parent)\n"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn test_remove_help_and_the_top_level_help_list_it() {
    let out = silt_cmd().args(["remove", "--help"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("Usage: silt remove <name>\n"));
    let out = silt_cmd().arg("--help").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("silt remove <name>"));
}

#[test]
fn test_remove_that_does_not_resolve_restores_silt_toml_and_reports_its_lines() {
    // `ghost` does not exist: without `calc` the graph fails all the
    // same, and the error is at `ghost`'s line in silt.toml as it is
    // again (line 8), not in the text without `calc` (line 7).
    let ws = fresh_workspace("restore");
    let app = ws.join("app");
    write_package(
        &ws.join("calc"),
        "[package]\nname = \"calc\"\nversion = \"0.1.0\"\n",
        "lib.silt",
        "pub fn one() { 1 }\n",
    );
    let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\
                    # calc does the math\ncalc = { path = \"../calc\" }\n\
                    ghost = { path = \"../ghost\" }\n";
    write_package(&app, manifest, "main.silt", "fn main() { println(1) }\n");

    let out = silt(&app, &["remove", "calc"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("dependency `ghost`"), "{err}");
    assert!(err.contains("silt.toml:8:"), "{err}");
    assert!(
        err.contains("silt remove left silt.toml as it was"),
        "{err}"
    );
    assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), manifest);
    let _ = fs::remove_dir_all(&ws);
}
