//! End-to-end LSP test for `textDocument/semanticTokens/full`.
//!
//! Uses the shared LSP client in `support.rs`, which
//! spawns `silt lsp` and speaks LSP JSON-RPC over stdio.

use serde_json::json;

use crate::support::LspClient;

// ── Tests ──────────────────────────────────────────────────────────

/// Indexes into `TOKEN_LEGEND` — must match
/// `src/lsp/semantic_tokens.rs::TOKEN_LEGEND`.
const TT_FUNCTION: u64 = 0;
const TT_TYPE: u64 = 1;
const TT_ENUM: u64 = 2;
const TT_ENUM_MEMBER: u64 = 3;
const TT_INTERFACE: u64 = 4;
const TT_KEYWORD: u64 = 8;

#[test]
fn semantic_tokens_full_returns_classified_tokens() {
    let mut client = LspClient::spawn();
    let uri = "file:///tmp/silt_sem_tokens_a.silt";
    // Has: fn decl (foo), let-binding (x), type decl (Color), variant (Red),
    // trait decl (Show), method inside trait (show).
    let src =
        "fn foo() { let x = 42 }\ntype Color { Red }\ntrait Show { fn show(self) -> String }\n";
    client.did_open_and_wait(uri, src);

    let resp = client.request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": uri } }),
    );

    let data = resp
        .pointer("/result/data")
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| panic!("expected /result/data array; got: {resp}"));
    assert!(
        !data.is_empty(),
        "expected non-empty semantic tokens data; got: {resp}"
    );
    assert_eq!(
        data.len() % 5,
        0,
        "semantic tokens data length must be divisible by 5; got {}",
        data.len()
    );

    // Decode tokens (delta-encoded). Each is [deltaLine, deltaStart, length,
    // tokenType, tokenModifiers]. Reconstruct absolute positions so we can
    // verify the encoding is syntactically valid, and collect token types.
    let mut abs_line = 0i64;
    let mut abs_start = 0i64;
    let mut types: Vec<u64> = Vec::new();
    for chunk in data.as_chunks::<5>().0 {
        let dl = chunk[0].as_i64().expect("deltaLine u32");
        let ds = chunk[1].as_i64().expect("deltaStart u32");
        let len = chunk[2].as_i64().expect("length u32");
        let tt = chunk[3].as_u64().expect("tokenType u32");
        let _mods = chunk[4].as_i64().expect("tokenModifiers u32");
        assert!(dl >= 0, "deltaLine must be non-negative");
        assert!(ds >= 0, "deltaStart must be non-negative");
        assert!(len > 0, "token length must be positive");
        if dl == 0 {
            abs_start += ds;
        } else {
            abs_line += dl;
            abs_start = ds;
        }
        assert!(abs_line >= 0 && abs_start >= 0);
        types.push(tt);
    }

    assert!(
        types.contains(&TT_FUNCTION),
        "expected a FUNCTION token for `foo`; got types: {types:?}"
    );
    assert!(
        types.contains(&TT_ENUM) || types.contains(&TT_TYPE),
        "expected a TYPE/ENUM token for `Color`; got types: {types:?}"
    );
    assert!(
        types.contains(&TT_INTERFACE),
        "expected an INTERFACE token for `Show`; got types: {types:?}"
    );

    client.shutdown();
}

/// A call through a trait (`Show.show(5)`): the trait's name is an
/// INTERFACE token, the method's a FUNCTION token, each where it is
/// written.
#[test]
fn semantic_tokens_of_a_call_through_a_trait() {
    let mut client = LspClient::spawn();
    let uri = "file:///tmp/silt_sem_tokens_trait_call.silt";
    let src = "trait Show { fn show(self) -> String }\n\
               trait Show for Int { fn show(self) -> String { \"i\" } }\n\
               fn main() { println(Show.show(5)) }\n";
    client.did_open_and_wait(uri, src);
    let resp = client.request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": uri } }),
    );
    let data = resp
        .pointer("/result/data")
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| panic!("expected /result/data array; got: {resp}"));
    let (mut line, mut start) = (0u64, 0u64);
    let mut tokens: Vec<(u64, u64, u64, u64)> = Vec::new();
    for chunk in data.as_chunks::<5>().0 {
        let dl = chunk[0].as_u64().expect("deltaLine");
        let ds = chunk[1].as_u64().expect("deltaStart");
        match dl {
            0 => start += ds,
            _ => {
                line += dl;
                start = ds;
            }
        }
        let len = chunk[2].as_u64().expect("length");
        tokens.push((line, start, len, chunk[3].as_u64().expect("tokenType")));
    }
    // `fn main() { println(Show.show(5)) }`: `Show` at 20, `show` at 25.
    assert!(
        tokens.contains(&(2, 20, 4, TT_INTERFACE)),
        "the trait's name: {tokens:?}"
    );
    assert!(
        tokens.contains(&(2, 25, 4, TT_FUNCTION)),
        "the method's name: {tokens:?}"
    );
    client.shutdown();
}

