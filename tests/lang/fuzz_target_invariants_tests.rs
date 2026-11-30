//! Regression tests for the fuzz-target invariant helpers in
//! `silt::testing::fuzz_invariants`. These exercise the structural checks that
//! `fuzz/fuzz_targets/fuzz_lexer.rs`, `fuzz/fuzz_targets/fuzz_formatter.rs`,
//! `fuzz/fuzz_targets/fuzz_parser.rs`, and
//! `fuzz/fuzz_targets/fuzz_roundtrip.rs` now enforce on every fuzz input.
//!
//! Each synthetic corrupted output below is one that a check of "does
//! not panic" alone would accept, and that the invariants reject.

use silt::testing::ast::{Decl, ImportTarget, Program};
use silt::testing::fuzz_invariants::{
    check_formatter_invariants, check_formatter_invariants_of, check_json_decoding,
    check_lexer_invariants, check_parser_invariants, check_toml_decoding, json_text_of,
    toml_text_of,
};
use silt::testing::lexer::{Lexed, Lexer, Tok, Token};
use silt::testing::parser::Parser;
use silt::testing::source::Span;

// --------------------------------------------------------------------
// Lexer invariants
// --------------------------------------------------------------------

#[test]
fn lexer_invariants_accept_real_tokenization() {
    let src = "let x = 1 + 2\nfn main() { let _ = x }\n";
    let tokens = Lexer::new(silt::testing::source::FileId::default(), src)
        .tokenize()
        .checked()
        .unwrap();
    check_lexer_invariants(src, &tokens).expect("real source must satisfy invariants");
}

/// Every text of the committed fuzz corpora, of every target.
fn corpus_texts() -> Vec<(std::path::PathBuf, String)> {
    let corpora = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus");
    let mut texts = Vec::new();
    for target in std::fs::read_dir(&corpora).expect("fuzz/corpus") {
        let target = target.unwrap().path();
        if !target.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(&target).unwrap() {
            let file = file.unwrap().path();
            if let Ok(text) = std::fs::read_to_string(&file) {
                texts.push((file, text));
            }
        }
    }
    assert!(texts.len() > 100, "only {} corpus texts", texts.len());
    texts
}

/// What `fuzz_lexer` and `fuzz_parser` do with an input, on every text
/// of the corpora: the lexer goes on behind an error and the parser
/// reads whatever tokens that gives, so both run on all of them.
#[test]
fn the_lexer_and_parser_targets_hold_on_the_corpora() {
    let mut with_errors = 0;
    for (file, text) in corpus_texts() {
        let lexed = Lexer::new(silt::testing::source::FileId::default(), &text).tokenize();
        check_lexer_invariants(&text, &lexed)
            .unwrap_or_else(|err| panic!("{}: lexer invariant violated: {err}", file.display()));
        with_errors += usize::from(!lexed.errors.is_empty());
        let (program, errors) = Parser::new(lexed.clone(), &text).parse_program_recovering();
        assert!(
            errors.len() <= 51,
            "{}: {} errors",
            file.display(),
            errors.len()
        );
        if errors.is_empty() {
            check_parser_invariants(&text, &lexed, &program).unwrap_or_else(|err| {
                panic!("{}: parser invariant violated: {err}", file.display())
            });
        }
    }
    assert!(with_errors > 0, "no corpus text has a lex error");
}

/// A hand-made token stream with no trivia, as the lexer would return it.
fn lexed(tokens: Vec<(Token, Span)>) -> Lexed {
    Lexed {
        tokens: tokens
            .into_iter()
            .map(|(kind, span)| Tok {
                kind,
                span,
                newlines_before: 0,
                comments: 0..0,
            })
            .collect(),
        ..Lexed::default()
    }
}

#[test]
fn lexer_invariants_reject_missing_eof() {
    // Synthesize a token stream without the terminating Eof. The old
    // fuzz target never looked at the tokens at all; the new one
    // demands Eof as the last element.
    let src = "x";
    let tokens = vec![(
        Token::Ident(silt::testing::intern::intern("x")),
        Span::point(silt::testing::source::FileId::default(), 0),
    )];
    let err = check_lexer_invariants(src, &lexed(tokens)).unwrap_err();
    assert!(err.contains("Eof"), "unexpected error: {err}");
}

