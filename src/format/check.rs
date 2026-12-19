//! The oracle: the check that `format` runs on its own result.
//!
//! The printer is held to the source's tokens by the cursor, but nothing
//! in it can see whether its text still means the same. This module
//! looks at the finished text instead: it lexes and parses it and
//! compares it with the input on
//!
//!   1. the syntax tree, as its `Debug` text without source positions
//!      (`shape`);
//!   2. the comments of each declaration, in order, by their text with
//!      runs of white space treated as one space.
//!
//! What the printer changes on purpose and the comparison allows:
//!
//!   * parentheses, commas and the layout of a closure argument are not
//!     in the tree, so they need no rule here;
//!   * imports are moved to the top and sorted, so imports are compared
//!     as a set, each with its comments, apart from the other
//!     declarations (a top-level name is bound only once, so their order
//!     never decides what a name means); so are the names between the
//!     braces of an import, which are compared sorted;
//!   * the comments above the last empty line in front of the first
//!     declaration are the file's header: they stay at the top, whichever
//!     declaration comes first;
//!   * a pattern alternative in parentheses inside another one,
//!     `(a | b) | c`, is printed as `a | b | c`, so alternatives are
//!     written flat;
//!   * a closure's body in braces of its own, `{ x -> { a } }`, is
//!     printed without them, `{ x -> a }`: a block of one expression
//!     that is the body of a closure is compared as that expression (a
//!     block of statements there is the same tree with the braces and
//!     without);
//!   * the body of a `match` arm in braces of its own, `p -> { a }`, is
//!     printed without them, `p -> a`: a block of one expression that
//!     is the body of an arm is compared as that expression (an arm has
//!     no other spelling for a block of statements or an empty one).

use crate::ast::*;
use crate::intern::resolve;
use crate::lexer::{CommentKind, Lexed, Lexer, Token};
use crate::parser::Parser;
use crate::source::{FileId, SourceFile, SourceName, Span};

use super::Refusal;

/// Check `output`, the text produced for `source`, whose tokens are
/// `lexed` and whose tree is `program`.
pub(crate) fn verify(
    source: &str,
    lexed: Lexed,
    program: Program,
    output: &str,
) -> Result<(), Refusal> {
    // (The source's tokens and tree are done with once its shapes are
    // taken: a large file's two of each are not held at once.)
    let before = decl_shapes(source, &lexed, program);
    // (The result has about the text's tokens, a few commas and
    // parentheses more or less.)
    let expected = lexed.tokens.len() + lexed.tokens.len() / 16;
    drop(lexed);
    let mut output_lexed = Lexer::new(FileId::default(), output)
        .expecting(expected)
        .tokenize()
        .checked()
        .map_err(|e| unparseable(&e.message, e.span, output))?;
    let output_program = Parser::parse_lent(&mut output_lexed, output)
        .map_err(|e| unparseable(&e.message, e.span, output))?;
    let after = decl_shapes(output, &output_lexed, output_program);
    compare_programs(&before.decls, &after.decls)?;
    compare_comments(&before, &after, output)?;
    compare_tokens(&before.decls, &after.decls)
}

fn unparseable(message: &str, span: Span, output: &str) -> Refusal {
    let file = SourceFile::new(SourceName::Builtin, output.into());
    let line_number = file.line_col(span.start).0;
    let message = match excerpt(file.line_text(line_number).unwrap_or("").trim()) {
        Some(line) => format!(
            "the result would not parse ({message}, at line {line_number} of the result: `{line}`)"
        ),
        None => {
            format!("the result would not parse ({message}, at line {line_number} of the result)")
        }
    };
    Refusal {
        message,
        span: None,
    }
}

/// `text` as a message quotes it: at most the first 60 characters of its
/// first line (a message is one line; a lone `\r` ends a line too). None
/// where that has a character a message never carries (a tab, an ESC;
/// see `diagnostic::quotable`): the message then names the text without
/// quoting it.
fn excerpt(text: &str) -> Option<String> {
    const LIMIT: usize = 60;
    let line = text.split(['\n', '\r']).next().unwrap_or("");
    let shown = if line.chars().count() <= LIMIT && line.len() == text.len() {
        line.to_string()
    } else {
        let head: String = line.chars().take(LIMIT).collect();
        format!("{head}...")
    };
    crate::diagnostic::quotable(&shown).then_some(shown)
}

// ── Declarations ────────────────────────────────────────────────────

/// One top-level declaration, reduced to what the comparison needs.
struct DeclShape {
    is_import: bool,
    /// How to name the declaration in a message: "function `main`".
    label: String,
    span: Span,
    shape: String,
    /// Its comments: those in front of it (but for the file's header),
    /// those inside it, and those behind it on its last line.
    comments: Vec<Note>,
    /// Its number and string tokens as they are spelled: the tree holds
    /// their values, and `0xFF` and `255` are one value.
    literals: Vec<Note>,
    /// For each `fn`, `pub`, `type`, `trait` and `let` in it, how the
    /// comment lines above it stand to it: a comment directly above a
    /// declaration is its documentation, one with an empty line between
    /// is not.
    docs: Vec<Above>,
}

#[derive(Clone, Copy, PartialEq)]
enum Above {
    Nothing,
    Adjacent,
    Detached,
}

/// A comment: its text with every run of white space as one space, and
/// where it is.
#[derive(Clone)]
struct Note {
    text: String,
    span: Span,
}

/// A program as the comparison sees it.
struct Shapes {
    /// The comments above the last empty line in front of the first
    /// declaration.
    header: Vec<Note>,
    /// Whether the header stands directly above the first declaration,
    /// without an empty line: it is that declaration's documentation
    /// then.
    header_adjacent: bool,
    decls: Vec<DeclShape>,
    /// The comments on lines of their own behind the last declaration.
    tail: Vec<Note>,
}

