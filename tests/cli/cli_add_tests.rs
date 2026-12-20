//! End-to-end tests for `silt add` (PR 5 of the v0.7 package manager).
//!
//! Each test stages a real on-disk package layout (silt.toml + src/)
//! and shells out to the `silt` binary so the full CLI dispatch path
//! is covered, including manifest discovery, name validation,
//! `toml_edit`-based mutation, and lockfile regeneration.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn silt_cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_silt"))
}

fn fresh_workspace(prefix: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("silt_add_tests_{prefix}_{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Write a Cargo-style silt package: `silt.toml` + `src/main.silt`.
fn write_app_package(dir: &Path, pkg_name: &str, main_body: &str) {
    fs::create_dir_all(dir).unwrap();
    let manifest = format!("[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\n");
    fs::write(dir.join("silt.toml"), manifest).unwrap();
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("main.silt"), main_body).unwrap();
}

/// Write a library package with `src/lib.silt`.
fn write_lib_package(dir: &Path, pkg_name: &str, lib_body: &str) {
    fs::create_dir_all(dir).unwrap();
    let manifest = format!("[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\n");
    fs::write(dir.join("silt.toml"), manifest).unwrap();
    let src = dir.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("lib.silt"), lib_body).unwrap();
}

#[test]
fn test_add_to_fresh_manifest() {
    let ws = fresh_workspace("fresh");
    let app = ws.join("app");
    let calc = ws.join("calc");
    write_app_package(&app, "the_app", "fn main() {}\n");
    write_lib_package(&calc, "calc", "pub fn one() { 1 }\n");

    let out = silt_cmd()
        .args(["add", "calc", "--path", "../calc"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "silt add failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert!(
        manifest.contains("[dependencies]"),
        "manifest missing [dependencies]:\n{manifest}"
    );
    assert!(
        manifest.contains("calc")
            && manifest.contains("path")
            && (manifest.contains("../calc") || manifest.contains("..\\calc")),
        "manifest missing calc entry:\n{manifest}"
    );
    assert!(
        app.join("silt.lock").is_file(),
        "silt.lock should have been generated"
    );
    let lock = fs::read_to_string(app.join("silt.lock")).unwrap();
    assert!(
        lock.contains("name = \"calc\""),
        "lock missing calc:\n{lock}"
    );
    assert!(
        lock.contains("name = \"the_app\""),
        "lock missing the_app:\n{lock}"
    );
}

#[test]
fn test_add_when_dependencies_section_missing() {
    let ws = fresh_workspace("missing_deps_section");
    let app = ws.join("app");
    let calc = ws.join("calc");
    write_app_package(&app, "no_deps_yet", "fn main() {}\n");
    write_lib_package(&calc, "calc", "pub fn x() { 1 }\n");

    // Sanity check: manifest currently has no [dependencies] header.
    let pre = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert!(
        !pre.contains("[dependencies]"),
        "precondition failed:\n{pre}"
    );

    let out = silt_cmd()
        .args(["add", "calc", "--path", "../calc"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "silt add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let post = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert!(
        post.contains("[dependencies]"),
        "missing [dependencies] header after add:\n{post}"
    );
}

#[test]
fn test_add_when_dependencies_section_exists() {
    let ws = fresh_workspace("existing_deps_section");
    let app = ws.join("app");
    let calc = ws.join("calc");
    let extra = ws.join("extra");
    write_lib_package(&calc, "calc", "pub fn one() { 1 }\n");
    write_lib_package(&extra, "extra", "pub fn two() { 2 }\n");

    fs::create_dir_all(&app).unwrap();
    fs::write(
        app.join("silt.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ncalc = { path = \"../calc\" }\n",
    )
    .unwrap();
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(app.join("src/main.silt"), "fn main() {}\n").unwrap();

    let out = silt_cmd()
        .args(["add", "extra", "--path", "../extra"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "silt add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert!(
        manifest.contains("calc"),
        "existing calc entry was lost:\n{manifest}"
    );
    assert!(
        manifest.contains("extra"),
        "new extra entry missing:\n{manifest}"
    );
}

#[test]
fn test_add_preserves_formatting() {
    let ws = fresh_workspace("preserve_fmt");
    let app = ws.join("app");
    let calc = ws.join("calc");
    write_lib_package(&calc, "calc", "pub fn one() { 1 }\n");

    // Manifest with comments and unusual whitespace in unrelated tables.
    fs::create_dir_all(&app).unwrap();
    let original = "# Top-level comment about the package\n\
                    [package]\n\
                    # Inline comment about name\n\
                    name = \"fmt_app\"\n\
                    version    =    \"0.1.0\"   # weird spacing\n\
                    \n\
                    # ── User-styled separator ──\n\
                    [dependencies]\n\
                    # existing dep stays put\n\
                    other = { path = \"../other\" }\n";
    fs::write(app.join("silt.toml"), original).unwrap();
    fs::create_dir_all(app.join("src")).unwrap();
    fs::write(app.join("src/main.silt"), "fn main() {}\n").unwrap();
    // We're never going to run the lock for this test, but
    // `silt add` regenerates one — make `other` resolvable so the
    // lock step doesn't error.
    let other = ws.join("other");
    write_lib_package(&other, "other", "pub fn other() { 1 }\n");

    let out = silt_cmd()
        .args(["add", "calc", "--path", "../calc"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "silt add failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let post = fs::read_to_string(app.join("silt.toml")).unwrap();
    // Comments survive verbatim.
    assert!(
        post.contains("# Top-level comment about the package"),
        "top-level comment lost:\n{post}"
    );
    assert!(
        post.contains("# Inline comment about name"),
        "inline comment lost:\n{post}"
    );
    assert!(
        post.contains("# ── User-styled separator ──"),
        "separator comment lost:\n{post}"
    );
    assert!(
        post.contains("# existing dep stays put"),
        "dep comment lost:\n{post}"
    );
    // Weird spacing on the version line is preserved.
    assert!(
        post.contains("version    =    \"0.1.0\""),
        "weird spacing lost:\n{post}"
    );
    // Existing dep retained, new dep added.
    assert!(post.contains("other"), "existing dep removed:\n{post}");
    assert!(post.contains("calc"), "new dep missing:\n{post}");
}

#[test]
fn test_add_fails_on_duplicate() {
    let ws = fresh_workspace("dup");
    let app = ws.join("app");
    let foo = ws.join("foo");
    write_app_package(&app, "dup_app", "fn main() {}\n");
    write_lib_package(&foo, "foo", "pub fn x() { 1 }\n");

    let first = silt_cmd()
        .args(["add", "foo", "--path", "../foo"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(first.status.success(), "first add failed");

    let second = silt_cmd()
        .args(["add", "foo", "--path", "../foo"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!second.status.success(), "second add should have failed");
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("dependency 'foo' is already declared"),
        "expected 'already declared' diagnostic; got: {stderr}"
    );
    // The way forward. FAIL before: the error said nothing more.
    assert!(
        stderr.ends_with(
            "is already declared\n  = help: to change it, edit its line in silt.toml, or run \
             `silt remove foo` first\n"
        ),
        "{stderr}"
    );
}

#[test]
fn test_add_fails_on_missing_path() {
    let ws = fresh_workspace("missing_path");
    let app = ws.join("app");
    write_app_package(&app, "miss_app", "fn main() {}\n");

    let out = silt_cmd()
        .args(["add", "ghost", "--path", "/does/not/exist/anywhere"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!out.status.success(), "add should have failed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("does not exist"),
        "expected 'does not exist' diagnostic; got: {stderr}"
    );
}

#[test]
fn test_add_fails_on_non_package_path() {
    let ws = fresh_workspace("non_pkg_path");
    let app = ws.join("app");
    let empty = ws.join("empty_dir");
    write_app_package(&app, "non_pkg_app", "fn main() {}\n");
    fs::create_dir_all(&empty).unwrap();
    fs::write(empty.join("README.md"), "# nope\n").unwrap();

    let out = silt_cmd()
        .args(["add", "empty", "--path", "../empty_dir"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!out.status.success(), "add should have failed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is not a silt package") && stderr.contains("no silt.toml"),
        "expected 'is not a silt package (no silt.toml found)' diagnostic; got: {stderr}"
    );
}

#[test]
fn test_add_fails_on_invalid_name() {
    let ws = fresh_workspace("bad_name");
    let app = ws.join("app");
    let foo = ws.join("foo");
    write_app_package(&app, "bad_name_app", "fn main() {}\n");
    write_lib_package(&foo, "foo", "pub fn x() { 1 }\n");

    let out = silt_cmd()
        .args(["add", "Foo", "--path", "../foo"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "add with uppercase name should have failed"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("`Foo` is not a valid name: use lowercase letters, digits and `_`, not starting with a digit"),
        "expected the name error; got: {stderr}"
    );
}

#[test]
fn test_add_fails_on_builtin_collision() {
    let ws = fresh_workspace("builtin_clash");
    let app = ws.join("app");
    let pkg = ws.join("listpkg");
    write_app_package(&app, "builtin_clash_app", "fn main() {}\n");
    write_lib_package(&pkg, "listpkg", "pub fn x() { 1 }\n");

    let out = silt_cmd()
        .args(["add", "list", "--path", "../listpkg"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "add with builtin name should have failed"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("builtin module") && stderr.contains("list"),
        "expected builtin-collision diagnostic; got: {stderr}"
    );
}

#[test]
fn test_add_outside_package_errors() {
    let ws = fresh_workspace("outside");
    // No silt.toml in `ws` — straight to `silt add` from the bare tmp dir.
    let bar = ws.join("bar");
    fs::create_dir_all(&bar).unwrap();

    let out = silt_cmd()
        .args(["add", "foo", "--path", "bar"])
        .current_dir(&ws)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "add outside a package should have failed"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    // (One text for add, remove and update, R16 CS-TL-10.)
    assert_eq!(
        stderr,
        "error: silt add: must be run inside a silt package (no silt.toml found in this \
         directory or any parent)\n"
    );
}

// ── Git-dep tests (PR 2 of v0.8) ───────────────────────────────────────
//
// These are hermetic: `silt add --git` does an `ls-remote` reachability
// check + a ref resolution call before mutating the manifest. We point
// at a localhost-loopback URL with a port we expect nothing to be
// listening on so the network call fails fast and deterministically.
// The "happy path" tests therefore expect a *failure* at the
// reachability stage and assert that the manifest was *not* written —
// then a second batch of tests asserts the parser-level errors fire
// without ever touching the network.

/// A localhost URL on a port nothing should be bound to. Used to
/// guarantee the `silt add --git` reachability check fails predictably
/// in hermetic mode (no DNS, no TLS handshake, just an immediate
/// "Connection refused").
const UNREACHABLE_GIT_URL: &str = "http://127.0.0.1:1/__silt_test_unreachable__.git";

/// Hermetic happy-path: `silt add --git --rev` rejects the dep at the
/// reachability step (no real server at the test URL), and the
/// manifest is left unchanged. This is the best we can assert without
/// network access; the network-gated tests below cover the success
/// path against a real repo.
#[test]
fn test_add_git_with_rev_unreachable_blocks_manifest_write() {
    let ws = fresh_workspace("git_rev");
    let app = ws.join("app");
    write_app_package(&app, "git_rev_app", "fn main() {}\n");
    let pre = fs::read_to_string(app.join("silt.toml")).unwrap();

    let out = silt_cmd()
        .args([
            "add",
            "foo",
            "--git",
            UNREACHABLE_GIT_URL,
            "--rev",
            "abc1234",
        ])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "expected unreachable URL to fail; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("error[package]: git dependency `foo`")
            && stderr.contains("silt add left silt.toml as it was"),
        "expected the graph's git error at the new entry; got: {stderr}"
    );
    let post = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert_eq!(
        pre, post,
        "manifest should not have been mutated when reachability fails"
    );
}

/// Hermetic happy-path for `--branch` form: same shape as the rev test.
#[test]
fn test_add_git_with_branch_unreachable_blocks_manifest_write() {
    let ws = fresh_workspace("git_branch");
    let app = ws.join("app");
    write_app_package(&app, "git_branch_app", "fn main() {}\n");
    let pre = fs::read_to_string(app.join("silt.toml")).unwrap();

    let out = silt_cmd()
        .args([
            "add",
            "foo",
            "--git",
            UNREACHABLE_GIT_URL,
            "--branch",
            "main",
        ])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected unreachable URL to fail");
    let post = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert_eq!(pre, post, "manifest must remain untouched on failure");
}

/// Hermetic happy-path for `--tag` form: same shape as above.
#[test]
fn test_add_git_with_tag_unreachable_blocks_manifest_write() {
    let ws = fresh_workspace("git_tag");
    let app = ws.join("app");
    write_app_package(&app, "git_tag_app", "fn main() {}\n");
    let pre = fs::read_to_string(app.join("silt.toml")).unwrap();

    let out = silt_cmd()
        .args([
            "add",
            "foo",
            "--git",
            UNREACHABLE_GIT_URL,
            "--tag",
            "v1.0.0",
        ])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected unreachable URL to fail");
    let post = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert_eq!(pre, post, "manifest must remain untouched on failure");
}

/// `--git` and `--path` together is a usage error — the two source
/// kinds are mutually exclusive.
#[test]
fn test_add_git_and_path_errors() {
    let ws = fresh_workspace("git_and_path");
    let app = ws.join("app");
    write_app_package(&app, "ga_p_app", "fn main() {}\n");

    let out = silt_cmd()
        .args([
            "add",
            "foo",
            "--git",
            UNREACHABLE_GIT_URL,
            "--path",
            "../foo",
        ])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!out.status.success(), "should reject conflicting sources");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--path") && stderr.contains("--git") && stderr.contains("mutually"),
        "expected mutual-exclusion diagnostic; got: {stderr}"
    );
}

/// `--git URL` with no `--rev` / `--branch` / `--tag` is a usage error.
#[test]
fn test_add_git_without_ref_form_errors() {
    let ws = fresh_workspace("git_noref");
    let app = ws.join("app");
    write_app_package(&app, "git_noref_app", "fn main() {}\n");

    let out = silt_cmd()
        .args(["add", "foo", "--git", UNREACHABLE_GIT_URL])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!out.status.success(), "should require a ref form");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--git")
            && stderr.contains("--rev")
            && stderr.contains("--branch")
            && stderr.contains("--tag"),
        "expected ref-form diagnostic; got: {stderr}"
    );
}

/// `--git URL --rev X --branch main` is a usage error: only one ref
/// form is allowed.
#[test]
fn test_add_git_with_multiple_ref_forms_errors() {
    let ws = fresh_workspace("git_multiref");
    let app = ws.join("app");
    write_app_package(&app, "git_multi_app", "fn main() {}\n");

    let out = silt_cmd()
        .args([
            "add",
            "foo",
            "--git",
            UNREACHABLE_GIT_URL,
            "--rev",
            "abc1234",
            "--branch",
            "main",
        ])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!out.status.success(), "should reject multiple ref forms");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("multiple") && stderr.contains("--rev") && stderr.contains("--branch"),
        "expected multi-ref-form diagnostic; got: {stderr}"
    );
}

/// A bogus URL string that doesn't even look like a URL is rejected
/// by the local shape check before any network traffic.
#[test]
fn test_add_git_with_invalid_url_errors() {
    let ws = fresh_workspace("git_badurl");
    let app = ws.join("app");
    write_app_package(&app, "git_badurl_app", "fn main() {}\n");

    let out = silt_cmd()
        .args(["add", "foo", "--git", "not a url", "--branch", "main"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!out.status.success(), "should reject non-URL input");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or_default(),
        "error: silt add: --git URL `not a url` must not contain whitespace or control \
         characters (a space is allowed only in a `file://` URL or a local path); expected \
         an `https://`, `http://`, `ssh://`, `git://` or `file://` URL, `host:path` or \
         `user@host:path`, or a local path starting with `/`, `./` or `../`",
        "{stderr}"
    );
}

/// Each refusal of a `--git` value is one sentence about it, and tells
/// the one way to write it when there is one: the `//` of a URL put
/// back, `./` in front of the name of a directory here. FAIL before:
/// "doesn't look like a git URL: is a URL with its `//` left out: write
/// `://` after the scheme; expected ...", and the same list for a
/// directory's name.
#[test]
fn test_add_git_url_refusals_read_as_sentences() {
    const FORMS: &str = "expected an `https://`, `http://`, `ssh://`, `git://` or \
                         `file://` URL, `host:path` or `user@host:path`, or a local path \
                         starting with `/`, `./` or `../`";
    let ws = fresh_workspace("git_url_sentences");
    let app = ws.join("app");
    write_app_package(&app, "git_sentences_app", "fn main() {}\n");
    fs::create_dir_all(app.join("lib")).unwrap();
    fs::create_dir_all(app.join("-d")).unwrap();
    fs::create_dir_all(app.join("sub@S3CR3TXYZ@e")).unwrap();
    let before = fs::read_to_string(app.join("silt.toml")).unwrap();
    for (url, expected) in [
        (
            "file:/srv/frontmatter",
            "--git URL `file:/srv/frontmatter` is a URL with its `//` left out: \
             write it `file:///srv/frontmatter`"
                .to_string(),
        ),
        (
            "https:example.com/x.git",
            "--git URL `https:example.com/x.git` is a URL with its `//` left out: \
             write it `https://example.com/x.git`"
                .to_string(),
        ),
        (
            "lib",
            "--git URL `lib` is not a recognised git URL form; a local path starts with \
             `/`, `./` or `../`: write it `./lib`"
                .to_string(),
        ),
        (
            "nothere",
            format!("--git URL `nothere` is not a recognised git URL form; {FORMS}"),
        ),
        // A directory here, but the value breaks another rule, or holds an
        // `@` that the refusal hides the text before: no `./` hint. FAIL
        // before the review fix: "write it `./-d`", and the hidden text
        // shown in the hint.
        (
            "-d",
            format!("--git URL `-d` must not start with `-`; {FORMS}"),
        ),
        (
            "sub@S3CR3TXYZ@e",
            format!("--git URL `***@e` is not a recognised git URL form; {FORMS}"),
        ),
        // The password rule keeps its words; the URL is hidden to its `@`.
        (
            "ann:S3CR3TXYZ@localhost:x.git",
            format!(
                "--git URL `***@localhost:x.git`: the form `user@host:path` holds no \
                 password (git would take what stands before the first `:` for the host): \
                 leave the password out, and ssh asks for it or uses a key; a path with an \
                 `@` in it is written with the user in front (`git@host:dir/a@b`) or as an \
                 `ssh://` URL; {FORMS}"
            ),
        ),
    ] {
        let out = silt_cmd()
            .args(["add", "x", "--git", url, "--tag", "v0.1.0"])
            .current_dir(&app)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{url}: {stderr}");
        assert_eq!(stderr, format!("error: silt add: {expected}\n"), "{url}");
        assert!(!stderr.contains("3TX"), "{url}: {stderr}");
    }
    assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), before);
}

/// `--rev` value must look like a SHA: the manifest's rule for a `rev`
/// refuses it, before any git command runs (the URL names no repository
/// that could be reached).
#[test]
fn test_add_git_invalid_rev_format_errors() {
    let ws = fresh_workspace("git_badrev");
    let app = ws.join("app");
    write_app_package(&app, "git_badrev_app", "fn main() {}\n");

    let out = silt_cmd()
        .args([
            "add",
            "foo",
            "--git",
            // Use a `localhost` URL that *does* shape-check as a URL
            // but won't be reached because the SHA check fails first.
            "https://example.com/foo.git",
            "--rev",
            "notahex!",
        ])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!out.status.success(), "should reject malformed SHA");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("dependency `foo`: `rev` must be a commit id (7 to 64 hexadecimal"),
        "expected rev-shape diagnostic; got: {stderr}"
    );
    // And must not have written the manifest.
    let post = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert!(
        !post.contains("foo"),
        "manifest should not have been touched: {post}"
    );
}

