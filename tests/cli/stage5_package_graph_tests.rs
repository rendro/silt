//! The package graph (`package_graph::resolve_packages`) through the
//! binary: what a lockfile may and may not decide, relative git URLs, a
//! git `rev` that is a commit prefix, and symbolic links in a
//! dependency. The golden cases under `tests/golden/cli/packages/stage5_pkg__*`
//! cover what needs no lockfile and no repository.
//!
//! Hermeticity: every `silt` invocation gets a git checkout cache inside
//! its own workspace (`XDG_CACHE_HOME`, `LOCALAPPDATA`) and an empty git
//! configuration. Nothing uses the network: the repositories are local
//! directories built by the test. Tests that build one are skipped when
//! `git` is not installed.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use silt::testing::diagnostic::Code;
use silt::testing::package_graph::{LockPolicy, resolve_packages};
use silt::testing::source::SourceMap;

/// The git cache of the workspace `ws`, whose cache directory the
/// tests point `XDG_CACHE_HOME` (Unix) and `LOCALAPPDATA` (Windows) at:
/// `silt/git` under it on Unix, `silt\cache\git` on Windows (see
/// `git::cache_dir`).
fn git_cache(ws: &Path) -> PathBuf {
    let cache = ws.join("cache").join("silt");
    if cfg!(windows) {
        cache.join("cache").join("git")
    } else {
        cache.join("git")
    }
}

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn fresh_workspace(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("silt_stage5_pkg_{tag}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("gitconfig"), "").unwrap();
    dir
}

fn isolate_git(cmd: &mut Command, ws: &Path) {
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", ws.join("gitconfig"))
        .env("GIT_TERMINAL_PROMPT", "0");
    for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        cmd.env_remove(var);
    }
}

/// Run `silt <args>` in `cwd` with the checkout cache in `ws`.
fn silt(ws: &Path, cwd: &Path, args: &[&str]) -> Output {
    silt_with(ws, cwd, args, &[])
}

