//! Diagnostics: the one shape every phase reports problems in, and the
//! three ways of showing one.
//!
//! A [`Diagnostic`] is a value: a [`Code`], a severity, the [`Span`] it is
//! about, a one-line message, and optional labels (other places that
//! matter), notes, help and quick fixes. Nothing in it is rendered text.
//! The renderers read the same value: [`render_human`] for a terminal,
//! [`render_json`] for `silt check --format json`, and `to_lsp` for an
//! editor. A position becomes a line and a column only there, through a
//! [`SourceView`].

use std::fmt::Write as _;

use crate::source::FileId;
use crate::source::{SourceMap, SourceName, Span};

// ── Severity, phase, code ───────────────────────────────────────────

/// Whether a [`Diagnostic`] is an error, which stops a program from
/// running, or a warning, which does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Severity {
    Error,
    Warning,
}

/// The part of silt that finds a problem. It is the word in the header
/// of a rendered diagnostic, `error[type]: ...`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Phase {
    Lex,
    Parse,
    /// What names mean: imports, scopes, visibility.
    Resolve,
    Type,
    Compile,
    Package,
    Runtime,
    /// `silt fmt`, when it refuses its own result.
    Format,
}

impl Phase {
    pub fn word(self) -> &'static str {
        match self {
            Phase::Lex => "lex",
            Phase::Parse => "parse",
            // The resolver's errors were the checker's before it existed;
            // the header keeps their word.
            Phase::Resolve => "type",
            Phase::Type => "type",
            Phase::Compile => "compile",
            Phase::Package => "package",
            Phase::Runtime => "runtime",
            Phase::Format => "fmt",
        }
    }
}