/// `silt add` judges the new entry as silt.toml's entries are judged:
/// a path that is not there or holds no package, a `rev` that is no
/// commit id and a repository that cannot be reached are each the
/// package graph's diagnostic at the entry it would write, and silt.toml
/// is left as it was. FAILS on the base: `silt add` checked these
/// itself first, each with a text of its own ("path does not exist",
/// "is not a valid commit SHA shape", "cannot reach").
#[test]
fn test_add_refusals_are_those_of_the_entry_in_silt_toml() {
    let ws = fresh_workspace("refusals");
    let app = ws.join("app");
    write_app_package(&app, "refusals_app", "fn main() {}\n");
    fs::create_dir_all(ws.join("empty_dir")).unwrap();
    let before = fs::read_to_string(app.join("silt.toml")).unwrap();
    let cases: [(&[&str], &str); 4] = [
        (
            &["add", "nope", "--path", "./nope"],
            "error[package]: dependency `nope`: path `nope` does not exist",
        ),
        (
            &["add", "empty", "--path", "../empty_dir"],
            "error[package]: dependency `empty`: `../empty_dir` is not a silt package (no silt.toml found)",
        ),
        (
            &[
                "add",
                "foo",
                "--git",
                "https://example.com/foo.git",
                "--rev",
                "xyz",
            ],
            "error[package]: invalid manifest: dependency `foo`: `rev` must be a commit id (7 to 64 hexadecimal characters), got `xyz`",
        ),
        (
            &["add", "foo", "--git", "../norepo", "--tag", "v1"],
            "error[package]: git dependency `foo`",
        ),
    ];
    for (args, expected) in cases {
        let out = silt_cmd().args(args).current_dir(&app).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
        assert!(
            stderr.contains("(as silt add would write it)")
                && stderr.contains("silt add left silt.toml as it was"),
            "{args:?}: {stderr}"
        );
        assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), before);
        assert!(!app.join("silt.lock").exists(), "{args:?}");
    }
}

