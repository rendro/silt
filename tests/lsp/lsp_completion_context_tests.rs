//! Completion by what the cursor is in (round 14, F19 and F20): after
//! `import` the package's dependencies too; in a body the keywords a
//! statement has, not those of a declaration, and not the name the
//! `let` being written binds; the locals first; in the braces of a
//! record literal or pattern the fields not written yet.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::support::LspClient;

fn uri(path: &Path) -> String {
    let s = path.to_str().expect("utf8 path").replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

fn items(resp: &Value) -> Vec<Value> {
    let result = &resp["result"];
    let list = result.get("items").unwrap_or(result);
    list.as_array().cloned().unwrap_or_default()
}

fn labels(resp: &Value) -> Vec<String> {
    items(resp)
        .iter()
        .filter_map(|i| i["label"].as_str().map(String::from))
        .collect()
}

fn package(tag: &str) -> PathBuf {
    let n = crate::support::next_id();
    let base = std::env::temp_dir().join(format!(
        "silt_lsp_completion_ctx_{tag}_{}_{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    for dir in ["app/src", "dep/src"] {
        fs::create_dir_all(base.join(dir)).expect("mkdir");
    }
    fs::write(
        base.join("app/silt.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nmdlib = { path = \"../dep\" }\n",
    )
    .expect("write");
    fs::write(
        base.join("dep/silt.toml"),
        "[package]\nname = \"mdlib\"\nversion = \"0.1.0\"\n",
    )
    .expect("write");
    fs::write(
        base.join("dep/src/lib.silt"),
        "pub fn one() -> Int {\n  1\n}\n",
    )
    .expect("write");
    silt::testing::source::canonical_path(&base)
}

/// `import ` in a package offers its dependency by the name its
/// manifest gives it, in one list in the order of the names. FAILS on
/// the base: no `mdlib`, and the builtin modules in no order.
#[test]
fn import_completion_offers_the_dependencies() {
    let base = package("import");
    let text = "import md\n\nfn main() {\n  println(1)\n}\n";
    let main = base.join("app/src/main.silt");
    fs::write(&main, text).expect("write");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("app"))));
    client.did_open_and_wait(&main_uri, text);
    let resp = client.completion(&main_uri, 0, 9);
    let got = labels(&resp);
    assert!(got.contains(&"mdlib".to_string()), "{got:?}");
    let mut sorted = got.clone();
    sorted.sort();
    assert_eq!(got, sorted);
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

const BODY: &str = "type Row { note: String, line: Int, task: String }\n\nfn main() {\n  let notes = [1]\n  let x = no\n  println(\"{x} {notes}\")\n  let r = Row { line: 2,  }\n  match r {\n    Row { note,  } -> println(note)\n  }\n}\n\n";

/// In a body: the keywords of a statement, not `pub`, `type`, `trait`,
/// `import`, `opaque`, `fn`, `where` or `deep fn`; not `x` in `let
/// x = no|`; the local `notes` sorted before every keyword. At the top
/// level every keyword. FAILS on the base: every keyword everywhere,
/// `x` offered, no sort text.
#[test]
fn bare_completion_keeps_to_what_the_place_can_hold() {
    let base = package("bare");
    let main = base.join("app/src/main.silt");
    fs::write(&main, BODY).expect("write");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("app"))));
    client.did_open(&main_uri, BODY);
    let _ = client.wait_for_diagnostics(&main_uri);
    let resp = client.completion(&main_uri, 4, 12);
    let got = labels(&resp);
    for gone in [
        "pub", "type", "trait", "import", "opaque", "fn", "where", "deep fn", "x",
    ] {
        assert!(!got.contains(&gone.to_string()), "{gone} offered: {got:?}");
    }
    for kept in ["let", "match", "when", "return", "notes", "println"] {
        assert!(got.contains(&kept.to_string()), "{kept} missing: {got:?}");
    }
    let sort_of = |label: &str| {
        items(&resp)
            .into_iter()
            .find(|i| i["label"] == label)
            .and_then(|i| i["sortText"].as_str().map(String::from))
            .unwrap_or_else(|| panic!("no sortText for {label}"))
    };
    assert!(sort_of("notes") < sort_of("println"), "{resp}");
    assert!(sort_of("println") < sort_of("let"), "{resp}");
    // The blank line at the end is the top level.
    let top = labels(&client.completion(&main_uri, 11, 0));
    for kept in ["pub", "type", "fn", "import", "deep fn"] {
        assert!(top.contains(&kept.to_string()), "{kept} missing: {top:?}");
    }
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

/// In `Row { line: 2, | }` the fields of `Row` not written yet, and
/// nothing else; so in a record pattern. FAILS on the base: the list
/// of every name in scope.
#[test]
fn record_braces_offer_the_fields_not_written() {
    let base = package("fields");
    let main = base.join("app/src/main.silt");
    fs::write(&main, BODY).expect("write");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("app"))));
    client.did_open(&main_uri, BODY);
    let _ = client.wait_for_diagnostics(&main_uri);
    let literal = client.completion(&main_uri, 6, 24);
    assert_eq!(labels(&literal), ["note", "task"], "{literal}");
    assert_eq!(
        items(&literal)[0]["detail"],
        "Row.note: String",
        "{literal}"
    );
    let pattern = client.completion(&main_uri, 8, 16);
    assert_eq!(labels(&pattern), ["line", "task"], "{pattern}");
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}