macro_rules! codes {
    ($( $(#[$doc:meta])* $name:ident = $id:literal, $phase:ident; )*) => {
        /// What a diagnostic is about. Each code has a stable id
        /// (`E0301`), whose hundreds name its phase: 0 lex, 1 parse,
        /// 2 resolve, 3 type, 4 compile, 5 entry point, 6 package, 7 runtime,
        /// 8 format. The letter says its severity: `E` an error, `W` a
        /// warning.
        #[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
        pub enum Code {
            $( $(#[$doc])* $name, )*
        }

        impl Code {
            /// Every code, in id order (for the tests: the error-code page,
            /// the soundness manifest).
            #[cfg(any(test, feature = "test-hooks"))]
            pub const ALL: &'static [Code] = &[$(Code::$name),*];

            /// The stable id, `E` or `W` and four digits.
            pub fn id(self) -> &'static str {
                match self { $(Code::$name => $id,)* }
            }

            /// Whether a diagnostic of this code is an error or a
            /// warning: a code is always one of them.
            pub fn severity(self) -> Severity {
                match self.id().starts_with('W') {
                    true => Severity::Warning,
                    false => Severity::Error,
                }
            }

            pub fn phase(self) -> Phase {
                match self { $(Code::$name => Phase::$phase,)* }
            }
        }
    };
}

codes! {
    // ── lex ──
    UnexpectedChar = "E0001", Lex;
    UnterminatedString = "E0002", Lex;
    UnterminatedComment = "E0003", Lex;
    InvalidEscape = "E0004", Lex;
    InvalidNumber = "E0005", Lex;
    // ── parse ──
    /// A token other than the one the grammar needs here.
    ExpectedToken = "E0101", Parse;
    ExpectedIdentifier = "E0102", Parse;
    ExpectedDeclaration = "E0103", Parse;
    ExpectedExpression = "E0104", Parse;
    ExpectedPattern = "E0105", Parse;
    ExpectedType = "E0106", Parse;
    /// A list, block or call that is not closed where it ends.
    UnclosedDelimiter = "E0107", Parse;
    /// Two declarations, or two statements, on one line.
    MissingNewline = "E0108", Parse;
    /// Syntax of another language, or of an older silt, that silt does
    /// not have.
    UnsupportedSyntax = "E0109", Parse;
    /// A name bound twice at the top level of a file.
    DuplicateTopLevel = "E0110", Parse;
    NestingTooDeep = "E0112", Parse;
    /// A declaration whose parts are not allowed together (a supertrait
    /// on an impl, an annotated `type` parameter, ...).
    InvalidDeclaration = "E0113", Parse;
    /// The count of the lex and parse errors of a file that are not
    /// shown (see `parser::MAX_SYNTAX_ERRORS`), at the first of them.
    TooManyErrors = "E0114", Parse;
    /// A name whose first letter breaks the naming rule: a function, a
    /// record field, a type parameter or a module alias that starts with
    /// a capital, a type, a variant or a trait that starts with a
    /// lower-case letter.
    NameCase = "E0115", Parse;
    /// `as` behind a name, `_`, another `as` or a pattern that tests
    /// and binds nothing (`(_, _)`, `[..]`): a name already binds the
    /// whole value.
    AsBehindName = "E0116", Parse;
    /// A map pattern without keys, `#{}`: it tests nothing and matches
    /// every map.
    EmptyMapPattern = "E0117", Parse;
    // ── resolve ──
    /// A name that resolves to nothing where it is used.
    UnresolvedName = "E0201", Resolve;
    /// A bare variant name that variants of several enums share.
    AmbiguousVariant = "E0202", Resolve;
    /// A member a module does not have: `m.nope`, `import m.{ nope }`,
    /// `m.Nope` as a type, trait or variant.
    NotExported = "E0203", Resolve;
    /// A name of another module that is not `pub` there.
    PrivateItem = "E0204", Resolve;
    /// A name in a closure that is both the closure, which its `let`
    /// binds to the name, and what the name meant before that `let`.
    AmbiguousName = "E0205", Resolve;
    // ── type ──
    TypeMismatch = "E0301", Type;
    UndefinedVariable = "E0302", Type;
    UndefinedConstructor = "E0303", Type;
    UndefinedType = "E0304", Type;
    /// A field or method that the type at hand does not have: `p.b` on a
    /// record without `b`, a field a record literal, update or pattern
    /// gives that its type does not declare.
    UnknownField = "E0305", Type;
    MissingField = "E0307", Type;
    UnknownMethod = "E0308", Type;
    /// A method called in a way it cannot be: through its trait, one
    /// that takes no value of the type, or one of `Display` and `Equal`.
    InvalidMethodCall = "E0309", Type;
    /// A method several traits provide.
    AmbiguousMethod = "E0310", Type;
    NoSuchVariant = "E0311", Type;
    /// A type name in an annotation that names no type.
    UnknownType = "E0312", Type;
    UnknownTrait = "E0313", Type;
    /// A type has no impl of a trait it is required to have.
    MissingTraitImpl = "E0314", Type;
    /// A call needs a trait bound the enclosing function does not
    /// declare.
    MissingConstraint = "E0316", Type;
    /// The wrong number of arguments, fields, bindings or type arguments.
    ArityMismatch = "E0317", Type;
    InfiniteType = "E0318", Type;
    /// A type that cannot be determined.
    AmbiguousType = "E0319", Type;
    NonExhaustive = "E0320", Type;
    /// A pattern that cannot stand where it is (a refutable `let`, an
    /// or-pattern whose alternatives bind different names, ...).
    InvalidPatternUse = "E0322", Type;
    DuplicateBinding = "E0323", Type;
    /// `?` where it cannot propagate.
    InvalidQuestion = "E0324", Type;
    /// A `when` else body that does not end, or a function declared to
    /// return `Never` that can return.
    InvalidControlFlow = "E0325", Type;
    /// An operation the operand types do not support.
    UnsupportedOperation = "E0326", Type;
    /// A use of a builtin module that is not imported.
    ModuleNotImported = "E0328", Type;
    /// A trait declaration that breaks a trait rule.
    InvalidTraitDeclaration = "E0330", Type;
    /// An impl that breaks a trait rule: a missing or undeclared method,
    /// a hand-written impl of a derived trait, ...
    InvalidTraitImpl = "E0331", Type;
    /// An impl written in a module that declares neither its trait
    /// nor its type.
    ImplElsewhere = "E0332", Type;
    DuplicateDeclaration = "E0333", Type;
    /// A record, enum or alias declaration that is not well-formed.
    InvalidTypeDeclaration = "E0334", Type;
    /// A type annotation or bound that is not well-formed.
    InvalidTypeAnnotation = "E0335", Type;
    /// A name that hides another one where both are needed.
    Shadowing = "E0336", Type;
    /// A field named twice in a record type, literal, pattern or update,
    /// or a key written twice as the same constant in a map literal or
    /// pattern.
    DuplicateRecordField = "E0338", Type;
    /// A top-level `let` whose initialiser can reach the `let` itself.
    InitCycle = "E0339", Type;
    /// A statement whose value nothing uses.
    UnusedValue = "E0340", Type;
    /// A type given to a decoder that has no decoder for it (a field of
    /// a type no decoder exists for, an enum, a generic type, ...).
    Undecodable = "E0342", Type;
    /// A type constructor where a type is needed, or a type where a type
    /// constructor is needed.
    KindMismatch = "E0343", Type;
    /// What only an opaque type's own module may do with its values
    /// (build, take apart, update, read), done in another module.
    OpaqueType = "E0344", Type;
    /// A function, or a group of functions that call each other, whose
    /// calls take a frame for every round without descending on a
    /// parameter (see `docs/language/loops-and-pipes.md`).
    RecursionShape = "E0345", Type;
    /// A loop of tail calls that gives `()`, one of whose endings does
    /// not say it ends (a call that gives `()`, a block that ends in a
    /// `let`).
    UnsaidEnding = "E0346", Type;
    // ── compile ──
    /// An import of a module that is not there.
    ModuleNotFound = "E0401", Compile;
    ImportCycle = "E0402", Compile;
    /// Something the bytecode cannot express: too many constants, locals,
    /// arguments, a jump too far.
    CompileLimit = "E0405", Compile;
    /// A defect in silt: the compiler lost track of its own state.
    CompilerBug = "E0409", Compile;
    /// A module file named like a builtin module: `import` of the name
    /// always means the builtin one.
    ModuleNamedLikeBuiltin = "E0410", Compile;
    /// A host module an embedder declared that a builtin module, a
    /// dependency or a module file of the same name hides or is hidden by.
    HostModuleCollision = "E0411", Compile;
    /// A host function whose signature is not one `fn` header, or a host
    /// type that is not one record or enum declaration.
    HostSignature = "E0412", Compile;
    // ── entry point ──
    MissingMain = "E0501", Compile;
    MainSignature = "E0502", Compile;
    /// A test function that cannot be called with no arguments.
    TestSignature = "E0503", Compile;
    // ── package ──
    ManifestInvalid = "E0601", Package;
    /// A path dependency whose directory is not there.
    DependencyNotFound = "E0602", Package;
    /// A dependency whose directory holds no `silt.toml`.
    DependencyNotPackage = "E0603", Package;
    /// One repository required at two commits, or at one commit by URLs
    /// written in different ways.
    DuplicatePackage = "E0604", Package;
    /// A dependency key equal to a module of the same package.
    DependencyKeyCollision = "E0605", Package;
    /// A git dependency that cannot be resolved or fetched.
    GitDependency = "E0606", Package;
    LockfileInvalid = "E0607", Package;
    /// A `silt.lock` entry that is not what the manifest resolves to,
    /// where the lockfile may not be rewritten.
    LockfileStale = "E0608", Package;
    /// A symbolic link in a dependency's sources.
    SymlinkInDependency = "E0609", Package;
    /// A package file that cannot be read or written.
    PackageIo = "E0610", Package;
    /// A git dependency's checkout whose checksum is not the one
    /// `silt.lock` pins.
    LockfileChecksum = "E0611", Package;
    /// A package that depends on itself, or names one package by two
    /// dependency keys.
    DependencyTwice = "E0612", Package;
    /// A dependency that a package fetched over git names outside its
    /// own checkout: a path that leaves it, or a repository on this
    /// machine.
    DependencyOutsideCheckout = "E0613", Package;
    // ── runtime ──
    RuntimeError = "E0701", Runtime;
    /// `main` returned `Err(..)`.
    MainReturnedErr = "E0702", Runtime;
    /// A failure that nothing read: a stream stage failed and nobody read
    /// its output, or the handler of an `http.serve` that a test started
    /// called `process.exit`.
    UnreadFailure = "E0703", Runtime;
    /// An instruction met a value of a kind it cannot work on: the
    /// typechecker let through a program it should have rejected.
    TypeConfusion = "E0704", Runtime;
    // ── format ──
    /// `silt fmt` could not follow the tokens of a file that parses, or
    /// its result failed its own check: a defect of the formatter. The
    /// text is left as it is.
    FormatRefused = "E0801", Format;
    // ── warnings ──
    /// A local named like a module, an alias or a name an import binds,
    /// which it hides.
    HiddenImport = "W0201", Resolve;
    /// An import that nothing in its file uses.
    UnusedImport = "W0202", Resolve;
    /// A `let` or pattern name that nothing uses.
    UnusedName = "W0203", Resolve;
    /// A private top-level function that nothing in its module reaches.
    UnusedFunction = "W0204", Resolve;
    /// An interpolation whose code is a string literal alone
    /// (`"{" || c == "}"`): two one-brace strings on a line read as one
    /// string with an interpolation between them.
    InterpolatedText = "W0205", Resolve;
    /// A `deep fn` whose calls the recursion check would accept without
    /// it.
    NeedlessDeep = "W0301", Type;
    /// A `let`-bound `_name` in scope at a tail call that ends its block:
    /// the tail call lets it go before the call runs.
    LetGoAtTailCall = "W0302", Type;
    /// An arm of a `match`, or an alternative of an arm's or-pattern,
    /// that never matches: the arms before it take every value it would.
    UnreachableArm = "W0303", Type;
    /// A condition or guard that is the literal `true` or `false`: a
    /// condition `true` of a `match` without a scrutinee is `_` written
    /// another way, a guard `when true` tests nothing, and an arm whose
    /// condition or guard is `false` never runs.
    ConstantCondition = "W0304", Type;
}

// ── The diagnostic ──────────────────────────────────────────────────

/// A quick fix: a titled set of text edits, each replacing the text of a
/// span (an empty span inserts).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Fix {
    pub title: String,
    pub edits: Vec<(Span, String)>,
}

/// An error or a warning that silt found in a program: what an analysis
/// lists and what `Session::compile` refuses a program for. An embedder
/// reads it by its methods (its message, severity, place, notes and
/// help) and prints it as `silt check` does with `Session::render`; its
/// code and its quick fixes are the crate's own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Diagnostic {
    pub(crate) code: Code,
    pub(crate) severity: Severity,
    /// Where the problem is. Every diagnostic has one.
    pub(crate) span: Span,
    /// One line: what is wrong.
    pub(crate) message: String,
    /// Other places that matter, each with what it is: "first bound here".
    /// The labels of a runtime error are its call stack, innermost frame
    /// first, each labelled with the function's name.
    pub(crate) labels: Vec<(Span, String)>,
    /// Of a runtime error: whether each label of its call stack is a
    /// tail call of another function, which took no frame. A label past
    /// its end took one.
    pub(crate) tail_calls: Box<[bool]>,
    pub(crate) notes: Vec<String>,
    pub(crate) help: Vec<String>,
    /// The notes and help lines that name a place: the line has `{at}`
    /// where the place of the span is shown, as a frame of a call stack
    /// is (`file:line:col`). The place is known only where the
    /// diagnostic is shown, to the [`SourceView`].
    pub(crate) places: Box<[(Line, Span)]>,
    pub(crate) fixes: Vec<Fix>,
}

impl Diagnostic {
    /// What is wrong, in one line: `type mismatch: expected Int, got
    /// String`.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Whether it is an error or a warning.
    pub fn severity(&self) -> Severity {
        self.severity
    }

    /// Where the problem is: every diagnostic has a place.
    pub fn span(&self) -> Span {
        self.span
    }

    /// The notes under the message, one line each.
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// What to do about it, one line each, a place in a line written as
    /// `sources` names it (`main.silt:3:5`).
    pub fn help(&self, sources: &SourceMap) -> Vec<String> {
        self.help_lines(sources)
    }

    /// The diagnostic's code (for the tests).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn code(&self) -> Code {
        self.code
    }

    /// The other places that matter, each with what it is (for the tests).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn labels(&self) -> &[(Span, String)] {
        &self.labels
    }

    /// The quick fixes (for the tests).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn fixes(&self) -> &[Fix] {
        &self.fixes
    }

    /// The help lines as written, a place as `{at}` (for the tests).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn help_as_written(&self) -> &[String] {
        &self.help
    }

    pub(crate) fn new(
        code: Code,
        severity: Severity,
        span: Span,
        message: impl Into<String>,
    ) -> Self {
        let message = message.into();
        debug_assert!(
            !message.contains('\n'),
            "a diagnostic message is one line: {message:?}"
        );
        debug_assert_eq!(
            severity,
            code.severity(),
            "{} is always of one severity",
            code.id()
        );
        Diagnostic {
            code,
            severity,
            span,
            message,
            labels: Vec::new(),
            tail_calls: Box::default(),
            notes: Vec::new(),
            help: Vec::new(),
            places: Box::default(),
            fixes: Vec::new(),
        }
    }

    pub(crate) fn error(code: Code, span: Span, message: impl Into<String>) -> Self {
        Diagnostic::new(code, Severity::Error, span, message)
    }

    pub(crate) fn warning(code: Code, span: Span, message: impl Into<String>) -> Self {
        Diagnostic::new(code, Severity::Warning, span, message)
    }

    pub(crate) fn with_label(mut self, span: Span, label: impl Into<String>) -> Self {
        self.labels.push((span, label.into()));
        self
    }

    pub(crate) fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    pub(crate) fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help.push(help.into());
        self
    }

    /// The help lines as `view` shows them: each that names a place
    /// ([`Diagnostic::places`]) with the place in it.
    pub(crate) fn help_lines(&self, view: &dyn SourceView) -> Vec<String> {
        let at = self.places.iter().filter_map(|(line, span)| match line {
            Line::Help(index) => Some((*index, *span)),
            Line::Note(_) => None,
        });
        placed(&self.help, at, view)
    }

    /// The notes as `view` shows them: each that names a place
    /// ([`Diagnostic::places`]) with the place in it.
    pub(crate) fn note_lines(&self, view: &dyn SourceView) -> Vec<String> {
        let at = self.places.iter().filter_map(|(line, span)| match line {
            Line::Note(index) => Some((*index, *span)),
            Line::Help(_) => None,
        });
        placed(&self.notes, at, view)
    }

    pub(crate) fn with_fix(mut self, title: impl Into<String>, edits: Vec<(Span, String)>) -> Self {
        self.fixes.push(Fix {
            title: title.into(),
            edits,
        });
        self
    }

    pub fn is_error(&self) -> bool {
        self.severity == Severity::Error
    }

    pub fn is_warning(&self) -> bool {
        self.severity == Severity::Warning
    }

    pub(crate) fn phase(&self) -> Phase {
        self.code.phase()
    }
}

