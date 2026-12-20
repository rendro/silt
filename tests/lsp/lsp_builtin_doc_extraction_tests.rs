//! Integration tests for the stdlib docs an editor shows: the builtin
//! registry cuts each builtin name's doc from the pages of
//! `docs/stdlib/` (`registry::docs::builtin_docs`), and the LSP
//! `Server` surfaces them via hover, completion, and signature-help.
//!
//! These tests spawn the compiled `silt lsp` binary as a subprocess
//! and exercise the LSP request handlers end-to-end. Helpers are
//! local to this file (kept identical to `tests/lsp/lsp.rs` so this
//! file is independently buildable).

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::support::LspClient;

static URI_COUNTER: AtomicU64 = AtomicU64::new(1);

fn unique_uri() -> String {
    let n = URI_COUNTER.fetch_add(1, Ordering::SeqCst);
    format!("file:///tmp/silt_lsp_builtin_doc_test_{n}.silt")
}

/// Extract the Markdown hover content text from a hover response.
/// Returns `None` if the response had no hover (server returned
/// `null`) or the contents shape is unexpected.
fn hover_markdown(resp: &Value) -> Option<String> {
    let contents = resp.pointer("/result/contents")?;
    // MarkupContent { kind: "markdown", value: "..." } shape.
    let value = contents.get("value")?.as_str()?;
    Some(value.to_string())
}

// ── Tests ──────────────────────────────────────────────────────────

#[test]
fn hover_on_list_map_returns_markdown_doc() {
    let mut client = LspClient::spawn();
    let uri = unique_uri();
    let source =
        "import list\n\nfn main() {\n    let xs = list.map([1, 2, 3], { x -> x + 1 })\n    xs\n}\n";
    client.did_open_and_wait(&uri, source);

    // Cursor on `map` in `list.map`. The line is
    // `    let xs = list.map([1, 2, 3], { x -> x + 1 })`
    // and `map` spans columns 18..21 (0-indexed). Use 19 to be
    // squarely inside.
    let resp = client.hover(&uri, 3, 19);
    let md = hover_markdown(&resp).expect("expected hover markdown for list.map");
    // The list.map section in list.md begins with the signature
    // line — accept any of the per-name body markers.
    assert!(
        md.contains("list.map") || md.contains("map") || md.contains("List"),
        "hover on list.map should surface its inlined doc; got:\n{md}"
    );
    // Look for prose unique to the list.map section.
    assert!(
        md.contains("Apply") || md.contains("transform") || md.contains("each"),
        "hover on list.map should mention the function's purpose; got:\n{md}"
    );
    client.shutdown();
}

#[test]
fn completion_for_list_module_includes_docs() {
    let mut client = LspClient::spawn();
    let uri = unique_uri();
    let source = "import list\n\nfn main() {\n    list.\n}\n";
    client.did_open_and_wait(&uri, source);

    // Cursor immediately after `list.` on line 3 (0-indexed).
    let resp = client.completion(&uri, 3, 9);
    let items = resp
        .pointer("/result/items")
        .or_else(|| resp.pointer("/result"))
        .and_then(|v| v.as_array())
        .expect("expected completion items array");
    assert!(!items.is_empty(), "list.<dot> should produce completions");

    // At least one of the function items must carry `documentation`
    // populated from the inlined builtin docs.
    let mut with_doc = 0usize;
    for it in items {
        if it.get("documentation").is_some() {
            with_doc += 1;
        }
    }
    assert!(
        with_doc > 0,
        "expected at least one list.* completion to carry documentation \
         (round 62 phase-2 builtin doc inlining); items: {items:?}"
    );
    client.shutdown();
}

#[test]
fn hover_on_math_cos_includes_signature_and_doc() {
    let mut client = LspClient::spawn();
    let uri = unique_uri();
    let source = "import math\n\nfn main() {\n    math.cos(0.0)\n}\n";
    client.did_open_and_wait(&uri, source);

    // Cursor on `cos` in `math.cos`, line 3 col 9-ish.
    let resp = client.hover(&uri, 3, 10);
    let md = hover_markdown(&resp).expect("expected hover markdown for math.cos");
    // The math.cos doc section's body starts with the signature
    // block and then the prose `Returns the cosine of \`x\``.
    assert!(
        md.contains("cosine"),
        "hover on math.cos should include the prose 'cosine'; got:\n{md}"
    );
    client.shutdown();
}

/// Completion of a name of the prelude documents it by its own section
/// of the globals page, as hover and signature help do, not by the
/// whole page.
#[test]
fn completion_of_a_prelude_name_documents_its_own_section() {
    let mut client = LspClient::spawn();
    let uri = unique_uri();
    let source = "fn main() {\n    printl\n}\n";
    client.did_open_and_wait(&uri, source);

    let resp = client.completion(&uri, 1, 10);
    let items = resp
        .pointer("/result/items")
        .or_else(|| resp.pointer("/result"))
        .and_then(|v| v.as_array())
        .expect("expected completion items array");
    let println = (items.iter())
        .find(|it| it["label"] == "println")
        .unwrap_or_else(|| panic!("no `println` among {items:?}"));
    let doc = println
        .pointer("/documentation/value")
        .and_then(|v| v.as_str())
        .expect("`println` is documented");
    assert!(
        doc.contains("println(value: a) -> () where a: Display"),
        "completion of println: its section; got:\n{doc}"
    );
    assert!(
        !doc.contains("# Globals") && !doc.contains("Always Available"),
        "completion of println: not the whole globals page; got:\n{doc}"
    );
    client.shutdown();
}

