//! Rename and references of a definition of a path dependency reach
//! every file of that package, its tests too; a rename that a package
//! outside the open folder would miss is refused with the reason, and
//! prepareRename answers the same refusal (round 14, F1 and F2).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::support::LspClient;

const LIB: &str = "pub fn open_todos(n: Int) -> Int {\n  n + 1\n}\n\nfn helper() -> Int {\n  2\n}\n\npub fn twice() -> Int {\n  helper() * 2\n}\n";
const LIB_TEST: &str =
    "import lib\nimport test\n\nfn test_open() {\n  test.assert_eq(lib.open_todos(1), 2)\n}\n";
const MAIN: &str = "import mdlib\n\nfn main() {\n  println(mdlib.open_todos(1))\n}\n";

/// A fresh folder with the packages `mdlib` (a library and its test)
/// and `app`, whose manifest is `app_toml`.
fn workspace(tag: &str, app_toml: &str) -> PathBuf {
    let n = crate::support::next_id();
    let base = std::env::temp_dir().join(format!(
        "silt_lsp_path_dep_{tag}_{}_{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let write = |path: &str, text: &str| {
        let path = base.join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    };
    write(
        "mdlib/silt.toml",
        "[package]\nname = \"mdlib\"\nversion = \"0.1.0\"\n",
    );
    write("mdlib/src/lib.silt", LIB);
    write("mdlib/src/lib_test.silt", LIB_TEST);
    write("app/silt.toml", app_toml);
    write("app/src/main.silt", MAIN);
    silt::testing::source::canonical_path(&base)
}

const APP_DEPENDS: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nmdlib = { path = \"../mdlib\" }\n";
const APP_ALONE: &str = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";

fn uri(path: &Path) -> String {
    let s = path.to_str().expect("utf8 path").replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

/// The files (relative to `base`) that the locations of `result` name.
fn files_of(base: &Path, result: &Value) -> BTreeSet<String> {
    let prefix = format!("{}/", uri(base));
    let uris: Vec<String> = match result {
        Value::Array(locations) => locations
            .iter()
            .filter_map(|l| l["uri"].as_str().map(String::from))
            .collect(),
        Value::Object(_) => result["changes"]
            .as_object()
            .map(|changes| changes.keys().cloned().collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    uris.iter()
        .map(|u| u.strip_prefix(&prefix).unwrap_or(u).to_string())
        .collect()
}

fn set(files: &[&str]) -> BTreeSet<String> {
    files.iter().map(|f| f.to_string()).collect()
}

/// From the dependent `app` (the open folder), `mdlib.open_todos` is
/// found and renamed in mdlib's test too. FAILS on the base: the
/// references and the edit left out `mdlib/src/lib_test.silt`, and the
/// renamed tests did not compile.
#[test]
fn from_the_dependent_every_file_of_the_path_dependency_is_reached() {
    let base = workspace("from_app", APP_DEPENDS);
    let main = base.join("app/src/main.silt");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("app"))));
    client.did_open_and_wait(&main_uri, MAIN);
    // `open_todos` in `mdlib.open_todos(1)`.
    let at = json!({ "line": 3, "character": 17 });
    let refs = client.request_result(
        "textDocument/references",
        json!({ "textDocument": { "uri": main_uri }, "position": at, "context": { "includeDeclaration": true } }),
    );
    let all = set(&[
        "app/src/main.silt",
        "mdlib/src/lib.silt",
        "mdlib/src/lib_test.silt",
    ]);
    assert_eq!(files_of(&base, &refs), all, "{refs}");
    let prepared = client.request(
        "textDocument/prepareRename",
        json!({ "textDocument": { "uri": main_uri }, "position": at }),
    );
    assert!(prepared["result"].is_object(), "{prepared}");
    let edit = client.request_result(
        "textDocument/rename",
        json!({ "textDocument": { "uri": main_uri }, "position": at, "newName": "open_tasks" }),
    );
    assert_eq!(files_of(&base, &edit), all, "{edit}");
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

/// From `mdlib` (the open folder), a public function that the sibling
/// package `app` can name through its path dependency is not renamed
/// half: rename and prepareRename say why. A private function, which
/// no other package names, is renamed. FAILS on the base: the edit
/// held mdlib's files only, and `app` no longer compiled.
#[test]
fn a_rename_a_package_outside_the_folder_would_miss_is_refused() {
    let base = workspace("from_lib", APP_DEPENDS);
    let lib_uri = uri(&base.join("mdlib/src/lib.silt"));
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("mdlib"))));
    client.did_open_and_wait(&lib_uri, LIB);
    let expected = format!(
        "`open_todos` cannot be renamed: `app` ({}) depends on `mdlib` by path and would \
         keep the old name, and it is outside the open folder; open a folder that holds both \
         packages to rename it",
        base.join("app").display()
    );
    let at = json!({ "line": 0, "character": 8 });
    for (method, extra) in [
        ("textDocument/prepareRename", json!({})),
        ("textDocument/rename", json!({ "newName": "open_tasks" })),
    ] {
        let mut params = json!({ "textDocument": { "uri": lib_uri }, "position": at });
        params
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let resp = client.request(method, params);
        assert_eq!(
            resp.pointer("/error/message").and_then(Value::as_str),
            Some(expected.as_str()),
            "{method}: {resp}"
        );
    }
    // `helper` is private to the module.
    let edit = client.request_result(
        "textDocument/rename",
        json!({ "textDocument": { "uri": lib_uri }, "position": { "line": 4, "character": 4 }, "newName": "help" }),
    );
    assert_eq!(
        files_of(&base, &edit),
        set(&["mdlib/src/lib.silt"]),
        "{edit}"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

/// From `mdlib` with no package beside it that depends on it, the
/// rename edits the library and its test.
#[test]
fn a_rename_no_other_package_sees_edits_the_package() {
    let base = workspace("alone", APP_ALONE);
    let lib_uri = uri(&base.join("mdlib/src/lib.silt"));
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("mdlib"))));
    client.did_open_and_wait(&lib_uri, LIB);
    let edit = client.request_result(
        "textDocument/rename",
        json!({ "textDocument": { "uri": lib_uri }, "position": { "line": 0, "character": 8 }, "newName": "open_tasks" }),
    );
    assert_eq!(
        files_of(&base, &edit),
        set(&["mdlib/src/lib.silt", "mdlib/src/lib_test.silt"]),
        "{edit}"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

/// From `mdlib` (the open folder), with one file of the dependent
/// `app` open in the editor and its test not: the rename reads `app`
/// whole and edits its test too. It counted `app` as known because a
/// document of it was open, and left `app/src/main_test.silt` with the
/// old name (round 14, review of F1).
#[test]
fn a_dependent_with_an_open_file_is_renamed_whole() {
    let base = workspace("open_dependent", APP_DEPENDS);
    let main_test = "import mdlib\nimport test\n\nfn test_main() {\n  test.assert_eq(mdlib.open_todos(1), 2)\n}\n";
    fs::write(base.join("app/src/main_test.silt"), main_test).expect("write");
    let lib_uri = uri(&base.join("mdlib/src/lib.silt"));
    let main_uri = uri(&base.join("app/src/main.silt"));
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("mdlib"))));
    client.did_open_and_wait(&main_uri, MAIN);
    client.did_open_and_wait(&lib_uri, LIB);
    let at = json!({ "line": 0, "character": 8 });
    let all = set(&[
        "app/src/main.silt",
        "app/src/main_test.silt",
        "mdlib/src/lib.silt",
        "mdlib/src/lib_test.silt",
    ]);
    let refs = client.request_result(
        "textDocument/references",
        json!({ "textDocument": { "uri": lib_uri }, "position": at, "context": { "includeDeclaration": true } }),
    );
    assert_eq!(files_of(&base, &refs), all, "{refs}");
    let edit = client.request_result(
        "textDocument/rename",
        json!({ "textDocument": { "uri": lib_uri }, "position": at, "newName": "open_tasks" }),
    );
    assert_eq!(files_of(&base, &edit), all, "{edit}");
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

