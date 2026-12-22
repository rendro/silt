//! The formatter: `silt fmt` and the language server's formatting. It
//! follows the token stream.
//!
//! - `doc`: the layout document and its renderer;
//! - `cursor`: the token cursor, which brings every comment;
//! - `print`: syntax tree and tokens to a document;
//! - `check`: the oracle that judges the result.
//!
//! # Why a second pass changes nothing
//!
//! Formatting the result gives the result again. With comments that is
//! not obvious, since a comment may end up behind other tokens than it
//! stood behind. It holds because of four rules, each of which the
//! property runner (`tests/frontend/fmt_property/`) has shown to be
//! needed:
//!
//! 1. What a comment is (at the end of a line, on a line of its own,
//!    between two tokens) is read off the tokens and line breaks around
//!    it, and the printer writes it so that the same is read off the
//!    result (`cursor`).
//! 2. A comment is not part of the layout. It has no width; a `--`
//!    comment breaks only the groups it stands in, and those break
//!    wherever in them the comment stands; where two comments cannot
//!    share a line, the line is broken at the first one before what
//!    follows is laid out (`doc`).
//! 3. The printer never moves a token past a comment. Parentheses with
//!    a comment directly inside them stay, and so does a closure
//!    argument with a comment between it and the call's parentheses
//!    (`print`).
//! 4. A line break is only ever written where the grammar allows one
//!    whatever stands around it, or where the source has one.
//!
//! # Known layouts
//!
//! Where a comment stands in parentheses that would otherwise go, the
//! result keeps what was written rather than move the comment. They are
//! stable, and not what one would write:
//!
//! - `(f(a) {- c -}) { x -> x }`: parentheses around the first links of
//!   a chain, here around a call in front of its closure, with a
//!   comment directly inside them. They group nothing, and stay as
//!   parentheses around an expression with such a comment do. Without
//!   them a `--` comment in front of the `)` and a second one behind
//!   the closure's `->` would need the same line, and the `{` may not
//!   start the next one.
//! - `x as ({- c -} T).f`: the printer puts the parentheses around the
//!   ascription, `(x as T).f`, and the type's own become those; with a
//!   comment behind the type's opening parenthesis the type keeps its
//!   own inside them, `(x as ({- c -} T)).f`, so that the comment stays
//!   between `as` and the type.
//! - `{ (0) | _ -> 1 }` and `{ (_ | 0) -> 1 }`: an alternative that a
//!   closure's parameters cannot hold bare (a number, a string, a
//!   range, a `^pin`) has parentheses around it or around the
//!   or-pattern, as the source has; both stay.

pub(crate) mod check;
pub(crate) mod cursor;
pub(crate) mod doc;
pub(crate) mod print;

use crate::diagnostic::{Code, Diagnostic};
use crate::lexer::{Lexed, Lexer};
use crate::parser::Parser;
use crate::source::{FileId, Span};

/// The width the printer fills.
pub(crate) const WIDTH: usize = 100;

/// `text`, of a comment or a string, with its line ends written as line
/// feeds. A line end is a line feed and the one carriage return in
/// front of it, as the lexer reads it; a carriage return in front of
/// that one is the line's own (part of a string's value). Such a line
/// end is written as it stands: as a line feed alone, the next read
/// would take the line's carriage return for the line end's, and drop
/// it (`"a\r\r\n"` would lose a carriage return on every pass).
pub(crate) fn line_ends_as_lf(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("\r\n") {
        let (line, after) = rest.split_at(at);
        out.push_str(line);
        match line.ends_with('\r') {
            true => out.push_str("\r\n"),
            false => out.push('\n'),
        }
        rest = &after[2..];
    }
    out.push_str(rest);
    out
}

/// What would have gone wrong, phrased to follow "formatting refused: ",
/// and the place in the input it belongs to, when there is one.
#[derive(Debug)]
pub(crate) struct Refusal {
    pub message: String,
    pub span: Option<Span>,
}

/// Format `source`, the text of `file`.
///
/// An error is the lexer's or the parser's diagnostic for a text that
/// is not a program, or a refusal ([`Code::FormatRefused`]): the text is
/// fine, but the printer could not follow its tokens, or its result
/// failed the check that every result goes through before it is returned
/// (see `check`): it parses, it is the same program, it spells every
/// literal the same way, and it holds the same comments in the same
/// order. A refusal is a defect of the formatter.
///
/// The printer and the oracle recurse over the syntax tree, as the
/// checker and the compiler do, and run as those do on the caller's
/// stack: `silt` gives its main thread room for the deepest tree the
/// parser accepts.
pub fn format(file: FileId, source: &str) -> Result<String, Diagnostic> {
    format_here(file, source, |text| text)
}

