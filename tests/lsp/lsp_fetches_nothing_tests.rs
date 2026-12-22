//! The language server fetches nothing: opening a file of a project
//! whose `silt.toml` names a git dependency that is not in the cache runs
//! no git. The dependency is an error on its `silt.toml` line that says
//! to run `silt check`; once `silt check` has fetched it, the server
//! reads it from the cache. FAIL on the base commit: the server cloned
//! the dependency into the cache when the file was opened.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use crate::support::LspClient;

fn path_to_uri(p: &Path) -> String {
    let s = p.to_str().expect("utf8 path");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{}", s.replace('\\', "/"))
    }
}

/// The variables that keep git and silt's checkout cache inside `ws`.
fn hermetic_env(ws: &Path) -> Vec<(&'static str, String)> {
    let cache = ws.join("cache").display().to_string();
    vec![
        ("XDG_CACHE_HOME", cache.clone()),
        ("LOCALAPPDATA", cache),
        ("GIT_CONFIG_NOSYSTEM", "1".to_string()),
        (
            "GIT_CONFIG_GLOBAL",
            ws.join("gitconfig").display().to_string(),
        ),
        ("GIT_TERMINAL_PROMPT", "0".to_string()),
    ]
}

fn git(ws: &Path, cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=silt tests"])
        .args(["-c", "user.email=tests@silt.local"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(cwd)
        .envs(hermetic_env(ws))
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_installed() -> bool {
    Command::new("git")
        .arg("--version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Every directory under `dir`, recursively.
fn dirs_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            found.push(entry.path());
            found.extend(dirs_under(&entry.path()));
        }
    }
    found
}

fn messages(published: &Value) -> Vec<String> {
    published
        .pointer("/params/diagnostics")
        .and_then(|d| d.as_array())
        .into_iter()
        .flatten()
        .filter_map(|d| d.get("message").and_then(|m| m.as_str()).map(String::from))
        .collect()
}

#[test]
fn opening_a_file_fetches_no_git_dependency() {
    if !git_installed() {
        eprintln!("SKIP: `git` is not installed");
        return;
    }
    let ws = std::env::temp_dir().join(format!("silt_lsp_no_fetch_{}", std::process::id()));
    let _ = fs::remove_dir_all(&ws);
    fs::create_dir_all(&ws).unwrap();
    // (Canonical for a temporary directory behind a link, as on macOS,
    // and without the `\\?\` prefix Windows gives a canonical path,
    // which git cannot take.)
    let ws = silt::testing::source::canonical_path(&ws);
    fs::write(ws.join("gitconfig"), "").unwrap();

    // A repository holding a library package.
    let repo = ws.join("dep");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("silt.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(repo.join("src/lib.silt"), "pub fn two() -> Int {\n  2\n}\n").unwrap();
    git(&ws, &repo, &["init", "-q", "-b", "main"]);
    git(&ws, &repo, &["add", "."]);
    git(&ws, &repo, &["commit", "-q", "-m", "dep"]);

    // A project that depends on it, with no silt.lock.
    let app = ws.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    let url = repo.display().to_string().replace('\\', "/");
    fs::write(
        app.join("silt.toml"),
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\
             dep = {{ git = \"{url}\", branch = \"main\" }}\n"
        ),
    )
    .unwrap();
    let main = "import dep\n\nfn main() {\n  println(dep.two())\n}\n";
    fs::write(app.join("src/main.silt"), main).unwrap();
    let main_uri = path_to_uri(&app.join("src/main.silt"));

    let env = hermetic_env(&ws);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut client = LspClient::spawn_with_root_and_env(Some(&path_to_uri(&app)), &env);
    client.did_open(&main_uri, main);
    // (The server writes the URI of silt.toml itself: matched by its
    // end, whatever it makes of a drive letter.)
    let published = client.recv_until("diagnostics of app/silt.toml", |msg| {
        msg.get("method").and_then(|m| m.as_str()) == Some("textDocument/publishDiagnostics")
            && msg
                .pointer("/params/uri")
                .and_then(|u| u.as_str())
                .is_some_and(|u| u.ends_with("/app/silt.toml"))
    });
    let found = messages(&published);
    assert!(
        found.iter().any(|m| m.contains("git dependency `dep`")
            && m.contains(
                "): not fetched or not pinned in silt.lock: run `silt check`, which fetches \
                 it and pins its commit, or says why it cannot\n"
            )),
        "got {published}"
    );
    client.shutdown();
    // Nothing was cloned into the cache.
    let cloned: Vec<PathBuf> = dirs_under(&ws.join("cache"))
        .into_iter()
        .filter(|d| d.join("silt.toml").is_file())
        .collect();
    assert!(cloned.is_empty(), "the server fetched: {cloned:?}");

    // `silt check` fetches it and pins it; the server then reads it.
    let out = Command::new(env!("CARGO_BIN_EXE_silt"))
        .arg("check")
        .current_dir(&app)
        .envs(hermetic_env(&ws))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let mut client = LspClient::spawn_with_root_and_env(Some(&path_to_uri(&app)), &env);
    let published = client.did_open_and_wait(&main_uri, main);
    assert_eq!(
        messages(&published),
        Vec::<String>::new(),
        "got {published}"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&ws);
}

/// A dependency whose URL silt.toml writes another way than silt.lock
/// (one repository) is read from the cache, where `silt check` put its
/// commit, and the error on its line says that `silt check` writes the
/// URL as silt.toml does; after it the server reads the dependency.
/// FAILS on the base: "not fetched: run `silt check`", the cache being
/// keyed by the URL as written.
#[test]
fn a_respelled_url_finds_its_checkout_in_the_cache() {
    if !git_installed() {
        eprintln!("SKIP: `git` is not installed");
        return;
    }
    let ws = std::env::temp_dir().join(format!("silt_lsp_respelled_{}", std::process::id()));
    let _ = fs::remove_dir_all(&ws);
    fs::create_dir_all(&ws).unwrap();
    let ws = silt::testing::source::canonical_path(&ws);
    fs::write(ws.join("gitconfig"), "").unwrap();
    let repo = ws.join("dep");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("silt.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(repo.join("src/lib.silt"), "pub fn two() -> Int {\n  2\n}\n").unwrap();
    git(&ws, &repo, &["init", "-q", "-b", "main"]);
    git(&ws, &repo, &["add", "."]);
    git(&ws, &repo, &["commit", "-q", "-m", "dep"]);
    let app = ws.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    let url = repo.display().to_string().replace('\\', "/");
    let manifest = |url: &str| {
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\
             dep = {{ git = \"{url}\", branch = \"main\" }}\n"
        )
    };
    fs::write(app.join("silt.toml"), manifest(&url)).unwrap();
    let main = "import dep\n\nfn main() {\n  println(dep.two())\n}\n";
    fs::write(app.join("src/main.silt"), main).unwrap();
    let main_uri = path_to_uri(&app.join("src/main.silt"));
    let check = || {
        let out = Command::new(env!("CARGO_BIN_EXE_silt"))
            .arg("check")
            .current_dir(&app)
            .envs(hermetic_env(&ws))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    check();
    fs::write(app.join("silt.toml"), manifest(&format!("{url}/.git"))).unwrap();

    let env = hermetic_env(&ws);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut client = LspClient::spawn_with_root_and_env(Some(&path_to_uri(&app)), &env);
    client.did_open(&main_uri, main);
    let published = client.recv_until("diagnostics of app/silt.toml", |msg| {
        msg.get("method").and_then(|m| m.as_str()) == Some("textDocument/publishDiagnostics")
            && msg
                .pointer("/params/uri")
                .and_then(|u| u.as_str())
                .is_some_and(|u| u.ends_with("/app/silt.toml"))
    });
    let found = messages(&published);
    assert!(
        found
            .iter()
            .any(|m| m.starts_with(&format!(
                "silt.lock writes the URL of dependency `dep` another way than silt.toml: `{url}`\n"
            )) && m.contains("help: run `silt check` to write it as silt.toml does")),
        "got {published}"
    );
    client.shutdown();

    check();
    let mut client = LspClient::spawn_with_root_and_env(Some(&path_to_uri(&app)), &env);
    let published = client.did_open_and_wait(&main_uri, main);
    assert_eq!(
        messages(&published),
        Vec::<String>::new(),
        "got {published}"
    );
    client.shutdown();

    // The repository moved away: the server reads the pinned checkout
    // from the cache still (its directory found by commit and checksum).
    // (By the spelling without `.git`, whose repository is found by
    // looking for its `.git`.)
    fs::write(app.join("silt.toml"), manifest(&url)).unwrap();
    check();
    fs::rename(&repo, ws.join("dep.away")).unwrap();
    let mut client = LspClient::spawn_with_root_and_env(Some(&path_to_uri(&app)), &env);
    let published = client.did_open_and_wait(&main_uri, main);
    assert_eq!(
        messages(&published),
        Vec::<String>::new(),
        "after the move, got {published}"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&ws);
}

/// A rename of a function of a fetched git dependency is refused, also
/// from a use in the project: its files are kept as they were fetched,
/// and an edit there fails every later command (the lock's checksum).
/// prepareRename answers the same refusal. FAILS on the base:
/// the edit plan held an edit of the cached checkout. A field of a type
/// of it is refused with the same advice. FAILS on the base: "rename it
/// in a file of that package", where no rename is made.
#[test]
fn a_rename_edits_no_fetched_git_dependency() {
    if !git_installed() {
        eprintln!("SKIP: `git` is not installed");
        return;
    }
    let ws = std::env::temp_dir().join(format!("silt_lsp_no_cache_rename_{}", std::process::id()));
    let _ = fs::remove_dir_all(&ws);
    fs::create_dir_all(&ws).unwrap();
    let ws = silt::testing::source::canonical_path(&ws);
    fs::write(ws.join("gitconfig"), "").unwrap();
    let repo = ws.join("dep");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(
        repo.join("silt.toml"),
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("src/lib.silt"),
        "pub fn two() -> Int {\n  2\n}\n\npub type Box { v: Int }\n",
    )
    .unwrap();
    git(&ws, &repo, &["init", "-q", "-b", "main"]);
    git(&ws, &repo, &["add", "."]);
    git(&ws, &repo, &["commit", "-q", "-m", "dep"]);
    let app = ws.join("app");
    fs::create_dir_all(app.join("src")).unwrap();
    let url = repo.display().to_string().replace('\\', "/");
    fs::write(
        app.join("silt.toml"),
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\
             dep = {{ git = \"{url}\", branch = \"main\" }}\n"
        ),
    )
    .unwrap();
    let main = "import dep\n\nfn main() {\n  println(dep.two())\n  let b = dep.Box { v: 2 }\n  \
                println(b.v)\n}\n";
    fs::write(app.join("src/main.silt"), main).unwrap();
    let main_uri = path_to_uri(&app.join("src/main.silt"));
    let out = Command::new(env!("CARGO_BIN_EXE_silt"))
        .arg("check")
        .current_dir(&app)
        .envs(hermetic_env(&ws))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");

    let env = hermetic_env(&ws);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut client = LspClient::spawn_with_root_and_env(Some(&path_to_uri(&app)), &env);
    let published = client.did_open_and_wait(&main_uri, main);
    assert_eq!(
        messages(&published),
        Vec::<String>::new(),
        "got {published}"
    );
    // `two` in `dep.two()`.
    let at = json!({ "line": 3, "character": 15 });
    let prepared = client.request(
        "textDocument/prepareRename",
        json!({ "textDocument": { "uri": main_uri }, "position": at }),
    );
    let resp = client.request(
        "textDocument/rename",
        json!({ "textDocument": { "uri": main_uri }, "position": at, "newName": "three" }),
    );
    let message = resp
        .pointer("/error/message")
        .and_then(|m| m.as_str())
        .unwrap_or_else(|| panic!("expected the rename refused; got {resp}"));
    assert_eq!(
        message,
        "`two` cannot be renamed: it is named in the files of `dep`, a git dependency that \
         silt fetched and keeps as it was fetched; rename it in its repository"
    );
    // (prepareRename says it first, so the editor shows it: round 14 F2.)
    assert_eq!(prepared["error"], resp["error"], "got {prepared}");
    // `v` in `dep.Box { v: 2 }`.
    let at = json!({ "line": 4, "character": 20 });
    let prepared = client.request(
        "textDocument/prepareRename",
        json!({ "textDocument": { "uri": main_uri }, "position": at }),
    );
    let resp = client.request(
        "textDocument/rename",
        json!({ "textDocument": { "uri": main_uri }, "position": at, "newName": "w" }),
    );
    assert_eq!(prepared["error"], resp["error"], "got {prepared}");
    let message = resp
        .pointer("/error/message")
        .and_then(|m| m.as_str())
        .unwrap_or_else(|| panic!("expected the rename refused; got {resp}"));
    assert_eq!(
        message,
        "`v` is a field of `Box`, a type of `dep`, a git dependency that silt fetched and \
         keeps as it was fetched: rename it in its repository"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&ws);
}

/// A silt.lock that is out of date for a package in the checkout of a git
/// dependency (it names it by a path) is an error whose help keeps the
/// pins: `silt check`, not `silt update`. After it the server reads the
/// package, at the same commit though the branch has moved. FAILS on the
/// base: "run `silt update`".
#[test]
fn an_out_of_date_lock_is_mended_without_moving_a_pin() {
    if !git_installed() {
        eprintln!("SKIP: `git` is not installed");
        return;
    }
    let ws = std::env::temp_dir().join(format!("silt_lsp_old_lock_{}", std::process::id()));
    let _ = fs::remove_dir_all(&ws);
    fs::create_dir_all(&ws).unwrap();
    let ws = silt::testing::source::canonical_path(&ws);
    fs::write(ws.join("gitconfig"), "").unwrap();
    let package = |dir: &Path, name: &str, deps: &str, file: &str, body: &str| {
        fs::create_dir_all(dir.join("src")).unwrap();
        let manifest = format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\n{deps}\n"
        );
        fs::write(dir.join("silt.toml"), manifest).unwrap();
        fs::write(dir.join("src").join(file), body).unwrap();
    };
    let repo = ws.join("dep");
    let inner = "pub fn one() -> Int {\n  1\n}\n";
    package(&repo.join("inner"), "inner", "", "lib.silt", inner);
    let lib = "import inner\n\npub fn two() -> Int {\n  inner.one() + 1\n}\n";
    package(
        &repo,
        "dep",
        "inner = { path = \"inner\" }",
        "lib.silt",
        lib,
    );
    git(&ws, &repo, &["init", "-q", "-b", "main"]);
    git(&ws, &repo, &["add", "."]);
    git(&ws, &repo, &["commit", "-q", "-m", "dep"]);
    let app = ws.join("app");
    let main = "import dep\n\nfn main() {\n  println(dep.two())\n}\n";
    let dep = "dep = { git = \"../dep\", branch = \"main\" }";
    package(&app, "app", dep, "main.silt", main);
    let check = || {
        let out = Command::new(env!("CARGO_BIN_EXE_silt"))
            .arg("check")
            .current_dir(&app)
            .envs(hermetic_env(&ws))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        fs::read_to_string(app.join("silt.lock")).unwrap()
    };
    let lock = check();
    let entry = lock.find("name = \"inner\"").expect("an entry of `inner`");
    let old = "name = \"inner\"\nversion = \"0.1.0\"\nsource = { path = \"../elsewhere/inner\" }\n";
    fs::write(app.join("silt.lock"), format!("{}{old}", &lock[..entry])).unwrap();
    fs::write(repo.join("src/later.silt"), "pub fn three() { 3 }\n").unwrap();
    git(&ws, &repo, &["add", "."]);
    git(&ws, &repo, &["commit", "-q", "-m", "later"]);

    let main_uri = path_to_uri(&app.join("src/main.silt"));
    let env = hermetic_env(&ws);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut client = LspClient::spawn_with_root_and_env(Some(&path_to_uri(&app)), &env);
    client.did_open(&main_uri, main);
    let published = client.recv_until("the error of the lock", |msg| {
        messages(msg)
            .iter()
            .any(|m| m.starts_with("silt.lock is out of date for dependency `inner`"))
    });
    let found = messages(&published).join("\n");
    assert!(
        found.contains("help: run `silt check` to write silt.lock again")
            && !found.contains("silt update")
            && !found.contains("fixed in its repository"),
        "{found}"
    );
    client.shutdown();

    assert_eq!(check(), lock);
    let mut client = LspClient::spawn_with_root_and_env(Some(&path_to_uri(&app)), &env);
    let published = client.did_open_and_wait(&main_uri, main);
    assert_eq!(
        messages(&published),
        Vec::<String>::new(),
        "got {published}"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&ws);
}
