use std::fmt;
use std::ops::Range;

use crate::ast::BinOp;
use crate::diagnostic::{Code, Diagnostic};
use crate::intern::{self, Symbol};
use crate::source::{FileId, Span};

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    // Keywords
    Let,
    Fn,
    Type,
    Trait,
    Match,
    When,
    Return,
    Pub,
    Opaque,
    Import,
    As,
    Else,
    Where,

    // Literals
    /// An integer literal's magnitude. `Int(i64::MIN)` is the magnitude
    /// 2^63, which no Int has: the parser accepts it only directly after a
    /// minus sign, as the smallest Int.
    Int(i64),
    Float(f64),
    Bool(bool),
    /// A complete string with no interpolation.
    StringLit(String),
    /// Start of an interpolated string (text before first `{`)
    StringStart(String),
    /// Middle segment between `}` and next `{`
    StringMiddle(String),
    /// End segment after last `}` to closing `"`
    StringEnd(String),

    // Identifiers
    Ident(Symbol),

    // Operators
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    EqEq,
    NotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,
    AndAnd,
    OrOr,
    Not,
    Pipe,     // |>
    Bar,      // |
    Question, // ?
    Caret,    // ^
    DotDot,   // ..
    Arrow,    // ->

    // Delimiters
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    HashBrace,   // #{
    HashBracket, // #[

    // Punctuation
    Comma,
    Colon,
    Dot,
    Eq, // =

    /// Text that is no token: the lexer said what is wrong with it
    /// (`Lexed::errors`) and went on behind it.
    Error,

    Eof,
}

impl Token {
    /// How a keyword or a mark is written; `None` for a token with a
    /// value (a literal, a name), `Error` and `Eof`.
    pub(crate) const fn spelling(&self) -> Option<&'static str> {
        Some(match self {
            Token::Let => "let",
            Token::Fn => "fn",
            Token::Type => "type",
            Token::Trait => "trait",
            Token::Match => "match",
            Token::When => "when",
            Token::Return => "return",
            Token::Pub => "pub",
            Token::Opaque => "opaque",
            Token::Import => "import",
            Token::As => "as",
            Token::Else => "else",
            Token::Where => "where",
            Token::Plus => "+",
            Token::Minus => "-",
            Token::Star => "*",
            Token::Slash => "/",
            Token::Percent => "%",
            Token::EqEq => "==",
            Token::NotEq => "!=",
            Token::Lt => "<",
            Token::Gt => ">",
            Token::LtEq => "<=",
            Token::GtEq => ">=",
            Token::AndAnd => "&&",
            Token::OrOr => "||",
            Token::Not => "!",
            Token::Pipe => "|>",
            Token::Bar => "|",
            Token::Question => "?",
            Token::Caret => "^",
            Token::DotDot => "..",
            Token::Arrow => "->",
            Token::LParen => "(",
            Token::RParen => ")",
            Token::LBrace => "{",
            Token::RBrace => "}",
            Token::LBracket => "[",
            Token::RBracket => "]",
            Token::HashBrace => "#{",
            Token::HashBracket => "#[",
            Token::Comma => ",",
            Token::Colon => ":",
            Token::Dot => ".",
            Token::Eq => "=",
            _ => return None,
        })
    }

    /// Whether the token opens a bracket of code: `(`, `[`, `{`, `#{` or
    /// `#[`.
    pub(crate) fn opens_bracket(&self) -> bool {
        matches!(
            self,
            Token::LParen | Token::LBracket | Token::LBrace | Token::HashBrace | Token::HashBracket
        )
    }

    /// Whether the token closes a bracket of code: `)`, `]` or `}`.
    pub(crate) fn closes_bracket(&self) -> bool {
        matches!(self, Token::RParen | Token::RBracket | Token::RBrace)
    }

    /// The keyword the token is, as it is written (one of `KEYWORDS`);
    /// `None` for any other token.
    pub fn keyword(&self) -> Option<&'static str> {
        self.spelling()
            .filter(|text| text.starts_with(|c: char| c.is_ascii_lowercase()))
    }

    /// Whether a line that starts with this token goes on with the
    /// expression of the line above: `|>`, `.`, `as`, `..` or a binary
    /// operator other than `+` and `-` (which start a new statement).
    pub(crate) fn continues_a_line(&self) -> bool {
        matches!(self, Token::Pipe | Token::Dot | Token::As | Token::DotDot)
            || BinOp::from_token(self).is_some_and(|op| !matches!(op, BinOp::Add | BinOp::Sub))
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(spelling) = self.spelling() {
            return f.write_str(spelling);
        }
        match self {
            Token::Int(n) => write!(f, "{}", n.unsigned_abs()),
            // (As a Float is shown.)
            Token::Float(n) => crate::value::Float::write_text(*n, f),
            Token::Bool(b) => write!(f, "{b}"),
            Token::StringLit(s) => {
                f.write_str("\"")?;
                escape_into(f, s)?;
                f.write_str("\"")
            }
            Token::StringStart(s) => {
                f.write_str("\"")?;
                escape_into(f, s)?;
                f.write_str("{")
            }
            Token::StringMiddle(s) => {
                f.write_str("}")?;
                escape_into(f, s)?;
                f.write_str("{")
            }
            Token::StringEnd(s) => {
                f.write_str("}")?;
                escape_into(f, s)?;
                f.write_str("\"")
            }
            Token::Ident(s) => write!(f, "{s}"),
            Token::Error => write!(f, "invalid token"),
            Token::Eof => write!(f, "EOF"),
            _ => unreachable!("a token without a value has a spelling"),
        }
    }
}

/// A token with its place in the source and the trivia in front of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Tok {
    pub kind: Token,
    pub span: Span,
    /// Line breaks between the previous token or comment and this token,
    /// saturating at 2 (0 = same line, 1 = next line, 2 = a blank line).
    pub newlines_before: u8,
    /// Comments between the previous token and this one: a range of
    /// `Lexed::comments`. The end-of-file token carries the last comments
    /// of the file.
    pub comments: Range<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentKind {
    /// `-- ...` up to (not including) the line break.
    Line,
    /// `{- ... -}` with any nesting.
    Block,
}

/// A comment. Its text is `&source[span]`, delimiters included.
#[derive(Debug, Clone, PartialEq)]
pub struct Comment {
    pub kind: CommentKind,
    pub span: Span,
    /// Line breaks between the previous token or comment and this
    /// comment, saturating at 2. A comment is trailing when this is 0 and
    /// a token precedes it; otherwise it leads the next token.
    pub newlines_before: u8,
}

impl Comment {
    /// The comment as written in `source`, the text it was lexed from.
    pub fn text<'a>(&self, source: &'a str) -> &'a str {
        &source[self.span.start as usize..self.span.end as usize]
    }
}

/// What the lexer makes of a file: its tokens, its comments in source
/// order, and what is wrong with the text. Each token names the comments
/// in front of it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Lexed {
    pub tokens: Vec<Tok>,
    pub comments: Vec<Comment>,
    /// The lex errors, in source order: the first `MAX_SYNTAX_ERRORS`
    /// of them. Text that is no token is a `Token::Error` among the
    /// tokens; a string with a wrong escape is still its string token.
    /// A mistake that is made again (a name with a letter outside ASCII
    /// that is used again, another semicolon) is one error, at its
    /// first place, with a note that counts the others: their tokens
    /// are `Token::Error`s without an error of their own (a semicolon
    /// has no token: see `semicolons`). A text with an error is never
    /// run or formatted.
    pub errors: Vec<Diagnostic>,
    /// The errors behind those of `errors`, which are counted and not
    /// kept. With the first of them the tokens end: the rest of the
    /// text is one `Token::Error`, so what is kept of a text that is
    /// no program at all does not grow with it.
    pub more_errors: usize,
    /// Whether the text ends inside a string or a block comment that is
    /// not closed (see `is_cut_short`).
    pub cut_short: bool,
    /// Whether a backslash stands outside every string. Silt has none
    /// there: the quotes of the text are off (one too many or too few
    /// somewhere in front), and what was read as a string is code and
    /// the other way round (see `is_cut_short`).
    pub quotes_off: bool,
    /// Where each run of semicolons starts (a byte offset). A semicolon
    /// is reported and read as the line break it stands for, so it is
    /// no token; where a comma belongs (between the elements of a
    /// list), the parser reads it as that comma.
    pub semicolons: Vec<u32>,
}

impl Lexed {
    /// The tokens of a text without a lex error, or its first error.
    pub fn checked(mut self) -> Result<Lexed, Diagnostic> {
        match self.errors.is_empty() {
            true => Ok(self),
            false => Err(self.errors.swap_remove(0)),
        }
    }

    /// Whether what the tokens are cannot be trusted: the text ends
    /// inside a string or a block comment that is not closed, or a
    /// backslash stands outside every string (the quotes are off).
    /// Where a string was meant to start or end is unknown then, so
    /// what the tokens in front and behind are is unknown too: only the
    /// lexer's first error is worth reporting for such a text.
    pub(crate) fn is_cut_short(&self) -> bool {
        self.cut_short || self.quotes_off
    }

    /// Whether more lines can finish the text: a delimiter of code
    /// (`(`, `[`, `{`, `#{`, `#[`) or a string interpolation is open at
    /// its end, or the text ends inside a string or a block comment
    /// that is not closed and no string interpolation is open. The REPL
    /// reads another line of such an input.
    ///
    /// A text that ends in a string inside a string interpolation is
    /// not such a text: in `println("{")` the brace wants a backslash,
    /// and the quote behind it opens a string that no later line is
    /// meant to close. A closer with nothing of its kind open closes
    /// nothing; the end of an interpolation closes what was opened
    /// inside it.
    #[cfg(any(feature = "repl", test))]
    pub(crate) fn ends_open(&self) -> bool {
        #[derive(PartialEq)]
        enum Open {
            Code,
            Interpolation,
        }
        let mut open = Vec::new();
        for tok in &self.tokens {
            match tok.kind {
                ref kind if kind.opens_bracket() => open.push(Open::Code),
                Token::StringStart(_) => open.push(Open::Interpolation),
                ref kind if kind.closes_bracket() => {
                    if open.last() == Some(&Open::Code) {
                        open.pop();
                    }
                }
                Token::StringEnd(_) => {
                    if let Some(at) = open.iter().rposition(|o| *o == Open::Interpolation) {
                        open.truncate(at);
                    }
                }
                _ => {}
            }
        }
        if self.more_errors > 0 {
            return false;
        }
        match self.cut_short {
            true => !open.contains(&Open::Interpolation),
            false => !open.is_empty(),
        }
    }

    /// Whether the last token of the text is one that what follows
    /// goes on from: a token that continues a line, `+`, `-`, `=`, `->`
    /// or `:`. In a file the next line goes on from such a token, and the
    /// REPL reads another line of such an input.
    #[cfg(feature = "repl")]
    pub(crate) fn ends_in_operator(&self) -> bool {
        let last = self.tokens.iter().rev().find(|tok| tok.kind != Token::Eof);
        last.is_some_and(|tok| {
            tok.kind.continues_a_line()
                || matches!(
                    tok.kind,
                    Token::Plus | Token::Minus | Token::Eq | Token::Arrow | Token::Colon
                )
        })
    }

    /// The comments between the token before `tok` and `tok`.
    pub(crate) fn comments_before(&self, tok: &Tok) -> &[Comment] {
        &self.comments[tok.comments.start as usize..tok.comments.end as usize]
    }

    /// Whether `tok` starts a line: a line break stands between the
    /// token before it and `tok`, in front of or behind the comments
    /// between them. (A `{- -}` comment that spans lines is no line
    /// break: what follows it stands on the line it ends on.)
    pub(crate) fn line_break_before(&self, tok: &Tok) -> bool {
        tok.newlines_before > 0
            || self
                .comments_before(tok)
                .iter()
                .any(|comment| comment.newlines_before > 0)
    }
}

/// How many lex and parse errors of one file are kept and reported; the
/// rest are counted.
pub const MAX_SYNTAX_ERRORS: usize = 50;

/// A token and where it starts, as the scanners hand it to `tokenize`.
type Scanned = (Token, Span);

/// The keyword tokens; `KEYWORDS` spells them in this order.
const KEYWORD_TOKENS: &[Token] = &[
    Token::As,
    Token::Else,
    Token::Fn,
    Token::Import,
    Token::Let,
    Token::Match,
    Token::Opaque,
    Token::Pub,
    Token::Return,
    Token::Trait,
    Token::Type,
    Token::When,
    Token::Where,
];

