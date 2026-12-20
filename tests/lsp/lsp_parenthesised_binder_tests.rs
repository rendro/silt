//! A name bound in parentheses, `((x))`, is the name alone: its
//! semantic token and the range rename offers cover the name, not the
//! parentheses behind it.

use serde_json::json;

use crate::support::LspClient;

/// Indexes into `TOKEN_LEGEND` (src/lsp/semantic_tokens.rs).
const TT_PARAMETER: u64 = 5;
const TT_VARIABLE: u64 = 6;

const SRC: &str = concat!(
    "fn f((a)) -> Int {\n",
    "  a\n",
    "}\n",
    "\n",
    "fn main() {\n",
    "  let ((y)) = 1\n",
    "  let t = match y {\n",
    "    ((z)) -> z\n",
    "  }\n",
    "  let two = { ((x)) -> x }\n",
    "  println(f(y) + t + two(1))\n",
    "}\n",
);

#[test]
fn a_parenthesised_binder_s_token_covers_the_name() {
    let mut client = LspClient::spawn();
    let uri = "file:///tmp/silt_paren_binder_tokens.silt";
    client.did_open_and_wait(uri, SRC);
    let resp = client.request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": uri } }),
    );
    let data = resp
        .pointer("/result/data")
        .and_then(|v| v.as_array())
        .unwrap_or_else(|| panic!("expected /result/data array; got: {resp}"));
    let (mut line, mut start) = (0u64, 0u64);
    let mut tokens = Vec::new();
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
    for (want, what) in [
        ((0, 6, 1, TT_PARAMETER), "the parameter a"),
        ((5, 8, 1, TT_VARIABLE), "the let's binder y"),
        ((7, 6, 1, TT_VARIABLE), "the arm's binder z"),
        ((9, 16, 1, TT_PARAMETER), "the closure's parameter x"),
    ] {
        assert!(tokens.contains(&want), "{what}: {tokens:?}");
    }
    client.shutdown();
}

#[test]
fn rename_offers_a_parenthesised_binder_s_name_alone() {
    let mut client = LspClient::spawn();
    let uri = "file:///tmp/silt_paren_binder_rename.silt";
    client.did_open_and_wait(uri, SRC);
    for (line, character) in [(0, 6), (5, 8), (7, 6), (9, 16)] {
        let resp = client.request(
            "textDocument/prepareRename",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
        );
        let result = resp.get("result").unwrap_or_else(|| panic!("{resp}"));
        let range = result.get("range").unwrap_or(result);
        let at = |key: &str| {
            let pos = &range[key];
            (pos["line"].as_u64(), pos["character"].as_u64())
        };
        assert_eq!(
            (at("start"), at("end")),
            (
                (Some(line), Some(character)),
                (Some(line), Some(character + 1))
            ),
            "{resp}"
        );
    }
    client.shutdown();
}
