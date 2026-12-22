//! The editor grammars against the lexer: what is a comment, a string, a
//! number, an operator and a keyword, with the braces of closures,
//! records and maps inside interpolations.
//!
//! `vim_colours_a_text_as_the_lexer_reads_it` runs vim where the
//! machine has it. The other tests read the files, so what vim's order
//! and TextMate's rule list decide is checked on every machine.

use std::path::PathBuf;

#[cfg(unix)]
use silt::testing::lexer::{Lexer, Token};

const VIM: &str = "editors/vim/syntax/silt.vim";
const VSCODE: &str = "editors/vscode/syntaxes/silt.tmLanguage.json";

/// Each line had a wrong colour in one of the grammars, or stands beside
/// one that had.
#[cfg(unix)]
const SAMPLE: &str = r#####"-- a plain comment, "quote
--no space, and {a brace
fn main() { -- trailing {x
  let a = 5 - 3 --- it's "one
  let b = a--b " c
  let c = "{list.map(xs) { x -> x } |> string.join(", ")}" + tail
  let d = "{f({ y -> y }, "q")} rest" + tail
  let e = "{#{"a": { y -> y }}} and {P { x: 1 }.x} {{ 1 }}" + 2 -- m "
  let f = "{-x}" - 1
  let g = #{ "k": #[1, 2], "j": { z -> "{z}" } } {- { " {- d -} -} + 1.5e3
  let h = "\{ {f { """}{""" }} \} \" \\" - 0xFF
  let i = """raw "q" {x} -- no""" + 1
  let j = { a: 1 {- } -} }
}
-- end } "
fn tail() -> Int { 1 }
"#####;

fn repo_file(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel)
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(repo_file(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// What the lexer makes of each byte of `source`: `c` a comment, `s`
/// a string, `n` a number, `o` an operator, `k` a keyword, `.` the
/// rest (names, delimiters, spaces, the braces of an interpolation).
#[cfg(unix)]
fn lexer_classes(source: &str) -> String {
    let lexed = Lexer::new(Default::default(), source)
        .tokenize()
        .checked()
        .expect("the sample lexes");
    let mut classes: Vec<u8> = (source.bytes())
        .map(|b| if b == b'\n' { b } else { b'.' })
        .collect();
    let mut paint = |start: u32, end: u32, class: u8| {
        for c in &mut classes[start as usize..end as usize] {
            if *c != b'\n' {
                *c = class;
            }
        }
    };
    for comment in &lexed.comments {
        paint(comment.span.start, comment.span.end, b'c');
    }
    for tok in &lexed.tokens {
        let (start, end) = (tok.span.start, tok.span.end);
        match &tok.kind {
            Token::StringLit(_) | Token::StringEnd(_) => paint(start, end, b's'),
            // Its last byte is the `{` of the interpolation.
            Token::StringStart(_) | Token::StringMiddle(_) => paint(start, end - 1, b's'),
            Token::Int(_) | Token::Float(_) => paint(start, end, b'n'),
            Token::Plus
            | Token::Minus
            | Token::Star
            | Token::Slash
            | Token::Percent
            | Token::EqEq
            | Token::NotEq
            | Token::Lt
            | Token::Gt
            | Token::LtEq
            | Token::GtEq
            | Token::AndAnd
            | Token::OrOr
            | Token::Not
            | Token::Pipe
            | Token::Question
            | Token::Caret
            | Token::DotDot
            | Token::Arrow
            | Token::Eq => paint(start, end, b'o'),
            kind if kind.keyword().is_some() => paint(start, end, b'k'),
            _ => {}
        }
    }
    String::from_utf8(classes).expect("ASCII")
}

/// Writes the classes of `lexer_classes` for the file `$SAMPLE` to
/// `$OUT`, as vim colours it with `$GRAMMAR`.
#[cfg(unix)]
const SCRIPT: &str = r#"set nocompatible
syntax on
edit $SAMPLE
unlet! b:current_syntax
source $GRAMMAR
let s:class = {
  \ 'siltLineComment': 'c', 'siltBlockComment': 'c', 'siltTodo': 'c',
  \ 'siltString': 's', 'siltRawString': 's', 'siltStringEscape': 's',
  \ 'siltNumber': 'n', 'siltFloat': 'n', 'siltOperator': 'o',
  \ 'siltKeyword': 'k', 'siltBoolean': 'k' }
let s:out = []
for s:l in range(1, line('$'))
  let s:row = ''
  for s:c in range(1, strlen(getline(s:l)))
    let s:row .= get(s:class, synIDattr(synID(s:l, s:c, 1), 'name'), '.')
  endfor
  call add(s:out, s:row)
endfor
call writefile(s:out, $OUT)
qa!
"#;

#[cfg(unix)]
#[test]
fn vim_colours_a_text_as_the_lexer_reads_it() {
    use std::process::{Command, Stdio};

    let has_syntax = Command::new("vim")
        .arg("--version")
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("+syntax"));
    if !has_syntax {
        eprintln!("skipped: no vim with +syntax on this machine");
        return;
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("vim_grammar");
    std::fs::create_dir_all(&dir).expect("a directory");
    let at = |name: &str| dir.join(name);
    let _ = std::fs::remove_file(at("out"));
    std::fs::write(at("sample.silt"), SAMPLE).expect("write the sample");
    std::fs::write(at("classes.vim"), SCRIPT).expect("write the script");
    let status = Command::new("vim")
        .args(["-N", "-u", "NONE", "-i", "NONE", "-n", "-es", "-S"])
        .arg(at("classes.vim"))
        .env("SAMPLE", at("sample.silt"))
        .env("GRAMMAR", repo_file(VIM))
        .env("OUT", at("out"))
        .stdin(Stdio::null())
        .status()
        .expect("run vim");
    let got = std::fs::read_to_string(at("out"))
        .unwrap_or_else(|e| panic!("vim ({status}) wrote no classes: {e}"));
    let want = lexer_classes(SAMPLE);
    for ((text, got), want) in SAMPLE.lines().zip(got.lines()).zip(want.lines()) {
        assert_eq!(got, want, "vim's colours (left) of the line\n{text}");
    }
    assert_eq!(got.lines().count(), SAMPLE.lines().count());
}

/// Of two items that start at one column vim takes the one defined last,
/// so `--` is a comment and not two operators only when the comments
/// stand behind the operators, and `{-` only when they stand behind the
/// brace.
#[test]
fn vim_defines_the_comments_behind_what_starts_as_they_do() {
    let vim = read(VIM);
    let line = |start: &str| {
        (vim.lines().position(|l| l.starts_with(start)))
            .unwrap_or_else(|| panic!("{VIM} has no line {start}"))
    };
    let minus = line("syntax match siltOperator \"-\"");
    let brace = line("syntax region siltBraces transparent start='{'");
    assert!(line("syntax match siltLineComment ") > minus);
    assert!(line("syntax region siltBlockComment ") > brace);
}

/// The TextMate grammar reads a brace with what it holds as one, so the
/// `}` of a closure does not end the interpolation around it; and it
/// looks for a comment before a brace.
#[test]
fn vscode_nests_braces_and_reads_comments_first() {
    let grammar: serde_json::Value = serde_json::from_str(&read(VSCODE)).expect("JSON");
    let order: Vec<&str> = (grammar["patterns"].as_array().expect("patterns").iter())
        .filter_map(|p| p["include"].as_str())
        .collect();
    assert_eq!(order[..2], ["#comments", "#braces"]);
    let braces = &grammar["repository"]["braces"];
    assert_eq!(braces["begin"], r"(#\{)|\{");
    assert_eq!(braces["end"], r"\}");
    assert_eq!(braces["patterns"][0]["include"], "$self");
}