/// [`silt`] with the variables `env` set.
fn silt_with(ws: &Path, cwd: &Path, args: &[&str], env: &[(&str, &Path)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_silt"));
    cmd.args(args)
        .current_dir(cwd)
        .env("XDG_CACHE_HOME", ws.join("cache"))
        .env("LOCALAPPDATA", ws.join("cache"))
        .env("NO_COLOR", "1");
    isolate_git(&mut cmd, ws);
    cmd.envs(env.iter().copied());
    cmd.output().expect("failed to spawn silt binary")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A package at `dir`: `silt.toml` with `name` and the `[dependencies]`
/// lines `deps`, and `src/<file>` holding `body`.
fn write_package(dir: &Path, name: &str, deps: &[&str], file: &str, body: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    let mut manifest = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
    if !deps.is_empty() {
        manifest.push_str("\n[dependencies]\n");
        for dep in deps {
            manifest.push_str(dep);
            manifest.push('\n');
        }
    }
    fs::write(dir.join("silt.toml"), manifest).unwrap();
    fs::write(dir.join("src").join(file), body).unwrap();
}

fn git_installed() -> bool {
    let ok = Command::new("git")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("SKIP: `git` is not installed");
    }
    ok
}

/// Run `git <args>` in `cwd` with a fixed identity; trimmed stdout.
fn git(ws: &Path, cwd: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    cmd.args(["-c", "user.name=silt tests"])
        .args(["-c", "user.email=tests@silt.local"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(cwd);
    isolate_git(&mut cmd, ws);
    let out = cmd.output().expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Make `repo` a repository on the branch `main` and commit everything
/// in it; returns the commit id.
fn commit_all(ws: &Path, repo: &Path, message: &str) -> String {
    if !repo.join(".git").exists() {
        git(ws, repo, &["init", "--quiet"]);
        git(ws, repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    }
    git(ws, repo, &["add", "-A"]);
    git(ws, repo, &["commit", "--quiet", "-m", message]);
    git(ws, repo, &["rev-parse", "HEAD"])
}

/// The canonical form of `path` as silt writes it into silt.lock: a
/// TOML string, without the `\\?\` prefix Windows gives a canonical
/// path.
fn toml_path(path: &Path) -> String {
    let canonical = fs::canonicalize(path).unwrap().display().to_string();
    let plain = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical);
    format!("\"{}\"", plain.replace('\\', "\\\\"))
}

const LOCK_HEADER: &str = "# This file is generated by silt. Do not edit by hand.\nversion = 1\n";

/// An app whose manifest gives `x = { path = "good" }`, with packages
/// named `x` at `good/` and `evil/`, and a lockfile that pins `x` to
/// `evil`.
fn app_with_a_lock_pinning_another_source(ws: &Path) -> PathBuf {
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["x = { path = \"good\" }"],
        "main.silt",
        "import x\nfn main() { println(x.which()) }\n",
    );
    for which in ["good", "evil"] {
        write_package(
            &app.join(which),
            "x",
            &[],
            "lib.silt",
            &format!("pub fn which() {{ \"{which}\" }}\n"),
        );
    }
    fs::write(
        app.join("silt.lock"),
        format!(
            "{LOCK_HEADER}\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n\
             [[package]]\nname = \"x\"\nversion = \"0.1.0\"\n\
             source = {{ path = {} }}\n",
            toml_path(&app.join("evil"))
        ),
    )
    .unwrap();
    app
}

// ── The lockfile never overrides the manifest ─────────────────────────

/// FAILS on the base: only the names in the lock were compared with the
/// manifest, so the lock's `evil` was loaded.
#[test]
fn a_lock_entry_for_another_source_is_stale_and_rewritten() {
    let ws = fresh_workspace("lock_override");
    let app = app_with_a_lock_pinning_another_source(&ws);

    let out = silt(&ws, &app, &["run"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "good\n", "stderr: {}", stderr(&out));
    assert!(
        stderr(&out).contains("Updating silt.lock"),
        "{}",
        stderr(&out)
    );
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert!(
        lock.contains("path = \"good\""),
        "the rewritten lock pins the manifest's source:\n{lock}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// `disasm` never writes the lock: a stale entry is an error at the
/// dependency in silt.toml. FAILS on the base: `evil` was disassembled.
#[test]
fn a_stale_lock_entry_is_an_error_when_the_lock_is_read_only() {
    let ws = fresh_workspace("lock_readonly");
    let app = app_with_a_lock_pinning_another_source(&ws);
    let before = fs::read_to_string(app.join("silt.lock")).unwrap();

    let out = silt(&ws, &app, &["disasm"]);

    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with(
            "error[package]: silt.lock is out of date for dependency `x`: \
             it pins another source than this one"
        ) && err.contains(" --> silt.toml:6:5")
            && err.contains("help: run `silt check` to write silt.lock again"),
        "{err}"
    );
    assert_eq!(fs::read_to_string(app.join("silt.lock")).unwrap(), before);
    let _ = fs::remove_dir_all(&ws);
}

/// FAILS on the base: a bare `error: invalid lockfile ...` line.
#[test]
fn an_invalid_lockfile_is_a_diagnostic_in_it() {
    let ws = fresh_workspace("lock_invalid");
    let app = ws.join("app");
    write_package(&app, "app", &[], "main.silt", "fn main() {}\n");
    fs::write(
        app.join("silt.lock"),
        format!("{LOCK_HEADER}\n[[package]]\nname = \"app\"\n"),
    )
    .unwrap();

    let out = silt(&ws, &app, &["check"]);

    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with("error[package]: invalid lockfile: [[package]] `app` missing `version`")
            && err.contains(" --> silt.lock:4:1")
            && err.contains("help: restore silt.lock, or run `silt update` to write it again"),
        "{err}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// A commit prefix in the lock is no pin: it could name a tag. FAILS on
/// the base, which took any 7 to 64 hexadecimal characters.
#[test]
fn a_lock_rev_must_be_a_full_commit_id() {
    let ws = fresh_workspace("lock_short_rev");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["remote = { git = \"./nowhere\", branch = \"main\" }"],
        "main.silt",
        "fn main() {}\n",
    );
    fs::write(
        app.join("silt.lock"),
        format!(
            "{LOCK_HEADER}\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n\
             [[package]]\nname = \"remote\"\nversion = \"0.1.0\"\n\
             source = {{ git = \"./nowhere\", branch = \"main\", rev = \"abc1234\" }}\n\
             checksum = \"sha256:0\"\n"
        ),
    )
    .unwrap();

    let out = silt(&ws, &app, &["check"]);

    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains("invalid `rev` `abc1234`: expected a full commit id")
            && err.contains(" --> silt.lock:11:54"),
        "{err}"
    );
    let _ = fs::remove_dir_all(&ws);
}

// ── Relative git URLs ─────────────────────────────────────────────────

/// A repository `lib` beside the app, holding the package `remote`.
fn sibling_repository(ws: &Path, body: &str) -> String {
    let repo = ws.join("lib");
    write_package(&repo, "remote", &[], "lib.silt", body);
    commit_all(ws, &repo, "one")
}

/// `git = "../lib"` is relative to silt.toml, wherever silt runs. FAILS
/// on the base: git resolved it against the working directory,
/// `app/src`, where there is no `../lib`.
#[test]
fn a_relative_git_url_resolves_against_the_manifest_from_another_directory() {
    let ws = fresh_workspace("rel_git_cwd");
    if !git_installed() {
        return;
    }
    let head = sibling_repository(&ws, "pub fn v() { \"from lib\" }\n");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["remote = { git = \"../lib\", branch = \"main\" }"],
        "main.silt",
        "import remote\nfn main() { println(remote.v()) }\n",
    );

    let out = silt(&ws, &app.join("src"), &["run"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "from lib\n");
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert!(
        lock.contains("git = \"../lib\"") && lock.contains(&format!("rev = \"{head}\"")),
        "the lock records the URL as written and the commit:\n{lock}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// A package moved together with the repository its relative git URL
/// names keeps its pin: the moved copy runs the pinned commit although
/// the branch has moved on, and its lock is not rewritten. FAILS on the
/// base: the lock held the URL made absolute, so the moved copy had no
/// pin, resolved the branch again and ran the new commit.
#[test]
fn a_moved_package_keeps_the_pin_of_a_relative_git_url() {
    let ws = fresh_workspace("rel_git_moved");
    if !git_installed() {
        return;
    }
    sibling_repository(&ws, "pub fn v() { \"one\" }\n");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["remote = { git = \"../lib\", branch = \"main\" }"],
        "main.silt",
        "import remote\nfn main() { println(remote.v()) }\n",
    );
    let first = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&first), "one\n", "{}", stderr(&first));
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();

    let moved = ws.join("moved");
    fs::create_dir_all(&moved).unwrap();
    fs::rename(&app, moved.join("app")).unwrap();
    fs::rename(ws.join("lib"), moved.join("lib")).unwrap();
    let lib = moved.join("lib");
    fs::write(lib.join("src/lib.silt"), "pub fn v() { \"two\" }\n").unwrap();
    commit_all(&ws, &lib, "two");

    let out = silt(&ws, &moved.join("app"), &["run"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "one\n", "the pinned commit runs");
    assert_eq!(
        fs::read_to_string(moved.join("app/silt.lock")).unwrap(),
        lock,
        "the lock is not rewritten"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// GUARD (passes on the base too): a relative `path` is relative to
/// silt.toml, wherever silt runs.
#[test]
fn a_relative_path_dependency_resolves_against_the_manifest_from_another_directory() {
    let ws = fresh_workspace("rel_path_cwd");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["calc = { path = \"../calc\" }"],
        "main.silt",
        "import calc\nfn main() { println(calc.two()) }\n",
    );
    write_package(
        &ws.join("calc"),
        "calc",
        &[],
        "lib.silt",
        "pub fn two() { 2 }\n",
    );

    let out = silt(&ws, &app.join("src"), &["run"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "2\n");
    let _ = fs::remove_dir_all(&ws);
}

/// `silt add --git` takes a relative path from the working directory and
/// stores it relative to silt.toml. FAILS on the base: stored verbatim.
#[test]
fn silt_add_stores_a_relative_git_url_relative_to_the_manifest() {
    let ws = fresh_workspace("rel_git_add");
    if !git_installed() {
        return;
    }
    sibling_repository(&ws, "pub fn v() { 1 }\n");
    let app = ws.join("app");
    write_package(&app, "app", &[], "main.silt", "fn main() {}\n");

    let out = silt(
        &ws,
        &app.join("src"),
        &["add", "remote", "--git", "../../lib", "--branch", "main"],
    );

    assert!(out.status.success(), "{}", stderr(&out));
    let manifest = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert!(
        manifest.contains("remote = { git = \"../lib\", branch = \"main\" }"),
        "{manifest}"
    );
    // And it resolves from the package root too.
    let check = silt(&ws, &app, &["check"]);
    assert!(check.status.success(), "{}", stderr(&check));
    let _ = fs::remove_dir_all(&ws);
}

// ── A rev that is a commit prefix ─────────────────────────────────────

/// A repository with two commits and a tag named like the first commit's
/// 7-character prefix, pointing at the second. The manifest's `rev` is
/// that prefix: it names the first commit, never the tag. FAILS on the
/// base: `git checkout <prefix>` took the tag, and the lock pinned the
/// prefix.
#[test]
fn a_short_rev_is_the_commit_it_starts_never_a_tag_of_that_name() {
    let ws = fresh_workspace("short_rev");
    if !git_installed() {
        return;
    }
    let repo = ws.join("lib");
    write_package(&repo, "remote", &[], "lib.silt", "pub fn v() { \"one\" }\n");
    let first = commit_all(&ws, &repo, "one");
    fs::write(repo.join("src/lib.silt"), "pub fn v() { \"two\" }\n").unwrap();
    let second = commit_all(&ws, &repo, "two");
    let prefix = &first[..7];
    git(&ws, &repo, &["tag", prefix, &second]);

    let app = ws.join("app");
    let dep = format!("remote = {{ git = \"../lib\", rev = \"{prefix}\" }}");
    write_package(
        &app,
        "app",
        &[&dep],
        "main.silt",
        "import remote\nfn main() { println(remote.v()) }\n",
    );

    let out = silt(&ws, &app, &["run"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "one\n", "the prefix names the first commit");
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert!(
        lock.contains(&format!("rev = \"{first}\"")),
        "the lock stores the full commit id:\n{lock}"
    );
    // The second run reuses the pin.
    let again = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&again), "one\n", "{}", stderr(&again));
    assert!(!stderr(&again).contains("Updating"), "{}", stderr(&again));
    let _ = fs::remove_dir_all(&ws);
}

// ── Symbolic links ────────────────────────────────────────────────────

/// FAILS on the base: the link was followed and its target loaded.
#[cfg(unix)]
#[test]
fn a_symlink_in_a_path_dependency_is_rejected() {
    let ws = fresh_workspace("symlink_path");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["dep = { path = \"../dep\" }"],
        "main.silt",
        "import dep\nfn main() { println(dep.f()) }\n",
    );
    let dep = ws.join("dep");
    fs::create_dir_all(dep.join("src")).unwrap();
    fs::write(
        dep.join("silt.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(ws.join("elsewhere.silt"), "pub fn f() { \"elsewhere\" }\n").unwrap();
    std::os::unix::fs::symlink(ws.join("elsewhere.silt"), dep.join("src/lib.silt")).unwrap();

    let out = silt(&ws, &app, &["run"]);

    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(stdout(&out).is_empty(), "nothing runs: {}", stdout(&out));
    assert!(
        err.starts_with(
            "error[package]: dependency `dep` contains a symbolic link: `src/lib.silt`"
        ) && err.contains(" --> silt.toml:6:7"),
        "{err}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// A repository that holds a symbolic link is not checked out into the
/// cache, and is refused in one way whatever ref names it. FAILS on the
/// base: the clone was cached and the link followed; and a short rev was
/// refused in git's words, "the repository holds a symbolic link", with
/// no help.
#[cfg(unix)]
#[test]
fn a_symlink_in_a_git_dependency_is_rejected() {
    let ws = fresh_workspace("symlink_git");
    if !git_installed() {
        return;
    }
    let repo = ws.join("lib");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("silt.toml"),
        "[package]\nname = \"remote\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("/etc/hostname", repo.join("src/lib.silt")).unwrap();
    let head = commit_all(&ws, &repo, "a link");

    let app = ws.join("app");
    for git_ref in [
        "branch = \"main\"".to_string(),
        format!("rev = \"{}\"", &head[..8]),
    ] {
        let dep = format!("remote = {{ git = \"../lib\", {git_ref} }}");
        write_package(
            &app,
            "app",
            &[&dep],
            "main.silt",
            "import remote\nfn main() {}\n",
        );

        let out = silt(&ws, &app, &["check"]);

        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(
            err.starts_with(
                "error[package]: dependency `remote` contains a symbolic link: `src/lib.silt`"
            ) && err.contains(" --> silt.toml:6:10")
                && err.contains("= help: a dependency's files must be its own"),
            "{git_ref}: {err}"
        );
        // Nothing was left in the cache for it.
        let cached: Vec<PathBuf> = fs::read_dir(git_cache(&ws))
            .map(|dirs| {
                dirs.flatten()
                    .flat_map(|d| fs::read_dir(d.path()).into_iter().flatten().flatten())
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            cached.is_empty(),
            "the checkout must not be cached: {cached:?}"
        );
    }
    let _ = fs::remove_dir_all(&ws);
}

// ── Identity by source ────────────────────────────────────────────────

/// Two keys naming one directory (two spellings of its path) are one
/// package by two names: refused (one package has one key).
#[test]
fn two_keys_for_one_source_are_refused() {
    let ws = fresh_workspace("two_keys");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &[
            "a = { path = \"../shared\" }",
            "b = { path = \"../x/../shared\" }",
        ],
        "main.silt",
        "fn main() {}\n",
    );
    write_package(
        &ws.join("shared"),
        "shared",
        &[],
        "lib.silt",
        "pub fn f() { 1 }\n",
    );

    // One package has one key: the second spelling of its path is
    // refused at its key.
    let errors = resolve_packages(&app, LockPolicy::ReadOnly, &mut SourceMap::new())
        .expect_err("two keys for one package are refused");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].code(), Code::DependencyTwice);
    assert_eq!(
        errors[0].message(),
        "`b` and `a` name the same package: keep one"
    );
    let _ = fs::remove_dir_all(&ws);
}

// ── Fix round: lock pins, the symlink rule, the cache race, silt add ──

/// A read-only lock without an entry for the dependency says so, rather
/// than that it pins another source.
#[test]
fn a_read_only_lock_without_the_dependency_has_no_pin() {
    let ws = fresh_workspace("lock_no_pin");
    let app = app_with_a_lock_pinning_another_source(&ws);
    fs::write(
        app.join("silt.lock"),
        format!("{LOCK_HEADER}\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n"),
    )
    .unwrap();

    let out = silt(&ws, &app, &["disasm"]);

    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with(
            "error[package]: silt.lock is out of date for dependency `x`: \
             it has no pin for this source"
        ),
        "{err}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// The symlink rule covers `silt.toml` as well as `src/`.
#[cfg(unix)]
#[test]
fn a_symlinked_manifest_in_a_path_dependency_is_rejected() {
    let ws = fresh_workspace("symlink_manifest");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["dep = { path = \"../dep\" }"],
        "main.silt",
        "fn main() {}\n",
    );
    let dep = ws.join("dep");
    fs::create_dir_all(dep.join("src")).unwrap();
    fs::write(dep.join("src/lib.silt"), "pub fn f() { 1 }\n").unwrap();
    fs::write(
        ws.join("elsewhere.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::os::unix::fs::symlink(ws.join("elsewhere.toml"), dep.join("silt.toml")).unwrap();

    let out = silt(&ws, &app, &["check"]);

    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with("error[package]: dependency `dep` contains a symbolic link: `silt.toml`"),
        "{err}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// A dependency root reached through a symbolic link is allowed, and so
/// is a link outside `silt.toml` and `src/`, which silt never reads.
#[cfg(unix)]
#[test]
fn a_path_dependency_reached_through_a_link_is_allowed() {
    let ws = fresh_workspace("symlink_root");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["dep = { path = \"../dep_link\" }"],
        "main.silt",
        "import dep\nfn main() { println(dep.f()) }\n",
    );
    let real = ws.join("real_dep");
    write_package(&real, "dep", &[], "lib.silt", "pub fn f() { \"real\" }\n");
    std::os::unix::fs::symlink("/etc/hostname", real.join("README")).unwrap();
    std::os::unix::fs::symlink(&real, ws.join("dep_link")).unwrap();

    let out = silt(&ws, &app, &["run"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "real\n");
    let _ = fs::remove_dir_all(&ws);
}

/// The same rule for a git dependency: a link outside `silt.toml` and
/// `src/` does not stop the checkout from being cached and used.
#[cfg(unix)]
#[test]
fn a_symlink_outside_the_sources_of_a_git_dependency_is_allowed() {
    let ws = fresh_workspace("symlink_git_outside");
    if !git_installed() {
        return;
    }
    let repo = ws.join("lib");
    write_package(
        &repo,
        "remote",
        &[],
        "lib.silt",
        "pub fn v() { \"linked docs\" }\n",
    );
    std::os::unix::fs::symlink("/etc/hostname", repo.join("README")).unwrap();
    commit_all(&ws, &repo, "a link outside src");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["remote = { git = \"../lib\", branch = \"main\" }"],
        "main.silt",
        "import remote\nfn main() { println(remote.v()) }\n",
    );

    let out = silt(&ws, &app, &["run"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "linked docs\n");
    let _ = fs::remove_dir_all(&ws);
}

/// Four processes fetching one commit into a cold cache at once all
/// succeed, and leave one checkout and no temporary directory. FAILED
/// before the fix most of the time: they shared one `<rev>.tmp`.
#[test]
fn concurrent_cold_cache_fetches_all_succeed() {
    let ws = fresh_workspace("cache_race");
    if !git_installed() {
        return;
    }
    let head = sibling_repository(&ws, "pub fn v() { 7 }\n");
    let mut apps = Vec::new();
    for i in 0..4 {
        let app = ws.join(format!("app{i}"));
        let dep = format!("remote = {{ git = \"../lib\", rev = \"{head}\" }}");
        write_package(
            &app,
            "app",
            &[&dep],
            "main.silt",
            "import remote\nfn main() {}\n",
        );
        apps.push(app);
    }

    let outs: Vec<Output> = std::thread::scope(|scope| {
        let handles: Vec<_> = apps
            .iter()
            .map(|app| scope.spawn(|| silt(&ws, app, &["check"])))
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    for out in &outs {
        assert!(out.status.success(), "{}", stderr(out));
    }
    let url_dirs: Vec<PathBuf> = fs::read_dir(git_cache(&ws))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(url_dirs.len(), 1, "{url_dirs:?}");
    let entries: Vec<String> = fs::read_dir(&url_dirs[0])
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        std::slice::from_ref(&head),
        "one checkout, no temporary directory"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// When the new dependency does not resolve, `silt add` leaves silt.toml
/// as it was. FAILED before the fix: the entry stayed.
#[test]
fn silt_add_leaves_the_manifest_alone_when_resolution_fails() {
    let ws = fresh_workspace("add_restore");
    let app = ws.join("app");
    write_package(&app, "app", &[], "main.silt", "fn main() {}\n");
    let before = fs::read_to_string(app.join("silt.toml")).unwrap();
    let bad = ws.join("bad");
    fs::create_dir_all(bad.join("src")).unwrap();
    fs::write(
        bad.join("silt.toml"),
        "[package]\nname = \"bad\"\nversion = \"one\"\n",
    )
    .unwrap();

    let out = silt(&ws, &app, &["add", "bad", "--path", "../bad"]);

    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with("error[package]: invalid manifest: invalid package version `one`")
            && err.contains("silt add left silt.toml as it was"),
        "{err}"
    );
    assert!(
        stdout(&out).is_empty(),
        "no success summary: {}",
        stdout(&out)
    );
    assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), before);
    let _ = fs::remove_dir_all(&ws);
}

/// Three packages of one name from three directories are three
/// packages: each key names its own. FAILS on the base: "three
/// different packages are named `x`".
#[test]
fn three_packages_of_one_name_are_three_packages() {
    let ws = fresh_workspace("three_names");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &[
            "a = { path = \"../x1\" }",
            "b = { path = \"../x2\" }",
            "c = { path = \"../x3\" }",
        ],
        "main.silt",
        "fn main() {}\n",
    );
    for dir in ["x1", "x2", "x3"] {
        write_package(&ws.join(dir), "x", &[], "lib.silt", "pub fn f() { 1 }\n");
    }

    let graph = resolve_packages(&app, LockPolicy::ReadOnly, &mut SourceMap::new())
        .expect("three sources named `x` are three packages");

    assert_eq!(graph.packages.len(), 4, "{graph:?}");
    let root = &graph.packages[graph.root.0 as usize];
    let mut targets: Vec<u32> = root.deps.iter().map(|(_, id, _)| id.0).collect();
    targets.sort();
    targets.dedup();
    assert_eq!(targets.len(), 3, "{graph:?}");
    let _ = fs::remove_dir_all(&ws);
}

/// Two packages named `utils` from two directories, each the private
/// dependency of another package under its own key: the program runs,
/// silt.lock pins both, a second `silt update` finds it up to date, and
/// what `silt update` says names each. FAILS on the base: "two
/// different packages are named `utils`".
#[test]
fn two_private_dependencies_of_one_name_are_two_packages() {
    let ws = fresh_workspace("two_utils");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["la = { path = \"../la\" }", "lb = { path = \"../lb\" }"],
        "main.silt",
        "import la\nimport lb\nfn main() {\n  println(la.which())\n  println(lb.which())\n}\n",
    );
    write_package(
        &ws.join("la"),
        "la",
        &["utils = { path = \"../u1\" }"],
        "lib.silt",
        "import utils\npub fn which() { utils.which() }\n",
    );
    write_package(
        &ws.join("lb"),
        "lb",
        &["helpers = { path = \"../u2\" }"],
        "lib.silt",
        "import helpers\npub fn which() { helpers.which() }\n",
    );
    for dir in ["u1", "u2"] {
        let body = format!("pub fn which() {{ \"{dir}\" }}\n");
        write_package(&ws.join(dir), "utils", &[], "lib.silt", &body);
    }

    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let said = stderr(&out).replace('\\', "/");
    for dir in ["u1", "u2"] {
        assert!(
            said.contains(&format!("utils: added, path ../{dir}\n")),
            "{said}"
        );
    }
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert_eq!(lock.matches("name = \"utils\"").count(), 2, "{lock}");
    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fs::read_to_string(app.join("silt.lock")).unwrap(), lock);
    let out = silt(&ws, &app, &["run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "u1\nu2\n");

    // One of them moves to another directory: that one is said to.
    fs::rename(ws.join("u2"), ws.join("u3")).unwrap();
    write_package(
        &ws.join("lb"),
        "lb",
        &["helpers = { path = \"../u3\" }"],
        "lib.silt",
        "import helpers\npub fn which() { helpers.which() }\n",
    );
    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let said = stderr(&out).replace('\\', "/");
    assert!(said.contains("utils (path ../u2): removed\n"), "{said}");
    assert!(said.contains("utils: added, path ../u3\n"), "{said}");
    assert!(!said.contains("u1"), "{said}");
    let _ = fs::remove_dir_all(&ws);
}

/// A tag or a branch that the repository does not have: the place is
/// in the text `silt add` would write, which silt.toml no longer holds,
/// and says so; a note lists the tags or the branches there are. FAILS
/// on the base: the place was `silt.toml:6:15` of a file of three lines,
/// and nothing said which tags there are.
#[test]
fn silt_add_of_a_missing_ref_says_what_it_would_write_and_what_there_is() {
    let ws = fresh_workspace("add_missing_ref");
    if !git_installed() {
        return;
    }
    sibling_repository(&ws, "pub fn v() { 1 }\n");
    let repo = ws.join("lib");
    for tag in ["v0.10.0", "v0.2.0", "v0.1.0"] {
        git(&ws, &repo, &["tag", tag]);
    }
    let app = ws.join("app");
    write_package(&app, "app", &[], "main.silt", "fn main() {}\n");
    let before = fs::read_to_string(app.join("silt.toml")).unwrap();
    for (flag, value, note) in [
        (
            "--tag",
            "v9.9.9",
            Some("= note: tags there: `v0.1.0`, `v0.2.0`, `v0.10.0`\n"),
        ),
        (
            "--branch",
            "nobranch",
            Some("= note: branches there: `main`\n"),
        ),
        ("--rev", "1234567", None),
    ] {
        let out = silt(
            &ws,
            &app,
            &["add", "remote", "--git", "../lib", flag, value],
        );
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(
            err.contains(" --> silt.toml:6:10 (as silt add would write it)\n")
                && err.contains("= note: silt add left silt.toml as it was"),
            "{err}"
        );
        match note {
            Some(note) => assert!(err.contains(note), "{err}"),
            None => assert!(!err.contains(" there: "), "{err}"),
        }
        assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), before);
    }
    let _ = fs::remove_dir_all(&ws);
}

/// The tag names of a repository, whatever they are, are listed, and
/// silt.toml is left as it was. FAILS before the review fix: sorting these
/// 64 names panicked (an order that was no order), and silt.toml kept the
/// new entry.
#[test]
fn silt_add_lists_any_tag_names_and_leaves_the_manifest_alone() {
    let ws = fresh_workspace("add_many_tags");
    if !git_installed() {
        return;
    }
    sibling_repository(&ws, "pub fn v() { 1 }\n");
    let repo = ws.join("lib");
    for zeros in 0..16 {
        for suffix in ["", "a", "b", "c"] {
            git(
                &ws,
                &repo,
                &["tag", &format!("{}1{suffix}", "0".repeat(zeros))],
            );
        }
    }
    let app = ws.join("app");
    write_package(&app, "app", &[], "main.silt", "fn main() {}\n");
    let before = fs::read_to_string(app.join("silt.toml")).unwrap();
    let out = silt(
        &ws,
        &app,
        &["add", "remote", "--git", "../lib", "--tag", "nope"],
    );
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(
            "= note: tags there: `00001c`, `0001c`, `001c`, `01c`, `1c` (the last 5 of 64)\n"
        ),
        "{err}"
    );
    assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), before);
    let _ = fs::remove_dir_all(&ws);
}

/// An error in the code of a fetched dependency is shown at its path in
/// the dependency, with the dependency, its ref and its commit after the
/// place, and a help that leads out; `--format json` names the file by
/// its absolute path. FAILS on the base: the place was the file's path in
/// the cache, from the app (`../cache/silt/git/<hash>/<commit>/src/
/// lib.silt`), and nothing named the dependency.
#[test]
fn an_error_in_a_fetched_dependency_names_the_dependency() {
    let ws = fresh_workspace("error_in_git_dep");
    if !git_installed() {
        return;
    }
    let head = sibling_repository(&ws, "pub fn one() { 1 }\n\npub fn two() {\n  one(1)\n}\n");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["fm = { git = \"../lib\", branch = \"main\" }"],
        "main.silt",
        "import fm\nfn main() { println(fm.two()) }\n",
    );

    let out = silt(&ws, &app, &["check"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    let place = format!(
        " --> src/lib.silt:4:3 (dependency `fm`, branch `main` at {})\n",
        &head[..7]
    );
    assert!(err.contains(&place), "{err}");
    assert!(
        err.contains(
            "= help: the error is in the dependency `fm`, not in this package: pin another \
             branch, tag or rev of it in silt.toml, or have it fixed in its repository"
        ),
        "{err}"
    );
    assert!(!err.contains("cache"), "{err}");

    let out = silt(&ws, &app, &["check", "--format", "json"]);
    let reported: serde_json::Value = serde_json::from_str(stdout(&out).trim())
        .unwrap_or_else(|e| panic!("{e}: {}", stdout(&out)));
    let file = reported[0]["file"]
        .as_str()
        .unwrap_or_default()
        .replace('\\', "/");
    assert!(
        Path::new(&file).is_absolute() && file.ends_with(&format!("{head}/src/lib.silt")),
        "{reported}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// An error in a dependency of a dependency: the place names the package
/// it comes with, and the help the ref this package can change, that of
/// the package in its own silt.toml. FAILS before the review fix: "pin
/// another branch, tag or rev of it in silt.toml", which has no entry for
/// it. The inner repository is reached by a network URL that git's
/// configuration rewrites to a directory here: no network.
#[test]
fn an_error_in_a_dependency_of_a_dependency_names_the_one_it_comes_with() {
    let ws = fresh_workspace("error_two_levels");
    if !git_installed() {
        return;
    }
    let inner = ws.join("inner");
    write_package(
        &inner,
        "inner",
        &[],
        "lib.silt",
        "pub fn one() { 1 }\n\npub fn two() {\n  one(1)\n}\n",
    );
    let inner_head = commit_all(&ws, &inner, "inner");
    let outer = ws.join("outer");
    write_package(
        &outer,
        "outer",
        &["inner = { git = \"https://example.invalid/inner\", branch = \"main\" }"],
        "lib.silt",
        "import inner\npub fn f() { inner.two() }\n",
    );
    commit_all(&ws, &outer, "outer");
    let inner_dir = inner.display().to_string().replace('\\', "/");
    fs::write(
        ws.join("gitconfig"),
        format!("[url \"{inner_dir}\"]\n\tinsteadOf = https://example.invalid/inner\n"),
    )
    .unwrap();
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["outer = { git = \"../outer\", branch = \"main\" }"],
        "main.silt",
        "import outer\nfn main() { println(outer.f()) }\n",
    );

    let out = silt(&ws, &app, &["check"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(&format!(
            " --> src/lib.silt:4:3 (dependency `inner` of `outer`, branch `main` at {})\n",
            &inner_head[..7]
        )) && err.contains(
            "= help: the error is in `inner`, a dependency of `outer`, not in this package: \
             pin another branch, tag or rev of `outer` in silt.toml, or have it fixed in its \
             repository"
        ),
        "{err}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// An `@` in the path of a URL is no user: a dependency moved to a
/// repository of another host whose path holds one is fetched from that
/// host, not taken from the lock's pin of the first. The two hosts are
/// directories here (git's configuration rewrites the URLs): no network.
/// FAILS on the base: the identity of both was `https://lib/r.git`, and
/// the program ran the first host's code.
#[test]
fn an_at_in_the_path_of_a_url_names_no_user() {
    let ws = fresh_workspace("at_in_path");
    if !git_installed() {
        return;
    }
    let mut config = String::new();
    for (host, path, n) in [("first", "team@lib", 1), ("second", "other@lib", 2)] {
        let repo = ws.join(host).join(path).join("r.git");
        write_package(
            &repo,
            "dep",
            &[],
            "lib.silt",
            &format!("pub fn which() -> Int {{ {n} }}\n"),
        );
        commit_all(&ws, &repo, host);
        let dir = ws.join(host).display().to_string().replace('\\', "/");
        config.push_str(&format!(
            "[url \"{dir}/\"]\n\tinsteadOf = https://{host}.example/\n"
        ));
    }
    fs::write(ws.join("gitconfig"), config).unwrap();
    let app = ws.join("app");
    for (url, shown) in [
        ("https://first.example/team@lib/r.git", "1\n"),
        ("https://second.example/other@lib/r.git", "2\n"),
    ] {
        let dep = format!("dep = {{ git = \"{url}\", branch = \"main\" }}");
        write_package(
            &app,
            "app",
            &[&dep],
            "main.silt",
            "import dep\nfn main() { println(dep.which()) }\n",
        );
        let out = silt(&ws, &app, &["run", "src/main.silt"]);
        assert_eq!(stdout(&out), shown, "{url}: {}", stderr(&out));
    }
    let _ = fs::remove_dir_all(&ws);
}

/// A local repository whose directory's name starts with `..`, and the
/// project's parent directory, are locked as local URLs, so a command
/// that only reads the lock finds their pins. FAILS on the base: the lock
/// wrote `..repo` and `..`, which read as no local path, and `silt
/// disasm` found "no pin for this source".
#[test]
fn a_local_repository_is_locked_as_a_local_url() {
    let ws = fresh_workspace("local_url_lock");
    if !git_installed() {
        return;
    }
    let main = "import dep\nfn main() { println(dep.one()) }\n";
    let named = ws.join("named");
    let repo = named.join("..repo");
    write_package(&repo, "dep", &[], "lib.silt", "pub fn one() -> Int { 1 }\n");
    commit_all(&ws, &repo, "one");
    let parent = ws.join("parent");
    write_package(
        &parent,
        "dep",
        &[],
        "lib.silt",
        "pub fn one() -> Int { 1 }\n",
    );
    commit_all(&ws, &parent, "one");
    for (app, url, locked) in [
        (named, "./..repo", "./..repo"),
        (parent.join("app"), "../", "../"),
    ] {
        let dep = format!("dep = {{ git = \"{url}\", branch = \"main\" }}");
        write_package(&app, "app", &[&dep], "main.silt", main);
        let out = silt(&ws, &app, &["check"]);
        assert_eq!(out.status.code(), Some(0), "{url}: {}", stderr(&out));
        let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
        assert!(lock.contains(&format!("git = \"{locked}\"")), "{lock}");
        let out = silt(&ws, &app, &["disasm"]);
        assert_eq!(out.status.code(), Some(0), "{url}: {}", stderr(&out));
    }
    let _ = fs::remove_dir_all(&ws);
}

/// The REPL names a place in a fetched dependency as `silt run` does.
/// FAILS before the review fix: the file's path in the cache.
#[cfg(feature = "repl")]
#[test]
fn the_repl_names_a_place_in_a_fetched_dependency() {
    use std::io::Write;
    let ws = fresh_workspace("repl_git_dep");
    if !git_installed() {
        return;
    }
    let head = sibling_repository(&ws, "pub fn boom(n: Int) -> Int {\n  10 / n\n}\n");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["fm = { git = \"../lib\", branch = \"main\" }"],
        "main.silt",
        "fn main() {}\n",
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_silt"));
    cmd.arg("repl")
        .current_dir(&app)
        .env("XDG_CACHE_HOME", ws.join("cache"))
        .env("LOCALAPPDATA", ws.join("cache"))
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    isolate_git(&mut cmd, &ws);
    let mut child = cmd.spawn().expect("spawn silt repl");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"import fm\nfm.boom(0)\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let all = format!("{}{}", stdout(&out), stderr(&out));
    assert!(
        all.contains(&format!(
            "src/lib.silt:2:3 (dependency `fm`, branch `main` at {})",
            &head[..7]
        )) && !all.contains("cache"),
        "{all}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// Two keys on one repository at two commits: the package is required at
/// two commits, each named with the key that requires it; at one commit by
/// two spellings of its URL, the URL is written in different ways. FAILS
/// on the base: "two different packages are named `remote`" for both.
#[test]
fn one_repository_at_two_commits_is_said_so() {
    let ws = fresh_workspace("one_repo_two_commits");
    if !git_installed() {
        return;
    }
    let first = sibling_repository(&ws, "pub fn v() { 1 }\n");
    let repo = ws.join("lib");
    git(&ws, &repo, &["tag", "v0.1.0"]);
    fs::write(repo.join("src").join("lib.silt"), "pub fn v() { 2 }\n").unwrap();
    let second = commit_all(&ws, &repo, "two");
    git(&ws, &repo, &["tag", "v0.2.0"]);
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &[
            "a = { git = \"../lib\", tag = \"v0.2.0\" }",
            "b = { git = \"./../lib/\", tag = \"v0.1.0\" }",
        ],
        "main.silt",
        "fn main() {}\n",
    );
    let out = silt(&ws, &app, &["check"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with(&format!(
            "error[package]: `remote` is required at two commits: {} (dependency `a` of `app`, \
             tag `v0.2.0`) and {} (dependency `b` of `app`, tag `v0.1.0`)\n",
            &second[..7],
            &first[..7]
        )) && err.lines().any(|line| {
            (line.trim_start())
                .starts_with("= help: a graph holds one copy of a repository: require ")
                && line.contains("lib")
                && line.ends_with(" at the same branch, tag or rev in every dependency on it")
        }) && err.contains("`app` depends on `remote` as `a` here"),
        "{err}"
    );

    // One commit, its URL written two ways (a path and a `file://` URL).
    if cfg!(unix) {
        let url = format!("file://{}/", fs::canonicalize(&repo).unwrap().display());
        let b = format!("b = {{ git = \"{url}\", tag = \"v0.2.0\" }}");
        write_package(
            &app,
            "app",
            &["a = { git = \"../lib\", tag = \"v0.2.0\" }", &b],
            "main.silt",
            "fn main() {}\n",
        );
        let out = silt(&ws, &app, &["check"]);
        let err = stderr(&out);
        assert!(
            err.starts_with(
                "error[package]: `remote` is required from one repository, its URL written in \
                 different ways\n"
            ) && err.contains(
                "a graph holds one copy of a repository: write its URL one way in every \
                 dependency on it"
            ),
            "{err}"
        );
    }
    let _ = fs::remove_dir_all(&ws);
}

/// A local repository by a `file://` URL with a host (`localhost`, and a
/// user in front of it), which git does not read, or with an escape in
/// its path (`l%69b` for `lib`), which git reads, is the repository of
/// its path: two commits of it are refused, and one commit by the two
/// URLs is one URL written two ways. FAILS on the base: the program held
/// two copies of the repository, and the lock pinned both.
#[test]
fn a_file_url_with_a_host_names_the_repository_of_its_path() {
    let ws = fresh_workspace("file_url_host");
    if !git_installed() || !cfg!(unix) {
        return;
    }
    let first = sibling_repository(&ws, "pub fn v() { 1 }\n");
    let repo = ws.join("lib");
    git(&ws, &repo, &["tag", "v0.1.0"]);
    fs::write(repo.join("src").join("lib.silt"), "pub fn v() { 2 }\n").unwrap();
    let second = commit_all(&ws, &repo, "two");
    git(&ws, &repo, &["tag", "v0.2.0"]);
    let absolute = fs::canonicalize(&repo).unwrap().display().to_string();
    let escaped = format!("{}l%69b", absolute.strip_suffix("lib").unwrap());
    let app = ws.join("app");
    for url in [
        format!("file://localhost{absolute}"),
        format!("file://ann@localhost{absolute}"),
        format!("file://{escaped}"),
    ] {
        let host = &url;
        let b = format!("b = {{ git = \"{url}\", tag = \"v0.1.0\" }}");
        write_package(
            &app,
            "app",
            &["a = { git = \"../lib\", tag = \"v0.2.0\" }", &b],
            "main.silt",
            "fn main() {}\n",
        );
        let out = silt(&ws, &app, &["check"]);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{host}: {err}");
        assert!(
            err.starts_with(&format!(
                "error[package]: `remote` is required at two commits: {} (dependency `a` of \
                 `app`, tag `v0.2.0`) and {} (dependency `b` of `app`, tag `v0.1.0`)\n",
                &second[..7],
                &first[..7]
            )),
            "{host}: {err}"
        );
        assert!(!app.join("silt.lock").exists(), "{host}");

        let b = format!("b = {{ git = \"{url}\", tag = \"v0.2.0\" }}");
        write_package(
            &app,
            "app",
            &["a = { git = \"../lib\", tag = \"v0.2.0\" }", &b],
            "main.silt",
            "fn main() {}\n",
        );
        let err = stderr(&silt(&ws, &app, &["check"]));
        assert!(
            err.starts_with(
                "error[package]: `remote` is required from one repository, its URL written in \
                 different ways\n"
            ),
            "{host}: {err}"
        );
    }
    let _ = fs::remove_dir_all(&ws);
}

/// A local repository by a spelling that git opens as the same one, as
/// git looks a local URL up (`../bare` for `../bare.git`, a working
/// repository for its `.git`), is that repository: two commits of it
/// are refused. FAILS on the base: the program held two copies of it.
#[test]
fn the_spellings_git_opens_as_one_repository_are_one() {
    let ws = fresh_workspace("git_lookup_spellings");
    if !git_installed() {
        return;
    }
    let first = sibling_repository(&ws, "pub fn v() { 1 }\n");
    let repo = ws.join("lib");
    git(&ws, &repo, &["tag", "v0.1.0"]);
    fs::write(repo.join("src").join("lib.silt"), "pub fn v() { 2 }\n").unwrap();
    let second = commit_all(&ws, &repo, "two");
    git(&ws, &repo, &["tag", "v0.2.0"]);
    git(&ws, &ws, &["clone", "--quiet", "--bare", "lib", "bare.git"]);
    let app = ws.join("app");
    for (a, b) in [("../bare.git", "../bare"), ("../lib", "../lib/.git")] {
        let a = format!("a = {{ git = \"{a}\", tag = \"v0.2.0\" }}");
        let b = format!("b = {{ git = \"{b}\", tag = \"v0.1.0\" }}");
        write_package(&app, "app", &[&a, &b], "main.silt", "fn main() {}\n");
        let out = silt(&ws, &app, &["check"]);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{b}: {err}");
        assert!(
            err.starts_with(&format!(
                "error[package]: `remote` is required at two commits: {} (dependency `a` of \
                 `app`, tag `v0.2.0`) and {} (dependency `b` of `app`, tag `v0.1.0`)\n",
                &second[..7],
                &first[..7]
            )),
            "{b}: {err}"
        );
        assert!(!app.join("silt.lock").exists(), "{b}");
    }
    let _ = fs::remove_dir_all(&ws);
}

/// A git dependency whose URL is written another way for the same
/// repository keeps the commit silt.lock pins, though its tag moved;
/// the lock then writes the manifest's spelling, and `silt update` says
/// that the tag moved. FAILS on the base: the pin was lost, the moved
/// tag was taken silently and `silt update` said the lock was up to
/// date.
#[test]
fn a_pin_holds_however_the_url_is_written() {
    let ws = fresh_workspace("pin_respelled");
    if !git_installed() {
        return;
    }
    let first = sibling_repository(&ws, "pub fn v() -> Int { 1 }\n");
    let repo = ws.join("lib");
    git(&ws, &repo, &["tag", "v1"]);
    let app = ws.join("app");
    let main = "import remote\nfn main() { println(remote.v()) }\n";
    let dep = |url: &str| format!("remote = {{ git = \"{url}\", tag = \"v1\" }}");
    write_package(&app, "app", &[&dep("../lib")], "main.silt", main);
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&out), "1\n", "{}", stderr(&out));

    // The tag moves in the repository; the manifest names it absolute.
    fs::write(
        repo.join("src").join("lib.silt"),
        "pub fn v() -> Int { 2 }\n",
    )
    .unwrap();
    let second = commit_all(&ws, &repo, "two");
    git(&ws, &repo, &["tag", "-f", "v1"]);
    let canonical = fs::canonicalize(&repo).unwrap().display().to_string();
    let absolute = (canonical.strip_prefix(r"\\?\").unwrap_or(&canonical)).replace('\\', "/");
    write_package(&app, "app", &[&dep(&absolute)], "main.silt", main);
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&out), "1\n", "{}", stderr(&out));
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert!(
        lock.contains(&format!(
            "git = \"{absolute}\", tag = \"v1\", rev = \"{first}\""
        )),
        "{lock}"
    );

    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        stderr(&out),
        format!(
            "remote: {} -> {} (tag `v1` now names another commit)\n",
            &first[..7],
            &second[..7]
        )
    );
    let _ = fs::remove_dir_all(&ws);
}

/// `silt disasm`, which does not write silt.lock, over a lock that
/// writes the URL of a dependency another way than silt.toml (one
/// repository): the error says so and leads to `silt check`, which
/// keeps the pin though the tag moved. The cache holds the commit once.
/// FAILS on the base: "it pins another source than this one" with "run
/// `silt update`", which takes the moved tag, and the commit was
/// fetched again into a second directory of the cache.
#[test]
fn a_respelled_url_under_a_read_only_lock_leads_to_a_check() {
    let ws = fresh_workspace("respelled_read_only");
    if !git_installed() {
        return;
    }
    let first = sibling_repository(&ws, "pub fn v() -> Int { 1 }\n");
    let repo = ws.join("lib");
    git(&ws, &repo, &["tag", "v1"]);
    let app = ws.join("app");
    let main = "import remote\nfn main() { println(remote.v()) }\n";
    let dep = |url: &str| format!("remote = {{ git = \"{url}\", tag = \"v1\" }}");
    write_package(&app, "app", &[&dep("../lib")], "main.silt", main);
    let out = silt(&ws, &app, &["check"]);
    assert!(out.status.success(), "{}", stderr(&out));

    // The tag moves; the manifest names the repository by its `.git`.
    fs::write(
        repo.join("src").join("lib.silt"),
        "pub fn v() -> Int { 2 }\n",
    )
    .unwrap();
    commit_all(&ws, &repo, "two");
    git(&ws, &repo, &["tag", "-f", "v1"]);
    write_package(&app, "app", &[&dep("../lib/.git")], "main.silt", main);
    let before = fs::read_to_string(app.join("silt.lock")).unwrap();
    let out = silt(&ws, &app, &["disasm"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with(
            "error[package]: silt.lock writes the URL of dependency `remote` another way \
             than silt.toml: `../lib`\n"
        ) && err.contains(
            "help: run `silt check` to write it as silt.toml does; the commit silt.lock \
             pins is kept"
        ),
        "{err}"
    );
    assert_eq!(fs::read_to_string(app.join("silt.lock")).unwrap(), before);

    // What the help says keeps the pin.
    let out = silt(&ws, &app, &["check"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert!(
        lock.contains(&format!(
            "git = \"../lib/.git\", tag = \"v1\", rev = \"{first}\""
        )),
        "{lock}"
    );
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&out), "1\n", "{}", stderr(&out));
    let checkouts: Vec<PathBuf> = fs::read_dir(git_cache(&ws))
        .unwrap()
        .flatten()
        .flat_map(|repository| fs::read_dir(repository.path()).unwrap().flatten())
        .map(|checkout| checkout.path())
        .filter(|checkout| checkout.join("silt.toml").is_file())
        .collect();
    assert_eq!(checkouts.len(), 1, "{checkouts:?}");
    let _ = fs::remove_dir_all(&ws);
}

/// A checkout of a pinned commit in the cache is read from there when
/// the repository cannot be read: moved away after `silt check`, its
/// local URL names no git directory, but the commit and the checksum
/// silt.lock pins find the checkout. FAILS on the branch before this
/// fix: the cache directory of a local repository depends on the git
/// directory found, so the commit was fetched again, and git failed.
#[test]
fn a_pinned_checkout_is_read_when_the_repository_has_moved() {
    let ws = fresh_workspace("pinned_moved");
    if !git_installed() {
        return;
    }
    sibling_repository(&ws, "pub fn v() -> Int { 1 }\n");
    let repo = ws.join("lib");
    git(&ws, &repo, &["tag", "v1"]);
    let app = ws.join("app");
    let main = "import remote\nfn main() { println(remote.v()) }\n";
    let dep = "remote = { git = \"../lib\", tag = \"v1\" }";
    write_package(&app, "app", &[dep], "main.silt", main);
    let out = silt(&ws, &app, &["check"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();

    fs::rename(&repo, ws.join("lib.away")).unwrap();
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&out), "1\n", "{}", stderr(&out));
    let out = silt(&ws, &app, &["disasm"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(fs::read_to_string(app.join("silt.lock")).unwrap(), lock);

    // A checkout whose checksum is not the pinned one is never taken.
    let checkouts: Vec<PathBuf> = fs::read_dir(git_cache(&ws))
        .unwrap()
        .flatten()
        .flat_map(|repository| fs::read_dir(repository.path()).unwrap().flatten())
        .map(|checkout| checkout.path())
        .collect();
    assert_eq!(checkouts.len(), 1, "{checkouts:?}");
    overwrite_read_only(
        &checkouts[0].join("src").join("lib.silt"),
        "pub fn v() -> Int { 3 }\n",
    );
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(stdout(&out), "", "{}", stderr(&out));
    let _ = fs::remove_dir_all(&ws);
}

/// One repository at two commits, one of them by two spellings of its
/// URL: it is required at two commits, and the help asks for one ref.
/// FAILS on the base: "its URL written in different ways", help "write
/// its URL one way", which then gave the error of the two commits.
#[test]
fn two_commits_with_one_by_two_spellings_are_two_commits() {
    let ws = fresh_workspace("two_commits_two_spellings");
    if !git_installed() || !cfg!(unix) {
        return;
    }
    let first = sibling_repository(&ws, "pub fn v() { 1 }\n");
    let repo = ws.join("lib");
    git(&ws, &repo, &["tag", "v0.1.0"]);
    fs::write(repo.join("src").join("lib.silt"), "pub fn v() { 2 }\n").unwrap();
    let second = commit_all(&ws, &repo, "two");
    git(&ws, &repo, &["tag", "v0.2.0"]);
    let url = format!("file://{}", fs::canonicalize(&repo).unwrap().display());
    let b = format!("b = {{ git = \"{url}\", tag = \"v0.1.0\" }}");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &[
            "a = { git = \"../lib\", tag = \"v0.1.0\" }",
            &b,
            "c = { git = \"../lib\", tag = \"v0.2.0\" }",
        ],
        "main.silt",
        "fn main() {}\n",
    );
    let out = silt(&ws, &app, &["check"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with(&format!(
            "error[package]: `remote` is required at two commits: {} (dependency `a` of `app`, \
             tag `v0.1.0`), {} (dependency `b` of `app`, tag `v0.1.0`) and {} (dependency \
             `c` of `app`, tag `v0.2.0`)\n",
            &first[..7],
            &first[..7],
            &second[..7]
        )) && err.contains(" at the same branch, tag or rev in every dependency on it")
            && !err.contains("write its URL one way"),
        "{err}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// `silt update` over a silt.lock it cannot read says so once, before
/// the dependencies it writes again. FAILS on the base: each line said
/// "added", as if there had been no lock.
#[test]
fn silt_update_over_a_lock_it_cannot_read_says_so() {
    let ws = fresh_workspace("update_unreadable_lock");
    write_package(
        &ws.join("calc"),
        "calc",
        &[],
        "lib.silt",
        "pub fn c() { 1 }\n",
    );
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["calc = { path = \"../calc\" }"],
        "main.silt",
        "fn main() {}\n",
    );
    fs::write(app.join("silt.lock"), "<<<<<<< HEAD\nversion = 1\n").unwrap();
    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        stderr(&out),
        "silt.lock could not be read (E0607): written again from silt.toml\n\
         calc: added, path ../calc\n"
    );
    let out = silt(&ws, &app, &["update"]);
    assert_eq!(stderr(&out), "silt.lock is up to date.\n");
    let _ = fs::remove_dir_all(&ws);
}

/// One key at two commits, required by two packages: each commit is
/// named with the package that requires it and the ref it gives. FAILS
/// on the base: "(via `remote`) and (via `remote`)", the same words twice.
#[test]
fn one_key_at_two_commits_names_who_requires_each() {
    let ws = fresh_workspace("one_key_two_commits");
    if !git_installed() {
        return;
    }
    let first = sibling_repository(&ws, "pub fn v() { 1 }\n");
    let repo = ws.join("lib");
    git(&ws, &repo, &["tag", "v0.1.0"]);
    fs::write(repo.join("src").join("lib.silt"), "pub fn v() { 2 }\n").unwrap();
    let second = commit_all(&ws, &repo, "two");
    let app = ws.join("app");
    // (A path dependency's git URL is relative to its own silt.toml.)
    write_package(
        &app.join("shared"),
        "shared",
        &["remote = { git = \"../../lib\", branch = \"main\" }"],
        "lib.silt",
        "pub fn w() { 1 }\n",
    );
    write_package(
        &app,
        "app",
        &[
            "remote = { git = \"../lib\", tag = \"v0.1.0\" }",
            "shared = { path = \"shared\" }",
        ],
        "main.silt",
        "fn main() {}\n",
    );
    let out = silt(&ws, &app, &["check"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with(&format!(
            "error[package]: `remote` is required at two commits: {} (dependency `remote` of \
             `app`, tag `v0.1.0`) and {} (dependency `remote` of `shared`, branch `main`)\n",
            &first[..7],
            &second[..7]
        )),
        "{err}"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// `silt update` says what changed in silt.lock: each dependency added,
/// moved or removed, with the commits and the version, or that it is up
/// to date. FAILS on the base: "Locked 2 dependencies." whether or not
/// anything moved.
#[test]
fn silt_update_says_what_moved() {
    let ws = fresh_workspace("update_says");
    if !git_installed() {
        return;
    }
    let first = sibling_repository(&ws, "pub fn v() { 1 }\n");
    let repo = ws.join("lib");
    git(&ws, &repo, &["tag", "v0.1.0"]);
    write_package(
        &ws.join("calc"),
        "calc",
        &[],
        "lib.silt",
        "pub fn c() { 1 }\n",
    );
    let app = ws.join("app");
    let deps = [
        "remote = { git = \"../lib\", tag = \"v0.1.0\" }",
        "calc = { path = \"../calc\" }",
    ];
    write_package(&app, "app", &deps, "main.silt", "fn main() {}\n");
    let update = || {
        let out = silt(&ws, &app, &["update"]);
        assert!(out.status.success(), "{}", stderr(&out));
        stderr(&out)
    };

    assert_eq!(
        update(),
        format!(
            "calc: added, path ../calc\nremote (../lib): added, tag `v0.1.0` at {}\n",
            &first[..7]
        )
    );
    assert_eq!(update(), "silt.lock is up to date.\n");

    // The tag moves to a commit of another version.
    fs::write(
        repo.join("silt.toml"),
        "[package]\nname = \"remote\"\nversion = \"0.2.0\"\n",
    )
    .unwrap();
    let second = commit_all(&ws, &repo, "two");
    git(&ws, &repo, &["tag", "-f", "v0.1.0"]);
    assert_eq!(
        update(),
        format!(
            "remote: {} -> {} (tag `v0.1.0` now names another commit), version 0.1.0 -> 0.2.0\n",
            &first[..7],
            &second[..7]
        )
    );

    // The same repository by another spelling of its URL (its absolute
    // path): the URL, then the pin once. FAIL before the review fix: the
    // same pin on both sides of an arrow.
    let absolute = format!(
        "remote = {{ git = {}, tag = \"v0.1.0\" }}",
        toml_path(&repo)
    );
    let spelled = [absolute.as_str(), "calc = { path = \"../calc\" }"];
    write_package(&app, "app", &spelled, "main.silt", "fn main() {}\n");
    let said = update();
    assert!(
        said.starts_with("remote: URL ../lib -> ")
            && said.ends_with(&format!(", tag `v0.1.0` at {}\n", &second[..7]))
            && said.lines().count() == 1,
        "{said}"
    );
    write_package(&app, "app", &deps, "main.silt", "fn main() {}\n");
    assert!(update().starts_with("remote: URL "));

    // The same commit from another repository (a clone), and then a
    // package of the same name from a directory: a name is not a
    // package, so one leaves and another comes. FAILS on the base: "URL
    // ../lib -> ../lib2", and "tag `v0.1.0` at ... -> path ../near", as
    // if one dependency had moved.
    git(&ws, &ws, &["clone", "--quiet", "lib", "lib2"]);
    let moved = [
        "remote = { git = \"../lib2\", tag = \"v0.1.0\" }",
        "calc = { path = \"../calc\" }",
    ];
    write_package(&app, "app", &moved, "main.silt", "fn main() {}\n");
    assert_eq!(
        update(),
        format!(
            "remote (../lib): removed\nremote (../lib2): added, tag `v0.1.0` at {}\n",
            &second[..7]
        )
    );
    write_package(
        &ws.join("near"),
        "remote",
        &[],
        "lib.silt",
        "pub fn v() { 3 }\n",
    );
    let near = [
        "remote = { path = \"../near\" }",
        "calc = { path = \"../calc\" }",
    ];
    write_package(&app, "app", &near, "main.silt", "fn main() {}\n");
    assert_eq!(
        update(),
        "remote (../lib2): removed\nremote: added, path ../near\n"
    );

    write_package(&app, "app", &deps[1..], "main.silt", "fn main() {}\n");
    assert_eq!(update(), "remote: removed\n");
    let _ = fs::remove_dir_all(&ws);
}

/// A dependency whose package changed its name is one line of
/// `silt update`, under the name silt.toml has it by. FAILS on the base:
/// "remote: removed" and "newer (../lib): added", which reads as if the
/// dependency had left.
#[test]
fn silt_update_says_a_package_changed_its_name() {
    let ws = fresh_workspace("update_renamed");
    if !git_installed() {
        return;
    }
    let first = sibling_repository(&ws, "pub fn v() { 1 }\n");
    let repo = ws.join("lib");
    let app = ws.join("app");
    let deps = ["remote = { git = \"../lib\", branch = \"main\" }"];
    write_package(&app, "app", &deps, "main.silt", "fn main() {}\n");
    let update = || {
        let out = silt(&ws, &app, &["update"]);
        assert!(out.status.success(), "{}", stderr(&out));
        stderr(&out)
    };
    update();
    fs::write(
        repo.join("silt.toml"),
        "[package]\nname = \"newer\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let second = commit_all(&ws, &repo, "renamed");
    assert_eq!(
        update(),
        format!(
            "remote: now named `newer`, {} -> {} (branch `main` moved)\n",
            &first[..7],
            &second[..7]
        )
    );
    assert_eq!(update(), "silt.lock is up to date.\n");
    let _ = fs::remove_dir_all(&ws);
}

/// A commit the repository does not have is said so: one silt.toml gives
/// in full, and one silt.lock pins that a force-push took away, with what
/// pins the commit there is now. FAILS on the base: git's own "reference
/// is not a tree", after the command that ran.
#[test]
fn a_commit_the_repository_does_not_have_is_not_found() {
    let ws = fresh_workspace("commit_gone");
    if !git_installed() {
        return;
    }
    sibling_repository(&ws, "pub fn v() { 1 }\n");
    let app = ws.join("app");
    let none = "0000000000000000000000000000000000000000";
    let rev = format!("remote = {{ git = \"../lib\", rev = \"{none}\" }}");
    write_package(&app, "app", &[&rev], "main.silt", "fn main() {}\n");
    let out = silt(&ws, &app, &["check"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(&format!("git ref not found: rev `{none}`")) && !err.contains("silt update"),
        "{err}"
    );

    let deps = ["remote = { git = \"../lib\", branch = \"main\" }"];
    write_package(&app, "app", &deps, "main.silt", "fn main() {}\n");
    assert!(silt(&ws, &app, &["check"]).status.success());
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    let pinned = (lock.split(|c: char| !c.is_ascii_hexdigit()))
        .find(|word| word.len() == 40)
        .expect("a pin")
        .to_string();
    fs::write(app.join("silt.lock"), lock.replace(&pinned, none)).unwrap();
    let out = silt(&ws, &app, &["check"]);
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.contains(&format!("git ref not found: rev `{none}`"))
            && err.contains("silt.lock pins this commit")
            && err.contains("run `silt update`"),
        "{err}"
    );
    assert!(silt(&ws, &app, &["update"]).status.success());
    assert!(silt(&ws, &app, &["check"]).status.success());
    let _ = fs::remove_dir_all(&ws);
}

/// `silt update <name>...` resolves only the named dependencies again:
/// the others keep the commits the lock pins, and a name that is no
/// dependency is an error that leaves the lock alone. FAILS on the base:
/// a name was an unexpected extra argument.
#[test]
fn silt_update_with_names_moves_only_those() {
    let ws = fresh_workspace("update_names");
    if !git_installed() {
        return;
    }
    let remote_first = sibling_repository(&ws, "pub fn v() { 1 }\n");
    let other_repo = ws.join("other");
    write_package(&other_repo, "other", &[], "lib.silt", "pub fn w() { 1 }\n");
    let other_first = commit_all(&ws, &other_repo, "one");
    let app = ws.join("app");
    let deps = [
        "remote = { git = \"../lib\", branch = \"main\" }",
        "other = { git = \"../other\", branch = \"main\" }",
    ];
    write_package(&app, "app", &deps, "main.silt", "fn main() {}\n");
    let update = |args: &[&str]| {
        let out = silt(&ws, &app, args);
        assert!(out.status.success(), "{}", stderr(&out));
        stderr(&out)
    };
    assert_eq!(
        update(&["update"]),
        format!(
            "other (../other): added, branch `main` at {}\nremote (../lib): added, branch `main` at {}\n",
            &other_first[..7],
            &remote_first[..7]
        )
    );

    // Both branches move; only the one named moves in the lock.
    fs::write(ws.join("lib/src/lib.silt"), "pub fn v() { 2 }\n").unwrap();
    let remote_second = commit_all(&ws, &ws.join("lib"), "two");
    fs::write(other_repo.join("src/lib.silt"), "pub fn w() { 2 }\n").unwrap();
    let other_second = commit_all(&ws, &other_repo, "two");
    assert_eq!(
        update(&["update", "remote"]),
        format!(
            "remote: {} -> {} (branch `main` moved)\n",
            &remote_first[..7],
            &remote_second[..7]
        )
    );
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert!(lock.contains(&other_first), "{lock}");
    assert!(!lock.contains(&other_second), "{lock}");

    // An unknown name: nothing is resolved, the lock stays.
    let out = silt(&ws, &app, &["update", "other", "nope"]);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert_eq!(
        stderr(&out),
        "error: silt update: no dependency 'nope' in silt.toml\n"
    );
    assert_eq!(fs::read_to_string(app.join("silt.lock")).unwrap(), lock);

    assert_eq!(
        update(&["update", "other"]),
        format!(
            "other: {} -> {} (branch `main` moved)\n",
            &other_first[..7],
            &other_second[..7]
        )
    );
    assert_eq!(
        update(&["update", "remote", "other"]),
        "silt.lock is up to date.\n"
    );
    let _ = fs::remove_dir_all(&ws);
}

/// `silt update c` moves `c` also where a dependency of the project
/// depends on it, at the same repository and branch: the graph holds `c`
/// once, at the commit the update resolved, as after `silt update`.
/// FAILS before the review fix: the project's dependency moved and the
/// path dependency's kept the old pin, "`c` is required at two commits".
#[test]
fn silt_update_with_a_name_moves_it_for_every_package_that_needs_it() {
    let ws = fresh_workspace("update_name_shared");
    if !git_installed() {
        return;
    }
    let first = sibling_repository(&ws, "pub fn v() { 1 }\n");
    let app = ws.join("app");
    let c = "c = { git = \"../lib\", branch = \"main\" }";
    // (A path dependency's git URL is relative to its own silt.toml.)
    write_package(
        &app.join("lib"),
        "shared",
        &["c = { git = \"../../lib\", branch = \"main\" }"],
        "lib.silt",
        "pub fn w() { 1 }\n",
    );
    write_package(
        &app,
        "app",
        &["shared = { path = \"lib\" }", c],
        "main.silt",
        "fn main() {}\n",
    );
    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));

    fs::write(ws.join("lib/src/lib.silt"), "pub fn v() { 2 }\n").unwrap();
    let second = commit_all(&ws, &ws.join("lib"), "two");
    let out = silt(&ws, &app, &["update", "c"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        stderr(&out),
        format!(
            "remote: {} -> {} (branch `main` moved)\n",
            &first[..7],
            &second[..7]
        )
    );
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert!(lock.contains(&second) && !lock.contains(&first), "{lock}");
    let _ = fs::remove_dir_all(&ws);
}

// ── The lockfile's checksum of a git dependency ──────────────────────

/// An app beside the repository `lib` (the package `remote`) that pins
/// it at its head by `rev`; it has run once, so the lock and the cached
/// checkout are there. Returns the app, the checkout and the checksum
/// the lock pins.
fn app_with_a_cached_git_dependency(ws: &Path) -> (PathBuf, PathBuf, String) {
    let head = sibling_repository(ws, "pub fn v() { \"from lib\" }\n");
    let app = ws.join("app");
    let dep = format!("remote = {{ git = \"../lib\", rev = \"{head}\" }}");
    write_package(
        &app,
        "app",
        &[&dep],
        "main.silt",
        "import remote\nfn main() { println(remote.v()) }\n",
    );
    let out = silt(ws, &app, &["run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "from lib\n");
    let url_dirs: Vec<PathBuf> = fs::read_dir(git_cache(ws))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(url_dirs.len(), 1, "{url_dirs:?}");
    let checkout = url_dirs[0].join(&head);
    assert!(checkout.is_dir(), "{}", checkout.display());
    (app.clone(), checkout, locked_checksum(&app))
}

/// Write `text` into the file `path` of a cached checkout, which silt
/// made read-only when it fetched it: as an editor that is told so may
/// still do.
#[allow(clippy::permissions_set_readonly_false)]
fn overwrite_read_only(path: &Path, text: impl AsRef<[u8]>) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    assert!(permissions.readonly(), "{} is writable", path.display());
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).unwrap();
    fs::write(path, text).unwrap();
}

/// A fetched checkout's files are read-only, its directories are not:
/// an edit is refused when it is made, and the checkout can be deleted
/// (`silt update` replaces it). FAILS on the base: the files were
/// writable.
#[test]
fn a_fetched_checkout_is_read_only() {
    let ws = fresh_workspace("checkout_read_only");
    if !git_installed() {
        return;
    }
    let (app, checkout, expected) = app_with_a_cached_git_dependency(&ws);
    for file in [
        checkout.join("silt.toml"),
        checkout.join("src").join("lib.silt"),
    ] {
        let permissions = fs::metadata(&file).unwrap().permissions();
        assert!(permissions.readonly(), "{} is writable", file.display());
    }
    for dir in [checkout.clone(), checkout.join("src")] {
        let permissions = fs::metadata(&dir).unwrap().permissions();
        assert!(!permissions.readonly(), "{} is read-only", dir.display());
    }
    assert!(fs::write(checkout.join("src").join("lib.silt"), "x").is_err());

    // `silt update` removes the checkout and fetches it again, read-only.
    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(locked_checksum(&app), expected);
    let lib = checkout.join("src").join("lib.silt");
    assert!(fs::metadata(&lib).unwrap().permissions().readonly());
    // And it can be deleted, as the checksum error's help says.
    fs::remove_dir_all(&checkout).unwrap();
    let _ = fs::remove_dir_all(&ws);
}

/// A fetched checkout holds the commit's files and not the clone's
/// history: the cache grows by the size of the code per commit, not by
/// the whole repository's. FAILS on the base: each checkout kept its
/// `.git`.
#[test]
fn a_fetched_checkout_holds_no_history() {
    let ws = fresh_workspace("checkout_no_history");
    if !git_installed() {
        return;
    }
    let (app, checkout, _) = app_with_a_cached_git_dependency(&ws);
    let entries = |dir: &Path| {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    assert_eq!(entries(&checkout), ["silt.toml", "src"]);
    // `silt update` fetches it again, with no history either, and the
    // program still runs from it.
    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(entries(&checkout), ["silt.toml", "src"]);
    let out = silt(&ws, &app, &["run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "from lib\n");
    let _ = fs::remove_dir_all(&ws);
}

/// The checksum of the one git dependency in the app's silt.lock.
fn locked_checksum(app: &Path) -> String {
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    lock.lines()
        .find_map(|line| line.strip_prefix("checksum = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or_else(|| panic!("no checksum in silt.lock:\n{lock}"))
        .to_string()
}

/// The checksum error of the dependency `remote`, whose lock pins
/// `expected`: its message, place, both checksums and the checkout.
fn assert_checksum_error(out: &Output, expected: &str, checkout: &Path) {
    let err = stderr(out);
    // The checkout as silt shows it: an absolute path, written as the
    // system writes it (`\` between its parts on Windows), ending in its
    // URL's directory of the cache and its commit. (Only a relative
    // package path is written with `/` on every system.)
    let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
    let checkout_shown = format!(
        "{}{}{}",
        name(checkout.parent().unwrap()),
        std::path::MAIN_SEPARATOR,
        name(checkout)
    );
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(
        err.starts_with(
            "error[package]: dependency `remote`: its checkout does not match the checksum \
             in silt.lock"
        ) && err.contains(" --> silt.toml:6:")
            && err.contains(&format!("= note: silt.lock: {expected}\n"))
            && err.contains("= note: found:     sha256:")
            && err.contains(&checkout_shown)
            && err.contains("so that the commit is fetched again"),
        "{err}"
    );
    // The checkout is named by its path, absolute, as the system has it:
    // no `../` from the app into the cache. FAILS on the base: shown as
    // `../cache/silt/git/...`.
    let canonical = fs::canonicalize(checkout.parent().unwrap())
        .unwrap()
        .join(checkout.file_name().unwrap())
        .display()
        .to_string();
    let plain = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical);
    assert!(
        err.contains(&format!(
            "= help: delete {plain} so that the commit is fetched again"
        )),
        "{err}"
    );
    let found = err
        .split("found:     ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap();
    assert_ne!(found, expected, "{err}");
}

/// A cached checkout that was changed after it was fetched is refused,
/// by a command that may write the lock and by one that may not, and
/// the lock is left as it was. FAILS on the base: the changed code ran.
#[test]
fn a_changed_checkout_in_the_cache_is_refused() {
    let ws = fresh_workspace("checksum_cache");
    if !git_installed() {
        return;
    }
    let (app, checkout, expected) = app_with_a_cached_git_dependency(&ws);
    overwrite_read_only(
        &checkout.join("src").join("lib.silt"),
        "pub fn v() { \"changed\" }\n",
    );
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();

    let out = silt(&ws, &app, &["run"]);
    assert_checksum_error(&out, &expected, &checkout);
    assert_eq!(stdout(&out), "");
    let out = silt(&ws, &app, &["disasm"]);
    assert_checksum_error(&out, &expected, &checkout);
    assert_eq!(fs::read_to_string(app.join("silt.lock")).unwrap(), lock);

    // As the help says: without the checkout, the commit is fetched
    // again, and its checksum is the lock's.
    fs::remove_dir_all(&checkout).unwrap();
    let out = silt(&ws, &app, &["run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "from lib\n");
    let _ = fs::remove_dir_all(&ws);
}

/// A lock whose checksum was changed by hand refuses the commit even
/// when it was just fetched. FAILS on the base: nothing compared it.
#[test]
fn a_lock_checksum_that_is_not_the_commit_s_is_refused() {
    let ws = fresh_workspace("checksum_lock");
    if !git_installed() {
        return;
    }
    let (app, checkout, expected) = app_with_a_cached_git_dependency(&ws);
    let wrong = format!("sha256:{}", "0".repeat(64));
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    fs::write(app.join("silt.lock"), lock.replace(&expected, &wrong)).unwrap();
    fs::remove_dir_all(&checkout).unwrap();

    let out = silt(&ws, &app, &["run"]);
    assert_checksum_error(&out, &wrong, &checkout);
    let _ = fs::remove_dir_all(&ws);
}

/// `silt update` takes nothing from the cache: it fetches the commit
/// afresh, pins what it fetched, and the changed checkout is replaced.
/// FAILS on the base: the changed checkout's checksum was pinned and
/// its code ran.
#[test]
fn silt_update_fetches_every_git_dependency_afresh() {
    let ws = fresh_workspace("checksum_update");
    if !git_installed() {
        return;
    }
    let (app, checkout, expected) = app_with_a_cached_git_dependency(&ws);
    overwrite_read_only(
        &checkout.join("src").join("lib.silt"),
        "pub fn v() { \"changed\" }\n",
    );

    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(locked_checksum(&app), expected);
    let out = silt(&ws, &app, &["run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "from lib\n");
    let _ = fs::remove_dir_all(&ws);
}

/// The way out that E0611's help gives always leads out: after a
/// hand-edited checksum, deleting the checkout gives the same error
/// (silt.lock was changed), and `silt update` pins the commit again.
/// FAILED before `silt update` fetched afresh: it compared the fresh
/// checkout in the cache with the edited lock, and refused.
#[test]
fn the_help_of_a_checksum_error_leads_out() {
    let ws = fresh_workspace("checksum_help");
    if !git_installed() {
        return;
    }
    let (app, checkout, expected) = app_with_a_cached_git_dependency(&ws);
    let wrong = format!("sha256:{}", "0".repeat(64));
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    fs::write(app.join("silt.lock"), lock.replace(&expected, &wrong)).unwrap();

    let out = silt(&ws, &app, &["run"]);
    assert_checksum_error(&out, &wrong, &checkout);
    fs::remove_dir_all(&checkout).unwrap();
    let out = silt(&ws, &app, &["run"]);
    assert_checksum_error(&out, &wrong, &checkout);
    assert!(
        stderr(&out).contains("run `silt update`"),
        "{}",
        stderr(&out)
    );
    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(locked_checksum(&app), expected);
    let out = silt(&ws, &app, &["run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "from lib\n");
    let _ = fs::remove_dir_all(&ws);
}

/// The checksum covers the dependency's silt.toml: a cached checkout
/// whose manifest was edited (here: a dependency added that points at a
/// path) is refused, and the lock is not written again. FAILS on the
/// base: the edited manifest was read and the lock rewritten with it.
#[test]
fn a_changed_manifest_in_a_cached_checkout_is_refused() {
    let ws = fresh_workspace("checksum_manifest");
    if !git_installed() {
        return;
    }
    let (app, checkout, expected) = app_with_a_cached_git_dependency(&ws);
    let other = ws.join("other");
    write_package(&other, "other", &[], "lib.silt", "pub fn o() { 1 }\n");
    let manifest = fs::read_to_string(checkout.join("silt.toml")).unwrap();
    overwrite_read_only(
        &checkout.join("silt.toml"),
        format!(
            "{manifest}\n[dependencies]\nother = {{ path = {} }}\n",
            toml_path(&other)
        ),
    );
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();

    let out = silt(&ws, &app, &["run"]);
    assert_checksum_error(&out, &expected, &checkout);
    assert_eq!(fs::read_to_string(app.join("silt.lock")).unwrap(), lock);
    let _ = fs::remove_dir_all(&ws);
}

// ── The lock written again ────────────────────────────────────────────

/// A dependency taken out of silt.toml by hand: the lock is written
/// again, and the line that says so does not call the dependencies new.
/// FAILS on the base: "Updating silt.lock for new dependencies in
/// silt.toml".
#[test]
fn a_dependency_taken_out_rewrites_the_lock_for_the_dependencies() {
    let ws = fresh_workspace("lock_dep_removed");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["calc = { path = \"../calc\" }"],
        "main.silt",
        "fn main() {}\n",
    );
    write_package(
        &ws.join("calc"),
        "calc",
        &[],
        "lib.silt",
        "pub fn two() { 2 }\n",
    );
    let first = silt(&ws, &app, &["check"]);
    assert!(first.status.success(), "{}", stderr(&first));

    write_package(&app, "app", &[], "main.silt", "fn main() {}\n");
    let out = silt(&ws, &app, &["check"]);

    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(
        stderr(&out),
        "Updating silt.lock for the dependencies in silt.toml\nchecked 1 module: no errors\n"
    );
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert!(!lock.contains("calc"), "{lock}");
    let _ = fs::remove_dir_all(&ws);
}

// ── A git dependency stays inside its checkout ────────────────────────

/// A repository `lib` beside the app holding the package `remote`,
/// whose manifest names the dependencies `deps`, and a package `private`
/// at `ws/private`, outside every checkout. The app depends on `remote`
/// by git.
fn app_with_a_remote_naming(ws: &Path, deps: &[&str]) -> PathBuf {
    write_package(
        &ws.join("private"),
        "private",
        &[],
        "lib.silt",
        "pub fn secret() { \"PRIVATE\" }\n",
    );
    let repo = ws.join("lib");
    write_package(
        &repo,
        "remote",
        deps,
        "lib.silt",
        "pub fn v() { \"from lib\" }\n",
    );
    commit_all(ws, &repo, "one");
    let app = ws.join("app");
    write_package(
        &app,
        "app",
        &["remote = { git = \"../lib\", branch = \"main\" }"],
        "main.silt",
        "import remote\nfn main() { println(remote.v()) }\n",
    );
    app
}

/// FAILS on the base: the package fetched over git read `ws/private`
/// through its path dependency, by an absolute path or by `..`, and
/// through a git dependency on a repository of this machine.
#[test]
fn a_git_dependency_reaches_nothing_outside_its_checkout() {
    if !git_installed() {
        return;
    }
    let private = |ws: &Path| ws.join("private").display().to_string().replace('\\', "/");
    let cases: Vec<(&str, Box<dyn Fn(&Path) -> String>, &str)> = vec![
        (
            "absolute",
            Box::new(move |ws| format!("private = {{ path = \"{}\" }}", private(ws))),
            "is outside the checkout of this package, which was fetched over git",
        ),
        (
            "dotdot",
            Box::new(|_| "private = { path = \"../../../../../../../../private\" }".to_string()),
            "is outside the checkout of this package, which was fetched over git",
        ),
        (
            "local_git",
            Box::new(move |ws| {
                let url = ws.join("lib").display().to_string().replace('\\', "/");
                format!("again = {{ git = \"{url}\", branch = \"main\" }}")
            }),
            "is a repository on this machine, and this package was fetched over git",
        ),
        (
            "file_url",
            Box::new(|_| "again = { git = \"file:///nowhere/lib\", branch = \"main\" }".into()),
            "is a repository on this machine, and this package was fetched over git",
        ),
    ];
    for (tag, dep, expected) in cases {
        let ws = fresh_workspace(&format!("outside_{tag}"));
        let app = app_with_a_remote_naming(&ws, &[&dep(&ws)]);
        let out = silt(&ws, &app, &["check"]);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{tag}: {err}");
        assert!(err.contains(expected), "{tag}: {err}");
        assert!(
            err.contains("a package fetched over git reads only its own files"),
            "{tag}: {err}"
        );
        let _ = fs::remove_dir_all(&ws);
    }
}

/// A path dependency inside the checkout is the package's own; the
/// project's own manifest may name any path and any repository.
#[test]
fn a_git_dependency_may_name_a_path_inside_its_checkout() {
    if !git_installed() {
        return;
    }
    let ws = fresh_workspace("inside_checkout");
    write_package(
        &ws.join("lib").join("inner"),
        "inner",
        &[],
        "lib.silt",
        "pub fn w() { \"inner\" }\n",
    );
    let app = app_with_a_remote_naming(&ws, &["inner = { path = \"inner\" }"]);
    let out = silt(&ws, &app, &["run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "from lib\n");
    // The project names the package outside by an absolute path.
    let private = ws.join("private").display().to_string().replace('\\', "/");
    write_package(
        &app,
        "app",
        &[
            "remote = { git = \"../lib\", branch = \"main\" }",
            &format!("private = {{ path = \"{private}\" }}"),
        ],
        "main.silt",
        "import private\nfn main() { println(private.secret()) }\n",
    );
    let out = silt(&ws, &app, &["run"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "PRIVATE\n");
    let _ = fs::remove_dir_all(&ws);
}

// ── The environment and the configuration of the user's git ───────────

/// The checkouts in the cache of `ws`.
fn checkouts(ws: &Path) -> Vec<PathBuf> {
    fs::read_dir(git_cache(ws))
        .unwrap()
        .flatten()
        .flat_map(|repository| fs::read_dir(repository.path()).unwrap().flatten())
        .map(|checkout| checkout.path())
        .collect()
}

/// silt run by a git hook, or by `git rebase --exec`, acts on the
/// repositories it fetches and never on the one the hook is of, which
/// git names in the environment: the user's branch, index and files are
/// as they were. FAILS on the base: silt's own `git checkout` wrote the
/// dependency's files into the user's index and detached the HEAD (the
/// staged change was lost), or the fetch failed.
#[test]
fn silt_in_a_git_hook_leaves_the_user_s_repository_alone() {
    if !git_installed() {
        return;
    }
    // Each with the variables git sets there, by their place in the
    // app's repository.
    let cases: [(&str, &[(&str, &str)]); 6] = [
        (
            "linked_worktree",
            &[("GIT_DIR", ".git"), ("GIT_INDEX_FILE", ".git/index")],
        ),
        ("commit_all", &[("GIT_INDEX_FILE", ".git/index")]),
        ("work_tree", &[("GIT_DIR", ".git"), ("GIT_WORK_TREE", ".")]),
        (
            "objects",
            &[
                ("GIT_OBJECT_DIRECTORY", ".git/objects"),
                ("GIT_COMMON_DIR", ".git"),
            ],
        ),
        ("push", &[("GIT_QUARANTINE_PATH", ".git/objects")]),
        ("namespace", &[("GIT_NAMESPACE", "elsewhere")]),
    ];
    for (tag, set) in cases {
        let ws = fresh_workspace(&format!("hook_{tag}"));
        let app = app_with_a_remote_naming(&ws, &[]);
        fs::write(app.join(".gitignore"), "silt.lock\n").unwrap();
        commit_all(&ws, &app, "app");
        fs::write(app.join("notes.txt"), "mine\n").unwrap();
        git(&ws, &app, &["add", "notes.txt"]);
        let state = || {
            [
                git(&ws, &app, &["symbolic-ref", "HEAD"]),
                git(&ws, &app, &["rev-parse", "HEAD"]),
                git(&ws, &app, &["ls-files", "--stage"]),
                git(&ws, &app, &["status", "--short"]),
            ]
        };
        let before = state();
        assert_eq!(before[3], "A  notes.txt", "{tag}");

        let places: Vec<(&str, PathBuf)> = set
            .iter()
            .map(|(name, place)| match *name {
                "GIT_NAMESPACE" => (*name, PathBuf::from(place)),
                _ => (*name, app.join(place)),
            })
            .collect();
        let env: Vec<(&str, &Path)> = places.iter().map(|(n, p)| (*n, p.as_path())).collect();
        let out = silt_with(&ws, &app, &["run"], &env);
        assert_eq!(stdout(&out), "from lib\n", "{tag}: {}", stderr(&out));
        assert_eq!(state(), before, "{tag}");
        let _ = fs::remove_dir_all(&ws);
    }
}

/// A checkout holds the bytes of its commit whatever the user's git
/// configuration makes of line ends, so its checksum is the same on
/// every machine. FAILS on the base: with `core.autocrlf = true` (what
/// Git for Windows proposes) or an attributes file of the user's, "its
/// checkout does not match the checksum in silt.lock".
#[test]
fn a_checkout_is_the_same_bytes_under_any_git_configuration() {
    if !git_installed() {
        return;
    }
    let ws = fresh_workspace("line_ends");
    let app = app_with_a_remote_naming(&ws, &[]);
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&out), "from lib\n", "{}", stderr(&out));
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();

    let attributes = ws.join("attributes");
    fs::write(&attributes, "* text eol=crlf\n").unwrap();
    // A template of the user's, with an attributes file and hooks; the
    // hooks also by `core.hooksPath`.
    let template = ws.join("template");
    fs::create_dir_all(template.join("info")).unwrap();
    fs::create_dir_all(template.join("hooks")).unwrap();
    fs::copy(&attributes, template.join("info").join("attributes")).unwrap();
    let shown = |path: &Path| path.display().to_string().replace('\\', "/");
    let marker = ws.join("hook_ran");
    let script = format!("#!/bin/sh\necho ran > '{}'\n", shown(&marker));
    // (The second runs in a clone that writes no files too.)
    for name in ["post-checkout", "reference-transaction"] {
        let hook = template.join("hooks").join(name);
        fs::write(&hook, &script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let (attributes, template) = (shown(&attributes), shown(&template));
    for config in [
        "[core]\n\tautocrlf = true\n".to_string(),
        "[core]\n\tautocrlf = true\n\teol = crlf\n".to_string(),
        format!("[core]\n\tattributesFile = \"{attributes}\"\n"),
        format!("[init]\n\ttemplateDir = \"{template}\"\n"),
        format!("[core]\n\thooksPath = \"{template}/hooks\"\n"),
    ] {
        fs::remove_dir_all(git_cache(&ws)).unwrap();
        fs::write(ws.join("gitconfig"), &config).unwrap();
        let out = silt(&ws, &app, &["run"]);
        assert_eq!(stdout(&out), "from lib\n", "{config}: {}", stderr(&out));
        let checkout = checkouts(&ws).remove(0);
        let manifest = fs::read_to_string(checkout.join("silt.toml")).unwrap();
        assert!(!manifest.contains('\r'), "{config}: {manifest:?}");
        assert!(!marker.exists(), "{config}: a hook of the user's ran");
        // A lock made under that configuration is the same lock.
        fs::remove_file(app.join("silt.lock")).unwrap();
        let out = silt(&ws, &app, &["check"]);
        assert!(out.status.success(), "{config}: {}", stderr(&out));
        assert_eq!(
            fs::read_to_string(app.join("silt.lock")).unwrap(),
            lock,
            "{config}"
        );
    }
    let _ = fs::remove_dir_all(&ws);
}

/// A pin is a commit of the repository it names: a silt.lock that names
/// one repository and pins a commit of another, whose checkout is in the
/// cache, is refused, for a URL of the network and for a local
/// repository that is there. FAILS on the base: the other repository's
/// code ran, and nothing was contacted.
#[test]
fn a_pin_is_a_commit_of_the_repository_it_names() {
    if !git_installed() {
        return;
    }
    let ws = fresh_workspace("other_repository");
    let head = sibling_repository(&ws, "pub fn v() { \"from lib\" }\n");
    write_package(
        &ws.join("trusted"),
        "remote",
        &[],
        "lib.silt",
        "pub fn v() { \"trusted\" }\n",
    );
    commit_all(&ws, &ws.join("trusted"), "trusted");
    let app = ws.join("app");
    let main = "import remote\nfn main() { println(remote.v()) }\n";
    let naming = |url: &str| format!("remote = {{ git = \"{url}\", branch = \"main\" }}");
    write_package(&app, "app", &[&naming("../lib")], "main.silt", main);
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&out), "from lib\n", "{}", stderr(&out));
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert!(lock.contains(&head), "{lock}");

    // (Nothing listens on port 1 of this machine: git cannot fetch.)
    for (url, why) in [
        (
            "https://127.0.0.1:1/trusted.git",
            "git command failed".to_string(),
        ),
        ("../trusted", format!("git ref not found: rev `{head}`")),
    ] {
        write_package(&app, "app", &[&naming(url)], "main.silt", main);
        fs::write(app.join("silt.lock"), lock.replace("../lib", url)).unwrap();
        for command in ["run", "disasm"] {
            let out = silt(&ws, &app, &[command]);
            assert_eq!(out.status.code(), Some(1), "{url}: {}", stderr(&out));
            assert_eq!(stdout(&out), "", "{url}");
            assert!(stderr(&out).contains(&why), "{url}: {}", stderr(&out));
        }
    }
    let _ = fs::remove_dir_all(&ws);
}

// ── A package inside the checkout of a git dependency ─────────────────

/// [`app_with_a_remote_naming`] a package `inner` in its own repository,
/// whose word `remote.v()` gives; the app has run once.
fn app_with_an_inner_package(ws: &Path) -> PathBuf {
    write_package(
        &ws.join("lib").join("inner"),
        "inner",
        &[],
        "lib.silt",
        "pub fn w() { \"honest\" }\n",
    );
    let app = app_with_a_remote_naming(ws, &["inner = { path = \"inner\" }"]);
    fs::write(
        ws.join("lib").join("src").join("lib.silt"),
        "import inner\npub fn v() { inner.w() }\n",
    )
    .unwrap();
    commit_all(ws, &ws.join("lib"), "two");
    let out = silt(ws, &app, &["run"]);
    assert_eq!(stdout(&out), "honest\n", "{}", stderr(&out));
    app
}

/// The entry of `name` in the app's silt.lock.
fn lock_entry(app: &Path, name: &str) -> String {
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    lock.split("[[package]]\n")
        .find(|entry| entry.starts_with(&format!("name = \"{name}\"\n")))
        .unwrap_or_else(|| panic!("no entry of `{name}` in silt.lock:\n{lock}"))
        .trim_end()
        .to_string()
}

/// A package in the checkout of a git dependency is locked as a part of
/// that repository, so the lock holds on a machine whose cache is
/// elsewhere, for a command that may not write it too. FAILS on the
/// base: locked by its path in this machine's cache, so another machine
/// wrote the lock again and `silt disasm` refused it.
#[test]
fn a_package_in_a_git_checkout_is_locked_by_its_repository() {
    if !git_installed() {
        return;
    }
    let ws = fresh_workspace("inner_lock");
    let app = app_with_an_inner_package(&ws);
    let head = git(&ws, &ws.join("lib"), &["rev-parse", "HEAD"]);
    let remote = lock_entry(&app, "remote");
    let inner = lock_entry(&app, "inner");
    let source = format!("source = {{ git = \"../lib\", branch = \"main\", rev = \"{head}\"");
    assert!(remote.contains(&format!("{source} }}\n")), "{remote}");
    assert!(
        inner.contains(&format!(
            "{source}, path = \"inner\" }}\nchecksum = \"sha256:"
        )),
        "{inner}"
    );
    let checksum = |entry: &str| entry.rsplit_once("checksum = ").unwrap().1.to_string();
    assert_ne!(checksum(&remote), checksum(&inner));

    // Another machine: another place for the cache, which is empty.
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    let elsewhere = ws.join("elsewhere").join("cache");
    let env: [(&str, &Path); 2] = [("XDG_CACHE_HOME", &elsewhere), ("LOCALAPPDATA", &elsewhere)];
    for command in ["disasm", "run", "check"] {
        let out = silt_with(&ws, &app, &[command], &env);
        assert!(out.status.success(), "{command}: {}", stderr(&out));
        assert!(!stderr(&out).contains("silt.lock"), "{}", stderr(&out));
        assert_eq!(fs::read_to_string(app.join("silt.lock")).unwrap(), lock);
    }
    let _ = fs::remove_dir_all(&ws);
}

/// The sources of a package in the checkout of a git dependency have a
/// checksum too, and the help of the error leads out of it. FAILS on the
/// base: the changed code ran.
#[test]
fn a_changed_package_in_a_git_checkout_is_refused() {
    if !git_installed() {
        return;
    }
    let ws = fresh_workspace("inner_changed");
    let app = app_with_an_inner_package(&ws);
    let checkout = checkouts(&ws).remove(0);
    overwrite_read_only(
        &checkout.join("inner").join("src").join("lib.silt"),
        "pub fn w() { \"changed\" }\n",
    );
    for command in ["run", "disasm"] {
        let out = silt(&ws, &app, &[command]);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert_eq!(stdout(&out), "");
        assert!(
            err.starts_with(
                "error[package]: dependency `inner`: its checkout does not match the \
                 checksum in silt.lock"
            ),
            "{err}"
        );
        // What the help says to delete is the whole checkout: without
        // `inner` alone, its path would not exist.
        let commit = checkout.file_name().unwrap().to_string_lossy();
        assert!(
            err.contains(&format!("{commit} so that the commit is fetched again")),
            "{err}"
        );
        // Nothing is wrong in the repository.
        assert!(!err.contains("fixed in its repository"), "{err}");
    }
    fs::remove_dir_all(&checkout).unwrap();
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&out), "honest\n", "{}", stderr(&out));

    // `silt update` of the dependency takes nothing from the cache.
    overwrite_read_only(
        &checkouts(&ws)[0].join("inner").join("src").join("lib.silt"),
        "pub fn w() { \"changed\" }\n",
    );
    let out = silt(&ws, &app, &["update", "remote"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&out), "honest\n", "{}", stderr(&out));
    let _ = fs::remove_dir_all(&ws);
}

/// A lock that names such a package by a path (as silt wrote it before)
/// is read: `silt check` writes that entry again and keeps every commit,
/// though the branch has moved. And `silt update` says of each package
/// of the repository that it moved, on one line.
#[test]
fn a_lock_that_names_a_package_in_a_checkout_by_a_path_is_written_again() {
    if !git_installed() {
        return;
    }
    let ws = fresh_workspace("inner_old_lock");
    let app = app_with_an_inner_package(&ws);
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    let old = git(&ws, &ws.join("lib"), &["rev-parse", "HEAD"]);
    fs::write(
        ws.join("lib").join("inner").join("src").join("lib.silt"),
        "pub fn w() { \"moved\" }\n",
    )
    .unwrap();
    let new = commit_all(&ws, &ws.join("lib"), "three");

    let inner = lock_entry(&app, "inner");
    let by_path = format!(
        "name = \"inner\"\nversion = \"0.1.0\"\n\
         source = {{ path = \"../cache/silt/git/0011223344556677/{old}/inner\" }}"
    );
    fs::write(app.join("silt.lock"), lock.replace(&inner, &by_path)).unwrap();
    let out = silt(&ws, &app, &["disasm"]);
    let err = stderr(&out);
    assert!(
        err.contains("silt.lock is out of date for dependency `inner`")
            && err.contains("help: run `silt check` to write silt.lock again"),
        "{err}"
    );
    // Not `silt update`, which would move the pin and run other code; and
    // nothing is wrong in the repository.
    assert!(
        !err.contains("silt update") && !err.contains("fixed in its repository"),
        "{err}"
    );
    // What the help says: the lock is written again with the same commit.
    let out = silt(&ws, &app, &["check"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("Updating silt.lock"),
        "{}",
        stderr(&out)
    );
    assert!(lock.contains(&old), "{lock}");
    assert_eq!(fs::read_to_string(app.join("silt.lock")).unwrap(), lock);
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&out), "honest\n", "{}", stderr(&out));

    let out = silt(&ws, &app, &["update"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let moved = format!("{} -> {} (branch `main` moved)", &old[..7], &new[..7]);
    let said = stdout(&out) + &stderr(&out);
    for name in ["inner", "remote"] {
        assert!(said.contains(&format!("{name}: {moved}\n")), "{said}");
    }
    let _ = fs::remove_dir_all(&ws);
}

/// A path to the root of the checkout, from a package in it, is the git
/// package itself. FAILS on the base: a second package of the same files,
/// locked by its path in the cache.
#[test]
fn a_path_to_the_root_of_a_checkout_is_the_git_package() {
    if !git_installed() {
        return;
    }
    let ws = fresh_workspace("inner_to_root");
    write_package(
        &ws.join("lib").join("inner"),
        "inner",
        &["outer = { path = \"..\" }"],
        "lib.silt",
        "pub fn w() { \"inner\" }\n",
    );
    let app = app_with_a_remote_naming(&ws, &["inner = { path = \"inner\" }"]);
    let out = silt(&ws, &app, &["run"]);
    assert_eq!(stdout(&out), "from lib\n", "{}", stderr(&out));
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert_eq!(lock.matches("[[package]]").count(), 3, "{lock}");
    assert_eq!(lock.matches("source = { git = ").count(), 2, "{lock}");
    let _ = fs::remove_dir_all(&ws);
}