fn decl_shapes(source: &str, lexed: &Lexed, program: Program) -> Shapes {
    let mut decls: Vec<DeclShape> = program
        .decls
        .into_iter()
        .map(|decl| {
            let (label, span) = describe(&decl);
            DeclShape {
                is_import: matches!(decl, Decl::Import(..)),
                label,
                span,
                shape: shape(decl),
                comments: Vec::new(),
                literals: Vec::new(),
                docs: Vec::new(),
            }
        })
        .collect();

    // Each comment goes to the declaration of the token it belongs to:
    // the token in front of it if they share a line, else the token
    // behind it.
    let starts: Vec<u32> = decls.iter().map(|d| d.span.start).collect();
    let owner = |offset: u32| {
        starts
            .partition_point(|start| *start <= offset)
            .checked_sub(1)
    };
    let mut header = Vec::new();
    let mut tail = Vec::new();
    let tokens: Vec<_> = lexed.tokens.iter().collect();
    for (i, tok) in tokens.iter().enumerate() {
        let comments = lexed.comments_before(tok);
        // Whether the token stands on the line of comment `n`, with
        // nothing but comments between them.
        let token_on_line = |n: usize| {
            tok.newlines_before == 0
                && tok.kind != Token::Eof
                && comments[n + 1..].iter().all(|c| c.newlines_before == 0)
        };
        // The header: the comment lines that start the file, up to the
        // first empty line or the first token.
        let header_len = if i == 0 {
            comments
                .iter()
                .enumerate()
                .position(|(n, comment)| {
                    (n > 0 && comment.newlines_before >= 2)
                        || (comment.kind == CommentKind::Block && token_on_line(n))
                })
                .unwrap_or(comments.len())
        } else {
            0
        };
        let mut same_line = i > 0;
        for (n, comment) in comments.iter().enumerate() {
            if comment.newlines_before > 0 {
                same_line = false;
            }
            let note = Note {
                text: comment
                    .text(source)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                span: comment.span,
            };
            let of = if same_line { tokens[i - 1] } else { *tok };
            if n < header_len {
                header.push(note);
            } else if of.kind == Token::Eof {
                tail.push(note);
            } else {
                match owner(of.span.start) {
                    Some(decl) => decls[decl].comments.push(note),
                    None => header.push(note),
                }
            }
        }
        let Some(decl) = owner(tok.span.start).filter(|_| tok.kind != Token::Eof) else {
            continue;
        };
        match tok.kind {
            Token::Int(_)
            | Token::Float(_)
            | Token::StringLit(..)
            | Token::StringStart(_)
            | Token::StringMiddle(_)
            | Token::StringEnd(_) => {
                // A string's line ends are written as line feeds: a
                // carriage return before one is no part of it.
                let text =
                    super::line_ends_as_lf(&source[tok.span.start as usize..tok.span.end as usize]);
                decls[decl].literals.push(Note {
                    text,
                    span: tok.span,
                })
            }
            Token::Fn | Token::Pub | Token::Type | Token::Trait | Token::Let => {
                // The comments above the token that are not the header:
                // the last one stands on a line of its own if a line
                // break stands in front of it or it starts the file.
                let above = &comments[header_len..];
                let own_line = !above.is_empty()
                    && tok.newlines_before > 0
                    && (i == 0 || comments.iter().any(|c| c.newlines_before > 0));
                decls[decl]
                    .docs
                    .push(match (own_line, tok.newlines_before) {
                        (false, _) => Above::Nothing,
                        (true, 1) => Above::Adjacent,
                        (true, _) => Above::Detached,
                    });
            }
            _ => {}
        }
    }
    let header_adjacent = !header.is_empty()
        && tokens.first().is_some_and(|tok| {
            tok.newlines_before < 2 && lexed.comments_before(tok).len() == header.len()
        });
    Shapes {
        header,
        header_adjacent,
        decls,
        tail,
    }
}

fn describe(decl: &Decl) -> (String, Span) {
    let label = match decl {
        Decl::Fn(f) => format!("function `{}`", f.name),
        Decl::Type(t) => format!("type `{}`", t.name),
        Decl::Trait(t) => format!("trait `{}`", t.name),
        Decl::TraitImpl(t) => format!(
            "the implementation of trait `{}` for `{}`",
            t.trait_name, t.target_type
        ),
        Decl::Import(target, _) => format!("the import of `{}`", target.module()),
        Decl::Let { pattern, .. } => match &pattern.kind {
            PatternKind::Ident(name) => format!("the top-level binding `{name}`"),
            _ => "a top-level binding".to_string(),
        },
    };
    (label, decl.span())
}

fn compare_programs(before: &[DeclShape], after: &[DeclShape]) -> Result<(), Refusal> {
    let mut imports_before: Vec<&DeclShape> = before.iter().filter(|d| d.is_import).collect();
    let mut imports_after: Vec<&DeclShape> = after.iter().filter(|d| d.is_import).collect();
    imports_before.sort_by(|a, b| a.shape.cmp(&b.shape));
    imports_after.sort_by(|a, b| a.shape.cmp(&b.shape));
    same_declarations(&imports_before, &imports_after)?;

    let rest_before: Vec<&DeclShape> = before.iter().filter(|d| !d.is_import).collect();
    let rest_after: Vec<&DeclShape> = after.iter().filter(|d| !d.is_import).collect();
    same_declarations(&rest_before, &rest_after)
}

fn same_declarations(before: &[&DeclShape], after: &[&DeclShape]) -> Result<(), Refusal> {
    for (index, decl) in before.iter().enumerate() {
        let same = after
            .get(index)
            .is_some_and(|other| other.shape == decl.shape);
        if !same {
            return Err(Refusal {
                message: format!(
                    "the result would change the program: {} would not stay as written",
                    decl.label
                ),
                span: Some(decl.span),
            });
        }
    }
    match after.get(before.len()) {
        None => Ok(()),
        Some(extra) => Err(Refusal {
            message: format!(
                "the result would change the program: it would hold {}, \
                 which the input does not hold in that place",
                extra.label
            ),
            span: None,
        }),
    }
}