#[test]
fn lexer_invariants_reject_offset_past_source() {
    let src = "x";
    let tokens = vec![
        (
            Token::Ident(silt::testing::intern::intern("x")),
            Span::point(silt::testing::source::FileId::default(), 0),
        ),
        // Eof claiming an offset past the end of source — would be a
        // silent bug in a real lexer; the old fuzz driver never noticed.
        (
            Token::Eof,
            Span::point(silt::testing::source::FileId::default(), 99),
        ),
    ];
    let err = check_lexer_invariants(src, &lexed(tokens)).unwrap_err();
    assert!(
        err.contains("beyond source length") || err.contains("Eof span offset"),
        "unexpected error: {err}"
    );
}

#[test]
fn lexer_invariants_reject_non_monotonic_offsets() {
    let src = "ab";
    let tokens = vec![
        (
            Token::Ident(silt::testing::intern::intern("a")),
            Span::point(silt::testing::source::FileId::default(), 1),
        ),
        (
            Token::Ident(silt::testing::intern::intern("b")),
            // Rewound offset — a real lexer bug would look like this if
            // it accidentally reset position state between tokens.
            Span::point(silt::testing::source::FileId::default(), 0),
        ),
        (
            Token::Eof,
            Span::point(silt::testing::source::FileId::default(), 2),
        ),
    ];
    let err = check_lexer_invariants(src, &lexed(tokens)).unwrap_err();
    assert!(err.contains("non-monotonic"), "unexpected error: {err}");
}

#[test]
fn lexer_invariants_reject_token_after_eof() {
    let src = "x";
    let tokens = vec![
        (
            Token::Ident(silt::testing::intern::intern("x")),
            Span::point(silt::testing::source::FileId::default(), 0),
        ),
        (
            Token::Eof,
            Span::point(silt::testing::source::FileId::default(), 1),
        ),
        // Bogus extra token after Eof.
        (
            Token::Plus,
            Span::point(silt::testing::source::FileId::default(), 1),
        ),
    ];
    let err = check_lexer_invariants(src, &lexed(tokens)).unwrap_err();
    assert!(err.contains("after Eof"), "unexpected error: {err}");
}

// --------------------------------------------------------------------
// Formatter invariants
// --------------------------------------------------------------------

// `format_with` is not part of a release build.

/// The formatter, with `tamper` applied to its result before it checks
/// it: what a defect of the printer would hand to the check.
#[cfg(debug_assertions)]
fn tampered(
    tamper: fn(String) -> String,
) -> impl Fn(&str) -> Result<String, silt::testing::diagnostic::Diagnostic> {
    move |text| {
        silt::testing::format::format_with(silt::testing::source::FileId::default(), text, tamper)
    }
}

const SOURCE: &str = "-- about f\nfn f(x) {\n  let y = [1, 2]  {- two -}\n  (x + 0x10) * y\n}\n";

#[test]
fn formatter_invariants_accept_the_formatter() {
    check_formatter_invariants(SOURCE).expect("the formatter's result passes");
    check_formatter_invariants("let   x=1\n\n\nlet y=   2\n").expect("messy input");
}

#[test]
fn formatter_invariants_ignore_what_is_not_a_program() {
    check_formatter_invariants("pub fn (((\n").expect("no input");
    check_formatter_invariants("fn f() { \"open }").expect("no input");
}

/// What `fuzz_roundtrip` asks of an input: whatever lexes and parses
/// is formatted, the result parses, and the formatter's invariants hold.
fn holds_for_the_roundtrip_target(text: &str) {
    let file = silt::testing::source::FileId::default();
    let Ok(tokens) = Lexer::new(file, text).tokenize().checked() else {
        return;
    };
    if Parser::new(tokens, text).parse_program().is_err() {
        return;
    }
    let formatted = silt::testing::format::format(file, text).expect("a program is formatted");
    let tokens = Lexer::new(file, &formatted)
        .tokenize()
        .checked()
        .expect("the formatted text lexes");
    Parser::new(tokens, &formatted)
        .parse_program()
        .expect("the formatted text parses");
    check_formatter_invariants(text).expect("the formatter's invariants hold");
}