/// Authoritative keyword list. Reserved words a user cannot bind as an
/// identifier: the spellings of `KEYWORD_TOKENS`.
///
/// Boolean literals (`true`, `false`) are intentionally split out into
/// `KEYWORD_LITERALS` because the lexer emits them as `Token::Bool(_)`
/// rather than a keyword-shaped token — semantically they are literals,
/// even though they are reserved-word-shaped.
///
/// Consumers (LSP completion, LSP rename, etc.) MUST source their
/// keyword lists from these constants instead of hand-rolling parallel
/// arrays. A parity-lock test in
/// `tests/meta/lexer_keyword_parity_tests.rs` asserts this set matches the
/// `match name.as_str()` arms in `scan_ident_or_keyword` and that no
/// LSP module re-introduces a hand-rolled keyword list.
pub const KEYWORDS: &[&str] = &{
    let mut words = [""; KEYWORD_TOKENS.len()];
    let mut i = 0;
    while i < words.len() {
        words[i] = match KEYWORD_TOKENS[i].spelling() {
            Some(word) => word,
            None => panic!("a keyword token has a spelling"),
        };
        i += 1;
    }
    words
};

/// Reserved-word-shaped boolean literals. Lexed as `Token::Bool(_)`,
/// not as keyword tokens, but still un-bindable as identifiers — so
/// surfaces that gate "is this a keyword" must consult both
/// `KEYWORDS` and `KEYWORD_LITERALS` (see `src/lsp/rename.rs`).
pub const KEYWORD_LITERALS: &[&str] = &["true", "false"];

/// What the label at an interpolation's `{` says, on an error raised in
/// the interpolation's code (`Lexer::in_interpolation`).
const LITERAL_BRACE_LABEL: &str = "this `{` opens an interpolation: write `\\{` for a literal brace, \
     or use a raw string `\"\"\"...\"\"\"`";

/// The help of an interpolation that the text ends in.
pub(crate) const LITERAL_BRACE_HELP: &str =
    "write `\\{` for a literal brace, or use a raw string `\"\"\"...\"\"\"`";

pub struct Lexer {
    file: FileId,
    /// Room for this many tokens is made at the start (see `expecting`).
    expected: usize,
    source: Vec<char>,
    pos: usize,
    byte_offset: usize,
    /// Stack of brace depths at which string interpolations began, each
    /// with the string's opening quote and the interpolation's `{`.
    /// When we encounter `}` and brace_depth matches the top of this stack,
    /// we resume scanning a string instead of emitting RBrace.
    interp_stack: Vec<(usize, Span, Span)>,
    /// The `{` of every interpolation read, with its string's opening
    /// quote (byte offsets), for the note of a string not closed.
    interpolations: Vec<(u32, u32)>,
    /// The opening and the closing quote of each string closed (byte
    /// offsets), in the order they close, for the label of a string not
    /// closed.
    closed_strings: Vec<(u32, u32)>,
    brace_depth: usize,
    /// Every comment read so far, in source order.
    comments: Vec<Comment>,
    /// Line breaks since the previous token or comment, saturating at 2.
    gap_newlines: u8,
    /// The first comment in `comments` that no token has taken yet.
    gap_comments: u32,
    /// The first `MAX_SYNTAX_ERRORS` errors, in source order.
    errors: Vec<Diagnostic>,
    /// The errors behind them: counted, not kept.
    more_errors: usize,
    /// Whether the text ends inside an unclosed string or comment.
    cut_short: bool,
    /// Whether a backslash stands outside every string.
    quotes_off: bool,
    /// The mistakes that are one error when they are made again: what
    /// was written (for the note), the index in `errors` of its first
    /// error, and the places it is written again.
    repeats: std::collections::HashMap<String, (usize, usize)>,
    /// See `Lexed::semicolons`.
    semicolons: Vec<u32>,
}

impl Lexer {
    /// A lexer for `source`, the text of the file `file`.
    pub fn new(file: FileId, source: &str) -> Self {
        let mut lexer = Self {
            file,
            expected: 0,
            source: source.chars().collect(),
            pos: 0,
            byte_offset: 0,
            interp_stack: Vec::new(),
            interpolations: Vec::new(),
            closed_strings: Vec::new(),
            brace_depth: 0,
            comments: Vec::new(),
            gap_newlines: 0,
            gap_comments: 0,
            errors: Vec::new(),
            more_errors: 0,
            cut_short: false,
            quotes_off: false,
            repeats: std::collections::HashMap::new(),
            semicolons: Vec::new(),
        };
        // Skip a single leading UTF-8 BOM (U+FEFF) — Windows tools
        // (Notepad, PowerShell `>` redirects) prepend one by default,
        // and rustc likewise accepts it. We *skip* rather than strip so
        // byte offsets stay relative to the original source string; the
        // BOM counts as the first column of line 1, just like any other
        // skipped character. A BOM anywhere else
        // in the file is still an error (reported by name, since the
        // character itself is zero-width and invisible).
        if lexer.peek() == Some('\u{FEFF}') {
            lexer.advance_char();
        }
        lexer
    }

    /// The tokens of the whole text. An error does not end it: the text
    /// that is no token becomes a `Token::Error`, the error is recorded
    /// (`Lexed::errors`), and the lexer goes on behind it. With the
    /// first error that is not kept (`Lexed::more_errors`) the tokens
    /// end: the lexer goes on only to count, and the rest of the text,
    /// from the token of that error (or from its `{-`, when it is the
    /// error of a comment that is not closed), is one `Token::Error`.
    /// About how many tokens the text has, where the caller knows (the
    /// formatter's result has those of the text it formatted): room for
    /// them is made at once, and a large text's tokens are not copied
    /// each time they outgrow it.
    pub(crate) fn expecting(mut self, tokens: usize) -> Self {
        self.expected = tokens;
        self
    }

    pub fn tokenize(&mut self) -> Lexed {
        let mut tokens: Vec<Tok> = Vec::with_capacity(self.expected);
        // Whether the tokens have ended: the last of them is the token
        // of the rest, which ends where the text ends.
        let mut cut = false;
        loop {
            let (kind, start) = self.next_token();
            let is_eof = kind == Token::Eof;
            if cut {
                // Counting: nothing of the rest is kept.
                self.comments.truncate(self.gap_comments as usize);
                if !is_eof {
                    continue;
                }
                if let Some(rest) = tokens.last_mut() {
                    rest.span = self.since(rest.span);
                }
                self.gap_newlines = 0;
            } else if self.more_errors > 0 {
                // The token of the first error that is not kept (every
                // error is raised in a token: see `next_token` for a
                // comment that is not closed). The rest starts with it
                // and carries the comments in front of it.
                self.push_token(&mut tokens, Token::Error, start);
                cut = true;
                continue;
            }
            self.push_token(&mut tokens, kind, start);
            if is_eof {
                break;
            }
        }
        for (written, (index, more)) in std::mem::take(&mut self.repeats) {
            if more > 0 {
                let places = if more == 1 { "place" } else { "places" };
                self.errors[index]
                    .notes
                    .push(format!("{written} is written in {more} more {places}"));
            }
        }
        Lexed {
            tokens,
            comments: std::mem::take(&mut self.comments),
            errors: std::mem::take(&mut self.errors),
            more_errors: self.more_errors,
            cut_short: self.cut_short,
            quotes_off: self.quotes_off,
            semicolons: std::mem::take(&mut self.semicolons),
        }
    }

    /// Add the token `kind`, which starts at `start` and ends where the
    /// lexer stands (every scan stops right after its token), with the
    /// trivia in front of it.
    fn push_token(&mut self, tokens: &mut Vec<Tok>, kind: Token, start: Span) {
        let end = self.comments.len() as u32;
        let comments = self.gap_comments..end;
        self.gap_comments = end;
        tokens.push(Tok {
            kind,
            span: self.since(start),
            newlines_before: std::mem::take(&mut self.gap_newlines),
            comments,
        });
    }

    /// Record the error that `error` makes, if it is among the first
    /// `MAX_SYNTAX_ERRORS`; count it otherwise.
    fn error(&mut self, error: impl FnOnce() -> Diagnostic) {
        if self.errors.len() < MAX_SYNTAX_ERRORS {
            let error = self.in_interpolation(error());
            self.errors.push(error);
        } else {
            self.more_errors += 1;
        }
    }

    /// `error`, raised in the code of an interpolation, with a label at
    /// the `{` that opened it (the innermost one): a `{` meant as a
    /// literal brace makes the code behind it an interpolation's, and
    /// the error raised there is far from the mistake. An error at that
    /// `{` itself has no label.
    ///
    /// An error on a later line than that `{`, behind a string of the
    /// interpolation's code that runs over the end of its line, is told
    /// at the `{`, with the line the interpolation runs on to: the quotes
    /// behind that `{` are read inside out, so the error there is of code
    /// that most likely is no code (a comment, text). It is the error of
    /// an interpolation not closed then, with its code. An interpolation
    /// written over lines on purpose keeps its errors at their places.
    fn in_interpolation(&self, mut error: Diagnostic) -> Diagnostic {
        let Some(&(_, _, brace)) = self.interp_stack.last() else {
            return error;
        };
        if error.span == brace {
            return error;
        }
        let line = |at: u32| self.line_col(at as usize).0;
        let brace_line = line(brace.start);
        let error_line = line(error.span.start);
        let inside_out = || {
            self.closed_strings.iter().any(|&(open, close)| {
                open > brace.start && close <= error.span.start && line(open) < line(close)
            })
        };
        if error_line <= brace_line || !inside_out() {
            return error.with_label(brace, LITERAL_BRACE_LABEL);
        }
        error.code = Code::UnterminatedString;
        let message = std::mem::replace(
            &mut error.message,
            format!(
                "this `{{` opens an interpolation that runs on to line {error_line}: write \
                 `\\{{` for a literal brace, or use a raw string `\"\"\"...\"\"\"`"
            ),
        );
        let at = std::mem::replace(&mut error.span, brace);
        // (What the error's help and quick fixes say is of the text
        // there, read as code.)
        error.help.clear();
        error.fixes.clear();
        error.labels.insert(0, (at, message));
        error
    }

    /// Record the error of a mistake that is one error however often it
    /// is made: `written` names what was written. The first time it is
    /// the error that `error` makes; again, it is counted for that
    /// error's note. (A mistake whose first error was not kept counts
    /// as an error each time.)
    fn repeatable_error(&mut self, written: String, error: impl FnOnce() -> Diagnostic) {
        if let Some((_, more)) = self.repeats.get_mut(&written) {
            *more += 1;
        } else if self.errors.len() < MAX_SYNTAX_ERRORS {
            self.repeats.insert(written, (self.errors.len(), 0));
            let error = self.in_interpolation(error());
            self.errors.push(error);
        } else {
            self.more_errors += 1;
        }
    }

    /// Record the comment that starts at `start` and ends at the current
    /// position.
    fn record_comment(&mut self, kind: CommentKind, start: Span) {
        self.comments.push(Comment {
            kind,
            span: self.since(start),
            newlines_before: std::mem::take(&mut self.gap_newlines),
        });
    }

    /// The span from the start of `start` to the current position: a
    /// token the lexer has just read.
    fn since(&self, start: Span) -> Span {
        Span {
            end: self.byte_offset as u32,
            ..start
        }
    }

    /// The empty span at the current position.
    fn span(&self) -> Span {
        Span::point(self.file, self.byte_offset as u32)
    }

    fn peek(&self) -> Option<char> {
        self.source.get(self.pos).copied()
    }

    fn peek_ahead(&self, offset: usize) -> Option<char> {
        self.source.get(self.pos + offset).copied()
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.source.get(self.pos).copied()?;
        self.pos += 1;
        self.byte_offset += ch.len_utf8();
        Some(ch)
    }

    fn skip_whitespace(&mut self) {
        while let Some(ch) = self.peek() {
            match ch {
                ' ' | '\t' | '\r' => {
                    self.advance_char();
                }
                '\n' => {
                    self.gap_newlines = (self.gap_newlines + 1).min(2);
                    self.advance_char();
                }
                _ => break,
            }
        }
    }

    fn skip_line_comment(&mut self) {
        while let Some(ch) = self.peek() {
            if ch == '\n' {
                break;
            }
            self.refuse_direction_control(false);
            self.advance_char();
        }
    }

    /// In a string or a comment, where any character may stand: the
    /// character at the current position, if it is a raw text-direction
    /// control, is an error. Such a character can make the text show
    /// otherwise than the compiler reads it ("Trojan Source"); written
    /// as an escape in a string it shows as what it is. (Between tokens
    /// it is an invisible character, refused as one.) `in_string`: the
    /// help offers the escape; a comment has none.
    fn refuse_direction_control(&mut self, in_string: bool) {
        let Some(c) = self.peek().filter(|c| is_direction_control(*c)) else {
            return;
        };
        let start = self.span();
        let at = Span {
            end: start.end + c.len_utf8() as u32,
            ..start
        };
        let code = c as u32;
        self.error(|| {
            Diagnostic::error(
                Code::UnexpectedChar,
                at,
                format!(
                    "a raw text-direction control character, U+{code:04X}: it can make the \
                     text show otherwise than it reads"
                ),
            )
            .with_help(match in_string {
                true => format!("write `\\u{{{code:X}}}` in a string"),
                false => "leave it out of the comment".to_string(),
            })
        });
    }

