//! What the language server reads at the cursor is the checker's: the
//! local bindings in scope there (completion offers them, as hover and
//! definition find them), and the expressions there, in every body (a
//! trait's default methods too), each at the type the checker gave it;
//! and what is written before the cursor is read from the lexer's tokens,
//! so a comment or a string's text holds no receiver.
//!
//! Uses the shared LSP client in `support.rs`.

use serde_json::Value;

use crate::support::LspClient;

/// (0-based line, 0-based character) of the end of the first match of
/// `needle` in `text`.
fn end_of(text: &str, needle: &str) -> (u32, u32) {
    let off = text
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not in the text"))
        + needle.len();
    let line = text[..off].matches('\n').count() as u32;
    let line_start = text[..off].rfind('\n').map_or(0, |i| i + 1);
    (line, (off - line_start) as u32)
}

/// The labels of a completion response.
fn labels(resp: &Value) -> Vec<String> {
    (resp
        .pointer("/result")
        .and_then(Value::as_array)
        .into_iter()
        .flatten())
    .filter_map(|item| {
        item.get("label")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
    .collect()
}

/// The labels completion offers at the end of `needle` in the document
/// `text`.
fn completion_at(name: &str, text: &str, needle: &str) -> Vec<String> {
    let mut client = LspClient::spawn();
    let uri = format!("file:///tmp/silt_walk_{name}.silt");
    client.did_open_and_wait(&uri, text);
    let (line, character) = end_of(text, needle);
    let found = labels(&client.completion(&uri, line, character));
    client.shutdown();
    found
}

#[test]
fn completion_offers_the_parameters_of_the_function_it_is_in_only() {
    let text = "fn first(alpha: Int) -> Int {\n  alpha\n}\n\nfn second(beta: Int) -> Int {\n  be\n}\n\n\
                trait Shown {\n  fn shown(self, gamma: Int) -> Int\n}\n\n\
                trait Shown for Int {\n  fn shown(self, gamma: Int) -> Int {\n    ga\n  }\n}\n\n\
                fn main() {\n  println(second(1))\n}\n";
    let in_second = completion_at("second", text, "\n  be");
    assert!(in_second.contains(&"beta".to_string()), "{in_second:?}");
    assert!(!in_second.contains(&"alpha".to_string()), "{in_second:?}");
    let in_method = completion_at("method", text, "\n    ga");
    assert!(in_method.contains(&"gamma".to_string()), "{in_method:?}");
    assert!(in_method.contains(&"self".to_string()), "{in_method:?}");
    assert!(!in_method.contains(&"alpha".to_string()), "{in_method:?}");
    assert!(!in_method.contains(&"beta".to_string()), "{in_method:?}");
}

#[test]
fn completion_offers_a_closures_parameters_inside_it_only() {
    let text = "let k = { xparam ->\n  xp\n}\n\nfn g(gparam: Int) -> Int {\n  let inner = { yparam -> yp }\n  gparam\n}\n\n\
                fn main() {\n  let after = 1\n  println(k(1) + g(2) + after)\n}\n";
    let in_k = completion_at("closure", text, "\n  xp");
    assert!(in_k.contains(&"xparam".to_string()), "{in_k:?}");
    let in_main = completion_at("main", text, "println(");
    assert!(in_main.contains(&"after".to_string()), "{in_main:?}");
    for other in ["gparam", "inner", "yparam", "xparam"] {
        assert!(
            !in_main.contains(&other.to_string()),
            "{other} in {in_main:?}"
        );
    }
}

#[test]
fn dot_completion_takes_the_receivers_type_from_the_binding_in_scope() {
    let text = "type P { n: Int }\ntype Q { m: Int }\n\nfn a() -> Int {\n  let p = P { n: 1 }\n  p.n\n}\n\n\
                fn b(p: Q) -> Int {\n  p.\n}\n\nfn main() {\n  println(a() + b(Q { m: 2 }))\n}\n";
    assert_eq!(
        completion_at("receiver", text, "fn b(p: Q) -> Int {\n  p."),
        ["m"]
    );
}

/// A generic record read in `main` and in a trait's default method.
const BOX: &str = "type Box(a) { v: a }\n\ntrait Get {\n  fn get(self) -> Int\n  fn twice(self) -> Int {\n    \
                   let b = Box { v: 2 }\n    b.v + self.get()\n  }\n}\n\nfn main() {\n  let b = Box { v: 1 }\n  println(b.v)\n}\n";

/// The text of the hover at (`line`, `character`) of `BOX`.
fn box_hover(client: &mut LspClient, uri: &str, line: u32, character: u32) -> String {
    let resp = client.hover(uri, line, character);
    (resp
        .pointer("/result/contents/value")
        .and_then(Value::as_str))
    .unwrap_or_default()
    .to_string()
}

#[test]
fn hover_on_a_field_shows_the_type_the_checker_gave_the_access() {
    let mut client = LspClient::spawn();
    let uri = "file:///tmp/silt_walk_field_hover.silt";
    client.did_open_and_wait(uri, BOX);
    // `v` of `b.v` in main, and in the default method.
    let in_main = box_hover(&mut client, uri, 12, 12);
    assert!(in_main.contains("v: Int"), "{in_main}");
    let in_default = box_hover(&mut client, uri, 6, 6);
    assert!(in_default.contains("v: Int"), "{in_default}");
    client.shutdown();
}

#[test]
fn selection_range_in_a_default_method_holds_its_expressions() {
    let mut client = LspClient::spawn();
    let uri = "file:///tmp/silt_walk_selection.silt";
    client.did_open_and_wait(uri, BOX);
    let resp = client.request_result(
        "textDocument/selectionRange",
        serde_json::json!({
            "textDocument": { "uri": uri },
            "positions": [{ "line": 6, "character": 6 }],
        }),
    );
    let mut lines = Vec::new();
    let mut range = resp.get(0);
    while let Some(r) = range {
        lines.push(r.pointer("/range/start/line").and_then(Value::as_u64));
        range = r.get("parent");
    }
    // The innermost range is on the line of `b.v`; the outermost is the
    // trait.
    assert_eq!(lines.first(), Some(&Some(6)), "{resp}");
    assert_eq!(lines.last(), Some(&Some(2)), "{resp}");
    client.shutdown();
}

#[test]
fn no_dot_completion_in_a_comment_or_a_strings_text() {
    let text = "type P { n: Int }\n\nfn main() {\n  let p = P { n: 1 }\n  let s = \"see p.\"\n  -- p.\n  println(p.n)\n  println(s)\n}\n";
    let fields = |found: &[String]| found.iter().any(|label| label == "n");
    assert!(!fields(&completion_at("string", text, "\"see p.")));
    assert!(!fields(&completion_at("comment", text, "-- p.")));
    assert_eq!(completion_at("code", text, "println(p."), ["n"]);
}