/// A line of a diagnostic that names a place ([`Diagnostic::places`]):
/// the note or the help line at the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Line {
    Note(usize),
    Help(usize),
}

/// `lines` as `view` shows them: the line at each index of `at` with
/// the place of its span where it has `{at}`, as a frame of a call
/// stack is shown (`file:line:col`).
fn placed(
    lines: &[String],
    at: impl Iterator<Item = (usize, Span)>,
    view: &dyn SourceView,
) -> Vec<String> {
    let mut lines = lines.to_vec();
    for (index, span) in at {
        if let Some(line) = lines.get_mut(index) {
            // The first `{at}` is the line's own; one after it is in a
            // text the line quotes (a failure's message), and stays.
            *line = line.replacen("{at}", &view.frame(span), 1);
        }
    }
    lines
}

// ── Where a span is shown ───────────────────────────────────────────

/// A position as it is shown: 1-based lines and columns counted in
/// characters, and the text of the start's line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Position {
    pub line: usize,
    pub col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub line_text: String,
}

/// A span as it is shown: the name of its file, and where in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub file: String,
    /// `None` when the place has a name but no position that can be
    /// shown in the text at hand.
    pub position: Option<Position>,
    /// How a terminal names the file instead of `file`, when it does.
    pub shown: Option<ShownPlace>,
}

/// A file as a terminal names it in other words than by `Located::file`:
/// by `path`, then `(what)` after the line and column
/// (src/lib.silt:4:3 (dependency `fm`, branch `main` at 0f1a42a)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownPlace {
    pub path: String,
    /// What the file is, in words that are shown as they are.
    pub what: String,
    /// The help for an error found there (not at run time), if there is
    /// one: the way out of an error in a fetched dependency's code.
    pub help: Option<String>,
}

impl Located {
    /// The place as one string, `file:line:col` or `file`; for a file
    /// named in other words ([`ShownPlace`]), its path and `(what)`
    /// after them.
    pub(crate) fn place(&self) -> String {
        let file = self.shown.as_ref().map_or(&self.file, |s| &s.path);
        let mut place = match &self.position {
            Some(p) => format!("{file}:{}:{}", p.line, p.col),
            None => file.clone(),
        };
        if let Some(shown) = &self.shown {
            place.push_str(&format!(" ({})", shown.what));
        }
        place
    }
}

/// How the spans of a front door's diagnostics are shown: which name each
/// file has, and how a byte offset becomes a line and a column.
pub trait SourceView {
    /// Where `span` is shown; `None` for a span in no file
    /// ([`Span::BUILTIN`]).
    fn locate(&self, span: Span) -> Option<Located>;

    /// The location of a call-stack frame at `span`, as one string.
    fn frame(&self, span: Span) -> String {
        match self.locate(span) {
            Some(located) => located.place(),
            None => "<unknown location>".to_string(),
        }
    }
}

/// The name a file of a source map has when nobody renames it.
pub(crate) fn source_name_for_display(name: &SourceName) -> Option<String> {
    match name {
        SourceName::Path(p) | SourceName::Overlay(p) | SourceName::Manifest(p) => {
            Some(p.display().to_string())
        }
        SourceName::Repl(n) => Some(format!("<repl:{n}>")),
        SourceName::Host(name) => Some(format!("<host:{name}>")),
        SourceName::Builtin => None,
    }
}

impl SourceMap {
    /// The position of `span` in its file, if this map has the file. A
    /// position past the last line break (where a parse error at the end
    /// of the file points) is moved back onto the last line, just after
    /// its last character, so it has text to show. Lines are shown
    /// without a `\r` before their line break. The text of a manifest is
    /// shown by the display rule (`git::escape_for_display`): it can be a
    /// dependency's; and the user and password of a URL in it are shown
    /// as `*`s, as many as their characters (a git dependency's
    /// `https://user:token@host`; the file keeps them).
    pub fn position(&self, span: Span) -> Option<Position> {
        let file = self.get(span.file)?;
        // (From the file's line table: a file of many lines is not read
        // again for each diagnostic.)
        let line_count = file.text_lines();
        let line_of = |line: usize| {
            file.line_text(line as u32)
                .unwrap_or("")
                .trim_end_matches('\r')
        };
        let last_line_end = |line: usize| line_of(line).chars().count() + 1;
        let clamp = |(line, col): (u32, u32)| {
            let (line, col) = (line as usize, col as usize);
            if line_count > 0 && line > line_count {
                (line_count, last_line_end(line_count))
            } else {
                (line, col)
            }
        };
        let (line, col) = clamp(file.line_col(span.start));
        let (end_line, end_col) = clamp(file.line_col(span.end.max(span.start)));
        let mut line_text = line_of(line).to_string();
        if matches!(file.path, SourceName::Manifest(_)) {
            // Masked as a part of the whole text: a line can be one of a
            // multi-line string.
            let hidden = file.hiding_userinfo().line_text(line as u32);
            line_text = crate::git::escape_for_display(hidden.unwrap_or("").trim_end_matches('\r'));
        }
        Some(Position {
            line,
            col,
            end_line,
            end_col,
            line_text,
        })
    }
}

impl SourceView for SourceMap {
    fn locate(&self, span: Span) -> Option<Located> {
        let name = &self.get(span.file)?.path;
        let file = source_name_for_display(name)?;
        Some(Located {
            file,
            position: self.position(span),
            shown: crate::package_graph::shown_place(name),
        })
    }
}

/// The files of `sources` named by their path from the directory `dir`
/// (`src/model.silt`), with `/` on every system as the code names
/// them; a file outside it by its whole path. A path can be canonical
/// (on Windows in the `\\?\\` form) where `dir` is not, or the other way
/// round: both are compared canonical when the plain comparison fails.
/// How the REPL names the files from its working directory, the
/// editor's hover a project's from the project's directory, and a
/// program's run-time errors (where no front door names them) the files
/// from its entry file's directory.
pub(crate) struct FilesFrom<S, D> {
    pub(crate) sources: S,
    pub(crate) dir: Option<D>,
}

impl<S: std::ops::Deref<Target = SourceMap>, D: AsRef<std::path::Path>> FilesFrom<S, D> {
    /// `path` from `dir`, when it is in it.
    fn relative(&self, path: &std::path::Path) -> Option<String> {
        let dir = self.dir.as_ref()?.as_ref();
        let canonical = |path| std::fs::canonicalize(path).ok();
        let relative = match path.strip_prefix(dir) {
            Ok(relative) => relative.to_path_buf(),
            Err(_) => canonical(path)?
                .strip_prefix(canonical(dir)?)
                .ok()?
                .to_path_buf(),
        };
        let parts: Vec<String> = (relative.components())
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        Some(parts.join("/"))
    }
}

impl<S: std::ops::Deref<Target = SourceMap>, D: AsRef<std::path::Path>> SourceView
    for FilesFrom<S, D>
{
    fn locate(&self, span: Span) -> Option<Located> {
        let name = &self.sources.get(span.file)?.path;
        let file = match name {
            SourceName::Path(p) | SourceName::Overlay(p) | SourceName::Manifest(p) => {
                self.relative(p).unwrap_or_else(|| p.display().to_string())
            }
            other => source_name_for_display(other)?,
        };
        Some(Located {
            file,
            position: self.sources.position(span),
            shown: crate::package_graph::shown_place(name),
        })
    }
}

