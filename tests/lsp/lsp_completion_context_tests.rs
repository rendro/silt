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

/// In a body: the keywords of an operand, not `pub`, `type`, `trait`,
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
    for kept in ["match", "notes", "println"] {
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
    assert!(sort_of("println") < sort_of("match"), "{resp}");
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

/// The line and column of byte `find`'s start in `text`, plus `off`.
fn at(text: &str, find: &str, off: usize) -> (u32, u32) {
    let byte = text.find(find).expect("text to find") + off;
    let line = text[..byte].matches('\n').count();
    let col = byte - text[..byte].rfind('\n').map_or(0, |nl| nl + 1);
    (line as u32, col as u32)
}

const REBIND: &str = "fn f(total: Int) -> Int {\n  let count = 1\n  let count = count + 1\n  let total = total + count\n  total\n}\n\nlet limit = lim\n\nfn main() {\n  println(f(1))\n}\n";

/// A `let` that binds a name again reads the earlier binding in its
/// value: `count` in `let count = cou|nt + 1`, the parameter `total`
/// in `let total = tot|al + count`, are offered there. A top-level
/// `let` cannot read itself: `limit` is not offered in its value.
/// FAILS on the base: neither `count` nor `total` offered.
#[test]
fn a_let_value_is_offered_the_earlier_binding_of_its_name() {
    let base = package("rebind");
    let main = base.join("app/src/main.silt");
    fs::write(&main, REBIND).expect("write");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("app"))));
    client.did_open(&main_uri, REBIND);
    let _ = client.wait_for_diagnostics(&main_uri);
    for (find, off, name) in [("count + 1", 3, "count"), ("total + count", 3, "total")] {
        let (line, col) = at(REBIND, find, off);
        let got = labels(&client.completion(&main_uri, line, col));
        assert!(got.contains(&name.to_string()), "{name} missing: {got:?}");
    }
    let (line, col) = at(REBIND, "lim\n", 3);
    let got = labels(&client.completion(&main_uri, line, col));
    assert!(
        !got.contains(&"limit".to_string()),
        "limit offered: {got:?}"
    );
    assert!(got.contains(&"main".to_string()), "main missing: {got:?}");
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

const PLACES: &str = "import list\n\nfn f(n: Int) -> Int {\n  let a = n\n  let b: Int = a\n  match a {\n    0 -> b\n    _ -> a\n  }\n}\n\nfn main() {\n  let x = [1] |> list.length\n  println(f(x))\n}\n";

/// The keywords offered where each place can hold them: none in a
/// type's place; `match` (and the literals) where an operand goes; at
/// an arm's start `else`; at a statement's start `let`, `match`,
/// `return`, `when` (and `as`, `else` behind a statement); at a declaration's start what declares, not
/// `as`, `else`, `match`, `return` or `when`. FAILS on the base:
/// the statement keywords in every place of a body, every keyword
/// outside one.
#[test]
fn keywords_are_offered_by_the_place_at_the_cursor() {
    let base = package("places");
    let main = base.join("app/src/main.silt");
    fs::write(&main, PLACES).expect("write");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("app"))));
    client.did_open(&main_uri, PLACES);
    let _ = client.wait_for_diagnostics(&main_uri);
    let mut keywords_at = |find: &str, off: usize| -> Vec<String> {
        let (line, col) = at(PLACES, find, off);
        let resp = client.completion(&main_uri, line, col);
        let mut got: Vec<String> = items(&resp)
            .iter()
            .filter(|i| i["kind"] == 14 || i["kind"] == 21)
            .filter_map(|i| i["label"].as_str().map(String::from))
            .collect();
        got.sort();
        got
    };
    let none: Vec<String> = Vec::new();
    // Types: a let's annotation, a parameter's, the return type.
    assert_eq!(keywords_at("b: Int", 3), none);
    assert_eq!(keywords_at("n: Int", 3), none);
    assert_eq!(keywords_at("-> Int {", 3), none);
    // Operands: behind `=`, `|>`, an arm's `->`.
    let operand = ["false", "match", "true"];
    assert_eq!(keywords_at("= n", 2), operand);
    assert_eq!(keywords_at("|> list", 3), operand);
    assert_eq!(
        keywords_at("0 -> b", 5),
        ["false", "match", "return", "true"]
    );
    // An arm's pattern, a statement's start, a declaration's start.
    assert_eq!(keywords_at("_ -> a", 0), ["else", "false", "true"]);
    assert_eq!(
        keywords_at("let a = n", 0),
        ["false", "let", "match", "return", "true", "when"]
    );
    // (First on a line behind a statement, `as` and `else` go on with it.)
    assert_eq!(
        keywords_at("let b", 0),
        [
            "as", "else", "false", "let", "match", "return", "true", "when"
        ]
    );
    assert_eq!(
        keywords_at("\nfn f", 1),
        [
            "deep fn", "fn", "import", "let", "opaque", "pub", "trait", "type", "where"
        ]
    );
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}