    /// Skip to the end of the block comment whose `{-` was just read, at
    /// `start`, and say whether it is closed. One that is not is an error
    /// at its `{-` and runs to the end of the text. A `{-` right before
    /// a `>`, a digit or a name was meant as a `{` and a `-` (`{-> 42}`,
    /// `{-x}`): the help says so.
    fn skip_block_comment(&mut self, start: Span) -> bool {
        // We've already consumed `{-`
        let mut depth = 1;
        let meant_brace = self
            .peek()
            .is_some_and(|c| c == '>' || c.is_ascii_alphanumeric() || c == '_');
        let start = Span {
            end: start.start + 2,
            ..start
        };
        while depth > 0 {
            self.refuse_direction_control(false);
            match self.advance_char() {
                Some('{') if self.peek() == Some('-') => {
                    self.advance_char();
                    depth += 1;
                }
                Some('-') if self.peek() == Some('}') => {
                    self.advance_char();
                    depth -= 1;
                }
                Some(_) => {}
                None => {
                    self.cut_short = true;
                    self.error(|| {
                        let d = Diagnostic::error(
                            Code::UnterminatedComment,
                            start,
                            "unterminated block comment",
                        );
                        match meant_brace {
                            true => d.with_help(
                                "`{-` starts a block comment, closed by `-}`: for a `{` and a \
                                 `-`, write `{ -`",
                            ),
                            false => d.with_help("a block comment is closed by `-}`"),
                        }
                    });
                    return false;
                }
            }
        }
        true
    }

    /// The string, or the rest of one behind an interpolation
    /// (`is_continuation`), that starts at `start`; `opened` is where its
    /// opening quote is.
    fn scan_string(&mut self, start: Span, opened: Span, is_continuation: bool) -> Scanned {
        let mut text = String::new();

        loop {
            match self.peek() {
                None => {
                    // The text ends in the code of an interpolation: the
                    // error is the `{` that opened it, most likely one
                    // meant as a literal brace.
                    if let Some(&(_, _, brace)) = self.interp_stack.last() {
                        self.cut_short = true;
                        self.error(|| {
                            Diagnostic::error(
                                Code::UnterminatedString,
                                brace,
                                "unterminated string interpolation",
                            )
                            .with_help(LITERAL_BRACE_HELP)
                        });
                        return (Token::Error, start);
                    }
                    // A string not closed is reported at its opening
                    // quote; the rest behind an interpolation runs on
                    // from the interpolation's `}`.
                    self.cut_short = true;
                    // The first interpolation that starts on a later line
                    // than the quote most likely is a `{` of the code the
                    // string ran into: the note names it.
                    let quote_line = self.line_col(opened.start as usize).0;
                    let note = self
                        .interpolations
                        .iter()
                        .filter(|(quote, _)| *quote == opened.start)
                        .map(|(_, brace)| self.line_col(*brace as usize))
                        .find(|(line, _)| *line != quote_line)
                        .map(|(line, col)| {
                            format!(
                                "the string goes on behind the `{{` at {line}:{col}, which \
                                 starts an interpolation: write `\\{{` for a literal brace"
                            )
                        });
                    // The string closed just before, when it runs over
                    // the end of its line and closes on the line where
                    // this one opens, may lack its closing quote: this
                    // one's opening quote is that one's. Each string
                    // before it that does the same, closing on the line
                    // where the next opens, is a link of one chain of
                    // quotes read inside out: the first link is named.
                    let line = |at: u32| self.line_col(at as usize).0;
                    let (mut at, mut opens_on, mut missing) = (
                        (self.closed_strings).partition_point(|&(_, close)| close < opened.start),
                        quote_line,
                        None,
                    );
                    while let Some(link) = at.checked_sub(1) {
                        let (open, close) = self.closed_strings[link];
                        if line(open) >= line(close) || line(close) != opens_on {
                            break;
                        }
                        (at, opens_on) = (link, line(open));
                        missing = Some(Span {
                            start: open,
                            end: open + 1,
                            ..opened
                        });
                    }
                    self.error(|| {
                        let d = Diagnostic::error(
                            Code::UnterminatedString,
                            opened,
                            "unterminated string",
                        );
                        let d = match missing {
                            Some(quote) => d.with_label(
                                quote,
                                "this string runs over the end of its line: if it is not meant \
                                 to, its closing quote is missing",
                            ),
                            None => d,
                        };
                        match note {
                            Some(note) => d.with_note(note),
                            None => d,
                        }
                    });
                    return (Token::Error, start);
                }
                Some('\\') => {
                    // Capture the backslash's position BEFORE consuming
                    // it: the unknown-escape diagnostic below must anchor
                    // its caret on `\`, not two columns past the sequence
                    // (rustc anchors bad escapes the same way).
                    let esc_span = self.span();
                    self.advance_char();
                    match self.advance_char() {
                        Some('n') => text.push('\n'),
                        Some('r') => text.push('\r'),
                        Some('t') => text.push('\t'),
                        Some('0') => text.push('\0'),
                        Some('u') => {
                            if let Some(c) = self.unicode_escape(esc_span) {
                                text.push(c);
                            }
                        }
                        Some('\\') => text.push('\\'),
                        Some('"') => text.push('"'),
                        Some('{') => text.push('{'),
                        Some('}') => text.push('}'),
                        // A line end, which a string may hold as it is.
                        // (An unknown escape is an error of the string,
                        // which goes on behind it.)
                        Some(c) if c == '\n' || c == '\r' && self.peek() == Some('\n') => {
                            self.error(|| {
                                Diagnostic::error(
                                    Code::InvalidEscape,
                                    esc_span,
                                    "a `\\` at the end of a line does not join it to the next",
                                )
                                .with_help(
                                    "leave out the `\\`: a string may run over lines, and holds \
                                     the line ends",
                                )
                            });
                        }
                        // Another control character (a tab, U+0001, …)
                        // garbles the line or shows nothing: it is named by
                        // its escape. A printable one (`\q`) stands as it
                        // is.
                        Some(c) if c.is_control() => self.error(|| {
                            Diagnostic::error(
                                Code::InvalidEscape,
                                esc_span,
                                format!(
                                    "a `\\` in front of the character `{}` is no escape",
                                    c.escape_default()
                                ),
                            )
                        }),
                        Some(c) => self.error(|| {
                            Diagnostic::error(
                                Code::InvalidEscape,
                                esc_span,
                                format!("unknown escape sequence: \\{c}"),
                            )
                        }),
                        None => return self.unterminated(start, "unterminated escape sequence"),
                    }
                }
                Some('{') => {
                    let brace = self.span();
                    self.interpolations.push((opened.start, brace.start));
                    self.advance_char(); // consume `{`
                    self.interp_stack
                        .push((self.brace_depth, opened, self.since(brace)));
                    self.brace_depth += 1; // track interpolation brace
                    let tok = if is_continuation {
                        Token::StringMiddle(text)
                    } else {
                        Token::StringStart(text)
                    };
                    return (tok, start);
                }
                Some('"') => {
                    (self.closed_strings).push((opened.start, self.byte_offset as u32));
                    self.advance_char(); // consume closing `"`
                    let tok = if is_continuation {
                        Token::StringEnd(text)
                    } else {
                        Token::StringLit(text)
                    };
                    return (tok, start);
                }
                // A carriage return before a line feed is part of the
                // line end: a file with CRLF line ends gives the string
                // it gives with LF.
                Some('\r') if self.peek_ahead(1) == Some('\n') => {
                    self.advance_char();
                }
                Some(ch) => {
                    self.refuse_direction_control(true);
                    self.advance_char();
                    text.push(ch);
                }
            }
        }
    }

    /// The character of the `\u{...}` escape whose `\u` was just read;
    /// `esc` is where its backslash is. The braces hold 1 to 6 hex
    /// digits, the code of a Unicode scalar value. A wrong escape is an
    /// error of the string, which goes on behind it.
    fn unicode_escape(&mut self, esc: Span) -> Option<char> {
        if self.peek() != Some('{') {
            let at = self.since(esc);
            self.error(|| {
                Diagnostic::error(
                    Code::InvalidEscape,
                    at,
                    "\\u takes its code point in braces, e.g. \\u{1F600}",
                )
            });
            return None;
        }
        self.advance_char();
        let mut digits = String::new();
        while let Some(c) = self.peek().filter(char::is_ascii_hexdigit) {
            digits.push(c);
            self.advance_char();
        }
        if digits.is_empty() || digits.len() > 6 || self.peek() != Some('}') {
            let at = self.since(esc);
            // 1 to 6 digits and then nothing that could be more of the
            // code: the brace is missing.
            let missing_brace =
                (1..=6).contains(&digits.len()) && !self.peek().is_some_and(char::is_alphanumeric);
            let message = match missing_brace {
                true => "\\u{...} is missing its closing }",
                false => "\\u{...} takes 1 to 6 hex digits",
            };
            self.error(|| Diagnostic::error(Code::InvalidEscape, at, message));
            return None;
        }
        self.advance_char();
        let code = u32::from_str_radix(&digits, 16).ok()?;
        let c = char::from_u32(code);
        if c.is_none() {
            let at = self.since(esc);
            let message = match code {
                0xD800..=0xDFFF => {
                    format!("\\u{{{digits}}} is a surrogate, not a Unicode scalar value")
                }
                _ => format!("\\u{{{digits}}} is past U+10FFFF, the largest Unicode scalar value"),
            };
            self.error(|| Diagnostic::error(Code::InvalidEscape, at, message));
        }
        c
    }

    fn scan_triple_string(&mut self, start: Span) -> Scanned {
        // We've already consumed the opening `"""`.
        // Read raw content until closing `"""`.
        // No escape processing, no interpolation.
        let mut raw = String::new();

        loop {
            match self.peek() {
                None => return self.unterminated(start, "unterminated triple-quoted string"),
                Some('"') if self.peek_ahead(1) == Some('"') && self.peek_ahead(2) == Some('"') => {
                    // A run of three or more quotes ends the string: its
                    // last three close it, the ones before are text
                    // (`"""v = "s""""` is `v = "s"`).
                    while self.peek_ahead(3) == Some('"') {
                        self.advance_char();
                        raw.push('"');
                    }
                    self.advance_char();
                    self.advance_char();
                    self.advance_char();
                    break;
                }
                Some(ch) => {
                    self.refuse_direction_control(true);
                    self.advance_char();
                    raw.push(ch);
                }
            }
        }

        // Apply indentation stripping.
        let result = Self::strip_triple_string_indentation(&raw);
        (Token::StringLit(result), start)
    }

    /// Strip indentation from a triple-quoted string based on the closing `"""`
    /// position. The algorithm:
    /// 1. Split the raw content into lines
    /// 2. The last line (before closing `"""`) determines the indentation prefix
    /// 3. Strip that prefix from each content line
    /// 4. Remove the first line if it is blank (after opening `"""`)
    /// 5. Remove the last line if it is blank (before closing `"""`)
    ///
    /// A line ends at a line feed, and a carriage return in front of it
    /// is part of the line end: a file with CRLF line ends gives the
    /// string it gives with LF.
    fn strip_triple_string_indentation(raw: &str) -> String {
        let lines: Vec<&str> = raw
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect();

        if lines.is_empty() {
            return String::new();
        }

        // Determine indentation from the last line (before closing """)
        let last_line = lines[lines.len() - 1];
        let indent = if last_line.chars().all(|c| c == ' ' || c == '\t') {
            last_line.len()
        } else {
            0
        };

        let mut result_lines: Vec<&str> = Vec::new();
        for line in &lines {
            let bytes = line.as_bytes();
            // `indent` is a byte count derived from a last_line that is
            // entirely ASCII whitespace, so any matching whitespace
            // prefix on another line is also ASCII and byte-equals
            // char-indexed length. Check the prefix at the byte level —
            // safe even when subsequent content contains multi-byte
            // characters, because we never split inside one. Falling
            // through to `push(line)` preserves a line whose leading
            // bytes aren't all ASCII whitespace (e.g. a line starting
            // with a box-drawing character), which previously panicked
            // on a mid-char `split_at(indent)`.
            if bytes.len() >= indent && bytes[..indent].iter().all(|&b| b == b' ' || b == b'\t') {
                result_lines.push(&line[indent..]);
            } else if bytes.iter().all(|&b| b == b' ' || b == b'\t') {
                // Line is shorter than indent (or equal) and contains
                // only ASCII whitespace — treat as blank.
                result_lines.push("");
            } else {
                result_lines.push(line);
            }
        }

        // Remove first line if blank (right after opening """)
        if !result_lines.is_empty() && result_lines[0].is_empty() {
            result_lines.remove(0);
        }

        // Remove last line if blank (right before closing """)
        if !result_lines.is_empty() && result_lines[result_lines.len() - 1].is_empty() {
            result_lines.pop();
        }

        result_lines.join("\n")
    }