// ── Network-gated tests (require SILT_GIT_INTEGRATION_TESTS=1) ────────

fn skip_unless_network() -> bool {
    if !crate::env_switch::on("SILT_GIT_INTEGRATION_TESTS") {
        eprintln!("SKIP: network test skipped; set SILT_GIT_INTEGRATION_TESTS=1 to enable");
        true
    } else {
        false
    }
}

/// A URL that resolves at the DNS level but won't host a real repo.
/// Only valuable when network access is enabled; in CI / hermetic mode
/// the no-network unreachability test above covers the same surface.
#[test]
fn test_add_git_unreachable_url_errors() {
    if skip_unless_network() {
        return;
    }
    let ws = fresh_workspace("git_unreachable_net");
    let app = ws.join("app");
    write_app_package(&app, "git_unreach_app", "fn main() {}\n");

    let out = silt_cmd()
        .args([
            "add",
            "foo",
            "--git",
            "https://github.com/probably-does-not-exist-asdf-jkl/foo",
            "--branch",
            "main",
        ])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "expected unreachable github URL to fail"
    );
}

/// Real repo, nonexistent branch: the repository is reached, and the
/// failure surfaces from `resolve_ref`.
#[test]
fn test_add_git_nonexistent_branch_errors() {
    if skip_unless_network() {
        return;
    }
    let ws = fresh_workspace("git_no_branch_net");
    let app = ws.join("app");
    write_app_package(&app, "git_no_branch_app", "fn main() {}\n");

    let out = silt_cmd()
        .args([
            "add",
            "foo",
            "--git",
            "https://github.com/rendro/silt",
            "--branch",
            "nonexistent_xyz_123",
        ])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected nonexistent branch to fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    // The ref is resolved with the package graph: a diagnostic at the
    // new entry, and silt.toml is left as it was.
    assert!(
        stderr.contains("error[package]: git dependency `foo`")
            && stderr.contains("git ref not found")
            && stderr.contains("silt add left silt.toml as it was"),
        "expected a git dependency diagnostic; got: {stderr}"
    );
}