// ── Color ───────────────────────────────────────────────────────────

/// Check whether stderr should receive ANSI color escapes.
///
/// Precedence (highest first):
/// 1. `NO_COLOR` set to any non-empty value → never color (per <https://no-color.org/>).
///    This is the kill-switch and wins over every other signal, including
///    `FORCE_COLOR` and a real tty.
/// 2. `FORCE_COLOR` set to `0` → never color; to any other non-empty
///    value → always color, even when stderr is redirected.
/// 3. `TERM=dumb` (a terminal that shows no escapes) → no color.
/// 4. Otherwise: isatty(stderr).
pub(crate) fn use_color() -> bool {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    color_from(
        var("NO_COLOR").is_some(),
        var("FORCE_COLOR")
            .as_deref()
            .and_then(std::ffi::OsStr::to_str),
        var("TERM").as_deref().and_then(std::ffi::OsStr::to_str),
        || std::io::IsTerminal::is_terminal(&std::io::stderr()),
    )
}

/// [`use_color`] of a `NO_COLOR` that is set or not, the non-empty values
/// of `FORCE_COLOR` and `TERM` (`None`: unset or empty), and whether
/// stderr is a terminal.
fn color_from(
    no_color: bool,
    force_color: Option<&str>,
    term: Option<&str>,
    terminal: impl FnOnce() -> bool,
) -> bool {
    if no_color {
        return false;
    }
    match force_color {
        Some("0") => false,
        Some(_) => true,
        None => term != Some("dumb") && terminal(),
    }
}

pub(crate) struct Colors {
    pub(crate) red: &'static str,
    pub(crate) yellow: &'static str,
    pub(crate) cyan: &'static str,
    pub(crate) bold: &'static str,
    pub(crate) reset: &'static str,
}

pub(crate) const COLORS_ON: Colors = Colors {
    red: "\x1b[31m",
    yellow: "\x1b[33m",
    cyan: "\x1b[36m",
    bold: "\x1b[1m",
    reset: "\x1b[0m",
};

pub(crate) const COLORS_OFF: Colors = Colors {
    red: "",
    yellow: "",
    cyan: "",
    bold: "",
    reset: "",
};

/// The color palette for stderr in the current environment (see
/// [`use_color`]).
pub(crate) fn active_colors() -> &'static Colors {
    if use_color() { &COLORS_ON } else { &COLORS_OFF }
}

/// An I/O error in silt's own words, by its kind ("no such file",
/// "permission denied", ...): the same on every platform, where the
/// operating system's text differs and ends in "(os error N)". An error
/// of another kind keeps its text, without that suffix.
pub(crate) fn io_error_text(err: &std::io::Error) -> String {
    use std::io::ErrorKind;
    let text = match err.kind() {
        ErrorKind::NotFound => "no such file",
        ErrorKind::PermissionDenied => "permission denied",
        ErrorKind::AlreadyExists => "it already exists",
        ErrorKind::IsADirectory => "it is a directory",
        ErrorKind::NotADirectory => "a part of the path is not a directory",
        ErrorKind::InvalidData => "it is not valid UTF-8 text",
        ErrorKind::UnexpectedEof => "it ended unexpectedly",
        ErrorKind::Interrupted => "it was interrupted",
        ErrorKind::BrokenPipe => "the pipe was closed",
        ErrorKind::OutOfMemory => "out of memory",
        _ => {
            let text = err.to_string();
            return match text.rfind(" (os error ") {
                Some(at) if text.ends_with(')') => text[..at].to_string(),
                _ => text,
            };
        }
    };
    text.to_string()
}

// ── Human rendering ─────────────────────────────────────────────────

/// Where a diagnostic stands in the one order every printer of them
/// shows (every command, the REPL, the playground): its file, by the
/// file's path made canonical and compared name by name (`a/b.silt`
/// before `a-b.silt`, on every system; a file with no path, a REPL entry
/// or stdin, after those with one, by its name, REPL entries by their
/// number); then its line, the errors
/// of a line before its warnings (`let x = true / 1`: the operator's
/// error, then "'x' is never used"); then its place. See [`PrintOrder`].
pub(crate) type PrintKey = (u8, std::path::PathBuf, Option<u32>, bool, u32);

/// The keys of [`PrintKey`] for the diagnostics of one source map: each
/// file's path is made canonical once.
pub(crate) struct PrintOrder<'a> {
    sources: &'a SourceMap,
    paths: std::collections::HashMap<FileId, (u8, std::path::PathBuf)>,
}

impl<'a> PrintOrder<'a> {
    pub(crate) fn new(sources: &'a SourceMap) -> Self {
        PrintOrder {
            sources,
            paths: Default::default(),
        }
    }

    /// The key of `d`, a diagnostic in a file of the map.
    pub(crate) fn key(&mut self, d: &Diagnostic) -> PrintKey {
        let file = self.sources.get(d.span.file);
        let (rank, path) = (self.paths.entry(d.span.file))
            .or_insert_with(|| match file.map(|f| &f.path) {
                Some(SourceName::Path(p) | SourceName::Overlay(p) | SourceName::Manifest(p)) => {
                    (0, crate::source::canonical_path_lenient(p))
                }
                // (Entry 10 after entry 9: the number, written with
                // zeros before it.)
                Some(SourceName::Repl(n)) => (1, format!("<repl:{n:020}>").into()),
                Some(other) => (1, source_name_for_display(other).unwrap_or_default().into()),
                None => (2, std::path::PathBuf::new()),
            })
            .clone();
        let line = file.map(|f| f.line_col(d.span.start).0);
        (rank, path, line, !d.is_error(), d.span.start)
    }
}

/// Sort `diagnostics`, of files of `sources`, into the order every
/// printer of them shows (see [`PrintKey`]). A stable sort: one place
/// keeps its order of finding.
pub(crate) fn in_print_order(sources: &SourceMap, diagnostics: &mut [Diagnostic]) {
    let mut order = PrintOrder::new(sources);
    diagnostics.sort_by_cached_key(|d| order.key(d));
}

/// `d` as a terminal shows it, colored when stderr takes color:
///
/// ```text
/// error[type]: type mismatch: expected Int, got String
///  --> main.silt:3:13
///   |
/// 3 |     let x = "a" + 1
///   |             ^^^ type mismatch: expected Int, got String
///   = help: ...
/// ```
///
/// Labels follow the snippet as snippets of their own, introduced by
/// `:::`, except for a runtime error, whose labels are its call stack.
pub fn render_human(view: &dyn SourceView, d: &Diagnostic) -> String {
    render_human_in(view, d, active_colors())
}

/// [`render_human`] in the colours `c`: the command's by its rule
/// (`active_colors`), none (`COLORS_OFF`) for an embedder, whose text does
/// not depend on where the process's stderr goes.
pub(crate) fn render_human_in(view: &dyn SourceView, d: &Diagnostic, c: &Colors) -> String {
    let (word, color) = match d.severity {
        Severity::Error => ("error", c.red),
        Severity::Warning => ("warning", c.yellow),
    };
    let mut out = format!(
        "{bold}{color}{word}[{phase}]{reset}{bold}: {msg}{reset}",
        bold = c.bold,
        reset = c.reset,
        phase = d.phase().word(),
        msg = visible_text(&d.message),
    );
    let located = view.locate(d.span);
    if let Some(located) = &located {
        write_snippet(
            &mut out,
            c,
            "-->",
            located,
            '^',
            caret_label(&visible_text(&d.message)),
            color,
        );
    }
    let runtime = d.phase() == Phase::Runtime;
    if !runtime {
        for (span, label) in &d.labels {
            if let Some(located) = view.locate(*span) {
                write_snippet(
                    &mut out,
                    c,
                    ":::",
                    &located,
                    '-',
                    &visible_text(label),
                    c.cyan,
                );
            }
        }
    }
    for note in &d.note_lines(view) {
        write_body(&mut out, c, "= note:", &visible_text(note));
    }
    for help in &d.help_lines(view) {
        write_body(&mut out, c, "= help:", &visible_text(help));
    }
    // An error found in the code of a fetched dependency, not at run
    // time (where this package's own call can be the cause): the way out
    // is in a silt.toml or upstream. (Not so where silt.lock or the cache is
    // at fault, at whatever line of a silt.toml.)
    let place_help = located
        .as_ref()
        .and_then(|l| l.shown.as_ref())
        .and_then(|s| s.help.as_ref());
    if let Some(help) = place_help
        && d.is_error()
        && !runtime
        && !matches!(d.code, Code::LockfileStale | Code::LockfileChecksum)
    {
        write_body(&mut out, c, "= help:", &visible_text(help));
    }
    if runtime {
        let frames: Vec<crate::vm::error::Call> = d
            .labels
            .iter()
            .enumerate()
            .map(|(at, (span, name))| crate::vm::error::Call {
                name: name.clone(),
                span: *span,
                tail: d.tail_calls.get(at).copied().unwrap_or(false),
            })
            .collect();
        let lines = crate::vm::error::render_call_stack(&frames, |_, span| view.frame(*span));
        if !lines.is_empty() {
            out.push_str("\n\ncall stack:");
            for line in lines {
                out.push('\n');
                out.push_str(&line);
            }
        }
    }
    out
}