/// From `app` (the open folder), which depends by path on `geo` and on
/// `mid`, itself a dependent of `geo`: a rename of `geo.twice` edits
/// `mid` too, which the server reads whole as a path dependency of the
/// package it analyses. FAILS on the base: refused, `mid` "would keep
/// the old name" unless a document of it was open (audit R16, RP-3).
#[test]
fn a_dependent_the_open_package_depends_on_is_renamed_whole() {
    let n = crate::support::next_id();
    let base =
        std::env::temp_dir().join(format!("silt_lsp_path_dep_mid_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let write = |path: &str, text: &str| {
        let path = base.join(path);
        fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    };
    let manifest = |name: &str, deps: &[&str]| {
        let mut text = format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n");
        if !deps.is_empty() {
            text.push_str("\n[dependencies]\n");
            for dep in deps {
                text.push_str(&format!("{dep} = {{ path = \"../{dep}\" }}\n"));
            }
        }
        text
    };
    write("geo/silt.toml", &manifest("geo", &[]));
    write(
        "geo/src/lib.silt",
        "pub fn twice(n: Int) -> Int {\n  n * 2\n}\n",
    );
    write("mid/silt.toml", &manifest("mid", &["geo"]));
    write(
        "mid/src/lib.silt",
        "import geo\n\npub fn four() -> Int {\n  geo.twice(2)\n}\n",
    );
    write("app/silt.toml", &manifest("app", &["geo", "mid"]));
    let main = "import geo\nimport mid\n\nfn main() {\n  println(geo.twice(mid.four()))\n}\n";
    write("app/src/main.silt", main);
    let base = silt::testing::source::canonical_path(&base);
    let main_uri = uri(&base.join("app/src/main.silt"));
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("app"))));
    client.did_open_and_wait(&main_uri, main);
    // `twice` in `geo.twice(mid.four())`.
    let edit = client.request_result(
        "textDocument/rename",
        json!({ "textDocument": { "uri": main_uri }, "position": { "line": 4, "character": 14 }, "newName": "double" }),
    );
    assert_eq!(
        files_of(&base, &edit),
        set(&["app/src/main.silt", "geo/src/lib.silt", "mid/src/lib.silt"]),
        "{edit}"
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

/// The refusal of a rename that a package outside the folder would miss,
/// `twice` from `mdlib` (the open folder) at `base`: the error message.
fn rename_refusal(client: &mut LspClient, lib_uri: &str) -> Option<String> {
    let resp = client.request(
        "textDocument/rename",
        json!({ "textDocument": { "uri": lib_uri }, "position": { "line": 8, "character": 8 }, "newName": "double" }),
    );
    (resp.pointer("/error/message").and_then(Value::as_str)).map(String::from)
}

/// A package beside `mdlib` and outside the folder that is made (a new
/// directory, or a manifest in a directory two levels down that was
/// there before), or whose manifest comes to depend on `mdlib`, after a
/// rename was answered is seen by the next one: that rename is refused,
/// not made half. FAILS on 2094051f2: the packages beside `mdlib` were
/// looked for once, and the later renames edited `mdlib` alone; FAILS
/// on c25565348 at `grp/deep`, whose missing manifest was not stamped
/// (audit R16, reviews of RP-8).
#[test]
fn a_dependent_made_after_a_rename_is_seen_by_the_next() {
    let base = workspace("late_dependent", APP_ALONE);
    let lib_uri = uri(&base.join("mdlib/src/lib.silt"));
    // A directory two levels down, not yet a package.
    fs::create_dir_all(base.join("grp/deep/src")).expect("mkdir");
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("mdlib"))));
    client.did_open_and_wait(&lib_uri, LIB);
    assert_eq!(rename_refusal(&mut client, &lib_uri), None);
    // A package `name` at `dir` that depends on `mdlib` at `to_lib`.
    let dependent = |dir: &str, name: &str, to_lib: &str| {
        fs::create_dir_all(base.join(dir).join("src")).expect("mkdir");
        fs::write(
            base.join(dir).join("silt.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\nmdlib = {{ path = \"{to_lib}\" }}\n"),
        )
        .expect("write");
        fs::write(
            base.join(dir).join("src/main.silt"),
            "import mdlib\n\nfn main() {\n  println(mdlib.twice())\n}\n",
        )
        .expect("write");
    };
    for (dir, name, to_lib) in [
        ("late", "late", "../mdlib"),
        ("grp/deep", "deep", "../../mdlib"),
    ] {
        dependent(dir, name, to_lib);
        let refused = rename_refusal(&mut client, &lib_uri).expect("a refusal");
        assert!(refused.contains(&format!("`{name}`")), "{refused}");
        fs::remove_file(base.join(dir).join("silt.toml")).expect("rm manifest");
        assert_eq!(rename_refusal(&mut client, &lib_uri), None);
    }
    // The manifest of `app` comes to depend on `mdlib`.
    fs::write(base.join("app/silt.toml"), APP_DEPENDS).expect("write");
    let refused = rename_refusal(&mut client, &lib_uri).expect("a refusal naming app");
    assert!(refused.contains("`app`"), "{refused}");
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}
