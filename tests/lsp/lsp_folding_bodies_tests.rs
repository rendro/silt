//! foldingRange folds the blocks of every body of a program: a
//! function's, a method's, and a top-level `let`'s value, as the same
//! closure inside a function folds.

use serde_json::json;

use crate::support::LspClient;

#[test]
fn a_top_level_let_s_closure_folds_as_one_in_a_function_does() {
    let mut client = LspClient::spawn();
    let file = "file:///tmp/silt_fold_top_level_let.silt";
    let src = "let handler = { x ->\n  let y = x + 1\n  y * 2\n}\n\n\
               fn main() {\n  let inner = { x ->\n    let y = x + 1\n    y * 2\n  }\n  \
               println(handler(1) + inner(1))\n}\n";
    client.did_open_and_wait(file, src);
    let resp = client.request(
        "textDocument/foldingRange",
        json!({ "textDocument": { "uri": file } }),
    );
    let folds: Vec<(u64, u64)> = resp
        .get("result")
        .and_then(|r| r.as_array())
        .unwrap_or_else(|| panic!("folding range result: {resp}"))
        .iter()
        .map(|f| {
            let line = |key: &str| f.get(key).and_then(|l| l.as_u64()).expect("a line");
            (line("startLine"), line("endLine"))
        })
        .collect();
    // The top-level closure (lines 0-3), main (5-11), its closure (6-9).
    assert_eq!(folds, [(0, 3), (5, 11), (6, 9)], "{resp}");
    client.shutdown();
}
