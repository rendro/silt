use crate::ast::*;
use crate::diagnostic::{Code, Diagnostic};
use crate::intern::{self, Symbol};
use crate::lexer::{Comment, CommentKind, Lexed, MAX_SYNTAX_ERRORS, Tok, Token};
use crate::source::Span;
use std::collections::HashSet;

type Result<T> = std::result::Result<T, Diagnostic>;

// ── Doc comments ─────────────────────────────────────────────────────
//
// The comments directly above a declaration (and above a trait's or an
// impl's method) are its documentation, which hover, completion and
// signature help show as Markdown. They are the comments the lexer
// attached to the declaration's first token.

/// The documentation in `comments`, the comments in front of a
/// declaration's first token, which stands `newlines_before` line breaks
/// behind the last of them; `starts_file`: nothing stands in front of
/// the first comment.
///
/// It is the last block of comments above the declaration's line: the
/// block starts at a comment that starts a line, holds the comments that
/// follow it on its line and on the next lines without an empty line
/// between, and ends one line break above the declaration's line. A
/// comment on the declaration's own line (`{- note -} fn f()`) is not
/// part of it and does not cut it off. Their texts are joined line by
/// line: a `--` comment without the `--` and one space, a block without
/// its delimiters and without an empty first and last line; two
/// comments on one line give two lines, as they do once `silt fmt` has
/// put each on a line of its own. The indentation the lines share is
/// taken off.
fn doc_of(
    comments: &[Comment],
    newlines_before: u8,
    starts_file: bool,
    source: &str,
) -> Option<String> {
    // How many line breaks stand behind comment `k`.
    let breaks_behind = |k: usize| match comments.get(k + 1) {
        Some(next) => next.newlines_before,
        None => newlines_before,
    };
    // The comments on the declaration's own line are not documentation.
    let mut end = comments.len();
    while end > 0 && breaks_behind(end - 1) == 0 {
        end -= 1;
    }
    if end == 0 || breaks_behind(end - 1) != 1 {
        return None;
    }
    let mut first = end - 1;
    while first > 0 && breaks_behind(first - 1) <= 1 {
        first -= 1;
    }
    // A comment behind code on its line belongs to that code.
    let starts_line = |k: usize| comments[k].newlines_before > 0 || (k == 0 && starts_file);
    while first < end && !starts_line(first) {
        first += 1;
    }
    if first == end {
        return None;
    }
    let mut lines: Vec<&str> = Vec::new();
    for comment in &comments[first..end] {
        let text = comment.text(source);
        match comment.kind {
            CommentKind::Line => {
                let text = text.strip_prefix("--").unwrap_or(text);
                lines.push(text.strip_prefix(' ').unwrap_or(text));
            }
            CommentKind::Block => {
                let inner = text.strip_prefix("{-").unwrap_or(text);
                let inner = inner.strip_suffix("-}").unwrap_or(inner);
                let mut block: Vec<&str> = inner.split('\n').collect();
                if block.first().is_some_and(|line| line.trim().is_empty()) {
                    block.remove(0);
                }
                if block.last().is_some_and(|line| line.trim().is_empty()) {
                    block.pop();
                }
                lines.extend(block);
            }
        }
    }
    let indent_of = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    let indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| indent_of(line))
        .min()
        .unwrap_or(0);
    let dedented: Vec<&str> = lines
        .iter()
        .map(|line| match line.trim().is_empty() {
            true => "",
            false => line[indent..].trim_end_matches('\r'),
        })
        .collect();
    Some(dedented.join("\n"))
}

/// The doc comment that the comments of `text`, which holds nothing
/// else, give a declaration on the line right after it: the text a
/// REPL input of comments gives the next input's declaration.
#[cfg(feature = "repl")]
pub(crate) fn doc_above(text: &str) -> Option<String> {
    let lexed = crate::lexer::Lexer::new(crate::source::FileId::default(), text).tokenize();
    doc_of(&lexed.comments, 1, true, text)
}

// ── Top-level names ──────────────────────────────────────────────────

/// The names a top-level declaration binds, each with the span to report
/// it at and a word for the kind of declaration.
pub(crate) fn top_level_binders(decl: &Decl) -> Vec<(Symbol, Span, &'static str)> {
    match decl {
        // A recovery stub stands in for a broken declaration the user is
        // still fixing; it binds nothing of its own.
        Decl::Fn(f) if f.is_recovery_stub => Vec::new(),
        Decl::Fn(f) => vec![(f.name, f.name_span, "function")],
        Decl::Type(t) => vec![(t.name, t.name_span, "type")],
        Decl::Trait(t) => vec![(t.name, t.name_span, "trait")],
        Decl::TraitImpl(_) => Vec::new(),
        Decl::Import(target, span) => match target {
            ImportTarget::Module(m) => vec![(*m, *span, "import")],
            ImportTarget::Items(_, items) => items
                .iter()
                .map(|(item, item_span)| (*item, *item_span, "import"))
                .collect(),
            ImportTarget::Alias(_, alias, alias_span) => vec![(*alias, *alias_span, "import")],
        },
        Decl::Let { pattern, .. } => {
            // (A shorthand field `{ x }` at the span of its record
            // pattern.)
            let mut names = Vec::new();
            pattern.for_each_binder(&mut |name, _, binder| {
                names.push((name, binder.span, "let binding"));
            });
            names
        }
    }
}