/// The widest message, in display columns (a wide character, as in CJK,
/// takes two), that is said again under the caret: a wider one (a panic's
/// message can be a long text) is in the headline only.
const CARET_LABEL_MAX: usize = 120;

/// What stands after the caret of a diagnostic whose message is
/// `message`: the message itself when it is one short line, else
/// `here`, as the headline above says it already.
fn caret_label(message: &str) -> &str {
    let chars: Vec<char> = message.chars().collect();
    match message.contains('\n') || mark_width(chars.iter()) > CARET_LABEL_MAX {
        true => "here",
        false => message,
    }
}

/// ` --> file:line:col`, then the line with marks under the span and
/// `text` after them.
fn write_snippet(
    out: &mut String,
    c: &Colors,
    arrow: &str,
    located: &Located,
    mark: char,
    text: &str,
    mark_color: &str,
) {
    let place = crate::source::shown_path(located.place());
    let _ = write!(out, "\n {}{arrow}{} {place}", c.cyan, c.reset);
    let Some(p) = &located.position else {
        return;
    };
    let full_col = p.col.saturating_sub(1);
    let mut excerpt = excerpt_around(&p.line_text, full_col);
    excerpt.text = visible_line(&excerpt.text);
    let (shown, col) = (&excerpt.text, excerpt.col);
    let width = line_num_width(p.line);
    let _ = write!(out, "\n {}{:>width$} |{}", c.cyan, "", c.reset);
    let _ = write!(out, "\n {}{:>width$} |{} {shown}", c.cyan, p.line, c.reset);
    let spacing = caret_spacing(shown, col);
    // The marks cover the span on its first line: to its end, or to the
    // end of the line when it goes on. They stop where the excerpt cuts
    // the line: never under the `…`, never past the text shown.
    let shown_chars: Vec<char> = shown.chars().collect();
    let visible = shown_chars.len() - usize::from(excerpt.cut_after);
    let span_end = if p.end_line == p.line {
        col + p.end_col.saturating_sub(p.col)
    } else {
        visible
    };
    let cut = excerpt.cut_after && span_end > visible;
    let covered = shown_chars
        .get(col..span_end.min(visible).max(col))
        .unwrap_or_default();
    let marks = mark_width(covered.iter()).max(1);
    // On a line the excerpt cut, the line of marks never runs past the
    // text shown: when the span goes on past the cut, or the text after
    // the marks would not fit, the text goes on the next line, under the
    // start of the marks.
    let text_below = cut
        || ((excerpt.cut_before || excerpt.cut_after) && {
            let start = mark_width(shown_chars[..col.min(shown_chars.len())].iter());
            let text_chars: Vec<char> = text.chars().collect();
            start + marks + 1 + mark_width(text_chars.iter()) > mark_width(shown_chars.iter())
        });
    let marks = mark.to_string().repeat(marks);
    let gutter = format!("\n {}{:>width$} |{} {spacing}", c.cyan, "", c.reset);
    if text_below {
        let _ = write!(out, "{gutter}{mark_color}{}{marks}{}", c.bold, c.reset);
        let _ = write!(out, "{gutter}{mark_color}{}{text}{}", c.bold, c.reset);
    } else {
        let _ = write!(
            out,
            "{gutter}{mark_color}{}{marks} {text}{}",
            c.bold, c.reset
        );
    }
}

/// `= note: ...` / `= help: ...` below the snippet. A text of several
/// lines continues under the first line's text.
fn write_body(out: &mut String, c: &Colors, prefix: &str, text: &str) {
    for (i, line) in text.lines().enumerate() {
        if i == 0 {
            let _ = write!(out, "\n  {}{prefix}{} {line}", c.cyan, c.reset);
        } else {
            let _ = write!(out, "\n  {:width$} {line}", "", width = prefix.len());
        }
    }
}

/// The diagnostics `ds`, rendered for a terminal on stderr, with a blank
/// line between two of them.
pub(crate) fn eprint_all<'a>(view: &dyn SourceView, ds: impl IntoIterator<Item = &'a Diagnostic>) {
    for (i, d) in ds.into_iter().enumerate() {
        if i > 0 {
            eprintln!();
        }
        eprintln!("{}", render_human(view, d));
    }
}

/// The display width needed for the line number `n`.
pub(crate) fn line_num_width(n: usize) -> usize {
    if n == 0 {
        return 1;
    }
    ((n as f64).log10().floor() as usize) + 1
}

/// The part of a source line shown above the marks.
pub(crate) struct Excerpt {
    /// The text shown, with `…` where text was left out.
    pub(crate) text: String,
    /// The caret's column in `text`, in chars.
    pub(crate) col: usize,
    /// Whether text before the excerpt was left out (`text` starts with
    /// the `…` that says so).
    pub(crate) cut_before: bool,
    /// Whether text after the excerpt was left out (`text` ends with the
    /// `…` that says so).
    pub(crate) cut_after: bool,
}

/// `line` from its character `n` on. The characters in front of it are
/// counted a block at a time: each of the errors in a line of a megabyte
/// comes by here.
fn from_char(line: &str, n: usize) -> &str {
    const BLOCK: usize = 4096;
    let (mut rest, mut left) = (line, n);
    // (A block of so many bytes holds at most so many characters.)
    while left > BLOCK && rest.len() > BLOCK {
        let (block, behind) = rest.split_at(rest.floor_char_boundary(BLOCK));
        left -= block.chars().count();
        rest = behind;
    }
    match rest.char_indices().nth(left) {
        Some((at, _)) => &rest[at..],
        None => "",
    }
}

/// The part of `line` to show above the caret, and the caret's column in
/// it. A line of at most `EXCERPT_CHARS` characters is shown whole; a
/// longer one (a generated 8000-character expression, say) is cut to a
/// window around `col`, with `…` where text was left out.
pub(crate) fn excerpt_around(line: &str, col: usize) -> Excerpt {
    const EXCERPT_CHARS: usize = 160;
    const BEFORE_CARET: usize = 60;
    // The characters that can be shown: those around `col`. A line of a
    // megabyte is not read to its end for each error in it; `len` is its
    // length when the window reaches its end, and otherwise long enough
    // that the excerpt is cut behind the window either way.
    let lead = col.saturating_sub(BEFORE_CARET + EXCERPT_CHARS);
    let mut chars: Vec<char> = from_char(line, lead)
        .chars()
        .take(BEFORE_CARET + 2 * EXCERPT_CHARS + 2)
        .collect();
    let mut lead = lead;
    if chars.is_empty() && lead > 0 {
        // `col` is past the end of the line: the whole line it is.
        chars = line.chars().collect();
        lead = 0;
    }
    let len = lead + chars.len();
    if len <= EXCERPT_CHARS {
        return Excerpt {
            text: line.to_string(),
            col,
            cut_before: false,
            cut_after: false,
        };
    }
    let col = col.min(len);
    let start = col.saturating_sub(BEFORE_CARET).min(len - EXCERPT_CHARS);
    let end = start + EXCERPT_CHARS;
    let mut text = String::new();
    let mut shown_col = col - start;
    let cut_before = start > 0;
    if cut_before {
        text.push('…');
        shown_col += 1;
    }
    text.extend(&chars[start.saturating_sub(lead)..end - lead]);
    let cut_after = end < len;
    if cut_after {
        text.push('…');
    }
    Excerpt {
        text,
        col: shown_col,
        cut_before,
        cut_after,
    }
}

/// `line` as a terminal may be given it: each control character but the
/// tab (which the caret line repeats) and each bidirectional control
/// stands as one visible character, so it neither acts on the terminal
/// (an escape sequence, a carriage return that goes back to the start
/// of the line) nor moves the caret off its place. A C0 control and DEL
/// are their symbol of the Control Pictures block (`␛`, `␍`, `␇`), the
/// others `�`: the C1 controls and the characters a reader cannot see
/// or tell from another ([`crate::text::invisible`]: the bidirectional
/// controls, the characters that show as nothing, the spaces other than
/// ASCII's, the line and paragraph separators, ...).
pub(crate) fn visible_line(line: &str) -> String {
    line.chars()
        .map(|ch| match ch {
            '\t' => ch,
            '\u{0}'..='\u{1f}' => char::from_u32(0x2400 + ch as u32).unwrap_or('\u{fffd}'),
            '\u{7f}' => '\u{2421}',
            _ if hidden_in_text(ch) => '\u{fffd}',
            _ => ch,
        })
        .collect()
}