// ── Tokens ──────────────────────────────────────────────────────────

/// What the tree does not hold: how each literal is spelled, and
/// whether a comment stands directly above a declaration. The
/// declarations are those of `compare_programs`, which has found them
/// to be the same ones; imports hold neither.
fn compare_tokens(before: &[DeclShape], after: &[DeclShape]) -> Result<(), Refusal> {
    let rest = |decls: &'_ [DeclShape]| -> Vec<usize> {
        (0..decls.len()).filter(|i| !decls[*i].is_import).collect()
    };
    for (b, a) in rest(before).into_iter().zip(rest(after)) {
        let (b, a) = (&before[b], &after[a]);
        let texts = |decl: &DeclShape| -> Vec<String> {
            decl.literals.iter().map(|n| n.text.clone()).collect()
        };
        if texts(b) != texts(a) {
            let changed = b
                .literals
                .iter()
                .zip(a.literals.iter())
                .find(|(x, y)| x.text != y.text)
                .map(|(x, _)| x)
                .or(b.literals.last());
            return Err(Refusal {
                message: match changed.map(|note| excerpt(&note.text)) {
                    Some(Some(text)) => {
                        format!("the result would spell `{text}` in {} another way", b.label)
                    }
                    Some(None) => format!(
                        "the result would spell a literal in {} another way",
                        b.label
                    ),
                    None => format!("the result would hold another literal in {}", b.label),
                },
                span: changed.map(|n| n.span).or(Some(b.span)),
            });
        }
        if b.docs != a.docs {
            return Err(Refusal {
                message: format!(
                    "the result would move a comment onto or away from the declaration \
                     it stands above in {}",
                    b.label
                ),
                span: Some(b.span),
            });
        }
    }
    Ok(())
}

// ── Comments ────────────────────────────────────────────────────────

/// The result has to hold the comments of the input: the same texts in
/// the same order in the header, in each declaration, and behind the
/// last one. Imports are sorted, so they are matched by what they
/// import and what their comments say.
fn compare_comments(before: &Shapes, after: &Shapes, output: &str) -> Result<(), Refusal> {
    // A comment that is nowhere in the result, or only in the result, is
    // named first: it is the plainest thing to say.
    let all = |shapes: &Shapes| -> Vec<Note> {
        shapes
            .header
            .iter()
            .chain(shapes.decls.iter().flat_map(|d| d.comments.iter()))
            .chain(shapes.tail.iter())
            .cloned()
            .collect()
    };
    let (all_before, all_after) = (all(before), all(after));
    let mut surplus: std::collections::HashMap<&str, i64> = std::collections::HashMap::new();
    for note in &all_before {
        *surplus.entry(note.text.as_str()).or_insert(0) += 1;
    }
    for note in &all_after {
        *surplus.entry(note.text.as_str()).or_insert(0) -= 1;
    }
    for note in &all_before {
        if surplus.get(note.text.as_str()).copied().unwrap_or(0) > 0 {
            return Err(Refusal {
                message: match excerpt(&note.text) {
                    Some(text) => format!("the result would lose the comment `{text}`"),
                    None => "the result would lose a comment".to_string(),
                },
                span: Some(note.span),
            });
        }
    }
    for note in &all_after {
        if surplus.get(note.text.as_str()).copied().unwrap_or(0) < 0 {
            return Err(Refusal {
                message: match excerpt(&note.text) {
                    Some(text) => format!(
                        "the result would hold the comment `{text}`, which the input does not hold"
                    ),
                    None => format!(
                        "the result would hold a comment the input does not hold, at line {} of \
                         the result",
                        result_line(output, note.span)
                    ),
                },
                span: None,
            });
        }
    }

    // Where the input has no header, the comments above the import that
    // comes first in the result start the file, and read as a header
    // there: they are that import's.
    let mut after_header = after.header.as_slice();
    let mut moved_up: &[Note] = &[];
    if before.header.is_empty() && after.decls.first().is_some_and(|d| d.is_import) {
        (moved_up, after_header) = (after_header, &[]);
    }
    same_comments("the top of the file", &before.header, after_header, output)?;
    // The header stays directly above the first declaration, or apart
    // from it, as long as that declaration stays the first.
    if let (Some(first_before), Some(first_after)) = (before.decls.first(), after.decls.first())
        && first_before.shape == first_after.shape
        && before.header_adjacent != after.header_adjacent
    {
        return Err(Refusal {
            message: format!(
                "the result would move a comment onto or away from the declaration \
                 it stands above at the top of the file ({})",
                first_before.label
            ),
            span: before.header.first().map(|n| n.span),
        });
    }
    same_comments("the end of the file", &before.tail, &after.tail, output)?;
    let rest = |shapes: &'_ Shapes| -> Vec<(String, Vec<Note>)> {
        shapes
            .decls
            .iter()
            .filter(|d| !d.is_import)
            .map(|d| (d.label.clone(), d.comments.clone()))
            .collect()
    };
    for ((label, notes_before), (_, notes_after)) in rest(before).iter().zip(rest(after).iter()) {
        same_comments(label, notes_before, notes_after, output)?;
    }
    // Imports: the same pairs of import and comments, in any order.
    let imports = |shapes: &Shapes| -> Vec<(String, String, Vec<Note>)> {
        let mut imports: Vec<(String, String, Vec<Note>)> = shapes
            .decls
            .iter()
            .filter(|d| d.is_import)
            .map(|d| {
                let mut texts: Vec<&str> = d.comments.iter().map(|n| n.text.as_str()).collect();
                if std::ptr::eq(d, &shapes.decls[0]) && std::ptr::eq(shapes, after) {
                    texts.splice(0..0, moved_up.iter().map(|n| n.text.as_str()));
                }
                (
                    format!("{}\n{}", d.shape, texts.join("\n")),
                    d.label.clone(),
                    d.comments.clone(),
                )
            })
            .collect();
        imports.sort_by(|a, b| a.0.cmp(&b.0));
        imports
    };
    for ((key_before, label, notes), (key_after, ..)) in
        imports(before).iter().zip(imports(after).iter())
    {
        if key_before != key_after {
            return Err(Refusal {
                message: format!("the result would move a comment away from {label}"),
                span: notes.first().map(|n| n.span),
            });
        }
    }
    Ok(())
}