/// One error for every top-level name bound a second time. A top-level
/// name is bound once: two imports of the same name, an import and a
/// declaration, or two declarations may not share it, so which one a use
/// refers to never depends on their order. (Shadowing inside a function
/// body is unaffected.) Items of two `import m.{ ... }` lines are left
/// to the resolver: they are one binding when they name one definition.
///
/// Of two declarations that bind one name, the first is the one `silt
/// fmt` writes first (`ast::decls_as_formatted`: the imports in their
/// one order, then the others as written), and the other is the error:
/// the same declaration is blamed in whatever order the import lines
/// are written and wherever an import stands in the file. (`silt fmt`
/// does not format a file with such an error.)
///
/// Returns the first `keep` of the errors, and how many more there are.
fn top_level_name_errors(decls: &[Decl], keep: usize) -> (Vec<Diagnostic>, usize) {
    // (The last: the declaration, where it is an `import m.{ ... }`.)
    let mut first: std::collections::HashMap<Symbol, (Span, &'static str, Option<usize>)> =
        std::collections::HashMap::new();
    let mut errors = Vec::new();
    let mut more = 0;
    for (at, decl) in decls_as_formatted(decls).into_iter().enumerate() {
        let items = matches!(decl, Decl::Import(ImportTarget::Items(..), _)).then_some(at);
        for (name, span, kind) in top_level_binders(decl) {
            if intern::resolve(name) == "_" {
                continue;
            }
            match first.get(&name) {
                Some(&(_, _, Some(other))) if items.is_some_and(|at| at != other) => {}
                Some(_) if errors.len() >= keep => more += 1,
                Some(&(first_span, _, Some(_))) if items.is_some() => errors.push(
                    Diagnostic::error(
                        Code::DuplicateTopLevel,
                        span,
                        format!("'{name}' stands twice in this import: write it once"),
                    )
                    .with_label(first_span, "first written here"),
                ),
                Some(&(first_span, first_kind, _)) => errors.push(
                    Diagnostic::error(
                        Code::DuplicateTopLevel,
                        span,
                        format!(
                            "'{name}' is bound twice at the top level: by the {first_kind} \
                             and by the {kind} here"
                        ),
                    )
                    .with_label(first_span, format!("first bound here, by the {first_kind}"))
                    .with_note("a top-level name can be bound only once"),
                ),
                None => {
                    first.insert(name, (span, kind, items));
                }
            }
        }
    }
    (errors, more)
}

// ── Parser ───────────────────────────────────────────────────────────

const MAX_DEPTH: usize = 128;

/// Upper bound on the number of operations one expression tree may chain
/// or nest (see `Parser::expr_height`). Every operator, pipe, call, index,
/// field access, record update and ascription is one operation; a method
/// call `x.f()` is two (a field access and a call).
///
/// `MAX_DEPTH` bounds the parser's own recursion. It does not bound the
/// tree: the operator loop in `parse_expr_bp_inner` builds `a + b + c + ...`,
/// `x |> f |> g`, `f()()()` and `a.b.c` iteratively, one tree level per
/// link, and every later pass (typechecker, compiler, formatter) recurses
/// once per level.
///
/// How the value is chosen. All checking and compiling runs on the
/// `silt-main` thread, which reserves 256 MiB of stack. In a debug build
/// the most expensive pass spends about 40 KiB of stack per tree level
/// (operator, pipe, call and field chains all overflow between 6,000 and
/// 7,000 levels); 80 KiB is the pessimistic figure. Statement blocks,
/// lambdas and loops add up to three levels per nesting step that this
/// count does not see, at most 3 * `MAX_DEPTH` = 384. The worst accepted
/// tree is therefore 2,048 operations over one operand plus 384 levels:
/// about 95 MiB at the measured cost and 190 MiB at the pessimistic one,
/// both inside the reserve.
const MAX_EXPR_OPERATIONS: usize = 2048;

/// Where the parser found what it cannot read, for the hints of
/// [`Parser::foreign_syntax`]: at the start of a declaration, of an
/// expression, of a pattern, in place of a token it expected, in a
/// comma-separated list (named as its error names it), or behind a
/// complete statement on its line.
#[derive(Clone, Copy, PartialEq)]
enum Foreign<'a> {
    Decl,
    Expr,
    Pattern,
    Expect(&'a Token),
    List(&'a str),
    NextStatement,
}

/// The names of some comma-separated lists, for their errors and for the
/// hints that belong to one of them.
const CALL_ARGUMENTS: &str = "function call argument list";
const FN_PARAMETERS: &str = "function parameter list";
const RECORD_TYPE: &str = "record type";

/// The error for an `if`, wherever one is met: silt branches on a
/// condition with a `match` without a scrutinee, and the help shows its
/// shape.
pub(crate) const NO_IF: &str =
    "silt has no `if`; a `match` without a scrutinee branches on conditions";
/// The help of a line that starts with `+` behind a line that ends a
/// value.
const LINE_START_PLUS: &str =
    "a line cannot start with `+`; to add to the line above, end that line with the `+`";
/// The errors of `const x = 1` and `var x = 1`.
const NO_CONST: &str = "silt has no `const`: a constant is `let x = 1`";
const NO_VAR: &str = "silt has no `var`: a name is bound by `let x = 1`, and never changes";
/// The error of a `++`, an operator of other languages.
const NO_PLUS_PLUS: &str = "silt has no `++`: write `x + 1`, `list.concat(xs, ys)` for two lists and \
     `\"{a}{b}\"` for two strings";

/// The hint for `while` or `for`, a loop of another language.
pub(crate) const NO_WHILE_FOR: &str = "silt has no `while` or `for`: `list.each` and `list.fold` go over a \
     list or a range, and a function that calls itself repeats";
/// The hint for `loop`, a keyword of another language.
pub(crate) const NO_LOOP: &str = "silt has no `loop`: a function that calls itself repeats, and \
     `list.each` and `list.fold` go over a list or a range";
/// The hint for `break` or `continue`.
pub(crate) const NO_BREAK: &str =
    "silt has no `break` or `continue`: return early, or restructure the recursion";
pub(crate) const NO_IF_HELP: &str = "write `match {`, then one `condition -> value` arm per \
     line, and last `_ -> value` for when no condition is true";

/// The help of braces of fields where a pattern starts: a record pattern
/// names its type.
const RECORD_PATTERN_HELP: &str =
    "a record pattern starts with the name of its type: `P { x, .. }`";

/// The help of the error of `t.0`: a tuple is taken apart where it is
/// bound, and a closure's parameter is such a place.
pub(crate) const TUPLE_INDEX_HELP: &str =
    "or take the tuple apart where it is bound, as in a closure's parameter: `{ (a, b) -> ... }`";

/// The fields of a record literal or update, and those of them written
/// without a value (see `ExprKind::RecordCreate`).
type RecordFields = (Vec<(Symbol, Expr)>, Vec<Symbol>);

/// Parser context for "an expression that is followed by a block": a
/// `match` scrutinee. Inside one, a `{` that directly follows an
/// expression may be the block of the header rather than a trailing
/// closure or a record literal.
///
/// The context only applies to tokens at the header's own delimiter depth
/// (`depth`). Inside parentheses, brackets, braces or a string
/// interpolation the `{` cannot be the header's block, so the ordinary
/// expression rules apply there.
#[derive(Debug, Clone, Copy)]
struct BlockHeader {
    /// Delimiter depth (see `Parser::delim_depth`) of the first token of
    /// the header expression.
    depth: i32,
    /// True while the right operand of a `|>` in the header is parsed.
    in_pipe_rhs: bool,
    /// The header stands in another header at its depth, or in the
    /// value of a `when`: `match match f(x) { a -> 1 } { b -> 2 }`, where
    /// the `{` behind the inner match's arms opens the outer one's, and
    /// `when let 2 = match f(x) { a -> a } { b -> b } else {`, where the
    /// braces behind the arms are a closure given to the match's value.
    /// Such a match keeps that reading.
    nested: bool,
}

/// How a comma-separated list ends (see `Parser::comma_list`).
#[derive(Clone, Copy)]
enum ListEnd<'t> {
    /// At its closing delimiter, which `comma_list` consumes: `)`, `]`
    /// or `}`.
    Close(&'t Token),
    /// In front of the token that follows the list, which is left for
    /// the caller: the `->` after closure parameters.
    Before(&'t Token),
    /// As `Before`, for a list that may also end with its last element:
    /// the `where` clauses of a function, whose body `{` is missing in a
    /// trait's method signature.
    BeforeOrNothing(&'t Token),
}

impl<'t> ListEnd<'t> {
    fn token(self) -> &'t Token {
        match self {
            ListEnd::Close(token) | ListEnd::Before(token) | ListEnd::BeforeOrNothing(token) => {
                token
            }
        }
    }
}

pub struct Parser<'src> {
    tokens: Vec<Tok>,
    /// The text the tokens came from, for the line numbers some messages
    /// name and for doc comments. Borrowed: the source map that holds the
    /// file owns the text and its line table.
    source: &'src str,
    /// For each token, the number of delimiters that are open before it:
    /// `(`, `[`, `{`, `#{`, `#[` and the start of a string interpolation
    /// open one, their closers close one. A closer has the depth of the
    /// tokens it encloses.
    delim_depth: Vec<i32>,
    /// For each token, whether it starts a line: a line break stands
    /// between the token before it and this one (see
    /// `Lexed::line_break_before`). The end of the file starts none.
    starts_line: Vec<bool>,
    pos: usize,
    /// How many function and closure bodies the current token is in.
    bodies: usize,
    /// The name of the declared function whose body the current token
    /// is in, and the body's `{`.
    fn_body: Option<(Symbol, Span)>,
    /// The innermost "expression followed by a block" header being
    /// parsed, if any.
    header: Option<BlockHeader>,
    /// Operations on the longest path of the expression that is being
    /// parsed: the height of its tallest operand plus one per operation
    /// already chained onto it. A bare operand is 0; `a + b + c` and
    /// `x.f` count one per operator or access. `parse_expr_bp` saves and
    /// resets it on entry and folds the finished expression's height,
    /// plus one for the nesting, into the enclosing one on exit, so a
    /// nested expression (a call argument, a list element, a
    /// parenthesised group) counts one more than its operations: the
    /// count errs on the high side. Checked against
    /// `MAX_EXPR_OPERATIONS` by `check_expr_height`.
    expr_height: usize,
    /// The program's `StatementMarks`.
    statements: StatementMarks,
    errors: Vec<Diagnostic>,
    /// What the lexer found wrong with the text; reported with the
    /// parser's own errors.
    lex_errors: Vec<Diagnostic>,
    /// Where the semicolons of the text stand (`Lexed::semicolons`).
    semicolons: Vec<u32>,
    /// The errors that are counted and not kept: the lexer's
    /// (`Lexed::more_errors`), and the parser's own behind its first
    /// `MAX_SYNTAX_ERRORS`.
    more_errors: usize,
    /// Whether the text ends inside an unclosed string or comment
    /// (`Lexed::is_cut_short`): only the lexer's first error is reported
    /// then.
    cut_short: bool,
    /// What was read of the header of the function declaration that
    /// failed last, behind its name: it stands in for the function (see
    /// `parse_fn_decl`).
    fn_stub: Option<FnDecl>,
    /// Whether the function declaration that failed last failed in its
    /// body: the header that `fn_stub` holds is whole.
    fn_header_whole: bool,
    /// Whether a declaration (or a REPL entry's statements) failed and
    /// was skipped: the program is not all of the text.
    skipped: bool,
    /// The names that the declarations which failed would have bound
    /// (`Program::unknown`).
    unknown: Vec<Symbol>,
    /// The impls refused at a trait name in lower case
    /// (`Program::refused_impls`).
    refused_impls: Vec<RefusedImpl>,
    depth: usize,
    /// How many of the `depth` levels are patterns.
    pattern_depth: usize,
    /// The comments of the source, when the parser is asked to attach
    /// documentation (see `with_docs`): each top-level declaration and
    /// each trait or impl method gets its `doc` from the comments in
    /// front of its first token. `None` leaves every `doc` empty: only
    /// the language server reads them.
    docs: Option<Vec<Comment>>,
    /// The comments the lexer found, kept for `with_docs`.
    comments: Vec<Comment>,
    /// Whether the text is a host module's declarations (`for_host`):
    /// all public, so `opaque type` is written without `pub`.
    host: bool,
    /// Of a REPL entry, the name of the function that holds its
    /// statements (see `parse_cell`).
    cell: Option<Symbol>,
    /// The depth of the value of the `when` being parsed (see
    /// `parse_when_value`).
    when_value_depth: Option<i32>,
    /// Whether a function at the top level may be a header with no
    /// body: the signatures of a host module, and the builtin registry
    /// (see `with_signatures`).
    signatures: bool,
    /// Where each type of the file with parameters is declared, by its
    /// name: the index of the `type` of its first `type Name(`. Taken
    /// on first use (`declared_type_params`).
    type_decls: std::cell::OnceCell<std::collections::HashMap<Symbol, usize>>,
    /// How often each name stands in the file's tokens. Taken on first
    /// use (`file_names`).
    file_names: std::cell::OnceCell<std::collections::HashMap<Symbol, usize>>,
    /// Each name a pattern binds, in source order, and whether its
    /// pattern is the bare name of a `let` or a parameter, which may
    /// take a type (`simply_bound`).
    binders: Vec<(Symbol, bool)>,
}

/// Where a function header is parsed, which says whether it may stand
/// without a body.
#[derive(Clone, Copy, PartialEq)]
enum FnBody {
    /// A method of a trait declaration, or a signature (see
    /// `Parser::with_signatures`): the body may be left out.
    Optional,
    /// A function at the top level of a file.
    Needed,
    /// A method of an impl, which stands in for the trait's default.
    NeededInImpl,
}

/// The braces that are open behind `kind`, of `open` before it.
fn braces_behind(open: usize, kind: &Token) -> usize {
    match kind {
        Token::LBrace | Token::HashBrace => open + 1,
        Token::RBrace => open.saturating_sub(1),
        _ => open,
    }
}

/// Delimiter depth before each token; see `Parser::delim_depth`.
fn delimiter_depths(tokens: &[Tok]) -> Vec<i32> {
    let mut depths = Vec::with_capacity(tokens.len());
    let mut depth: i32 = 0;
    for tok in tokens {
        depths.push(depth);
        match tok.kind {
            Token::StringStart(_) => depth += 1,
            Token::StringEnd(_) => depth -= 1,
            ref kind if kind.opens_bracket() => depth += 1,
            ref kind if kind.closes_bracket() => depth -= 1,
            _ => {}
        }
    }
    depths
}

impl<'src> Parser<'src> {
    /// A parser for `lexed`, the tokens of `source`.
    pub fn new(lexed: Lexed, source: &'src str) -> Self {
        let starts_line = lexed
            .tokens
            .iter()
            .map(|tok| tok.kind != Token::Eof && lexed.line_break_before(tok))
            .collect();
        let cut_short = lexed.is_cut_short();
        let tokens = lexed.tokens;
        let delim_depth = delimiter_depths(&tokens);
        Self {
            comments: lexed.comments,
            semicolons: lexed.semicolons,
            lex_errors: lexed.errors,
            more_errors: lexed.more_errors,
            cut_short,
            fn_stub: None,
            fn_header_whole: false,
            skipped: false,
            unknown: Vec::new(),
            refused_impls: Vec::new(),
            tokens,
            delim_depth,
            starts_line,
            source,
            pos: 0,
            bodies: 0,
            fn_body: None,
            header: None,
            expr_height: 0,
            statements: StatementMarks::default(),
            errors: Vec::new(),
            depth: 0,
            pattern_depth: 0,
            docs: None,
            host: false,
            cell: None,
            signatures: false,
            when_value_depth: None,
            type_decls: std::cell::OnceCell::new(),
            file_names: std::cell::OnceCell::new(),
            binders: Vec::new(),
        }
    }

    /// Parse a host module's declarations: everything in one is public,
    /// and an opaque type is written `opaque type` (docs/ffi.md).
    pub(crate) fn for_host(mut self) -> Self {
        self.host = true;
        self
    }

    /// Also attach documentation: each top-level declaration (and each
    /// trait or impl method) gets its `doc` from the comments directly
    /// above it.
    pub fn with_docs(mut self) -> Self {
        self.docs = Some(std::mem::take(&mut self.comments));
        self
    }

    /// Read a function at the top level that has no body as a
    /// signature: the text is a host module's signatures, or the builtin
    /// registry. Anywhere else only a trait declaration's methods may
    /// leave out the body.
    pub(crate) fn with_signatures(mut self) -> Self {
        self.signatures = true;
        self
    }

    /// How the body of a function at the top level is read.
    fn top_level_body(&self) -> FnBody {
        if self.signatures {
            FnBody::Optional
        } else {
            FnBody::Needed
        }
    }

    /// Parse a REPL entry: declarations, parsed as a file's are, then
    /// statements, parsed as a function body is, and given as the body of
    /// a function named `wrapper` (a name no program can write), whose
    /// value the REPL shows. Either can be missing. The statements start
    /// at the first line that starts no declaration, and are the rest of
    /// the entry. Two items on one line get "each statement must start on
    /// its own line".
    pub(crate) fn parse_cell(&mut self, wrapper: Symbol) -> (Program, Vec<Diagnostic>) {
        self.cell = Some(wrapper);
        if self.decl_starts_at(self.pos) {
            return self.parse_program_recovering();
        }
        let statements = self.parse_cell_statements(wrapper);
        self.finish(statements.into_iter().collect())
    }

    /// The statements of a REPL entry, from the current token to its end
    /// (see `parse_cell`); none, with the error reported, if they do not
    /// parse.
    fn parse_cell_statements(&mut self, wrapper: Symbol) -> Option<Decl> {
        let (first, start) = (self.pos, self.span());
        let stmts = match self.parse_stmt_list(&Token::Eof) {
            Ok(stmts) => stmts,
            Err(e) => {
                self.skipped = true;
                self.report(first..self.tokens.len(), e);
                return None;
            }
        };
        let span = self.close(start);
        let body = Expr::new(ExprKind::Block(stmts), span);
        Some(Decl::Fn(FnDecl {
            name: wrapper,
            params: Vec::new(),
            return_type: None,
            where_clauses: Vec::new(),
            body,
            is_pub: false,
            deep: None,
            span,
            name_span: span,
            is_recovery_stub: false,
            is_signature_only: false,
            doc: None,
        }))
    }

    /// Delimiter depth of the token at `index` (see `delim_depth`).
    fn delim_depth_at(&self, index: usize) -> i32 {
        self.delim_depth.get(index).copied().unwrap_or(0)
    }

    /// The header context that governs the current token: the innermost
    /// header, provided the current token sits at that header's own
    /// delimiter depth. `None` outside any header and inside any
    /// delimiters nested in one.
    fn header_here(&self) -> Option<BlockHeader> {
        self.header
            .filter(|h| h.depth == self.delim_depth_at(self.pos))
    }

    /// Parse one header expression (a `match` scrutinee) with the header
    /// context set. The previous
    /// context is put back on success and on failure, so a parse error in
    /// a header cannot leak the context into the rest of the file.
    fn parse_header_expr(&mut self) -> Result<Expr> {
        let depth = self.delim_depth_at(self.pos);
        let nested = self.header.is_some_and(|outer| outer.depth == depth)
            || self.when_value_depth == Some(depth);
        let prev = self.header.replace(BlockHeader {
            depth,
            in_pipe_rhs: false,
            nested,
        });
        let result = self.parse_expr();
        self.header = prev;
        result
    }

    /// Fail when the expression under construction, which starts at
    /// `start`, chains or nests more than `MAX_EXPR_OPERATIONS`
    /// operations. The error points at the start of the expression,
    /// because the whole expression is what has to be split up.
    fn check_expr_height(&self, start: Span) -> Result<()> {
        if self.expr_height > MAX_EXPR_OPERATIONS {
            return Err(Diagnostic::error(
                Code::NestingTooDeep,
                start,
                format!(
                    "expression is too deep: it is more than {MAX_EXPR_OPERATIONS} levels \
                     deep (each operator, pipe, call or field access in a chain adds a \
                     level, a method call `x.f()` adds two, and so does each enclosing \
                     bracket, call, list, string interpolation or `match`); split it up \
                     with intermediate `let` bindings"
                ),
            ));
        }
        Ok(())
    }

    /// The documentation of the declaration whose first token has the
    /// span `span`: the comments directly above it. `None` when the
    /// parser was not asked for documentation.
    fn doc_for_span(&self, span: Span) -> Option<String> {
        let comments = self.docs.as_ref()?;
        let index = self
            .tokens
            .partition_point(|tok| tok.span.start < span.start);
        let tok = self.tokens.get(index)?;
        let range = tok.comments.start as usize..tok.comments.end as usize;
        doc_of(
            comments.get(range)?,
            tok.newlines_before,
            index == 0,
            self.source,
        )
    }

    // ── helpers ──────────────────────────────────────────────────────

    fn span(&self) -> Span {
        self.tokens[self.pos].span
    }

    /// End of the last token consumed: the token before `pos`.
    fn prev_end(&self) -> u32 {
        self.tokens[..self.pos].last().map_or(0, |tok| tok.span.end)
    }

    /// The extent of a construct that starts at `start` and whose last
    /// token is the one just consumed.
    fn close(&self, start: Span) -> Span {
        Span {
            end: self.prev_end().max(start.end),
            ..start
        }
    }

    fn mk_expr(&mut self, kind: ExprKind, start: Span) -> Expr {
        Expr::new(kind, self.close(start))
    }

    fn mk_pattern(&mut self, kind: PatternKind, start: Span) -> Pattern {
        Pattern::new(kind, self.close(start))
    }

    fn mk_type(&mut self, kind: TypeExprKind, start: Span) -> TypeExpr {
        TypeExpr::new(kind, self.close(start))
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.pos].kind
    }

    /// The current token as an error names what it found: a `:` right
    /// before another one is `::`, which silt has no use for.
    fn found(&self) -> String {
        let tok = &self.tokens[self.pos];
        match tok.kind {
            Token::Colon if self.source.as_bytes().get(tok.span.end as usize) == Some(&b':') => {
                "::".to_string()
            }
            Token::StringMiddle(_) | Token::StringEnd(_) => {
                "the `}` of the interpolation".to_string()
            }
            ref kind => kind.to_string(),
        }
    }

    /// Where the current token is, as an error that names it with
    /// `found` points at it: both colons of a `::`.
    fn found_span(&self) -> Span {
        let span = self.span();
        match self.found().as_str() {
            "::" => Span {
                end: span.end + 1,
                ..span
            },
            _ => span,
        }
    }

    fn at(&self, tok: &Token) -> bool {
        std::mem::discriminant(self.peek()) == std::mem::discriminant(tok)
    }

    /// Whether the current token starts a line. A line break ends a
    /// statement, a declaration and a match arm; what continues an
    /// expression behind one is decided where it matters, by this.
    fn nl_before(&self) -> bool {
        self.starts_line[self.pos]
    }

    /// The token behind the current one, if it stands on the same line.
    fn next_on_line(&self) -> Option<&Token> {
        let next = self.pos + 1;
        match self.starts_line.get(next) {
            Some(false) => self.tokens.get(next).map(|tok| &tok.kind),
            _ => None,
        }
    }

    /// Whether the current token is of the kind of `tok` and stands on
    /// the line of the token before it: what continues a construct only
    /// on its own line (the `(` of a call, the `.` of a qualified name).
    fn at_on_line(&self, tok: &Token) -> bool {
        !self.nl_before() && self.at(tok)
    }

    fn advance(&mut self) -> Tok {
        let tok = self.tokens[self.pos].clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    /// True when the current token is a `/` that
    /// is part of an adjacent `//` pair (no gap, same line) — the shape
    /// of a C-style `//` line comment. silt comments are `--`, so `//`
    /// always lexes as two division tokens and dies with a bare
    /// "expected expression/declaration, found /". Two error positions
    /// reach this guard:
    ///   * line-start comment (`// hello`): the error is at the FIRST
    ///     slash, with the second immediately following;
    ///   * trailing comment (`let a = 1 // hello`): the first slash is
    ///     consumed as division and the error is at the SECOND slash,
    ///     with the first immediately preceding.
    /// The adjacency check (byte offsets exactly 1 apart) keeps
    /// spaced-out division like `a / / b` — already an error, but not
    /// a comment attempt — on the generic message, mirroring how the
    /// G1 foreign-keyword hints only fire on the precise mistake shape.
    fn at_double_slash(&self) -> bool {
        let Some(Tok {
            kind: Token::Slash,
            span: cur,
            ..
        }) = self.tokens.get(self.pos)
        else {
            return false;
        };
        let adjacent = |a: &Span, b: &Span| b.start == a.start + 1;
        if matches!(
            self.tokens.get(self.pos + 1),
            Some(Tok { kind: Token::Slash, span: next, .. }) if adjacent(cur, next)
        ) {
            return true;
        }
        self.pos > 0
            && matches!(
                self.tokens.get(self.pos - 1),
                Some(Tok { kind: Token::Slash, span: prev, .. }) if adjacent(prev, cur)
            )
    }

    /// The error of the `//` that `at_double_slash` found: a division
    /// between two values on one line, and a comment anywhere else (a
    /// name alone up to the end of the line may be a comment's word).
    fn double_slash(&self) -> Diagnostic {
        let first = self.pos.wrapping_sub(1);
        let divides = self.pos >= 2
            && self.tokens[first].kind == Token::Slash
            && !self.starts_line[first]
            && !self.starts_line[self.pos + 1]
            && match self.tokens[self.pos + 1].kind {
                Token::Int(_) | Token::Float(_) => true,
                Token::Ident(_) => (self.tokens.get(self.pos + 2)).is_some_and(|behind| {
                    !self.starts_line[self.pos + 2] && behind.kind.closes_bracket()
                }),
                _ => false,
            };
        if !divides {
            return Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                "silt line comments use '--', not '//' (block comments are '{- ... -}')",
            );
        }
        let d = Diagnostic::error(
            Code::UnsupportedSyntax,
            self.tokens[first].span.to(self.span()),
            "silt has no `//`: `/` of two Ints is an Int (a line comment starts with `--`)",
        );
        let operands = (self.is_plain_value(first - 1))
            .then(|| self.text_between(first - 1, first))
            .flatten()
            .zip(self.text_between(self.pos + 1, self.pos + 2));
        match operands {
            Some((left, right)) => d.with_help(format!("write `{left} / {right}`")),
            None => d,
        }
    }

    fn expect(&mut self, expected: &Token) -> Result<Tok> {
        if self.at(expected) {
            Ok(self.advance())
        } else {
            if let Some(d) = self.foreign_syntax(Foreign::Expect(expected)) {
                return Err(d);
            }
            let d = Diagnostic::error(
                Code::ExpectedToken,
                self.found_span(),
                format!("expected {expected}, found {}", self.found()),
            );
            Err(self.with_line_start_help(d))
        }
    }

    /// Whether the token before the current one ends a value: a line
    /// that starts behind it with an operator was meant to go on with
    /// that value.
    fn prev_ends_value(&self) -> bool {
        self.pos > 0
            && matches!(
                self.tokens[self.pos - 1].kind,
                Token::Ident(_)
                    | Token::Int(_)
                    | Token::Float(_)
                    | Token::Bool(_)
                    | Token::StringLit(_)
                    | Token::StringEnd(_)
                    | Token::RParen
                    | Token::RBracket
                    | Token::RBrace
                    | Token::Question
            )
    }

    /// Whether the token before the current one is a `return` without a
    /// value: the current one starts a line, and the `return` took no
    /// value for that reason.
    fn after_bare_return(&self) -> bool {
        self.nl_before() && self.pos > 0 && self.tokens[self.pos - 1].kind == Token::Return
    }

    /// `d` with the help for a `+`, `-` or `?` that starts a line behind
    /// a value: none of them continues the line above.
    fn with_line_start_help(&self, d: Diagnostic) -> Diagnostic {
        // (`return` then `|> f`, `.x` or `== 1` on the next line: an
        // operator that would go on with the line above. A value there,
        // `[1, return` then `x]`, keeps its ordinary message.)
        if self.after_bare_return() && self.peek().continues_a_line() {
            return d.with_help(
                "a `return` without a value ends the expression: nothing goes on with it from \
                 the next line; put the value on the line of `return`",
            );
        }
        if !self.nl_before() || !self.prev_ends_value() {
            return d;
        }
        match self.peek() {
            Token::Question => {
                d.with_help("`?` does not cross a line break; put it at the end of the line above")
            }
            Token::Plus => self.line_start_plus(d),
            Token::Minus => d.with_help(
                "`+` and `-` continue an expression only at the end of a line; end the line \
                 above with the `-`",
            ),
            _ => d,
        }
    }

    /// The name of a field: an identifier, or a keyword, which names a
    /// field where only a field name can stand (`type Event { type:
    /// String }`, `Event { type: t }`, `e.type`). A keyword cannot name
    /// a variable, so a field named by one is never written alone.
    fn expect_field_name(&mut self) -> Result<(Symbol, Span)> {
        match self.peek().keyword() {
            Some(keyword) => {
                let span = self.advance().span;
                Ok((intern::intern(keyword), span))
            }
            None => self.expect_ident(),
        }
    }

    /// Whether the token at `i` is a field name followed by `:`.
    fn field_name_and_colon_at(&self, i: usize) -> bool {
        let kind = |i: usize| self.tokens.get(i).map(|t| &t.kind);
        matches!(kind(i), Some(t) if matches!(t, Token::Ident(_)) || t.keyword().is_some())
            && matches!(kind(i + 1), Some(Token::Colon))
    }

    /// Whether the `{` at the cursor holds the fields of a record: a
    /// field name then `,`, `:` or `}` (`{ x, y }`, `{ x }`), not a
    /// header left open (`fn fa( {`).
    fn braces_hold_fields(&self) -> bool {
        let kind = |i: usize| self.tokens.get(i).map(|t| &t.kind);
        self.at(&Token::LBrace)
            && matches!(kind(self.pos + 1), Some(t) if matches!(t, Token::Ident(_)) || t.keyword().is_some())
            && matches!(
                kind(self.pos + 2),
                Some(Token::Comma | Token::Colon | Token::RBrace)
            )
    }

    /// Whether the `{` at the cursor holds the fields of a record as
    /// other languages write them: everything in the braces is `name =
    /// value` items, apart by commas or line breaks, and no value names
    /// one of the items' names (`{ n = n + 1 }`, a variable changed,
    /// is an assignment: the block's error says a `let` is immutable).
    fn braces_hold_assigned_fields(&self) -> bool {
        let kind = |i: usize| self.tokens.get(i).map(|t| &t.kind);
        let mut names = Vec::new();
        let mut used = Vec::new();
        let mut at = self.pos + 1;
        loop {
            // An item: `name =` (not `=>`, `==`), then its value.
            let Some(Token::Ident(name)) = kind(at) else {
                return false;
            };
            if kind(at + 1) != Some(&Token::Eq) || self.fat_arrow_at(at + 1).is_some() {
                return false;
            }
            names.push(*name);
            at += 2;
            let mut depth = 0usize;
            let mut empty = true;
            loop {
                let Some(tok) = self.tokens.get(at) else {
                    return false;
                };
                match &tok.kind {
                    Token::Eof => return false,
                    Token::RBrace if depth == 0 => {
                        return !empty && !used.iter().any(|u| names.contains(u));
                    }
                    Token::Comma if depth == 0 => {
                        at += 1;
                        // (A comma before the `}`.)
                        if kind(at) == Some(&Token::RBrace) {
                            return !empty && !used.iter().any(|u| names.contains(u));
                        }
                        break;
                    }
                    _ if depth == 0 && !empty && tok.newlines_before > 0 => break,
                    Token::StringStart(_) => depth += 1,
                    Token::StringEnd(_) => depth = depth.saturating_sub(1),
                    kind if kind.opens_bracket() => depth += 1,
                    kind if kind.closes_bracket() => depth = depth.saturating_sub(1),
                    Token::Ident(used_name) => used.push(*used_name),
                    _ => {}
                }
                empty = false;
                at += 1;
            }
            if empty {
                return false;
            }
        }
    }

    /// The error for a field named by the keyword at `span`, written
    /// alone, where `what` (a value or a pattern) belongs behind it.
    fn keyword_field_alone(span: Span, keyword: &str, what: &str, example: &str) -> Diagnostic {
        Diagnostic::error(
            Code::ExpectedToken,
            span,
            format!(
                "a field named `{keyword}` is written with {what}, `{keyword}: {example}`: \
                 `{keyword}` is a keyword and cannot name a variable"
            ),
        )
    }

    /// The error for braces that hold the fields of a record (`{ x: 1 }`,
    /// `{ x, y }`) where an expression starts, the first field at `span`:
    /// a record literal starts with its type.
    fn record_without_a_name(&self, span: Span) -> Diagnostic {
        // (A name in front of the braces on their line, `point { x: 1 }`,
        // is written as a type's name, which starts with an uppercase
        // letter.)
        let named = match self.pos.checked_sub(1).map(|at| &self.tokens[at].kind) {
            Some(Token::Ident(name)) if !self.nl_before() => Some(intern::resolve(*name)),
            _ => None,
        };
        let ty = match &named {
            Some(name) => {
                let mut chars = name.chars();
                chars.next().map_or(String::new(), |first| {
                    first.to_uppercase().chain(chars).collect()
                })
            }
            None => "P".to_string(),
        };
        let field = self.source.get(span.start as usize..span.end as usize);
        // (`{ name = "a" }`: a field is given with `:`.)
        let after = self.tokens.get(self.pos + 2).map(|t| &t.kind);
        let given_with_eq = after == Some(&Token::Eq);
        let example = match field {
            Some(field) if after == Some(&Token::Colon) || given_with_eq => {
                format!("{ty} {{ {field}: ... }}")
            }
            Some(field) => format!("{ty} {{ {field}, ... }}"),
            None => format!("{ty} {{ ... }}"),
        };
        let message = match named {
            Some(name) => format!(
                "'{name}' is no type name: a record literal starts with the name of its type, \
                 which starts with an uppercase letter, `{example}`"
            ),
            None if given_with_eq => format!(
                "a record literal starts with the name of its type and gives each field with \
                 `:`, `{example}`; braces alone hold a block"
            ),
            None => format!(
                "a record literal starts with the name of its type, `{example}`; braces alone \
                 hold a block"
            ),
        };
        Diagnostic::error(Code::UnsupportedSyntax, span, message)
    }

    /// Report the empty parentheses that `open` starts (the last token
    /// consumed is their `)`) behind the name `name`: `W()`, a second
    /// spelling of `W`. `fix` says what to write instead. The parse goes
    /// on as if they were not there, so nothing else is said of the
    /// declaration.
    fn empty_parens(&mut self, open: Span, name: Symbol, fix: &str) {
        if self.cut_short {
            return;
        }
        let name = intern::resolve(name);
        let fix = fix.replace("{name}", &name);
        self.keep_or_count(Diagnostic::error(
            Code::UnsupportedSyntax,
            self.close(open),
            format!("empty parentheses behind `{name}`: {fix}"),
        ));
    }

    /// Report the braces that `open` starts (the last token consumed is
    /// their `}`) behind `p.`: an update of no field gives `p` itself, as
    /// which the parse goes on.
    fn empty_update(&mut self, open: Span) {
        if self.cut_short {
            return;
        }
        self.keep_or_count(
            Diagnostic::error(
                Code::ExpectedIdentifier,
                self.close(open),
                "a record update without a field changes nothing",
            )
            .with_help("leave out the `.{}`, or write the fields to change, as in `p.{ x: 2 }`"),
        );
    }

    /// The error of a record type declared with no fields, `type Void {}`
    /// (`open` is its `{`): a type of one value is an enum of one
    /// variant, `type Void { Void }`, which the error writes with the
    /// type's own name and parameters.
    fn record_without_fields(&mut self, open: Span, name: Symbol, params: &[Symbol]) {
        // (A lower-case name is refused by `check_type_decl_names`, and
        // the advice would write it again: one error.)
        if self.cut_short || intern::resolve(name).starts_with(char::is_lowercase) {
            return;
        }
        let name = intern::resolve(name);
        let params = match params {
            [] => String::new(),
            params => {
                let params: Vec<_> = params.iter().map(|p| intern::resolve(*p)).collect();
                format!("({})", params.join(", "))
            }
        };
        self.keep_or_count(Diagnostic::error(
            Code::InvalidDeclaration,
            self.close(open),
            format!(
                "a record needs a field: for a type of one value write \
                 `type {name}{params} {{ {name} }}`"
            ),
        ));
    }

    fn expect_ident(&mut self) -> Result<(Symbol, Span)> {
        match self.peek().clone() {
            Token::Ident(name) => {
                let span = self.span();
                self.advance();
                Ok((name, span))
            }
            _ => Err(Diagnostic::error(
                Code::ExpectedIdentifier,
                self.found_span(),
                format!("expected identifier, found {}", self.found()),
            )),
        }
    }

    // ── Delimiter error helpers ──────────────────────────────────────
    //
    // These produce actionable errors when a bracketed/braced/parenthesized
    // construct isn't closed. Rather than the generic
    //     expected expression, found }
    // they report
    //     expected ']' or ',' to continue list literal, found }
    // pointing at the current token, with a label at the opener.

    /// The error for the `what` opened at `open` (a block, a body, a
    /// parenthesized expression: no commas in it) whose `closer` is
    /// missing at the current token.
    fn unclosed_err(&self, what: &str, closer: &Token, open: Span) -> Diagnostic {
        Diagnostic::error(
            Code::UnclosedDelimiter,
            self.found_span(),
            format!(
                "expected '{closer}' to close the {what}, found {}",
                self.found()
            ),
        )
        .with_label(open, format!("the {what} starts here"))
    }

    /// The `closer` of the `what` opened at `open`: every bracket that a
    /// comma-separated list does not end (`comma_list`) is closed here.
    fn close_bracket(&mut self, what: &str, closer: &Token, open: Span) -> Result<()> {
        if self.at(closer) {
            self.advance();
            return Ok(());
        }
        if let Some(d) = self.foreign_syntax(Foreign::Expect(closer)) {
            return Err(d);
        }
        Err(self.with_line_start_help(self.unclosed_err(what, closer, open)))
    }

    /// True if the current token is a closing delimiter that is NOT the
    /// one we expect — i.e., we're almost certainly inside a still-open
    /// enclosing delimited form.
    fn at_foreign_closer(&self, our_closer: &Token) -> bool {
        matches!(self.peek(), Token::RBrace | Token::RBracket | Token::RParen)
            && std::mem::discriminant(self.peek()) != std::mem::discriminant(our_closer)
    }

    /// The one parser of comma-separated lists: elements parsed by `elem`
    /// and separated by commas, up to `end`. Line breaks may stand
    /// anywhere between elements, and a comma may follow the last one.
    ///
    /// `what` names the list in the error for a list that is not closed
    /// ("expected ')' or ',' to continue function call argument list"),
    /// which is reported where an element or the end of the list should
    /// stand and labels `open`, the token that opened the list (already
    /// consumed by the caller). It is given when the input ends, when a
    /// closing delimiter of an enclosing form or a `fn` declaration comes
    /// instead of an element, and when an element is followed by neither
    /// a comma nor the end of the list.
    fn comma_list<T>(
        &mut self,
        what: &str,
        open: Span,
        end: ListEnd,
        mut elem: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        let close = end.token();
        let mut items = Vec::new();
        loop {
            if self.at(close) {
                break;
            }
            if self.at(&Token::Eof) || self.at_foreign_closer(close) || self.at_fn_decl() {
                return Err(self.unclosed_list_err(what, open, close));
            }
            items.push(elem(self)?);
            // Text the lexer rejected behind an element is of none. (In
            // the place of an element it is the element that is wrong:
            // `f(@)` is not `f()`.)
            self.skip_rejected();
            if self.at(&Token::Comma) {
                self.advance();
            } else if self.at(close) {
                break;
            } else if self.semicolon_before() {
                // A semicolon where the comma belongs (`f(1; 2)`): the
                // lexer reported it; it is read as that comma.
            } else if matches!(end, ListEnd::BeforeOrNothing(_)) {
                return Ok(items);
            } else {
                return Err(self.unclosed_list_err(what, open, close));
            }
        }
        if matches!(end, ListEnd::Close(_)) {
            self.advance();
        }
        Ok(items)
    }

    /// Whether a semicolon stands between the previous token and the
    /// current one.
    fn semicolon_before(&self) -> bool {
        let Some(prev) = self.pos.checked_sub(1).and_then(|at| self.tokens.get(at)) else {
            return false;
        };
        let (from, to) = (prev.span.end, self.span().start);
        let at = self.semicolons.partition_point(|s| *s < from);
        self.semicolons.get(at).is_some_and(|s| *s < to)
    }

    /// The error for a comma-separated list that is not closed; see
    /// `comma_list`.
    fn unclosed_list_err(&self, what: &str, open: Span, close: &Token) -> Diagnostic {
        if let Some(d) = self.foreign_syntax(Foreign::List(what)) {
            return d;
        }
        let d = Diagnostic::error(
            Code::UnclosedDelimiter,
            self.found_span(),
            format!(
                "expected '{close}' or ',' to continue {what}, found {}",
                self.found()
            ),
        )
        .with_label(open, format!("the {what} starts here"));
        self.with_line_start_help(d)
    }

    /// True at a `fn` that starts a declaration (`fn name`), which no
    /// list element does: the list before it was not closed. `fn(` is
    /// left to the element parser, which has a hint for it in a type,
    /// and `fn:` is a field named `fn`.
    fn at_fn_decl(&self) -> bool {
        self.at(&Token::Fn) && !matches!(self.next_on_line(), Some(Token::LParen | Token::Colon))
    }

    /// The error for a function type written `(A -> B)`, at its `->`,
    /// with the quick fix that rewrites it to `Fn(A) -> B` when the rest
    /// is a type and a `)`. `start` is the `(`; `param` is `A`.
    fn arrow_fn_type_error(&mut self, start: Span, param: &TypeExpr) -> Diagnostic {
        let err = Diagnostic::error(
            Code::UnclosedDelimiter,
            self.found_span(),
            format!(
                "expected ')' or ',' to continue tuple type, found {}",
                self.found()
            ),
        );
        self.advance();
        let Ok(ret) = self.parse_type_expr() else {
            return err;
        };
        if !self.at(&Token::RParen) {
            return err;
        }
        let close = self.span();
        let text = |span: Span| &self.source[span.start_offset()..span.end_offset()];
        let replacement = format!("Fn({}) -> {}", text(param.span), text(ret.span));
        err.with_fix(
            "Change `(a -> b)` to `Fn(a) -> b`",
            vec![(start.to(close), replacement)],
        )
    }

    // ── Program ──────────────────────────────────────────────────────

    /// Whether the program that was parsed is not all of the text: a
    /// declaration failed and was skipped (it is missing, or a recovery
    /// stub stands in for it).
    pub(crate) fn skipped_a_declaration(&self) -> bool {
        self.skipped
    }

    /// As `Parser::new(lexed, source).parse_program()` of a `lexed` the
    /// caller keeps: its tokens are lent to the parser and given back,
    /// not copied (the formatter holds the tokens of a file beside its
    /// tree).
    pub(crate) fn parse_lent(lexed: &mut Lexed, source: &'src str) -> Result<Program> {
        let tokens = std::mem::take(&mut lexed.tokens);
        let mut parser = Parser::new(
            Lexed {
                tokens,
                ..lexed.clone()
            },
            source,
        );
        let program = parser.parse_program();
        lexed.tokens = parser.tokens;
        program
    }

    /// The declarations of the file, or the first thing wrong with its
    /// text (see `parse_program_recovering`, which this is).
    pub fn parse_program(&mut self) -> Result<Program> {
        let (program, errors) = self.parse_program_recovering();
        match errors.into_iter().next() {
            Some(first) => Err(first),
            None => Ok(program),
        }
    }

    /// The declarations of the file as far as they can be read, and
    /// everything wrong with its text: the lexer's errors and the
    /// parser's, in source order, then the names bound twice.
    ///
    /// A declaration that does not parse is reported once and skipped
    /// (see `synchronize`). A function that fails behind its name leaves
    /// a recovery stub of the header read so far (see `parse_fn_decl`),
    /// so that uses of its name are not errors of their own.
    pub fn parse_program_recovering(&mut self) -> (Program, Vec<Diagnostic>) {
        let mut decls = Vec::new();
        // Whether what comes next may still be of a declaration that
        // failed: its body seems to end too early where a `{` is missing,
        // and its other statements then stand between the declarations.
        let mut in_failed = false;
        loop {
            // Text the lexer rejected in front of a declaration is not
            // the declaration's: the item starts behind it. (It is of
            // the item when the item fails: one mistake, one error.)
            let item = self.pos;
            self.skip_rejected();
            if self.at(&Token::Eof) {
                break;
            }
            let start = self.pos;
            // (A line of a REPL entry that starts no declaration: the
            // rest is its statements.)
            if let Some(wrapper) = self.cell
                && !self.decl_starts_at(start)
            {
                self.pos = item;
                if self.nl_before() {
                    decls.extend(self.parse_cell_statements(wrapper));
                    break;
                }
                self.pos = start;
            }
            let is_fn = self.fn_decl_at(start)
                || self.at(&Token::Pub) && self.fn_decl_at(start + 1)
                || self.deep_pub_fn_at(start);
            self.fn_stub = None;
            let indented_let = self.at(&Token::Let) && !self.at_margin();
            if self.decl_starts_at(start) && !indented_let {
                in_failed = false;
            }
            match self.parse_decl() {
                // (An indented `let` behind a failed declaration is one of
                // its statements: its names may be bound twice.)
                Ok(_) if in_failed && indented_let => self.names_of_failed(start..self.pos),
                Ok(decl) => {
                    if let Some(err) = self.same_line_decl_err() {
                        decls.push(decl);
                        self.keep_or_count(err);
                    } else if self.cut_short_by_its_line() {
                        // The parse of the rest of the line reports it;
                        // the declaration is a damaged one, of which
                        // nothing more is said: a function is a recovery
                        // stub, another declaration binds its names as
                        // unknown ones.
                        self.skipped = true;
                        match decl {
                            Decl::Fn(mut f) => {
                                f.is_recovery_stub = true;
                                f.is_signature_only = false;
                                f.where_clauses = Vec::new();
                                f.body = Expr::new(ExprKind::Block(Vec::new()), f.span);
                                decls.push(Decl::Fn(f));
                            }
                            _ => self.names_of_failed(start..self.pos),
                        }
                    } else {
                        decls.push(decl);
                    }
                }
                Err(e) => {
                    if let Some(stub) = self.fn_stub.take().filter(|_| is_fn) {
                        decls.push(Decl::Fn(stub));
                    }
                    // What is skipped is of the failed declaration.
                    self.skipped = true;
                    self.synchronize(start);
                    self.names_of_failed(start..self.pos);
                    // One error for a missing `{`, not one for each
                    // statement behind it.
                    if !(in_failed && e.code == Code::ExpectedDeclaration) {
                        self.report(item..self.pos, e);
                    }
                    in_failed = true;
                }
            }
        }
        self.finish(decls)
    }

    /// Record the error `error` of the item whose tokens are `item` (a
    /// declaration that failed, with what was skipped behind it), unless
    /// the lexer rejected text of it (a `Token::Error`, or a string with
    /// a wrong escape): what is wrong there is said, and what the parser
    /// makes of it is no second error.
    fn report(&mut self, item: std::ops::Range<usize>, error: Diagnostic) {
        // (Of a text that is cut short no parser error is reported, and
        // the lexer's errors of any other text are in source order.)
        if self.cut_short {
            return;
        }
        let error = self.dangling_dot(item.clone(), error);
        let tokens = &self.tokens[item];
        if tokens.iter().any(|tok| tok.kind == Token::Error) {
            return;
        }
        let (Some(first), Some(last)) = (tokens.first(), tokens.last()) else {
            return self.keep_or_count(error);
        };
        let read = first.span.start..last.span.end;
        let behind = self
            .lex_errors
            .partition_point(|lex| lex.span.start < read.start);
        match self.lex_errors.get(behind) {
            Some(lex) if lex.span.start < read.end => {}
            _ => self.keep_or_count(error),
        }
    }

    /// `error`, raised in the item whose tokens are `item`, or the error
    /// of a name missing behind a `.` that ends a line: a field name may
    /// be a keyword (`e.type`), so `list.` then `let rows = ...` reads
    /// `list.let`, and the error comes on the keyword's line (at
    /// `rows`, the token behind the keyword). An error at another token
    /// keeps its own message.
    fn dangling_dot(&self, item: std::ops::Range<usize>, error: Diagnostic) -> Diagnostic {
        let tokens = &self.tokens[item.start..item.end.min(self.tokens.len())];
        let keyword = tokens
            .iter()
            .enumerate()
            .skip(1)
            .rev()
            .find_map(|(i, tok)| {
                // (Only a keyword that starts a statement: `type`, a
                // common field name, read so is most likely meant.)
                let keyword = match tok.kind {
                    Token::Let
                    | Token::Match
                    | Token::When
                    | Token::Return
                    | Token::Fn
                    | Token::Pub
                    | Token::Import
                    | Token::Trait => tok.kind.keyword()?,
                    _ => return None,
                };
                // (Read as a field name, the keyword fails at the token
                // behind it; an error further on is of the line's own.)
                let behind = self.tokens.get(item.start + i + 1)?.span;
                (tokens[i - 1].kind == Token::Dot
                    && self.starts_line[item.start + i]
                    && behind.file == error.span.file
                    && behind.start == error.span.start)
                    .then_some((i, keyword))
            });
        match keyword {
            Some((i, keyword)) => self.name_missing_after_dot(item.start + i - 1, Some(keyword)),
            None => error,
        }
    }

    /// The error of a name missing behind the `.` at token `dot`, which
    /// ends its line; `keyword` is the keyword of the next line that was
    /// read as the field name, if one was.
    fn name_missing_after_dot(&self, dot: usize, keyword: Option<&str>) -> Diagnostic {
        let at = self.tokens[dot].span;
        let left = match dot.checked_sub(1).map(|before| &self.tokens[before]) {
            Some(Tok {
                kind: Token::Ident(name),
                span,
                ..
            }) if span.end == at.start => format!("{}.", intern::resolve(*name)),
            _ => ".".to_string(),
        };
        let read = match keyword {
            Some(keyword) => format!(", so `{keyword}` on the next line was read as a field name"),
            None => String::new(),
        };
        Diagnostic::error(
            Code::ExpectedIdentifier,
            at,
            format!("expected a name after `{left}`"),
        )
        .with_help(format!(
            "the `.` ends its line{read}: write the name behind the `.`, or remove the `.`"
        ))
    }

    /// Keep `error` if it is among the parser's first
    /// `MAX_SYNTAX_ERRORS` (they come in source order); count it
    /// otherwise.
    fn keep_or_count(&mut self, error: Diagnostic) {
        if self.errors.len() < MAX_SYNTAX_ERRORS {
            self.errors.push(error);
        } else {
            self.more_errors += 1;
        }
    }

    /// The program of `decls` with everything wrong with the text: the
    /// lexer's errors and the parser's in source order, then the names
    /// bound twice, at most `MAX_SYNTAX_ERRORS` in all and one more that
    /// counts the rest. Of a text that is cut short only the lexer's
    /// first error is reported.
    fn finish(&mut self, decls: Vec<Decl>) -> (Program, Vec<Diagnostic>) {
        let mut errors = std::mem::take(&mut self.lex_errors);
        if self.cut_short {
            // The first error is the cause, or the only one: an error
            // inside a string can open the string that is not closed.
            self.errors.clear();
            errors.truncate(1);
            return (self.program(decls), errors);
        }
        errors.append(&mut self.errors);
        errors.sort_by_key(|error| error.span.start);
        let mut more = self.more_errors + errors.len().saturating_sub(MAX_SYNTAX_ERRORS);
        errors.truncate(MAX_SYNTAX_ERRORS);
        let (twice, more_twice) = top_level_name_errors(&decls, MAX_SYNTAX_ERRORS - errors.len());
        errors.extend(twice);
        more += more_twice;
        // The count stands at the end of the last error that is shown,
        // in source order: on its last character.
        if let Some(last) = errors.iter().max_by_key(|error| error.span.start)
            && more > 0
        {
            let end = (last.span.end as usize).min(self.source.len());
            let start = self.source[..end]
                .char_indices()
                .next_back()
                .map_or(end, |(at, _)| at);
            errors.push(Diagnostic::error(
                Code::TooManyErrors,
                Span {
                    file: last.span.file,
                    start: start as u32,
                    end: end as u32,
                },
                format!(
                    "{more} more syntax error{} in this file {} not shown",
                    if more == 1 { "" } else { "s" },
                    if more == 1 { "is" } else { "are" },
                ),
            ));
        }
        (self.program(decls), errors)
    }

    /// The program of `decls`, with the names of what failed.
    fn program(&mut self, decls: Vec<Decl>) -> Program {
        Program {
            decls,
            unknown: std::mem::take(&mut self.unknown),
            refused_impls: std::mem::take(&mut self.refused_impls),
            statements: std::mem::take(&mut self.statements),
            late_evidence: Vec::new(),
            dict_owners: Vec::new(),
            pattern_lets: Vec::new(),
            held_types: Vec::new(),
            run_refusals: Vec::new(),
        }
    }

    /// The same-line check after a top-level declaration. Only a token
    /// that starts a declaration is a second declaration on the line;
    /// any other token (`with`, `5`, `!`, ...) is left to the plain
    /// "expected declaration" error the next `parse_decl` reports.
    /// Whether the declaration just parsed, which ended in front of the
    /// current token, was cut short by the rest of its line: a token
    /// that starts no declaration stands behind it on its line, and the
    /// declaration does not end with a brace that closes it. `type C =
    /// A | B`, `fn f() -> Result<Int, String>`, `const X = 1` behind a
    /// `let`: what the declaration was meant to be is not known.
    fn cut_short_by_its_line(&self) -> bool {
        !self.nl_before()
            && !self.at(&Token::Eof)
            && !matches!(
                self.pos.checked_sub(1).and_then(|i| self.tokens.get(i)),
                Some(Tok {
                    kind: Token::RBrace,
                    ..
                })
            )
    }

    fn same_line_decl_err(&self) -> Option<Diagnostic> {
        if self.nl_before() {
            return None;
        }
        let starts_decl = self.decl_starts_at(self.pos);
        let after_foreign_keyword = matches!(
            self.pos.checked_sub(1).and_then(|i| self.tokens.get(i)),
            Some(Tok { kind: Token::Ident(prev), .. }) if Self::foreign_keyword_hint(&intern::resolve(*prev)).is_some()
        );
        (starts_decl || after_foreign_keyword && Self::starts_statement(self.peek())).then(|| {
            self.same_line_err(match self.cell {
                Some(_) => "statement",
                None => "declaration",
            })
        })
    }

    /// Skip to where the next declaration starts, behind the one that
    /// began at token `start` and failed where the parser stands: to a
    /// declaration keyword that starts a line and is outside every brace
    /// the failed declaration opened, or that stands at the margin (a
    /// brace that is still open while a file is being typed must not
    /// take the rest of the file with it). A `let` or a `type` inside
    /// the failed declaration is no declaration.
    fn synchronize(&mut self, start: usize) {
        let mut open = self.braces_open(start);
        // A declaration that failed at its first token is behind it.
        let mut first = self.pos == start;
        loop {
            match self.peek() {
                Token::Eof => break,
                _ if self.decl_starts_at(self.pos)
                    && !first
                    && self.nl_before()
                    && (open == 0 || self.at_margin()) =>
                {
                    break;
                }
                kind => open = braces_behind(open, kind),
            }
            first = false;
            self.advance();
        }
    }

    /// Step over the text the lexer rejected (`Token::Error`): where an
    /// item, a member or an element of a list starts or ends, it stands
    /// between them and is of none; the lexer's error is its error.
    fn skip_rejected(&mut self) {
        while self.at(&Token::Error) {
            self.advance();
        }
    }

    /// Record the names that the declaration of the tokens `failed`,
    /// which did not parse, would have bound (`Program::unknown`): they
    /// are declared, and what they mean is unknown, so a use of one is
    /// no "undefined" error of its own. A type's name and the names of
    /// its variants; a trait's name; the names an `import` brings; the
    /// names of a `let`. (A function has its recovery stub; an impl
    /// binds no name.)
    fn names_of_failed(&mut self, failed: std::ops::Range<usize>) {
        let depth = &self.delim_depth[failed.clone()];
        let tokens = &self.tokens[failed];
        let name = |tok: &Tok| match tok.kind {
            Token::Ident(name) => Some(name),
            _ => None,
        };
        let upper =
            |name: Symbol| intern::resolve(name).starts_with(|c: char| c.is_ascii_uppercase());
        let rest = match tokens.first().map(|tok| &tok.kind) {
            Some(Token::Pub) => &tokens[1..],
            _ => tokens,
        };
        let rest = match rest.first().map(|tok| &tok.kind) {
            Some(Token::Opaque) => &rest[1..],
            _ => rest,
        };
        let mut names = Vec::new();
        match rest.first().map(|tok| &tok.kind) {
            Some(Token::Type) => {
                names.extend(rest.get(1).and_then(name));
                Self::variants_of_failed(rest, &mut names);
            }
            // A trait declaration, not an impl (`trait T for X`).
            Some(Token::Trait) => {
                let header = rest.iter().take_while(|tok| tok.kind != Token::LBrace);
                let is_impl = header.clone().any(
                    |tok| matches!(tok.kind, Token::Ident(word) if intern::resolve(word) == "for"),
                );
                if !is_impl {
                    names.extend(rest.get(1).and_then(name));
                }
            }
            // `import m`, `import m as n`, `import m.{ a, b }`: every
            // name of the line.
            Some(Token::Import) => names.extend(rest.iter().filter_map(name)),
            // The names of the pattern, in front of `=` or `:`.
            Some(Token::Let) => names.extend(
                rest.iter()
                    .take_while(|tok| !matches!(tok.kind, Token::Eq | Token::Colon))
                    .filter_map(name)
                    .filter(|name| !upper(*name)),
            ),
            // A declaration of another language, `const X = 1`, `struct
            // P {`, `enum C { A, B }`, `def f(`: the name behind its
            // first word, and the variants in its braces.
            // Several such declarations in a row fail as one item: each
            // starts outside braces and parentheses with two names.
            Some(Token::Ident(_)) => {
                // (`rest` is the end of `tokens`.)
                let depth = &depth[tokens.len() - rest.len()..];
                let starts: Vec<usize> = (0..rest.len())
                    .filter(|&i| {
                        depth[i] == depth[0]
                            && name(&rest[i]).is_some()
                            && rest.get(i + 1).and_then(name).is_some()
                    })
                    .collect();
                for (k, &at) in starts.iter().enumerate() {
                    let end = starts.get(k + 1).copied().unwrap_or(rest.len());
                    let one = &rest[at..end];
                    if let Some(bound) = one.get(1).and_then(name) {
                        names.push(bound);
                        Self::variants_of_failed(one, &mut names);
                    }
                }
            }
            _ => {}
        }
        self.unknown.extend(names);
    }

    /// The variants a failed type declaration `tokens` would have had:
    /// the upper-case names in its braces that stand behind the brace, a
    /// comma, or a variant before them that has no comma behind it
    /// (`{ Circle(Int) Rect(Int, Int) }`, `{ A B }`). (A type among a
    /// variant's fields can be taken for one: the resolver leaves a name
    /// that is declared, imported or silt's own what it is.)
    fn variants_of_failed(tokens: &[Tok], names: &mut Vec<Symbol>) {
        let upper =
            |name: Symbol| intern::resolve(name).starts_with(|c: char| c.is_ascii_uppercase());
        let mut depth = 0;
        for (i, tok) in tokens.iter().enumerate() {
            match tok.kind {
                Token::LBrace | Token::HashBrace => depth += 1,
                Token::RBrace => depth -= 1,
                Token::Ident(variant)
                    if depth == 1
                        && upper(variant)
                        && match tokens[i - 1].kind {
                            Token::LBrace | Token::Comma | Token::RParen => true,
                            Token::Ident(before) => upper(before),
                            _ => false,
                        } =>
                {
                    names.push(variant);
                }
                _ => {}
            }
        }
    }

    /// The methods (`fn ...`) of a trait's or an impl's body (`what`),
    /// and its `}`; `open` is its `{`.
    fn parse_methods(&mut self, open: Span, what: &str, body: FnBody) -> Result<Vec<FnDecl>> {
        let mut methods = Vec::new();
        loop {
            self.skip_rejected();
            if self.at(&Token::RBrace) {
                self.advance();
                break;
            }
            if self.at(&Token::Eof) {
                return Err(self.unclosed_err(what, &Token::RBrace, open));
            }
            if !self.parse_method(&mut methods, body)? {
                break;
            }
        }
        Ok(methods)
    }

    /// A method of the body of a trait or an impl. One that fails in its
    /// body leaves its recovery stub (see `parse_fn_decl`): its error is
    /// recorded here, it is skipped to its end, and the body goes on
    /// with the next member, so one method that does not parse does not
    /// take the trait or the impl and its other methods with it. (One
    /// that fails in its header is not known well enough to stand: the
    /// trait or the impl fails with it.) Returns whether the body goes
    /// on. A line in the body that does not start with `fn` is no
    /// method: the error says what such a body holds.
    fn parse_method(&mut self, methods: &mut Vec<FnDecl>, body: FnBody) -> Result<bool> {
        let start = self.pos;
        self.fn_stub = None;
        match self.parse_fn_decl(body) {
            Ok(method) => {
                methods.push(method);
                Ok(true)
            }
            Err(e) => {
                let Some(mut stub) = self.fn_stub.take().filter(|_| self.fn_header_whole) else {
                    return Err(match self.tokens[start].kind {
                        Token::Fn | Token::Eof => e,
                        _ if !self.starts_line[start] => e,
                        _ => e.with_help(
                            "the body of a trait or an impl holds only methods, each \
                             starting with `fn`",
                        ),
                    });
                };
                // (The stub of a top-level function has no where
                // clauses; a method's are part of what its trait or its
                // impl says of it. They are not kept: the stub is not
                // checked against anything.)
                stub.where_clauses = Vec::new();
                methods.push(stub);
                self.skipped = true;
                let goes_on = self.skip_member(start);
                self.report(start..self.pos, e);
                Ok(goes_on)
            }
        }
    }

    /// Skip to where the next member of a trait or impl body starts,
    /// behind the member that began at token `start` and failed where
    /// the parser stands: outside every brace the member opened, to a
    /// `fn` that starts a line or to the brace that closes
    /// the body. Returns false when a declaration keyword at the margin
    /// comes first: the body is not closed (it is being typed), and the
    /// declaration is the file's.
    fn skip_member(&mut self, start: usize) -> bool {
        let mut open = self.braces_open(start);
        // A member that failed where the next one starts on its line
        // (`fn f() fn g() { ... }`, `f` has no body) ends there.
        let failed_at = self.pos;
        loop {
            match self.peek() {
                Token::Eof => return false,
                _ if self.decl_starts_at(self.pos) && self.nl_before() && self.at_margin() => {
                    return false;
                }
                Token::RBrace if open == 0 => return true,
                Token::Fn if open == 0 && (self.nl_before() || self.pos == failed_at) => {
                    return true;
                }
                kind => open = braces_behind(open, kind),
            }
            self.advance();
        }
    }

    /// Whether the current token is the first character of its line.
    fn at_margin(&self) -> bool {
        let at = self.span().start_offset();
        at == 0 || self.source.as_bytes().get(at - 1) == Some(&b'\n')
    }

    // ── Declarations ─────────────────────────────────────────────────

    fn parse_decl(&mut self) -> Result<Decl> {
        match self.peek().clone() {
            Token::Pub => {
                let span = self.span();
                // Doc comment is looked up relative to the `pub` line —
                // that IS the decl's start line from the user's POV.
                let pub_doc = self.doc_for_span(span);
                self.advance();
                match self.peek() {
                    Token::Fn | Token::Ident(_) if self.fn_decl_at(self.pos) => {
                        let parsed = self.parse_top_fn_decl();
                        // The function, or the stub that stands in for
                        // it, is public and starts at its `pub`.
                        if let Some(stub) = self.fn_stub.take()
                            && let Decl::Fn(stub) = Decl::Fn(stub).published(span, pub_doc.clone())
                        {
                            self.fn_stub = Some(stub);
                        }
                        Ok(Decl::Fn(parsed?).published(span, pub_doc))
                    }
                    Token::Type => Ok(Decl::Type(self.parse_type_decl()?).published(span, pub_doc)),
                    Token::Opaque => {
                        let opaque = self.advance().span;
                        if !self.at(&Token::Type) {
                            return Err(Diagnostic::error(
                                Code::ExpectedDeclaration,
                                self.span(),
                                "expected type after pub opaque",
                            ));
                        }
                        let mut t = self.parse_type_decl()?;
                        if let TypeBody::Alias(target) = &t.body {
                            let params = match t.params.is_empty() {
                                true => String::new(),
                                false => {
                                    let params: Vec<String> =
                                        t.params.iter().map(|p| p.to_string()).collect();
                                    format!("({})", params.join(", "))
                                }
                            };
                            // (As the type is written without its comments,
                            // on one line: a message is one line.)
                            let target = crate::typechecker::typeexpr::type_expr_text(target);
                            return Err(Diagnostic::error(
                                Code::InvalidDeclaration,
                                opaque,
                                format!(
                                    "a type alias cannot be opaque: declare a type, \
                                     `pub opaque type {name}{params} {{ {name}({target}) }}`",
                                    name = t.name
                                ),
                            ));
                        }
                        t.is_opaque = true;
                        Ok(Decl::Type(t).published(span, pub_doc))
                    }
                    Token::Let => Ok(self.parse_let_decl()?.published(span, pub_doc)),
                    Token::Trait => match self.parse_trait_or_impl()? {
                        t @ Decl::Trait(_) => Ok(t.published(span, pub_doc)),
                        _ => Err(Diagnostic::error(
                            Code::ExpectedDeclaration,
                            span,
                            "an impl is not exported: `pub` goes on the trait declaration, \
                             and impls apply wherever the type and the trait are visible",
                        )),
                    },
                    _ => Err(Diagnostic::error(
                        Code::ExpectedDeclaration,
                        self.span(),
                        "expected fn, type, trait, or let after pub",
                    )),
                }
            }
            // A host module's opaque type: its declarations are public.
            Token::Opaque if self.host => {
                let opaque = self.span();
                let mut t = self.parse_type_decl_after_opaque()?;
                t.is_opaque = true;
                t.span = opaque.to(t.span);
                Ok(Decl::Type(t))
            }
            // `opaque type T { .. }`: a private type has nothing to hide.
            Token::Opaque => {
                let opaque = self.span();
                let _ = self.parse_type_decl_after_opaque()?;
                Err(Diagnostic::error(
                    Code::InvalidDeclaration,
                    opaque,
                    "'opaque' needs 'pub': a private type is not seen outside its module at all",
                ))
            }
            Token::Fn => Ok(Decl::Fn(self.parse_fn_decl(self.top_level_body())?)),
            Token::Ident(_) if self.deep_fn_at(self.pos) => Ok(Decl::Fn(self.parse_top_fn_decl()?)),
            // `deep pub fn`: the function is read as `pub deep fn`.
            Token::Ident(_) if self.deep_pub_fn_at(self.pos) => {
                let deep = self.advance().span;
                let public = self.span();
                self.keep_or_count(
                    Diagnostic::error(
                        Code::ExpectedDeclaration,
                        deep,
                        "`deep` stands right before `fn`: write `pub deep fn`",
                    )
                    .with_fix(
                        "Change `deep pub fn` to `pub deep fn`",
                        vec![(deep.to(public), "pub deep".to_string())],
                    ),
                );
                let mark = |f: &mut FnDecl| {
                    f.deep = Some(deep);
                    f.span = deep.to(f.span);
                };
                let parsed = self.parse_decl();
                if let Some(stub) = &mut self.fn_stub {
                    mark(stub);
                }
                let mut decl = parsed?;
                if let Decl::Fn(f) = &mut decl {
                    mark(f);
                }
                Ok(decl)
            }
            Token::Type => Ok(Decl::Type(self.parse_type_decl()?)),
            Token::Trait => self.parse_trait_or_impl(),
            Token::Import => self.parse_import(),
            Token::Let => self.parse_let_decl(),
            _ => {
                if self.at_double_slash() {
                    return Err(self.double_slash());
                }
                if let Some(d) = self.foreign_syntax(Foreign::Decl) {
                    return Err(d);
                }
                Err(Diagnostic::error(
                    Code::ExpectedDeclaration,
                    self.found_span(),
                    format!("expected declaration, found {}", self.found()),
                ))
            }
        }
    }

    /// Whether a declaration starts at the token `at`: a declaration
    /// keyword, `pub`, `opaque` or `deep fn`.
    fn decl_starts_at(&self, at: usize) -> bool {
        matches!(
            self.tokens.get(at).map(|tok| &tok.kind),
            Some(
                Token::Fn
                    | Token::Type
                    | Token::Trait
                    | Token::Pub
                    | Token::Opaque
                    | Token::Import
                    | Token::Let
            )
        ) || self.deep_fn_at(at)
    }

    /// The braces that are open behind the tokens from `start` up to
    /// the current one.
    fn braces_open(&self, start: usize) -> usize {
        (self.tokens[start..self.pos].iter()).fold(0, |open, tok| braces_behind(open, &tok.kind))
    }

    /// Whether the tokens from `at` on are `deep fn`: the word `deep`
    /// is a marker only right before `fn` (everywhere else it is a name).
    fn deep_fn_at(&self, at: usize) -> bool {
        matches!(
            self.tokens.get(at).map(|tok| &tok.kind),
            Some(Token::Ident(word)) if intern::resolve(*word) == "deep"
        ) && matches!(
            self.tokens.get(at + 1).map(|tok| &tok.kind),
            Some(Token::Fn)
        )
    }

    /// Whether the tokens from `at` on are `deep pub fn`, the marker
    /// in front of `pub`.
    fn deep_pub_fn_at(&self, at: usize) -> bool {
        matches!(
            self.tokens.get(at).map(|tok| &tok.kind),
            Some(Token::Ident(word)) if intern::resolve(*word) == "deep"
        ) && matches!(
            self.tokens.get(at + 1).map(|tok| &tok.kind),
            Some(Token::Pub)
        ) && matches!(
            self.tokens.get(at + 2).map(|tok| &tok.kind),
            Some(Token::Fn)
        )
    }

    /// Whether a top-level function starts at token `at`: `fn` or
    /// `deep fn`.
    fn fn_decl_at(&self, at: usize) -> bool {
        matches!(self.tokens.get(at).map(|tok| &tok.kind), Some(Token::Fn)) || self.deep_fn_at(at)
    }

    /// A top-level function, `fn name(...)` or `deep fn name(...)`; for
    /// the second the declaration starts at `deep`, and so does its
    /// recovery stub.
    fn parse_top_fn_decl(&mut self) -> Result<FnDecl> {
        if !self.deep_fn_at(self.pos) {
            return self.parse_fn_decl(self.top_level_body());
        }
        let deep = self.advance().span;
        let mark = |f: &mut FnDecl| {
            f.deep = Some(deep);
            f.span = deep.to(f.span);
        };
        let parsed = self.parse_fn_decl(self.top_level_body());
        if let Some(stub) = &mut self.fn_stub {
            mark(stub);
        }
        let mut f = parsed?;
        mark(&mut f);
        Ok(f)
    }

    /// A function declaration. When it fails behind its name, what was
    /// read of its header is left in `fn_stub` as a recovery stub: a
    /// function of that name, those parameters and that return type
    /// with an empty body, which the checker trusts for its signature
    /// and does not check, so that uses of the name are not "undefined"
    /// errors of their own.
    fn parse_fn_decl(&mut self, body: FnBody) -> Result<FnDecl> {
        let span = self.span();
        let doc = self.doc_for_span(span);
        self.expect(&Token::Fn)?;
        let (name, name_span) = self.expect_ident()?;
        // A capital starts a type, a trait or a variant, never a
        // function: a function named like a variant would never be
        // called, or would hide the prelude's.
        let text = intern::resolve(name);
        if !self.cut_short && text.starts_with(char::is_uppercase) {
            self.keep_or_count(
                Diagnostic::error(
                    Code::NameCase,
                    name_span,
                    format!(
                        "function '{text}' starts with a capital: a function's name starts with a \
                         lower-case letter"
                    ),
                )
                .with_help(format!("write `{}`", lower_name(&text))),
            );
        }
        let mut decl = FnDecl {
            name,
            params: Vec::new(),
            return_type: None,
            where_clauses: Vec::new(),
            body: Expr::new(ExprKind::Block(Vec::new()), span),
            is_pub: false,
            deep: None,
            span,
            name_span,
            is_recovery_stub: true,
            is_signature_only: false,
            doc,
        };
        match self.parse_fn_rest(&mut decl, body) {
            Ok((where_clauses, body, is_signature_only)) => {
                decl.where_clauses = where_clauses;
                decl.body = body;
                decl.is_signature_only = is_signature_only;
                decl.is_recovery_stub = false;
                decl.span = self.close(span);
                Ok(decl)
            }
            Err(e) => {
                decl.span = self.close(span);
                decl.body.span = decl.span;
                self.fn_stub = Some(decl);
                Err(e)
            }
        }
    }

    /// What follows the name of the function `decl`: its parameters and
    /// return type, which are entered in `decl` as they are read, then
    /// its where clauses, its body, and whether it has none, which only
    /// a header read under `FnBody::Optional` may.
    fn parse_fn_rest(
        &mut self,
        decl: &mut FnDecl,
        body_rule: FnBody,
    ) -> Result<(Vec<WhereClause>, Expr, bool)> {
        self.fn_header_whole = false;
        decl.params = self.parse_fn_params()?;
        if self.peek() == &Token::Arrow {
            self.advance();
            // (`-> { x: Int }` is a record type without its name.)
            if self.at(&Token::LBrace) && !self.field_name_and_colon_at(self.pos + 1) {
                return Err(Diagnostic::error(
                    Code::ExpectedType,
                    self.span(),
                    "the result type is missing: write it behind the `->`, or leave out the `->`",
                ));
            }
            decl.return_type = Some(self.parse_type_expr()?);
        }
        let where_clauses = self.parse_where_clauses_opt()?;
        self.fn_header_whole = true;
        if self.at(&Token::LBrace) {
            self.bodies += 1;
            let outer = self.fn_body.replace((decl.name, self.span()));
            let body = self.parse_block();
            self.fn_body = outer;
            self.bodies -= 1;
            Ok((where_clauses, body?, false))
        } else if body_rule == FnBody::Optional
            || !(self.nl_before()
                || self.at(&Token::RBrace)
                || self.at(&Token::Eof)
                || body_rule == FnBody::NeededInImpl && self.at(&Token::Fn))
        {
            // A method of a trait declaration, or a signature: no body.
            // The Unit placeholder keeps the AST shape uniform; the
            // is_signature_only flag is the authoritative signal. (A
            // token on the header's line that starts no body, `fn f() =
            // 1` or `fn f(): Int`, is a mistake in the header, which the
            // parse of what follows reports. A `fn` there is not: at the
            // top level the rule that each declaration starts on its own
            // line reports it, but the methods of an impl may share a
            // line, so the next method would hide that this one has no
            // body.)
            Ok((where_clauses, self.mk_expr(ExprKind::Unit, decl.span), true))
        } else {
            // Said at the header: what follows it may be lines below.
            let name = intern::resolve(decl.name);
            let err = Diagnostic::error(
                Code::ExpectedToken,
                self.close(decl.span),
                format!("`{name}` has no body: a function needs a body in braces, `{{ ... }}`"),
            );
            Err(match body_rule {
                FnBody::NeededInImpl => err.with_help(
                    "only a trait's own methods may leave out the body; to keep the trait's \
                     default, leave the method out of the impl",
                ),
                _ => err.with_help("only a trait's own methods may leave out the body"),
            })
        }
    }

    fn parse_fn_params(&mut self) -> Result<Vec<Param>> {
        let open = self.expect(&Token::LParen)?.span;
        let mut first_type_param_span: Option<Span> = None;
        self.comma_list(
            FN_PARAMETERS,
            open,
            ListEnd::Close(&Token::RParen),
            |p| {
                if p.at(&Token::Type) {
                    let type_kw_span = p.span();
                    p.advance();
                    let pattern = p.parse_simple_param_pattern()?;
                    if p.peek() == &Token::Colon {
                        return Err(Diagnostic::error(
                            Code::InvalidDeclaration,
                            p.span(),
                            "'type' parameter cannot carry a type annotation; write `type a`",
                        ));
                    }
                    if first_type_param_span.is_none() {
                        first_type_param_span = Some(type_kw_span);
                    }
                    return Ok(Param {
                        kind: ParamKind::Type,
                        pattern,
                        ty: None,
                    });
                }
                if let Some(type_span) = first_type_param_span {
                    // Point at the MISPLACED `type` keyword rather than
                    // the innocent data param that follows. The reader
                    // then sees the arrow at the thing that needs to
                    // move, not at the thing sitting in a legal place.
                    return Err(Diagnostic::error(
                        Code::InvalidDeclaration,
                        type_span,
                        "'type' parameters must come after all data parameters; move the `type` param to the end of the parameter list",
                    ));
                }
                p.parse_data_param()
            },
        )
    }

    /// A data parameter of a named function or a closure: `pattern` or
    /// `pattern: Type`.
    fn parse_data_param(&mut self) -> Result<Param> {
        let pattern = self.parse_param_pattern()?;
        self.bound_simply(&pattern);
        if self.peek() != &Token::Colon {
            self.annotate_record_as_help(&pattern);
            self.record_as_type_helps(&pattern, false, None);
        }
        let ty = if self.peek() == &Token::Colon {
            self.advance();
            Some(self.parse_type_expr()?)
        } else {
            None
        };
        Ok(Param {
            kind: ParamKind::Data,
            pattern,
            ty,
        })
    }

    /// A parameter `P { .. } as q` without a type: the refusal of the `as`
    /// writes `q: P`, as the record pattern gave the parameter its type
    /// (`bx: Box(a)` for a type with parameters).
    fn annotate_record_as_help(&mut self, pattern: &Pattern) {
        if let Some((kept, name, ty)) = self.record_as(pattern) {
            self.errors[kept].help = vec![format!("write `{name}: {ty}`")];
        }
    }

    /// Mark the name of `pattern`, just parsed as the pattern of a `let`
    /// or a parameter, as one that may take a type there, when
    /// `pattern` is that bare name.
    fn bound_simply(&mut self, pattern: &Pattern) {
        if let PatternKind::Ident(name) = pattern.kind
            && let Some(last) = self.binders.last_mut()
            && last.0 == name
        {
            last.1 = true;
        }
    }

    /// Whether the last pattern before here to bind `name` is the bare
    /// name of a `let` or a parameter, where a type may be written
    /// (`v: P`): a name bound inside a larger pattern (`let (v, n)`,
    /// `Some(v) ->`) takes none.
    fn simply_bound(&self, name: Symbol) -> bool {
        (self.binders.iter().rev())
            .find(|(bound, _)| *bound == name)
            .is_some_and(|(_, simple)| *simple)
    }

    /// Each `P { .. } as q` in `pattern` (`pattern` itself too when `top`)
    /// whose value may have no other type: the refusal of the `as` says,
    /// behind its "write `q`", that the record pattern gave the value its
    /// type. `bound` is the name of the value `pattern` itself matches,
    /// where it is one (`match v`).
    fn record_as_type_helps(&mut self, pattern: &Pattern, top: bool, bound: Option<Symbol>) {
        fn record_as_patterns<'a>(pattern: &'a Pattern, out: &mut Vec<&'a Pattern>) {
            if let PatternKind::As { pattern: inner, .. } = &pattern.kind
                && matches!(inner.kind, PatternKind::Record { .. })
            {
                out.push(pattern);
            }
            pattern.for_each_child(|child| record_as_patterns(child, out));
        }
        let mut found = Vec::new();
        record_as_patterns(pattern, &mut found);
        for one in found {
            let is_top = std::ptr::eq(one, pattern);
            if is_top && !top {
                continue;
            }
            let Some((kept, name, ty)) = self.record_as(one) else {
                continue;
            };
            let help = match bound.filter(|&value| is_top && self.simply_bound(value)) {
                Some(value) => {
                    let value = intern::resolve(value);
                    format!(
                        "and if nothing else gives `{value}` its type, write `{value}: {ty}` where \
                         `{value}` is bound"
                    )
                }
                None if is_top => format!(
                    "and if nothing else gives `{name}` its type, give the value the type `{ty}` \
                     where it is bound"
                ),
                None => format!(
                    "and if nothing else gives `{name}` its type, give the value it comes from \
                     a type that says `{name}` is a `{ty}` where that value is bound"
                ),
            };
            self.errors[kept].help.push(help);
        }
    }

    /// The refusal of the `as` of `pattern`, a `P { .. } as q`, when it
    /// is kept: its index in `errors`, the name and the type the record
    /// pattern gives the value, as written in an annotation.
    fn record_as(&self, pattern: &Pattern) -> Option<(usize, String, String)> {
        let PatternKind::As {
            pattern: inner,
            name,
            ..
        } = &pattern.kind
        else {
            return None;
        };
        let PatternKind::Record { name_span, .. } = &inner.kind else {
            return None;
        };
        // (Only a refusal that is kept gets the help: one behind the
        // first `MAX_SYNTAX_ERRORS` is only counted, and looking for the
        // type of each of thousands of them took time that grew with the
        // square of their number.)
        let kept = (self.errors.iter()).rposition(|error| {
            error.code == Code::AsBehindName && error.span.start == inner.span.start
        })?;
        let head = Span {
            end: name_span.end,
            ..inner.span
        };
        let mut ty = self.written(head)?.to_string();
        // A type with parameters is written with them (`bx: Box(a)`),
        // renamed where a name of the header has them already.
        if let PatternKind::Record {
            module: None,
            name: record,
            ..
        } = &inner.kind
            && let Some(params) = self.declared_type_params(*record)
        {
            let mut taken = self.header_names();
            taken.extend(self.names_since_declaration());
            let mut written = Vec::new();
            for param in params {
                let fresh = match taken.contains(&param) {
                    false => param,
                    true => fresh_type_var(&taken),
                };
                taken.insert(fresh);
                written.push(intern::resolve(fresh));
            }
            ty = format!("{ty}({})", written.join(", "));
        }
        Some((kept, intern::resolve(*name).to_string(), ty))
    }

    /// The parameters of the type `name` as a `type name(a, b)` of this
    /// file declares them; `None` for a type declared without them or not
    /// in this file.
    fn declared_type_params(&self, name: Symbol) -> Option<Vec<Symbol>> {
        let tokens = &self.tokens;
        let at = *self
            .type_decls
            .get_or_init(|| {
                let mut decls = std::collections::HashMap::new();
                for i in 0..tokens.len().saturating_sub(2) {
                    if let (Token::Type, Token::Ident(name), Token::LParen) =
                        (&tokens[i].kind, &tokens[i + 1].kind, &tokens[i + 2].kind)
                    {
                        decls.entry(*name).or_insert(i);
                    }
                }
                decls
            })
            .get(&name)?;
        let mut params = Vec::new();
        for tok in &tokens[at + 3..] {
            match &tok.kind {
                Token::Ident(param) => params.push(*param),
                Token::Comma => {}
                Token::RParen => break,
                _ => return None,
            }
        }
        (!params.is_empty()).then_some(params)
    }

    /// The lower-case names written from the start of the top-level
    /// declaration the current token is in up to it: the type variables
    /// in scope there (of the function's header, an impl's `for Box(a)`,
    /// an outer closure's parameters) are among them.
    fn names_since_declaration(&self) -> HashSet<Symbol> {
        let end = self.pos.min(self.tokens.len());
        let start = (0..end)
            .rev()
            .find(|&i| self.delim_depth[i] == 0 && self.starts_line[i] && self.decl_starts_at(i))
            .unwrap_or(0);
        (self.tokens[start..end].iter())
            .filter_map(|tok| match tok.kind {
                Token::Ident(name) if !is_constructor(name) => Some(name),
                _ => None,
            })
            .collect()
    }

    /// How often each name stands in the file's tokens: a name the
    /// file writes anywhere (a function, a local, a field) is not free
    /// for a name the file is told to write. Taken once per file.
    fn file_names(&self) -> &std::collections::HashMap<Symbol, usize> {
        self.file_names.get_or_init(|| {
            let mut names = std::collections::HashMap::new();
            for tok in &self.tokens {
                if let Token::Ident(name) = tok.kind {
                    *names.entry(name).or_insert(0) += 1;
                }
            }
            names
        })
    }

    /// The lower-case names written in the header around the parameter
    /// at hand: from the bracket that opens its parameter list to the
    /// `{` of a function's body, or to the `->` of a closure's
    /// parameters.
    fn header_names(&self) -> HashSet<Symbol> {
        let tokens = &self.tokens;
        let mut depth = 0usize;
        let mut start = self.pos.min(tokens.len().saturating_sub(1));
        while start > 0 {
            start -= 1;
            let kind = &tokens[start].kind;
            if kind.closes_bracket() {
                depth += 1;
            } else if kind.opens_bracket() {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
        }
        let closure = tokens[start].kind == Token::LBrace;
        let mut names = HashSet::new();
        let mut depth = 0usize;
        let mut params_closed = false;
        for tok in &tokens[start + 1..] {
            let kind = &tok.kind;
            match kind {
                Token::Eof => break,
                Token::Arrow if closure && depth == 0 => break,
                Token::LBrace if params_closed && depth == 0 => break,
                Token::Ident(name) if !is_constructor(*name) => {
                    names.insert(*name);
                }
                _ if kind.opens_bracket() => depth += 1,
                _ if kind.closes_bracket() => match depth.checked_sub(1) {
                    Some(less) => depth = less,
                    None if closure => break,
                    None => params_closed = true,
                },
                _ => {}
            }
        }
        names
    }

    /// A data parameter of a named function, trait method or closure: a
    /// name or a destructuring pattern (the type annotation is parsed
    /// by the caller). A token that cannot start a pattern is reported
    /// as a missing parameter name.
    fn parse_param_pattern(&mut self) -> Result<Pattern> {
        let start = self.pos;
        self.parse_pattern().map_err(|err| {
            if self.pos == start && err.code == Code::ExpectedPattern {
                let refused = Diagnostic::error(
                    Code::ExpectedIdentifier,
                    err.span,
                    format!("expected parameter name, found {}", self.found()),
                );
                match self.braces_hold_fields() {
                    true => refused.with_help(RECORD_PATTERN_HELP),
                    false => refused,
                }
            } else {
                err
            }
        })
    }

    fn parse_simple_param_pattern(&mut self) -> Result<Pattern> {
        let start = self.span();
        match self.peek().clone() {
            Token::Ident(name) => {
                self.advance();
                Ok(self.mk_pattern(PatternKind::Ident(name), start))
            }
            _ => {
                let refused = Diagnostic::error(
                    Code::ExpectedIdentifier,
                    self.found_span(),
                    format!("expected parameter name, found {}", self.found()),
                );
                Err(match self.braces_hold_fields() {
                    true => refused.with_help(RECORD_PATTERN_HELP),
                    false => refused,
                })
            }
        }
    }

    /// `opaque type ...` behind the `opaque` at hand: the type
    /// declaration it stands in front of.
    fn parse_type_decl_after_opaque(&mut self) -> Result<TypeDecl> {
        self.advance();
        if !self.at(&Token::Type) {
            return Err(Diagnostic::error(
                Code::ExpectedDeclaration,
                self.span(),
                "expected type after opaque",
            ));
        }
        self.parse_type_decl()
    }

    fn parse_type_decl(&mut self) -> Result<TypeDecl> {
        let span = self.span();
        let doc = self.doc_for_span(span);
        self.expect(&Token::Type)?;
        let (name, name_span) = self.expect_ident()?;
        self.refuse_foreign_type_arguments(name, false)?;

        // Optional type parameters: type Result(a, e) { ... } or type Pair(a) = (a, a)
        let mut params: Vec<Symbol> = Vec::new();
        // (The names seen, in a set: a type may have many parameters.)
        let mut seen: HashSet<Symbol> = HashSet::new();
        if self.peek() == &Token::LParen {
            let open = self.advance().span;
            let written = self.comma_list(
                "type parameter list",
                open,
                ListEnd::Close(&Token::RParen),
                Self::expect_ident,
            )?;
            if written.is_empty() {
                self.empty_parens(
                    open,
                    name,
                    "a type without parameters is declared `type {name}`",
                );
            }
            for &(param, param_span) in &written {
                let others = written.iter().map(|(other, _)| *other);
                check_type_param(&mut seen, param, param_span, others, "type")?;
                params.push(param);
            }
        }

        // Phase D: distinguish `type Foo = <type>` (alias) from
        // `type Foo { ... }` (record/enum). The lookahead is exact —
        // there is no other top-level use of `=` after a `type Name`
        // header in silt today.
        if self.at(&Token::Eq) {
            self.advance();
            let target = self.parse_type_expr()?;
            let body = TypeBody::Alias(target);
            check_type_decl_names(name, name_span, &body)?;
            return Ok(TypeDecl {
                name,
                params,
                body,
                is_pub: false,
                is_opaque: false,
                span: self.close(span),
                name_span,
                doc,
            });
        }

        let open = self.expect(&Token::LBrace)?.span;

        // Determine if this is an enum or record by peeking at the first field.
        // Record fields look like `name: Type`, enum variants look like `Name` or `Name(Type)`.
        let body = if self.is_record_body() {
            let body = self.parse_record_body(open)?;
            if matches!(&body, TypeBody::Record(fields) if fields.is_empty()) {
                self.record_without_fields(open, name, &params);
            }
            body
        } else {
            self.parse_enum_body(open)?
        };
        check_type_decl_names(name, name_span, &body)?;

        Ok(TypeDecl {
            name,
            params,
            body,
            is_pub: false,
            is_opaque: false,
            span: self.close(span),
            name_span,
            doc,
        })
    }

    fn is_record_body(&self) -> bool {
        // Look ahead: if we see `ident :` it's a record. If we see `Ident(` or `Ident,` or `Ident }` it's enum.
        // Record field names start lowercase, enum variant names start uppercase.
        // An empty body, `type Void {}`, is taken for a record, which
        // `record_without_fields` refuses.
        if self.tokens[self.pos].kind == Token::RBrace {
            return true;
        }
        // A keyword names no variant, only a field.
        if self.tokens[self.pos].kind.keyword().is_some() {
            return true;
        }
        if let Token::Ident(ref name) = self.tokens[self.pos].kind {
            // A first name that starts lower case is a field's; one that
            // starts with `_` is a field's when a `:` follows it (`_x:
            // Int`, as a later field may start with `_`), else it is
            // taken for a variant spelled with `_` (`_Red`).
            let text = intern::resolve(*name);
            match text.starts_with('_') {
                true => self.tokens.get(self.pos + 1).map(|tok| &tok.kind) == Some(&Token::Colon),
                false => text.starts_with(|c: char| c.is_lowercase()),
            }
        } else {
            false
        }
    }

    /// The error for a record's first field `name` (at `span`) spelled
    /// with a capital, which made the body an enum's; the `:` behind it
    /// is the current token.
    fn capital_field_err(&mut self, name: Symbol, span: Span) -> Diagnostic {
        let text = intern::resolve(name);
        let field = lower_name(&text);
        // The type behind the `:`, as written, for the help; whatever is
        // wrong in it is not this error's business.
        self.advance();
        let errors = self.errors.len();
        let ty = self.parse_type_expr().ok().and_then(|ty| {
            let range = ty.span.start as usize..ty.span.end as usize;
            self.source.get(range).map(str::to_string)
        });
        self.errors.truncate(errors);
        let d = Diagnostic::error(
            Code::NameCase,
            span,
            format!(
                "a type body whose first name starts with a capital is an enum's, so '{text}' \
                 reads as a variant: a record's first field starts with a lower-case letter"
            ),
        );
        d.with_help(field_fix(
            &field,
            ty.as_deref().filter(|ty| !ty.contains('\n')),
        ))
    }

    /// The fields of a record type and its closing brace; `open` is the
    /// `{` in front of them.
    fn parse_record_body(&mut self, open: Span) -> Result<TypeBody> {
        let mut first = true;
        let fields = self.comma_list(RECORD_TYPE, open, ListEnd::Close(&Token::RBrace), |p| {
            if p.at(&Token::Pub) && p.next_on_line() != Some(&Token::Colon) {
                return Err(Diagnostic::error(
                    Code::UnsupportedSyntax,
                    p.span(),
                    "a field has no `pub` of its own: leave it out, the fields of a `pub type` \
                     are seen wherever the type is",
                ));
            }
            let (name, name_span) = p.expect_field_name()?;
            // The body was taken for a record because its first name is
            // lower case. A first name without `:` that looks like an
            // enum variant may be a variant spelled in lower case.
            if std::mem::take(&mut first) && p.peek() != &Token::Colon {
                let text = intern::resolve(name);
                return Err(Diagnostic::error(
                    Code::ExpectedToken,
                    name_span,
                    format!(
                        "expected `:` after record field '{text}'; if '{text}' is meant as an \
                             enum variant, variant names start with an uppercase letter, e.g. `{}`",
                        capitalized(&text)
                    ),
                ));
            }
            p.expect(&Token::Colon)?;
            let ty = p.parse_type_expr()?;
            // Every field starts lower case, not only the first one that
            // made the body a record's. The field goes on under its
            // lower-case name, so the program's uses of it check.
            let mut name = name;
            if !p.cut_short && intern::resolve(name).starts_with(char::is_uppercase) {
                let text = intern::resolve(name);
                let field = lower_name(&text);
                let written = (p.source)
                    .get(ty.span.start as usize..ty.span.end as usize)
                    .filter(|ty| !ty.contains('\n'));
                let d = Diagnostic::error(
                    Code::NameCase,
                    name_span,
                    format!(
                        "record field '{text}' starts with a capital: a record's fields \
                         start with a lower-case letter"
                    ),
                );
                p.keep_or_count(d.with_help(field_fix(&field, written)));
                name = intern::intern(&field);
            }
            Ok(RecordField {
                name,
                name_span,
                ty,
            })
        })?;
        Ok(TypeBody::Record(fields))
    }

    /// The variants of an enum and its closing brace; `open` is the `{`
    /// in front of them.
    fn parse_enum_body(&mut self, open: Span) -> Result<TypeBody> {
        let mut first = true;
        let variants = self.comma_list(
            "enum variant list",
            open,
            ListEnd::Close(&Token::RBrace),
            |p| {
                let (name, name_span) = p.expect_ident()?;
                // The body was taken for an enum because its first name is
                // upper case. A `:` behind it makes it a record field
                // spelled with a capital (`Date: String`).
                if std::mem::take(&mut first) && p.peek() == &Token::Colon {
                    return Err(p.capital_field_err(name, name_span));
                }
                let fields = if p.at_on_line(&Token::LBrace) {
                    p.braced_variant(name)?
                } else if p.at_on_line(&Token::LParen) {
                    let open = p.advance().span;
                    let fields = p.comma_list(
                        "enum variant field list",
                        open,
                        ListEnd::Close(&Token::RParen),
                        Self::parse_type_expr,
                    )?;
                    if fields.is_empty() {
                        p.empty_parens(open, name, "a variant without fields is written `{name}`");
                    }
                    fields
                } else {
                    Vec::new()
                };
                Ok(EnumVariant {
                    name,
                    name_span,
                    fields,
                })
            },
        )?;
        Ok(TypeBody::Enum(variants))
    }

    /// A variant `name` declared with named fields in braces, `Circle {
    /// radius: Float }`, the `{` being the current token: an error (a
    /// variant's fields are written in parentheses), and the fields'
    /// types as the variant's, so that the rest of the program checks.
    fn braced_variant(&mut self, name: Symbol) -> Result<Vec<TypeExpr>> {
        let open = self.advance().span;
        let text = intern::resolve(name);
        let errors = self.errors.len();
        let parsed = self.parse_record_body(open);
        self.errors.truncate(errors);
        let d = Diagnostic::error(
            Code::ExpectedToken,
            open,
            format!("the fields of variant '{text}' are written in parentheses, not braces"),
        );
        let fields = match parsed {
            Ok(TypeBody::Record(fields)) if !fields.is_empty() => fields,
            // A variant without fields is written bare; the variants
            // after it go on.
            Ok(_) => {
                self.keep_or_count(d.with_help(format!(
                    "a variant without fields is written bare: write `{text}`"
                )));
                return Ok(Vec::new());
            }
            Err(_) => {
                return Err(d.with_help(format!("write `{text}(Int)`, a type for each field")));
            }
        };
        let types: Option<Vec<&str>> = fields.iter().map(|f| self.written(f.ty.span)).collect();
        let d = match types {
            Some(types) => {
                let named: Vec<String> = (fields.iter().zip(&types))
                    .map(|(f, ty)| format!("{}: {ty}", intern::resolve(f.name)))
                    .collect();
                d.with_help(format!("write `{text}({})`", types.join(", ")))
                    .with_help(format!(
                        "or, to name the fields, declare a record, `type {text} {{ {} }}`, \
                         and write the variant `{text}({text})`",
                        named.join(", ")
                    ))
            }
            None => d,
        };
        self.keep_or_count(d);
        Ok(fields.into_iter().map(|f| f.ty).collect())
    }

    /// Parse an optional `where` clause list. Consumes the `where` token
    /// if present: comma-separated clauses, one for each type variable,
    /// whose bounds `+` joins (`where a: Equal + Hash, b: Show`). A
    /// variable that two clauses name is an error, with the clause the
    /// two make as its help. Returns an empty Vec if no `where` token is
    /// present.
    ///
    /// The list ends in front of the `{` of the body, or with its last
    /// clause where there is no body (a trait's method signature).
    fn parse_where_clauses_opt(&mut self) -> Result<Vec<WhereClause>> {
        if self.peek() != &Token::Where {
            return Ok(Vec::new());
        }
        let open = self.advance().span;
        let end = ListEnd::BeforeOrNothing(&Token::LBrace);
        let clauses = self.comma_list("where clause", open, end, |p| {
            let (type_param, param_span) = p.expect_ident()?;
            p.expect(&Token::Colon)?;
            let mut written = Vec::new();
            let mut bound = |p: &mut Self| -> Result<WhereClause> {
                let start = p.pos;
                let clause = p.parse_trait_ref()?.bound_on(type_param);
                written.push(p.text_of(start..p.pos));
                Ok(clause)
            };
            let mut bounds = vec![bound(p)?];
            // Multi-trait bounds: `where a: Equal + Hash`
            while p.at_on_line(&Token::Plus) {
                p.advance();
                bounds.push(bound(p)?);
            }
            Ok((type_param, param_span, written, bounds))
        })?;
        if clauses.is_empty() {
            // `where {`: the first clause is missing.
            self.expect_ident()?;
        }
        let mut seen = std::collections::HashSet::new();
        for (param, span, ..) in &clauses {
            if seen.insert(*param) {
                continue;
            }
            let mut all: Vec<&str> = Vec::new();
            for bound in (clauses.iter())
                .filter(|(p, ..)| p == param)
                .flat_map(|(_, _, written, _)| written.iter().map(String::as_str))
            {
                if !all.contains(&bound) {
                    all.push(bound);
                }
            }
            return Err(Diagnostic::error(
                Code::InvalidDeclaration,
                *span,
                format!("type variable '{param}' is named twice in this where clause"),
            )
            .with_help(format!(
                "join its bounds with '+': where {param}: {}",
                all.join(" + ")
            )));
        }
        Ok(clauses
            .into_iter()
            .flat_map(|(.., bounds)| bounds)
            .collect())
    }

    /// Keep the header of an impl refused at its target (`trait T for
    /// (Int, String)`, `trait T for Box((a, a))`): a use it would be for
    /// owes no error of its own (`Program::refused_impls`).
    fn refuse_impl_header(
        &mut self,
        trait_module: Option<Qualifier>,
        (trait_name, trait_name_span): (Symbol, Span),
        trait_args: &[TypeExpr],
        target: TypeExpr,
    ) {
        self.refused_impls.push(RefusedImpl {
            trait_module,
            trait_name,
            trait_name_span,
            trait_res: None,
            trait_args: trait_args.to_vec(),
            target,
            header: None,
            implementable: false,
        });
    }

    /// The text of `span` as written, when it stands on one line (for a
    /// help that repeats what the program wrote).
    fn written(&self, span: Span) -> Option<&'src str> {
        (self.source)
            .get(span.start as usize..span.end as usize)
            .filter(|text| !text.contains('\n'))
    }

    /// The tokens `range` (indices) as `silt fmt` spaces a type: each
    /// token's text, a space after `,` and `:` and around `->`, none
    /// elsewhere (`Conv( List(  Int ) )` is `Conv(List(Int))`).
    fn text_of(&self, range: std::ops::Range<usize>) -> String {
        let mut out = String::new();
        for tok in self.tokens.get(range).unwrap_or_default() {
            let text = &self.source[tok.span.start as usize..tok.span.end as usize];
            match tok.kind {
                Token::Arrow => out.push_str(" -> "),
                Token::Comma => out.push_str(", "),
                Token::Colon => out.push_str(": "),
                _ => out.push_str(text),
            }
        }
        out
    }

    /// Parse a name that may carry one module qualifier: `Shape` or
    /// `m.Shape`. Returns the qualifier, the name and the name's span.
    /// `what` names the thing for the error about a second qualifier
    /// (module paths have one segment).
    fn parse_qualified_name(&mut self, what: &str) -> Result<(Option<Qualifier>, Symbol, Span)> {
        let ascribed = self.pos > 0 && self.tokens[self.pos - 1].kind == Token::As;
        let name = self.parse_name_and_qualifier(what)?;
        self.refuse_foreign_type_arguments(name.1, ascribed)?;
        Ok(name)
    }

    /// Refuse type arguments in `<..>` or `[..]` glued to the name
    /// `name` of a type or a trait, just read. (`x as Int<y`, where the
    /// type is `ascribed`, is a comparison, unless the `>` that closes
    /// the `<` ends the expression.)
    fn refuse_foreign_type_arguments(&self, name: Symbol, ascribed: bool) -> Result<()> {
        let glued = self.pos > 0 && self.tokens[self.pos - 1].span.end == self.span().start;
        let foreign = match self.peek() {
            Token::Lt if ascribed => self
                .type_arguments_end()
                .and_then(|at| self.tokens.get(at + 1))
                .is_some_and(|tok| {
                    tok.kind.closes_bracket()
                        || matches!(tok.kind, Token::Comma | Token::Arrow | Token::Eof)
                }),
            Token::Lt | Token::LBracket => true,
            _ => false,
        };
        match glued && foreign && is_constructor(name) {
            true => Err(Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                self.type_arguments_text(name),
            )),
            false => Ok(()),
        }
    }

    fn parse_name_and_qualifier(
        &mut self,
        what: &str,
    ) -> Result<(Option<Qualifier>, Symbol, Span)> {
        let (first, first_span) = self.expect_ident()?;
        if !self.at_on_line(&Token::Dot) || !matches!(self.next_on_line(), Some(Token::Ident(_))) {
            return Ok((None, first, first_span));
        }
        self.advance();
        let (name, name_span) = self.expect_ident()?;
        if self.at_on_line(&Token::Dot) && matches!(self.next_on_line(), Some(Token::Ident(_))) {
            return Err(Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                format!(
                    "a {what} has at most one qualifier: '{}.{}.' has more than one segment",
                    intern::resolve(first),
                    intern::resolve(name)
                ),
            ));
        }
        let module = Qualifier {
            name: first,
            span: first_span,
        };
        Ok((Some(module), name, name_span))
    }

    /// Parse a trait reference in a where clause or a supertrait list:
    /// a bare or qualified name (`Display`,
    /// `m.Describe`) with an optional argument list (`TryInto(Int)`,
    /// `Convert(a, b)`).
    fn parse_trait_ref(&mut self) -> Result<TraitRef> {
        let (module, name, name_span) = self.parse_qualified_name("trait name")?;
        let args = if self.at_on_line(&Token::LParen) {
            self.parse_trait_args(name)?
        } else {
            Vec::new()
        };
        Ok(TraitRef {
            module,
            name,
            args,
            span: name_span,
            res: None,
        })
    }

    /// The argument list of a trait: `(Int)` in `TryInto(Int)`, `(a, b)`
    /// in `trait Convert(a, b)`.
    /// The argument list of the trait `name`.
    fn parse_trait_args(&mut self, name: Symbol) -> Result<Vec<TypeExpr>> {
        let open = self.expect(&Token::LParen)?.span;
        let args = self.comma_list(
            "trait argument list",
            open,
            ListEnd::Close(&Token::RParen),
            Self::parse_type_expr,
        )?;
        if args.is_empty() {
            self.empty_parens(
                open,
                name,
                "write the trait's arguments in them, or `{name}` alone for a trait that takes none",
            );
        }
        Ok(args)
    }

    fn parse_trait_or_impl(&mut self) -> Result<Decl> {
        let span = self.span();
        let doc = self.doc_for_span(span);
        self.expect(&Token::Trait)?;
        // `trait m.Describe for T` names an imported trait; a declaration's
        // name has no qualifier (checked below, once the form is known).
        let (trait_module, name, name_span) = self.parse_qualified_name("trait name")?;

        // Parse optional trait-level parameters: `trait Foo(a, b) { ... }`
        // on the declaration side, or `trait Foo(Int, String) for T { ... }`
        // on the impl side. Both forms use the same `Name(...)` syntax;
        // the downstream `for`/`fn`/`{` dispatch tells us which.
        //
        // For the declaration form, args must be lowercase idents (fresh
        // type-var binders). For the impl form, args can be any type
        // expression (concrete types, generics, or tyvars from a
        // parameterized impl target).
        let trait_args: Vec<TypeExpr> = if self.at_on_line(&Token::LParen) {
            self.parse_trait_args(name)?
        } else {
            Vec::new()
        };

        // Parse optional supertrait bounds: `trait Ordered: Equal + Hash { ... }`
        // or parameterized forms `trait Sub(a): Super(a) + Other(Int)`.
        // Disambiguation: `:` after the trait name is unambiguous because impls
        // use `for` and decls use `{` or `fn`.
        let supertraits: Vec<TraitRef> = if self.at_on_line(&Token::Colon) {
            self.advance();
            let mut traits = vec![self.parse_trait_ref()?];
            while self.at_on_line(&Token::Plus) {
                self.advance();
                traits.push(self.parse_trait_ref()?);
            }
            traits
        } else {
            Vec::new()
        };

        // `trait Display for User { ... }` is an impl
        // `trait Display { ... }` is a declaration. The disambiguation
        // accepts `where` too, for the form
        // `trait Foo(a) where a: Bound { ... }`. A word behind the
        // header can only be the `for` of an impl.
        let word = match self.peek() {
            Token::Ident(word) => Some(intern::resolve(*word)),
            _ => None,
        };
        let is_for = word.as_deref() == Some("for");
        if !is_for && (word.is_none() || !supertraits.is_empty()) {
            // Trait declaration. For the decl form, `trait_args` holds the
            // trait's type parameters; they must be lowercase idents.
            // Reported once the declaration is parsed, so that parsing
            // resumes after it.
            // A trait's name starts with a capital, as a type's does: a
            // lower-case one could never be implemented or called.
            let text = intern::resolve(name);
            if trait_module.is_none() && !self.cut_short && text.starts_with(char::is_lowercase) {
                self.keep_or_count(Diagnostic::error(
                    Code::NameCase,
                    name_span,
                    format!(
                        "trait name '{text}' must start with an uppercase letter, e.g. `trait {}`",
                        capitalized(&text)
                    ),
                ));
            }
            let qualified_name_error = trait_module.map(|module| {
                Diagnostic::error(
                    Code::InvalidDeclaration,
                    module.span,
                    format!(
                        "a trait declaration's name has no qualifier: declare `trait {}` \
                         in its own module",
                        intern::resolve(name)
                    ),
                )
            });
            let mut params: Vec<Symbol> = Vec::new();
            let mut seen: HashSet<Symbol> = HashSet::new();
            for arg in &trait_args {
                // Point the caret at the
                // offending argument's own span, not the enclosing
                // `trait` keyword. Each arg carries its own span now.
                let arg_span = arg.span;
                let TypeExprKind::Named {
                    module: None,
                    name: arg_sym,
                    ..
                } = &arg.kind
                else {
                    return Err(Diagnostic::error(
                        Code::InvalidDeclaration,
                        arg_span,
                        "trait declaration parameters must be lowercase type variables \
                             (e.g. `trait TryInto(b) { ... }`)",
                    ));
                };
                let others = trait_args.iter().filter_map(|other| match &other.kind {
                    TypeExprKind::Named { name, .. } => Some(*name),
                    _ => None,
                });
                check_type_param(&mut seen, *arg_sym, arg_span, others, "trait")?;
                params.push(*arg_sym);
            }
            // Trait-level where bounds on trait params:
            // `trait Foo(a) where a: Display { ... }`. Each impl must
            // supply a concrete type arg satisfying the bounds.
            let param_where_clauses = self.parse_where_clauses_opt()?;
            let open = self.expect(&Token::LBrace).map_err(|err| {
                err.with_help(format!(
                    "a trait's methods stand in braces; one without methods is `trait {} {{}}`",
                    intern::resolve(name)
                ))
            })?;
            let open = open.span;
            let methods = self.parse_methods(open, "trait body", FnBody::Optional)?;
            if let Some(error) = qualified_name_error {
                return Err(error);
            }
            Ok(Decl::Trait(TraitDecl {
                name,
                name_span,
                params,
                supertraits,
                param_where_clauses,
                methods,
                is_pub: false,
                span: self.close(span),
                doc,
            }))
        } else {
            // Must be `for Type { ... }`  or  `for Type(params...) { ... }`.
            // Supertrait bounds (`trait X: A for Int { ... }`) are not allowed
            // on impls — supertraits live on the trait decl only.
            if !supertraits.is_empty() {
                return Err(Diagnostic::error(
                    Code::InvalidDeclaration,
                    span,
                    "supertrait bounds (`: Trait`) are only allowed on trait \
                     declarations, not on trait impls",
                ));
            }
            if !is_for {
                let d = Diagnostic::error(
                    Code::ExpectedToken,
                    self.span(),
                    format!("expected `for`, found {}", self.found()),
                );
                return Err(match (word.as_deref(), self.next_on_line()) {
                    (Some("extends"), Some(Token::Ident(base))) => d.with_help(format!(
                        "a supertrait is written behind a `:`, `trait {}: {} {{ ... }}`",
                        intern::resolve(name),
                        intern::resolve(*base)
                    )),
                    _ => d.with_help(
                        "an impl is written `trait Show for Point { ... }`, a trait of its own \
                         `trait Show { ... }`",
                    ),
                });
            }
            self.advance();
            // No trait has a lower-case name (see the declaration above):
            // the impl is refused at the name, not as an impl of a trait
            // that is not declared.
            // The help writes the impl's header with the name a trait
            // can have (`trait geo.Area for W`).
            let text = intern::resolve(name);
            if text.starts_with(char::is_lowercase) {
                let errors = self.errors.len();
                let target = self.parse_type_expr().ok();
                self.errors.truncate(errors);
                // (The name with a capital; of another module's trait, as
                // the naming rule writes it: `geo.my_shape` is
                // `geo.MyShape`. The resolver writes in its place the trait
                // the module has under the name but for case and `_`.)
                let meant = match trait_module {
                    None => capitalized(&text),
                    Some(_) => camel_cased(&text),
                };
                let refusal = Diagnostic::error(
                    Code::NameCase,
                    name_span,
                    format!("trait name '{text}' must start with an uppercase letter"),
                );
                let Some(target) = target else {
                    return Err(refusal.with_help(format!("write `{meant}`")));
                };
                let header = self
                    .written(Span {
                        end: name_span.start,
                        ..span
                    })
                    .zip(self.written(Span {
                        start: name_span.end,
                        end: target.span.end,
                        ..span
                    }))
                    .map(|(before, after)| (before.to_string(), after.to_string()));
                let refused = RefusedImpl {
                    trait_module,
                    trait_name: intern::intern(&meant),
                    trait_name_span: name_span,
                    trait_res: None,
                    trait_args: trait_args.clone(),
                    target,
                    header,
                    implementable: false,
                };
                let help = refused.help();
                self.refused_impls.push(refused);
                return Err(refusal.with_help(help));
            }
            let target_span = self.span();
            let target_te = self.parse_type_expr()?;
            let header_span = Span {
                end: target_te.span.end,
                ..span
            };

            // Accept only `Named(head)`, `Generic(head, args)` or the
            // unit type `()` (whose name is `()`) as the impl target.
            // Reject tuple/fn targets — those have no stable "head
            // symbol" for method_table keying or for the compiler's
            // `TypeName.method_name` qualified-name form.
            // The head-name span: for `for Int` it's `Int`'s span; for
            // `for m.Box(a)` it's `Box`'s span.
            let (target_module, target, target_type_span, target_type_args) = match target_te.kind {
                TypeExprKind::Named {
                    module,
                    name,
                    name_span,
                } => (module, name, name_span, Vec::new()),
                TypeExprKind::Generic {
                    module,
                    name,
                    name_span,
                    args,
                } => (module, name, name_span, args),
                TypeExprKind::Tuple(ref elems) if elems.is_empty() => {
                    (None, intern::intern("()"), target_te.span, Vec::new())
                }
                _ => {
                    let refusal = Diagnostic::error(
                        Code::InvalidTraitImpl,
                        target_span,
                        crate::ast::IMPL_TARGET_NOT_NAMED,
                    );
                    // (A tuple type is named `Tuple`: the header in that
                    // spelling.)
                    // (Not when that spelling is refused in turn, for a
                    // variable written twice.)
                    let help = match &target_te.kind {
                        TypeExprKind::Tuple(elems) if elems.len() >= 2 => {
                            match written_twice(elems) {
                                Some(twice) => Some(format!(
                                    "a tuple type is written `Tuple(..)` in an impl's header, \
                                     with each type variable once: '{twice}' is written twice"
                                )),
                                None => {
                                    let before = self.written(Span {
                                        end: target_te.span.start,
                                        ..span
                                    });
                                    let parts: Option<Vec<&str>> =
                                        elems.iter().map(|e| self.written(e.span)).collect();
                                    before.zip(parts).map(|(before, parts)| {
                                        format!("write `{before}Tuple({})`", parts.join(", "))
                                    })
                                }
                            }
                        }
                        _ => None,
                    };
                    self.refuse_impl_header(
                        trait_module,
                        (name, name_span),
                        &trait_args,
                        target_te,
                    );
                    return Err(match help {
                        Some(help) => refusal.with_help(help),
                        None => refusal,
                    });
                }
            };

            // The type variables of the target args, each a binder. An
            // argument may be any type (`trait X for Box(Int)`, one impl
            // for one instantiation; that no two impls overlap the checker
            // says), or `_`, the argument a trait of type constructors maps
            // over (`trait Functor for Option(_)`), which binds nothing;
            // where it may stand the checker says. Binders must be distinct
            // (no `Pair(a, a)`).
            if let Some(twice) = written_twice(&target_type_args) {
                // (`Tuple(..)` is the tuple type of its parts, for which
                // the refused impl would be.)
                let kind = match target_module.is_none() && intern::resolve(target) == "Tuple" {
                    true => TypeExprKind::Tuple(target_type_args.clone()),
                    false => TypeExprKind::Generic {
                        module: target_module,
                        name: target,
                        name_span: target_type_span,
                        args: target_type_args.clone(),
                    },
                };
                let target = TypeExpr::new(kind, target_span);
                self.refuse_impl_header(trait_module, (name, name_span), &trait_args, target);
                return Err(Diagnostic::error(
                    Code::InvalidTraitImpl,
                    target_span,
                    crate::ast::binder_written_twice(twice),
                ));
            }
            let mut target_param_names: Vec<Symbol> = Vec::new();
            for arg in &target_type_args {
                arg.each_type_var(&mut |name, _, _| target_param_names.push(name));
            }

            // Optional impl-level where clauses:
            //   trait Greet for Box(a) where a: Greet { ... }
            // Constraints here apply to every method in the impl body
            // (appended to each method's scheme during register_trait_impl).
            // Multi-trait bounds via `+` are supported: `where a: Show + Hash`.
            let where_clauses = self.parse_where_clauses_opt()?;
            let open = self.expect(&Token::LBrace)?.span;
            let methods = self.parse_methods(open, "impl body", FnBody::NeededInImpl)?;
            Ok(Decl::TraitImpl(TraitImpl {
                trait_module,
                trait_name: name,
                trait_res: None,
                trait_name_span: name_span,
                trait_args,
                target_module,
                target_type: target,
                target_res: None,
                target_type_span,
                header_span,
                target_type_args,
                target_param_names,
                where_clauses,
                methods,
                evidence: Default::default(),
                args_key: crate::defs::ImplArgs::none(),
                shown_args: String::new(),
                instance: None,
                span: self.close(span),
            }))
        }
    }

    fn parse_import(&mut self) -> Result<Decl> {
        let import_span = self.expect(&Token::Import)?.span;
        // `import "list"`: the module is named, not quoted.
        if let Token::StringLit(text) = self.peek() {
            // (The text echoed only where it is a module name.)
            let is_name = |part: &str| {
                part.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
                    && part
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            };
            let message = match !text.is_empty() && text.split('.').all(is_name) {
                true => {
                    format!("a module is imported by its name, without quotes: `import {text}`")
                }
                false => "a module is imported by its name, without quotes, as in `import list`: \
                          a module name is lowercase letters, digits and `_`"
                    .to_string(),
            };
            return Err(Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                message,
            ));
        }
        // `import match`: a keyword names no module.
        if let Some(keyword) = self.peek().keyword() {
            return Err(Diagnostic::error(
                Code::ExpectedIdentifier,
                self.span(),
                format!("`{keyword}` is a keyword of silt, so no module is named by it"),
            ));
        }
        let (name, _) = self.expect_ident()?;
        if let Some(d) = self.foreign_import(name) {
            return Err(d);
        }

        // `.{ ... }` and `as` may continue the import on the next line;
        // anything else there starts the next declaration.
        if self.at(&Token::Dot) {
            self.advance();
            // `import shapes.circle`: a module path is one name, and the
            // items of a module are imported in braces.
            if let Token::Ident(item) = self.peek() {
                let (module, item) = (intern::resolve(name), intern::resolve(*item));
                return Err(Diagnostic::error(
                    Code::UnsupportedSyntax,
                    self.span(),
                    format!("a module path is one name: there is no module `{module}.{item}`"),
                )
                .with_help(format!(
                    "a file in a subdirectory of src/ is not a module; to import `{item}` of \
                     module '{module}', write `import {module}.{{ {item} }}`"
                )));
            }
            let open = self.expect(&Token::LBrace)?.span;
            let items = self.comma_list(
                "selective import list",
                open,
                ListEnd::Close(&Token::RBrace),
                Self::expect_ident,
            )?;
            Ok(Decl::Import(
                ImportTarget::Items(name, items),
                self.close(import_span),
            ))
        } else if self.at(&Token::As) {
            self.advance();
            let (alias, alias_span) = self.expect_ident()?;
            // A capital starts a type, a trait or a variant, never a
            // module: an alias named like a type or a variant would hide
            // it (`import math as Float` made `Float.from_int` a member
            // of math). The import is refused whole, so the alias hides
            // nothing in the rest of the file.
            let text = intern::resolve(alias);
            if text.starts_with(char::is_uppercase) {
                let module = intern::resolve(name);
                let lower = lower_name(&text);
                let refused = Diagnostic::error(
                    Code::NameCase,
                    alias_span,
                    format!(
                        "module alias '{text}' starts with a capital: a module's name starts with \
                         a lower-case letter"
                    ),
                );
                // (Only a refusal that is kept gets the help: one behind
                // the first `MAX_SYNTAX_ERRORS` is only counted.)
                if self.errors.len() >= MAX_SYNTAX_ERRORS {
                    return Err(refused);
                }
                // The name the help writes is free: no builtin module's,
                // and none the file writes anywhere (a function, a
                // local that would hide the module where it is used),
                // else written as the help writes it the import would be
                // refused again. The module's own name stands once in
                // this import.
                let names = self.file_names();
                let fix = if lower == module && names.get(&name).copied().unwrap_or(0) <= 1 {
                    format!("import {module}")
                } else {
                    let mut free = lower;
                    while crate::module::is_builtin_module(&free)
                        || names.contains_key(&intern::intern(&free))
                    {
                        free.push('_');
                    }
                    format!("import {module} as {free}")
                };
                return Err(refused.with_help(format!("write `{fix}`")));
            }
            Ok(Decl::Import(
                ImportTarget::Alias(name, alias, alias_span),
                self.close(import_span),
            ))
        } else {
            Ok(Decl::Import(
                ImportTarget::Module(name),
                self.close(import_span),
            ))
        }
    }

    /// The error of what stands at the cursor behind `import name`:
    /// `import std::list`, `import list, map`.
    fn foreign_import(&self, name: Symbol) -> Option<Diagnostic> {
        if self.nl_before() {
            return None;
        }
        let path = self.found() == "::";
        if !path && !self.at(&Token::Comma) {
            return None;
        }
        // The names behind the first one, each behind its `::` or `,`.
        let step = if path { 3 } else { 2 };
        let mut names = vec![name];
        let mut at = self.pos;
        while !self.starts_line[at]
            && self.tokens[at].kind == self.tokens[self.pos].kind
            && let Some(Token::Ident(name)) = self.tokens.get(at + step - 1).map(|tok| &tok.kind)
        {
            names.push(*name);
            at += step;
        }
        let whole = names.len() > 1 && (self.starts_line[at] || self.tokens[at].kind == Token::Eof);
        if !path {
            let d = Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                "an `import` names one module",
            );
            let each: Vec<String> = (names.iter())
                .map(|name| format!("`import {name}`"))
                .collect();
            return Some(match whole {
                true => d.with_help(format!(
                    "write {}, each on a line of its own",
                    each.join(", ")
                )),
                false => d,
            });
        }
        let builtin = |name: Symbol| crate::module::is_builtin_module(&intern::resolve(name));
        let last = *names.last()?;
        let before = names[names.len().saturating_sub(2)];
        let fix = match whole {
            false => None,
            // (`list::map` is an item of `list`, not the module `map`.)
            true if builtin(before) || is_constructor(last) => {
                Some(format!("import {before}.{{ {last} }}"))
            }
            true if builtin(last) => Some(format!("import {last}")),
            true => None,
        };
        let d = Diagnostic::error(
            Code::UnsupportedSyntax,
            self.found_span(),
            "a module is imported by one name, not by a path with `::`",
        );
        Some(match fix {
            Some(fix) => d.with_help(format!("write `{fix}`")),
            None => {
                d.with_help("a module is `import name`, and items of it are `import name.{ item }`")
            }
        })
    }

    // ── Type expressions ─────────────────────────────────────────────

    fn parse_type_expr(&mut self) -> Result<TypeExpr> {
        let before = (self.pos.checked_sub(1)).map(|at| self.tokens[at].kind.clone());
        let ty = self.nested(
            "type nesting exceeds maximum depth",
            Self::parse_type_expr_inner,
        )?;
        // `Self::Item`, `Option::Int`: a path silt does not have, said
        // where the type ends rather than where the next construct
        // would have started.
        if !self.nl_before() && self.found() == "::" {
            return Err(Diagnostic::error(
                Code::ExpectedToken,
                self.found_span(),
                "expected the end of the type, found ::",
            )
            .with_help(
                "silt has no `::`: a type of a module is written `m.Type`, and a type a trait \
                 leaves to each impl is a parameter of the trait, `trait Stream(item)`",
            ));
        }
        // (`x as Int?` is `(x as Int)?`, and `type C = A | B` is told
        // how variants are declared.)
        if self.at_on_line(&Token::Question) && before != Some(Token::As) {
            let d = Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                "silt has no `?` on a type: a value that may be missing is an `Option`",
            );
            return Err(match self.written(ty.span) {
                Some(ty) => d.with_help(format!("write `Option({ty})`")),
                None => d,
            });
        }
        if self.at_on_line(&Token::Bar) && !matches!(before, Some(Token::As | Token::Eq)) {
            return Err(self.type_union(&ty));
        }
        Ok(ty)
    }

    /// The error of the `|` at the cursor, behind the type `first`: `Int |
    /// String`.
    fn type_union(&mut self, first: &TypeExpr) -> Diagnostic {
        let d = Diagnostic::error(
            Code::UnsupportedSyntax,
            self.span(),
            "silt has no `|` between types: a value of one type or another is an enum's",
        );
        self.advance();
        let errors = self.errors.len();
        let second = self.parse_type_expr();
        self.errors.truncate(errors);
        let texts =
            (second.ok()).and_then(|ty| self.written(first.span).zip(self.written(ty.span)));
        match texts {
            Some((first, second)) => d.with_help(format!(
                "declare `type Either {{ First({first}), Second({second}) }}`, and write `Either`"
            )),
            None => d.with_help("declare a type with a variant for each"),
        }
    }

    /// The rest of a function type after its `Fn`: `(A, B) -> C`.
    fn parse_fn_type_rest(&mut self, start: Span) -> Result<TypeExpr> {
        let open = self.expect(&Token::LParen)?.span;
        let params = self.comma_list(
            "function type parameter list",
            open,
            ListEnd::Close(&Token::RParen),
            Self::parse_type_expr,
        )?;
        self.expect(&Token::Arrow)?;
        let ret = self.parse_type_expr()?;
        Ok(self.mk_type(TypeExprKind::Function(params, Box::new(ret)), start))
    }

    fn parse_type_expr_inner(&mut self) -> Result<TypeExpr> {
        // Capture the start-of-type-expr span
        // so every TypeExpr node anchors its own span. Used by trait-
        // header diagnostics (parse_trait_or_impl) to point at the
        // offending argument rather than the outer `trait` keyword.
        let start = self.span();

        // Function type: Fn(A, B) -> C
        //
        // Only commit to the function-type form when `Fn` is followed by
        // `(`. Bare `Fn` (e.g. `trait Show for Fn { ... }`) must fall
        // through to the regular Named-type path so `Fn` lands as
        // `TypeExprKind::Named("Fn")` and the trait-impl machinery
        // registers under the canonical `("T", "Fn")` key. Without the
        // peek-ahead, `for Fn { ... }` wedged the parser at `expected (`.
        if matches!(self.peek(), Token::Ident(s) if *s == intern::intern("Fn"))
            && matches!(self.next_on_line(), Some(Token::LParen))
        {
            self.advance();
            return self.parse_fn_type_rest(start);
        }
        // `fn(Int) -> Int` in a type: the keyword spelling of `Fn`.
        if self.at(&Token::Fn) && matches!(self.next_on_line(), Some(Token::LParen)) {
            self.advance();
            // The type as it is written, behind `Fn` instead of `fn`.
            let rest = self.parse_fn_type_rest(start).ok().and_then(|ty| {
                self.source
                    .get(start.end as usize..ty.span.end as usize)
                    .filter(|rest| !rest.contains('\n'))
            });
            let hint = match rest {
                Some(rest) => format!("`Fn{rest}`"),
                None => "`Fn(...) -> ...`".to_string(),
            };
            return Err(Diagnostic::error(
                Code::ExpectedType,
                start,
                format!(
                    "expected a type, found fn: a function type is written with `Fn`; \
                     did you mean {hint}?"
                ),
            ));
        }
        // Tuple type: (A, B, ...)
        // Parentheses, as in an expression: `()` is the unit type, `(T)`
        // is `T`, and a comma makes a tuple, `(T,)` the tuple of one.
        if self.at(&Token::LParen) {
            self.advance();
            if self.at(&Token::RParen) {
                self.advance();
                return Ok(self.mk_type(TypeExprKind::Tuple(Vec::new()), start));
            }
            let close = Token::RParen;
            if self.at(&Token::Eof) || self.at_foreign_closer(&close) || self.at_fn_decl() {
                return Err(self.unclosed_list_err("tuple type", start, &close));
            }
            let first = self.parse_type_expr()?;
            if self.at_on_line(&Token::Arrow) {
                return Err(self.arrow_fn_type_error(start, &first));
            }
            if self.at(&Token::RParen) {
                self.advance();
                return Ok(first);
            }
            if !self.at(&Token::Comma) {
                return Err(self.unclosed_list_err("tuple type", start, &close));
            }
            self.advance();
            let mut elems = vec![first];
            elems.extend(self.comma_list(
                "tuple type",
                start,
                ListEnd::Close(&close),
                Self::parse_type_expr,
            )?);
            return Ok(self.mk_type(TypeExprKind::Tuple(elems), start));
        }
        // Braces of fields where a type stands: a record type is written
        // by its name.
        if self.at(&Token::LBrace) {
            return Err(Diagnostic::error(
                Code::ExpectedType,
                start,
                "expected a type, found {",
            )
            .with_help("a record type is declared with a name, `type P { x: Int }`, and written by it, `P`"));
        }
        // (Where a type is needed and something else stands: `x: )`,
        // `type A = "s"`, `[Int]`.)
        if !matches!(self.peek(), Token::Ident(_)) {
            let d = Diagnostic::error(
                Code::ExpectedType,
                self.span(),
                format!("expected a type, found {}", self.found()),
            );
            return Err(match self.peek() {
                Token::LBracket => d.with_help("a list type is written `List(Int)`"),
                _ => d,
            });
        }
        let (module, name, name_span) = self.parse_qualified_name("type name")?;
        if module.is_none() && name == intern::intern("self") {
            return Err(Diagnostic::error(
                Code::ExpectedType,
                name_span,
                "`self` is a value, the one a trait's method is called on, and names no type",
            )
            .with_help(
                "the type of `self` is written `Self`; a type variable has another name, `a` say",
            ));
        }
        if module.is_none() && name == intern::intern("Self") {
            // `Self(a)`: `Self` applied, in a trait of type constructors,
            // is read like `List(a)` below.
            if !self.at_on_line(&Token::LParen) {
                return Ok(self.mk_type(TypeExprKind::SelfType, start));
            }
        }
        if self.at_on_line(&Token::LParen) {
            let open = self.advance().span;
            let args = self.comma_list(
                "generic type argument list",
                open,
                ListEnd::Close(&Token::RParen),
                Self::parse_type_expr,
            )?;
            if args.is_empty() {
                self.empty_parens(
                    open,
                    name,
                    "write the type's arguments in them, or `{name}` alone for a type that takes none",
                );
                // (The type stays applied to nothing, which the checker
                // reads as a type it says nothing more about.)
            }
            Ok(self.mk_type(
                TypeExprKind::Generic {
                    module,
                    name,
                    name_span,
                    args,
                },
                start,
            ))
        } else {
            Ok(self.mk_type(
                TypeExprKind::Named {
                    module,
                    name,
                    name_span,
                },
                start,
            ))
        }
    }

    // ── Block & statements ───────────────────────────────────────────

    fn parse_block(&mut self) -> Result<Expr> {
        let span = self.span();
        let opener = self.span();
        self.expect(&Token::LBrace)?;
        let stmts = self.parse_stmt_list(&Token::RBrace)?;
        self.close_bracket("block", &Token::RBrace, opener)?;
        Ok(self.mk_expr(ExprKind::Block(stmts), span))
    }

    fn parse_stmt_list(&mut self, terminator: &Token) -> Result<Vec<Stmt>> {
        let mut stmts = Vec::new();
        while !self.at(terminator) && !self.at(&Token::Eof) {
            stmts.push(self.parse_stmt()?);
            if !self.nl_before() && Self::starts_statement(self.peek()) {
                if self.at_braced_fields() {
                    // `point { x: 1 }`: the next statement's parse
                    // reports the record without a type name.
                    continue;
                }
                let mut err = self.same_line_err("statement");
                if err.code == Code::MissingNewline && self.at_block_behind_a_name() {
                    // `task.guard { work() }`: a block behind a name,
                    // where a closure without parameters was meant.
                    err = err.with_help(
                        "a closure without parameters is written `{ -> ... }`; a block of its \
                         own starts on a new line",
                    );
                }
                return Err(err);
            }
        }
        Ok(stmts)
    }

    /// True at a `{` that holds the fields of a record: `{ x: ...` or
    /// `{ x, ...`.
    fn at_braced_fields(&self) -> bool {
        self.at(&Token::LBrace)
            && self
                .tokens
                .get(self.pos + 1)
                .is_some_and(|t| matches!(t.kind, Token::Ident(_)) || t.kind.keyword().is_some())
            && matches!(
                self.tokens.get(self.pos + 2).map(|t| &t.kind),
                Some(Token::Comma | Token::Colon)
            )
    }

    /// True at the `{` of `n { ... }` or `task.guard { ... }`: a
    /// statement that ended at a name, followed by a block on the same
    /// line.
    fn at_block_behind_a_name(&self) -> bool {
        self.at(&Token::LBrace)
            && matches!(
                self.pos.checked_sub(1).and_then(|i| self.tokens.get(i)),
                Some(Tok {
                    kind: Token::Ident(_),
                    ..
                })
            )
    }

    /// True when `tok` could begin a statement or a declaration. Such a
    /// token right after a complete statement, on the same line, is a
    /// second statement on that line (see `same_line_err`). Any other
    /// token there (a stray closer, `,`, `else`, ...) is left to the
    /// error the next parse step reports for it.
    fn starts_statement(tok: &Token) -> bool {
        matches!(
            tok,
            Token::Let
                | Token::When
                | Token::Match
                | Token::Return
                | Token::Fn
                | Token::Type
                | Token::Trait
                | Token::Pub
                | Token::Import
                | Token::Int(_)
                | Token::Float(_)
                | Token::Bool(_)
                | Token::StringLit(..)
                | Token::StringStart(_)
                | Token::Ident(_)
                | Token::Minus
                | Token::Not
                | Token::LParen
                | Token::LBrace
                | Token::LBracket
                | Token::HashBrace
                | Token::HashBracket
        )
    }

    /// Refuses the integer token `n` where no minus sign precedes it and
    /// it is the magnitude 2^63 (see `Token::Int`): the largest Int is
    /// one less.
    fn int_in_range(&self, n: i64) -> Result<()> {
        if n == i64::MIN {
            let span = self.span();
            let digits = &self.source[span.start_offset()..span.end_offset()];
            let kind = match digits.get(..2) {
                Some("0x" | "0X") => "hex",
                Some("0b" | "0B") => "binary",
                _ => "number",
            };
            return Err(Diagnostic::error(
                Code::InvalidNumber,
                span,
                format!("{kind} literal too large"),
            ));
        }
        Ok(())
    }

    /// The error for a token that follows a complete statement (or
    /// top-level declaration) on the same line. Statements are separated
    /// by a newline, so `let a = 1 let b = 2` and `let t = price quantity`
    /// are rejected here instead of being read as two statements.
    fn same_line_err(&self, what: &str) -> Diagnostic {
        if let Some(d) = self.foreign_syntax(Foreign::NextStatement) {
            return d;
        }
        if let Some(d) = self.if_let() {
            return d;
        }
        // `let r = if x { ... }`: the statement ended at a foreign keyword
        // read as an identifier, so point at the silt equivalent instead.
        if let Some(Tok {
            kind: Token::Ident(prev),
            span: prev_span,
            ..
        }) = self.pos.checked_sub(1).and_then(|i| self.tokens.get(i))
            && let Some(hint) = Self::foreign_keyword_hint(&intern::resolve(*prev)).or_else(|| {
                // (A `{` behind the name is the parser's own error, of a
                // block that starts a line: `case {`.)
                (!self.at(&Token::LBrace))
                    .then(|| Self::newline_keyword_hint(&intern::resolve(*prev)))
                    .flatten()
            })
        {
            return Self::with_no_if_help(Diagnostic::error(
                Code::UnsupportedSyntax,
                *prev_span,
                hint,
            ));
        }
        Diagnostic::error(
            Code::MissingNewline,
            self.span(),
            format!(
                "expected a newline before '{}': each {what} must start on its own line",
                self.peek()
            ),
        )
    }

    /// The error of `if let Some(x) = e {`, at its `let`.
    fn if_let(&self) -> Option<Diagnostic> {
        let before = &self.tokens[self.pos.checked_sub(1)?];
        if !self.at(&Token::Let) || before.kind != Token::Ident(intern::intern("if")) {
            return None;
        }
        let d = Diagnostic::error(
            Code::UnsupportedSyntax,
            before.span.to(self.span()),
            "silt has no `if let`: a `match` takes a value apart",
        );
        let written = self
            .line_text(self.pos + 1, |kind| *kind == Token::Eq)
            .and_then(|(pattern, eq)| {
                let (value, _) = self.line_text(eq + 1, |kind| *kind == Token::LBrace)?;
                Some((pattern, value))
            });
        Some(match written {
            Some((pattern, value)) => d.with_help(format!(
                "write `match {value} {{`, then the arms `{pattern} -> ...` and `_ -> ...`, one \
                 per line"
            )),
            None => d,
        })
    }

    /// G1 hint table: messages for control-flow keywords of other
    /// languages that silt lacks. `if`/`while`/`for`/`loop` lex as ordinary
    /// identifiers, so a user porting code gets a baffling generic parse
    /// error unless we recognize the shape and point at the silt
    /// equivalent. Used by the statement-level guard in `parse_stmt`.
    fn foreign_keyword_hint(text: &str) -> Option<&'static str> {
        match text {
            "if" => Some(NO_IF),
            "while" | "for" => Some(NO_WHILE_FOR),
            "loop" => Some(NO_LOOP),
            _ => None,
        }
    }

    /// The hint for a word of another language that ended a statement
    /// (`new P { .. }`, `case x { .. }`, `switch x { .. }`): given only
    /// where the parser already refuses what follows on the line
    /// (`same_line_err`), never at the start of a statement, where each
    /// is a name a program may bind (`let new = ...`).
    fn newline_keyword_hint(text: &str) -> Option<&'static str> {
        match text {
            "const" => Some(NO_CONST),
            "var" => Some(NO_VAR),
            "new" => Some("silt has no `new`: a record is built by its type's name, `P { x: 1 }`"),
            "case" | "switch" => Some(
                "silt has no `case` or `switch`: write `match x {`, then one `pattern -> value` arm \
                 per line",
            ),
            _ => None,
        }
    }

    /// The error for a `=>` whose `=` is at `at`, if one is there: silt
    /// writes `->`.
    fn fat_arrow_at(&self, at: usize) -> Option<Diagnostic> {
        let eq = self.tokens.get(at)?;
        let gt = self.tokens.get(at + 1)?;
        (eq.kind == Token::Eq && gt.kind == Token::Gt && eq.span.end == gt.span.start).then(|| {
            Diagnostic::error(
                Code::UnsupportedSyntax,
                Span {
                    end: gt.span.end,
                    ..eq.span
                },
                "silt writes `->`, not `=>`",
            )
            .with_help("a closure is written `{ x -> x + 1 }`, a match arm `pattern -> value`")
        })
    }

    /// Whether the token at `at` is a `{` that opens a closure: a `->`
    /// stands inside it, outside any inner bracket, before its first
    /// line ends.
    fn closure_at(&self, at: usize) -> bool {
        if self.tokens.get(at).map(|t| &t.kind) != Some(&Token::LBrace) {
            return false;
        }
        let mut depth = 0usize;
        for (i, tok) in self.tokens.iter().enumerate().skip(at + 1) {
            if self.starts_line[i] {
                return false;
            }
            match tok.kind {
                ref kind if kind.opens_bracket() => depth += 1,
                Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
                Token::RBrace if depth == 0 => return false,
                Token::RBrace => depth -= 1,
                Token::Arrow if depth == 0 => return true,
                Token::Eof => return false,
                _ => {}
            }
        }
        false
    }

    /// The index of the token behind the `)` that closes the `(` at
    /// `open`, if the text has one.
    fn after_parens(&self, open: usize) -> Option<usize> {
        let mut depth = 0usize;
        for (i, tok) in self.tokens.iter().enumerate().skip(open) {
            match tok.kind {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return (i + 1 < self.tokens.len()).then_some(i + 1);
                    }
                }
                Token::Eof => return None,
                _ => {}
            }
        }
        None
    }

    /// The text the program wrote from the token `from` on: up to a comma,
    /// a closer or a token `stop` accepts, outside inner brackets, or to
    /// the end of the line; and the token it ends in front of. `None` for
    /// no text, one with a bracket still open where the line ends, or one
    /// a message cannot quote. What a help writes is built of it.
    fn line_text(&self, from: usize, stop: impl Fn(&Token) -> bool) -> Option<(&'src str, usize)> {
        let depth = self.delim_depth_at(from);
        let mut end = from;
        while let Some(tok) = self.tokens.get(end) {
            let line_ends = end > from && self.starts_line[end] || tok.kind == Token::Eof;
            let here = self.delim_depth_at(end);
            if line_ends && here > depth {
                return None;
            }
            let closes = tok.kind.closes_bracket()
                || matches!(tok.kind, Token::StringMiddle(_) | Token::StringEnd(_));
            if line_ends
                || here < depth
                || here == depth && (closes || tok.kind == Token::Comma || stop(&tok.kind))
            {
                break;
            }
            end += 1;
        }
        let text = self.text_between(from, end)?;
        Some((text, end))
    }

    /// The text from the token `from` to the one in front of `end`, if a
    /// message can quote it.
    fn text_between(&self, from: usize, end: usize) -> Option<&'src str> {
        if from >= end {
            return None;
        }
        self.written(self.tokens[from].span.to(self.tokens[end - 1].span))
            .filter(|text| crate::diagnostic::quotable(text))
    }

    /// Whether the token at `at` is a value by itself: a name or a
    /// literal.
    fn is_plain_value(&self, at: usize) -> bool {
        matches!(
            self.tokens.get(at).map(|tok| &tok.kind),
            Some(
                Token::Ident(_)
                    | Token::Int(_)
                    | Token::Float(_)
                    | Token::Bool(_)
                    | Token::StringLit(_)
            )
        )
    }

    /// Whether an expression, a pattern or a type starts at the token
    /// `at`, by the token in front of it: what a help rewrites is whole
    /// from there on.
    fn starts_whole(&self, at: usize) -> bool {
        self.starts_line.get(at) == Some(&true)
            || at.checked_sub(1).is_some_and(|before| {
                matches!(
                    self.tokens[before].kind,
                    Token::Eq
                        | Token::LParen
                        | Token::LBracket
                        | Token::LBrace
                        | Token::Comma
                        | Token::Colon
                        | Token::Arrow
                        | Token::Let
                        | Token::Return
                        | Token::Match
                )
            })
    }

    /// The token `at` in front of the current one starts a value that
    /// ends there: a plain value, or parentheses.
    fn operand_before(&self) -> Option<usize> {
        let last = self.pos.checked_sub(1)?;
        let first = match self.tokens[last].kind {
            Token::RParen => {
                let depth = self.delim_depth_at(last);
                (0..last).rev().find(|&at| {
                    self.tokens[at].kind == Token::LParen && self.delim_depth_at(at) == depth - 1
                })?
            }
            _ if self.is_plain_value(last) => last,
            _ => return None,
        };
        self.starts_whole(first).then_some(first)
    }

    /// The error of the `::` at the cursor. Glued between two names it is
    /// a path of another language (`list::length`); else it puts an
    /// element in front of a list (`x :: rest`).
    fn double_colon(&self, place: Foreign) -> Option<Diagnostic> {
        let second = self.tokens.get(self.pos + 1)?.span;
        let span = self.span().to(second);
        let left = self.pos.checked_sub(1).map(|at| &self.tokens[at]);
        let right = self.tokens.get(self.pos + 2);
        let pattern = matches!(place, Foreign::Expect(Token::Arrow | Token::Eq));
        if let (Some(left), Some(right)) = (left, right)
            && let (Token::Ident(module), Token::Ident(name)) = (&left.kind, &right.kind)
            && left.span.end == span.start
            && right.span.start == span.end
            && (!pattern || is_constructor(*module) || is_constructor(*name))
        {
            return Some(Diagnostic::error(
                Code::UnsupportedSyntax,
                span,
                format!(
                    "silt writes `.` between a module or a type and its names, not `::`: \
                     `{module}.{name}`"
                ),
            ));
        }
        let d = Diagnostic::error(
            Code::UnsupportedSyntax,
            span,
            "silt has no `::`: a list is written in brackets, its first elements and then `..` \
             and the rest",
        );
        // `x :: y :: rest`: every operand a plain value.
        let mut items = vec![self.operand_before().filter(|at| self.is_plain_value(*at))];
        let mut at = self.pos;
        while self.tokens[at].kind == Token::Colon
            && self.tokens.get(at + 1).map(|tok| &tok.kind) == Some(&Token::Colon)
        {
            items.push(Some(at + 2).filter(|at| self.is_plain_value(*at)));
            at = (at + 3).min(self.tokens.len() - 1);
        }
        let ends = self.starts_line[at]
            || self.tokens[at].kind.closes_bracket()
            || matches!(
                self.tokens[at].kind,
                Token::Eof | Token::Comma | Token::Arrow | Token::Eq | Token::When
            );
        let texts: Option<Vec<&str>> = (items.iter())
            .map(|item| item.and_then(|at| self.text_between(at, at + 1)))
            .collect();
        Some(match texts.as_deref() {
            Some([first @ .., rest]) if ends => {
                d.with_help(format!("write `[{}, ..{rest}]`", first.join(", ")))
            }
            _ => d,
        })
    }

    /// The error of the `->` at the cursor behind the parameters of a
    /// closure written without braces: `x -> x + 1`, `(x, y) -> x + y`.
    fn bare_closure(&self) -> Option<Diagnostic> {
        let start = self.operand_before().filter(|_| !self.nl_before())?;
        // (A line that starts so is an arm of a `match` that ended.)
        if self.starts_line[start] {
            return None;
        }
        let params = match self.tokens[start].kind {
            Token::LParen if start + 2 == self.pos => "",
            Token::LParen => self.text_between(start + 1, self.pos - 1)?,
            Token::Ident(name) if !is_constructor(name) => self.text_between(start, self.pos)?,
            _ => return None,
        };
        let d = Diagnostic::error(
            Code::UnsupportedSyntax,
            self.span(),
            "a closure is written in braces",
        );
        let space = if params.is_empty() { "" } else { " " };
        Some(match self.line_text(self.pos + 1, |_| false) {
            Some((body, _)) => d.with_help(format!("write `{{ {params}{space}-> {body} }}`")),
            None => d.with_help("the parameters and the body stand in them, `{ x -> x + 1 }`"),
        })
    }

    /// The error of the `->` at the cursor behind the parameters of a
    /// function type written without `Fn`: `(Int) -> Int`, `Int -> Int`.
    fn bare_function_type(&self) -> Option<Diagnostic> {
        let d = Diagnostic::error(
            Code::UnsupportedSyntax,
            self.span(),
            "a function type is written with `Fn`",
        );
        let start = self.operand_before()?;
        // (`fn f(x -> Int)`: no type stands in front of it.)
        if matches!(self.tokens[start].kind, Token::Ident(name) if !is_constructor(name)) {
            return None;
        }
        let written = self.text_between(start, self.pos).and_then(|params| {
            let (result, _) = self.line_text(self.pos + 1, |kind| *kind == Token::Eq)?;
            Some(match self.tokens[start].kind {
                Token::LParen => format!("write `Fn{params} -> {result}`"),
                _ => format!("write `Fn({params}) -> {result}`"),
            })
        });
        Some(match written {
            Some(help) => d.with_help(help),
            None => d.with_help("it is `Fn(Int) -> Int`"),
        })
    }

    /// The error of what stands at the cursor behind a `..`: `1..=3`,
    /// `1..<3`, `1...3`, `...xs`.
    fn foreign_range(&self) -> Option<Diagnostic> {
        let dots = self.pos.checked_sub(1)?;
        let cur = self.tokens.get(self.pos)?;
        if self.tokens[dots].kind != Token::DotDot || self.tokens[dots].span.end != cur.span.start {
            return None;
        }
        let error = |message: &str| {
            Diagnostic::error(
                Code::UnsupportedSyntax,
                self.tokens[dots].span.to(cur.span),
                message,
            )
        };
        let text = |at: usize| (self.is_plain_value(at)).then(|| self.text_between(at, at + 1))?;
        let start = dots
            .checked_sub(1)
            .filter(|&at| self.tokens[at].span.end == self.tokens[dots].span.start);
        let from = start.and_then(text);
        let to = text(self.pos + 1);
        Some(match cur.kind {
            Token::Eq => {
                let d = error("silt has no `..=`: a range holds its end");
                match from.zip(to) {
                    Some((from, to)) => d.with_help(format!("write `{from}..{to}`")),
                    None => d,
                }
            }
            Token::Lt => {
                let d = error("silt has no `..<`: a range holds its end, so it ends one lower");
                let end = match self.tokens.get(self.pos + 1).map(|tok| &tok.kind) {
                    Some(Token::Int(end)) => end.checked_sub(1),
                    _ => None,
                };
                match from.zip(end) {
                    Some((from, end)) => d.with_help(format!("write `{from}..{end}`")),
                    None => d,
                }
            }
            Token::Dot if start.is_some() => {
                let d = error("silt has no `...`: a range is written with `..`");
                match from.zip(to) {
                    Some((from, to)) => d.with_help(format!("write `{from}..{to}`")),
                    None => d,
                }
            }
            Token::Dot => {
                let d = error("the elements of a list are put into another with `..`, not `...`");
                match to {
                    Some(list) => d.with_help(format!("write `..{list}`")),
                    None => d,
                }
            }
            _ => return None,
        })
    }

    /// The error for syntax of another language that silt does not have
    /// (E0109), at the current token, where the parser found something
    /// it cannot read in the place `place`: `::`, `===`, `+=`, `**`,
    /// `and`, `struct`, `fn(x) {..}`, `let mut`, `f(x: 1)` and the like,
    /// each with what silt writes. None where the token is no such
    /// shape: the parser's own error stands.
    fn foreign_syntax(&self, place: Foreign) -> Option<Diagnostic> {
        let cur = self.tokens.get(self.pos)?;
        let prev = self.pos.checked_sub(1).and_then(|i| self.tokens.get(i));
        let prev2 = self.pos.checked_sub(2).and_then(|i| self.tokens.get(i));
        let next = self.tokens.get(self.pos + 1);
        let glued = |a: &Tok, b: &Tok| a.span.end == b.span.start;
        let after = |kind: Token| prev.is_some_and(|p| p.kind == kind && glued(p, cur));
        let before = |kind: Token| next.is_some_and(|n| n.kind == kind && glued(cur, n));
        let name = |tok: Option<&Tok>| match tok.map(|t| &t.kind) {
            Some(Token::Ident(s)) => Some(intern::resolve(*s)),
            _ => None,
        };
        // The text the program wrote from `from` to `to`, both tokens.
        let written = |from: &Tok, to: &Tok| {
            self.source
                .get(from.span.start_offset()..to.span.end_offset())
                .unwrap_or("")
                .to_string()
        };
        // The error, underlined over the foreign tokens (`from` to the
        // current one).
        let error_at = |from: &Tok, message: String, help: Option<&str>| {
            let d = Diagnostic::error(Code::UnsupportedSyntax, from.span.to(cur.span), message);
            Some(match help {
                Some(help) => d.with_help(help),
                None => d,
            })
        };
        let error = |message: &str, help: Option<&str>| error_at(cur, message.to_string(), help);
        let closure = "a closure is written `{ x -> x + 1 }`";
        // An operator of two glued tokens, the previous one and this one.
        let operator = |message: String| error_at(prev.expect("a previous token"), message, None);
        // (Anywhere: operators of other languages.)
        match &cur.kind {
            Token::Colon if before(Token::Colon) => return self.double_colon(place),
            Token::Eq | Token::Lt | Token::Dot if after(Token::DotDot) => {
                return self.foreign_range();
            }
            Token::Arrow if matches!(place, Foreign::Expr | Foreign::List(CALL_ARGUMENTS)) => {
                return self.bare_closure();
            }
            Token::Arrow
                if matches!(
                    place,
                    Foreign::List(
                        FN_PARAMETERS
                            | RECORD_TYPE
                            | "enum variant field list"
                            | "generic type argument list"
                    )
                ) =>
            {
                return self.bare_function_type();
            }
            Token::Eq if after(Token::EqEq) => {
                return operator("silt writes `==`, not `===`".into());
            }
            Token::Eq if after(Token::NotEq) => {
                return operator("silt writes `!=`, not `!==`".into());
            }
            Token::Gt if after(Token::Lt) => {
                return operator(
                    "silt has no `<>`: `!=` is not equal, and strings are joined by \
                     interpolation, `\"{a}{b}\"`"
                        .into(),
                );
            }
            Token::Eq if before(Token::Gt) && place == Foreign::Expect(&Token::Colon) => {
                return Some(Diagnostic::error(
                    Code::UnsupportedSyntax,
                    cur.span.to(next?.span),
                    "silt writes `:` between a key and its value, not `=>`",
                ));
            }
            Token::Eq if before(Token::Gt) => {
                return self.fat_arrow_at(self.pos);
            }
            Token::Eq
                if [
                    Token::Plus,
                    Token::Minus,
                    Token::Star,
                    Token::Slash,
                    Token::Percent,
                ]
                .into_iter()
                .any(&after) =>
            {
                let op = written(prev.expect("an operator"), cur);
                let sign = &op[..op.len() - 1];
                return operator(format!(
                    "silt has no `{op}`: a binding never changes; give the new value a name, \
                     `let x = x {sign} 1`"
                ));
            }
            Token::Plus if after(Token::Plus) => {
                return operator(NO_PLUS_PLUS.into());
            }
            Token::Star if after(Token::Star) => {
                return operator(
                    "silt has no `**`: write `int.pow(x, 2)` or `math.pow(x, 2.0)`".into(),
                );
            }
            Token::Star if after(Token::Slash) => {
                return operator("a block comment is written `{- ... -}`".into());
            }
            Token::Slash if before(Token::Star) => {
                return error("a block comment is written `{- ... -}`", None);
            }
            Token::Lt if after(Token::Lt) => {
                return operator("silt has no `<<`: write `int.shift_left(x, 2)`".into());
            }
            Token::Gt if after(Token::Gt) && !matches!(place, Foreign::Expect(Token::Arrow)) => {
                return operator("silt has no `>>`: write `int.shift_right(x, 2)`".into());
            }
            // `x | 2`: no closure, an operator of another language.
            Token::Bar if place != Foreign::Decl && self.prev_ends_value() => {
                return error(
                    "silt has no `|` operator: `||` is or, and `int.bit_or(a, b)` the bits of \
                     either",
                    None,
                );
            }
            _ => {}
        }
        if place != Foreign::Decl {
            match name(Some(cur)).as_deref() {
                Some("and") if self.prev_ends_value() => {
                    return error("silt writes `&&`, not `and`", None);
                }
                Some("or") if self.prev_ends_value() => {
                    return error("silt writes `||`, not `or`", None);
                }
                _ => {}
            }
            if name(prev).as_deref() == Some("not")
                && prev.is_some_and(|p| !self.starts_line[self.pos] || p.span.end == cur.span.start)
                && Self::g1_next_starts_expression(&cur.kind)
            {
                return error_at(prev?, "silt writes `!x`, not `not x`".into(), None);
            }
        }
        match place {
            Foreign::Decl => {
                let word = name(Some(cur));
                let message = match word.as_deref() {
                    Some(w @ ("struct" | "class")) => {
                        format!("silt has no `{w}`: a record type is `type P {{ x: Int, y: Int }}`")
                    }
                    Some("enum") => {
                        "silt has no `enum`: a type with variants is `type Color { Red, Green }`"
                            .into()
                    }
                    Some("const") => NO_CONST.into(),
                    Some("var") => NO_VAR.into(),
                    Some(w @ ("def" | "function" | "func" | "fun")) => format!(
                        "silt has no `{w}`: a function is declared with `fn`, \
                         `fn add(x: Int, y: Int) -> Int {{ x + y }}`"
                    ),
                    Some("use") => "silt has no `use`: write `import list`".into(),
                    Some(w @ ("mod" | "module")) => format!(
                        "silt has no `{w}`: a module is a file, which another imports with \
                         `import name`"
                    ),
                    Some("export") => "silt has no `export`: write `pub` before the declaration".into(),
                    Some("interface") => {
                        "silt has no `interface`: a trait is `trait Show { fn show(self) -> String }`"
                            .into()
                    }
                    Some("impl") => {
                        "silt has no `impl`: an implementation is `trait Show for Point { ... }`".into()
                    }
                    Some("async") => "silt has no `async`: work runs at the same time with `task.join([f, g])`".into(),
                    _ => match &cur.kind {
                        Token::Eq if prev.is_some_and(|p| p.kind == Token::RParen) => {
                            "a function's body is a block: `fn add(x: Int, y: Int) -> Int { x + y }`"
                                .into()
                        }
                        Token::Bar => {
                            "a type with variants is written in braces: `type C { A, B }`".into()
                        }
                        Token::Colon if prev.is_some_and(|p| p.kind == Token::RParen) => {
                            "a function's result type follows `->`: `fn add(x: Int) -> Int {`".into()
                        }
                        _ => return None,
                    },
                };
                error(&message, None)
            }
            Foreign::Expr => match &cur.kind {
                Token::Fn if next.is_some_and(|n| n.kind == Token::LParen) => {
                    error("a closure is not written with `fn`", Some(closure))
                }
                Token::Bar => error("silt has no `|x| ..` closure", Some(closure)),
                _ => None,
            },
            Foreign::Expect(expected) => match &cur.kind {
                Token::Lt
                    if *expected == Token::LParen && prev2.is_some_and(|t| t.kind == Token::Fn) =>
                {
                    error(
                        "silt has no `<T>`: a type parameter is a lowercase name in the signature, \
                         `fn first(xs: List(a)) -> a`",
                        None,
                    )
                }
                Token::Ident(_)
                    if *expected == Token::Eq
                        && name(prev).as_deref() == Some("assert")
                        && prev2.is_some_and(|t| t.kind == Token::Let) =>
                {
                    error_at(
                        prev?,
                        "silt has no `let assert`: write `when let Ok(x) = value else { ... }`"
                            .into(),
                        None,
                    )
                }
                Token::LBrace | Token::Arrow if *expected == Token::Else => {
                    let d = Diagnostic::error(
                        Code::UnsupportedSyntax,
                        cur.span,
                        "a `when` has no block or value of its own: its `else` says what happens \
                         when the condition is false",
                    );
                    Some(d.with_help(format!("to branch on a condition, {NO_IF_HELP}")))
                }
                Token::Ident(_)
                    if *expected == Token::Eq
                        && name(prev).as_deref() == Some("mut")
                        && prev2.is_some_and(|t| t.kind == Token::Let) =>
                {
                    let d = Diagnostic::error(
                        Code::UnsupportedSyntax,
                        prev?.span,
                        "silt has no `mut`: a binding never changes; give a new value a new `let`",
                    );
                    Some(d)
                }
                _ => None,
            },
            Foreign::List(what) => match &cur.kind {
                Token::Colon
                    if what == CALL_ARGUMENTS
                        && matches!(prev.map(|p| &p.kind), Some(Token::Ident(_))) =>
                {
                    error(
                        "silt has no named arguments: pass the value alone, `f(1)`",
                        None,
                    )
                }
                Token::Eq if what == FN_PARAMETERS => error(
                    "a parameter has no default: every call passes a value for it",
                    None,
                ),
                Token::Eq if what == RECORD_TYPE => error(
                    "a field has no default: every record gives a value for it",
                    None,
                ),
                Token::Eq
                    if what == "record literal"
                        && matches!(prev.map(|p| &p.kind), Some(Token::Ident(_))) =>
                {
                    error("a field is written with `:`: `P { x: 1 }`", None)
                }
                Token::Colon
                    if what == "enum variant field list"
                        && matches!(prev.map(|p| &p.kind), Some(Token::Ident(_))) =>
                {
                    error(
                        "a variant's fields have no names: `Circle(Int)`; a type with named \
                         fields is a record type",
                        None,
                    )
                }
                Token::Ident(_) if what == RECORD_TYPE && self.nl_before() => error(
                    "the fields of a record type are separated by commas: `name: String,`",
                    None,
                ),
                _ => None,
            },
            Foreign::Pattern => None,
            Foreign::NextStatement
                if cur.kind == Token::Not
                    && prev.is_some_and(|p| glued(p, cur))
                    && name(prev).is_some() =>
            {
                error(
                    "silt has no macros: call a function by its name, `println(x)`, and write a \
                     list `[1, 2]`",
                    None,
                )
            }
            Foreign::NextStatement if name(Some(cur)).as_deref() == Some("catch") => error(
                "silt has no `try`/`catch`: `?` passes an `Err` on, and `match` takes a `Result` \
                 apart",
                None,
            ),
            Foreign::NextStatement if name(Some(cur)).as_deref() == Some("in") => error(
                "silt has no `let ... in`: a `let` holds for the rest of its block",
                None,
            ),
            Foreign::NextStatement => {
                let question = prev.filter(|p| p.kind == Token::Question)?;
                // `x ?? 1`: two `?` glued, apart from what is before them
                // (a `?` that ends a value is glued to it, `r??`).
                let first = prev2.filter(|t| t.kind == Token::Question && glued(t, question));
                if let Some(first) = first {
                    let spaced = self
                        .pos
                        .checked_sub(3)
                        .and_then(|i| self.tokens.get(i))
                        .is_some_and(|t| !glued(t, first));
                    return spaced.then(|| {
                        Diagnostic::error(
                            Code::UnsupportedSyntax,
                            first.span.to(question.span),
                            "silt has no `??`: write `option.unwrap_or(value, default)`",
                        )
                    });
                }
                // `x > 0 ? 1 : 2`: a `:` follows on the line, outside
                // brackets, and the `?` is followed by no statement
                // (`g()? let b: Int = 2`).
                if matches!(cur.kind, Token::Let | Token::Return | Token::When)
                    || !self.colon_on_line()
                {
                    return None;
                }
                Some(
                    Diagnostic::error(
                        Code::UnsupportedSyntax,
                        question.span,
                        "silt has no `condition ? a : b`: a `?` passes on an `Err` or a `None`",
                    )
                    .with_help(NO_IF_HELP),
                )
            }
        }
    }

    /// The text for type arguments written in `<..>` or `[..]` behind the
    /// type name `name`: they are written in parentheses (and a
    /// declaration's parameters are lowercase names).
    fn type_arguments_text(&self, name: Symbol) -> String {
        let written = intern::resolve(name);
        let declaring = self
            .tokens
            .get(self.pos.saturating_sub(2))
            .is_some_and(|t| t.kind == Token::Type);
        if declaring {
            return format!(
                "a type's parameters are written in parentheses, lowercase: `type {written}(t)`"
            );
        }
        let partner = self.type_arguments_end();
        // `Int[]`: a list of them.
        if self.at(&Token::LBracket) && partner == Some(self.pos + 1) && written != "List" {
            return format!("a list type is written `List({written})`");
        }
        // Arguments written but not shown (their partner is on another
        // line, or their text is not quotable): `...`. `Int` stands only for
        // brackets with nothing between them (`List[]`).
        let args = match partner {
            Some(at) => self.type_arguments_written(at),
            None => Some("...".to_string()),
        };
        format!(
            "type arguments are written in parentheses: `{written}({})`",
            args.as_deref().unwrap_or("Int")
        )
    }

    /// The token that closes the `<` or `[` at the cursor, if its line has
    /// one.
    fn type_arguments_end(&self) -> Option<usize> {
        let (open, close) = match self.peek() {
            Token::Lt => (Token::Lt, Token::Gt),
            _ => (Token::LBracket, Token::RBracket),
        };
        let mut depth = 0usize;
        for (i, tok) in self.tokens.iter().enumerate().skip(self.pos) {
            if i > self.pos && self.starts_line[i] {
                break;
            }
            if tok.kind == open {
                depth += 1;
            } else if tok.kind == close {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
        }
        None
    }

    /// The type arguments between the opening bracket at the cursor and
    /// its partner, the token `close`, as a message suggests them in
    /// parentheses (`List<List<Int>>` as `List(List(Int))`): the text as
    /// written, but the blanks between two tokens (spaces and tabs) written
    /// as one space. None when nothing stands between the two;
    /// `...` for text a message cannot quote (`quotable`: a string or a
    /// comment over lines, a control character in one).
    fn type_arguments_written(&self, close: usize) -> Option<String> {
        let mut text = String::new();
        let mut end = self.tokens[self.pos].span.end_offset();
        for tok in &self.tokens[self.pos + 1..=close] {
            let gap = self.source.get(end..tok.span.start_offset()).unwrap_or("");
            match gap.chars().all(|c| c == ' ' || c == '\t') {
                // White space between two tokens is spacing: one space, as
                // the source would have it with single spaces.
                true if !gap.is_empty() => text.push(' '),
                true => {}
                // A comment stands in it: kept as it is.
                false => text.push_str(gap),
            }
            if !std::ptr::eq(tok, &self.tokens[close]) {
                text.push_str(
                    self.source
                        .get(tok.span.start_offset()..tok.span.end_offset())?,
                );
            }
            end = tok.span.end_offset();
        }
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        Some(match crate::diagnostic::quotable(text) {
            true => text.replace(['<', '['], "(").replace(['>', ']'], ")"),
            false => "...".to_string(),
        })
    }

    /// Whether a `:` stands on the line from the current token, outside
    /// brackets.
    fn colon_on_line(&self) -> bool {
        let mut depth = 0usize;
        for (i, tok) in self.tokens.iter().enumerate().skip(self.pos) {
            if i > self.pos && self.starts_line[i] {
                return false;
            }
            match tok.kind {
                ref kind if kind.opens_bracket() => depth += 1,
                ref kind if kind.closes_bracket() => match depth.checked_sub(1) {
                    Some(d) => depth = d,
                    None => return false,
                },
                Token::Colon if depth == 0 => return true,
                Token::Eof => return false,
                _ => {}
            }
        }
        false
    }

    /// The `if` hint comes with the shape of the `match` to write.
    fn with_no_if_help(d: Diagnostic) -> Diagnostic {
        if d.message == NO_IF {
            d.with_help(NO_IF_HELP)
        } else {
            d
        }
    }

    /// True when `tok` could plausibly start the erroneous construct
    /// following a foreign keyword: an expression-start token (ident,
    /// literal, unary, brace, bracket). Deliberately excludes `(`
    /// because `if(...)` is a syntactically valid call of a variable
    /// named `if`, and excludes EOF and closers because a bare
    /// identifier reference there is valid silt.
    fn g1_next_starts_expression(tok: &Token) -> bool {
        matches!(
            tok,
            Token::Ident(_)
                | Token::Int(_)
                | Token::Float(_)
                | Token::Bool(_)
                | Token::StringLit(..)
                | Token::StringStart(_)
                | Token::Minus
                | Token::Not
                | Token::LBrace
                | Token::LBracket
        )
    }

    fn parse_stmt(&mut self) -> Result<Stmt> {
        // `deep fn` declares a top-level function, and no function is
        // declared inside another.
        if self.deep_fn_at(self.pos) {
            let name = match self.tokens.get(self.pos + 2).map(|tok| &tok.kind) {
                Some(Token::Ident(name)) => intern::resolve(*name).to_string(),
                _ => "name".to_string(),
            };
            return Err(Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                "`deep fn` declares a top-level function: a function cannot be declared inside another",
            )
            .with_help(format!(
                "move it to the top level, `deep fn {name}(...)`; a closure bound by a `let` cannot be `deep`"
            )));
        }
        // Emit targeted hints for keywords silt doesn't have (`if`, `while`,
        // `for`, `break`, `continue`) and for mutable reassignment (`x = ...`).
        // Only fires at statement-start positions to avoid hijacking legitimate
        // identifiers later in an expression. We also guard with a "looks like
        // the mistake we expect" lookahead so that e.g. `if(x)` as a function
        // call still works.
        if let Token::Ident(name) = self.peek().clone() {
            let text = intern::resolve(name).to_string();
            // What follows on the line: a name alone on its line is a
            // name.
            let next = self.next_on_line().cloned().unwrap_or(Token::Eof);
            let span = self.span();

            // G1: if / while / for
            if let Some(msg) = Self::foreign_keyword_hint(&text) {
                // Fire only when the next token could plausibly start the
                // erroneous construct: an expression-start token (paren,
                // ident, literal, unary, brace).
                if Self::g1_next_starts_expression(&next) {
                    return Err(Self::with_no_if_help(Diagnostic::error(
                        Code::UnsupportedSyntax,
                        span,
                        msg,
                    )));
                }
            }

            // G2: reassignment (`x = ...`) where `x` was previously `let`-bound.
            // We can't see the binding from here, but the pattern `ident = ...`
            // at a statement-start position is almost always a user expecting
            // mutation. Matching on `Ident` followed by `Eq` is precise enough
            // that it doesn't collide with any legitimate construct: a bare
            // `x = y` expression is already a parse error today ("expected
            // expression, found ="), so we're strictly improving the message.
            // `{ x => x + 1 }`: no assignment, an arrow of another
            // language.
            if matches!(next, Token::Eq)
                && let Some(arrow) = self.fat_arrow_at(self.pos + 1)
            {
                return Err(arrow);
            }
            // `if (x > 0) return 1`: `if (..)` reads as a call of `if`,
            // and a statement behind it on the line is the construct.
            if matches!(next, Token::LParen)
                && Self::foreign_keyword_hint(&text).is_some()
                && let Some(after) = self.after_parens(self.pos + 1)
                && !self.starts_line[after]
                && (Self::g1_next_starts_expression(&self.tokens[after].kind)
                    || matches!(self.tokens[after].kind, Token::Return))
                // (`while(xs) { x -> .. }`: a call of a name `while` with a
                // trailing closure, which parses.)
                && !self.closure_at(after)
            {
                let msg = Self::foreign_keyword_hint(&text).expect("a foreign keyword");
                return Err(Self::with_no_if_help(Diagnostic::error(
                    Code::UnsupportedSyntax,
                    span,
                    msg,
                )));
            }
            if matches!(next, Token::Eq) {
                return Err(Diagnostic::error(
                    Code::UnsupportedSyntax,
                    span,
                    format!(
                        "`let` bindings are immutable: rebind with `let {text} = ...` in a new scope"
                    ),
                ));
            }
        }

        // A statement that starts with `else` is almost always the tail of
        // an `if ... { } else { }` ported from another language: `if`
        // parses as an identifier and the statement ends before `else`.
        if self.at(&Token::Else) {
            return Err(Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                "`else` only follows a `when` condition; silt has no `if`",
            )
            .with_help(NO_IF_HELP));
        }

        match self.peek().clone() {
            Token::Let => self.parse_let_stmt(),
            Token::When => self.parse_when_stmt(),
            _ => {
                let start = self.span();
                let expr = self.parse_expr()?;
                // The expression's span starts behind parentheses that
                // are its own; the statement starts at the first.
                if expr.span.start != start.start {
                    let extent = self.close(start);
                    self.statements.parenthesised.push((expr.span, extent));
                }
                Ok(Stmt::Expr(expr))
            }
        }
    }

    /// A `let`: its pattern, the type written, and its value.
    fn parse_let(&mut self) -> Result<(Pattern, Option<TypeExpr>, Expr)> {
        self.expect(&Token::Let)?;
        let pattern = self.parse_pattern()?;
        self.bound_simply(&pattern);
        let ty = if self.peek() == &Token::Colon {
            self.advance();
            Some(self.parse_type_expr()?)
        } else {
            self.record_as_type_helps(&pattern, true, None);
            None
        };
        self.expect(&Token::Eq)?;
        Ok((pattern, ty, self.parse_expr()?))
    }

    fn parse_let_stmt(&mut self) -> Result<Stmt> {
        let start = self.pos;
        let (pattern, ty, value) = self.parse_let()?;
        // `let Some(x) = e else { ... }`
        if self.at_on_line(&Token::Else) && !matches!(pattern.kind, PatternKind::Ident(_)) {
            let d = Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                "a `let` has no `else`: a pattern that may not match is bound by `when let`",
            );
            let written = self.text_between(start, self.pos).filter(|_| ty.is_none());
            return Err(match written {
                Some(binding) => d.with_help(format!("write `when {binding} else {{ ... }}`")),
                None => d,
            });
        }
        Ok(Stmt::Let { pattern, ty, value })
    }

    fn parse_let_decl(&mut self) -> Result<Decl> {
        let span = self.span();
        let doc = self.doc_for_span(span);
        let (pattern, ty, value) = self.parse_let()?;
        Ok(Decl::Let {
            pattern,
            ty,
            value,
            is_pub: false,
            span: self.close(span),
            doc,
        })
    }

    fn parse_when_stmt(&mut self) -> Result<Stmt> {
        self.expect(&Token::When)?;

        // Pattern form: when let <pattern> = <expr> else { <block> }
        // The `let` keyword is an unambiguous lookahead — it cannot begin
        // a valid expression, so no backtracking is needed. It stands on
        // the line of the `when`.
        if self.at_on_line(&Token::Let) {
            self.advance(); // consume `let`
            let pattern = self.parse_pattern()?;
            self.record_as_type_helps(&pattern, true, None);
            self.expect(&Token::Eq)?;
            let expr = self.parse_when_value()?;
            self.expect(&Token::Else)?;
            let else_body = self.parse_block()?;
            return Ok(Stmt::When {
                pattern,
                expr,
                else_body,
            });
        }

        // Boolean form: when <expr> else { <block> }
        let condition = self.parse_when_value()?;
        self.expect(&Token::Else)?;
        let else_body = self.parse_block()?;
        Ok(Stmt::WhenBool {
            condition,
            else_body,
        })
    }

    // ── Expressions (Pratt parser) ───────────────────────────────────

    /// The value of a `when let` or the condition of a `when`. A `match`
    /// that stands in it at its depth is a nested header (see
    /// `BlockHeader::nested`), as one in another `match` header is.
    fn parse_when_value(&mut self) -> Result<Expr> {
        let depth = self.delim_depth_at(self.pos);
        let outer = self.when_value_depth.replace(depth);
        let result = self.parse_expr();
        self.when_value_depth = outer;
        result
    }

    pub fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_expr_bp(0)
    }

    /// The right operand of an infix operator, which is the current
    /// token: `None`, with nothing consumed, when the operator binds less
    /// tightly than `min_bp` asks (the caller's loop ends there); else
    /// the operand behind the operator, parsed at `r_bp`. The caller
    /// wraps `left` and the operand in its own node.
    ///
    /// `pipe_rhs` marks the operand as the right operand of `|>`. Inside
    /// a header (see `BlockHeader`) that is the one place where a
    /// trailing closure is allowed at the header's own depth:
    /// `match xs |> list.any { x -> x > 5 } { true -> ... }`.
    fn parse_infix_rhs(
        &mut self,
        min_bp: u8,
        l_bp: u8,
        r_bp: u8,
        pipe_rhs: bool,
    ) -> Result<Option<Expr>> {
        if l_bp < min_bp {
            return Ok(None);
        }
        self.advance();
        // The right operand becomes a child of the node the caller
        // builds, and the operator loop counts that node. `parse_expr_bp`
        // adds one level for the operand as a nested expression; take it
        // off again, so an operator chain counts exactly one per operator.
        let left_height = std::mem::replace(&mut self.expr_height, 0);
        let right = if pipe_rhs {
            let prev = self.header;
            if let Some(header) = self.header.as_mut() {
                header.in_pipe_rhs = true;
            }
            let right = self.parse_expr_bp(r_bp);
            self.header = prev;
            right?
        } else {
            self.parse_expr_bp(r_bp)?
        };
        self.expr_height = left_height.max(self.expr_height.saturating_sub(1));
        Ok(Some(right))
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr> {
        self.nested("expression nesting exceeds maximum depth", |p| {
            p.parse_expr_at_this_level(min_bp)
        })
    }

    /// `parse_expr_bp` without a level of its own.
    fn parse_expr_at_this_level(&mut self, min_bp: u8) -> Result<Expr> {
        // Height accounting (see `expr_height`): start from zero for
        // this expression's own operands, then fold the finished
        // height into the enclosing expression's tally.
        let enclosing_height = std::mem::replace(&mut self.expr_height, 0);
        let mut result = self.parse_expr_bp_inner(min_bp);
        let too_deep = match &result {
            Ok(expr) => self.check_expr_height(expr.span).err(),
            Err(_) => None,
        };
        if let Some(too_deep) = too_deep {
            result = Err(too_deep);
        }
        self.expr_height = enclosing_height.max(self.expr_height + 1);
        result
    }

    /// `parse` one level deeper; past `MAX_DEPTH`, the error `what`.
    fn nested<T>(&mut self, what: &str, parse: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.depth += 1;
        let result = match self.depth > MAX_DEPTH {
            true => Err(Diagnostic::error(Code::NestingTooDeep, self.span(), what)),
            false => parse(self),
        };
        self.depth -= 1;
        result
    }

    fn parse_expr_bp_inner(&mut self, min_bp: u8) -> Result<Expr> {
        let mut left = self.parse_unary()?;

        // Every pass through the loop after the first has wrapped `left`
        // in one more node (operator, call, field access, ...), so the
        // tree is one level taller than on the pass before.
        let mut chained = false;
        loop {
            if chained {
                self.expr_height += 1;
                self.check_expr_height(left.span)?;
            }
            chained = true;

            // The postfix operators, which stand on the line of their
            // operand: a `(`, `[`, `?` or `{` that starts a line starts
            // the next statement.
            if !self.nl_before() {
                match self.peek() {
                    Token::Question => {
                        // `?` is a tight postfix operator: it binds like a
                        // call, so `int.parse(a)? + int.parse(b)?` unwraps
                        // each operand and `-x?` negates the unwrapped
                        // value. The one exception is a pipe stage: a `?`
                        // that ends a stage (parsed at exactly the pipe's
                        // right binding power) is left for the pipe loop,
                        // so `x |> f |> g?` means `(x |> f |> g)?`.
                        if min_bp == prec::PIPE.1 {
                            break;
                        }
                        let span = left.span;
                        self.advance();
                        left = self.mk_expr(ExprKind::QuestionMark(Box::new(left)), span);
                        continue;
                    }
                    Token::LParen => {
                        if prec::CALL < min_bp {
                            break;
                        }
                        left = self.parse_call_expr(left)?;
                        continue;
                    }
                    Token::LBracket => {
                        if prec::CALL < min_bp {
                            break;
                        }
                        left = self.parse_index_expr(left)?;
                        continue;
                    }
                    Token::LBrace if self.is_trailing_closure() => {
                        if prec::TRAILING_CLOSURE < min_bp {
                            break;
                        }
                        let closure = self.parse_trailing_closure()?;
                        // Append the closure to the call or wrap ident in a call
                        left = self.attach_trailing_closure(left, closure);
                        continue;
                    }
                    _ => {}
                }
            }

            // The infix operators, which may start a line.
            let had_newline = self.nl_before();
            // A `return` without a value ends the whole expression it is
            // the last operand of: no operator on the next line goes on
            // with it, at this level or any around it (`1 + return` then
            // `|> f`, `-return` then `== 6`), comment lines between or not.
            if self.after_bare_return() {
                break;
            }

            // Binary operators. + and - are newline-sensitive: `-` is
            // ambiguous with unary negation starting the next statement
            // (`+` is treated the same; silt has no unary plus), so a
            // newline terminates the expression in front of them.
            let binary = BinOp::from_token(self.peek())
                .filter(|op| !(had_newline && matches!(op, BinOp::Add | BinOp::Sub)));
            if let Some(op) = binary {
                let (l_bp, r_bp) = op.binding_power();
                let Some(right) = self.parse_infix_rhs(min_bp, l_bp, r_bp, false)? else {
                    break;
                };
                let span = left.span;
                left = self.mk_expr(ExprKind::Binary(Box::new(left), op, Box::new(right)), span);
                continue;
            }

            match self.peek() {
                // Field access / record update (the `.` may start a line)
                Token::Dot => {
                    if prec::FIELD < min_bp {
                        break;
                    }
                    self.advance();
                    if self.at(&Token::LBrace) {
                        // Record update: expr.{ field: value }
                        let span = left.span;
                        let open = self.span();
                        let (fields, punned) = self.parse_record_fields()?;
                        if fields.is_empty() {
                            self.empty_update(open);
                            continue;
                        }
                        left = self.mk_expr(
                            ExprKind::RecordUpdate {
                                expr: Box::new(left),
                                fields,
                                punned,
                            },
                            span,
                        );
                    } else if matches!(self.peek(), Token::Int(_) | Token::Float(_)) {
                        // `t.0`, and `t.0.1`, whose `0.1` is one token.
                        let index = self.span();
                        let index = &self.source[index.start_offset()..index.end_offset()];
                        return Err(Diagnostic::error(
                            Code::UnsupportedSyntax,
                            self.span(),
                            format!(
                                "tuple indexing ('t.{index}') is not supported; \
                                 destructure instead: 'let (a, b) = t'"
                            ),
                        )
                        .with_help(TUPLE_INDEX_HELP));
                    } else {
                        if self.peek().keyword().is_none()
                            && !matches!(self.peek(), Token::Ident(_))
                            && (self.nl_before() || self.at(&Token::Eof))
                        {
                            return Err(self.name_missing_after_dot(self.pos - 1, None));
                        }
                        let (field, field_span) = self.expect_field_name()?;
                        // Qualified record construction —
                        // `util.Pt { x: 1, y: 2 }` builds the same value as
                        // bare `Pt { x: 1, y: 2 }`, with the qualifier
                        // selecting which module's record type the literal
                        // is checked against.
                        //
                        // Gating mirrors the bare `Pt { ... }` atom exactly
                        // (same-line `{`, match-body suppression via the
                        // record-literal lookahead, trailing-closure
                        // exclusion) so the two spellings accept the same
                        // brace shapes:
                        //   * `util.f { x -> x }` stays a trailing closure;
                        //   * `match util.Pt { _ -> 1 }` keeps its match
                        //     body;
                        //   * a `{` on the next line stays a separate
                        //     statement.
                        if is_constructor(field)
                            && !self.nl_before()
                            && self.at(&Token::LBrace)
                            && !self.is_trailing_closure()
                        {
                            if let ExprKind::Ident(module) = &left.kind
                                && (!self.lbrace_may_be_header_block()
                                    || self.scrutinee_lbrace_is_record_literal())
                            {
                                let module = Qualifier {
                                    name: *module,
                                    span: left.span,
                                };
                                let (fields, punned) = self.parse_record_fields()?;
                                let span = left.span;
                                left = self.mk_expr(
                                    ExprKind::RecordCreate {
                                        module: Some(module),
                                        name: field,
                                        name_span: field_span,
                                        fields,
                                        punned,
                                    },
                                    span,
                                );
                                continue;
                            }
                            // Imports take a single module ident, so only a
                            // one-segment qualifier can ever resolve. A
                            // deeper dotted path (`a.b.Pt { ... }`) or an
                            // arbitrary expression qualifier keeps the
                            // conservative error instead of the old
                            // silent misparse — but only when the brace
                            // contents actually look like record fields
                            // (`ident :`), so blocks and match bodies after
                            // a capitalized field access stay untouched.
                            if self.scrutinee_lbrace_is_record_literal() {
                                let ty = intern::resolve(field);
                                let message = match Self::dotted_path_text(&left) {
                                    Some(path) => format!(
                                        "qualified record construction '{path}.{ty} {{ ... }}' is not supported — \
                                         a record literal takes a single module qualifier ('mod.{ty} {{ ... }}'); \
                                         import the type and use '{ty} {{ ... }}'"
                                    ),
                                    None => format!(
                                        "qualified record construction '{ty} {{ ... }}' after a field access is not supported — \
                                         import the type and use '{ty} {{ ... }}'"
                                    ),
                                };
                                return Err(Diagnostic::error(
                                    Code::UnsupportedSyntax,
                                    field_span,
                                    message,
                                ));
                            }
                        }
                        let span = left.span;
                        left = self.mk_expr(
                            ExprKind::FieldAccess(Box::new(left), field, field_span),
                            span,
                        );
                    }
                    continue;
                }

                // Pipe operator — binds tighter than comparison/boolean operators
                // so `x |> f() == y` parses as `(x |> f()) == y`,
                // but looser than range so `1..10 |> f()` parses as `(1..10) |> f()`
                Token::Pipe => {
                    // Allow trailing closures in the pipe RHS even inside a
                    // match scrutinee (`pipe_rhs: true`). Example:
                    //   match items |> list.any { x -> x > 5 } { true -> … }
                    //                           ^^^^^^^^^^^^^^^  <- trailing closure
                    //                                           ^^^^^^^^^^^^^^^^ <- match body
                    // Braces with nothing after them that could be the
                    // match body are the match body themselves (see
                    // `is_trailing_closure`):
                    //   match items |> list.first { Some(x) -> … }
                    let Some(right) =
                        self.parse_infix_rhs(min_bp, prec::PIPE.0, prec::PIPE.1, true)?
                    else {
                        break;
                    };
                    let span = left.span;
                    left = self.mk_expr(ExprKind::Pipe(Box::new(left), Box::new(right)), span);
                    continue;
                }

                // Range — binds tighter than pipe so `1..10 |> f()` works
                Token::DotDot => {
                    let (l_bp, r_bp) = prec::RANGE;
                    let Some(right) = self.parse_infix_rhs(min_bp, l_bp, r_bp, false)? else {
                        break;
                    };
                    let span = left.span;
                    left = self.mk_expr(ExprKind::Range(Box::new(left), Box::new(right)), span);
                    continue;
                }

                // Type ascription: expr as Type
                Token::As => {
                    if prec::AS < min_bp {
                        break;
                    }
                    self.advance();
                    let type_expr = self.parse_type_expr()?;
                    let span = left.span;
                    left = self.mk_expr(ExprKind::Ascription(Box::new(left), type_expr), span);
                    continue;
                }

                _ => break,
            }
        }

        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        match self.peek() {
            Token::Minus => {
                let span = self.span();
                self.advance();
                // The smallest Int: its magnitude is no Int, so the minus
                // sign and the digits are one literal.
                if !self.nl_before() && matches!(self.peek(), Token::Int(i64::MIN)) {
                    self.advance();
                    return Ok(self.mk_expr(ExprKind::Int(i64::MIN), span));
                }
                // (In front of a parenthesis the parenthesis is the level:
                // the formatter writes `- -x` as `-(-x)`, which must not
                // be nested deeper than what it was written from.)
                let expr = match self.at(&Token::LParen) {
                    true => self.parse_expr_at_this_level(prec::UNARY)?,
                    false => self.parse_expr_bp(prec::UNARY)?,
                };
                Ok(self.mk_expr(ExprKind::Unary(UnaryOp::Neg, Box::new(expr)), span))
            }
            Token::Not => {
                let span = self.span();
                self.advance();
                let expr = self.parse_expr_bp(prec::UNARY)?;
                Ok(self.mk_expr(ExprKind::Unary(UnaryOp::Not, Box::new(expr)), span))
            }
            _ => self.parse_atom(),
        }
    }

    fn parse_atom(&mut self) -> Result<Expr> {
        let span = self.span();

        match self.peek().clone() {
            Token::Int(n) => {
                self.int_in_range(n)?;
                self.advance();
                Ok(self.mk_expr(ExprKind::Int(n), span))
            }
            Token::Float(n) => {
                self.advance();
                Ok(self.mk_expr(ExprKind::Float(n), span))
            }
            Token::Bool(b) => {
                self.advance();
                Ok(self.mk_expr(ExprKind::Bool(b), span))
            }
            Token::StringLit(s) => {
                self.advance();
                Ok(self.mk_expr(ExprKind::StringLit(s), span))
            }
            Token::StringStart(s) => {
                self.advance();
                self.parse_string_interp(s, span)
            }
            Token::Ident(ref name) if is_constructor(*name) => {
                let name = *name;
                self.advance();
                // Could be: Constructor, Constructor(args), or RecordCreate { fields }
                if !self.nl_before() && self.at(&Token::LParen) {
                    let callee = self.mk_expr(ExprKind::Ident(name), span);
                    let args = self.parse_call_args()?;
                    Ok(self.mk_expr(ExprKind::Call(Box::new(callee), args), span))
                } else if !self.nl_before()
                    && self.at(&Token::LBrace)
                    && (!self.lbrace_may_be_header_block()
                        || self.scrutinee_lbrace_is_record_literal())
                    && !self.is_trailing_closure()
                {
                    // Record creation: User { name: "Alice", ... }
                    let (fields, punned) = self.parse_record_fields()?;
                    Ok(self.mk_expr(
                        ExprKind::RecordCreate {
                            module: None,
                            name,
                            name_span: span,
                            fields,
                            punned,
                        },
                        span,
                    ))
                } else {
                    Ok(self.mk_expr(ExprKind::Ident(name), span))
                }
            }
            Token::Ident(name) => {
                self.advance();
                Ok(self.mk_expr(ExprKind::Ident(name), span))
            }
            Token::LParen => {
                self.advance();
                // Unit: ()
                if self.at(&Token::RParen) {
                    self.advance();
                    return Ok(self.mk_expr(ExprKind::Unit, span));
                }
                let what = "parenthesized expression";
                if self.at(&Token::Eof)
                    || self.at_foreign_closer(&Token::RParen)
                    || self.at_fn_decl()
                {
                    return Err(self.unclosed_err(what, &Token::RParen, span));
                }
                let first = self.parse_expr()?;
                if self.at(&Token::Comma) {
                    // Tuple: (a, b, c)
                    self.advance();
                    let mut elems = vec![first];
                    elems.extend(self.comma_list(
                        "tuple literal",
                        span,
                        ListEnd::Close(&Token::RParen),
                        Self::parse_expr,
                    )?);
                    Ok(self.mk_expr(ExprKind::Tuple(elems), span))
                } else {
                    self.close_bracket(what, &Token::RParen, span)?;
                    Ok(first)
                }
            }
            Token::LBracket => {
                self.advance();
                let elems = self.comma_list(
                    "list literal",
                    span,
                    ListEnd::Close(&Token::RBracket),
                    |p| {
                        if p.at(&Token::DotDot) {
                            p.advance();
                            Ok(ListElem::Spread(p.parse_expr()?))
                        } else {
                            Ok(ListElem::Single(p.parse_expr()?))
                        }
                    },
                )?;
                Ok(self.mk_expr(ExprKind::List(elems), span))
            }
            Token::HashBrace => {
                self.advance();
                let pairs =
                    self.comma_list("map literal", span, ListEnd::Close(&Token::RBrace), |p| {
                        let key = p.parse_expr()?;
                        p.expect(&Token::Colon)?;
                        Ok((key, p.parse_expr()?))
                    })?;
                Ok(self.mk_expr(ExprKind::Map(pairs), span))
            }
            Token::HashBracket => {
                self.advance();
                let elems = self.comma_list(
                    "set literal",
                    span,
                    ListEnd::Close(&Token::RBracket),
                    Self::parse_expr,
                )?;
                Ok(self.mk_expr(ExprKind::SetLit(elems), span))
            }
            Token::LBrace => {
                // A trailing closure, `{ x -> ... }`, or a block.
                if self.is_trailing_closure() {
                    self.parse_trailing_closure_as_lambda()
                } else if let Some(first) = self.tokens.get(self.pos + 1)
                    && (matches!(first.kind, Token::Ident(_)) || first.kind.keyword().is_some())
                    && matches!(
                        self.tokens.get(self.pos + 2).map(|t| &t.kind),
                        Some(Token::Comma | Token::Colon)
                    )
                {
                    // `{ x: ...` or `{ x, ...` starts no block and no
                    // closure: the fields of a record, without its type.
                    // (Or a closure but for the type of its parameter,
                    // `{ xs: List<Int> -> ... }`.)
                    let error = self.record_without_a_name(first.span);
                    if let Some(Token::Ident(ty)) = self.tokens.get(self.pos + 3).map(|t| &t.kind) {
                        let ty = *ty;
                        self.pos += 4;
                        self.refuse_foreign_type_arguments(ty, true)?;
                    }
                    Err(error)
                } else if let Some(first) = self.tokens.get(self.pos + 1)
                    && (self.pos.checked_sub(1)).is_some_and(|at| {
                        matches!(
                            self.tokens[at].kind,
                            Token::Eq | Token::LParen | Token::Comma | Token::LBracket
                        )
                    })
                    && self.braces_hold_assigned_fields()
                {
                    // `let u = { name = "a" }`: braces given as a value
                    // that hold only `name = value` items, the fields of
                    // a record as other languages write them.
                    Err(self.record_without_a_name(first.span))
                } else if let Some(dots) = self.tokens.get(self.pos + 1)
                    && dots.kind == Token::DotDot
                {
                    // `{ ..p, x: 1 }`: no statement starts with `..`.
                    Err(Diagnostic::error(
                        Code::UnsupportedSyntax,
                        dots.span,
                        "silt has no spread of a record: a record with some fields changed is written `p.{ x: 2 }`",
                    ))
                } else {
                    self.parse_block()
                }
            }
            Token::Match => self.parse_match_expr(),
            Token::Return => {
                self.advance();
                // A `return` has a value when one follows on its line: not
                // before a line break, a closer, a comma or the end
                // (`[a, return]`, `f(return)`).
                let closes = [Token::RBrace, Token::RParen, Token::RBracket, Token::Comma];
                if self.nl_before() || self.at(&Token::Eof) || closes.iter().any(|t| self.at(t)) {
                    Ok(self.mk_expr(ExprKind::Return(None), span))
                } else {
                    let val = self.parse_expr()?;
                    Ok(self.mk_expr(ExprKind::Return(Some(Box::new(val))), span))
                }
            }
            _ => {
                if self.at_double_slash() {
                    return Err(self.double_slash());
                }
                if let Some(d) = self.foreign_syntax(Foreign::Expr) {
                    return Err(d);
                }
                let d = Diagnostic::error(
                    Code::ExpectedExpression,
                    self.found_span(),
                    format!("expected expression, found {}", self.found()),
                );
                if let Some(help) = self.nested_fn_help() {
                    return Err(self.unclosed_fn_body(d).with_help(help));
                }
                Err(self.with_line_start_help(d))
            }
        }
    }

    /// The error `d` of the `+` at the cursor, which starts a line
    /// behind a value, with the help to end the line above with it; of a
    /// `++` there, the error that silt has none (the `+` help would lead
    /// two strings into a type error).
    fn line_start_plus(&self, d: Diagnostic) -> Diagnostic {
        match self.plus_plus_here() {
            Some(plus_plus) => plus_plus,
            None => d.with_help(LINE_START_PLUS),
        }
    }

    /// The error of a `++` at the cursor (two glued `+`), if one is there.
    fn plus_plus_here(&self) -> Option<Diagnostic> {
        let cur = self.tokens.get(self.pos)?;
        let next = self.tokens.get(self.pos + 1)?;
        (cur.kind == Token::Plus && next.kind == Token::Plus && cur.span.end == next.span.start)
            .then(|| {
                Diagnostic::error(
                    Code::UnsupportedSyntax,
                    cur.span.to(next.span),
                    NO_PLUS_PLUS,
                )
            })
    }

    /// The error `d` for a `fn` where an expression is expected, in the
    /// body of a declared function, when what holds the `fn` is never
    /// closed behind it (no token behind it is outside it): then that
    /// body most likely lacks its `}`, which is said first. Otherwise
    /// (the `fn` is inside a body that closes behind it) `d` as it is.
    fn unclosed_fn_body(&self, d: Diagnostic) -> Diagnostic {
        let Some((_, open)) = self.fn_body else {
            return d;
        };
        let depth = self.delim_depth_at(self.pos);
        if self.delim_depth[self.pos..].iter().any(|at| *at < depth) {
            return d;
        }
        let at = match self.peek() {
            Token::Pub => self.pos + 1,
            _ => self.pos,
        };
        let Some(Token::Ident(name)) = self.tokens.get(at + 1).map(|tok| &tok.kind) else {
            return d;
        };
        let d = self.unclosed_err("function body", &Token::RBrace, open);
        // The innermost bracket still open, when it is not the body's
        // own `{` (a closure's, a call's), is where the `}` most likely
        // is missing.
        let written = |span: Span| &self.source[span.start_offset()..span.end_offset()];
        let line = |span: Span| self.source[..span.start_offset()].matches('\n').count() + 1;
        // The innermost bracket still open, when it is not the body's
        // own `{` (a closure's, a call's): its closer is missing.
        let inner = (0..self.pos)
            .rev()
            .find(|&i| self.delim_depth[i] < depth)
            .map(|i| &self.tokens[i])
            .filter(|tok| tok.span != open);
        // Else the bracket of an earlier line that the last closer before
        // here closed: a closure's `}` missing makes the `}` meant for
        // the body close it.
        let closed = || {
            let at = self.pos.checked_sub(1)?;
            let to = &self.tokens[at];
            if !to.kind.closes_bracket() {
                return None;
            }
            let from = (0..at)
                .rev()
                .find(|&i| self.delim_depth[i] < self.delim_depth[at])?;
            let from = &self.tokens[from];
            (from.kind.opens_bracket() && from.span != open && line(from.span) < line(to.span))
                .then_some((from, to))
        };
        let d = match inner {
            Some(tok) if tok.kind.opens_bracket() => d.with_label(
                tok.span,
                format!("this `{}` is still open", written(tok.span)),
            ),
            Some(_) => d,
            None => match closed() {
                Some((from, to)) => d.with_label(
                    from.span,
                    format!(
                        "this `{}` is closed by the `{}` on line {}",
                        written(from.span),
                        written(to.span),
                        line(to.span)
                    ),
                ),
                None => d,
            },
        };
        d.with_help(format!(
            "if `{name}` is a function of its own, a `}}` is missing above it"
        ))
    }

    /// The help for a `fn name(...)` (or `pub fn name(...)`) where an
    /// expression is expected inside a function or closure body: there a
    /// function is a closure bound by a `let`, which may call itself by
    /// that name. The closure takes the parameters as they are written,
    /// when they are on one line. A top-level `let` is in no body: no
    /// help.
    fn nested_fn_help(&self) -> Option<String> {
        if self.bodies == 0 {
            return None;
        }
        let at = match self.peek() {
            Token::Pub => self.pos + 1,
            _ => self.pos,
        };
        if self.tokens.get(at).map(|tok| &tok.kind) != Some(&Token::Fn) {
            return None;
        }
        let Some(Tok {
            kind: Token::Ident(name),
            ..
        }) = self.tokens.get(at + 1)
        else {
            return None;
        };
        let params = match self.tokens.get(at + 2) {
            Some(open) if open.kind == Token::LParen => {
                let mut depth = 0usize;
                let close = self.tokens[at + 2..].iter().find(|tok| {
                    match tok.kind {
                        ref kind if kind.opens_bracket() => depth += 1,
                        ref kind if kind.closes_bracket() => depth -= 1,
                        Token::Eof => return true,
                        _ => {}
                    }
                    depth == 0
                })?;
                self.source
                    .get(open.span.end as usize..close.span.start as usize)
                    .filter(|written| close.kind == Token::RParen && !written.contains('\n'))
                    .map(|written| written.trim().to_string())
            }
            _ => None,
        };
        let closure = match params.as_deref() {
            Some("") => "{ -> ... }".to_string(),
            Some(params) => format!("{{ {params} -> ... }}"),
            None => "{ ... -> ... }".to_string(),
        };
        let name = intern::resolve(*name);
        let name = match name.starts_with(char::is_uppercase) {
            true => lower_name(&name),
            false => name.to_string(),
        };
        Some(format!(
            "a function cannot be declared inside another; bind a closure: \
             `let {name} = {closure}`"
        ))
    }

    // ── String interpolation ─────────────────────────────────────────

    fn parse_string_interp(&mut self, start_text: String, span: Span) -> Result<Expr> {
        let mut parts = Vec::new();
        if !start_text.is_empty() {
            parts.push(StringPart::Literal(start_text));
        }

        // Parse expression inside interpolation
        let expr = self.parse_interpolated()?;
        parts.push(StringPart::Expr(expr));

        // Now we should see StringMiddle or StringEnd
        loop {
            match self.peek().clone() {
                Token::StringMiddle(text) => {
                    self.advance();
                    if !text.is_empty() {
                        parts.push(StringPart::Literal(text));
                    }
                    let expr = self.parse_interpolated()?;
                    parts.push(StringPart::Expr(expr));
                }
                Token::StringEnd(text) => {
                    self.advance();
                    if !text.is_empty() {
                        parts.push(StringPart::Literal(text));
                    }
                    break;
                }
                _ => {
                    // (`"{x⏎+ 1}"`: as outside a string, a line that
                    // starts with an operator is no going on of the line
                    // above.)
                    let d = Diagnostic::error(
                        Code::ExpectedExpression,
                        self.span(),
                        "invalid expression in string interpolation; use \\{ for a literal brace",
                    );
                    return Err(self.with_line_start_help(d));
                }
            }
        }

        Ok(self.mk_expr(ExprKind::StringInterp(parts), span))
    }

    /// The expression of an interpolation, behind its `{`. An empty one
    /// (`"{}"`) is refused in its own words: the token that ends it,
    /// `}"`, is no expression a program wrote.
    fn parse_interpolated(&mut self) -> Result<Expr> {
        if matches!(self.peek(), Token::StringMiddle(_) | Token::StringEnd(_)) {
            return Err(Diagnostic::error(
                Code::ExpectedExpression,
                self.span(),
                "an interpolation `{}` holds no expression: write the value inside, `{name}`, \
                 or `\\{` for a literal brace",
            ));
        }
        self.parse_expr()
    }

    // ── Function calls ───────────────────────────────────────────────

    fn parse_call_expr(&mut self, callee: Expr) -> Result<Expr> {
        let span = callee.span;
        let args = self.parse_call_args()?;
        // Trailing closures are handled by the postfix loop in parse_expr_bp,
        // which respects min_bp and correctly suppresses them in match scrutinees.
        Ok(self.mk_expr(ExprKind::Call(Box::new(callee), args), span))
    }

    fn parse_call_args(&mut self) -> Result<Vec<Expr>> {
        let open = self.expect(&Token::LParen)?.span;
        self.comma_list(
            CALL_ARGUMENTS,
            open,
            ListEnd::Close(&Token::RParen),
            Self::parse_expr,
        )
    }

    fn parse_index_expr(&mut self, left: Expr) -> Result<Expr> {
        // Postfix indexing (`xs[i]`) is reserved syntax but not yet implemented.
        // Reject it with an actionable error message pointing at the typed
        // accessors users should reach for instead.
        let _ = left;
        let bracket_span = self.span();
        Err(Diagnostic::error(
            Code::UnsupportedSyntax,
            bracket_span,
            "postfix indexing is not supported; use list.get(xs, i), \
                      map.get(m, k), or string.slice(s, i, i + 1)",
        ))
    }

    // ── Trailing closures ────────────────────────────────────────────

    fn is_trailing_closure(&self) -> bool {
        if !self.lbrace_starts_closure() {
            return false;
        }
        match self.header_here() {
            None => true,
            // A match body has exactly the closure shape (`{ x -> ... }`),
            // so in a scrutinee the braces are the match body, unless
            // another `{` follows them on their line: then they are the
            // closure of a call and the `{` is the body
            // (`match list.find(xs) { x -> x > 1 } {`). (Not in a match
            // that stands in another header, whose `{` that is.) Behind
            // `|>` a closure is also allowed where something else that
            // can be the rest of the scrutinee comes after it.
            Some(header) => {
                !header.nested && self.brace_follows_braces_on_line()
                    || header.in_pipe_rhs && self.scrutinee_continues_after_braces()
            }
        }
    }

    /// True when a `{` at the current position could be the block of the
    /// enclosing header. A constructor in front of such a `{` starts a
    /// record literal only if the braces hold `field: value` pairs (see
    /// `scrutinee_lbrace_is_record_literal`).
    fn lbrace_may_be_header_block(&self) -> bool {
        self.header_here().is_some()
    }

    /// For the braces at the current position: true when another `{`
    /// follows their `}` on the same line.
    fn brace_follows_braces_on_line(&self) -> bool {
        let next = self.after_braces();
        next < self.tokens.len()
            && self.tokens[next].kind == Token::LBrace
            && !self.starts_line.get(next).copied().unwrap_or(true)
    }

    /// The index of the token behind the `}` that closes the braces at
    /// the current position (`tokens.len()` or more if they are not
    /// closed).
    fn after_braces(&self) -> usize {
        let inside = self.delim_depth_at(self.pos) + 1;
        let mut close = self.pos + 1;
        while close < self.tokens.len() {
            let is_closer = matches!(
                self.tokens[close].kind,
                Token::RBrace | Token::RParen | Token::RBracket | Token::StringEnd(_)
            );
            if is_closer && self.delim_depth_at(close) == inside {
                break;
            }
            close += 1;
        }
        close + 1
    }

    /// For closure-shaped braces at the current position: true when the
    /// token after the matching `}` can continue the expression the
    /// braces belong to, or open a further block. False when nothing of
    /// the kind follows: in a match scrutinee the braces then have to be
    /// the match body itself, as in
    /// `match xs |> list.first { Some(x) -> x ... }`.
    fn scrutinee_continues_after_braces(&self) -> bool {
        let next = self.after_braces();
        if next > self.tokens.len() {
            // Unclosed braces: leave the report to the closure parser.
            return true;
        }
        let crossed_newline = self.starts_line.get(next).copied().unwrap_or(false);
        self.tokens
            .get(next)
            .is_some_and(|t| continues_after_braces(&t.kind, crossed_newline))
    }

    /// True when the current token is a `{` whose contents start like a
    /// closure: `params ->` (see `closure_head`).
    fn lbrace_starts_closure(&self) -> bool {
        if self.peek() != &Token::LBrace {
            return false;
        }
        // The contents at the brace's own depth: of a nested group, only
        // its opener (its contents and its closer sit deeper).
        let inside = self.delim_depth_at(self.pos) + 1;
        closure_head(
            (self.pos + 1..self.tokens.len())
                .filter(|&i| self.delim_depth_at(i) <= inside)
                .map(|i| &self.tokens[i].kind),
        )
    }

    /// In match-scrutinee position, the `{` after a bare constructor is
    /// normally suppressed so the match-body `{` isn't consumed as part
    /// of the scrutinee expression. But a record literal
    /// `Ctor { field: v, ... }` is syntactically distinct from a match
    /// body `{ pattern -> body }`: the former has `Ident Colon`, or
    /// `Ident Comma` (a shorthand field and more), or one name alone
    /// (`P { x }`), immediately after `{`; the latter has `Pattern
    /// Arrow`, and a block never starts with any of these that the
    /// header could mean. This bounded lookahead lets a record literal
    /// through inside scrutinee position without breaking match-body
    /// suppression.
    fn scrutinee_lbrace_is_record_literal(&self) -> bool {
        if self.peek() != &Token::LBrace {
            return false;
        }
        let i = self.pos + 1;
        if self.field_name_and_colon_at(i) {
            return true;
        }
        matches!(self.tokens.get(i).map(|t| &t.kind), Some(Token::Ident(_)))
            && matches!(
                self.tokens.get(i + 1).map(|t| &t.kind),
                Some(Token::Comma | Token::RBrace)
            )
    }

    /// Render an `Ident` / dotted `FieldAccess` chain (`util`,
    /// `a.b.util`) back to source text for diagnostics. Returns `None`
    /// for anything that isn't a simple dotted path. Used by the
    /// deep-path qualified-record-construction error (only a SINGLE
    /// module qualifier is real syntax) to
    /// echo the path the user wrote.
    fn dotted_path_text(expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::Ident(name) => Some(intern::resolve(*name)),
            ExprKind::FieldAccess(base, field, _) => Some(format!(
                "{}.{}",
                Self::dotted_path_text(base)?,
                intern::resolve(*field)
            )),
            _ => None,
        }
    }

    fn parse_trailing_closure(&mut self) -> Result<Expr> {
        self.parse_trailing_closure_as_lambda()
    }

    fn parse_trailing_closure_as_lambda(&mut self) -> Result<Expr> {
        let span = self.span();
        self.expect(&Token::LBrace)?;
        let params = self.parse_closure_params(span)?;
        self.expect(&Token::Arrow)?;

        // Parse body statements
        self.bodies += 1;
        let stmts = self.parse_stmt_list(&Token::RBrace);
        self.bodies -= 1;
        let stmts = stmts?;
        self.close_bracket("closure", &Token::RBrace, span)?;

        let body = if stmts.len() == 1 {
            if let Stmt::Expr(e) = &stmts[0] {
                e.clone()
            } else {
                self.mk_expr(ExprKind::Block(stmts), span)
            }
        } else {
            self.mk_expr(ExprKind::Block(stmts), span)
        };

        Ok(self.mk_expr(
            ExprKind::Lambda {
                params,
                body: Box::new(body),
            },
            span,
        ))
    }

    /// Closure parameters: the data-parameter grammar of a named
    /// function, `pattern` or `pattern: Type`, separated by commas and
    /// ended by `->`. The pattern may destructure (`(a, b)`,
    /// `Point { x, y }`, `User { name, .. }`); there is no return-type
    /// annotation, the body's type is the closure's return type.
    /// `open` is the `{` of the closure; the `->` is left for the caller.
    fn parse_closure_params(&mut self, open: Span) -> Result<Vec<Param>> {
        // Closure params terminate at `->`, not a closing bracket.
        let end = ListEnd::Before(&Token::Arrow);
        self.comma_list("closure parameter list", open, end, |p| {
            if p.at(&Token::Type) {
                return Err(Diagnostic::error(
                    Code::UnsupportedSyntax,
                    p.span(),
                    "a closure cannot take a 'type' parameter; declare a named function",
                ));
            }
            p.parse_data_param()
        })
    }

    fn attach_trailing_closure(&mut self, callee: Expr, closure: Expr) -> Expr {
        let span = callee.span;
        match callee.kind {
            ExprKind::Call(f, mut args) => {
                args.push(closure);
                self.mk_expr(ExprKind::Call(f, args), span)
            }
            _ => {
                // Wrap as a call: `f { x -> body }` → f(closure)
                self.mk_expr(ExprKind::Call(Box::new(callee), vec![closure]), span)
            }
        }
    }

    // ── Match ────────────────────────────────────────────────────────

    fn parse_match_expr(&mut self) -> Result<Expr> {
        let span = self.span();
        self.expect(&Token::Match)?;

        // Guardless match: `match { cond -> body ... }`
        let guardless = self.at(&Token::LBrace);
        let scrutinee = if guardless {
            None
        } else {
            // The scrutinee is a header expression (see `BlockHeader`):
            // the match body `{` that follows it must not be consumed as
            // a trailing closure or as the braces of a record literal.
            let expr = self.parse_header_expr()?;
            Some(Box::new(expr))
        };

        let open = self.expect(&Token::LBrace)?.span;

        // (The name of the value a match on a name matches, for the help
        // of a refused `P { .. } as q` arm: `v: P`.)
        let bound = match scrutinee.as_deref().map(|expr| &expr.kind) {
            Some(ExprKind::Ident(name)) => Some(*name),
            _ => None,
        };
        let mut arms = Vec::new();
        // The pattern of the arm above, for the error of a statement that
        // stands where an arm should.
        let mut above: Option<&str> = None;
        while !self.at(&Token::RBrace) && !self.at(&Token::Eof) {
            if !arms.is_empty() && self.at_statement_not_arm() {
                return Err(self.statement_in_arm(above));
            }
            let start = self.pos;
            above = self
                .line_text(start, |kind| *kind == Token::Arrow)
                .map(|(pattern, _)| pattern);
            let arm = self.parse_match_arm(guardless)?;
            if !guardless {
                self.record_as_type_helps(&arm.pattern, true, bound);
            }
            arms.push(arm);
            // Arms are separated by line breaks, as statements are. A
            // comma behind an arm is what other languages write there.
            if self.at_on_line(&Token::Comma) {
                let comma = self.span();
                return Err(Diagnostic::error(
                    Code::UnsupportedSyntax,
                    comma,
                    "match arms are separated by line breaks, not by commas: remove the ','",
                )
                .with_fix("remove the comma", vec![(comma, String::new())]));
            }
            if !self.nl_before() && !self.at(&Token::RBrace) && !self.at(&Token::Eof) {
                return Err(self.same_line_err("match arm"));
            }
        }
        self.close_bracket("match body", &Token::RBrace, open)?;

        Ok(self.mk_expr(
            ExprKind::Match {
                expr: scrutinee,
                arms,
            },
            span,
        ))
    }

    fn parse_match_arm(&mut self, guardless: bool) -> Result<MatchArm> {
        if self.at(&Token::Else) && self.next_on_line() == Some(&Token::Arrow) {
            return Err(Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                "the arm for every other value is `_ ->`",
            ));
        }
        if guardless {
            // Guardless match: each arm's LHS is a boolean expression or `_`
            let arm_start = self.span();
            let is_wildcard =
                matches!(self.peek(), Token::Ident(name) if *name == intern::intern("_"));
            if is_wildcard {
                self.advance();
                let arrow = self.expect(&Token::Arrow)?.span;
                let body = self.arm_body(arrow)?;
                return Ok(MatchArm {
                    pattern: Pattern::new(PatternKind::Wildcard, arm_start),
                    guard: None,
                    body,
                });
            }
            let condition = self.parse_expr()?;
            // (The arm's place is the condition as written, its
            // parentheses too: `(true)`.)
            let written = self.close(arm_start);
            let arrow = self.expect(&Token::Arrow)?.span;
            let body = self.arm_body(arrow)?;
            return Ok(MatchArm {
                pattern: Pattern::new(PatternKind::Wildcard, written),
                guard: Some(Box::new(condition)),
                body,
            });
        }

        let start = self.pos;
        let pattern = self.parse_pattern()?;
        if !self.nl_before() && *self.peek() == Token::Ident(intern::intern("if")) {
            let d = Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                "a guard of a match arm is written `when`, not `if`",
            );
            let written = self
                .text_between(start, self.pos)
                .zip(self.line_text(self.pos + 1, |kind| *kind == Token::Arrow));
            return Err(match written {
                Some((pattern, (guard, _))) => {
                    d.with_help(format!("write `{pattern} when {guard} ->`"))
                }
                None => d,
            });
        }

        // Optional guard: `when condition`
        let guard = if self.at(&Token::When) {
            self.advance();
            let start = self.span();
            let mut guard = self.parse_expr()?;
            // (A literal guard's place is the guard as written, its
            // parentheses too: `when (true)`, as a condition's is.)
            if let ExprKind::Bool(_) = guard.kind {
                guard.span = self.close(start);
            }
            Some(Box::new(guard))
        } else {
            None
        };

        let arrow = self.expect(&Token::Arrow)?.span;
        let body = self.arm_body(arrow)?;

        Ok(MatchArm {
            pattern,
            guard,
            body,
        })
    }

    /// Whether the line at the cursor, where an arm of a `match` should
    /// start, is a statement: a `let`, `when` or `return`, or a call or
    /// pipeline of a name with no `->` behind it before the next line
    /// that goes on with none.
    fn at_statement_not_arm(&self) -> bool {
        if matches!(self.peek(), Token::Let | Token::When | Token::Return) {
            return true;
        }
        let called = matches!(self.peek(), Token::Ident(name) if !is_constructor(*name))
            && matches!(
                self.next_on_line(),
                Some(Token::LParen | Token::Dot | Token::Pipe)
            );
        if !called {
            return false;
        }
        let depth = self.delim_depth_at(self.pos);
        for at in self.pos + 1..self.tokens.len() {
            if self.delim_depth_at(at) != depth {
                continue;
            }
            let kind = &self.tokens[at].kind;
            let line_goes_on = kind.continues_a_line()
                || !matches!(self.tokens[at - 1].kind, Token::RParen | Token::RBrace)
                    && !self.is_plain_value(at - 1);
            match kind {
                Token::Arrow => return false,
                Token::RBrace => return true,
                Token::Eof => return false,
                // (A line of the pattern: its next alternative, or its guard.)
                Token::Bar | Token::When => {}
                _ if self.starts_line[at] && !line_goes_on => return true,
                _ => {}
            }
        }
        false
    }

    /// The error of a statement at the cursor behind the value of the arm
    /// of `pattern`, or in its place.
    fn statement_in_arm(&self, pattern: Option<&str>) -> Diagnostic {
        Diagnostic::error(
            Code::UnsupportedSyntax,
            self.span(),
            "an arm's body is one expression; statements stand in a block",
        )
        .with_help(format!(
            "put them in braces, `{} -> {{ ... }}`",
            pattern.unwrap_or("p")
        ))
    }

    /// The value of a match arm, behind its `->` (at `arrow`). Where the
    /// arm's line ends at its `->`, and what was read as its value on the
    /// next line is followed there by a `->` (`2 -> "b"`, which no value
    /// is followed by), that line is the next arm: this arm has no value,
    /// which is the error, at its `->`.
    fn arm_body(&mut self, arrow: Span) -> Result<Expr> {
        let on_next_line = self.nl_before();
        if self.at(&Token::Let) || self.at(&Token::When) {
            // (The pattern stands in front of the arrow, on its line.)
            let end = self.pos - 1;
            let start = (0..end)
                .rev()
                .find(|&at| self.starts_line[at])
                .filter(|&at| self.delim_depth_at(at) == self.delim_depth_at(end));
            let pattern = start.and_then(|start| self.text_between(start, end));
            return Err(self.statement_in_arm(pattern));
        }
        let body = self.parse_expr()?;
        if on_next_line && self.at(&Token::Arrow) && !self.nl_before() {
            return Err(Diagnostic::error(
                Code::ExpectedExpression,
                arrow,
                "this match arm has no value: write it after the `->`",
            ));
        }
        Ok(body)
    }

    // ── Record fields ────────────────────────────────────────────────

    /// The braces of a record literal or a record update, at the `{`:
    /// `{ name: expr, ... }`, where a field written `name` alone is
    /// `name: name` (the shorthand of record patterns).
    fn parse_record_fields(&mut self) -> Result<RecordFields> {
        let open = self.expect(&Token::LBrace)?.span;
        let mut punned = Vec::new();
        let fields = self.comma_list(
            "record literal",
            open,
            ListEnd::Close(&Token::RBrace),
            |p| {
                if p.at(&Token::DotDot) || p.at(&Token::Dot) {
                    return Err(Diagnostic::error(
                        Code::UnsupportedSyntax,
                        p.span(),
                        "silt has no spread of a record: a record with some fields changed is written `p.{ x: 2 }`",
                    ));
                }
                let keyword = p.peek().keyword();
                let (name, name_span) = p.expect_field_name()?;
                if !p.at(&Token::Colon) {
                    if let Some(keyword) = keyword {
                        return Err(Self::keyword_field_alone(
                            name_span, keyword, "its value", "value",
                        ));
                    }
                    // The shorthand: the field takes the value of the
                    // name in scope.
                    let value = p.mk_expr(ExprKind::Ident(name), name_span);
                    punned.push(name);
                    return Ok((name, value));
                }
                p.advance();
                Ok((name, p.parse_expr()?))
            },
        )?;
        Ok((fields, punned))
    }

    /// The error for an element behind the rest of a pattern (`..`,
    /// `..tail`), when `seen` says there was one: the rest stands last.
    fn nothing_after_rest(&self, seen: bool, rest: &str, close: char, list: &str) -> Result<()> {
        if !seen {
            return Ok(());
        }
        Err(Diagnostic::error(
            Code::ExpectedToken,
            self.found_span(),
            format!(
                "expected '{close}' after `{rest}` in {list}, found {}",
                self.found()
            ),
        ))
    }

    // ── Patterns ─────────────────────────────────────────────────────

    fn parse_pattern(&mut self) -> Result<Pattern> {
        // (The depth is the nesting of expressions and patterns
        // together: the first pattern past it, a closure's parameter
        // say, is the expressions'.)
        let what = match self.pattern_depth {
            0 => "expression nesting exceeds maximum depth",
            _ => "pattern nesting exceeds maximum depth",
        };
        let result = self.nested(what, |p| {
            p.pattern_depth += 1;
            let result = p.parse_pattern_inner();
            p.pattern_depth -= 1;
            result
        });
        if self.pattern_depth == 0
            && let Ok(pattern) = &result
        {
            let binders = &mut self.binders;
            pattern.for_each_binder(&mut |name, _, _| binders.push((name, false)));
        }
        result
    }

    fn parse_pattern_inner(&mut self) -> Result<Pattern> {
        let first = self.parse_primary_pattern()?;
        // Check for or-pattern: pat1 | pat2 | ...
        // An alternative may start the next line with its `|`.
        if self.at(&Token::Bar) {
            let or_span = first.span;
            let mut alts = vec![first];
            while self.at(&Token::Bar) {
                self.advance();
                alts.push(self.parse_primary_pattern()?);
            }
            if self.at(&Token::As) {
                // (Whether `A | B as x` names the whole or only `B` is
                // not for the reader to guess.)
                let last = alts.last().map_or(or_span, |alt| alt.span);
                let whole = self.written(or_span.to(last)).unwrap_or("A | B");
                let name = self.as_name_at(self.pos + 1);
                return Err(Diagnostic::error(
                    Code::ExpectedToken,
                    self.found_span(),
                    "an or-pattern named with `as` stands in parentheses",
                )
                .with_help(format!(
                    "write `({whole}) as {name}` to name the whole value"
                )));
            }
            Ok(self.mk_pattern(PatternKind::Or(alts), or_span))
        } else {
            self.parse_as_names(first)
        }
    }

    /// The name an `as` at token `at - 1` gives, for a help: the name
    /// written there, or `x`.
    fn as_name_at(&self, at: usize) -> String {
        match self.tokens.get(at).map(|tok| &tok.kind) {
            Some(Token::Ident(name)) if !is_constructor(*name) && *name != intern::intern("_") => {
                intern::resolve(*name).to_string()
            }
            _ => "x".to_string(),
        }
    }

    /// `pattern` with the `as name` behind it, if there are any:
    /// `[_, ..] as xs`, `(A | B) as x`.
    fn parse_as_names(&mut self, mut pattern: Pattern) -> Result<Pattern> {
        while self.at(&Token::As) {
            self.advance();
            let name_span = self.found_span();
            let name = match self.peek().clone() {
                Token::Ident(name) if !is_constructor(name) && name != intern::intern("_") => {
                    self.advance();
                    name
                }
                _ => {
                    return Err(Diagnostic::error(
                        Code::ExpectedIdentifier,
                        name_span,
                        format!(
                            "expected a lowercase name after `as` in a pattern, found {}",
                            self.found()
                        ),
                    ));
                }
            };
            // `as` stands behind a pattern that tests or binds something:
            // behind a name or `_`, or behind another `as`, a name already
            // binds the whole value; behind `(_, _)`, `[..]` or `P { .. }`
            // the name alone binds the same value.
            let named = match &pattern.kind {
                PatternKind::Ident(_) | PatternKind::Wildcard => {
                    Some(Some(intern::resolve(name).to_string()))
                }
                PatternKind::As { .. } => Some(self.written(pattern.span).map(str::to_string)),
                _ => None,
            };
            if named.is_none() && !self.cut_short && tests_and_binds_nothing(&pattern) {
                let written = self.written(pattern.span).filter(|w| !w.contains('\n'));
                let message = match written {
                    Some(written) => format!(
                        "`{written}` tests nothing and binds nothing: the name alone binds the \
                         whole value"
                    ),
                    None => "the pattern before `as` tests nothing and binds nothing: the name \
                             alone binds the whole value"
                        .to_string(),
                };
                self.keep_or_count(
                    Diagnostic::error(Code::AsBehindName, pattern.span.to(name_span), message)
                        .with_help(format!("write `{}`", intern::resolve(name))),
                );
            }
            if let Some(named) = named.filter(|_| !self.cut_short) {
                let d = Diagnostic::error(
                    Code::AsBehindName,
                    pattern.span.to(name_span),
                    "a name already binds the whole value: `as` stands behind a pattern that \
                     tests it",
                );
                self.keep_or_count(match named {
                    Some(named) => d.with_help(format!("write `{named}`")),
                    None => d,
                });
            }
            let start = pattern.span;
            pattern = self.mk_pattern(
                PatternKind::As {
                    pattern: Box::new(pattern),
                    name,
                    name_span,
                },
                start,
            );
            if self.at(&Token::Bar) {
                let at = self.found_span();
                let named = match &pattern.kind {
                    PatternKind::As { pattern, .. } => self.written(pattern.span),
                    _ => None,
                };
                let named = named.unwrap_or("A").to_string();
                // The alternative behind the `|`, as written, for the help.
                self.advance();
                let errors = self.errors.len();
                let next = self.parse_primary_pattern().ok();
                self.errors.truncate(errors);
                let next = next.and_then(|p| self.written(p.span)).unwrap_or("B");
                let name = intern::resolve(name);
                return Err(Diagnostic::error(
                    Code::ExpectedToken,
                    at,
                    "an alternative named with `as` stands in parentheses",
                )
                .with_help(format!(
                    "write `({named} as {name}) | ({next} as {name})`, or `({named} | {next}) as \
                     {name}` to name the whole value"
                )));
            }
        }
        Ok(pattern)
    }

    /// A number pattern at a number or a `-`: `[-]N`, or a range
    /// `[-]N..[-]M` of two Ints or two Floats. The digits stand on the
    /// line of their `-`, and the end on the line of the `..`.
    fn parse_number_pattern(&mut self) -> Result<PatternKind> {
        let negated = self.at(&Token::Minus);
        if negated {
            self.advance();
        }
        let start = match negated && self.nl_before() {
            true => None,
            false => self.pattern_number(None, negated)?,
        };
        let Some(start) = start else {
            return Err(Diagnostic::error(
                Code::ExpectedPattern,
                self.span(),
                "expected number after -",
            ));
        };
        if !self.at_on_line(&Token::DotDot) {
            return Ok(match start {
                PatternNumber::Int(n) => PatternKind::Int(n),
                PatternNumber::Float(n) => PatternKind::Float(n),
            });
        }
        self.advance();
        let negated = self.at_on_line(&Token::Minus);
        if negated {
            self.advance();
        }
        let end = match self.nl_before() {
            true => None,
            false => self.pattern_number(Some(start), negated)?,
        };
        let word = match start {
            PatternNumber::Int(_) => "integer",
            PatternNumber::Float(_) => "float",
        };
        match (start, end) {
            (PatternNumber::Int(a), Some(PatternNumber::Int(b))) => Ok(PatternKind::Range(a, b)),
            (PatternNumber::Float(a), Some(PatternNumber::Float(b))) => {
                Ok(PatternKind::FloatRange(a, b))
            }
            _ => Err(self.foreign_syntax(Foreign::Pattern).unwrap_or_else(|| {
                Diagnostic::error(
                    Code::ExpectedPattern,
                    self.span(),
                    match negated {
                        true => format!("expected {word} after - in range pattern"),
                        false => format!("expected {word} end for range pattern"),
                    },
                )
            })),
        }
    }

    /// The number token here, taken, of the kind of `like` (either kind
    /// for `None`), with the sign `negated` gives it; `None` takes
    /// nothing. An Int without a `-` is one that is in range;
    /// `wrapping_neg`: the magnitude 2^63 is `i64::MIN` already (see
    /// `Token::Int`).
    fn pattern_number(
        &mut self,
        like: Option<PatternNumber>,
        negated: bool,
    ) -> Result<Option<PatternNumber>> {
        let number = match (self.peek(), like) {
            (&Token::Int(n), None | Some(PatternNumber::Int(_))) => {
                if !negated {
                    self.int_in_range(n)?;
                }
                PatternNumber::Int(if negated { n.wrapping_neg() } else { n })
            }
            (&Token::Float(n), None | Some(PatternNumber::Float(_))) => {
                PatternNumber::Float(if negated { -n } else { n })
            }
            _ => return Ok(None),
        };
        self.advance();
        Ok(Some(number))
    }

    /// Shared tail for (possibly qualified) constructor-shaped patterns,
    /// entered after the head segments are consumed. Three shapes:
    /// `Name(args)` → constructor, `Name { fields }` → record pattern,
    /// bare `Name` → unit-variant constructor. Used by both the
    /// capitalized head (`Circle(..)`, `Shape.Circle(..)`) and the
    /// module-qualified head (`shapes.Circle(..)`).
    fn parse_constructor_pattern_tail(
        &mut self,
        qualifier: Vec<Qualifier>,
        head: Qualifier,
        start: Span,
    ) -> Result<Pattern> {
        let mut pattern = self.parse_constructor_pattern_tail_open(qualifier, head, start)?;
        pattern.span = self.close(pattern.span);
        Ok(pattern)
    }

    /// `parse_constructor_pattern_tail`, with the pattern's span not yet
    /// closed.
    fn parse_constructor_pattern_tail_open(
        &mut self,
        qualifier: Vec<Qualifier>,
        head: Qualifier,
        start: Span,
    ) -> Result<Pattern> {
        let mk = |kind: PatternKind| Pattern::new(kind, start);
        let Qualifier {
            name,
            span: name_span,
        } = head;
        // The arguments or fields stand on the line of the name, as a
        // call's do.
        // Constructor pattern: Some(x), Ok(value), Rect(w, h)
        if self.at_on_line(&Token::LParen) {
            let open = self.advance().span;
            let pats = self.comma_list(
                "constructor pattern",
                open,
                ListEnd::Close(&Token::RParen),
                Self::parse_pattern,
            )?;
            if pats.is_empty() {
                self.empty_parens(
                    open,
                    name,
                    "write a pattern for each field in them, or `{name}` alone for a variant \
                     without fields",
                );
            }
            let refused = pats.is_empty();
            let mut pattern = mk(PatternKind::Constructor {
                qualifier,
                name,
                name_span,
                args: pats,
            });
            // (What it was meant to match is not known: the checker says
            // nothing of the number of its fields.)
            if refused {
                pattern.res = Some(crate::defs::Res::Error);
            }
            Ok(pattern)
        } else if self.at_on_line(&Token::LBrace) {
            // Record pattern: User { name, age, .. }
            let open = self.advance().span;
            let mut has_rest = false;
            // (A field written alone with `as` behind it, `P { x as y }`:
            // the field and the name behind the `as`.)
            let mut alone_then_as = None;
            let fields = self.comma_list(
                "record pattern",
                open,
                ListEnd::Close(&Token::RBrace),
                |p| {
                    p.nothing_after_rest(has_rest, "..", '}', "a record pattern")?;
                    if p.at(&Token::DotDot) {
                        let dots = p.advance().span;
                        has_rest = true;
                        // (`..rest`, `...`: the rest of a record is not
                        // bound.)
                        if !p.nl_before() && matches!(p.peek(), Token::Dot | Token::Ident(_)) {
                            let behind = p.span();
                            return Err(Diagnostic::error(
                                Code::UnsupportedSyntax,
                                Span { end: behind.end, ..dots },
                                "the rest of a record pattern is `..` alone, `P { x, .. }`: it binds no name",
                            ));
                        }
                        return Ok(None);
                    }
                    let field = p.parse_field_pattern()?;
                    alone_then_as = (field.2.is_none() && p.at(&Token::As))
                        .then(|| (intern::resolve(field.0), p.as_name_at(p.pos + 1)));
                    Ok(Some(field))
                },
            )
            .map_err(|err| match &alone_then_as {
                Some((field, name)) => err.with_help(format!(
                    "to bind the field `{field}` to the name `{name}`, write `{field}: {name}`"
                )),
                None => err,
            })?;
            let fields = fields.into_iter().flatten().collect();
            // A record type is reached through at most its module.
            if qualifier.len() > 1 {
                return Err(Diagnostic::error(
                    Code::UnsupportedSyntax,
                    qualifier[1].span,
                    format!(
                        "a record pattern has at most one qualifier, its module: write '{}.{} {{ ... }}'",
                        intern::resolve(qualifier[0].name),
                        intern::resolve(name)
                    ),
                ));
            }
            Ok(mk(PatternKind::Record {
                module: qualifier.first().copied(),
                name,
                name_span,
                fields,
                has_rest,
            }))
        } else if !self.nl_before()
            && self.is_plain_value(self.pos)
            && *self.peek() != Token::Ident(intern::intern("if"))
        {
            // `Some x ->`
            let d = Diagnostic::error(
                Code::UnsupportedSyntax,
                self.span(),
                "the fields of a variant stand in parentheses",
            );
            Err(match self.text_between(self.pos, self.pos + 1) {
                Some(field) => d.with_help(format!("write `{name}({field})`")),
                None => d,
            })
        } else {
            Ok(mk(PatternKind::Constructor {
                qualifier,
                name,
                name_span,
                args: Vec::new(),
            }))
        }
    }

    /// The rest of a list pattern after its `..` (at `dots`): nothing,
    /// which is `..` and binds no name (a wildcard at the `..`), or a
    /// name, `..rest`.
    fn parse_list_rest(&mut self, dots: Span) -> Result<Pattern> {
        match self.peek().clone() {
            Token::Comma | Token::RBracket => Ok(Pattern::new(PatternKind::Wildcard, dots)),
            Token::Ident(name) if name != intern::intern("_") && !is_constructor(name) => {
                let span = self.advance().span;
                Ok(Pattern::new(PatternKind::Ident(name), span))
            }
            _ => Err(Diagnostic::error(
                Code::ExpectedToken,
                self.span(),
                "a list pattern's rest is `..` or `..name`",
            )),
        }
    }

    /// A field of a record pattern: `name` or `name: pattern`.
    fn parse_field_pattern(&mut self) -> Result<(Symbol, Span, Option<Pattern>)> {
        let keyword = self.peek().keyword();
        let (field_name, field_span) = self.expect_field_name()?;
        let sub = if self.peek() == &Token::Colon {
            self.advance();
            Some(self.parse_pattern()?)
        } else if let Some(keyword) = keyword {
            let example = &keyword[..1];
            return Err(Self::keyword_field_alone(
                field_span,
                keyword,
                "a pattern",
                example,
            ));
        } else {
            None
        };
        Ok((field_name, field_span, sub))
    }

    fn parse_primary_pattern(&mut self) -> Result<Pattern> {
        let mut pattern = self.parse_primary_pattern_open()?;
        pattern.span = self.close(pattern.span);
        Ok(pattern)
    }

    /// `parse_primary_pattern`, with the pattern's span not yet closed.
    fn parse_primary_pattern_open(&mut self) -> Result<Pattern> {
        let start = self.span();
        let mk = |kind: PatternKind| Pattern::new(kind, start);
        match self.peek().clone() {
            Token::Ident(ref name) if *name == intern::intern("_") => {
                self.advance();
                Ok(mk(PatternKind::Wildcard))
            }
            Token::Ident(name) => {
                let name_span = self.advance().span;
                // A lowercase name not followed by `.` binds a variable.
                if !is_constructor(name) && !self.at_on_line(&Token::Dot) {
                    return Ok(mk(PatternKind::Ident(name)));
                }
                // A constructor or record head, with up to two segments
                // before it: the owning enum (`Shape.Circle(r)`), an
                // imported module or alias (`shapes.Circle(r)`,
                // `util.Pt { x }`, the unit variant `color.Red`), or both
                // (`shapes.Shape.Circle(r)`). Variants resolve by bare name,
                // so the qualifier is carried on the pattern node and
                // validated by the typechecker.
                let mut segments = vec![Qualifier {
                    name,
                    span: name_span,
                }];
                while self.at_on_line(&Token::Dot) {
                    self.advance();
                    let (segment, segment_span) = self.expect_ident()?;
                    if !is_constructor(segment) {
                        let written: Vec<String> =
                            segments.iter().map(|q| intern::resolve(q.name)).collect();
                        return Err(Diagnostic::error(
                            Code::ExpectedIdentifier,
                            segment_span,
                            format!(
                                "expected a type or variant name after '{}.' in pattern, found '{}'",
                                written.join("."),
                                intern::resolve(segment)
                            ),
                        ));
                    }
                    segments.push(Qualifier {
                        name: segment,
                        span: segment_span,
                    });
                }
                if segments.len() > 3 {
                    let written: Vec<String> =
                        segments.iter().map(|q| intern::resolve(q.name)).collect();
                    return Err(Diagnostic::error(
                        Code::UnsupportedSyntax,
                        segments[3].span,
                        format!(
                            "a pattern head has at most two qualifiers ('{}' has more); \
                             write 'module.Variant', 'Enum.Variant' or 'module.Enum.Variant'",
                            written.join(".")
                        ),
                    ));
                }
                let head = segments.pop().expect("one segment at least");
                self.parse_constructor_pattern_tail(segments, head, start)
            }
            Token::Int(_) | Token::Float(_) | Token::Minus => self.parse_number_pattern().map(mk),
            Token::Bool(b) => {
                self.advance();
                Ok(mk(PatternKind::Bool(b)))
            }
            Token::StringLit(s) => {
                self.advance();
                Ok(mk(PatternKind::StringLit(s)))
            }
            Token::LParen => {
                self.advance();
                if self.at(&Token::RParen) {
                    self.advance();
                    return Ok(mk(PatternKind::Tuple(Vec::new())));
                }
                let first = self.parse_pattern()?;
                if self.at(&Token::Comma) {
                    self.advance();
                    let mut pats = vec![first];
                    pats.extend(self.comma_list(
                        "tuple pattern",
                        start,
                        ListEnd::Close(&Token::RParen),
                        Self::parse_pattern,
                    )?);
                    Ok(mk(PatternKind::Tuple(pats)))
                } else {
                    self.close_bracket("parenthesized pattern", &Token::RParen, start)?;
                    // Single-element parenthesized pattern
                    Ok(first)
                }
            }
            Token::LBrace => Err(Diagnostic::error(
                Code::ExpectedPattern,
                self.span(),
                "expected pattern, found {",
            )
            .with_help(RECORD_PATTERN_HELP)),
            Token::LBracket => {
                self.advance(); // consume [
                let mut rest = None;
                // (A rest with `as` behind it, `[a, ..rest as r]`.)
                let mut rest_then_as = false;
                let patterns = self
                    .comma_list(
                        "list pattern",
                        start,
                        ListEnd::Close(&Token::RBracket),
                        |p| {
                            p.nothing_after_rest(rest.is_some(), "..", ']', "a list pattern")?;
                            if p.at(&Token::DotDot) {
                                let dots = p.advance().span;
                                rest = Some(Box::new(p.parse_list_rest(dots)?));
                                rest_then_as = p.at(&Token::As);
                                return Ok(None);
                            }
                            p.parse_pattern().map(Some)
                        },
                    )
                    .map_err(|err| match rest_then_as {
                        true => err.with_help("`..rest` already names the rest"),
                        false => err,
                    })?;
                let patterns = patterns.into_iter().flatten().collect();
                Ok(mk(PatternKind::List(patterns, rest)))
            }
            Token::HashBrace => {
                // Map pattern: #{ "key": pattern, ... }
                self.advance();
                let entries =
                    self.comma_list("map pattern", start, ListEnd::Close(&Token::RBrace), |p| {
                        let key_span = p.span();
                        let key = match p.peek().clone() {
                            Token::StringLit(s) => {
                                p.advance();
                                s
                            }
                            _ => {
                                return Err(Diagnostic::error(
                                    Code::ExpectedPattern,
                                    p.span(),
                                    "expected string key in map pattern",
                                ));
                            }
                        };
                        p.expect(&Token::Colon)?;
                        Ok((key, key_span, p.parse_pattern()?))
                    })?;
                let pattern = mk(PatternKind::Map(entries));
                // Map patterns are open (`#{ "a": 1 }` matches a map with
                // more keys), so one without keys tests nothing: it is `_`
                // written as "the empty map", which it does not test.
                if !self.cut_short && matches!(&pattern.kind, PatternKind::Map(e) if e.is_empty()) {
                    let span = self.close(start);
                    self.keep_or_count(
                        Diagnostic::error(
                            Code::EmptyMapPattern,
                            span,
                            "a map pattern without keys tests nothing: it matches every map",
                        )
                        .with_help(
                            "write `_`; an empty map is matched with a guard: \
                             `m when map.is_empty(m) ->`",
                        ),
                    );
                }
                Ok(pattern)
            }
            Token::Caret => {
                self.advance();
                match self.peek().clone() {
                    Token::Ident(name) if !self.nl_before() => {
                        let name_span = self.advance().span;
                        Ok(mk(PatternKind::Pin(name, name_span)))
                    }
                    _ => Err(Diagnostic::error(
                        Code::ExpectedIdentifier,
                        self.span(),
                        "expected identifier after ^ in pin pattern",
                    )),
                }
            }
            _ => Err(self.foreign_syntax(Foreign::Pattern).unwrap_or_else(|| {
                // (A match arm that ends in a bare `return`, then `|> f` on
                // the next line: the line is read as the next arm.)
                let d = Diagnostic::error(
                    Code::ExpectedPattern,
                    self.found_span(),
                    format!("expected pattern, found {}", self.found()),
                );
                match (self.peek().keyword(), self.next_on_line()) {
                    (Some(word), Some(Token::Eq | Token::Colon | Token::Comma | Token::RParen)) => {
                        d.with_help(format!(
                            "`{word}` is a keyword of silt and names no value: write `{word}_`"
                        ))
                    }
                    _ => self.with_line_start_help(d),
                }
            })),
        }
    }

    // ── Utility ──────────────────────────────────────────────────────
}