/// Whether source text can be quoted in a message, a label, a note or a
/// help line as it stands: it has no character that the one escaping of
/// the messages (`lexer::escape_into`, which writes a string token) writes
/// as an escape. A control character (a line end, a tab, ESC, BEL, DEL,
/// C1) would break the message's one line or act on the terminal; a
/// character that shows nothing or turns the text around would hide what
/// the text is. Text that is not quotable is not quoted: the message says
/// what it is without it.
pub(crate) fn quotable(text: &str) -> bool {
    !(text.chars().enumerate()).any(|(i, c)| crate::lexer::written_as_escape(c, i == 0))
}

/// The string `value` as a message or a help line quotes it, as a program
/// writes it (`"abc"`): only a short one (20 bytes at most) whose text
/// is its value: `quotable`, and no `"`, `\` or `{` (escaped in a
/// program) or backtick (which would close the message's quote).
pub(crate) fn short_string_literal(value: &str) -> Option<String> {
    let plain = !value.contains(['"', '\\', '{', '`']);
    (value.len() <= 20 && plain && quotable(value)).then(|| format!("\"{value}\""))
}

/// Whether `ch` acts on a terminal or a reader cannot see it outside
/// ASCII: a C1 control, or a character of [`crate::text::invisible`]
/// (a variation selector behind a character shows as that character).
fn hidden_in_text(ch: char) -> bool {
    matches!(ch, '\u{80}'..='\u{9f}') || crate::text::invisible(ch, false)
}

/// A message, a label, a note or a help as a terminal is given it: the
/// characters of `hidden_in_text` stand as `�`, wherever a text of the
/// program reached it (a string or a name that a message quotes). The
/// C0 controls in a message are escaped where it is made (`\u{1b}`),
/// and its line breaks are its own.
pub(crate) fn visible_text(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(hidden_in_text) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(
        text.chars()
            .map(|ch| if hidden_in_text(ch) { '\u{fffd}' } else { ch })
            .collect(),
    )
}

/// The padding that puts a caret under the `col`-th char of `src_line`
/// (0-based): one space per display cell, so CJK and emoji do not push
/// the caret left. Tabs are passed through so the terminal expands them
/// as it expands the source line above.
pub(crate) fn caret_spacing(src_line: &str, col: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    let mut out = String::new();
    for ch in src_line.chars().take(col) {
        if ch == '\t' {
            out.push('\t');
        } else {
            let w = UnicodeWidthChar::width(ch).unwrap_or(1);
            for _ in 0..w {
                out.push(' ');
            }
        }
    }
    out
}

/// The number of display cells of `chars`, a tab counted as one.
fn mark_width<'a>(chars: impl Iterator<Item = &'a char>) -> usize {
    use unicode_width::UnicodeWidthChar;
    chars
        .map(|&ch| {
            if ch == '\t' {
                1
            } else {
                UnicodeWidthChar::width(ch).unwrap_or(1)
            }
        })
        .sum()
}

// ── JSON rendering ──────────────────────────────────────────────────

/// `d` as `silt check --format json` prints it: the file, the start and
/// end of the span, the message, the code, and labels, notes and help as
/// data. Lines and columns are 1-based, as the terminal shows them; a
/// span at no place of a file (one that could not be read) is at line 1,
/// column 1, and a span in no file also has file `"<unknown>"`.
pub(crate) fn render_json(view: &dyn SourceView, d: &Diagnostic) -> serde_json::Value {
    let place = |span: Span| -> serde_json::Map<String, serde_json::Value> {
        let located = view.locate(span);
        let file = located
            .as_ref()
            .map_or("<unknown>".to_string(), |l| l.file.clone());
        let p = located.and_then(|l| l.position);
        let (line, col, end_line, end_col) =
            p.map_or((1, 1, 1, 1), |p| (p.line, p.col, p.end_line, p.end_col));
        let mut map = serde_json::Map::new();
        map.insert("file".into(), file.into());
        map.insert("line".into(), line.into());
        map.insert("col".into(), col.into());
        map.insert("end_line".into(), end_line.into());
        map.insert("end_col".into(), end_col.into());
        map
    };
    let mut out = place(d.span);
    out.insert("message".into(), d.message.clone().into());
    out.insert(
        "severity".into(),
        match d.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
        .into(),
    );
    out.insert("kind".into(), d.phase().word().into());
    out.insert("code".into(), d.code.id().into());
    let labels: Vec<serde_json::Value> = d
        .labels
        .iter()
        .map(|(span, label)| {
            let mut l = place(*span);
            l.insert("message".into(), label.clone().into());
            serde_json::Value::Object(l)
        })
        .collect();
    out.insert("labels".into(), labels.into());
    out.insert("notes".into(), d.note_lines(view).into());
    out.insert("help".into(), d.help_lines(view).into());
    serde_json::Value::Object(out)
}

// ── LSP ─────────────────────────────────────────────────────────────