/// `format`, with `tamper` applied to the printer's result before the
/// oracle sees it: the way to test that a wrong result is refused and
/// not returned. Not part of a release build.
#[cfg(any(test, debug_assertions))]
pub fn format_with(
    file: FileId,
    source: &str,
    tamper: impl FnOnce(String) -> String,
) -> Result<String, Diagnostic> {
    format_here(file, source, tamper)
}

/// A refusal as a diagnostic: at its place, or at the first token.
fn refused(file: FileId, lexed: &Lexed, refusal: Refusal) -> Diagnostic {
    refused_in(file, &Refusable::of(lexed), refusal)
}

/// What a refusal needs of the tokens of the text, kept when they are
/// not (see [`check::verify`]).
struct Refusable {
    first: Option<Span>,
    commented: bool,
}

impl Refusable {
    fn of(lexed: &Lexed) -> Refusable {
        Refusable {
            first: lexed.tokens.first().map(|tok| tok.span),
            commented: !lexed.comments.is_empty(),
        }
    }
}

fn refused_in(file: FileId, text: &Refusable, refusal: Refusal) -> Diagnostic {
    let span = refusal.span.or(text.first).unwrap_or(Span::point(file, 0));
    // What helps until the defect is fixed; a comment only where the
    // text has one.
    let way_out = if !text.commented {
        "simplifying the expression"
    } else {
        "moving the comment onto a line of its own or simplifying the expression"
    };
    Diagnostic::error(
        Code::FormatRefused,
        span,
        format!("formatting refused: {}", refusal.message),
    )
    .with_note("the text was left unchanged")
    .with_note(format!(
        "this is a defect in `silt fmt`, not in your program; until it is fixed, {way_out} \
         usually lets the file format"
    ))
}