/// Whether braces whose contents start with `tokens` are a closure,
/// `{ params -> body }`, and not a block, a record literal or the body of
/// a `match`. `tokens` are the contents at the braces' own depth: of a
/// nested group only its opener. A parameter is a pattern with an
/// optional `: Type` annotation, so the scan accepts identifiers, `,`,
/// `|`, `:`, `.`, `type`, the openers of nested groups and `as` with a
/// lowercase name behind it (`{ (a, b) as pair -> ... }`), and answers
/// true at the first `->`. Anything else at that depth (a
/// literal, `when`, the closing `}`) means braces of another kind:
/// neither a block nor a record literal can put a `->` at its own depth
/// after only those tokens. `{ a: Int -> a }` is a closure; `{ a: Int }`,
/// `{ a: 1 }` and `{ 0 -> a }` are not. A function type in an annotation
/// (`{ f: Fn(Int) -> Int -> ... }`) answers true at its own arrow, which
/// is the right answer too. The formatter asks the same of the body of a
/// `match` it prints.
pub(crate) fn closure_head<'t>(tokens: impl IntoIterator<Item = &'t Token>) -> bool {
    let mut tokens = tokens.into_iter();
    while let Some(token) = tokens.next() {
        match token {
            Token::Arrow => return true,
            // (An ascription in a block, `{ f as Fn(Int) -> Int }`, has a
            // type behind its `as`, which is not a lowercase name.)
            Token::As => match tokens.next() {
                Some(Token::Ident(name)) if !is_constructor(*name) => {}
                _ => return false,
            },
            Token::Ident(_)
            | Token::Comma
            | Token::Bar
            | Token::Colon
            | Token::Dot
            | Token::Type
            | Token::LParen
            | Token::LBracket
            | Token::LBrace
            | Token::HashBrace => {}
            _ => return false,
        }
    }
    false
}