    /// The error `message` for the number read from `start` to here.
    fn invalid_number(&mut self, start: Span, message: &str) -> Scanned {
        let span = self.since(start);
        self.error(|| Diagnostic::error(Code::InvalidNumber, span, message));
        (Token::Error, start)
    }

    /// The error `message` for the string that starts at `start` and is
    /// not closed where the text ends.
    /// The 1-based line and column (in characters) of the byte `at`.
    fn line_col(&self, at: usize) -> (usize, usize) {
        let (mut line, mut col, mut byte) = (1, 1, 0);
        for &ch in &self.source {
            if byte >= at {
                break;
            }
            byte += ch.len_utf8();
            if ch == '\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
        }
        (line, col)
    }

    fn unterminated(&mut self, start: Span, message: impl Into<String>) -> Scanned {
        self.cut_short = true;
        self.error(|| Diagnostic::error(Code::UnterminatedString, start, message));
        (Token::Error, start)
    }

    /// A number literal. It is read as far as a number of any spelling
    /// goes; one that is not in the one spelling of a number (see
    /// `number_spelling`) is an error that names the spelling.
    fn scan_number(&mut self, first: char, start: Span) -> Scanned {
        let scanned = self.scan_number_value(first, start);
        if scanned.0 == Token::Error {
            return scanned;
        }
        // (A number is ASCII: as many characters as bytes.)
        let len = self.byte_offset - start.start as usize;
        let raw: String = self.source[self.pos - len..self.pos].iter().collect();
        match number_spelling(&raw) {
            Some(message) => self.invalid_number(start, &message),
            None => scanned,
        }
    }

    fn scan_number_value(&mut self, first: char, start: Span) -> Scanned {
        // Handle hex (0x) and binary (0b) prefixes
        if first == '0'
            && let Some(prefix) = self.peek()
        {
            if prefix == 'x' || prefix == 'X' {
                self.advance_char(); // consume 'x'
                return self.scan_radix_int(start, 16, "0x", "hex");
            }
            if prefix == 'b' || prefix == 'B' {
                self.advance_char(); // consume 'b'
                return self.scan_radix_int(start, 2, "0b", "binary");
            }
        }

        let mut num = String::from(first);
        self.digit_run(&mut num, 10);

        let mut is_float = false;

        // Check for float: `.` followed by a digit (not `..` for range)
        if self.peek() == Some('.') && self.peek_ahead(1).is_some_and(|c| c.is_ascii_digit()) {
            is_float = true;
            self.advance_char(); // consume `.`
            num.push('.');
            self.digit_run(&mut num, 10);
        }

        // Check for scientific notation: e/E followed by optional +/- and digits
        // Scientific notation always produces a Float
        if let Some(e) = self.peek()
            && (e == 'e' || e == 'E')
        {
            is_float = true;
            self.advance_char(); // consume 'e'
            num.push('e');
            // Optional sign
            if let Some(sign) = self.peek()
                && (sign == '+' || sign == '-')
            {
                self.advance_char();
                num.push(sign);
            }
            // Must have at least one digit after e
            if !self.peek().is_some_and(|c| c.is_ascii_digit()) {
                return self.invalid_number(start, "expected digit after exponent");
            }
            self.digit_run(&mut num, 10);
        }

        if is_float {
            let Ok(val) = num.parse::<f64>() else {
                return self.invalid_number(start, "number literal too large");
            };
            if !val.is_finite() {
                return self.invalid_number(start, "number literal out of range (not finite)");
            }
            let mantissa = num.split('e').next().unwrap_or_default();
            if val == 0.0 && mantissa.contains(|c| matches!(c, '1'..='9')) {
                return self.invalid_number(
                    start,
                    "number literal out of range (nearer to 0 than any other Float: write `0.0`)",
                );
            }
            (Token::Float(val), start)
        } else {
            match int_magnitude(&num, 10) {
                Some(val) => (Token::Int(val), start),
                None => self.invalid_number(start, "number literal too large"),
            }
        }
    }

    /// Reads the digits of base `radix` that come next, and the `_`s
    /// among them, onto `num` (without the `_`s).
    fn digit_run(&mut self, num: &mut String, radix: u32) {
        while let Some(ch) = self.peek().filter(|ch| ch.is_digit(radix) || *ch == '_') {
            self.advance_char();
            if ch != '_' {
                num.push(ch);
            }
        }
    }

    /// An integer of base `radix` behind its `prefix` (`0x` or `0b`);
    /// `name` names its digits.
    fn scan_radix_int(&mut self, start: Span, radix: u32, prefix: &str, name: &str) -> Scanned {
        let mut digits = String::new();
        self.digit_run(&mut digits, radix);
        if digits.is_empty() {
            return self.invalid_number(start, &format!("expected {name} digit after {prefix}"));
        }
        // `0b12`: no number, and not the number `0b1` in front of a `2`.
        if self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.digit_run(&mut digits, 10);
            return self.invalid_number(start, "the digits of a binary number are `0` and `1`");
        }
        match int_magnitude(&digits, radix) {
            Some(val) => (Token::Int(val), start),
            None => self.invalid_number(start, &format!("{name} literal too large")),
        }
    }

    fn scan_ident_or_keyword(&mut self, first: char, start: Span) -> Scanned {
        let mut name = String::new();
        name.push(first);

        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                self.advance_char();
                name.push(ch);
            } else {
                break;
            }
        }

        let tok = match name.as_str() {
            "true" => Token::Bool(true),
            "false" => Token::Bool(false),
            _ => match KEYWORDS.iter().position(|word| *word == name) {
                Some(i) => KEYWORD_TOKENS[i].clone(),
                None => Token::Ident(intern::intern(&name)),
            },
        };
        (tok, start)
    }

    fn next_token(&mut self) -> Scanned {
        // Skip whitespace, counting the line breaks.
        self.skip_whitespace();

        // Skip comments (may require multiple passes if comment is followed by whitespace/comment)
        loop {
            match (self.peek(), self.peek_ahead(1)) {
                (Some('-'), Some('-')) => {
                    let comment_span = self.span();
                    self.skip_line_comment();
                    self.record_comment(CommentKind::Line, comment_span);
                    self.skip_whitespace();
                    continue;
                }
                (Some('{'), Some('-')) => {
                    let comment_span = self.span();
                    self.advance_char();
                    self.advance_char();
                    let closed = self.skip_block_comment(comment_span);
                    // One that is not closed, with an error that is not
                    // kept, is no comment: it is text that is no token,
                    // with which the tokens end (see `tokenize`).
                    if !closed && self.more_errors > 0 {
                        return (Token::Error, comment_span);
                    }
                    self.record_comment(CommentKind::Block, comment_span);
                    self.skip_whitespace();
                    continue;
                }
                // A semicolon, and those directly behind it. One that is
                // written again is the same mistake. It stands where a
                // line break was meant, and is read as one: what follows
                // is still read and checked.
                (Some(';'), _) => {
                    let start = self.span();
                    self.semicolons.push(start.start);
                    self.advance_char();
                    let span = self.since(start);
                    while self.peek() == Some(';') {
                        self.advance_char();
                    }
                    self.repeatable_error("a semicolon".to_string(), || {
                        Diagnostic::error(
                            Code::UnexpectedChar,
                            span,
                            "semicolons are not used in silt — use a newline to separate statements",
                        )
                    });
                    self.gap_newlines = (self.gap_newlines + 1).min(2);
                    self.skip_whitespace();
                    continue;
                }
                _ => break,
            }
        }

        let start = self.span();

        // Check if we're at EOF
        let Some(ch) = self.advance_char() else {
            return (Token::Eof, start);
        };

        match ch {
            // String (triple-quoted or regular)
            '"' => {
                if self.peek() == Some('"') && self.peek_ahead(1) == Some('"') {
                    self.advance_char(); // consume second "
                    self.advance_char(); // consume third "
                    self.scan_triple_string(start)
                } else {
                    self.scan_string(start, start, false)
                }
            }

            // Numbers
            '0'..='9' => self.scan_number(ch, start),

            // Identifiers and keywords
            'a'..='z' | 'A'..='Z' | '_' => self.scan_ident_or_keyword(ch, start),

            // Operators and punctuation
            '+' => (Token::Plus, start),
            '*' => (Token::Star, start),
            '%' => (Token::Percent, start),
            '?' => (Token::Question, start),
            '^' => (Token::Caret, start),
            ',' => (Token::Comma, start),
            ':' => (Token::Colon, start),
            '(' => (Token::LParen, start),
            ')' => (Token::RParen, start),
            '[' => (Token::LBracket, start),
            ']' => (Token::RBracket, start),

            '#' if self.peek() == Some('{') => {
                self.advance_char();
                self.brace_depth += 1;
                (Token::HashBrace, start)
            }

            '#' if self.peek() == Some('[') => {
                self.advance_char();
                (Token::HashBracket, start)
            }

            '{' => {
                self.brace_depth += 1;
                (Token::LBrace, start)
            }

            '}' => {
                // Check if this closes a string interpolation
                if let Some(&(interp_depth, opened, _)) = self.interp_stack.last()
                    && self.brace_depth == interp_depth + 1
                {
                    self.interp_stack.pop();
                    self.brace_depth -= 1;
                    // Resume scanning the string
                    let cont_start = self.span();
                    return self.scan_string(cont_start, opened, true);
                }
                self.brace_depth = self.brace_depth.saturating_sub(1);
                (Token::RBrace, start)
            }

            '-' => {
                if self.peek() == Some('>') {
                    self.advance_char();
                    (Token::Arrow, start)
                } else {
                    (Token::Minus, start)
                }
            }

            '/' => (Token::Slash, start),

            '.' => {
                if self.peek() == Some('.') {
                    self.advance_char();
                    (Token::DotDot, start)
                } else {
                    (Token::Dot, start)
                }
            }

            '=' => {
                if self.peek() == Some('=') {
                    self.advance_char();
                    (Token::EqEq, start)
                } else {
                    (Token::Eq, start)
                }
            }

            '!' => {
                if self.peek() == Some('=') {
                    self.advance_char();
                    (Token::NotEq, start)
                } else {
                    (Token::Not, start)
                }
            }

            '<' => {
                if self.peek() == Some('=') {
                    self.advance_char();
                    (Token::LtEq, start)
                } else {
                    (Token::Lt, start)
                }
            }

            '>' => {
                if self.peek() == Some('=') {
                    self.advance_char();
                    (Token::GtEq, start)
                } else {
                    (Token::Gt, start)
                }
            }

            '|' => {
                if self.peek() == Some('>') {
                    self.advance_char();
                    (Token::Pipe, start)
                } else if self.peek() == Some('|') {
                    self.advance_char();
                    (Token::OrOr, start)
                } else {
                    (Token::Bar, start)
                }
            }

            '&' => {
                if self.peek() == Some('&') {
                    self.advance_char();
                    (Token::AndAnd, start)
                } else {
                    // `&x`, `&mut x`: a `&` with no value in front of it.
                    let before = self.source[..self.pos - 1]
                        .iter()
                        .rev()
                        .find(|c| !matches!(c, ' ' | '\t'));
                    let behind_a_value = before.is_some_and(|c| {
                        c.is_alphanumeric() || matches!(c, '_' | ')' | ']' | '}' | '"' | '?')
                    });
                    if !behind_a_value
                        && (self.peek())
                            .is_some_and(|c| c.is_alphabetic() || matches!(c, '_' | '('))
                    {
                        return self.unexpected(start, || {
                            "silt has no references: leave out the `&`".to_string()
                        });
                    }
                    let before = self.errors.len();
                    let error = self.unexpected(start, || {
                        "unexpected character '&', did you mean '&&'?".to_string()
                    });
                    if self.errors.len() > before
                        && let Some(d) = self.errors.last_mut()
                    {
                        d.help.push(
                            "the bits of both of two Ints are `int.bit_and(a, b)`".to_string(),
                        );
                    }
                    error
                }
            }

            // A letter or digit outside ASCII, at the start of a name or
            // inside one (`café` ends at the `f`). The letters and digits
            // that follow it are of the same word: one error, and the
            // same word written again is the same mistake. (A filler that
            // counts as a letter shows nothing: it is named below.)
            _ if ch.is_alphanumeric() && !crate::text::invisible(ch, true) => {
                let span = self.since(start);
                let word = |c: char| c.is_alphanumeric() || c == '_';
                // The ASCII part of the word, which is the name token in
                // front: read back once, for this one error of the word.
                let mut begin = self.pos - 1;
                while begin > 0 && word(self.source[begin - 1]) {
                    begin -= 1;
                }
                while self.peek().is_some_and(word) {
                    self.advance_char();
                }
                let written: String = self.source[begin..self.pos].iter().collect();
                self.repeatable_error(format!("'{written}'"), || {
                    Diagnostic::error(
                        Code::UnexpectedChar,
                        span,
                        format!(
                            "unexpected character: '{ch}'; a name is made of ASCII letters, digits and '_'"
                        ),
                    )
                });
                (Token::Error, start)
            }
            // A quotation mark that is not silt's: the text up to its
            // partner on the line is the string that was meant (`'a'`,
            // `` `x` ``, one pasted from a word processor), and one
            // error. The partner is looked for from here, once: a mark
            // without one reads to the end of its line, and then no
            // mark of its kind stands behind it on that line to read it
            // again.
            '\'' | '`' | '“' | '”' | '‘' | '’' => {
                // (`'` is shown in backticks: in quotes it would read
                // `'''`.) The same mark again is the same mistake: one
                // error, with a count of the other places.
                let shown = match ch {
                    '\'' => "`'`".to_string(),
                    _ => format!("'{ch}'"),
                };
                let span = self.since(start);
                self.repeatable_error(shown.clone(), || {
                    let d = Diagnostic::error(
                        Code::UnexpectedChar,
                        span,
                        format!("unexpected character: {shown}"),
                    );
                    match ch {
                        '\'' | '`' => d.with_help(
                            "a string is written in double quotes, with `{x}` for a value: \
                             `\"hello {name}\"`",
                        ),
                        _ => d,
                    }
                });
                let error = (Token::Error, start);
                let is_partner = |c: char| match ch {
                    '\'' | '`' => c == ch,
                    _ => matches!(c, '“' | '”' | '‘' | '’'),
                };
                let mut ahead = 0;
                let partner = loop {
                    match self.peek_ahead(ahead) {
                        None | Some('\n') => break None,
                        Some(c) if is_partner(c) => break Some(ahead),
                        Some(_) => ahead += 1,
                    }
                };
                if let Some(partner) = partner {
                    for _ in 0..=partner {
                        self.advance_char();
                    }
                }
                error
            }
            // Any other character is no part of silt: it and the
            // characters like it that stand directly behind it (`@@@`,
            // `@$~`, stray control bytes) are one error, named by the
            // first.
            _ => {
                self.quotes_off |= ch == '\\';
                let before = self.errors.len();
                let error = self.unexpected(start, || match ch {
                    // A BOM after the start of the file (the leading one
                    // is skipped in `Lexer::new`) is invisible and
                    // zero-width, so quoting the raw char would render
                    // an empty-looking error. Name it instead.
                    '\u{FEFF}' => "unexpected character: byte-order mark (U+FEFF); \
                                   a BOM is only permitted at the very start of the file"
                        .to_string(),
                    // Control characters (U+0001–U+001F, U+007F, …) are
                    // invisible, so quoting the raw byte renders an
                    // empty-looking error in any non-`cat -v` sink (log
                    // files, LSP JSON diagnostics, captured test
                    // output): `escape_default` yields `\u{1}`, `\t`,
                    // etc.
                    _ if ch.is_control() => {
                        format!("unexpected character: '{}'", ch.escape_default())
                    }
                    // A space that is not ASCII's, a zero-width
                    // character, a filler: quoted, it would show as
                    // nothing or as a space. Its code point names it.
                    _ if crate::text::invisible(ch, true) => {
                        format!("unexpected character: U+{:04X} (invisible)", ch as u32)
                    }
                    _ => format!("unexpected character: '{ch}'"),
                });
                if ch == '#'
                    && self.errors.len() > before
                    && let Some(d) = self.errors.last_mut()
                {
                    d.help.push("a comment starts with `--`".to_string());
                }
                while self.peek().is_some_and(is_stray) {
                    self.advance_char();
                }
                error
            }
        }
    }

    /// The error that `message` makes for the character read from
    /// `start` to here, which starts text that is no token.
    fn unexpected(&mut self, start: Span, message: impl FnOnce() -> String) -> Scanned {
        let span = self.since(start);
        self.error(|| Diagnostic::error(Code::UnexpectedChar, span, message()));
        (Token::Error, start)
    }
}

