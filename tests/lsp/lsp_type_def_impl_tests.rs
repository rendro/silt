//! End-to-end LSP tests for `textDocument/typeDefinition` and
//! `textDocument/implementation`.
//!
//! Uses the shared LSP client in `support.rs`, which spawns
//! `silt lsp` as a subprocess and speaks LSP JSON-RPC over stdio.

use serde_json::{Value, json};

use crate::support::LspClient;

// ── Tests ──────────────────────────────────────────────────────────

#[test]
fn type_definition_jumps_to_user_type() {
    let mut client = LspClient::spawn();
    let file = "file:///tmp/silt_typedef_point.silt";
    // Line 0: `type Point { x: Int, y: Int }`
    // Line 1: (blank)
    // Line 2: `fn main() {`
    // Line 3: `  let p = Point { x: 1, y: 2 }`
    // Line 4: `  p`
    let src =
        "type Point { x: Int, y: Int }\n\nfn main() {\n  let p = Point { x: 1, y: 2 }\n  p\n}\n";
    client.did_open_and_wait(file, src);

    // Click on the trailing `p` at the end of main's body. Its inferred
    // type is the record `Point`, so typeDefinition should jump to the
    // type decl on line 0.
    let resp = client.request(
        "textDocument/typeDefinition",
        json!({
            "textDocument": { "uri": file },
            "position": { "line": 4, "character": 2 }
        }),
    );
    let result = resp
        .get("result")
        .unwrap_or_else(|| panic!("expected typeDefinition result; got {resp}"));
    assert!(
        !result.is_null(),
        "typeDefinition should not be null; got {resp}"
    );
    let location = match result {
        Value::Object(_) => result.clone(),
        Value::Array(arr) if !arr.is_empty() => arr[0].clone(),
        _ => panic!("unexpected result shape: {result}"),
    };
    assert_eq!(
        location.get("uri").and_then(|v| v.as_str()),
        Some(file),
        "type definition should live in the same file; got {location}"
    );
    let start_line = location
        .pointer("/range/start/line")
        .and_then(|v| v.as_u64())
        .expect("range.start.line");
    assert_eq!(
        start_line, 0,
        "Point's declaration is on line 0; got line {start_line}"
    );
    client.shutdown();
}

#[test]
fn implementation_lists_trait_impls() {
    let mut client = LspClient::spawn();
    let file = "file:///tmp/silt_impl_foo.silt";
    // A trait `Foo` with two impls, asked for at a use of `Foo`.
    let src = "\
trait Foo { fn m(self) -> Int }
type A { n: Int }
type B { n: Int }
trait Foo for A { fn m(self) -> Int { 1 } }
trait Foo for B { fn m(self) -> Int { 2 } }
fn caller() { Foo }
";
    client.did_open_and_wait(file, src);

    // Column of `Foo` on line 5 is 14 (0-based). Any column inside the
    // 3-letter name works.
    let resp = client.request(
        "textDocument/implementation",
        json!({
            "textDocument": { "uri": file },
            "position": { "line": 5, "character": 15 }
        }),
    );
    let result = resp
        .get("result")
        .unwrap_or_else(|| panic!("expected implementation result; got {resp}"));
    let arr = match result {
        Value::Array(arr) => arr.clone(),
        Value::Object(_) => vec![result.clone()],
        _ => panic!("unexpected result shape: {result}"),
    };
    assert_eq!(
        arr.len(),
        2,
        "expected 2 trait impls for Foo; got {} — {arr:?}",
        arr.len()
    );
    for loc in &arr {
        assert_eq!(
            loc.get("uri").and_then(|v| v.as_str()),
            Some(file),
            "impl location should be in the opened file; got {loc}"
        );
    }
    client.shutdown();
}

/// The impls of a trait are those of the trait the name resolves to:
/// another module's trait of the same name is another trait.
#[test]
fn implementation_lists_the_impls_of_the_trait_named_not_of_one_spelled_alike() {
    let mut client = LspClient::spawn();
    let main = "file:///tmp/silt_impl_own/main.silt";
    let b = "file:///tmp/silt_impl_own/b.silt";
    client.did_open_and_wait(
        b,
        "pub trait Shape {\n  fn area(self) -> Int\n}\n\n\
         trait Shape for String {\n  fn area(self) -> Int { 1 }\n}\n\n\
         pub fn f() -> Int { 2 }\n",
    );
    client.did_open_and_wait(
        main,
        "import b\n\npub trait Shape {\n  fn area(self) -> Int\n}\n\n\
         trait Shape for Int {\n  fn area(self) -> Int { self }\n}\n\n\
         fn main() {\n  println(b.f())\n}\n",
    );
    // On `Shape` of main's `pub trait Shape`.
    let resp = client.request(
        "textDocument/implementation",
        json!({
            "textDocument": { "uri": main },
            "position": { "line": 2, "character": 12 }
        }),
    );
    let main_impl = json!({
        "uri": main,
        "range": { "start": { "line": 6, "character": 0 }, "end": { "line": 8, "character": 1 } }
    });
    assert_eq!(resp.get("result"), Some(&main_impl), "{resp}");
    client.shutdown();
}

/// The trait part of a qualified method call (`b.Shape.area(x)`) names
/// the trait: implementation there lists its impls, in every module.
#[test]
fn implementation_at_the_trait_of_a_qualified_call_lists_its_impls() {
    let mut client = LspClient::spawn();
    let main = "file:///tmp/silt_impl_qualified/main.silt";
    let b = "file:///tmp/silt_impl_qualified/b.silt";
    client.did_open_and_wait(
        b,
        "pub trait Shape {\n  fn area(self) -> Int\n}\n\n\
         trait Shape for String {\n  fn area(self) -> Int { 1 }\n}\n",
    );
    client.did_open_and_wait(
        main,
        "import b\n\n\
         trait b.Shape for Int {\n  fn area(self) -> Int { self }\n}\n\n\
         fn main() {\n  println(b.Shape.area(3))\n}\n",
    );
    // On `Shape` of `b.Shape.area(3)`.
    let resp = client.request(
        "textDocument/implementation",
        json!({
            "textDocument": { "uri": main },
            "position": { "line": 7, "character": 13 }
        }),
    );
    let impl_at = |uri: &str, first: u32, last: u32| {
        json!({
            "uri": uri,
            "range": { "start": { "line": first, "character": 0 }, "end": { "line": last, "character": 1 } }
        })
    };
    let expected = json!([impl_at(b, 4, 6), impl_at(main, 2, 4)]);
    assert_eq!(resp.get("result"), Some(&expected), "{resp}");
    client.shutdown();
}