/// The number of a number pattern.
#[derive(Clone, Copy)]
enum PatternNumber {
    Int(i64),
    Float(f64),
}

/// Whether `token`, behind the `}` of closure-shaped braces at the end
/// of a `match` scrutinee, makes them a closure: it continues the
/// expression they belong to, or opens a further block (the match
/// body). Infix operators continue an expression across a line break;
/// `+`, `-` and the postfix forms on the same line only
/// (`crossed_newline`: a line break stands in front of `token`). The
/// formatter keeps the parentheses that stand between such braces and
/// such a token.
pub(crate) fn continues_after_braces(token: &Token, crossed_newline: bool) -> bool {
    // `{`: a further block, the match body or another closure.
    *token == Token::LBrace
        || token.continues_a_line()
        || !crossed_newline
            && matches!(
                token,
                Token::Plus | Token::Minus | Token::Question | Token::LParen | Token::LBracket
            )
}

/// A parameter `param` of a type or trait declaration (`what`) is a
/// lower-case name, written once (`seen` holds the ones before it);
/// `others` are the parameters of the header, for the help.
fn check_type_param(
    seen: &mut HashSet<Symbol>,
    param: Symbol,
    span: Span,
    others: impl Iterator<Item = Symbol>,
    what: &str,
) -> Result<()> {
    let text = intern::resolve(param);
    if !text.starts_with(char::is_lowercase) {
        return Err(Diagnostic::error(
            Code::NameCase,
            span,
            format!("{what} parameter '{text}' must be a lowercase type variable"),
        )
        .with_help(type_param_fix(&text, others)));
    }
    if text == "self" {
        return Err(Diagnostic::error(
            Code::InvalidDeclaration,
            span,
            format!("{what} parameter 'self' has the name of the value a method is called on"),
        )
        .with_help("name it otherwise, `a` say"));
    }
    if !seen.insert(param) {
        return Err(Diagnostic::error(
            Code::InvalidDeclaration,
            span,
            format!("duplicate type variable '{text}' in {what} declaration"),
        ));
    }
    Ok(())
}