/// Whether `c` is a text-direction control: an embedding, an override
/// or their end (U+202A to U+202E), an isolate or its end (U+2066 to
/// U+2069).
fn is_direction_control(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// Whether `c` is no part of silt in any place outside a string or a
/// comment: not white space, not a letter or digit (those have errors of
/// their own), and none of the characters a token starts with or the
/// quotation marks that are read in pairs.
fn is_stray(c: char) -> bool {
    match c {
        ' ' | '\t' | '\r' | '\n' => false,
        '@' | '$' | '~' | '\\' => true,
        _ if c.is_ascii() => c.is_ascii_control(),
        '“' | '”' | '‘' | '’' => false,
        _ => !c.is_alphanumeric(),
    }
}

/// What is wrong with the number literal `raw` as it is written, when it
/// is not in the one spelling of its number: a `_` only between two
/// digits, the prefixes `0x` and `0b` and the exponent `e` in lower
/// case, no `+` in an exponent, no leading zero in a decimal number or
/// in an exponent, and no exponent of zero, which says nothing (`1.0`,
/// not `1e0`). Zeros at the end of a fraction are allowed: `1.50`
/// tells its reader how exact the number is.
/// The message says the first fault and writes the whole literal right;
/// an exponent of zero is the fault it says over any other of that
/// exponent (`1E+00` is `1.0`).
fn number_spelling(raw: &str) -> Option<String> {
    let lower_prefix = raw.starts_with("0X") || raw.starts_with("0B");
    let (prefix, body) = match raw.get(..2) {
        Some(p @ ("0x" | "0X" | "0b" | "0B")) => (p.to_ascii_lowercase(), &raw[2..]),
        _ => (String::new(), raw),
    };
    let decimal = prefix.is_empty();
    let is_digit = |c: char| match prefix.as_str() {
        "0x" => c.is_ascii_hexdigit(),
        "0b" => c == '0' || c == '1',
        _ => c.is_ascii_digit(),
    };
    const UPPER_E: &str = "the exponent of a number is written with a lower-case `e`";
    const PLUS: &str = "an exponent is written without `+`";
    const EXPONENT_ZERO: &str = "an exponent has no leading zero";
    let mut faults: Vec<&str> = Vec::new();
    if lower_prefix {
        faults.push("the prefix of a number is written in lower case");
    }
    // The exponent: `e`, and no `+`.
    let mut text = String::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if decimal && (c == 'e' || c == 'E') {
            if c == 'E' {
                faults.push(UPPER_E);
            }
            text.push('e');
            if chars.peek() == Some(&'+') {
                chars.next();
                faults.push(PLUS);
            }
        } else {
            text.push(c);
        }
    }
    // A `_` stands between two digits: a run of them between two digits
    // is one, any other is dropped.
    let mut fixed = String::new();
    let all: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < all.len() {
        if all[i] != '_' {
            fixed.push(all[i]);
            i += 1;
            continue;
        }
        let run = all[i..].iter().take_while(|c| **c == '_').count();
        let before = i.checked_sub(1).map(|b| all[b]);
        let after = all.get(i + run).copied();
        let between = before.is_some_and(is_digit) && after.is_some_and(is_digit);
        if run > 1 || !between {
            faults.push("a `_` in a number stands between two digits");
        }
        if between {
            fixed.push('_');
        }
        i += run;
    }
    // No leading zero in a decimal number: its whole part is `0` or
    // starts with another digit.
    if decimal {
        let whole_end = fixed.find(['.', 'e']).unwrap_or(fixed.len());
        let whole: String = fixed[..whole_end].to_string();
        let digits = whole.trim_start_matches(['0', '_']);
        if whole.len() > 1 && whole.starts_with('0') {
            faults.push("a number has no leading zero");
            let whole = if digits.is_empty() { "0" } else { digits };
            fixed = format!("{whole}{}", &fixed[whole_end..]);
        }
        // No leading zero in an exponent either: `1e7`, not `1e007`.
        if let Some(e) = fixed.find('e') {
            let (sign, digits) = match fixed[e + 1..].strip_prefix('-') {
                Some(rest) => ("-", rest),
                None => ("", &fixed[e + 1..]),
            };
            let trimmed = digits.trim_start_matches(['0', '_']);
            if trimmed.is_empty() {
                // An exponent of zero (`1e0`, `1e-00`): the number is its
                // part before the `e`, a Float, so with a point
                // (`1.0`, `1.50`). What else was wrong with the exponent
                // goes with it.
                faults.retain(|f| ![UPPER_E, PLUS].contains(f));
                faults.insert(0, "an exponent of zero says nothing");
                let mantissa = &fixed[..e];
                fixed = match mantissa.contains('.') {
                    true => mantissa.to_string(),
                    false => format!("{mantissa}.0"),
                };
            } else if digits.len() > 1 && digits.starts_with('0') {
                faults.push(EXPONENT_ZERO);
                fixed = format!("{}e{sign}{trimmed}", &fixed[..e]);
            }
        }
    }
    let first = faults.first()?;
    Some(format!("{first}: write `{prefix}{fixed}`"))
}

/// The value of an integer literal's digits (underscores removed). The
/// magnitude 2^63 is `i64::MIN` (see `Token::Int`); anything larger is too
/// large.
fn int_magnitude(digits: &str, radix: u32) -> Option<i64> {
    const MIN_MAGNITUDE: u64 = i64::MIN.unsigned_abs();
    match u64::from_str_radix(digits, radix) {
        Ok(MIN_MAGNITUDE) => Some(i64::MIN),
        Ok(n) => i64::try_from(n).ok(),
        Err(_) => None,
    }
}

/// Whether a byte of `bytes` is or may begin a character that
/// [`escape_into`] escapes: an ASCII control, `\`, `"`, `{`, DEL, or
/// any byte of a character past ASCII, which `escape_into` looks at
/// whole. The test of a chunk has no branch, so that it runs many bytes
/// at a time: a string shown inside a structure mostly has nothing to
/// escape.
fn may_need_escape(bytes: &[u8]) -> bool {
    bytes.chunks(32).any(|chunk| {
        chunk.iter().fold(false, |found, &b| {
            found | (b < 0x20) | (b == b'\\') | (b == b'"') | (b == b'{') | (b >= 0x7f)
        })
    })
}

/// Whether `tok` is a word of code: a name, a keyword, or a literal
/// that is written as one (`1`, `true`).
#[cfg(any(feature = "repl", feature = "lsp"))]
pub(crate) fn is_word(tok: &Tok) -> bool {
    matches!(
        tok.kind,
        Token::Ident(_) | Token::Int(_) | Token::Float(_) | Token::Bool(_)
    ) || tok.kind.keyword().is_some()
}

/// The tokens of `tokens` before byte `cursor`, but a word being
/// written there (`T` of `time.Weekday.T`), and the byte that word
/// starts at (`cursor` when there is none): the word at a cursor, as
/// completion reads it, the editor's and the REPL's.
#[cfg(any(feature = "repl", feature = "lsp"))]
pub(crate) fn before_word(tokens: &[Tok], cursor: usize) -> (&[Tok], usize) {
    let before = &tokens[..tokens.partition_point(|tok| (tok.span.start as usize) < cursor)];
    match before.split_last() {
        Some((word, rest)) if is_word(word) && word.span.end as usize >= cursor => {
            (rest, word.span.start as usize)
        }
        _ => (before, cursor),
    }
}

/// Whether `escape_into` writes the character `c` (the first of its
/// text when `first`) as an escape for what it is, `\n` or `\u{..}`:
/// a control character (C0 with the tab, DEL, C1), or one a reader
/// cannot see or tell from another ([`crate::text::invisible`]). Text
/// with such a character is never copied into a message as it stands.
pub(crate) fn written_as_escape(c: char, first: bool) -> bool {
    c.is_control() || crate::text::invisible(c, first)
}