/// The input of nightly fuzz run 46232087999: an impl method with no
/// body, and the next method on its line, parsed; formatted, the first
/// stood alone and did not.
#[test]
fn the_roundtrip_target_holds_on_an_impl_method_with_no_body() {
    let seed = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fuzz/corpus/fuzz_roundtrip/impl_method_without_a_body_before_the_next.silt");
    holds_for_the_roundtrip_target(&std::fs::read_to_string(seed).expect("the seed"));
    holds_for_the_roundtrip_target(
        "type S {\n  A,\n}\n\ntrait T for S {\n  fn a(self)fn b(self) -> Int {\n    1\n  }\n}\n",
    );
}

#[test]
#[cfg(debug_assertions)]
fn formatter_invariants_reject_a_result_that_does_not_parse() {
    let err = check_formatter_invariants_of(SOURCE, tampered(|out| out.replace("[1, 2]", "[1, 2")))
        .unwrap_err();
    assert!(err.contains("would not parse"), "unexpected error: {err}");
}

#[test]
#[cfg(debug_assertions)]
fn formatter_invariants_reject_a_dropped_comment() {
    for tamper in [
        (|out| out.replace("-- about f\n", "")) as fn(String) -> String,
        |out| out.replace(" {- two -}", ""),
    ] {
        let err = check_formatter_invariants_of(SOURCE, tampered(tamper)).unwrap_err();
        assert!(err.contains("comment"), "unexpected error: {err}");
    }
}

#[test]
#[cfg(debug_assertions)]
fn formatter_invariants_reject_another_program() {
    for tamper in [
        // Parentheses that grouped.
        (|out| out.replace("(x + 0x10) * y", "x + 0x10 * y")) as fn(String) -> String,
        // A dropped element.
        |out| out.replace("[1, 2]", "[1]"),
        // A literal spelled another way.
        |out| out.replace("0x10", "16"),
    ] {
        let err = check_formatter_invariants_of(SOURCE, tampered(tamper)).unwrap_err();
        assert!(err.contains("first pass"), "unexpected error: {err}");
    }
}

#[test]
fn formatter_invariants_reject_a_second_pass_that_differs() {
    let grows = |text: &str| {
        silt::testing::format::format(silt::testing::source::FileId::default(), text)
            .map(|out| format!("-- more\n{out}"))
    };
    let err = check_formatter_invariants_of(SOURCE, grows).unwrap_err();
    assert!(err.contains("not idempotent"), "unexpected error: {err}");
}

// --------------------------------------------------------------------
// Parser invariants
// --------------------------------------------------------------------

#[test]
fn parser_invariants_accept_real_parse() {
    let src = "let x = 1\nfn main() { let _ = x }\n";
    let tokens = Lexer::new(silt::testing::source::FileId::default(), src)
        .tokenize()
        .checked()
        .unwrap();
    let program = Parser::new(tokens.clone(), src).parse_program().unwrap();
    check_parser_invariants(src, &tokens, &program)
        .expect("real parsed program must satisfy invariants");
}

#[test]
fn parser_invariants_accept_empty_source() {
    // Empty source has no significant tokens and must yield zero decls.
    let src = "";
    let tokens = Lexer::new(silt::testing::source::FileId::default(), src)
        .tokenize()
        .checked()
        .unwrap();
    let program = Parser::new(tokens.clone(), src).parse_program().unwrap();
    check_parser_invariants(src, &tokens, &program).expect("empty source must satisfy invariants");
}

#[test]
fn parser_invariants_accept_whitespace_only_source() {
    let src = "\n\n   \n";
    let tokens = Lexer::new(silt::testing::source::FileId::default(), src)
        .tokenize()
        .checked()
        .unwrap();
    let program = Parser::new(tokens.clone(), src).parse_program().unwrap();
    check_parser_invariants(src, &tokens, &program)
        .expect("whitespace-only source must satisfy invariants");
}