const KINDS_MAIN: &str = "import shapes.{ Square, Area }\n\ntype Shape { Circle(Int), Dot }\n\ntrait Sized {\n  fn size(self) -> Int\n}\n\nfn main() {\n  let s = Circle(1)\n  println(s)\n  \n}\n";

/// A file's own types, variants and traits, and the items it imports
/// by name, have the kinds of what they name, as every other name has:
/// a type a class, a variant a constructor, a trait an interface; they
/// sort in the group before the names in scope. FAILS on the base: the
/// file's own `Shape`, `Circle`, `Dot` and `Sized` are variables.
#[test]
fn own_names_have_the_kind_of_what_they_name() {
    let n = crate::support::next_id();
    let dir = std::env::temp_dir().join(format!(
        "silt_lsp_completion_kinds_{}_{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    let dir = silt::testing::source::canonical_path(&dir);
    let shapes = "pub type Sq { Square(Int) }\n\npub trait Area {\n  fn area(self) -> Int\n}\n";
    fs::write(dir.join("shapes.silt"), shapes).expect("write");
    let main = dir.join("main.silt");
    fs::write(&main, KINDS_MAIN).expect("write");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&dir)));
    client.did_open(&main_uri, KINDS_MAIN);
    let _ = client.wait_for_diagnostics(&main_uri);
    let resp = client.completion(&main_uri, 11, 2);
    let found = items(&resp);
    let item = |label: &str| {
        (found.iter().find(|i| i["label"] == label))
            .unwrap_or_else(|| panic!("{label} missing: {resp}"))
            .clone()
    };
    for (label, kind) in [
        ("Shape", 7),
        ("Circle", 4),
        ("Dot", 4),
        ("Sized", 8),
        ("Square", 4),
        ("Area", 8),
        ("main", 3),
        ("Option", 7),
    ] {
        assert_eq!(item(label)["kind"], kind, "{label}: {resp}");
    }
    assert_eq!(item("main")["detail"], "Fn() -> ()", "{resp}");
    let sort = |label: &str| {
        item(label)["sortText"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    for own in ["Shape", "Square", "main"] {
        assert!(sort(own) < sort("println"), "{own}: {resp}");
    }
    client.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

const TYPES: &str = "type P = Int\n\ntype Box(a) = List(a)\n\ntype E { A(Int), B }\n\ntrait Q {\n  fn q(self) -> Int\n}\n\ntrait Q for E {\n  fn q(self) -> Int {\n    1\n  }\n}\n\ntrait Conv(a, b) {\n  fn conv(self, x: b) -> a\n}\n\ntrait Conv(Int, String) for E {\n  fn conv(self, x: String) -> Int {\n    1\n  }\n}\n\nfn f(x: List(Int), y: (Int, Int)) -> Result(Int, String) {\n  let z: Option(Int) = None\n  let g: Fn(Int) -> Int = { n -> n }\n  Ok(1)\n}\n";

/// No keyword and no literal in any place a type is written: an
/// alias's right side, a variant's field, the type of `trait Q for`, a
/// type's arguments, a tuple type, a return type's arguments, an
/// annotation's arguments in a body, an `Fn` type's result. A
/// constructor's call in a body is an operand still. FAILS on the base:
/// every keyword in each place.
#[test]
fn no_keyword_is_offered_in_a_type() {
    let base = package("types");
    let main = base.join("app/src/main.silt");
    fs::write(&main, TYPES).expect("write");
    let main_uri = uri(&main);
    let mut client = LspClient::spawn_with_root(Some(&uri(&base.join("app"))));
    client.did_open(&main_uri, TYPES);
    let _ = client.wait_for_diagnostics(&main_uri);
    let mut keywords_at = |find: &str, off: usize| -> Vec<String> {
        let (line, col) = at(TYPES, find, off);
        let resp = client.completion(&main_uri, line, col);
        let mut got: Vec<String> = items(&resp)
            .iter()
            .filter(|i| i["kind"] == 14 || i["kind"] == 21)
            .filter_map(|i| i["label"].as_str().map(String::from))
            .collect();
        got.sort();
        got
    };
    for (find, off) in [
        ("= Int", 2),
        ("= List(a)", 2),
        ("Conv(Int, String) for", 5),
        ("Conv(Int, String) for", 10),
        ("A(Int", 2),
        ("for E", 4),
        ("List(Int", 5),
        ("(Int, Int)", 1),
        ("(Int, Int)", 6),
        ("Result(Int, String", 7),
        ("Result(Int, String", 12),
        ("Option(Int", 7),
        ("-> Int = {", 3),
    ] {
        assert!(keywords_at(find, off).is_empty(), "{find} +{off}");
    }
    assert_eq!(keywords_at("Ok(1)", 3), ["false", "match", "true"]);
    client.shutdown();
    let _ = fs::remove_dir_all(&base);
}