/// The help of a type or trait parameter `text` that is no lower-case
/// name, which writes `t` for `T` or `_t`: a name the header's
/// `params` do not hold (`trait Two(t, T)` writes `t_`); for `_`, the
/// first free type variable.
fn type_param_fix(text: &str, params: impl Iterator<Item = Symbol>) -> String {
    let taken: HashSet<Symbol> = params.collect();
    let bare = text.trim_start_matches('_');
    let mut free = match bare.starts_with(char::is_alphabetic) {
        true => lower_name(bare),
        false => intern::resolve(fresh_type_var(&taken)).to_string(),
    };
    while taken.contains(&intern::intern(&free)) {
        free.push('_');
    }
    format!("write `{free}`")
}

/// The first of `a`..`z`, then `a1`.., that `taken` does not hold.
fn fresh_type_var(taken: &HashSet<Symbol>) -> Symbol {
    (crate::types::var_names('a'..='z'))
        .map(|name| intern::intern(&name))
        .find(|name| !taken.contains(name))
        .expect("a fresh name")
}

/// The first type variable `args` write a second time: an impl's target
/// writes each once (no `Pair(a, a)`).
fn written_twice(args: &[TypeExpr]) -> Option<Symbol> {
    let mut seen: HashSet<Symbol> = HashSet::new();
    let mut twice = None;
    for arg in args {
        arg.each_type_var(&mut |name, _, _| {
            if !seen.insert(name) {
                twice = twice.or(Some(name));
            }
        });
    }
    twice
}