#[test]
fn parser_invariants_reject_decl_span_past_source() {
    // A parser bug that emits a decl with a span pointing past the end
    // of the source buffer would have slipped through the old
    // panic-only fuzz driver. The new invariant catches it.
    let src = "import foo\n";
    let tokens = Lexer::new(silt::testing::source::FileId::default(), src)
        .tokenize()
        .checked()
        .unwrap();
    let bogus_program = Program {
        decls: vec![Decl::Import(
            ImportTarget::Module(silt::testing::intern::intern("foo")),
            Span::point(silt::testing::source::FileId::default(), 9999),
        )],
        unknown: Vec::new(),
        refused_impls: Vec::new(),
        statements: Default::default(),
        late_evidence: Vec::new(),
        dict_owners: Vec::new(),
        pattern_lets: Vec::new(),
        held_types: Vec::new(),
        run_refusals: Vec::new(),
    };
    let err = check_parser_invariants(src, &tokens, &bogus_program).unwrap_err();
    assert!(
        err.contains("beyond source length"),
        "unexpected error: {err}"
    );
}

#[test]
fn parser_invariants_reject_empty_decls_for_nontrivial_source() {
    // A parser bug that silently drops every top-level construct would
    // otherwise produce an empty-but-Ok program. The invariant fires
    // because the source has significant tokens but zero decls.
    let src = "let x = 1\n";
    let tokens = Lexer::new(silt::testing::source::FileId::default(), src)
        .tokenize()
        .checked()
        .unwrap();
    let empty_program = Program::default();
    let err = check_parser_invariants(src, &tokens, &empty_program).unwrap_err();
    assert!(err.contains("zero decls"), "unexpected error: {err}");
}

#[test]
fn parser_invariants_reject_decls_from_empty_source() {
    // The symmetric bug: parser fabricates a decl from empty input.
    let src = "";
    let tokens = Lexer::new(silt::testing::source::FileId::default(), src)
        .tokenize()
        .checked()
        .unwrap();
    let bogus_program = Program {
        decls: vec![Decl::Import(
            ImportTarget::Module(silt::testing::intern::intern("ghost")),
            Span::point(silt::testing::source::FileId::default(), 0),
        )],
        unknown: Vec::new(),
        refused_impls: Vec::new(),
        statements: Default::default(),
        late_evidence: Vec::new(),
        dict_owners: Vec::new(),
        pattern_lets: Vec::new(),
        held_types: Vec::new(),
        run_refusals: Vec::new(),
    };
    let err = check_parser_invariants(src, &tokens, &bogus_program).unwrap_err();
    assert!(err.contains("empty-of-tokens"), "unexpected error: {err}");
}

// --------------------------------------------------------------------
// The decoder: json.parse, json.decode and toml.parse on any text
// --------------------------------------------------------------------

/// What `fuzz_decode` does with an input, on the texts a fixed stream
/// of bytes makes and on its corpus: each decoding of a JSON or TOML
/// text ends alike twice, and a JSON document's `json.Value` decodes as
/// its text does, for each type, with and without written impls.
#[test]
fn the_decoders_agree() {
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut byte = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 24) as u8
    };
    for k in 0..3000 {
        let bytes: Vec<u8> = (0..96).map(|_| byte()).collect();
        check_json_decoding(&json_text_of(&bytes)).unwrap_or_else(|e| panic!("{e}"));
        // (A TOML text is read three ways for each type: one in four.)
        if k % 4 == 0 {
            check_toml_decoding(&toml_text_of(&bytes)).unwrap_or_else(|e| panic!("{e}"));
        }
    }
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/fuzz_decode");
    let mut read = 0;
    for file in std::fs::read_dir(&corpus).expect("fuzz/corpus/fuzz_decode") {
        let data = std::fs::read(file.unwrap().path()).unwrap();
        check_json_decoding(&data).unwrap_or_else(|e| panic!("{e}"));
        check_json_decoding(&json_text_of(&data)).unwrap_or_else(|e| panic!("{e}"));
        check_toml_decoding(&toml_text_of(&data)).unwrap_or_else(|e| panic!("{e}"));
        if let Ok(text) = std::str::from_utf8(&data) {
            check_toml_decoding(text).unwrap_or_else(|e| panic!("{e}"));
        }
        read += 1;
    }
    assert!(read > 0, "no corpus of fuzz_decode");
}