fn format_here(
    file: FileId,
    source: &str,
    tamper: impl FnOnce(String) -> String,
) -> Result<String, Diagnostic> {
    let mut lexed = Lexer::new(file, source).tokenize().checked()?;
    let program = Parser::parse_lent(&mut lexed, source)?;
    let doc = print::program(source, &lexed, &program).map_err(|mismatch| {
        let refusal = Refusal {
            message: mismatch.message,
            span: Some(mismatch.span),
        };
        refused(file, &lexed, refusal)
    })?;
    let mut output = doc::render(&doc, WIDTH);
    // (What is held at once is what a large file costs: the document is
    // done with.)
    drop(doc);
    // A byte-order mark stays where it is.
    if source.starts_with('\u{feff}') {
        output.insert(0, '\u{feff}');
    }
    let output = tamper(output);
    // Text that is returned unchanged needs no check.
    if output != source {
        let refusable = Refusable::of(&lexed);
        check::verify(source, lexed, program, &output)
            .map_err(|refusal| refused_in(file, &refusable, refusal))?;
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(source: &str) -> String {
        match format(FileId::default(), source) {
            Ok(text) => text,
            Err(e) => panic!("{source:?} is not formatted: {e:?}"),
        }
    }

    #[test]
    fn a_refused_name_or_pattern_is_not_formatted_and_is_shown_at_its_place() {
        for (source, at, code) in [
            ("import list as L\n", "L", Code::NameCase),
            (
                "trait shape {\n  fn area(self) -> Int\n}\n",
                "shape",
                Code::NameCase,
            ),
            (
                "fn f(m) {\n  match m {\n    #{} -> 0\n  }\n}\n",
                "#{}",
                Code::EmptyMapPattern,
            ),
            (
                "fn main() {\n  let (_, _) as t = (1, 2)\n}\n",
                "(_, _)",
                Code::AsBehindName,
            ),
        ] {
            let error = format(FileId::default(), source).expect_err(source);
            assert_eq!(error.code, code, "{source:?}");
            assert_eq!(
                error.span.start as usize,
                source.find(at).unwrap(),
                "{source:?}"
            );
        }
    }

    #[test]
    fn the_result_is_a_fixed_point() {
        let source = "import b\nimport a\nfn main(){let x=[1,2,]\nprintln(x)}";
        let once = fmt(source);
        assert_eq!(
            once,
            "import a\nimport b\n\nfn main() {\n  let x = [1, 2]\n  println(x)\n}\n"
        );
        assert_eq!(fmt(&once), once);
    }

    #[test]
    fn a_file_without_declarations_keeps_its_comments() {
        assert_eq!(fmt(""), "");
        assert_eq!(fmt("\n\n"), "");
        assert_eq!(
            fmt("-- only\n\n\n{- a\n   b -}"),
            "-- only\n\n{- a\n   b -}\n"
        );
    }

    #[test]
    fn a_byte_order_mark_and_carriage_returns() {
        // The mark stays; line ends become line feeds, inside a string
        // too, whose value they do not change. A carriage return that
        // ends no line stays.
        assert_eq!(
            fmt("\u{feff}fn main() {\r\n  1 -- one\r\n}\r\n"),
            "\u{feff}fn main() {\n  1 -- one\n}\n"
        );
        assert_eq!(
            fmt("fn main() {\n  \"a\r\nb{1}c\r\nd\"\n}\n"),
            "fn main() {\n  \"a\nb{1}c\nd\"\n}\n"
        );
        let text = "fn main() {\n  let _ = \"a\rb\"\n}\n";
        assert_eq!(fmt(text), text);
    }

    #[test]
    fn a_line_end_after_a_carriage_return_of_the_line_stays_as_written() {
        // The line end's own carriage return goes; one in front of it is
        // the line's, and a line feed alone after it would make it the
        // line end's on the next pass. A fixed point either way.
        for (text, written) in [
            ("a\r\nb", "a\nb"),
            ("a\r\r\nb", "a\r\r\nb"),
            ("a\r\r\r\n", "a\r\r\r\n"),
            ("\r\n\r\n", "\n\n"),
            ("a\rb\r", "a\rb\r"),
        ] {
            assert_eq!(super::line_ends_as_lf(text), written, "{text:?}");
            assert_eq!(super::line_ends_as_lf(written), written, "{written:?}");
        }
    }

    #[test]
    fn a_syntax_error_is_the_parser_s_diagnostic() {
        let error = format(FileId::default(), "fn main() { let }").unwrap_err();
        assert_eq!(error.phase(), crate::diagnostic::Phase::Parse, "{error:?}");
        let error = format(FileId::default(), "fn main() { \"open }").unwrap_err();
        assert_eq!(error.phase(), crate::diagnostic::Phase::Lex, "{error:?}");
    }

    #[test]
    fn a_wrong_result_is_refused_and_not_returned() {
        // The oracle is fed what a defect in the printer would give it.
        let source = "-- Adds one.\nfn inc(x) {\n  x + 0x01 -- one\n}\n";
        let refused = |tamper: fn(String) -> String| match format_with(
            FileId::default(),
            &format!("\n{source}"),
            tamper,
        ) {
            Err(refusal) if refusal.code == Code::FormatRefused => refusal.message,
            other => panic!("not refused: {other:?}"),
        };
        assert!(refused(|text| text.replace("0x01", "1")).contains("another way"));
        assert!(refused(|text| text.replace(" -- one", "")).contains("lose the comment"));
        assert!(refused(|text| text.replace("x +", "x -")).contains("would not stay"));
        assert!(refused(|text| text.replace("one.\n", "one.\n\n")).contains("the top of the file"));
        assert!(refused(|text| text.replace("x + 0x01", "(x + 0x01")).contains("would not parse"));
        // Untampered, it is formatted.
        assert_eq!(fmt(&format!("\n{source}")), source);
    }

    #[test]
    fn a_refusal_speaks_of_a_comment_only_where_there_is_one() {
        let note = |source: &str| {
            let refusal = format_with(FileId::default(), source, |text| text.replace("0x01", "1"))
                .unwrap_err();
            assert_eq!(refusal.code, Code::FormatRefused, "{refusal:?}");
            refusal.notes.join("\n")
        };
        let with = note("fn inc(x) {\n  x + 0x01 -- one\n}\n");
        assert!(with.contains("moving the comment"), "{with}");
        let without = note("fn inc(x) {\n  x + 0x01\n}\n");
        assert!(!without.contains("comment"), "{without}");
        assert!(without.contains("simplifying the expression"), "{without}");
    }

    #[test]
    fn the_deepest_chains_are_printed() {
        // On the stack `silt` gives its main thread: the tree of a chain
        // is as deep as the chain is long.
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(|| {
                let chain = vec!["x"; 2000].join(" + ");
                let source = format!("fn main() {{\n  {chain}\n}}\n");
                let once = fmt(&source);
                assert!(once.lines().count() > 20);
                assert_eq!(fmt(&once), once);
                for link in [".f", "()", "?"] {
                    let chain = format!("x{}", link.repeat(2000));
                    let source = format!("fn main() {{\n  {chain}\n}}\n");
                    assert_eq!(fmt(&source), source, "{link}");
                }
                // A minus in front of a minus gets parentheses, which
                // count no more levels than the minus did.
                let source = format!("fn main() {{\n  {}x\n}}\n", "- ".repeat(100));
                let once = fmt(&source);
                assert!(once.contains("-(-(-(-"), "{once}");
                assert_eq!(fmt(&once), once);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