pub(crate) fn is_constructor(name: Symbol) -> bool {
    intern::resolve(name).starts_with(|c: char| c.is_uppercase())
}

/// `name` as a record field's name is written, in snake case: `Date` ->
/// `date`, `URL` -> `url`, `DateTime` -> `date_time`, `HTTPCode` ->
/// `http_code`. A capital starts a word, but in a run of capitals only
/// the last one before a lower-case letter does (`HTTP` + `Code`), and
/// not before a lone `s`, which ends the run's word (`PDFs` -> `pdfs`).
fn snake_case(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::new();
    for (k, c) in chars.iter().enumerate() {
        let before = k.checked_sub(1).map(|k| chars[k]);
        let after = chars.get(k + 1);
        let lone_s = after == Some(&'s') && !chars.get(k + 2).is_some_and(|c| c.is_lowercase());
        let starts_word = c.is_uppercase()
            && before.is_some_and(|b| {
                b.is_lowercase()
                    || b.is_ascii_digit()
                    || (b.is_uppercase() && after.is_some_and(|a| a.is_lowercase()) && !lone_s)
            });
        if starts_word && !out.ends_with('_') {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// `name`, which starts with a capital, as a function or a field is
/// named: in snake case, with a `_` behind it where that is a keyword
/// (`Match` -> `match_`, `True` -> `true_`).
pub(crate) fn lower_name(name: &str) -> String {
    let lower = snake_case(name);
    let keyword = |words: &[&str]| words.contains(&lower.as_str());
    match keyword(crate::lexer::KEYWORDS) || keyword(crate::lexer::KEYWORD_LITERALS) {
        true => format!("{lower}_"),
        false => lower,
    }
}

/// The help that writes a capitalised record field as `field`, its
/// lower-case name, with its type `ty` as written where that is on one
/// line.
fn field_fix(field: &str, ty: Option<&str>) -> String {
    match ty {
        Some(ty) => format!("write `{field}: {ty}`"),
        None => format!("write `{field}`"),
    }
}

/// `name` with each of its `_`-separated parts capitalised and the `_`
/// left out: `my_shape` is `MyShape`.
fn camel_cased(name: &str) -> String {
    name.split('_').map(capitalized).collect()
}

/// `name` with its first character in upper case, for "did you mean"
/// suggestions.
fn capitalized(name: &str) -> String {
    // `_red` and `_Red` both suggest `Red`: a leading underscore does not
    // make a name start with an upper-case letter.
    let mut chars = name.trim_start_matches('_').chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Whether `pattern` matches every value of its type and binds no name:
/// `_`, `[..]`, and tuples and records made only of such patterns. (A
/// list pattern of elements tests the length; `#{}` is refused of its
/// own.)
fn tests_and_binds_nothing(pattern: &Pattern) -> bool {
    match &pattern.kind {
        PatternKind::Wildcard => true,
        PatternKind::Tuple(parts) => parts.iter().all(tests_and_binds_nothing),
        PatternKind::Record { fields, .. } => fields
            .iter()
            .all(|(_, _, part)| part.as_ref().is_some_and(tests_and_binds_nothing)),
        PatternKind::List(elements, Some(rest)) => {
            elements.is_empty() && matches!(rest.kind, PatternKind::Wildcard)
        }
        _ => false,
    }
}

/// A declared type name and its enum variant names must start with an
/// upper-case letter. Everywhere a type is written, a lower-case name is
/// a type variable, and in a pattern a lower-case name binds a variable,
/// so a lower-case type could never be named and a lower-case variant
/// could never be matched.
fn check_type_decl_names(name: Symbol, name_span: Span, body: &TypeBody) -> Result<()> {
    // A type name is refused only when it starts with a lower-case letter:
    // `_Meters` resolves as a named type wherever it is written. A variant
    // must start with an upper-case letter, because `_Red ->` in a pattern
    // binds a variable.
    let starts_lowercase = intern::resolve(name)
        .chars()
        .next()
        .is_some_and(char::is_lowercase);
    if starts_lowercase {
        let text = intern::resolve(name);
        return Err(Diagnostic::error(
            Code::NameCase,
            name_span,
            format!(
                "type name '{text}' must start with an uppercase letter, e.g. `type {}`: \
                 a lowercase name where a type is expected is a type variable, so this \
                 type could never be referred to",
                capitalized(&text)
            ),
        ));
    }
    if let TypeBody::Enum(variants) = body {
        for variant in variants {
            if !is_constructor(variant.name) {
                let text = intern::resolve(variant.name);
                return Err(Diagnostic::error(
                    Code::NameCase,
                    variant.name_span,
                    format!(
                        "enum variant '{text}' must start with an uppercase letter, e.g. `{}`: \
                         a lowercase name in a pattern binds a variable, so this variant \
                         could never be matched",
                        capitalized(&text)
                    ),
                ));
            }
        }
    }
    Ok(())
}

// ── Tests ────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intern;
    use crate::lexer::Lexer;

    #[test]
    fn a_capitalised_field_name_is_written_in_snake_case() {
        for (name, field) in [
            ("Date", "date"),
            ("URL", "url"),
            ("DateTime", "date_time"),
            ("HTTPCode", "http_code"),
            ("UserID", "user_id"),
            ("Base64Url", "base64_url"),
            ("My_Field", "my_field"),
            ("X", "x"),
            ("PDFs", "pdfs"),
            ("URLs", "urls"),
            ("IDs", "ids"),
            ("UserIDs", "user_ids"),
            ("PDFsByDate", "pdfs_by_date"),
            ("HTTPServer", "http_server"),
        ] {
            assert_eq!(snake_case(name), field, "{name}");
        }
    }

    fn parse(input: &str) -> Program {
        let tokens = Lexer::new(crate::source::FileId::default(), input)
            .tokenize()
            .checked()
            .unwrap();
        Parser::new(tokens, input).parse_program().unwrap()
    }

    // ── Test helpers ────────────────────────────────────────────────
    //
    // The parser test bodies repeatedly decode `prog.decls[0]` as a
    // `Decl::Fn`, drill into its `body: ExprKind::Block(stmts)`, and pull
    // the last `Stmt::Expr` to inspect the resulting `ExprKind`. That
    // five-line decode appeared ~28 times verbatim before, all
    // with the same panic messages. The helpers below collapse the
    // decode to a single call so test bodies focus on the assertion they
    // actually care about (e.g. "is the top-level expr a `?`").
    //
    // The helpers are panic-on-mismatch (test-only), and assume the
    // first decl is a `fn` whose body is a block — this is the shape
    // every site that used the inline decode required.

    /// Decode the last expression of the first declaration (which must
    /// be a `fn` with a block body) and return a reference to it.
    /// Panics if the AST shape doesn't match.
    fn last_expr_of_main(prog: &Program) -> &Expr {
        let f = match &prog.decls[0] {
            Decl::Fn(f) => f,
            other => panic!("expected fn decl, got {:?}", other),
        };
        let stmts = match &f.body.kind {
            ExprKind::Block(stmts) => stmts,
            other => panic!("expected block body, got {:?}", other),
        };
        match stmts.last().unwrap() {
            Stmt::Expr(e) => e,
            other => panic!("expected expression statement, got {:?}", other),
        }
    }

    /// Decode the last expression of the first fn decl, asserting it is
    /// a `Match`, and return its `(scrutinee?, arms)`.
    fn last_match_of_main(prog: &Program) -> (Option<&Expr>, &[MatchArm]) {
        let expr = last_expr_of_main(prog);
        match &expr.kind {
            ExprKind::Match { expr: scrut, arms } => (scrut.as_deref(), arms.as_slice()),
            other => panic!("expected match expression, got {:?}", other),
        }
    }

    /// Convenience: first arm of the last match in `main`.
    fn first_match_arm_of_main(prog: &Program) -> &MatchArm {
        let (_, arms) = last_match_of_main(prog);
        &arms[0]
    }

    // ── Helper contract pin ─────────────────────────────────────────
    //
    // Locks the helpers' contracts so future edits cannot silently
    // drift. Compares helper output to a hand-decoded reference on a
    // known-shape AST.
    #[test]
    fn helpers_match_hand_decoded_reference() {
        let prog = parse(
            r#"
            fn main() {
                match 1 {
                    1 -> "one"
                    _ -> "other"
                }
            }
        "#,
        );

        // Hand-decoded reference: walk decls[0] → fn body → last stmt → expr.
        let hand_expr = {
            let f = match &prog.decls[0] {
                Decl::Fn(f) => f,
                _ => panic!("expected fn"),
            };
            let stmts = match &f.body.kind {
                ExprKind::Block(s) => s,
                _ => panic!("expected block"),
            };
            match stmts.last().unwrap() {
                Stmt::Expr(e) => e,
                _ => panic!("expected expr stmt"),
            }
        };

        let helper_expr = last_expr_of_main(&prog);
        // Both references must point at the exact same node.
        assert!(std::ptr::eq(hand_expr, helper_expr));

        // last_match_of_main must agree with hand-decoded match.
        let hand_arms = match &hand_expr.kind {
            ExprKind::Match { arms, .. } => arms,
            _ => panic!("expected match"),
        };
        let (_scrut, helper_arms) = last_match_of_main(&prog);
        assert_eq!(hand_arms.len(), helper_arms.len());
        assert!(std::ptr::eq(&hand_arms[0], &helper_arms[0]));

        // first_match_arm_of_main must alias arms[0].
        let first = first_match_arm_of_main(&prog);
        assert!(std::ptr::eq(&hand_arms[0], first));
    }

    #[test]
    fn test_hello_world() {
        let prog = parse(
            r#"
            fn main() {
                println("hello, world")
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        assert!(matches!(prog.decls[0], Decl::Fn(_)));
    }

    #[test]
    fn test_fizzbuzz() {
        let prog = parse(
            r#"
fn fizzbuzz(n) {
  match (n % 3, n % 5) {
    (0, 0) -> "FizzBuzz"
    (0, _) -> "Fizz"
    (_, 0) -> "Buzz"
    _      -> "{n}"
  }
}

fn main() {
  1..101
  |> map { n -> fizzbuzz(n) }
  |> each { s -> println(s) }
}
        "#,
        );
        assert_eq!(prog.decls.len(), 2);
    }

    #[test]
    fn test_type_decl_record() {
        let prog = parse(
            r#"
            type User {
                name: String,
                age: Int,
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        if let Decl::Type(ref td) = prog.decls[0] {
            assert_eq!(td.name, intern::intern("User"));
            assert!(matches!(td.body, TypeBody::Record(_)));
        } else {
            panic!("expected type decl");
        }
    }

    #[test]
    fn test_type_decl_enum() {
        let prog = parse(
            r#"
            type Shape {
                Circle(Float),
                Rect(Float, Float),
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        if let Decl::Type(ref td) = prog.decls[0] {
            assert_eq!(td.name, intern::intern("Shape"));
            if let TypeBody::Enum(ref variants) = td.body {
                assert_eq!(variants.len(), 2);
            } else {
                panic!("expected enum");
            }
        }
    }

    #[test]
    fn test_pipe_and_trailing_closure() {
        let prog = parse(
            r#"
            fn main() {
                [1, 2, 3] |> map { x -> x * 2 }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
    }

    /// The brace shapes that the closure-parameter grammar must keep
    /// apart: a typed closure, the fields of a record with the same
    /// prefix (no type name: refused), a block holding a tuple, a
    /// destructuring closure, a closure whose annotation is a function
    /// type, and a parameterless closure.
    #[test]
    fn test_closure_param_brace_disambiguation() {
        let kind_of = |body: &str| -> String {
            let source = format!("fn main() {{\n  {body}\n}}");
            let tokens = Lexer::new(crate::source::FileId::default(), &source)
                .tokenize()
                .checked()
                .unwrap();
            let Ok(prog) = Parser::new(tokens, &source).parse_program() else {
                return "refused".to_string();
            };
            match &last_expr_of_main(&prog).kind {
                ExprKind::Lambda { params, .. } => format!(
                    "lambda/{}/{}",
                    params.len(),
                    params.iter().filter(|p| p.ty.is_some()).count()
                ),
                ExprKind::Block(_) => "block".to_string(),
                other => format!("{other:?}"),
            }
        };
        assert_eq!(kind_of("{ a: Int -> a }"), "lambda/1/1");
        assert_eq!(kind_of("{ a: 1 }"), "refused");
        assert_eq!(kind_of("{ a: Int }"), "refused");
        assert_eq!(kind_of("{ x -> x }"), "lambda/1/0");
        assert_eq!(kind_of("{ (a, b) }"), "block");
        assert_eq!(kind_of("{ (a, b): (Int, Int) -> a }"), "lambda/1/1");
        assert_eq!(kind_of("{ Point { x, y } -> x }"), "lambda/1/0");
        assert_eq!(kind_of("{ f: Fn(Int) -> Int, x -> f(x) }"), "lambda/2/1");
        assert_eq!(kind_of("{ -> 1 }"), "lambda/0/0");
        assert_eq!(kind_of("{ a: { v: Int -> v } }"), "refused");
    }

    #[test]
    fn test_record_create_and_update() {
        let prog = parse(
            r#"
            fn main() {
                let u = User { name: "Alice", age: 30 }
                let u2 = u.{ age: 31 }
                u2
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
    }

    #[test]
    fn test_when_stmt() {
        let prog = parse(
            r#"
            fn main() {
                when let Some(x) = find(42) else {
                    return None
                }
                x
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
    }

    #[test]
    fn test_trait_impl() {
        let prog = parse(
            r#"
            trait Display for Shape {
                fn display(self) -> String {
                    match self {
                        Circle(r) -> "circle"
                        Rect(w, h) -> "rect"
                    }
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        assert!(matches!(prog.decls[0], Decl::TraitImpl(_)));
    }

    #[test]
    fn test_import() {
        let prog = parse(
            r#"
            import io
            import math.{ add, Point }
            import math as m
        "#,
        );
        assert_eq!(prog.decls.len(), 3);
    }

    #[test]
    fn test_question_mark() {
        let prog = parse(
            r#"
            fn main() {
                let x = foo()?
                x
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
    }

    #[test]
    fn test_match_with_guard() {
        let prog = parse(
            r#"
            fn classify(n) {
                match n {
                    0 -> "zero"
                    x when x > 0 -> "positive"
                    _ -> "negative"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
    }

    #[test]
    fn test_string_interp() {
        let prog = parse(
            r#"
            fn main() {
                let name = "world"
                println("hello {name}")
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
    }

    #[test]
    fn test_where_clause() {
        let prog = parse(
            r#"
            fn show(x) where x: Display {
                x
            }
            fn main() { 0 }
        "#,
        );
        if let Decl::Fn(f) = &prog.decls[0] {
            assert_eq!(f.where_clauses.len(), 1);
            let wc = &f.where_clauses[0];
            assert_eq!(wc.type_param, intern::intern("x"));
            assert_eq!(wc.trait_name, intern::intern("Display"));
            assert!(wc.trait_args.is_empty());
        } else {
            panic!("expected fn decl");
        }
    }

    #[test]
    fn test_where_clause_multiple() {
        let prog = parse(
            r#"
            fn compare_show(a, b) where a: Display, b: Compare {
                a
            }
            fn main() { 0 }
        "#,
        );
        if let Decl::Fn(f) = &prog.decls[0] {
            assert_eq!(f.where_clauses.len(), 2);
        } else {
            panic!("expected fn decl");
        }
    }

    #[test]
    fn test_abstract_trait_method() {
        let prog = parse(
            r#"
            trait Display {
                fn display(self) -> String
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        if let Decl::Trait(ref td) = prog.decls[0] {
            assert_eq!(td.name, intern::intern("Display"));
            assert_eq!(td.methods.len(), 1);
            assert_eq!(td.methods[0].name, intern::intern("display"));
        } else {
            panic!("expected trait decl");
        }
    }

    #[test]
    fn test_fn_without_where_still_works() {
        // Regression test: functions without where should still parse
        let prog = parse(
            r#"
            fn add(a, b) { a + b }
            fn main() { add(1, 2) }
        "#,
        );
        assert_eq!(prog.decls.len(), 2);
    }

    #[test]
    fn test_match_with_trailing_closure_in_pipe() {
        // Trailing closures in pipe RHS should work inside match scrutinees.
        // The `{ x -> x > 5 }` is a trailing closure for `list.any`, while
        // `{ true -> ... }` is the match body.
        let prog = parse(
            r#"
            fn main() {
                let items = [1, 2, 3, 6]
                match items |> list.any { x -> x > 5 } {
                    true -> "has big"
                    _ -> "all small"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        // Verify the match has a scrutinee with a pipe expression
        let (scrutinee, arms) = last_match_of_main(&prog);
        let scrutinee = scrutinee.expect("expected match expression with scrutinee");
        assert!(
            matches!(scrutinee.kind, ExprKind::Pipe(_, _)),
            "expected Pipe scrutinee, got {:?}",
            scrutinee.kind
        );
        // Should have 2 arms
        assert_eq!(arms.len(), 2);
    }

    #[test]
    fn test_match_with_chained_pipes_and_trailing_closures() {
        // Multiple pipes with trailing closures in a match scrutinee
        let prog = parse(
            r#"
            fn main() {
                match items |> filter { x -> x > 0 } |> map { x -> x * 2 } {
                    [] -> "empty"
                    _ -> "non-empty"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
    }

    #[test]
    fn test_when_bool_stmt() {
        let prog = parse(
            r#"
            fn main() {
                when x > 0 else {
                    return "negative"
                }
                x
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
    }

    #[test]
    fn test_when_bool_mixed_with_pattern() {
        let prog = parse(
            r#"
            fn main() {
                when let Ok(value) = parse(input) else {
                    return Err("failed")
                }
                when value > 0 else {
                    return Err("must be positive")
                }
                value
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
    }

    // ── Error-recovery helpers ──────────────────────────────────────

    fn parse_err(input: &str) -> Diagnostic {
        let tokens = Lexer::new(crate::source::FileId::default(), input)
            .tokenize()
            .checked()
            .unwrap();
        Parser::new(tokens, input).parse_program().unwrap_err()
    }

    fn parse_recovering(input: &str) -> (Program, Vec<Diagnostic>) {
        let tokens = Lexer::new(crate::source::FileId::default(), input).tokenize();
        Parser::new(tokens, input).parse_program_recovering()
    }

    /// The names of the functions of `program`, a recovery stub as
    /// `name?`.
    fn fn_names(program: &Program) -> Vec<String> {
        program
            .decls
            .iter()
            .filter_map(|decl| match decl {
                Decl::Fn(f) if f.is_recovery_stub => Some(format!("{}?", f.name)),
                Decl::Fn(f) => Some(f.name.to_string()),
                _ => None,
            })
            .collect()
    }

    // ── 1. Error recovery ───────────────────────────────────────────

    #[test]
    fn test_recovery_reports_same_line_decl_and_keeps_both() {
        let (prog, errs) = parse_recovering("fn a() { 1 } fn b() { 2 }\n");
        assert_eq!(prog.decls.len(), 2, "both declarations are kept");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0].message.contains("expected a newline before 'fn'"),
            "{}",
            errs[0].message
        );
    }

    #[test]
    fn test_recovery_reports_every_top_level_name_bound_twice() {
        // Two items of `import m.{ ... }` lines are the resolver's to
        // judge (one definition imported twice is one binding); an item
        // and a function are not.
        let (prog, errs) =
            parse_recovering("import a.{ x }\nimport b.{ x }\nfn x() { 1 }\nfn y() { 2 }\n");
        assert_eq!(prog.decls.len(), 4, "every declaration is kept");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0]
                .message
                .contains("by the import and by the function here")
        );
        // The error points at the function's name on line 3; the label
        // points at the first binder, the item `x` of the first import.
        assert_eq!(errs[0].span.start, 33);
        assert_eq!(errs[0].labels[0].0.start, 11);
    }

    #[test]
    fn test_recovery_stub_does_not_bind_its_name() {
        // The stub stands in for the broken `f` the user is fixing; the
        // later real `f` is not a second binding.
        let (_, errs) = parse_recovering("fn f(\nfn f() { 1 }\n");
        assert!(
            errs.iter().all(|e| !e.message.contains("bound twice")),
            "{errs:?}"
        );
    }

    #[test]
    fn test_recovery_skips_bad_decl_and_continues() {
        let (prog, errs) = parse_recovering(
            r#"
            fn good1() { 1 }
            fn { broken }
            fn good2() { 2 }
        "#,
        );
        assert!(!errs.is_empty(), "expected at least one error");
        // Recovery should still produce at least the two valid decls
        assert!(
            prog.decls.len() >= 2,
            "expected at least 2 decls, got {}",
            prog.decls.len()
        );
    }

    #[test]
    fn test_recovery_collects_multiple_errors() {
        let (prog, errs) = parse_recovering(
            r#"
            fn { broken1 }
            fn { broken2 }
            fn ok() { 0 }
        "#,
        );
        assert!(
            errs.len() >= 2,
            "expected at least 2 errors, got {}",
            errs.len()
        );
        assert!(!prog.decls.is_empty());
    }

    #[test]
    fn test_recovery_skips_to_the_end_of_the_braces_of_the_failed_declaration() {
        // The `let` and the `type` inside `a` are no declarations.
        let (prog, errs) = parse_recovering(
            "fn a() {\n  let x = = 1\n  let y = 2\n  type\n  y\n}\n\nfn b() {\n  2\n}\n",
        );
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(fn_names(&prog), ["a?", "b"]);
        assert_eq!(prog.decls.len(), 2);
    }

    #[test]
    fn test_recovery_stops_at_a_declaration_at_the_margin_inside_open_braces() {
        // `a` is not closed: `b`, at the margin, is read all the same;
        // the indented `let` behind the error is not.
        let (prog, errs) = parse_recovering("fn a() {\n  f(1,\n  let y = 2\n\nfn b() {\n  2\n}\n");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(fn_names(&prog), ["a?", "b"]);
        assert_eq!(prog.decls.len(), 2);
    }

    #[test]
    fn test_an_impl_method_with_no_body_before_the_next_on_its_line_is_refused() {
        // The fuzz input of nightly run 46232087999: `a` was read as a
        // method with no body, which the formatter put on a line of its
        // own, where it no longer parsed.
        let (prog, errs) = parse_recovering(
            "type S {\n  A,\n}\n\ntrait T for S {\n  fn a(self)fn b(self) -> Int {\n    1\n  }\n}\n",
        );
        let messages: Vec<&str> = errs.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            messages,
            ["`a` has no body: a function needs a body in braces, `{ ... }`"]
        );
        let Decl::TraitImpl(ti) = &prog.decls[1] else {
            panic!("an impl");
        };
        // The method behind it is read on.
        let methods: Vec<(String, bool)> = ti
            .methods
            .iter()
            .map(|m| (m.name.to_string(), m.is_recovery_stub))
            .collect();
        assert_eq!(methods, [("a".to_string(), true), ("b".to_string(), false)]);
    }

    #[test]
    fn test_recovery_keeps_a_public_stub_public() {
        let (prog, errs) = parse_recovering("pub fn a(x: Int) -> Int {\n  x +\n}\n");
        assert_eq!(errs.len(), 1, "{errs:?}");
        let Decl::Fn(stub) = &prog.decls[0] else {
            panic!("a function");
        };
        assert!(stub.is_recovery_stub && stub.is_pub);
        assert_eq!(stub.params.len(), 1);
        assert!(stub.return_type.is_some());
        assert_eq!(stub.span.start, 0);
    }

    #[test]
    fn test_a_declaration_with_an_invalid_token_is_no_parse_error() {
        // The lexer's error for `@` is the only one of `a`; the parse
        // error of `b` is reported behind it.
        let (prog, errs) =
            parse_recovering("fn a() {\n  1 @ 2\n}\n\nfn b() {\n  let z = )\n}\n\nlet q = 1 $ 2\n");
        let messages: Vec<&str> = errs.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            messages,
            [
                "unexpected character: '@'",
                "expected expression, found )",
                "unexpected character: '$'"
            ]
        );
        assert_eq!(fn_names(&prog), ["a?", "b?"]);
    }

    #[test]
    fn test_a_name_outside_ascii_used_again_is_one_error_and_no_parse_error() {
        // The second use has no lex error of its own, and its
        // declaration is no parse error either.
        let (prog, errs) =
            parse_recovering("fn a() {\n  let café = 1\n  café\n}\n\nfn b() {\n  café(2)\n}\n");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(errs[0].notes, ["'café' is written in 2 more places"]);
        assert_eq!(fn_names(&prog), ["a?", "b?"]);
    }

    #[test]
    fn test_rejected_text_between_items_members_and_elements_is_of_none() {
        // In front of a declaration, behind a field of a type, a
        // variant of an enum, a method of a trait, an element of a
        // list: the lexer's errors are the only ones, and nothing is
        // skipped.
        let source = "@ fn a() { [1 $, 2] }\ntype P { x: Int @ }\ntype E { A @, B }\n\
                      trait T {\n  fn m(self) -> Int $\n  fn n(self) -> Int\n}\n~ import list\n";
        let lexed = Lexer::new(crate::source::FileId::default(), source).tokenize();
        let mut parser = Parser::new(lexed, source);
        let (prog, errs) = parser.parse_program_recovering();
        assert!(
            errs.iter()
                .all(|e| e.phase() == crate::diagnostic::Phase::Lex),
            "{errs:?}"
        );
        assert_eq!(errs.len(), 6);
        assert_eq!(prog.decls.len(), 5);
        assert!(!parser.skipped_a_declaration());
        assert!(prog.unknown.is_empty());
        let Decl::Trait(t) = &prog.decls[3] else {
            panic!("a trait");
        };
        assert_eq!(t.methods.len(), 2);
    }

    #[test]
    fn test_a_declaration_that_fails_leaves_its_names() {
        let names = |source: &str| {
            let (prog, errs) = parse_recovering(source);
            assert_eq!(errs.len(), 1, "{source}: {errs:?}");
            let mut names: Vec<String> = prog.unknown.iter().map(|n| n.to_string()).collect();
            names.sort();
            names.join(" ")
        };
        assert_eq!(names("type P {\n  x: Int,\n  y:\n}\n"), "P");
        assert_eq!(
            names("pub type E {\n  A,\n  B(,\n  C(Int),\n}\n"),
            "A B C E"
        );
        assert_eq!(names("trait T {\n  fn m(self) ->\n}\n"), "T");
        // A variant behind another without a comma; a declaration of
        // another language (the name behind its first word).
        assert_eq!(
            names("type Shape { Circle(Int) Rect(Int, Int) }\n"),
            "Circle Int Rect Shape"
        );
        assert_eq!(names("const X = 1\n"), "X");
        assert_eq!(names("enum C { A, B }\n"), "A B C");
        // A declaration that the rest of its line cuts short.
        assert_eq!(names("type C = A | B\n"), "C");
        assert_eq!(names("let x = 1 2\n"), "x");
        assert_eq!(names("trait T for Int {\n  fn m(self) ->\n}\n"), "");
        assert_eq!(names("import geo.{ mk, area, 5 }\n"), "area geo mk");
        // Rejected text in the place of an element is the element.
        let (prog, errs) = parse_recovering("fn f() { g(@) }\nfn h() { 1 }\n");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(fn_names(&prog), ["f?", "h"]);
        assert_eq!(names("let (a, b) = )\n"), "a b");
        assert_eq!(names("fn f( {\n}\n"), "");
    }

    #[test]
    fn test_a_method_that_fails_in_its_body_is_a_stub_of_its_impl() {
        let (prog, errs) = parse_recovering(
            "trait T for Int {\n  fn a(self) -> Int { self + }\n  fn b(self) -> Int { 2 }\n}\n\
             fn after() { 1 }\n",
        );
        assert_eq!(errs.len(), 1, "{errs:?}");
        let Decl::TraitImpl(ti) = &prog.decls[0] else {
            panic!("an impl");
        };
        let stubs: Vec<bool> = ti.methods.iter().map(|m| m.is_recovery_stub).collect();
        assert_eq!(stubs, [true, false]);
        assert_eq!(fn_names(&prog), ["after"]);
        // One that fails in its header takes the impl with it.
        let (prog, errs) =
            parse_recovering("trait T for Int {\n  fn a(self) -> { 1 }\n}\nfn after() { 1 }\n");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(prog.decls.len(), 1);
        // A body that is not closed ends at a declaration at the margin.
        let (prog, errs) =
            parse_recovering("trait T for Int {\n  fn a(self) -> Int { f(1,\n\nfn after() { 1 }\n");
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert_eq!(prog.decls.len(), 2);
        assert_eq!(fn_names(&prog), ["after"]);
    }

    #[test]
    fn test_a_text_that_is_cut_short_has_the_lexers_errors_only() {
        let (prog, errs) =
            parse_recovering("fn a() { 1 }\nfn b() { let z = ) }\nfn c() { \"abc }\n");
        let messages: Vec<&str> = errs.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(messages, ["unterminated string"]);
        assert_eq!(fn_names(&prog), ["a", "b?", "c?"]);
    }

    #[test]
    fn test_at_most_fifty_errors_and_a_count() {
        let source: String = (0..75).map(|i| format!("let v{i} = )\n")).collect();
        let (_, errs) = parse_recovering(&source);
        assert_eq!(errs.len(), MAX_SYNTAX_ERRORS + 1);
        let count = errs.last().unwrap();
        assert_eq!(count.code, Code::TooManyErrors);
        assert_eq!(
            count.message,
            "25 more syntax errors in this file are not shown"
        );
        // The lexer's errors count as well.
        let source = "@ ".repeat(51);
        let (_, errs) = parse_recovering(&source);
        assert_eq!(errs.len(), MAX_SYNTAX_ERRORS + 1);
        assert_eq!(
            errs.last().unwrap().message,
            "1 more syntax error in this file is not shown"
        );
        // The count stands on the last character of the last error
        // that is shown.
        let last = &errs[MAX_SYNTAX_ERRORS - 1];
        let count = errs.last().unwrap().span;
        assert_eq!((count.start + 1, count.end), (last.span.end, last.span.end));
        // And the first error is the one `parse_program` returns.
        let lexed = Lexer::new(crate::source::FileId::default(), &source).tokenize();
        let first = Parser::new(lexed, &source).parse_program().unwrap_err();
        assert_eq!(first, errs[0]);
    }

    // ── 2. Pattern parsing ──────────────────────────────────────────

    #[test]
    fn test_or_pattern() {
        let prog = parse(
            r#"
            fn classify(n) {
                match n {
                    1 | 2 | 3 -> "small"
                    _ -> "big"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let arm = first_match_arm_of_main(&prog);
        assert!(matches!(&arm.pattern.kind, PatternKind::Or(pats) if pats.len() == 3));
    }

    #[test]
    fn test_as_pattern_names_what_stands_in_front_of_it() {
        let prog = parse(
            r#"
            fn classify(n) {
                match n {
                    (1 | 2) as small -> small
                    _ -> 0
                }
            }
        "#,
        );
        let arm = first_match_arm_of_main(&prog);
        let PatternKind::As { pattern, name, .. } = &arm.pattern.kind else {
            panic!("expected an as-pattern, got {:?}", arm.pattern.kind);
        };
        assert_eq!(*name, intern::intern("small"));
        assert!(matches!(&pattern.kind, PatternKind::Or(pats) if pats.len() == 2));
    }

    #[test]
    fn test_as_behind_a_name_is_refused_and_read_on() {
        // Behind a name, `_` or another `as`, a name already binds the
        // whole value; the pattern is read on as written.
        for (text, help) in [
            ("x as a", "write `a`"),
            ("_ as a", "write `a`"),
            ("Some(_) as a as b", "write `Some(_) as a`"),
        ] {
            let source = format!("fn f(n) {{\n  match n {{\n    {text} -> a\n  }}\n}}\n");
            let (prog, errors) = parse_recovering(&source);
            assert_eq!(errors.len(), 1, "{text}: {errors:?}");
            assert!(
                errors[0]
                    .message
                    .starts_with("a name already binds the whole value")
            );
            assert_eq!(errors[0].help, vec![help.to_string()], "{text}");
            let arm = first_match_arm_of_main(&prog);
            assert!(
                matches!(&arm.pattern.kind, PatternKind::As { .. }),
                "{text}"
            );
        }
    }

    #[test]
    fn test_closure_head_takes_as_with_a_name_only() {
        let toks = |text: &str| -> Vec<Token> {
            let lexed = Lexer::new(crate::source::FileId::default(), text)
                .tokenize()
                .checked()
                .unwrap();
            lexed.tokens.into_iter().map(|t| t.kind).collect()
        };
        // `{ (a, b) as p -> ... }`: the parenthesis is the group's opener.
        assert!(closure_head(&toks("( as p ->")));
        // `{ g as Fn(Int) -> Int }`: an ascription in a block.
        assert!(!closure_head(&toks("g as Fn ( -> Int")));
        assert!(!closure_head(&toks("g as")));
    }

    #[test]
    fn test_range_pattern() {
        let prog = parse(
            r#"
            fn classify(n) {
                match n {
                    1..10 -> "small"
                    _ -> "other"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let arm = first_match_arm_of_main(&prog);
        assert!(matches!(&arm.pattern.kind, PatternKind::Range(1, 10)));
    }

    #[test]
    fn test_pin_pattern() {
        let prog = parse(
            r#"
            fn check(x, y) {
                match y {
                    ^x -> "equal"
                    _ -> "different"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let arm = first_match_arm_of_main(&prog);
        assert!(
            matches!(&arm.pattern.kind, PatternKind::Pin(name, _) if *name == intern::intern("x"))
        );
    }

    #[test]
    fn test_map_pattern() {
        let prog = parse(
            r#"
            fn get_name(m) {
                match m {
                    #{ "key": v } -> v
                    _ -> "none"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let arm = first_match_arm_of_main(&prog);
        if let PatternKind::Map(ref entries) = arm.pattern.kind {
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].0, "key");
            assert!(
                matches!(entries[0].2.kind, PatternKind::Ident(ref v) if *v == intern::intern("v"))
            );
        } else {
            panic!("expected map pattern");
        }
    }

    #[test]
    fn test_nested_constructor_pattern() {
        let prog = parse(
            r#"
            fn extract(x) {
                match x {
                    Some((a, b)) -> a
                    None -> 0
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let arm = first_match_arm_of_main(&prog);
        if let PatternKind::Constructor {
            ref name,
            args: ref inner,
            ..
        } = arm.pattern.kind
        {
            assert_eq!(*name, intern::intern("Some"));
            assert_eq!(inner.len(), 1);
            assert!(matches!(&inner[0].kind, PatternKind::Tuple(pats) if pats.len() == 2));
        } else {
            panic!("expected constructor pattern, got {:?}", arm.pattern);
        }
    }

    #[test]
    fn test_list_pattern_with_rest() {
        let prog = parse(
            r#"
            fn head_tail(xs) {
                match xs {
                    [h, ..t] -> h
                    [] -> 0
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let (_, arms) = last_match_of_main(&prog);
        if let PatternKind::List(ref pats, ref rest) = arms[0].pattern.kind {
            assert_eq!(pats.len(), 1);
            assert!(matches!(&pats[0].kind, PatternKind::Ident(n) if *n == intern::intern("h")));
            assert!(rest.is_some());
            assert!(
                matches!(&rest.as_deref().unwrap().kind, PatternKind::Ident(n) if *n == intern::intern("t"))
            );
        } else {
            panic!("expected list pattern");
        }
        // Second arm: empty list
        assert!(matches!(&arms[1].pattern.kind, PatternKind::List(pats, None) if pats.is_empty()));
    }

    #[test]
    fn test_record_shorthand_pattern() {
        let prog = parse(
            r#"
            fn greet(u) {
                match u {
                    User { name, age } -> name
                    _ -> "unknown"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let arm = first_match_arm_of_main(&prog);
        if let PatternKind::Record {
            ref name,
            ref fields,
            has_rest,
            ..
        } = arm.pattern.kind
        {
            assert_eq!(*name, intern::intern("User"));
            assert_eq!(fields.len(), 2);
            assert_eq!(fields[0].0, intern::intern("name"));
            assert!(fields[0].2.is_none()); // shorthand
            assert_eq!(fields[1].0, intern::intern("age"));
            assert!(fields[1].2.is_none());
            assert!(!has_rest);
        } else {
            panic!("expected record pattern");
        }
    }

    // ── 3. Expression parsing ───────────────────────────────────────

    #[test]
    fn test_empty_list() {
        let prog = parse(
            r#"
            fn main() {
                []
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let expr = last_expr_of_main(&prog);
        if let ExprKind::List(ref elems) = expr.kind {
            assert!(elems.is_empty());
        } else {
            panic!("expected empty list, got {:?}", expr.kind);
        }
    }

    #[test]
    fn test_map_literal() {
        let prog = parse(
            r#"
            fn main() {
                #{ "a": 1, "b": 2 }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let expr = last_expr_of_main(&prog);
        if let ExprKind::Map(ref entries) = expr.kind {
            assert_eq!(entries.len(), 2);
        } else {
            panic!("expected map literal, got {:?}", expr.kind);
        }
    }

    #[test]
    fn test_set_literal() {
        let prog = parse(
            r#"
            fn main() {
                #[1, 2, 3]
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let expr = last_expr_of_main(&prog);
        if let ExprKind::SetLit(ref elems) = expr.kind {
            assert_eq!(elems.len(), 3);
        } else {
            panic!("expected set literal, got {:?}", expr.kind);
        }
    }

    #[test]
    fn test_range_expression() {
        let prog = parse(
            r#"
            fn main() {
                1..10
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let expr = last_expr_of_main(&prog);
        assert!(matches!(&expr.kind, ExprKind::Range(_, _)));
    }

    #[test]
    fn test_nested_pipes() {
        let prog = parse(
            r#"
            fn main() {
                a |> f |> g
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let expr = last_expr_of_main(&prog);
        // Should be Pipe(Pipe(a, f), g) — left-associative
        if let ExprKind::Pipe(ref left, ref right) = expr.kind {
            assert!(matches!(&right.kind, ExprKind::Ident(n) if *n == intern::intern("g")));
            assert!(matches!(&left.kind, ExprKind::Pipe(_, _)));
        } else {
            panic!("expected pipe expression, got {:?}", expr.kind);
        }
    }

    #[test]
    fn test_question_mark_wraps_full_pipe() {
        // `x |> f(y)?` must parse as `(x |> f(y))?` — `?` applies to the
        // piped result, not to the inner call `f(y)`.
        let prog = parse(
            r#"
            fn main() {
                a |> f(b)?
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let expr = last_expr_of_main(&prog);
        // Top-level must be QuestionMark, not Pipe.
        let ExprKind::QuestionMark(inner) = &expr.kind else {
            panic!("expected `?` at top of expression, got {:?}", expr.kind);
        };
        // Inner must be a Pipe.
        assert!(
            matches!(&inner.kind, ExprKind::Pipe(_, _)),
            "expected Pipe inside `?`, got {:?}",
            inner.kind
        );
    }

    /// Parse `src` as the body of `main` and return its last expression.
    fn parse_main_expr(src: &str) -> Expr {
        let prog = parse(&format!("fn main() {{\n{src}\n}}\n"));
        last_expr_of_main(&prog).clone()
    }

    #[test]
    fn test_question_mark_is_tight_under_binary_operators() {
        // `?` binds like a call: under every binary operator it unwraps
        // just its own operand.
        for (src, want) in [
            ("a + b?", BinOp::Add),
            ("a * b?", BinOp::Mul),
            ("a == b?", BinOp::Eq),
            ("a && b?", BinOp::And),
            ("a < b?", BinOp::Lt),
        ] {
            let expr = parse_main_expr(src);
            let ExprKind::Binary(_, op, rhs) = &expr.kind else {
                panic!("{src}: expected Binary at top, got {:?}", expr.kind);
            };
            assert_eq!(*op, want, "{src}");
            assert!(
                matches!(&rhs.kind, ExprKind::QuestionMark(_)),
                "{src}: expected `?` on the right operand, got {:?}",
                rhs.kind
            );
        }
    }

    #[test]
    fn test_question_mark_on_both_operands() {
        // `int.parse(a)? + int.parse(b)?` adds two unwrapped values.
        let expr = parse_main_expr("int.parse(a)? + int.parse(b)?");
        let ExprKind::Binary(lhs, BinOp::Add, rhs) = &expr.kind else {
            panic!("expected Add at top, got {:?}", expr.kind);
        };
        assert!(matches!(&lhs.kind, ExprKind::QuestionMark(_)));
        assert!(matches!(&rhs.kind, ExprKind::QuestionMark(_)));
    }

    #[test]
    fn test_question_mark_is_tight_under_range_and_unary() {
        let expr = parse_main_expr("a..b?");
        let ExprKind::Range(_, end) = &expr.kind else {
            panic!("expected Range at top, got {:?}", expr.kind);
        };
        assert!(matches!(&end.kind, ExprKind::QuestionMark(_)));

        let expr = parse_main_expr("-x?");
        let ExprKind::Unary(UnaryOp::Neg, operand) = &expr.kind else {
            panic!("expected Neg at top, got {:?}", expr.kind);
        };
        assert!(matches!(&operand.kind, ExprKind::QuestionMark(_)));
    }

    #[test]
    fn test_question_mark_after_ascription_wraps_it() {
        // `as` takes a type, so a following `?` applies to the
        // ascription: `x as Int?` is `(x as Int)?`.
        let expr = parse_main_expr("x as Int?");
        let ExprKind::QuestionMark(inner) = &expr.kind else {
            panic!("expected `?` at top, got {:?}", expr.kind);
        };
        assert!(matches!(&inner.kind, ExprKind::Ascription(_, _)));
    }

    #[test]
    fn test_question_mark_ends_a_whole_pipeline() {
        // A trailing `?` on a pipeline applies to the whole pipeline.
        let expr = parse_main_expr("x |> f |> g?");
        let ExprKind::QuestionMark(inner) = &expr.kind else {
            panic!("expected `?` at top, got {:?}", expr.kind);
        };
        let ExprKind::Pipe(lhs, _) = &inner.kind else {
            panic!("expected Pipe inside `?`, got {:?}", inner.kind);
        };
        assert!(matches!(&lhs.kind, ExprKind::Pipe(_, _)));
    }

    #[test]
    fn test_question_mark_in_parenthesised_pipe_stage() {
        // Parentheses keep a `?` on the stage itself.
        let expr = parse_main_expr("a |> (f?)");
        let ExprKind::Pipe(_, rhs) = &expr.kind else {
            panic!("expected Pipe at top, got {:?}", expr.kind);
        };
        assert!(matches!(&rhs.kind, ExprKind::QuestionMark(_)));
    }

    #[test]
    fn test_question_mark_inside_a_stage_operand_is_tight() {
        // `?` inside a call argument of a stage is not a stage-ending `?`.
        let expr = parse_main_expr("a |> f(b?)");
        assert!(
            matches!(&expr.kind, ExprKind::Pipe(_, _)),
            "expected Pipe at top, got {:?}",
            expr.kind
        );
    }

    #[test]
    fn test_question_mark_still_binds_before_pipe_when_on_left() {
        // `f(a)? |> g` parses as `(f(a)?) |> g` — `?` binds to the
        // preceding call before the pipe takes its LHS.
        let prog = parse(
            r#"
            fn main() {
                f(a)? |> g
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let expr = last_expr_of_main(&prog);
        // Top-level must be Pipe, with LHS being QuestionMark.
        let ExprKind::Pipe(lhs, _rhs) = &expr.kind else {
            panic!("expected Pipe at top, got {:?}", expr.kind);
        };
        assert!(
            matches!(&lhs.kind, ExprKind::QuestionMark(_)),
            "expected QuestionMark on pipe LHS, got {:?}",
            lhs.kind
        );
    }

    #[test]
    fn test_return_with_value() {
        let prog = parse(
            r#"
            fn main() {
                return 42
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let expr = last_expr_of_main(&prog);
        if let ExprKind::Return(ref val) = expr.kind {
            assert!(val.is_some());
        } else {
            panic!("expected return");
        }
    }

    #[test]
    fn test_return_without_value() {
        let prog = parse(
            r#"
            fn main() {
                return
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let expr = last_expr_of_main(&prog);
        if let ExprKind::Return(ref val) = expr.kind {
            assert!(val.is_none());
        } else {
            panic!("expected return");
        }
    }

    // ── 4. Declaration parsing ──────────────────────────────────────

    #[test]
    fn test_pub_fn() {
        let prog = parse(
            r#"
            pub fn add(a, b) { a + b }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        if let Decl::Fn(ref f) = prog.decls[0] {
            assert!(f.is_pub);
            assert_eq!(f.name, intern::intern("add"));
        } else {
            panic!("expected fn decl");
        }
    }

    #[test]
    fn test_pub_type() {
        let prog = parse(
            r#"
            pub type Color {
                Red,
                Green,
                Blue,
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        if let Decl::Type(ref td) = prog.decls[0] {
            assert!(td.is_pub);
            assert_eq!(td.name, intern::intern("Color"));
        } else {
            panic!("expected type decl");
        }
    }

    #[test]
    fn test_let_decl() {
        let prog = parse(
            r#"
            let x = 42
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        if let Decl::Let {
            ref pattern,
            ref value,
            is_pub,
            ..
        } = prog.decls[0]
        {
            assert!(!is_pub);
            assert!(matches!(&pattern.kind, PatternKind::Ident(n) if *n == intern::intern("x")));
            assert!(matches!(&value.kind, ExprKind::Int(42)));
        } else {
            panic!("expected let decl");
        }
    }

    #[test]
    fn test_abstract_trait_with_multiple_methods() {
        let prog = parse(
            r#"
            trait Comparable {
                fn compare(self, other: Self) -> Int
                fn equal(self, other: Self) -> Bool
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        if let Decl::Trait(ref td) = prog.decls[0] {
            assert_eq!(td.name, intern::intern("Comparable"));
            assert_eq!(td.methods.len(), 2);
            assert_eq!(td.methods[0].name, intern::intern("compare"));
            assert_eq!(td.methods[1].name, intern::intern("equal"));
        } else {
            panic!("expected trait decl");
        }
    }

    #[test]
    fn test_multiple_imports() {
        let prog = parse(
            r#"
            import io
            import math.{ add, sub }
            import http as h
        "#,
        );
        assert_eq!(prog.decls.len(), 3);
        assert!(
            matches!(&prog.decls[0], Decl::Import(ImportTarget::Module(m), _) if *m == intern::intern("io"))
        );
        assert!(
            matches!(&prog.decls[1], Decl::Import(ImportTarget::Items(m, items), _) if *m == intern::intern("math") && items.len() == 2)
        );
        assert!(
            matches!(&prog.decls[2], Decl::Import(ImportTarget::Alias(m, a, _), _) if *m == intern::intern("http") && *a == intern::intern("h"))
        );
    }

    // ── 5. Error cases ──────────────────────────────────────────────

    #[test]
    fn test_error_missing_closing_brace() {
        let err = parse_err(
            r#"
            fn main() {
                42
        "#,
        );
        assert!(!err.message.is_empty());
    }

    #[test]
    fn test_error_missing_closing_paren() {
        let err = parse_err(
            r#"
            fn main(a, b {
                a
            }
        "#,
        );
        assert!(!err.message.is_empty());
    }

    #[test]
    fn test_error_invalid_token_in_expression() {
        let err = parse_err(
            r#"
            fn main() {
                ,,
            }
        "#,
        );
        assert!(!err.message.is_empty());
    }

    #[test]
    fn test_error_missing_arrow_in_match_arm() {
        let err = parse_err(
            r#"
            fn main() {
                match x {
                    1 "oops"
                }
            }
        "#,
        );
        assert!(!err.message.is_empty());
    }

    // ── 6. Edge cases ───────────────────────────────────────────────

    #[test]
    fn test_fn_with_where_clause_and_return_type() {
        let prog = parse(
            r#"
            fn show(x) -> String where x: Display {
                x
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        if let Decl::Fn(ref f) = prog.decls[0] {
            assert_eq!(f.name, intern::intern("show"));
            assert!(f.return_type.is_some());
            assert_eq!(f.where_clauses.len(), 1);
            let wc = &f.where_clauses[0];
            assert_eq!(wc.type_param, intern::intern("x"));
            assert_eq!(wc.trait_name, intern::intern("Display"));
            assert!(wc.trait_args.is_empty());
        } else {
            panic!("expected fn decl");
        }
    }

    #[test]
    fn test_lambda_with_typed_params() {
        let prog = parse(
            r#"
            fn main() {
                { x: Int, y: Int -> x + y }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let expr = last_expr_of_main(&prog);
        if let ExprKind::Lambda { ref params, .. } = expr.kind {
            assert_eq!(params.len(), 2);
            assert!(params[0].ty.is_some());
            assert!(params[1].ty.is_some());
        } else {
            panic!("expected lambda, got {:?}", expr.kind);
        }
    }

    #[test]
    fn test_deeply_nested_blocks() {
        let prog = parse(
            r#"
            fn main() {
                {
                    {
                        {
                            42
                        }
                    }
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
    }

    #[test]
    fn test_multiple_match_arms_with_guards() {
        let prog = parse(
            r#"
            fn classify(n) {
                match n {
                    x when x < 0 -> "negative"
                    0 -> "zero"
                    x when x < 10 -> "small"
                    x when x < 100 -> "medium"
                    _ -> "large"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let (_, arms) = last_match_of_main(&prog);
        assert_eq!(arms.len(), 5);
        assert!(arms[0].guard.is_some());
        assert!(arms[1].guard.is_none());
        assert!(arms[2].guard.is_some());
        assert!(arms[3].guard.is_some());
        assert!(arms[4].guard.is_none());
    }

    #[test]
    fn test_pub_let_decl() {
        let prog = parse(
            r#"
            pub let VERSION = "1.0"
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        if let Decl::Let { is_pub, .. } = prog.decls[0] {
            assert!(is_pub);
        } else {
            panic!("expected pub let decl");
        }
    }

    #[test]
    fn test_record_pattern_with_rest() {
        let prog = parse(
            r#"
            fn name_only(u) {
                match u {
                    User { name, .. } -> name
                    _ -> "unknown"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let arm = first_match_arm_of_main(&prog);
        if let PatternKind::Record {
            ref name,
            ref fields,
            has_rest,
            ..
        } = arm.pattern.kind
        {
            assert_eq!(*name, intern::intern("User"));
            assert_eq!(fields.len(), 1);
            assert!(has_rest);
        } else {
            panic!("expected record pattern with rest");
        }
    }

    #[test]
    fn test_error_bad_decl_keyword() {
        let err = parse_err(
            r#"
            123
        "#,
        );
        assert!(err.message.contains("expected declaration"));
    }

    #[test]
    fn test_negative_range_pattern() {
        let prog = parse(
            r#"
            fn classify(n) {
                match n {
                    -10..10 -> "small"
                    _ -> "big"
                }
            }
        "#,
        );
        assert_eq!(prog.decls.len(), 1);
        let arm = first_match_arm_of_main(&prog);
        assert!(matches!(&arm.pattern.kind, PatternKind::Range(-10, 10)));
    }

    // ── Headers: an expression that is followed by a block ──────────

    #[test]
    fn test_trailing_closure_inside_parentheses_in_a_scrutinee() {
        let prog = parse(
            r#"
            fn main() {
                match (list.filter(xs) { x -> x > 1 }) {
                    [] -> "none"
                    _ -> "some"
                }
            }
        "#,
        );
        let (scrutinee, arms) = last_match_of_main(&prog);
        let scrutinee = scrutinee.expect("expected match expression with scrutinee");
        assert!(
            matches!(scrutinee.kind, ExprKind::Call(_, _)),
            "expected Call scrutinee, got {:?}",
            scrutinee.kind
        );
        assert_eq!(arms.len(), 2);
    }

    #[test]
    fn test_match_body_directly_after_a_pipe_operand() {
        let prog = parse(
            r#"
            fn main() {
                match xs |> list.first {
                    Some(x) -> x
                    None -> 0
                }
            }
        "#,
        );
        let (scrutinee, arms) = last_match_of_main(&prog);
        let scrutinee = scrutinee.expect("expected match expression with scrutinee");
        assert!(
            matches!(scrutinee.kind, ExprKind::Pipe(_, _)),
            "expected Pipe scrutinee, got {:?}",
            scrutinee.kind
        );
        assert_eq!(arms.len(), 2);
    }

    #[test]
    fn test_header_context_does_not_outlive_a_parse_error() {
        // The first function fails inside a match scrutinee. The second
        // one must still be allowed its trailing closure.
        let (prog, errors) = parse_recovering(
            r#"
            fn broken() {
                match ) {
                    _ -> 1
                }
            }
            fn fine() {
                list.map(xs) { x -> x + 1 }
            }
        "#,
        );
        assert!(!errors.is_empty());
        let fine = prog
            .decls
            .iter()
            .find_map(|d| match d {
                Decl::Fn(f) if f.name == intern::intern("fine") && !f.is_recovery_stub => Some(f),
                _ => None,
            })
            .expect("`fine` must parse");
        assert!(
            matches!(&fine.body.kind, ExprKind::Block(stmts) if stmts.len() == 1),
            "expected one statement (a call with a trailing closure), got {:?}",
            fine.body.kind
        );
    }

    /// The diagnostics of `input` with their codes and helps.
    fn diagnosed(input: &str) -> Vec<(Code, String, Vec<String>)> {
        let (_, errors) = parse_recovering(input);
        errors
            .into_iter()
            .map(|d| (d.code, d.message, d.help))
            .collect()
    }

    #[test]
    fn the_naming_rules_have_codes_of_their_own() {
        for (input, code) in [
            ("fn Walk() { 1 }", Code::NameCase),
            ("type T { Size: Int }", Code::NameCase),
            ("type T { size: Int, Area: Int }", Code::NameCase),
            ("type point { x: Int }", Code::NameCase),
            ("type Box(A) { v: A }", Code::NameCase),
            ("trait Conv(T) { fn conv(self) -> T }", Code::NameCase),
            ("fn main() { let x as y = 1 }", Code::AsBehindName),
            ("import math as Float", Code::NameCase),
            ("trait shape { fn area(self) -> Int }", Code::NameCase),
            ("trait shape for Int { }", Code::NameCase),
            (
                "fn main() { let (_, [..]) as t = (1, [2]) }",
                Code::AsBehindName,
            ),
            ("fn f(m) { match m { #{} -> 1 } }", Code::EmptyMapPattern),
        ] {
            let codes: Vec<Code> = diagnosed(input).into_iter().map(|(c, ..)| c).collect();
            assert_eq!(codes, vec![code], "{input}");
        }
    }

    #[test]
    fn as_behind_a_pattern_that_tests_or_binds_is_kept() {
        for pattern in [
            "(a, _) as t",
            "[_, _] as t",
            "[_, ..] as t",
            "[] as t",
            "[..rest] as t",
            "P { x } as t",
            "P { x: 1, .. } as t",
            "(Some(_), _) as t",
            "#{ \"k\": _ } as t",
        ] {
            let input = format!("fn f(v) {{\n  match v {{\n    {pattern} -> t\n  }}\n}}\n");
            assert_eq!(diagnosed(&input), vec![], "{pattern}");
        }
    }

    #[test]
    fn a_capital_alias_is_lowered_to_a_name_that_parses() {
        for (input, help) in [
            ("import list as L", "write `import list as l`"),
            ("import list as List", "write `import list`"),
            ("import math as Float", "write `import math as float_`"),
            ("import list as Match", "write `import list as match_`"),
            ("import list as MyList", "write `import list as my_list`"),
        ] {
            let helps: Vec<String> = diagnosed(input).into_iter().flat_map(|(.., h)| h).collect();
            assert_eq!(helps, vec![help.to_string()], "{input}");
        }
    }

    #[test]
    fn a_capital_name_is_lowered_to_a_name_that_is_no_keyword() {
        for (input, help) in [
            ("fn Match() { 1 }", "write `match_`"),
            ("fn True() { 1 }", "write `true_`"),
            ("fn FooBar() { 1 }", "write `foo_bar`"),
            ("type T { Return: Int }", "write `return_: Int`"),
            ("type T { a: Int, Fn: Int }", "write `fn_: Int`"),
        ] {
            let helps: Vec<String> = diagnosed(input).into_iter().flat_map(|(.., h)| h).collect();
            assert_eq!(helps, vec![help.to_string()], "{input}");
        }
    }

    #[test]
    fn a_function_inside_another_is_told_a_lower_case_closure_name() {
        let helps: Vec<String> = diagnosed("fn main() {\n  fn Inner() -> Int { 1 }\n}")
            .into_iter()
            .flat_map(|(.., h)| h)
            .collect();
        assert!(
            helps
                .iter()
                .any(|h| h.ends_with("`let inner = { -> ... }`")),
            "{helps:?}"
        );
    }

    #[test]
    fn a_variant_with_empty_braces_is_told_to_stand_bare_and_the_type_goes_on() {
        let found = diagnosed("type S {\n  Dot {},\n  Sq { side },\n}");
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(
            found[0].2,
            vec!["a variant without fields is written bare: write `Dot`".to_string()]
        );
        assert!(found[1].1.contains("variant 'Sq'"), "{found:?}");
    }

    #[test]
    fn a_bracket_is_closed_in_one_place_that_names_its_opener() {
        // `close_bracket` and `comma_list` say where the bracket that is
        // not closed starts; a bare `expect` of a closer does not.
        let source = include_str!("parser.rs");
        for closer in ["RParen", "RBrace", "RBracket"] {
            let bare = format!("expect(&Token::{closer})");
            assert!(!source.contains(&bare), "{bare}");
        }
    }
}