/// Write the text `s` as a string literal writes it between its quotes
/// to `out`: what the lexer reads back as `s`. A backslash, a quote and
/// a `{` (which opens an interpolation) are escaped, `\n`, `\r`, `\t`
/// and `\0` are written so, and any other control character, and any
/// character a reader cannot see or tell from another
/// ([`crate::text::invisible`]), as `\u{..}`. A string shown inside a
/// structure (`["a", "b, c"]`) and a string token in a message are
/// written by it. Nothing is allocated: a text none of whose bytes can
/// need an escape is one write, and any other is written as the slices
/// between its escapes.
pub(crate) fn escape_into(out: &mut impl fmt::Write, s: &str) -> fmt::Result {
    if !may_need_escape(s.as_bytes()) {
        return out.write_str(s);
    }
    // By characters, at byte offsets: an escape starts at a character's
    // first byte, so each slice written in between is whole characters.
    let (mut written, mut at) = (0, 0);
    while let Some(c) = s[at..].chars().next() {
        let len = c.len_utf8();
        let escape = match c {
            '\\' => Ok("\\\\"),
            '"' => Ok("\\\""),
            '{' => Ok("\\{"),
            '\n' => Ok("\\n"),
            '\r' => Ok("\\r"),
            '\t' => Ok("\\t"),
            '\0' => Ok("\\0"),
            c if written_as_escape(c, at == 0) => Err(c as u32),
            _ => {
                at += len;
                continue;
            }
        };
        out.write_str(&s[written..at])?;
        match escape {
            Ok(escape) => out.write_str(escape)?,
            Err(code) => write!(out, "\\u{{{code:x}}}")?,
        }
        at += len;
        written = at;
    }
    out.write_str(&s[written..])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `escape_into` writes for `s`.
    fn escaped(s: &str) -> String {
        let mut out = String::new();
        escape_into(&mut out, s).expect("a String takes every write");
        out
    }

    /// The escapes, by the fast path and the byte walk alike: a C1
    /// control and a space that is not ASCII's are escaped, other
    /// characters whose UTF-8 starts with 0xC2 (U+00BF) and the rest of
    /// Unicode are not; and the lexer reads every escaped text back as
    /// the text.
    #[test]
    fn escape_into_writes_what_the_lexer_reads_back() {
        let cases = [
            ("plain text", "plain text"),
            ("", ""),
            ("é ü 日本", "é ü 日本"),
            ("a\"b\\c{d}", "a\\\"b\\\\c\\{d}"),
            ("\n\r\t\0", "\\n\\r\\t\\0"),
            ("\u{1}\u{1f}\u{7f}", "\\u{1}\\u{1f}\\u{7f}"),
            ("x\u{85}y\u{9f}", "x\\u{85}y\\u{9f}"),
            ("\u{a0}\u{bf}é\"", "\\u{a0}\u{bf}é\\\""),
            // A space that looks like ASCII's.
            (
                "a\u{2003}b\u{3000}c\u{202f}d\u{1680}",
                "a\\u{2003}b\\u{3000}c\\u{202f}d\\u{1680}",
            ),
            // What shows nothing, turns the text around, or is no
            // character a reader can know.
            ("a\u{200b}", "a\\u{200b}"),
            ("\u{202e}abc", "\\u{202e}abc"),
            (
                "\u{feff}\u{2028}\u{2029}\u{ad}",
                "\\u{feff}\\u{2028}\\u{2029}\\u{ad}",
            ),
            (
                "\u{e000}\u{10fffd}\u{fdd0}\u{ffff}",
                "\\u{e000}\\u{10fffd}\\u{fdd0}\\u{ffff}",
            ),
            // A variation selector after a character is part of it; with
            // none before it, it is escaped.
            ("\u{2764}\u{fe0f}", "\u{2764}\u{fe0f}"),
            ("\u{fe0f}x", "\\u{fe0f}x"),
        ];
        for (text, want) in cases {
            assert_eq!(escaped(text), want, "{text:?}");
            let read = lex(&format!("\"{want}\""));
            assert_eq!(read, [Token::StringLit(text.into())], "{text:?}");
        }
    }

    fn lex(input: &str) -> Vec<Token> {
        Lexer::new(crate::source::FileId::default(), input)
            .tokenize()
            .checked()
            .unwrap()
            .tokens
            .into_iter()
            .map(|tok| tok.kind)
            .filter(|tok| !matches!(tok, Token::Eof))
            .collect()
    }

    /// The trivia of `input`, one item per token:
    /// its comments as `<text>^n`, then the token as `text^n`, where `n`
    /// is `newlines_before`.
    fn trivia(input: &str) -> String {
        let lexed = Lexer::new(crate::source::FileId::default(), input)
            .tokenize()
            .checked()
            .unwrap();
        let mut seen = 0;
        let mut out = Vec::new();
        for tok in &lexed.tokens {
            // The ranges follow each other and leave no comment out.
            assert_eq!(tok.comments.start, seen);
            seen = tok.comments.end;
            for comment in lexed.comments_before(tok) {
                let text = comment.text(input);
                match comment.kind {
                    CommentKind::Line => assert!(text.starts_with("--") && !text.contains('\n')),
                    CommentKind::Block => assert!(text.starts_with("{-") && text.ends_with("-}")),
                }
                out.push(format!("<{text}>^{}", comment.newlines_before));
            }
            let text = match tok.kind {
                Token::Eof => "EOF",
                _ => &input[tok.span.start as usize..tok.span.end as usize],
            };
            out.push(format!("{text}^{}", tok.newlines_before));
        }
        assert_eq!(seen as usize, lexed.comments.len());
        out.join(" ")
    }

    #[test]
    fn test_trivia() {
        let cases: &[(&str, &str)] = &[
            ("", "EOF^0"),
            ("a", "a^0 EOF^0"),
            ("a b", "a^0 b^0 EOF^0"),
            ("a\nb", "a^0 b^1 EOF^0"),
            ("a\n\nb", "a^0 b^2 EOF^0"),
            // The count saturates at 2.
            ("a\n\n\n\nb", "a^0 b^2 EOF^0"),
            ("a\r\n\r\nb", "a^0 b^2 EOF^0"),
            ("\n\na", "a^2 EOF^0"),
            ("a\n", "a^0 EOF^1"),
            ("a\n\n", "a^0 EOF^2"),
            // The end-of-file token carries the last comments.
            ("-- c", "<-- c>^0 EOF^0"),
            ("-- c\na", "<-- c>^0 a^1 EOF^0"),
            ("a -- c", "a^0 <-- c>^0 EOF^0"),
            ("a -- c\n", "a^0 <-- c>^0 EOF^1"),
            ("a\n\n-- c\n{- d -}", "a^0 <-- c>^2 <{- d -}>^1 EOF^0"),
            // Trailing (0 after a token) and leading comments; a token
            // counts its line breaks from the comment before it.
            ("a -- c\nb", "a^0 <-- c>^0 b^1 EOF^0"),
            ("a\n-- c\nb", "a^0 <-- c>^1 b^1 EOF^0"),
            ("a\n\n-- c\n\nb", "a^0 <-- c>^2 b^2 EOF^0"),
            (
                "a -- c\n  -- d\n\n  -- e\nb",
                "a^0 <-- c>^0 <-- d>^1 <-- e>^2 b^1 EOF^0",
            ),
            ("a {- c -} b", "a^0 <{- c -}>^0 b^0 EOF^0"),
            // A line break inside a block comment is not a line break
            // between tokens.
            ("a {- c\n d -} b", "a^0 <{- c\n d -}>^0 b^0 EOF^0"),
            ("a\n{- c {- d -} -}\nb", "a^0 <{- c {- d -} -}>^1 b^1 EOF^0"),
            (
                "f({- c -}x, -- d\n  y)",
                "f^0 (^0 <{- c -}>^0 x^0 ,^0 <-- d>^0 y^1 )^0 EOF^0",
            ),
            // Comment markers in a string are text; in an interpolation
            // hole they are comments.
            (
                "\"s -- no \\{- no -\\}\" -- c",
                "\"s -- no \\{- no -\\}\"^0 <-- c>^0 EOF^0",
            ),
            ("\"a{ x -- c\n }b\"", "\"a{^0 x^0 <-- c>^0 b\"^1 EOF^0"),
            ("\u{FEFF}-- c\na", "<-- c>^0 a^1 EOF^0"),
        ];
        for (input, expected) in cases {
            assert_eq!(trivia(input), *expected, "input: {input:?}");
        }
    }

    #[test]
    fn test_basic_tokens() {
        assert_eq!(
            lex("let x = 42"),
            vec![
                Token::Let,
                Token::Ident(intern::intern("x")),
                Token::Eq,
                Token::Int(42),
            ]
        );
    }

    #[test]
    fn test_operators() {
        assert_eq!(
            lex("|> -> .. == != <= >="),
            vec![
                Token::Pipe,
                Token::Arrow,
                Token::DotDot,
                Token::EqEq,
                Token::NotEq,
                Token::LtEq,
                Token::GtEq,
            ]
        );
    }

    #[test]
    fn test_string_simple() {
        assert_eq!(lex(r#""hello""#), vec![Token::StringLit("hello".into())]);
    }

    #[test]
    fn test_string_interpolation() {
        let tokens = lex(r#""hello {name}""#);
        assert_eq!(
            tokens,
            vec![
                Token::StringStart("hello ".into()),
                Token::Ident(intern::intern("name")),
                Token::StringEnd(String::new()),
            ]
        );
    }

    #[test]
    fn test_string_multi_interp() {
        let tokens = lex(r#""a {x} b {y} c""#);
        assert_eq!(
            tokens,
            vec![
                Token::StringStart("a ".into()),
                Token::Ident(intern::intern("x")),
                Token::StringMiddle(" b ".into()),
                Token::Ident(intern::intern("y")),
                Token::StringEnd(" c".into()),
            ]
        );
    }

    #[test]
    fn test_number_and_range() {
        assert_eq!(
            lex("1..101"),
            vec![Token::Int(1), Token::DotDot, Token::Int(101)]
        );
    }

    #[test]
    #[allow(clippy::approx_constant)]
    fn test_float() {
        assert_eq!(lex("3.14"), vec![Token::Float(3.14)]);
    }

    #[test]
    fn test_line_comment() {
        assert_eq!(lex("42 -- comment"), vec![Token::Int(42)]);
    }

    #[test]
    fn test_block_comment() {
        assert_eq!(lex("{- comment -} 42"), vec![Token::Int(42)]);
    }

    #[test]
    fn test_nested_block_comment() {
        assert_eq!(lex("{- outer {- inner -} -} 42"), vec![Token::Int(42)]);
    }

    #[test]
    fn test_keywords() {
        assert_eq!(
            lex("fn let match when return"),
            vec![
                Token::Fn,
                Token::Let,
                Token::Match,
                Token::When,
                Token::Return,
            ]
        );
    }

    #[test]
    fn test_hash_brace() {
        assert_eq!(lex("#{ }"), vec![Token::HashBrace, Token::RBrace]);
    }

    #[test]
    fn test_escaped_brace_in_string() {
        assert_eq!(
            lex(r#""\{not interp\}""#),
            vec![Token::StringLit("{not interp}".into()),]
        );
    }

    #[test]
    fn test_where_keyword() {
        assert_eq!(lex("where"), vec![Token::Where]);
    }

    #[test]
    fn test_triple_quoted_basic() {
        assert_eq!(
            lex(r#""""hello""""#),
            vec![Token::StringLit("hello".into())]
        );
    }

    #[test]
    fn test_triple_quoted_multiline_with_indent_stripping() {
        let input = "    let x = \"\"\"\n      hello\n      world\n      \"\"\"";
        let tokens = lex(input);
        assert_eq!(
            tokens,
            vec![
                Token::Let,
                Token::Ident(intern::intern("x")),
                Token::Eq,
                Token::StringLit("hello\nworld".into()),
            ]
        );
    }

    #[test]
    fn test_triple_quoted_embedded_quotes() {
        let input = "\"\"\"she said \"hi\" to me\"\"\"";
        let tokens = lex(input);
        assert_eq!(
            tokens,
            vec![Token::StringLit("she said \"hi\" to me".into()),]
        );
    }

    #[test]
    fn a_run_of_quotes_ends_a_triple_quoted_string_with_its_last_three() {
        // The quotes before the last three are text: a text that ends
        // in a quote can be written.
        assert_eq!(
            lex(r#""""v = "s"""" 1"#),
            vec![Token::StringLit("v = \"s\"".into()), Token::Int(1)]
        );
        assert_eq!(
            lex(r#""""a""""" 1"#),
            vec![Token::StringLit("a\"\"".into()), Token::Int(1)]
        );
        assert_eq!(lex(r#"""""""""#), vec![Token::StringLit("\"".into())]);
    }

    #[test]
    fn test_triple_quoted_no_interpolation() {
        let input = "\"\"\"{name} and {age}\"\"\"";
        let tokens = lex(input);
        assert_eq!(tokens, vec![Token::StringLit("{name} and {age}".into()),]);
    }

    #[test]
    fn test_triple_quoted_no_escape_processing() {
        let input = r#""""\n\t\\""" "#;
        let tokens = lex(input);
        assert_eq!(tokens, vec![Token::StringLit(r"\n\t\\".into()),]);
    }

    #[test]
    fn test_triple_quoted_empty() {
        assert_eq!(lex(r#""""""""#), vec![Token::StringLit("".into())]);
    }

    #[test]
    fn test_triple_quoted_json_example() {
        // Simulates the motivating use case
        let input = "let json = \"\"\"\n  {\n    \"name\": \"Alice\"\n  }\n  \"\"\"";
        let tokens = lex(input);
        assert_eq!(
            tokens,
            vec![
                Token::Let,
                Token::Ident(intern::intern("json")),
                Token::Eq,
                Token::StringLit("{\n  \"name\": \"Alice\"\n}".into()),
            ]
        );
    }

    #[test]
    fn test_triple_quoted_preserves_internal_indentation() {
        // Closing """ has 4 spaces of indent; content lines have 4+ spaces
        let input = "    \"\"\"\n    line1\n      indented\n    line3\n    \"\"\"";
        let tokens = lex(input);
        assert_eq!(
            tokens,
            vec![Token::StringLit("line1\n  indented\nline3".into()),]
        );
    }

    #[test]
    fn test_triple_quoted_single_line_content() {
        // Opening and content on separate lines but single content line
        let input = "\"\"\"\nhello\n\"\"\"";
        let tokens = lex(input);
        assert_eq!(tokens, vec![Token::StringLit("hello".into()),]);
    }

    #[test]
    fn test_triple_quoted_line_starting_with_multibyte_char_does_not_panic() {
        // Regression lock for a fuzz-discovered lexer panic: when a
        // content line starts with a multi-byte character (e.g. `─`,
        // U+2500, 3 UTF-8 bytes) and the closing `"""` indent would
        // fall mid-character, `strip_triple_string_indentation` used
        // to call `split_at(indent)` and crash with "byte index N is
        // not a char boundary". The line should just be kept as-is
        // since its leading bytes aren't ASCII whitespace.
        let input = "\"\"\"\n─x\n  \"\"\"";
        let tokens = lex(input);
        assert_eq!(tokens, vec![Token::StringLit("─x".into())]);
    }

    #[test]
    fn test_hex_literal() {
        assert_eq!(lex("0xFF"), vec![Token::Int(255)]);
        assert_eq!(lex("0x1A"), vec![Token::Int(26)]);
        assert_eq!(lex("0xaB"), vec![Token::Int(0xAB)]);
        assert_eq!(lex("0x00"), vec![Token::Int(0)]);
    }

    #[test]
    fn test_smallest_int_magnitude() {
        // 2^63 in every spelling is the one token the parser accepts only
        // behind a minus sign; one more is too large.
        for src in [
            "9223372036854775808",
            "9_223_372_036_854_775_808",
            "0x8000000000000000",
            "0b1000000000000000000000000000000000000000000000000000000000000000",
        ] {
            assert_eq!(lex(src), vec![Token::Int(i64::MIN)], "{src}");
        }
        assert_eq!(Token::Int(i64::MIN).to_string(), "9223372036854775808");
        for src in ["9223372036854775809", "0x8000000000000001"] {
            assert!(
                Lexer::new(crate::source::FileId::default(), src)
                    .tokenize()
                    .checked()
                    .is_err(),
                "{src}"
            );
        }
    }

    #[test]
    fn test_hex_with_underscores() {
        assert_eq!(lex("0xFF_FF"), vec![Token::Int(0xFFFF)]);
    }

    #[test]
    fn test_binary_literal() {
        assert_eq!(lex("0b1010"), vec![Token::Int(10)]);
        assert_eq!(lex("0b0"), vec![Token::Int(0)]);
    }

    #[test]
    fn test_binary_with_underscores() {
        assert_eq!(lex("0b1111_0000"), vec![Token::Int(0xF0)]);
    }

    #[test]
    fn test_scientific_notation_always_float() {
        assert_eq!(lex("1e5"), vec![Token::Float(1e5)]);
        assert_eq!(lex("2e10"), vec![Token::Float(2e10)]);
        // Even whole-number results are Float
        assert_eq!(lex("1e2"), vec![Token::Float(100.0)]);
    }

    #[test]
    fn test_scientific_with_sign() {
        assert_eq!(lex("1e-3"), vec![Token::Float(1e-3)]);
    }

    /// A raw text-direction control is refused in a string, a raw
    /// string and a comment; its escape is a character like any.
    #[test]
    fn a_raw_direction_control_is_refused() {
        for c in ['\u{202A}', '\u{202E}', '\u{2066}', '\u{2069}'] {
            for src in [
                format!("\"a{c}b\""),
                format!("\"{{x}}{c}\""),
                format!("\"\"\"a{c}b\"\"\""),
                format!("-- a{c}b\n1"),
                format!("{{- a{c}b -}} 1"),
            ] {
                let error = Lexer::new(crate::source::FileId::default(), &src)
                    .tokenize()
                    .checked()
                    .map(|_| ())
                    .expect_err(&src);
                assert_eq!(error.code, Code::UnexpectedChar, "{src}");
                let help = match src.starts_with('"') {
                    true => format!("write `\\u{{{:X}}}` in a string", c as u32),
                    false => "leave it out of the comment".to_string(),
                };
                assert_eq!(error.help, vec![help], "{src}");
            }
        }
        assert_eq!(
            lex("\"\\u{202E}\""),
            vec![Token::StringLit("\u{202E}".into())]
        );
    }

    /// A number has one spelling; each other one is an error that
    /// writes the number in it.
    #[test]
    fn a_number_has_one_spelling() {
        for (src, message) in [
            (
                "1_",
                "a `_` in a number stands between two digits: write `1`",
            ),
            (
                "1__0",
                "a `_` in a number stands between two digits: write `1_0`",
            ),
            (
                "0x_F",
                "a `_` in a number stands between two digits: write `0xF`",
            ),
            (
                "1_.0",
                "a `_` in a number stands between two digits: write `1.0`",
            ),
            (
                "1.0_",
                "a `_` in a number stands between two digits: write `1.0`",
            ),
            (
                "1e3_",
                "a `_` in a number stands between two digits: write `1e3`",
            ),
            (
                "0b_1",
                "a `_` in a number stands between two digits: write `0b1`",
            ),
            (
                "0XFF",
                "the prefix of a number is written in lower case: write `0xFF`",
            ),
            (
                "0B11",
                "the prefix of a number is written in lower case: write `0b11`",
            ),
            (
                "1E3",
                "the exponent of a number is written with a lower-case `e`: write `1e3`",
            ),
            ("1e+3", "an exponent is written without `+`: write `1e3`"),
            ("007", "a number has no leading zero: write `7`"),
            ("00.5", "a number has no leading zero: write `0.5`"),
            ("0_7", "a number has no leading zero: write `7`"),
            ("00", "a number has no leading zero: write `0`"),
            ("1e007", "an exponent has no leading zero: write `1e7`"),
            ("1e-07", "an exponent has no leading zero: write `1e-7`"),
            ("2.5e0_3", "an exponent has no leading zero: write `2.5e3`"),
            ("1e00", "an exponent of zero says nothing: write `1.0`"),
            ("1e-00", "an exponent of zero says nothing: write `1.0`"),
            ("1e0", "an exponent of zero says nothing: write `1.0`"),
            ("1e-0", "an exponent of zero says nothing: write `1.0`"),
            ("0e0", "an exponent of zero says nothing: write `0.0`"),
            ("12e0", "an exponent of zero says nothing: write `12.0`"),
            (
                "1_000e0",
                "an exponent of zero says nothing: write `1_000.0`",
            ),
            ("1.5e0", "an exponent of zero says nothing: write `1.5`"),
            ("1.50e0", "an exponent of zero says nothing: write `1.50`"),
            (
                "4.25e-0_0",
                "an exponent of zero says nothing: write `4.25`",
            ),
            ("1E+00", "an exponent of zero says nothing: write `1.0`"),
            ("1e+0", "an exponent of zero says nothing: write `1.0`"),
            ("007e0", "an exponent of zero says nothing: write `7.0`"),
            ("1_.5e0", "an exponent of zero says nothing: write `1.5`"),
            ("007e07", "a number has no leading zero: write `7e7`"),
            (
                "0X_1E+3",
                "the prefix of a number is written in lower case: write `0x1E`",
            ),
        ] {
            let errors = Lexer::new(crate::source::FileId::default(), src)
                .tokenize()
                .checked()
                .map(|_| ())
                .expect_err(src);
            assert_eq!(errors.code, Code::InvalidNumber, "{src}");
            assert_eq!(errors.message, message, "{src}");
            // What the message says to write is a number that is accepted.
            let written = message
                .rsplit_once("write `")
                .map(|(_, w)| &w[..w.len() - 1]);
            let written = written.expect(src);
            assert!(
                matches!(lex(written)[..], [Token::Int(_) | Token::Float(_)]),
                "{src}: {written}"
            );
        }
        for (src, token) in [
            ("0", Token::Int(0)),
            ("10", Token::Int(10)),
            ("1_000_000", Token::Int(1_000_000)),
            ("0xFf_0a", Token::Int(0xFF0A)),
            ("0b1010_0101", Token::Int(0b1010_0101)),
            ("0.5", Token::Float(0.5)),
            ("0e3", Token::Float(0.0)),
            ("1_0.2_5e1_0", Token::Float(10.25e10)),
            ("2.5e-3", Token::Float(2.5e-3)),
            ("1e10", Token::Float(1e10)),
            ("1e-1", Token::Float(1e-1)),
            ("10.050", Token::Float(10.05)),
            ("1.50", Token::Float(1.5)),
        ] {
            assert_eq!(lex(src), vec![token], "{src}");
        }
    }

    #[test]
    fn test_scientific_with_decimal() {
        assert_eq!(lex("1.5e3"), vec![Token::Float(1500.0)]);
        assert_eq!(lex("4.25e1"), vec![Token::Float(42.5)]);
        assert_eq!(lex("2.5e-1"), vec![Token::Float(0.25)]);
    }

    #[test]
    fn test_scientific_rejects_overflow() {
        // 1e999 is not finite — must be rejected
        let result = Lexer::new(crate::source::FileId::default(), "1e999")
            .tokenize()
            .checked();
        assert!(result.is_err());
    }

    #[test]
    fn test_hex_empty_digits_error() {
        let result = Lexer::new(crate::source::FileId::default(), "0x")
            .tokenize()
            .checked();
        assert!(result.is_err());
    }

    #[test]
    fn test_binary_empty_digits_error() {
        let result = Lexer::new(crate::source::FileId::default(), "0b")
            .tokenize()
            .checked();
        assert!(result.is_err());
    }

    #[test]
    fn test_scientific_no_digit_after_e_error() {
        let result = Lexer::new(crate::source::FileId::default(), "1e")
            .tokenize()
            .checked();
        assert!(result.is_err());
    }

    /// The tokens of `input` (without the Eof) and its errors' messages.
    fn lex_all(input: &str) -> (Vec<Token>, Vec<String>) {
        let lexed = Lexer::new(crate::source::FileId::default(), input).tokenize();
        (
            lexed
                .tokens
                .into_iter()
                .map(|tok| tok.kind)
                .filter(|tok| !matches!(tok, Token::Eof))
                .collect(),
            lexed.errors.into_iter().map(|e| e.message).collect(),
        )
    }

    #[test]
    fn test_the_lexer_goes_on_behind_an_error() {
        let name = |s: &str| Token::Ident(intern::intern(s));
        // Text that is no token is an Error token, and what follows it
        // is read. A semicolon is read as a line break.
        let lexed = Lexer::new(crate::source::FileId::default(), "1 @ 2 ; 3").tokenize();
        let kinds: Vec<(Token, u8)> = lexed
            .tokens
            .iter()
            .map(|tok| (tok.kind.clone(), tok.newlines_before))
            .filter(|(tok, _)| !matches!(tok, Token::Eof))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (Token::Int(1), 0),
                (Token::Error, 0),
                (Token::Int(2), 0),
                (Token::Int(3), 1)
            ]
        );
        assert_eq!(lexed.errors.len(), 2, "{:?}", lexed.errors);
        // Numbers that are none.
        let (tokens, errors) = lex_all("0x 1e 5 99999999999999999999");
        assert_eq!(
            tokens,
            vec![Token::Error, Token::Error, Token::Int(5), Token::Error]
        );
        assert_eq!(errors.len(), 3, "{errors:?}");
        // One error for a character and its repetitions, for the rest of
        // a word behind a letter outside ASCII, and for a pair of
        // typographic quotation marks with what they hold.
        let (tokens, errors) = lex_all("@@@ x");
        assert_eq!(tokens, vec![Token::Error, name("x")]);
        assert_eq!(errors, vec!["unexpected character: '@'"]);
        let (tokens, errors) = lex_all("größe = 1");
        assert_eq!(
            tokens,
            vec![name("gr"), Token::Error, Token::Eq, Token::Int(1)]
        );
        assert_eq!(errors.len(), 1, "{errors:?}");
        let (tokens, errors) = lex_all("f(“a b”, 1)");
        assert_eq!(
            tokens,
            vec![
                name("f"),
                Token::LParen,
                Token::Error,
                Token::Comma,
                Token::Int(1),
                Token::RParen
            ]
        );
        assert_eq!(errors, vec!["unexpected character: '“'"]);
        let (tokens, errors) = lex_all("c = 'a' + `b c` + \u{1}\u{2}1");
        assert_eq!(
            tokens,
            vec![
                name("c"),
                Token::Eq,
                Token::Error,
                Token::Plus,
                Token::Error,
                Token::Plus,
                Token::Error,
                Token::Int(1)
            ]
        );
        assert_eq!(errors.len(), 3, "{errors:?}");
    }

    #[test]
    fn test_a_mistake_made_again_is_one_error_that_counts_the_places() {
        let lexed = Lexer::new(
            crate::source::FileId::default(),
            "let café = 1; let naïve = café + café; naïve",
        )
        .tokenize();
        let errors: Vec<(u32, &str, &[String])> = lexed
            .errors
            .iter()
            .map(|e| (e.span.start, e.message.as_str(), e.notes.as_slice()))
            .collect();
        let name = "; a name is made of ASCII letters, digits and '_'";
        assert_eq!(
            errors,
            vec![
                (
                    7,
                    format!("unexpected character: 'é'{name}").as_str(),
                    &["'café' is written in 2 more places".to_string()][..]
                ),
                (
                    13,
                    "semicolons are not used in silt — use a newline to separate statements",
                    &["a semicolon is written in 1 more place".to_string()][..]
                ),
                (
                    21,
                    format!("unexpected character: 'ï'{name}").as_str(),
                    &["'naïve' is written in 1 more place".to_string()][..]
                ),
            ]
        );
        // Each place is an Error token all the same; a semicolon is read
        // as a line break.
        let invalid = lexed
            .tokens
            .iter()
            .filter(|tok| tok.kind == Token::Error)
            .count();
        assert_eq!(invalid, 5);
        // A name written once has no note.
        let lexed = Lexer::new(crate::source::FileId::default(), "größe").tokenize();
        assert!(lexed.errors[0].notes.is_empty());
    }

    #[test]
    fn test_errors_behind_the_fiftieth_are_counted_and_the_tokens_end() {
        let text: String = (0..60).map(|i| format!("x{i} @ ")).collect();
        let lexed = Lexer::new(crate::source::FileId::default(), &text).tokenize();
        assert_eq!(lexed.errors.len(), MAX_SYNTAX_ERRORS);
        assert_eq!(lexed.more_errors, 10);
        // Fifty names with their errors, the fifty-first name, and one
        // token for the rest of the text, from the first error that is
        // not kept.
        assert_eq!(lexed.tokens.len(), 2 * MAX_SYNTAX_ERRORS + 1 + 1 + 1);
        let rest = &lexed.tokens[lexed.tokens.len() - 2];
        assert_eq!(rest.kind, Token::Error);
        assert_eq!(
            &text[rest.span.start as usize..rest.span.end as usize],
            &text[text.find("x50 @").unwrap() + 4..]
        );
        // Text without an error is not cut, however long.
        let lexed = Lexer::new(crate::source::FileId::default(), &"x ".repeat(1000)).tokenize();
        assert_eq!((lexed.tokens.len(), lexed.more_errors), (1001, 0));
    }

    /// What the lexer makes of `text`, which keeps the lexer's
    /// invariants (`check_lexer_invariants`).
    fn lex_invariant(text: &str) -> Lexed {
        let lexed = Lexer::new(crate::source::FileId::default(), text).tokenize();
        assert_eq!(
            crate::fuzz_invariants::check_lexer_invariants(text, &lexed),
            Ok(()),
            "{text:?}"
        );
        lexed
    }

    /// The token of the rest of `text` (the one in front of the Eof) as
    /// it is written, with its line breaks and the comments it carries.
    fn rest_of<'a>(text: &'a str, lexed: &'a Lexed) -> (&'a str, u8, Vec<&'a str>) {
        let [.., rest, eof] = &lexed.tokens[..] else {
            panic!("{:?}", lexed.tokens);
        };
        assert_eq!((&rest.kind, &eof.kind), (&Token::Error, &Token::Eof));
        // Nothing of the rest is kept: the Eof has no trivia.
        assert_eq!((eof.newlines_before, eof.comments.len()), (0, 0));
        (
            &text[rest.span.start as usize..rest.span.end as usize],
            rest.newlines_before,
            lexed
                .comments_before(rest)
                .iter()
                .map(|comment| comment.text(text))
                .collect(),
        )
    }

    #[test]
    fn test_a_comment_that_is_not_closed_is_the_rest_when_its_error_is_not_kept() {
        // Fifty errors that are kept. The error of the comment behind
        // them is the first that is not, and no token follows it: the
        // comment is the rest of the text, and no comment.
        let kept = "@ 1 ".repeat(MAX_SYNTAX_ERRORS);
        for (behind, rest, newlines, comments) in [
            ("{-", "{-", 0, vec![]),
            ("\n{- a {- b -} c\nd\n", "{- a {- b -} c\nd\n", 1, vec![]),
            // The comments in front of it are comments.
            ("-- c\n{- d -}\n\n{- e", "{- e", 2, vec!["-- c", "{- d -}"]),
        ] {
            let text = format!("{kept}{behind}");
            let lexed = lex_invariant(&text);
            assert_eq!(
                (lexed.errors.len(), lexed.more_errors, lexed.cut_short),
                (MAX_SYNTAX_ERRORS, 1, true),
                "{behind:?}"
            );
            assert_eq!(
                rest_of(&text, &lexed),
                (rest, newlines, comments.clone()),
                "{behind:?}"
            );
            assert_eq!(lexed.comments.len(), comments.len(), "{behind:?}");
        }
        // Behind an error that is not kept it is of that error's rest.
        let text = format!("{kept}@ 1 {{- x");
        let lexed = lex_invariant(&text);
        assert_eq!(lexed.more_errors, 2);
        assert_eq!(rest_of(&text, &lexed), ("@ 1 {- x", 0, vec![]));
        // With an error that is kept it is a comment, and no token.
        let text = format!("{}{{- x", "@ 1 ".repeat(MAX_SYNTAX_ERRORS - 1));
        let lexed = lex_invariant(&text);
        assert_eq!(
            (lexed.errors.len(), lexed.more_errors, lexed.cut_short),
            (MAX_SYNTAX_ERRORS, 0, true)
        );
        assert_eq!(lexed.tokens[lexed.tokens.len() - 2].kind, Token::Int(1));
        assert_eq!(lexed.comments.len(), 1);
        assert_eq!(lexed.comments[0].text(&text), "{- x");
    }

    #[test]
    fn test_the_text_of_the_randomised_test_that_ends_in_an_open_comment() {
        // The text for which `lexer_never_panics` (tests/lang) failed:
        // fifty errors, and `{-` at its end.
        let text = "\u{1920}\u{1f300}#\u{c92}\\A\\\u{1ee05}~\u{1c90}%\u{116c0}\u{1f1e6}\u{108e0}\
                    \u{2500}\u{1ee7e}@\u{10b40}\u{1f300}&\u{1e8d0}\u{a840}\\\u{11700}#\u{10b41}\
                    \u{1face}\u{11d0b}\u{2ff0}\u{10594}{\u{17f0}:\u{3a3}#\u{fb00}&\u{16af0}\
                    \u{2d30}\u{ffe0}A\u{a1}\u{11335}<\u{ab28}]\u{ae}$\u{124a}\u{a1}\u{b47}\
                    \u{1f7e0}\u{b01}\u{fffc}\u{1e000}#\u{10d40}\u{10100}{-";
        let lexed = lex_invariant(text);
        assert_eq!(
            (lexed.errors.len(), lexed.more_errors),
            (MAX_SYNTAX_ERRORS, 1)
        );
        assert_eq!(rest_of(text, &lexed), ("{-", 0, vec![]));
    }

    #[test]
    fn test_the_token_of_the_rest_carries_what_stands_in_front_of_it() {
        // The comments and the line break in front of the first error
        // that is not kept are in front of the token of the rest; the
        // comments and line breaks behind it are of the rest.
        let kept = "@ 1 ".repeat(MAX_SYNTAX_ERRORS);
        let text = format!("{kept}-- c\n@ x\n\n\n-- d\n{{- e -}}\ny\n");
        let lexed = lex_invariant(&text);
        assert_eq!(lexed.more_errors, 1);
        assert_eq!(
            rest_of(&text, &lexed),
            ("@ x\n\n\n-- d\n{- e -}\ny\n", 1, vec!["-- c"])
        );
        assert_eq!(lexed.comments.len(), 1);
    }

    #[test]
    fn test_a_run_of_characters_that_are_no_part_of_silt_is_one_error() {
        let (tokens, errors) = lex_all("1 @$~\\\u{1}\u{feff}€ 2 ;;; 3 ; 4");
        assert_eq!(
            tokens,
            vec![
                Token::Int(1),
                Token::Error,
                Token::Int(2),
                Token::Int(3),
                Token::Int(4)
            ]
        );
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(errors[0], "unexpected character: '@'");
    }

    #[test]
    fn test_what_more_lines_can_finish() {
        let open = |input: &str| {
            Lexer::new(crate::source::FileId::default(), input)
                .tokenize()
                .ends_open()
        };
        // Delimiters of code, a string, a block comment, an
        // interpolation that is open.
        for input in [
            "f(",
            "[1,",
            "let x = {",
            "#{ 1: ",
            "#[",
            "\"abc",
            "\"\"\"abc",
            "{- abc",
            "\"a {",
            "\"a { f(",
            "(1, \"{",
            "}{",
            "([)",
        ] {
            assert!(open(input), "{input}");
        }
        // Finished, or what no later line is meant to finish: a string
        // inside an interpolation, a closer of another kind.
        for input in [
            "",
            "f(1)",
            "\"a {x} b\"",
            "\"{\"",
            "println(\"{\")",
            "println(\"a { b\")",
            "\"{(}\"",
            "(]",
            "{)",
            "1 }",
            "\"a {\"b {\n\"c\"\n}\"}\"",
        ] {
            assert!(!open(input), "{input}");
        }
    }

    #[test]
    fn test_a_wrong_escape_is_an_error_of_a_string_that_goes_on() {
        let (tokens, errors) = lex_all(r#"x = "a\qb\zc" + 1"#);
        assert_eq!(
            tokens,
            vec![
                Token::Ident(intern::intern("x")),
                Token::Eq,
                Token::StringLit("abc".into()),
                Token::Plus,
                Token::Int(1)
            ]
        );
        assert_eq!(
            errors,
            vec![
                "unknown escape sequence: \\q",
                "unknown escape sequence: \\z"
            ]
        );
    }

    #[test]
    fn test_a_text_that_ends_in_a_string_or_comment_is_cut_short() {
        let lex = |input: &str| Lexer::new(crate::source::FileId::default(), input).tokenize();
        for (input, tokens, message) in [
            (
                "1 \"abc",
                vec![Token::Int(1), Token::Error],
                "unterminated string",
            ),
            (
                "1 \"\"\"abc\"",
                vec![Token::Int(1), Token::Error],
                "unterminated triple-quoted string",
            ),
            (
                "1 {- abc",
                vec![Token::Int(1)],
                "unterminated block comment",
            ),
        ] {
            let lexed = lex(input);
            assert!(lexed.is_cut_short(), "{input}");
            assert_eq!(lexed.errors.len(), 1, "{input}");
            assert_eq!(lexed.errors[0].message, message, "{input}");
            let kinds: Vec<Token> = lexed
                .tokens
                .into_iter()
                .map(|tok| tok.kind)
                .filter(|tok| !matches!(tok, Token::Eof))
                .collect();
            assert_eq!(kinds, tokens, "{input}");
        }
        assert!(!lex("1 @ 2 \"a\\q\"").is_cut_short());
        // A backslash outside every string: the quotes are off. The
        // text does not end in a string, and more lines finish nothing.
        let lexed = lex("let a = 0\"\nlet b = \"x \\\" y\"\n");
        assert!(lexed.quotes_off && !lexed.cut_short && lexed.is_cut_short());
        assert!(!lexed.ends_open());
        assert!(!lex("\"a \\\\ b\" + \"\\{\"").is_cut_short());
    }
}