/// The line of the result, `output`, that `span` of it starts on: what a
/// refusal names where it has no place in the input and cannot quote the
/// text.
fn result_line(output: &str, span: Span) -> usize {
    let at = (span.start as usize).min(output.len());
    output.as_bytes()[..at]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

/// The comments of one place, before and after (`output` is the result,
/// whose line a refusal names).
fn same_comments(
    place: &str,
    before: &[Note],
    after: &[Note],
    output: &str,
) -> Result<(), Refusal> {
    let texts = |notes: &[Note]| -> Vec<String> { notes.iter().map(|n| n.text.clone()).collect() };
    if texts(before) == texts(after) {
        return Ok(());
    }
    // The first place where the two lists differ.
    let at = before
        .iter()
        .zip(after.iter())
        .position(|(a, b)| a.text != b.text)
        .unwrap_or(before.len().min(after.len()));
    Err(match (before.get(at), after.get(at)) {
        (Some(note), _) => Refusal {
            message: match excerpt(&note.text) {
                Some(text) => format!("the result would move the comment `{text}` of {place}"),
                None => format!("the result would move a comment of {place}"),
            },
            span: Some(note.span),
        },
        (None, Some(note)) => Refusal {
            message: match excerpt(&note.text) {
                Some(text) => format!("the result would move the comment `{text}` to {place}"),
                None => format!(
                    "the result would move a comment to {place}, at line {} of the result",
                    result_line(output, note.span)
                ),
            },
            span: None,
        },
        (None, None) => Refusal {
            message: format!("the result would move a comment of {place}"),
            span: None,
        },
    })
}

// ── Syntax tree ─────────────────────────────────────────────────────

/// The tree of a declaration as text: its `Debug` form, which writes
/// every part of every node, with every source position left out
/// (`without_spans`), after the changes the printer makes on purpose
/// (`normalise`). Two trees that differ in anything else give two
/// texts.
fn shape(mut decl: Decl) -> String {
    normalise(&mut decl);
    without_spans(&format!("{decl:?}"))
}

/// `text` with each source position, `Span { file: FileId(0), start: 4,
/// end: 9 }`, written `Span`.
fn without_spans(text: &str) -> String {
    const SPAN: &str = "Span { file: FileId(";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(SPAN) {
        out.push_str(&rest[..at + "Span".len()]);
        rest = &rest[at + "Span".len()..];
        let mut end = SPAN.len() - "Span".len();
        let whole = ["), start: ", ", end: ", " }"].iter().all(|then| {
            let digits = rest[end..].trim_start_matches(|c: char| c.is_ascii_digit());
            end = rest.len() - digits.len() + then.len();
            digits.starts_with(then)
        });
        if whole {
            rest = &rest[end..];
        }
    }
    out.push_str(rest);
    out
}

/// What the printer changes on purpose, made to `decl`, and what the
/// tree holds beside the program, taken out: the doc comments (their
/// placement is compared on the tokens) and which record fields were
/// written without a value (`Pt { x }` is `Pt { x: x }`).
fn normalise(decl: &mut Decl) {
    match decl {
        Decl::Fn(f) => normalise_fn(f, true),
        Decl::Type(t) => t.doc = None,
        Decl::Trait(t) => {
            t.doc = None;
            t.methods.iter_mut().for_each(|m| normalise_fn(m, false));
        }
        Decl::TraitImpl(t) => t.methods.iter_mut().for_each(|m| normalise_fn(m, false)),
        // (The names between the braces are sorted.)
        Decl::Import(ImportTarget::Items(_, items), _) => {
            items.sort_by_key(|(name, _)| resolve(*name));
        }
        Decl::Import(..) => {}
        Decl::Let {
            pattern,
            value,
            doc,
            ..
        } => {
            *doc = None;
            flat_alternatives(pattern);
            normalise_expr(value);
        }
    }
}

/// A function; `top_level`: not a method of a trait or an impl, whose
/// `-> ()` the printer may leave out (`unit_return_dropped`). A
/// `return` on the last line of its body is compared as its value, and
/// a last line `()` behind a `let` as nothing: the printer writes
/// neither, except in a function that may reach itself
/// (`print::calls_back`), where they say that a loop ends; with them or
/// without, the trees compare the same.
fn normalise_fn(f: &mut FnDecl, top_level: bool) {
    if top_level && unit_return_dropped(f) {
        f.return_type = None;
    }
    f.doc = None;
    f.params
        .iter_mut()
        .for_each(|p| flat_alternatives(&mut p.pattern));
    if let ExprKind::Block(stmts) = &mut f.body.kind
        && let Some((Stmt::Expr(last), front)) = stmts.split_last_mut()
    {
        // (`return return x` stays as it is: one `return` left out
        // would leave the other on the last line.)
        if let ExprKind::Return(Some(value)) = &mut last.kind
            && !matches!(value.kind, ExprKind::Return(_))
        {
            *last = take(value);
        }
        if value_is_unit_after_let(last, front) {
            stmts.pop();
        }
    }
    normalise_expr(&mut f.body);
}

/// The changes the printer makes inside an expression: a stage of a
/// pipeline `f()`, a call of a name with no arguments, is `f`; the
/// body of a closure or of a `match` arm that is a block of one
/// expression is that expression in braces of its own; the text between
/// two holes of an interpolation is one piece, however the parser
/// happened to cut it; alternatives are flat.
fn normalise_expr(expr: &mut Expr) {
    expr.for_each_expr_mut(&mut |e| match &mut e.kind {
        ExprKind::Pipe(_, stage) => {
            if let ExprKind::Call(callee, args) = &mut stage.kind
                && args.is_empty()
                && matches!(callee.kind, ExprKind::Ident(_) | ExprKind::FieldAccess(..))
            {
                **stage = take(callee);
            }
        }
        ExprKind::Lambda { params, body } => {
            params
                .iter_mut()
                .for_each(|p| flat_alternatives(&mut p.pattern));
            without_own_braces(body);
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                flat_alternatives(&mut arm.pattern);
                without_own_braces(&mut arm.body);
            }
        }
        ExprKind::Block(stmts) => {
            for stmt in stmts {
                if let Stmt::Let { pattern, .. } | Stmt::When { pattern, .. } = stmt {
                    flat_alternatives(pattern);
                }
            }
        }
        ExprKind::StringInterp(parts) => {
            for part in std::mem::take(parts) {
                if let StringPart::Literal(text) = &part {
                    if let Some(StringPart::Literal(joined)) = parts.last_mut() {
                        joined.push_str(text);
                        continue;
                    }
                    if text.is_empty() {
                        continue;
                    }
                }
                parts.push(part);
            }
        }
        ExprKind::RecordCreate { punned, .. } | ExprKind::RecordUpdate { punned, .. } => {
            punned.clear()
        }
        _ => {}
    });
}