/// Hover on a name of the prelude (`println`, `Some`) shows its own
/// section of the globals page, as signature help does, not the whole
/// page with every other name of the prelude.
#[test]
fn hover_on_a_prelude_name_returns_its_own_section() {
    let mut client = LspClient::spawn();
    let uri = unique_uri();
    let source = "fn main() {\n    println(\"hi\")\n    let _o = Some(1)\n}\n";
    client.did_open_and_wait(&uri, source);

    for (line, col, name, own) in [
        (1, 6, "println", "println(value: a) -> () where a: Display"),
        (2, 14, "Some", "Some(value: a) -> Option(a)"),
    ] {
        let resp = client.hover(&uri, line, col);
        let md = hover_markdown(&resp).unwrap_or_else(|| panic!("hover markdown for {name}"));
        assert!(md.contains(own), "hover on {name}: its section; got:\n{md}");
        assert!(
            !md.contains("# Globals") && !md.contains("Always Available"),
            "hover on {name}: not the whole globals page; got:\n{md}"
        );
    }
    client.shutdown();
}

#[test]
fn hover_on_io_error_variant_returns_errors_doc() {
    let mut client = LspClient::spawn();
    let uri = unique_uri();
    let source = "import io\n\nfn main() {\n    let e = io.NotFound(\"x\")\n    e\n}\n";
    client.did_open_and_wait(&uri, source);

    // Cursor on `NotFound` line 3 col 17.
    let resp = client.hover(&uri, 3, 17);
    let md = hover_markdown(&resp).expect("expected hover markdown for NotFound");
    // The IoError section in errors.md mentions the variant table.
    assert!(
        md.contains("NotFound") || md.contains("path") || md.contains("Variant"),
        "hover on NotFound should include the IoError section; got:\n{md}"
    );
    client.shutdown();
}

/// Hover on a builtin module's variant (`channel.Message`) shows the
/// variant's own section, not the whole globals page.
#[test]
fn hover_on_channel_message_returns_its_own_section() {
    let mut client = LspClient::spawn();
    let uri = unique_uri();
    let source = "import channel\n\nfn main() {\n    let m = channel.Message(1)\n    m\n}\n";
    client.did_open_and_wait(&uri, source);

    // Cursor on `Message`, line 3 col 20.
    let resp = client.hover(&uri, 3, 20);
    let md = hover_markdown(&resp).expect("expected hover markdown for channel.Message");
    assert!(
        md.contains("channel.Message(value: a)"),
        "hover on channel.Message should show its section; got:\n{md}"
    );
    assert!(
        !md.contains("## `println`") && !md.contains("Always Available"),
        "hover on channel.Message should not show the whole globals page; got:\n{md}"
    );
    client.shutdown();
}

/// Hover on a variant whose name another module has too shows its own
/// enum's text: `tcp.Closed` is `TcpError`'s, and what the globals page
/// says of `channel.Closed` is shown for `channel.Closed` only.
#[cfg(feature = "tcp")]
#[test]
fn hover_on_a_variant_of_a_shared_name_shows_its_own_enum() {
    let mut client = LspClient::spawn();
    let uri = unique_uri();
    let source = "import channel\nimport int\nimport tcp\n\nfn main() {\n    let a = tcp.Closed\n    let b: channel.ChannelResult(Int) = channel.Closed\n    let c = int.Empty\n    (a, b, c)\n}\n";
    client.did_open_and_wait(&uri, source);

    // `Closed` of `tcp.Closed`, line 5 col 16.
    let md = hover_markdown(&client.hover(&uri, 5, 16)).expect("hover on tcp.Closed");
    assert!(
        md.contains("A variant of `tcp.TcpError`") && md.contains("connection closed"),
        "hover on tcp.Closed should show TcpError; got:\n{md}"
    );
    assert!(
        !md.contains("A variant of `channel`"),
        "hover on tcp.Closed shows channel's text; got:\n{md}"
    );
    // `Closed` of `channel.Closed`, line 6 col 48.
    let md = hover_markdown(&client.hover(&uri, 6, 48)).expect("hover on channel.Closed");
    assert!(
        md.contains("A variant of `channel`: write `channel.Closed`"),
        "hover on channel.Closed should show its section; got:\n{md}"
    );
    // `Empty` of `int.Empty`, line 7 col 16.
    let md = hover_markdown(&client.hover(&uri, 7, 16)).expect("hover on int.Empty");
    assert!(
        md.contains("A variant of `int.IntError`") && !md.contains("A variant of `channel`"),
        "hover on int.Empty should show IntError; got:\n{md}"
    );
    client.shutdown();
}

/// Coverage smoke test (round 62 phase-2 lock). Every member of a
/// builtin module that completion offers must have a type to show and a
/// non-empty doc string. Adding
/// a new builtin without a `## \`<name>\`` section in the matching
/// `*_MD` blob fails this test.
#[test]
fn every_authoritative_builtin_has_a_non_empty_doc_via_lsp_pipeline() {
    let docs = silt::testing::builtins::registry::docs::builtin_docs();
    use silt::testing::module;
    let names = module::builtin_modules().iter().flat_map(|m| {
        let members = module::builtin_module_functions(m)
            .into_iter()
            .chain(module::builtin_module_constants(m));
        members.map(move |member| format!("{m}.{member}"))
    });

    let mut missing: Vec<String> = Vec::new();
    for name in names {
        assert!(
            silt::testing::typechecker::builtin_member_type(&name).is_some(),
            "{name} has no type to show"
        );
        match docs.get(&name) {
            None => missing.push(name),
            Some(d) if d.trim().is_empty() => missing.push(name),
            _ => {}
        }
    }
    if !missing.is_empty() {
        missing.sort();
        panic!(
            "{} authoritative builtin name(s) lack a non-empty doc \
             string: {:?}\n\nEach entry of `registry::docs::builtin_docs()` \
             feeds hover / completion / signature-help.",
            missing.len(),
            missing,
        );
    }
}