/// Real repo + real branch — the actual happy path. `silt add --git
/// --branch` resolves the package graph, so it writes both the
/// manifest AND a complete `silt.lock` containing
/// the resolved SHA. We point at a local bare git repo (built on the
/// fly) holding a tiny silt package so the test stays self-contained.
#[test]
fn test_add_git_real_branch_writes_manifest() {
    if skip_unless_network() {
        return;
    }
    let ws = fresh_workspace("git_real_branch_net");
    let (repo_url, head_sha) = make_local_git_silt_package(&ws);
    let app = ws.join("app");
    write_app_package(&app, "git_real_app", "fn main() {}\n");

    let out = silt_cmd()
        .args([
            "add",
            "locallib",
            "--git",
            repo_url.as_str(),
            "--branch",
            "main",
        ])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "silt add --git --branch failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let manifest = fs::read_to_string(app.join("silt.toml")).unwrap();
    assert!(
        manifest.contains("locallib") && manifest.contains("git") && manifest.contains("branch"),
        "manifest missing git entry:\n{manifest}"
    );

    // Lockfile must exist and pin the bare repo's HEAD commit.
    let lock_path = app.join("silt.lock");
    assert!(
        lock_path.is_file(),
        "silt.lock should have been generated at {}",
        lock_path.display()
    );
    let lock = fs::read_to_string(&lock_path).unwrap();
    assert!(
        lock.contains("name = \"locallib\""),
        "lockfile missing locallib entry:\n{lock}"
    );
    assert!(
        lock.contains("branch = \"main\""),
        "lockfile missing user branch intent:\n{lock}"
    );
    assert!(
        lock.contains(&format!("rev = \"{head_sha}\"")),
        "lockfile should pin bare HEAD `{head_sha}`:\n{lock}"
    );
}