/// `expr`, taken out of the tree.
fn take(expr: &mut Expr) -> Expr {
    std::mem::replace(expr, Expr::new(ExprKind::Unit, Span::BUILTIN))
}

/// A body that is a block of one expression made that expression.
fn without_own_braces(body: &mut Expr) {
    while let ExprKind::Block(stmts) = &mut body.kind
        && let [Stmt::Expr(inner)] = stmts.as_mut_slice()
    {
        *body = take(inner);
    }
}

/// The alternatives of each or-pattern in `pattern` made one flat list:
/// `(a | b) | c` is `a | b | c`.
fn flat_alternatives(pattern: &mut Pattern) {
    match &mut pattern.kind {
        PatternKind::Tuple(items) | PatternKind::Constructor { args: items, .. } => {
            items.iter_mut().for_each(flat_alternatives)
        }
        PatternKind::List(items, rest) => items
            .iter_mut()
            .chain(rest.as_deref_mut())
            .for_each(flat_alternatives),
        PatternKind::Record { fields, .. } => {
            (fields.iter_mut()).for_each(|(_, _, sub)| sub.iter_mut().for_each(flat_alternatives))
        }
        PatternKind::Map(entries) => entries
            .iter_mut()
            .for_each(|(_, _, sub)| flat_alternatives(sub)),
        PatternKind::As { pattern, .. } => flat_alternatives(pattern),
        PatternKind::Or(alts) => {
            for mut alt in std::mem::take(alts) {
                flat_alternatives(&mut alt);
                match alt.kind {
                    PatternKind::Or(inner) => alts.extend(inner),
                    _ => alts.push(alt),
                }
            }
        }
        _ => {}
    }
}

/// Whether `value`, the last line of a function's body (behind its
/// `return`, if it has one), is a `()` behind a `let` (the last of
/// `front`). The body's value is `()` with the line and without it, so
/// the printer leaves it out: the checker reads the body the same.
pub(super) fn value_is_unit_after_let(value: &Expr, front: &[Stmt]) -> bool {
    matches!(value.kind, ExprKind::Unit) && matches!(front.last(), Some(Stmt::Let { .. }))
}

/// Whether the body of a function has `()` as its value by its form
/// alone: it is empty, or its last line is a `let`, `()` or `return
/// ()`. No type is needed to know it.
fn unit_by_form(body: &Expr) -> bool {
    let ExprKind::Block(stmts) = &body.kind else {
        return false;
    };
    match stmts.last() {
        None | Some(Stmt::Let { .. }) => true,
        Some(Stmt::Expr(last)) => match &last.kind {
            ExprKind::Unit => true,
            ExprKind::Return(Some(value)) => matches!(value.kind, ExprKind::Unit),
            _ => false,
        },
        Some(_) => false,
    }
}

/// Whether a type names a type variable (a lower-case name: `a`,
/// `List(a)`, `f(Int)`), or `Self`.
fn names_a_variable(ty: &TypeExpr) -> bool {
    match &ty.kind {
        TypeExprKind::Named { module, name, .. } => {
            module.is_none() && !resolve(*name).starts_with(|c: char| c.is_ascii_uppercase())
        }
        TypeExprKind::Generic {
            module, name, args, ..
        } => {
            (module.is_none() && !resolve(*name).starts_with(|c: char| c.is_ascii_uppercase()))
                || args.iter().any(names_a_variable)
        }
        TypeExprKind::Tuple(items) => items.iter().any(names_a_variable),
        TypeExprKind::Function(params, ret) => {
            params.iter().any(names_a_variable) || names_a_variable(ret)
        }
        TypeExprKind::SelfType => true,
    }
}

/// Whether the printer leaves out the `-> ()` of `f`, a function at the
/// top level: it is written, the body has `()` as its value by its form
/// (`unit_by_form`), and leaving it out leaves the checker's reading of
/// the signature as it is. That holds when a parameter has no type
/// (the signature is not complete either way, so the function is
/// checked with its body in both), or when no parameter's type, no
/// `type` parameter and no `where` clause names a type variable (the
/// function's type is `(..) -> ()` with no variable to make general: a
/// complete signature and an incomplete one give the same type, and a
/// recursive call reads it the same). With a variable and every
/// parameter typed, `-> ()` completes the signature, which lets the
/// body call the function at other types (`f(1)` and `f("s")` in `f`'s
/// own body): left out, that program would be refused. The body's
/// value is `()` with `-> ()` and without it, so a `?` or a `return ()`
/// in the body meets the same return type `()` either way. A `return`
/// of another value does not: with `-> ()` it is the error ("expected
/// (), got Int" at the `return`), without it the first such `return`
/// sets the result's type and the error moves to the last line. So
/// `-> ()` stays over a body that has one.
pub(super) fn unit_return_dropped(f: &FnDecl) -> bool {
    let unit = matches!(
        &f.return_type,
        Some(TypeExpr { kind: TypeExprKind::Tuple(items), .. }) if items.is_empty()
    );
    let untyped = (f.params.iter()).any(|p| p.kind == ParamKind::Data && p.ty.is_none());
    let no_variable = f.where_clauses.is_empty()
        && f.params.iter().all(|p| {
            p.kind == ParamKind::Data && p.ty.as_ref().is_some_and(|ty| !names_a_variable(ty))
        });
    unit && !f.is_signature_only
        && unit_by_form(&f.body)
        && (untyped || no_variable)
        && !returns_a_value(&f.body)
}