/// `d` as an LSP diagnostic. Spans are in files of `sources`; `uri` names
/// the document of a file, and a label in a file without one is left out.
/// The message carries the notes and the help as lines of their own. The
/// quick fixes travel in `data`, as `[{"title", "edits": [{"range",
/// "newText"}]}]`, for the code-action request to hand back.
#[cfg(feature = "lsp")]
pub(crate) fn to_lsp(
    sources: &SourceMap,
    d: &Diagnostic,
    uri: &dyn Fn(FileId) -> Option<lsp_types::Uri>,
) -> lsp_types::Diagnostic {
    use lsp_types::{
        DiagnosticRelatedInformation, DiagnosticSeverity, Location, NumberOrString, Range,
    };
    let range = |span: Span| -> Range {
        match sources.get(span.file) {
            Some(file) => Range::new(
                file.lsp_position(span.start),
                file.lsp_position(span.end.max(span.start)),
            ),
            None => Range::default(),
        }
    };
    // Where the diagnostic and its labels are shown: a position past the
    // last line (an error at the end of a file that ends with a line
    // break) is shown at the end of the last line, as the CLI shows it.
    let shown = |span: Span| -> Range {
        let mut shown = range(span);
        if let Some(file) = sources.get(span.file) {
            let lines = file.lsp_text_lines() as u32;
            for p in [&mut shown.start, &mut shown.end] {
                if lines > 0 && p.line >= lines {
                    let last = file.lsp_line(lines - 1).map_or("", |(_, text)| text);
                    *p = lsp_types::Position::new(
                        lines - 1,
                        last.chars().map(char::len_utf16).sum::<usize>() as u32,
                    );
                }
            }
            // A place without a width (a wrong escape, a closer that is
            // missing) is shown on the character at it: an editor draws
            // nothing under an empty range. It starts where every door
            // says the error is; at the end of a line there is no
            // character, and it stays as it is.
            if shown.start == shown.end {
                let line = file.lsp_line(shown.start.line).map_or("", |(_, text)| text);
                let mut units = 0;
                for c in line.chars() {
                    if units >= shown.start.character {
                        shown.end.character += c.len_utf16() as u32;
                        break;
                    }
                    units += c.len_utf16() as u32;
                }
            }
        }
        shown
    };
    let mut message = d.message.clone();
    for note in &d.note_lines(sources) {
        message.push_str("\nnote: ");
        message.push_str(note);
    }
    for help in &d.help_lines(sources) {
        message.push_str("\nhelp: ");
        message.push_str(help);
    }
    let related: Vec<DiagnosticRelatedInformation> = d
        .labels
        .iter()
        .filter_map(|(span, label)| {
            Some(DiagnosticRelatedInformation {
                location: Location::new(uri(span.file)?, shown(*span)),
                message: label.clone(),
            })
        })
        .collect();
    let fixes: Vec<serde_json::Value> = d
        .fixes
        .iter()
        .map(|fix| {
            let edits: Vec<serde_json::Value> = fix
                .edits
                .iter()
                .map(|(span, text)| serde_json::json!({ "range": range(*span), "newText": text }))
                .collect();
            serde_json::json!({ "title": fix.title, "edits": edits })
        })
        .collect();
    lsp_types::Diagnostic {
        range: shown(d.span),
        severity: Some(match d.severity {
            Severity::Error => DiagnosticSeverity::ERROR,
            Severity::Warning => DiagnosticSeverity::WARNING,
        }),
        code: Some(NumberOrString::String(d.code.id().to_string())),
        source: Some("silt".to_string()),
        message,
        related_information: (!related.is_empty()).then_some(related),
        data: (!fixes.is_empty()).then_some(serde_json::Value::Array(fixes)),
        ..lsp_types::Diagnostic::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `FORCE_COLOR=0` turns color off, and `TERM=dumb` keeps it off on a
    /// terminal unless `FORCE_COLOR` forces it. FAILS on the base:
    /// `FORCE_COLOR=0` forced color, `TERM` was not read.
    #[test]
    fn force_color_zero_and_a_dumb_terminal_have_no_color() {
        let tty = || true;
        assert!(!color_from(false, Some("0"), None, tty));
        assert!(!color_from(false, Some("0"), Some("xterm"), tty));
        assert!(!color_from(false, None, Some("dumb"), tty));
        assert!(color_from(false, Some("1"), Some("dumb"), || false));
        assert!(color_from(false, None, Some("xterm"), tty));
        assert!(!color_from(false, None, None, || false));
        assert!(!color_from(true, Some("1"), None, tty));
    }

    /// A message longer than one line of the terminal is not said again
    /// under the caret (a panic's can be a long text); a short one is.
    /// FAILS on the base: the label was always the message.
    #[test]
    fn a_long_message_is_not_repeated_under_the_caret() {
        let map = sources("let x = 1");
        let long = "x".repeat(CARET_LABEL_MAX + 1);
        let out = render_human(
            &map,
            &Diagnostic::error(Code::CompileLimit, span(4, 5), &long),
        );
        assert_eq!(out.matches(&long).count(), 1, "{out}");
        assert!(out.contains("^ here"), "{out}");
        let short = "x".repeat(CARET_LABEL_MAX);
        let out = render_human(
            &map,
            &Diagnostic::error(Code::CompileLimit, span(4, 5), &short),
        );
        assert_eq!(out.matches(&short).count(), 2, "{out}");
    }

    /// The limit counts display columns: 61 wide characters are 122
    /// columns and are not said again; 60 (120 columns) are. FAILS on
    /// the base: characters were counted, so 100 wide ones were said
    /// twice.
    #[test]
    fn the_caret_label_limit_counts_display_columns() {
        let map = sources("let x = 1");
        let wide = "\u{4e2d}".repeat(CARET_LABEL_MAX / 2 + 1);
        let error = |message: &str| Diagnostic::error(Code::CompileLimit, span(4, 5), message);
        let out = render_human(&map, &error(&wide));
        assert_eq!(out.matches(&wide).count(), 1, "{out}");
        let fits = "\u{4e2d}".repeat(CARET_LABEL_MAX / 2);
        let out = render_human(&map, &error(&fits));
        assert_eq!(out.matches(&fits).count(), 2, "{out}");
    }

    /// A file in the directory is named by its path from there with `/`
    /// on every system, one reached through a link to the directory (its
    /// path canonical only) the same, one outside by its whole path, and
    /// a REPL entry as `<repl:n>` (R16 CS-RP-5: the REPL wrote `\` on
    /// Windows, the hover had no canonical retry).
    #[test]
    fn files_from_a_directory_are_named_by_their_path_from_it() {
        let root = std::env::temp_dir().join(format!("silt_files_from_{}", std::process::id()));
        let dir = root.join("project");
        std::fs::create_dir_all(dir.join("src")).expect("the project");
        std::fs::write(dir.join("src").join("model.silt"), "x").expect("a file");
        let outside = root.join("other.silt");
        let mut map = SourceMap::new();
        let mut file = |name: SourceName| map.add(name, "x".into());
        let plain = file(SourceName::Path(dir.join("src").join("model.silt")));
        let away = file(SourceName::Path(outside.clone()));
        let cell = file(SourceName::Repl(3));
        #[cfg(unix)]
        let linked = {
            let link = root.join("link");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&dir, &link).expect("a link to the project");
            file(SourceName::Path(link.join("src").join("model.silt")))
        };
        let files = FilesFrom {
            sources: &map,
            dir: Some(dir.as_path()),
        };
        let named = |file| {
            let span = Span {
                file,
                start: 0,
                end: 1,
            };
            files.locate(span).map(|located| located.file)
        };
        assert_eq!(named(plain).as_deref(), Some("src/model.silt"));
        assert_eq!(named(away), Some(outside.display().to_string()));
        assert_eq!(named(cell).as_deref(), Some("<repl:3>"));
        #[cfg(unix)]
        assert_eq!(named(linked).as_deref(), Some("src/model.silt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn sources(text: &str) -> SourceMap {
        let mut map = SourceMap::new();
        map.add(SourceName::Path("test.silt".into()), text.into());
        map
    }

    fn span(start: u32, end: u32) -> Span {
        Span {
            file: FileId::default(),
            start,
            end,
        }
    }

    #[cfg(feature = "lsp")]
    #[test]
    fn a_place_without_a_width_is_one_character_for_an_editor() {
        let map = sources("ab\ncd\n");
        let range = |start: u32, end: u32| {
            let d = Diagnostic::error(Code::ExpectedToken, span(start, end), "x");
            let r = to_lsp(&map, &d, &|_| None).range;
            (
                (r.start.line, r.start.character),
                (r.end.line, r.end.character),
            )
        };
        // On a character: that character.
        assert_eq!(range(1, 1), ((0, 1), (0, 2)));
        assert_eq!(range(3, 3), ((1, 0), (1, 1)));
        // At the end of a line, and at the end of the text, there is
        // none: the place is where the other doors say it is.
        assert_eq!(range(2, 2), ((0, 2), (0, 2)));
        assert_eq!(range(6, 6), ((1, 2), (1, 2)));
        // A place with a width is as it is.
        assert_eq!(range(0, 2), ((0, 0), (0, 2)));
    }

    #[test]
    fn code_ids_are_unique_and_in_their_phase_range() {
        let mut seen = std::collections::HashSet::new();
        for code in Code::ALL {
            assert!(seen.insert(code.id()), "duplicate id {}", code.id());
            assert!(
                code.id().len() == 5 && matches!(&code.id()[..1], "E" | "W"),
                "{code:?} has id {}",
                code.id()
            );
            let hundreds = &code.id()[2..3];
            let expected = match code.phase() {
                Phase::Lex => &["0"][..],
                Phase::Parse => &["1"],
                Phase::Resolve => &["2"],
                Phase::Type => &["3"],
                Phase::Compile => &["4", "5"],
                Phase::Package => &["6"],
                Phase::Runtime => &["7"],
                Phase::Format => &["8"],
            };
            assert!(
                expected.contains(&hundreds),
                "{code:?} has id {}",
                code.id()
            );
        }
    }

    /// Each line of a manifest is shown out of one text with its users and
    /// passwords hidden, made once: the lines of n errors do not cost n
    /// times the manifest. FAILS on the base: the whole text was read
    /// again for each (here 4,000 times 1 MB).
    #[test]
    fn the_lines_of_a_manifest_are_hidden_once() {
        let mut text =
            "# a comment, to make the file long, of about 64 characters ....\n".repeat(16_000);
        let at = text.len() as u32;
        text.push_str("lib = { git = \"https://é:pw@host/r.git\" }\r\n");
        let mut map = SourceMap::new();
        let file = map.add(SourceName::Manifest("silt.toml".into()), text.into());
        let started = std::time::Instant::now();
        for _ in 0..4_000 {
            let shown = map.position(Span::point(file, at)).unwrap();
            assert_eq!(shown.line, 16_001);
            assert_eq!(
                shown.line_text,
                "lib = { git = \"https://****@host/r.git\" }"
            );
        }
        let taken = started.elapsed();
        assert!(taken.as_secs() < 20, "{taken:?}");
        assert!(std::ptr::eq(
            map.file(file).hiding_userinfo(),
            map.file(file).hiding_userinfo()
        ));
    }

    #[test]
    fn a_control_character_of_an_echoed_line_is_one_visible_character() {
        // Each stands as one character, so the carets stay under their
        // place; a tab stays, as the caret line repeats it.
        assert_eq!(
            visible_line("a\u{7}\u{8}\u{1b}[2J\rb\u{7f}\u{85}\u{202e}\u{2066}\tc"),
            "a␇␈␛[2J␍b␡\u{fffd}\u{fffd}\u{fffd}\tc"
        );
        assert_eq!(
            visible_line("a\u{61c}b\u{200e}c\u{200f}d"),
            "a\u{fffd}b\u{fffd}c\u{fffd}d"
        );
        assert_eq!(
            visible_text("a\u{202e}b\u{2028}c\n\td"),
            "a\u{fffd}b\u{fffd}c\n\td"
        );
        // What shows as nothing or breaks the line stands as one too.
        assert_eq!(
            visible_line("a\u{2028}b\u{2029}c\u{feff}d\u{200b}e\u{200d}f\u{ad}g\u{e0041}h"),
            "a\u{fffd}b\u{fffd}c\u{fffd}d\u{fffd}e\u{fffd}f\u{fffd}g\u{fffd}h"
        );
        assert_eq!(visible_line("let s = \"é 日本\""), "let s = \"é 日本\"");
        // Every character a string writes as an escape, past the
        // controls: a filler, a blank, a space other than ASCII's, a
        // private-use character. FAIL before: shown as they are. A
        // variation selector behind a character stays.
        assert_eq!(
            visible_line("a\u{3164}b\u{2800}c\u{3000}d\u{e000}e\u{2065}f\u{fe0f}"),
            "a\u{fffd}b\u{fffd}c\u{fffd}d\u{fffd}e\u{fffd}f\u{fe0f}"
        );
    }

    #[test]
    fn a_line_is_cut_at_a_character_whatever_blocks_it_is_counted_in() {
        for word in ["1 + ", "é日x𝄞"] {
            let line = word.repeat(5000);
            for at in [0, 1, 4095, 4096, 4097, 9999, 19_999, 20_000, 30_000] {
                let slow: String = line.chars().skip(at).collect();
                assert_eq!(from_char(&line, at), slow, "{word:?} {at}");
            }
        }
    }

    #[test]
    fn a_long_line_is_cut_to_a_window_around_the_caret() {
        let short = "let x = 1";
        let excerpt = excerpt_around(short, 4);
        assert_eq!((excerpt.text.as_str(), excerpt.col), (short, 4));
        assert!(!excerpt.cut_after);

        let long: String = "1 + ".repeat(2000);
        let excerpt = excerpt_around(&long, 4000);
        let shown = &excerpt.text;
        assert!(shown.starts_with('…') && shown.ends_with('…'), "{shown}");
        assert!(excerpt.cut_after);
        assert_eq!(shown.chars().count(), 162);
        let caret_char = shown.chars().nth(excerpt.col).unwrap();
        assert_eq!(caret_char, long.chars().nth(4000).unwrap());

        let excerpt = excerpt_around(&long, 0);
        assert!(!excerpt.text.starts_with('…') && excerpt.cut_after);
        assert_eq!(excerpt.col, 0);
    }

    #[test]
    fn marks_stop_where_a_long_line_is_cut() {
        // A span that runs past the excerpt: the marks end under its last
        // char, not under the `…`, and the text goes on the next line.
        let line = format!("let x = {}", "1 + ".repeat(100));
        let map = sources(&line);
        let d = Diagnostic::error(
            Code::TypeMismatch,
            span(8, line.len() as u32 - 3),
            "too long",
        );
        let out = render_human(&map, &d);
        let lines: Vec<&str> = out.lines().collect();
        let source = lines[3];
        let marks = lines[4];
        assert!(source.ends_with('…'), "{out}");
        assert_eq!(
            marks.chars().count(),
            source.chars().count() - 1,
            "the marks end one column before the `…`:\n{out}"
        );
        assert!(marks.ends_with('^'), "{out}");
        assert_eq!(
            lines[5]
                .trim_start_matches(' ')
                .trim_start_matches('|')
                .trim(),
            "too long"
        );
        assert_eq!(lines[5].find('t'), marks.find('^'), "{out}");
    }

    #[test]
    fn positions_past_the_end_are_on_the_last_line() {
        let map = sources("line one\nline two\r\nline three\n");
        let p = map.position(span(14, 16)).unwrap();
        assert_eq!((p.line, p.col, p.end_col), (2, 6, 8));
        assert_eq!(p.line_text, "line two");
        let p = map.position(span(30, 30)).unwrap();
        assert_eq!((p.line, p.col), (3, 11));
        assert_eq!(p.line_text, "line three");
        let p = map.position(span(99, 99)).unwrap();
        assert_eq!((p.line, p.col), (3, 11));
        let empty = sources("");
        let p = empty.position(span(0, 0)).unwrap();
        assert_eq!((p.line, p.col, p.line_text.as_str()), (1, 1, ""));
    }

    #[test]
    fn test_line_num_width() {
        assert_eq!(line_num_width(1), 1);
        assert_eq!(line_num_width(9), 1);
        assert_eq!(line_num_width(10), 2);
        assert_eq!(line_num_width(99), 2);
        assert_eq!(line_num_width(100), 3);
    }

    #[test]
    fn carets_cover_the_span() {
        let map = sources("let x = true + 1\n");
        let d = Diagnostic::error(Code::TypeMismatch, span(8, 12), "type mismatch");
        let out = render_human(&map, &d);
        assert_eq!(
            out,
            "error[type]: type mismatch\n --> test.silt:1:9\n   |\n 1 | let x = true + 1\n   |         ^^^^ type mismatch"
        );
    }

    #[test]
    fn a_span_over_several_lines_is_marked_to_the_end_of_its_first_line() {
        let map = sources("let x = [\n  1,\n]\n");
        let d = Diagnostic::error(Code::TypeMismatch, span(8, 16), "m");
        let out = render_human(&map, &d);
        assert!(out.ends_with("   |         ^ m"), "{out}");
        let d = Diagnostic::error(Code::TypeMismatch, span(4, 16), "m");
        assert!(render_human(&map, &d).ends_with("   |     ^^^^^ m"));
    }

    #[test]
    fn gutters_are_as_wide_as_the_line_number() {
        let text = "x\n".repeat(9) + "y\n";
        let map = sources(&text);
        let out = render_human(
            &map,
            &Diagnostic::error(Code::ExpectedToken, span(16, 17), "o"),
        );
        assert!(out.contains("\n 9 | x"), "{out}");
        assert!(!out.contains("  9 | x"), "{out}");
        let out = render_human(
            &map,
            &Diagnostic::error(Code::ExpectedToken, span(18, 19), "o"),
        );
        assert!(out.contains("\n 10 | y"), "{out}");
    }

    #[test]
    fn notes_help_and_labels_follow_the_snippet() {
        let map = sources("let a = 1\nlet a = 2\n");
        let d = Diagnostic::error(Code::DuplicateTopLevel, span(14, 15), "bound twice")
            .with_label(span(4, 5), "first bound here")
            .with_note("first line\nsecond line")
            .with_help("rename one");
        let out = render_human(&map, &d);
        assert_eq!(
            out,
            "error[parse]: bound twice\n --> test.silt:2:5\n   |\n 2 | let a = 2\n   |     ^ bound twice\n \
             ::: test.silt:1:5\n   |\n 1 | let a = 1\n   |     - first bound here\n  = note: first line\n          \
             second line\n  = help: rename one"
        );
    }

    #[test]
    fn a_warning_has_a_warning_header() {
        let map = sources("let x = 1");
        let d = Diagnostic {
            severity: Severity::Warning,
            ..Diagnostic::error(Code::NonExhaustive, span(4, 5), "unused")
        };
        assert!(render_human(&map, &d).starts_with("warning[type]: unused"));
    }

    #[test]
    fn a_help_line_that_names_a_place_shows_it_in_every_rendering() {
        let map = sources("let x = 1\nlet y = 2");
        let mut d =
            Diagnostic::error(Code::RuntimeError, Span::BUILTIN, "m").with_help("plain {at}");
        d.places = Box::new([(Line::Help(d.help.len()), span(14, 15))]);
        d.help.push("named at {at}".to_string());
        let lines = vec![
            "plain {at}".to_string(),
            "named at test.silt:2:5".to_string(),
        ];
        assert_eq!(d.help_lines(&map), lines);
        assert!(
            render_human(&map, &d)
                .ends_with("  = help: plain {at}\n  = help: named at test.silt:2:5")
        );
        assert_eq!(render_json(&map, &d)["help"], serde_json::json!(lines));
        #[cfg(feature = "lsp")]
        {
            let lsp = to_lsp(&map, &d, &|_| None);
            assert!(
                lsp.message.ends_with("help: named at test.silt:2:5"),
                "{}",
                lsp.message
            );
        }
    }

    #[test]
    fn a_builtin_span_has_no_locator() {
        let map = sources("let x = 1");
        let d = Diagnostic::error(Code::TypeMismatch, Span::BUILTIN, "m");
        assert_eq!(render_human(&map, &d), "error[type]: m");
    }

    #[test]
    fn json_carries_the_code_the_end_and_the_labels() {
        let map = sources("let a = 1\nlet a = 2\n");
        let d = Diagnostic::error(Code::DuplicateTopLevel, span(14, 15), "bound twice")
            .with_label(span(4, 5), "first bound here")
            .with_help("rename one");
        let json = render_json(&map, &d);
        assert_eq!(json["code"], "E0110");
        assert_eq!(json["kind"], "parse");
        assert_eq!(
            (json["line"].as_u64(), json["col"].as_u64()),
            (Some(2), Some(5))
        );
        assert_eq!(
            (json["end_line"].as_u64(), json["end_col"].as_u64()),
            (Some(2), Some(6))
        );
        assert_eq!(json["labels"][0]["message"], "first bound here");
        assert_eq!(json["labels"][0]["line"], 1);
        assert_eq!(json["help"][0], "rename one");
    }
}