/// A call through a trait of a module (`json.Encode.encode(5)`): the
/// trait's name is an INTERFACE token there too.
#[test]
fn semantic_tokens_of_a_call_through_a_trait_of_a_module() {
    let mut client = LspClient::spawn();
    let uri = "file:///tmp/silt_sem_tokens_qualified_trait_call.silt";
    let src = "import json\nfn main() { println(json.Encode.encode(5)) }\n";
    client.did_open_and_wait(uri, src);
    let resp = client.request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": uri } }),
    );
    let data = resp
        .pointer("/result/data")
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| panic!("expected /result/data array; got: {resp}"));
    let (mut line, mut start) = (0u64, 0u64);
    let mut tokens: Vec<(u64, u64, u64, u64)> = Vec::new();
    for chunk in data.as_chunks::<5>().0 {
        let dl = chunk[0].as_u64().expect("deltaLine");
        let ds = chunk[1].as_u64().expect("deltaStart");
        match dl {
            0 => start += ds,
            _ => {
                line += dl;
                start = ds;
            }
        }
        let len = chunk[2].as_u64().expect("length");
        tokens.push((line, start, len, chunk[3].as_u64().expect("tokenType")));
    }
    // `fn main() { println(json.Encode.encode(5)) }`: `Encode` at 25,
    // `encode` at 32.
    assert!(
        tokens.contains(&(1, 25, 6, TT_INTERFACE)),
        "the trait's name: {tokens:?}"
    );
    assert!(
        tokens.contains(&(1, 32, 6, TT_FUNCTION)),
        "the method's name: {tokens:?}"
    );
    client.shutdown();
}

/// `deep` right before `fn` is a keyword there (the grammar cannot
/// know: everywhere else it is a name), so the server marks it; a
/// `deep` that is a name is not marked.
#[test]
fn deep_before_fn_is_a_keyword_token() {
    let mut client = LspClient::spawn();
    let uri = "file:///tmp/silt_sem_tokens_deep.silt";
    let src = "deep fn walk(n) { walk(n) }\nfn deep(n) { n }\n";
    client.did_open_and_wait(uri, src);
    let resp = client.request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": uri } }),
    );
    let data = resp
        .pointer("/result/data")
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| panic!("expected /result/data array; got: {resp}"));
    let (mut line, mut start) = (0u64, 0u64);
    let mut keywords = Vec::new();
    for chunk in data.as_chunks::<5>().0 {
        let dl = chunk[0].as_u64().expect("deltaLine");
        let ds = chunk[1].as_u64().expect("deltaStart");
        if dl == 0 {
            start += ds;
        } else {
            line += dl;
            start = ds;
        }
        if chunk[3].as_u64() == Some(TT_KEYWORD) {
            keywords.push((line, start, chunk[2].as_u64().expect("length")));
        }
    }
    assert_eq!(keywords, vec![(0, 0, 4)], "{resp}");
    client.shutdown();
}

/// A name is coloured by what it means, not by how it is spelled:
/// `Monday` imported from `time` is time's variant (ENUM_MEMBER), even
/// with another open file declaring a record type `Monday`.
#[test]
fn an_imported_variant_is_coloured_by_what_it_means() {
    let mut client = LspClient::spawn();
    let other = "file:///tmp/silt_sem_tokens_monday_other.silt";
    client.did_open_and_wait(
        other,
        "type Monday { r: Float }\nfn main() { println(Monday { r: 1.0 }.r) }\n",
    );
    let uri = "file:///tmp/silt_sem_tokens_monday_main.silt";
    client.did_open_and_wait(
        uri,
        "import time.{ Monday }\nfn main() {\n  let d = Monday\n  println(d)\n}\n",
    );
    let resp = client.request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": uri } }),
    );
    let data = resp
        .pointer("/result/data")
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| panic!("expected /result/data array; got: {resp}"));
    let (mut line, mut start) = (0u64, 0u64);
    let mut tokens: Vec<(u64, u64, u64, u64)> = Vec::new();
    for chunk in data.as_chunks::<5>().0 {
        let dl = chunk[0].as_u64().expect("deltaLine");
        let ds = chunk[1].as_u64().expect("deltaStart");
        match dl {
            0 => start += ds,
            _ => {
                line += dl;
                start = ds;
            }
        }
        let len = chunk[2].as_u64().expect("length");
        tokens.push((line, start, len, chunk[3].as_u64().expect("tokenType")));
    }
    // `  let d = Monday`: `Monday` at line 2, column 10.
    assert!(
        tokens.contains(&(2, 10, 6, TT_ENUM_MEMBER)),
        "time's variant Monday: {tokens:?}"
    );
    client.shutdown();
}