/// Whether `body` holds a `return` of a value that is not `()` written
/// as such. A `return` in a closure ends the closure, not the function:
/// it is not looked at.
fn returns_a_value(body: &Expr) -> bool {
    crate::compiler::any_expr_outside_closures(
        body,
        &mut |e| matches!(&e.kind, ExprKind::Return(Some(value)) if !matches!(value.kind, ExprKind::Unit)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the oracle says to `output` as the result for `source`.
    fn judge(source: &str, output: &str) -> Result<(), String> {
        let lexed = Lexer::new(FileId::default(), source)
            .tokenize()
            .checked()
            .unwrap();
        let program = Parser::new(lexed.clone(), source).parse_program().unwrap();
        verify(source, lexed, program, output).map_err(|refusal| refusal.message)
    }

    fn refusal(source: &str, output: &str) -> String {
        judge(source, output).expect_err("the result must be refused")
    }

    /// A refusal names a comment, a literal or a line of the result
    /// without quoting it where the text holds an ESC, a BEL or a tab.
    /// FAIL on the base: the message carried the ESC, a terminal reset.
    #[test]
    fn a_refusal_quotes_no_control_character() {
        let source = "fn main() {\n  1 -- a\u{1b}c\n}\n";
        assert_eq!(
            refusal(source, "fn main() {\n  1\n}\n"),
            "the result would lose a comment"
        );
        let message = refusal("let a = \"x\u{7}\"\n", "let a = \"x\\u{7}\"\n");
        assert!(
            message.starts_with("the result would spell a literal in "),
            "{message}"
        );
        assert!(message.ends_with(" another way"), "{message}");
        let message = refusal("fn main() {\n}\n", "fn main() {\n  \"a\t\" @\n}\n");
        assert!(message.ends_with("at line 2 of the result)"), "{message}");
        assert!(!message.contains(['\t', '\u{1b}', '\u{7}']), "{message}");
    }

    /// The two refusals that name a comment of the result only, with no
    /// place in the input, say its line where they cannot quote it. FAIL
    /// on the base: neither a quote nor a place.
    #[test]
    fn a_refusal_that_cannot_quote_a_comment_of_the_result_names_its_line() {
        assert_eq!(
            refusal("fn main() {\n  1\n}\n", "fn main() {\n  1 -- a\u{1b}c\n}\n"),
            "the result would hold a comment the input does not hold, at line 2 of the result"
        );
        let source = "fn f() {\n  1\n}\n\nfn g() {\n  2 -- a\u{1b}c\n}\n";
        let output = "fn f() {\n  1 -- a\u{1b}c\n}\n\nfn g() {\n  2\n}\n";
        let message = refusal(source, output);
        assert!(
            message.starts_with("the result would move a comment "),
            "{message}"
        );
        assert!(message.ends_with(", at line 2 of the result"), "{message}");
    }

    #[test]
    fn a_result_that_only_differs_in_layout_passes() {
        let source = "fn main() { -- entry\n  f((1), [2, 3,],)\n}\n";
        let output = "fn main() { -- entry\n  f(\n    1,\n    [2, 3],\n  )\n}\n";
        assert_eq!(judge(source, output), Ok(()));
    }

    #[test]
    fn a_result_that_does_not_parse_is_refused() {
        let message = refusal("fn main() {\n  let _ = 1\n}\n", "fn main() {\n  (1\n}\n");
        assert!(message.contains("would not parse"), "{message}");
        assert!(message.contains("line 3 of the result"), "{message}");
    }

    #[test]
    fn a_result_with_another_tree_is_refused() {
        let message = refusal(
            "fn main() {\n  let _ = (1 + 2) * 3\n}\n",
            "fn main() {\n  let _ = 1 + 2 * 3\n}\n",
        );
        assert!(
            message.contains("function `main` would not stay as written"),
            "{message}"
        );
        // Braces are part of the tree: a block is not its expression.
        let message = refusal("fn f() {\n  { 1 }\n}\n", "fn f() {\n  1\n}\n");
        assert!(message.contains("function `f`"), "{message}");
        // So is the order of `where` bounds.
        let message = refusal(
            "fn f(x: a) where a: A + B {\n}\n",
            "fn f(x: a) where a: B + A {\n}\n",
        );
        assert!(message.contains("function `f`"), "{message}");
    }

    #[test]
    fn a_lost_or_new_comment_is_refused() {
        let message = refusal(
            "fn main() {\n  let _ = 1 -- one\n}\n",
            "fn main() {\n  let _ = 1\n}\n",
        );
        assert!(message.contains("lose the comment `-- one`"), "{message}");
        let message = refusal(
            "fn main() {\n  let _ = 1 {- a -}\n}\n",
            "fn main() {\n  let _ = 1 {- a -} {- a -}\n}\n",
        );
        assert!(message.contains("hold the comment `{- a -}`"), "{message}");
        // The white space in a comment and around it is not compared.
        assert_eq!(
            judge(
                "fn main() {\n  let _ = 1 --   one   \n}\n",
                "fn main() {\n  let _ = 1 -- one\n}\n"
            ),
            Ok(())
        );
    }

    #[test]
    fn comments_that_change_their_order_or_their_declaration_are_refused() {
        let message = refusal(
            "fn main() {\n  -- a\n  let _ = 1 -- b\n}\n",
            "fn main() {\n  let _ = 1 -- b\n  -- a\n}\n",
        );
        assert!(
            message.contains("move the comment `-- a` of function `main`"),
            "{message}"
        );
        let message = refusal(
            "fn f() {\n  1\n}\n-- about g\nfn g() {\n  2\n}\n",
            "fn f() {\n  1 -- about g\n}\nfn g() {\n  2\n}\n",
        );
        assert!(message.contains("`-- about g`"), "{message}");
    }

    #[test]
    fn the_header_stays_on_top() {
        // The comment lines that start the file do not go with the
        // import under them.
        let source = "-- cmd: check\n-- exit: 0\nimport b\nimport a\n";
        let message = refusal(source, "import a\n-- cmd: check\n-- exit: 0\nimport b\n");
        assert!(message.contains("the top of the file"), "{message}");
        assert_eq!(
            judge(source, "-- cmd: check\n-- exit: 0\n\nimport a\nimport b\n"),
            Ok(())
        );
        // Nor does a comment join them.
        let message = refusal(
            "-- header\n\n-- about f\nfn f() {\n}\n",
            "-- header\n-- about f\nfn f() {\n}\n",
        );
        assert!(message.contains("the top of the file"), "{message}");
    }

    #[test]
    fn a_refusal_names_a_literal_by_its_first_line() {
        // A message is one line: a triple-quoted string is named by the
        // start of its first line.
        assert_eq!(
            excerpt("\"\"\"\r\n  a\r\n  \"\"\"").as_deref(),
            Some("\"\"\"...")
        );
        assert_eq!(excerpt("0x10").as_deref(), Some("0x10"));
        // A lone CR ends the line too; a text with a tab, an ESC or a
        // character that shows nothing is not quoted at all.
        assert_eq!(excerpt("-- a\rb").as_deref(), Some("-- a..."));
        for text in [
            "-- a\tb",
            "-- a\u{1b}c",
            "\"a\u{7}\"",
            "-- a\u{200b}b",
            "-- a\u{7f}",
        ] {
            assert_eq!(excerpt(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_literal_spelled_another_way_is_refused() {
        for (source, output) in [
            ("let a = 0xFF\n", "let a = 255\n"),
            ("let a = 1_000\n", "let a = 1000\n"),
            ("let a = 1.50\n", "let a = 1.5\n"),
            ("let a = \"x\\ty\"\n", "let a = \"x\ty\"\n"),
            ("let a = \"\"\"x\"\"\"\n", "let a = \"x\"\n"),
            ("let a = \"x{b}\\n\"\n", "let a = \"x{b}\n\"\n"),
            (
                "fn f(x) {\n  match x {\n    0x10 -> 1\n    _ -> 0\n  }\n}\n",
                "fn f(x) {\n  match x {\n    16 -> 1\n    _ -> 0\n  }\n}\n",
            ),
        ] {
            let message = refusal(source, output);
            assert!(message.contains("another way"), "{source:?}: {message}");
        }
    }

    #[test]
    fn a_comment_that_is_detached_from_its_declaration_or_attached_to_it_is_refused() {
        let attached = "fn f() {\n}\n\n-- Adds one.\nfn inc(x) {\n  x + 1\n}\n";
        let detached = "fn f() {\n}\n\n-- Adds one.\n\nfn inc(x) {\n  x + 1\n}\n";
        for (source, output) in [(attached, detached), (detached, attached)] {
            let message = refusal(source, output);
            assert!(message.contains("onto or away from"), "{message}");
            assert!(message.contains("function `inc`"), "{message}");
        }
        // A method in a trait has its documentation too.
        let message = refusal(
            "trait T {\n  -- doc\n  fn f(self) -> Int\n}\n",
            "trait T {\n  -- doc\n\n  fn f(self) -> Int\n}\n",
        );
        assert!(message.contains("trait `T`"), "{message}");
    }

    #[test]
    fn a_changed_declaration_is_refused() {
        // `pub` dropped.
        let message = refusal("pub fn f() {\n}\n", "fn f() {\n}\n");
        assert!(message.contains("function `f`"), "{message}");
        // `opaque` dropped.
        let message = refusal(
            "pub opaque type E { addr: String }\n",
            "pub type E { addr: String }\n",
        );
        assert!(message.contains("type `E`"), "{message}");
        // Another operator.
        let message = refusal("fn f() {\n  1 + 2\n}\n", "fn f() {\n  1 - 2\n}\n");
        assert!(message.contains("function `f`"), "{message}");
        // A declaration lost, and one gained.
        let message = refusal("fn f() {\n}\nfn g() {\n}\n", "fn f() {\n}\n");
        assert!(message.contains("function `g`"), "{message}");
        let message = refusal("fn f() {\n}\n", "fn f() {\n}\nfn g() {\n}\n");
        assert!(message.contains("it would hold function `g`"), "{message}");
    }

    #[test]
    fn imports_may_be_sorted_and_take_their_comments_along() {
        let source = "-- header\n\nimport b -- second\n-- about a\nimport a\nfn main() {\n}\n";
        let sorted = "-- header\n\n-- about a\nimport a\nimport b -- second\n\nfn main() {\n}\n";
        assert_eq!(judge(source, sorted), Ok(()));
        // A comment that goes to another import is refused.
        let swapped = "-- header\n\nimport a\n-- about a\nimport b -- second\n\nfn main() {\n}\n";
        let message = refusal(source, swapped);
        assert!(message.contains("move a comment away from"), "{message}");
        // Other declarations keep their order.
        let message = refusal("fn f() {\n}\nfn g() {\n}\n", "fn g() {\n}\n\nfn f() {\n}\n");
        assert!(message.contains("function `f`"), "{message}");
    }

    #[test]
    fn alternatives_in_parentheses_are_the_same_flat_list() {
        let source = "fn f(x) {\n  match x {\n    (1 | 2) | 3 -> 1\n    _ -> 0\n  }\n}\n";
        let output = "fn f(x) {\n  match x {\n    1 | 2 | 3 -> 1\n    _ -> 0\n  }\n}\n";
        assert_eq!(judge(source, output), Ok(()));
    }

    #[test]
    fn a_body_that_is_a_block_of_one_expression_is_that_expression() {
        let arms = |one: &str, rest: &str| {
            format!("fn f(x) {{\n  match x {{\n    1 -> {one}\n    _ -> {rest}\n  }}\n}}\n")
        };
        assert_eq!(judge(&arms("{ { x } }", "{ 0 }"), &arms("x", "0")), Ok(()));
        let closure = |body: &str| format!("fn f() {{\n  {{ x -> {body} }}\n}}\n");
        assert_eq!(judge(&closure("{ { x } }"), &closure("x")), Ok(()));
        // A block of statements, of one that is no expression, or of
        // nothing is not an expression in braces.
        for (block, other) in [
            ("{\n      x\n      x\n    }", "x"),
            ("{\n      let y = x\n    }", "x"),
            ("{}", "()"),
        ] {
            let message = refusal(&arms(block, "0"), &arms(other, "0"));
            assert!(message.contains("function `f`"), "{block}: {message}");
        }
        // The braces do not go anywhere else: a statement, an operand.
        let message = refusal(&arms("f({ x })", "0"), &arms("f(x)", "0"));
        assert!(message.contains("function `f`"), "{message}");
    }

    /// `-> ()` of a function at the top level whose body is `()` by its
    /// form and whose signature has no type variable is compared as
    /// none, and a last line `()` behind a `let` as nothing. Nothing else
    /// is: `-> ()` with a body that ends in a call, with a type variable,
    /// on a method; a `()` behind anything but a `let`.
    #[test]
    fn a_unit_return_and_a_unit_after_let_are_left_out_where_the_form_shows_it() {
        let ok = |before: &str, after: &str| assert_eq!(judge(before, after), Ok(()), "{before}");
        ok("fn f() -> () {}\n", "fn f() {}\n");
        ok(
            "fn f() -> () {\n  let x = 1\n}\n",
            "fn f() {\n  let x = 1\n}\n",
        );
        ok(
            "fn f(x: Int) -> () {\n  g()\n  ()\n}\n",
            "fn f(x: Int) {\n  g()\n  ()\n}\n",
        );
        ok(
            "fn f(x, y: a) -> () {\n  ()\n}\n",
            "fn f(x, y: a) {\n  ()\n}\n",
        );
        ok(
            "fn f() -> () {\n  let x = 1\n  ()\n}\n",
            "fn f() {\n  let x = 1\n}\n",
        );
        ok(
            "fn f() {\n  let x = 1\n  return ()\n}\n",
            "fn f() {\n  let x = 1\n}\n",
        );
        // (A `return` in a closure ends the closure: the function's
        // `-> ()` is left out as without it.)
        ok(
            "fn f(n: Int) -> () {\n  let g = { x -> return 5 }\n  ()\n}\n",
            "fn f(n: Int) {\n  let g = { x -> return 5 }\n}\n",
        );
        for (before, after) in [
            ("fn f() -> () {\n  g()\n}\n", "fn f() {\n  g()\n}\n"),
            ("fn f(x: a) -> () {\n  ()\n}\n", "fn f(x: a) {\n  ()\n}\n"),
            (
                "fn f(type t) -> () {\n  ()\n}\n",
                "fn f(type t) {\n  ()\n}\n",
            ),
            (
                "fn f(x: Int) -> () where a: D {\n  ()\n}\n",
                "fn f(x: Int) where a: D {\n  ()\n}\n",
            ),
            ("fn f() {\n  g()\n  ()\n}\n", "fn f() {\n  g()\n}\n"),
            // (A `return` of a value: without `-> ()` it sets the
            // result's type, and the error moves.)
            (
                "fn f(n: Int) -> () {\n  match n {\n    0 -> return 5\n    _ -> ()\n  }\n  ()\n}\n",
                "fn f(n: Int) {\n  match n {\n    0 -> return 5\n    _ -> ()\n  }\n  ()\n}\n",
            ),
            (
                "fn f() -> () {\n  let x = return 5\n}\n",
                "fn f() {\n  let x = return 5\n}\n",
            ),
        ] {
            let message = refusal(before, after);
            assert!(message.contains("function `f`"), "{before}: {message}");
        }
        let method =
            |ret: &str| format!("trait T for Int {{\n  fn m(self){ret} {{\n    ()\n  }}\n}}\n");
        assert!(judge(&method(" -> ()"), &method("")).is_err());
    }

    /// `xs |> f()` is compared as `xs |> f`, and a `return` on a
    /// function's last line as its value: the printer writes them so.
    /// Nothing else is: a call of a call, a `return` elsewhere.
    #[test]
    fn an_empty_stage_call_and_a_last_return_are_their_short_forms() {
        let body = |text: &str| format!("fn f(xs) {{\n  {text}\n}}\n");
        assert_eq!(judge(&body("xs |> g()"), &body("xs |> g")), Ok(()));
        assert_eq!(judge(&body("xs |> m.g()"), &body("xs |> m.g")), Ok(()));
        assert_eq!(judge(&body("return xs"), &body("xs")), Ok(()));
        let lines = |a: &str, b: &str| format!("fn f(xs) {{\n  {a}\n  {b}\n}}\n");
        assert_eq!(
            judge(&lines("g(xs)", "return xs"), &lines("g(xs)", "xs")),
            Ok(())
        );
        for (before, after) in [
            (body("xs |> g()()"), body("xs |> g()")),
            (body("g()"), body("g")),
            (lines("return xs", "g(xs)"), lines("xs", "g(xs)")),
            (body("{ -> return xs }"), body("{ -> xs }")),
        ] {
            let message = refusal(&before, &after);
            assert!(message.contains("function `f`"), "{before}: {message}");
        }
    }
}