/// Build a bare git repo holding a tiny silt library on `main` and
/// return `(file://... URL, HEAD SHA)`. Mirrors the helper in
/// `tests/cli/lockfile_tests.rs`. Kept inline (rather than in a shared
/// `tests/common/`) because the only caller in this file is the
/// network-gated test below.
fn make_local_git_silt_package(workspace: &Path) -> (String, String) {
    let staging = workspace.join("staging");
    let bare = workspace.join("bare.git");
    fs::create_dir_all(&staging).unwrap();
    fs::create_dir_all(&bare).unwrap();

    fs::write(
        staging.join("silt.toml"),
        "[package]\nname = \"locallib\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(staging.join("src")).unwrap();
    fs::write(staging.join("src/lib.silt"), "pub fn answer() { 42 }\n").unwrap();

    let run = |cwd: &Path, args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap_or_else(|e| panic!("git {args:?} spawn failed: {e}"));
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    run(&bare, &["init", "--bare", "--initial-branch=main"]);
    run(&staging, &["init", "--initial-branch=main"]);
    run(&staging, &["config", "user.email", "tests@silt.local"]);
    run(&staging, &["config", "user.name", "silt tests"]);
    run(&staging, &["add", "."]);
    run(&staging, &["commit", "-m", "initial"]);
    let bare_url = format!("file://{}", bare.display());
    run(&staging, &["remote", "add", "origin", bare_url.as_str()]);
    run(&staging, &["push", "origin", "main"]);

    let head = run(&staging, &["rev-parse", "HEAD"]);
    let head_sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
    (bare_url, head_sha)
}

#[test]
fn test_add_then_run_works() {
    let ws = fresh_workspace("e2e");
    let app = ws.join("app");
    let calc = ws.join("calc");
    write_app_package(&app, "e2e_app", "fn main() {}\n");
    write_lib_package(&calc, "calc", "pub fn add(a, b) { a + b }\n");

    let add = silt_cmd()
        .args(["add", "calc", "--path", "../calc"])
        .current_dir(&app)
        .output()
        .unwrap();
    assert!(
        add.status.success(),
        "silt add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    fs::write(
        app.join("src/main.silt"),
        "import calc\nfn main() { println(calc.add(40, 2)) }\n",
    )
    .unwrap();

    let run = silt_cmd().arg("run").current_dir(&app).output().unwrap();
    assert!(
        run.status.success(),
        "silt run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    let stdout = String::from_utf8_lossy(&run.stdout);
    assert!(
        stdout.trim() == "42",
        "expected output '42'; got: {stdout:?}"
    );
}

/// A value flag given an empty value (`--path=`, `--git ""`) is refused at
/// once, as every command refuses it: no empty path is read as the
/// package's own directory, and silt.toml is left as it was.
#[test]
fn test_add_refuses_an_empty_value() {
    let ws = fresh_workspace("empty_value");
    let app = ws.join("app");
    write_app_package(&app, "the_app", "fn main() {}\n");
    let before = fs::read_to_string(app.join("silt.toml")).unwrap();
    let cases: [(&[&str], &str); 5] = [
        (&["dep", "--path="], "--path"),
        (&["dep", "--path", ""], "--path"),
        (&["dep", "--git=", "--branch", "main"], "--git"),
        (&["dep", "--git", "./x", "--rev="], "--rev"),
        (&["dep", "--git", "./x", "--tag", ""], "--tag"),
    ];
    for (case, flag) in cases {
        let out = silt_cmd()
            .arg("add")
            .args(case)
            .current_dir(&app)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "silt add {case:?}: {stderr}");
        assert_eq!(
            stderr,
            format!("error: silt add: {flag} requires a value\n"),
            "silt add {case:?}"
        );
        assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), before);
    }
}

/// A dependency already in silt.toml that does not resolve fails `silt
/// add` of another: the failure is shown in the text `silt add` would
/// write, said so at its place, and silt.toml keeps its text.
#[test]
fn test_add_reports_a_broken_entry_in_the_text_it_would_write() {
    let ws = fresh_workspace("broken_entry");
    let app = ws.join("app");
    write_app_package(&app, "the_app", "fn main() {}\n");
    write_lib_package(&ws.join("dep"), "dep", "pub fn one() -> Int { 1 }\n");
    let manifest = "[package]\nname = \"the_app\"\nversion = \"0.1.0\"\n\n[dependencies]\nghost = { path = \"../nope\" }\n";
    fs::write(app.join("silt.toml"), manifest).unwrap();
    let out = silt_cmd()
        .args(["add", "dep", "--path", "../dep"])
        .current_dir(&app)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("dependency `ghost`")
            && stderr.contains(" --> silt.toml:6:")
            && stderr.contains(" (as silt add would write it)\n")
            && stderr.contains("= note: silt add left silt.toml as it was"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(app.join("silt.toml")).unwrap(), manifest);
    assert!(!app.join("silt.lock").exists());
}
