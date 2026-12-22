use std::ops::ControlFlow;

use crate::defs::Res;
use crate::intern::Symbol;
use crate::source::Span;
use crate::types::Type;

// ── Expressions ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
    pub ty: Option<Type>,
    /// What the name means, filled in by the resolver: on an `Ident`; on
    /// a `FieldAccess` whose head is a module or a type (`m.f`,
    /// `m.Circle`, `Shape.Circle`, `m.Shape.Circle`), the member it
    /// names; on a `RecordCreate`, the record type. `None` elsewhere, and
    /// on what the checker synthesizes.
    pub res: Option<Res>,
    /// What a field access on a value means, filled in by the
    /// typechecker when the types are final: the compiler emits what it
    /// says; on `Trait.method`, the method the call reaches. `None`
    /// elsewhere (and on `m.f`, `Type.method`, a variant: those are
    /// names, and `res` says what they name).
    pub sel: Option<Selection>,
    /// The trait evidence the expression passes on, written by the
    /// typechecker: on a use of a definition with bounds, and on the
    /// method of a call through a trait (`crate::evidence`).
    pub ev: Option<Box<crate::evidence::Site>>,
}

/// What `recv.name` means: on a value, a field; `Tr.name`, a method
/// called through its trait, for the type of its argument of type
/// `Self` (the receiver); on a type held in a value (`a.empty()` for a
/// `type a`), a method that makes a value of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Selection {
    /// The record's field `name`.
    Field,
    /// In a call, `recv.name(args)`: the function the record's field
    /// `name` holds, called with `args`.
    FieldCall,
    /// The method `name` of the impl of the trait `tr` for the type
    /// `ty`, the receiver's.
    Impl {
        tr: crate::defs::TraitId,
        ty: crate::defs::TypeId,
    },
    /// The method `name` of the builtin trait `tr` (Compare, Hash,
    /// json's) for a receiver whose type has no written impl of
    /// it: the VM's own.
    Native { tr: crate::defs::TraitId },
    /// The method `name` of the trait `tr`, for a receiver whose type is
    /// known only where the code runs (a type variable bounded by the
    /// trait; a type passed as a value). The receiver is the argument
    /// `at` of a call through the trait: its first of type `Self`.
    Dynamic { tr: crate::defs::TraitId, at: u8 },
}

impl Expr {
    pub fn new(kind: ExprKind, span: Span) -> Self {
        Self {
            kind,
            span,
            ty: None,
            res: None,
            sel: None,
            ev: None,
        }
    }

    /// Whether the expression is a closure written right there, also
    /// under `as` (`({ n -> n } as Fn(Int) -> Int)`): in a `let` that
    /// binds a name to one, the name is the closure inside it.
    pub(crate) fn is_closure_literal(&self) -> bool {
        match &self.kind {
            ExprKind::Lambda { .. } => true,
            ExprKind::Ascription(inner, _) => inner.is_closure_literal(),
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ExprKind {
    // Literals
    Int(i64),
    Float(f64),
    Bool(bool),
    /// String literal.
    StringLit(String),
    StringInterp(Vec<StringPart>),

    // Collections
    List(Vec<ListElem>),
    Map(Vec<(Expr, Expr)>),
    SetLit(Vec<Expr>),
    Tuple(Vec<Expr>),

    // Variables & access
    Ident(Symbol),
    /// `expr.field`, with the span of the field name.
    FieldAccess(Box<Expr>, Symbol, Span),

    // Operations
    Binary(Box<Expr>, BinOp, Box<Expr>),
    Unary(UnaryOp, Box<Expr>),
    Pipe(Box<Expr>, Box<Expr>),
    Range(Box<Expr>, Box<Expr>),
    QuestionMark(Box<Expr>),
    Ascription(Box<Expr>, TypeExpr),

    // Function-related
    Call(Box<Expr>, Vec<Expr>),
    Lambda {
        params: Vec<Param>,
        body: Box<Expr>,
    },

    // Records
    RecordCreate {
        /// The module qualifier of `util.Pt { x: 1 }`. It selects WHICH
        /// module's record declaration the literal is checked against
        /// (two imported modules may export same-named types); the
        /// constructed value is identical to the bare `Pt { ... }` form —
        /// codegen keys on `name` only, mirroring how variants resolve by
        /// bare name.
        module: Option<Qualifier>,
        name: Symbol,
        /// Span of the type name itself (the `Pt` of `util.Pt { .. }`).
        name_span: Span,
        fields: Vec<(Symbol, Expr)>,
        /// The fields written without a value (`Pt { x }` for
        /// `Pt { x: x }`): the value is the name itself.
        punned: Vec<Symbol>,
    },
    RecordUpdate {
        expr: Box<Expr>,
        fields: Vec<(Symbol, Expr)>,
        /// As on `RecordCreate`. (The language server reads it.)
        #[cfg_attr(not(any(feature = "lsp", feature = "test-hooks")), allow(dead_code))]
        punned: Vec<Symbol>,
    },

    // Control flow
    Match {
        expr: Option<Box<Expr>>,
        arms: Vec<MatchArm>,
    },
    Return(Option<Box<Expr>>),

    // Block
    Block(Vec<Stmt>),

    // Unit
    Unit,
}

#[derive(Debug, Clone)]
pub enum StringPart {
    Literal(String),
    Expr(Expr),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Neq,
    Lt,
    Gt,
    Leq,
    Geq,
    And,
    Or,
}

impl std::fmt::Display for BinOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.token())
    }
}

/// Operator precedence: the one table of binding powers, read by the
/// parser and by the printers that decide where parentheses go.
///
/// A binding power is how tightly an operator holds an operand; the
/// higher one wins. An infix operator has a pair, `(left, right)`: with
/// the right one above the left, the operator is left-associative.
/// `docs/language/operators.md` shows the left one of every operator.
pub mod prec {
    use super::BinOp;
    use crate::lexer::Token;

    /// `x |> f`. A pipe stage is parsed at exactly the right power,
    /// which is how a postfix `?` recognises the end of a stage.
    pub const PIPE: (u8, u8) = (55, 56);
    /// `a..b`.
    pub const RANGE: (u8, u8) = (60, 61);
    /// The operand of a prefix `-` or `!`.
    pub const UNARY: u8 = 90;
    /// `expr as Type`.
    pub const AS: u8 = 95;
    /// `f { x -> x }`: below a call, so that a context can take calls
    /// and leave the braces.
    pub const TRAILING_CLOSURE: u8 = 115;
    /// `f(a)`, and the postfix `?`, which binds like a call.
    pub const CALL: u8 = 120;
    /// `a.b` and `a.{ b: c }`.
    pub const FIELD: u8 = 130;

    impl BinOp {
        /// Every binary operator.
        const ALL: [BinOp; 13] = [
            BinOp::Add,
            BinOp::Sub,
            BinOp::Mul,
            BinOp::Div,
            BinOp::Mod,
            BinOp::Eq,
            BinOp::Neq,
            BinOp::Lt,
            BinOp::Gt,
            BinOp::Leq,
            BinOp::Geq,
            BinOp::And,
            BinOp::Or,
        ];

        /// The binary operator a token spells, if it is one.
        pub fn from_token(token: &Token) -> Option<BinOp> {
            BinOp::ALL.into_iter().find(|op| op.token() == *token)
        }

        /// The token that spells the operator.
        pub(crate) fn token(self) -> Token {
            match self {
                BinOp::Add => Token::Plus,
                BinOp::Sub => Token::Minus,
                BinOp::Mul => Token::Star,
                BinOp::Div => Token::Slash,
                BinOp::Mod => Token::Percent,
                BinOp::Eq => Token::EqEq,
                BinOp::Neq => Token::NotEq,
                BinOp::Lt => Token::Lt,
                BinOp::Gt => Token::Gt,
                BinOp::Leq => Token::LtEq,
                BinOp::Geq => Token::GtEq,
                BinOp::And => Token::AndAnd,
                BinOp::Or => Token::OrOr,
            }
        }

        /// The `(left, right)` binding powers of the operator.
        pub fn binding_power(self) -> (u8, u8) {
            let left = match self {
                BinOp::Or => 20,
                BinOp::And => 30,
                BinOp::Eq | BinOp::Neq => 40,
                BinOp::Lt | BinOp::Gt | BinOp::Leq | BinOp::Geq => 50,
                BinOp::Add | BinOp::Sub => 70,
                BinOp::Mul | BinOp::Div | BinOp::Mod => 80,
            };
            (left, left + 1)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UnaryOp {
    Neg,
    Not,
}

// ── Match arms ───────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub guard: Option<Box<Expr>>,
    pub body: Expr,
}

/// An element in a list literal: either a single expression or a spread `..expr`.
#[derive(Debug, Clone)]
pub enum ListElem {
    Single(Expr),
    Spread(Expr),
}

// ── Patterns ─────────────────────────────────────────────────────────

/// A pattern node with its source span. The span points at the pattern's
/// own location in source so that diagnostics about pattern-internal
/// errors (constructor arity, field typos, shadow warnings, ...) can
/// attribute to the exact sub-pattern rather than the enclosing match
/// scrutinee or let binding. Mirrors the `Expr`/`ExprKind` split.
#[derive(Debug, Clone)]
pub struct Pattern {
    pub kind: PatternKind,
    pub span: Span,
    /// What a `Constructor` or `Record` pattern names, filled in by the
    /// resolver: the variant, or the record type.
    pub res: Option<Res>,
    /// Whether the pattern matches every value of the type it is matched
    /// against, so that no test is needed. A wildcard and a name do by
    /// their form; for every other pattern the typechecker decides, and
    /// until it has the pattern counts as one that can fail.
    pub irrefutable: bool,
}

impl Pattern {
    pub fn new(kind: PatternKind, span: Span) -> Self {
        let irrefutable = matches!(kind, PatternKind::Wildcard | PatternKind::Ident(_));
        Self {
            kind,
            span,
            res: None,
            irrefutable,
        }
    }
}

#[derive(Debug, Clone)]
pub enum PatternKind {
    Wildcard,
    Ident(Symbol),
    Int(i64),
    Float(f64),
    Bool(bool),
    StringLit(String),
    Tuple(Vec<Pattern>),
    /// Enum-constructor pattern: `Some(x)`, `Rect(w, h)`, or a bare
    /// unit variant `Red`.
    Constructor {
        /// The segments before the variant name, at most two: the owning
        /// enum (`Shape.Circle(r)`), an imported module or alias
        /// (`shapes.Circle(r)`), or both (`shapes.Shape.Circle(r)`). The
        /// qualifier is validated and (for module qualifiers) used to
        /// pick the right enum when two modules export same-named types —
        /// but match IDENTITY stays the bare `name`: variants resolve
        /// globally by bare name, so exhaustiveness, duplicate-arm
        /// analysis, and codegen all treat `shapes.Circle(r)` and
        /// `Circle(r)` as the SAME constructor and ignore this field.
        qualifier: Vec<Qualifier>,
        name: Symbol,
        /// Span of the variant name itself.
        name_span: Span,
        args: Vec<Pattern>,
    },
    Record {
        /// The module qualifier of `util.Pt { x }`; same contract as
        /// [`PatternKind::Constructor::qualifier`] — checked by the
        /// typechecker, invisible to exhaustiveness and codegen.
        module: Option<Qualifier>,
        name: Symbol,
        /// Span of the type name itself.
        name_span: Span,
        /// Each field's name, the span of the name, and its sub-pattern;
        /// `None` for the shorthand `{ x }`, which binds `x`.
        fields: Vec<(Symbol, Span, Option<Pattern>)>,
        has_rest: bool,
    },
    /// Match a list: `[a, b, c]`, `[]`, or with a rest after the
    /// elements, `[head, ..tail]` or `[head, ..]`. The rest is the list
    /// of the elements after those named: an `Ident` for `..tail`, a
    /// `Wildcard` at the `..` for `..` (the parser makes no other).
    List(Vec<Pattern>, Option<Box<Pattern>>),
    /// Or-pattern: 0 | 1 -> "small"
    Or(Vec<Pattern>),
    /// Range pattern: 1..10 (inclusive on both ends)
    Range(i64, i64),
    /// Float range pattern: 1.0..10.0 (inclusive on both ends)
    FloatRange(f64, f64),
    /// Map pattern: #{ "key": value } — keys are string literals, not identifiers
    Map(Vec<(String, Span, Pattern)>),
    /// Pin pattern: ^name -- matches against the existing variable's
    /// value; with the span of the name.
    Pin(Symbol, Span),
    /// `pattern as name`: what `pattern` matches, with the whole value
    /// also bound to `name`. An or-pattern stands in parentheses in
    /// front of the `as`: `(A | B) as x`.
    As {
        pattern: Box<Pattern>,
        name: Symbol,
        /// Span of the name behind the `as`.
        name_span: Span,
    },
}

// ── Parameters & type expressions ────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamKind {
    /// Regular data parameter: `name: Type` or `name` (type inferred)
    Data,
    /// Type-as-value parameter: `type a` — the argument at this position is
    /// a type, and the identifier is in scope as a type variable in the rest
    /// of the signature and body.
    Type,
}

#[derive(Debug, Clone)]
pub struct Param {
    pub kind: ParamKind,
    pub pattern: Pattern,
    pub ty: Option<TypeExpr>,
}

/// Wrapper over `TypeExprKind` that carries a `Span` for diagnostics.
/// The span points at the start of the type-expr token (e.g. the `Int`
/// in `trait Foo(Int)` or the opening `(` of a tuple type). Mirrors the
/// `Expr`/`ExprKind` and `Pattern`/`PatternKind` splits so diagnostics
/// can attach the caret to the offending argument rather than the
/// enclosing decl's opener.
#[derive(Debug, Clone)]
pub struct TypeExpr {
    pub kind: TypeExprKind,
    pub span: Span,
    /// What the type name of a `Named` or `Generic` type names (a type
    /// variable is [`Res::Local`]); filled in by the resolver.
    pub res: Option<Res>,
}

impl TypeExpr {
    pub fn new(kind: TypeExprKind, span: Span) -> Self {
        Self {
            kind,
            span,
            res: None,
        }
    }

    /// Call `f` on this type and on every type it is written with, at any
    /// depth, in the order they are written.
    pub(crate) fn each(&self, f: &mut impl FnMut(&TypeExpr)) {
        f(self);
        match &self.kind {
            TypeExprKind::Named { .. } | TypeExprKind::SelfType => {}
            TypeExprKind::Generic { args: parts, .. } | TypeExprKind::Tuple(parts) => {
                parts.iter().for_each(|part| part.each(f));
            }
            TypeExprKind::Function(params, ret) => {
                params.iter().for_each(|param| param.each(f));
                ret.each(f);
            }
        }
    }

    /// Call `each` on every type variable this type writes, as often as
    /// it is: a lower-case bare name (`a`), at its name, or the head of
    /// an applied variable (`m` of `m(Int)`), at the applied type and
    /// `true`.
    pub(crate) fn each_type_var(&self, each: &mut impl FnMut(Symbol, Span, bool)) {
        self.each(&mut |te| {
            let (module, name, at, applied) = match &te.kind {
                TypeExprKind::Named {
                    module,
                    name,
                    name_span,
                } => (module, *name, *name_span, false),
                TypeExprKind::Generic { module, name, .. } => (module, *name, te.span, true),
                _ => return,
            };
            if module.is_none() && crate::intern::resolve(name).starts_with(char::is_lowercase) {
                each(name, at, applied);
            }
        });
    }
}

/// A piece of written types, as the resolver read them ([`type_parts`]):
/// each with how many types it is made of.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum TypePart {
    Def(crate::defs::DefId, usize),
    Name(Symbol, usize),
    Tuple(usize),
    Function(usize),
    SelfType,
}

/// Add the pieces of `types` to `parts`: equal lists of pieces are equal
/// types, and two names of one definition are one type.
pub(crate) fn type_parts(types: &[TypeExpr], parts: &mut Vec<TypePart>) {
    for te in types {
        let named = |name: Symbol, args: usize| match te.res {
            Some(Res::Def(id)) => TypePart::Def(id, args),
            _ => TypePart::Name(name, args),
        };
        match &te.kind {
            TypeExprKind::Named { name, .. } => parts.push(named(*name, 0)),
            TypeExprKind::Generic { name, args, .. } => {
                parts.push(named(*name, args.len()));
                type_parts(args, parts);
            }
            TypeExprKind::Tuple(elems) => {
                parts.push(TypePart::Tuple(elems.len()));
                type_parts(elems, parts);
            }
            TypeExprKind::Function(params, ret) => {
                parts.push(TypePart::Function(params.len()));
                type_parts(params, parts);
                type_parts(std::slice::from_ref(ret), parts);
            }
            TypeExprKind::SelfType => parts.push(TypePart::SelfType),
        }
    }
}

/// The refusal of an impl's target that is no named type (a tuple, a
/// function type), written or through an alias.
pub(crate) const IMPL_TARGET_NOT_NAMED: &str =
    "trait impl target must be a named type (e.g. `Box` or `Box(a)`)";

/// The refusal of an impl's target that writes the type variable `name`
/// twice, written or through an alias.
pub(crate) fn binder_written_twice(name: Symbol) -> String {
    format!("duplicate type variable '{name}' in impl target; each binder must be distinct")
}

/// An impl refused at its header for a trait name in lower case
/// (`Program::refused_impls`): the trait as it would be named, and the
/// type the impl is for as written.
#[derive(Debug, Clone)]
pub struct RefusedImpl {
    /// The trait's qualifier and name as the help writes them: `Shape`
    /// of `trait shape for Box(a)`; the resolver puts in its place the
    /// trait the module has whose name is the written one but for case
    /// and `_` (`MyShape` of `trait my_shape`).
    pub trait_module: Option<Qualifier>,
    pub trait_name: Symbol,
    pub trait_name_span: Span,
    /// What the trait's name names; filled in by the resolver.
    pub trait_res: Option<Res>,
    /// The trait arguments the header writes (`Int` of `conv(Int)`).
    pub trait_args: Vec<TypeExpr>,
    /// The type the impl is for (`Box(a)`, `geo.Box`, `(Int, Int)`),
    /// its names filled in by the resolver.
    pub target: TypeExpr,
    /// The header as written before and after the trait's name, where
    /// it stands on one line (`trait ` and ` for Box(a)`).
    pub(crate) header: Option<(String, String)>,
    /// Whether the trait the help names is one the module reaches and may
    /// write an impl of (not sealed); filled in by the resolver.
    pub(crate) implementable: bool,
}

impl RefusedImpl {
    /// The help of the refusal: the header with the trait's name as
    /// `trait_name` (`trait MyShape for Box(a)` of `trait my_shape for
    /// Box(a)`).
    pub(crate) fn help(&self) -> String {
        let name = crate::intern::resolve(self.trait_name);
        match &self.header {
            Some((before, after)) => format!("write `{before}{name}{after}`"),
            None => format!("write `{name}`"),
        }
    }
}

/// A segment written before a name, with its span: the `m` of `m.Shape`,
/// or each of `m` and `Shape` in the pattern `m.Shape.Circle(r)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Qualifier {
    pub name: Symbol,
    pub span: Span,
}

impl Qualifier {
    /// `name` as written after the optional qualifier `module`: `Shape`
    /// or `m.Shape`.
    pub fn written(module: Option<Qualifier>, name: Symbol) -> String {
        match module {
            Some(m) => format!("{}.{}", m.name, name),
            None => name.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum TypeExprKind {
    /// A type name, `Shape` or `m.Shape`. `name_span` is the span of the
    /// name itself; the type expression's span covers the qualifier too.
    Named {
        module: Option<Qualifier>,
        name: Symbol,
        name_span: Span,
    },
    /// An applied type, `Box(Int)` or `m.Box(Int)`; as [`Self::Named`].
    Generic {
        module: Option<Qualifier>,
        name: Symbol,
        name_span: Span,
        args: Vec<TypeExpr>,
    },
    Tuple(Vec<TypeExpr>),
    Function(Vec<TypeExpr>, Box<TypeExpr>),
    SelfType,
}

// ── Statements ───────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum Stmt {
    Let {
        pattern: Pattern,
        ty: Option<TypeExpr>,
        value: Expr,
    },
    When {
        pattern: Pattern,
        expr: Expr,
        else_body: Expr,
    },
    WhenBool {
        condition: Expr,
        else_body: Expr,
    },
    Expr(Expr),
}

// ── Declarations ─────────────────────────────────────────────────────

/// A where-clause constraint. `where a: Display` records the bound
/// type variable, the trait name, and the trait's supplied arguments.
///
/// `trait_args` is empty for parameter-less traits (`where a: Display`)
/// and carries the supplied args for parameterized traits
/// (`where a: TryInto(Int)` yields `[TypeExpr::Named("Int")]`).
///
/// `trait_name_span` points at the trait-name identifier in source so
/// LSP rename / references / goto-def can land precisely on the trait
/// reference.
#[derive(Debug, Clone)]
pub struct WhereClause {
    pub type_param: Symbol,
    /// The trait's module qualifier: `where a: m.Describe`.
    pub trait_module: Option<Qualifier>,
    pub trait_name: Symbol,
    pub trait_args: Vec<TypeExpr>,
    pub trait_name_span: Span,
    /// What the trait name names; filled in by the resolver.
    pub trait_res: Option<Res>,
}

#[derive(Debug, Clone)]
pub struct FnDecl {
    pub name: Symbol,
    pub params: Vec<Param>,
    pub return_type: Option<TypeExpr>,
    pub where_clauses: Vec<WhereClause>,
    pub body: Expr,
    pub is_pub: bool,
    /// The span of the word `deep` of `deep fn name(...)`, which turns
    /// the recursion check off for the function's calls of the functions
    /// it calls back (`crate::typechecker::shape`); `None` for a function
    /// written without it. Only a top-level function has one.
    pub deep: Option<Span>,
    pub span: Span,
    /// Span of the declared name identifier itself (the `foo` in
    /// `fn foo(...)`). Distinct from `span`, which currently points at
    /// the leading `fn` keyword and is used for diagnostics / goto-def
    /// landing zones. The LSP rename / references / definition /
    /// document-highlight handlers need the *identifier* range so that
    /// rename edits replace the name and not the keyword. For
    /// synthesized FnDecls (recovery stubs, builtin trait signatures)
    /// this falls back to `span`.
    pub name_span: Span,
    /// True when this declaration was synthesized by parser error recovery
    /// (Option B: salvage the header and emit a stub so downstream references
    /// to `name` do not cascade into "undefined variable" errors). The body
    /// of a recovery stub is an empty/synthetic `Block` and must NOT be
    /// type-checked; at call sites, the stub's signature is trusted only
    /// enough to return a fresh type variable (no arity/arg-type cascade).
    pub is_recovery_stub: bool,
    /// True when this is an abstract trait method (signature only, no body).
    /// Set by the parser when no `{ block }` follows the method header.
    /// The `body` field still holds an `ExprKind::Unit` placeholder so the
    /// AST shape stays uniform, but downstream consumers (typechecker
    /// default-method synthesis, formatter) use this flag to distinguish
    /// abstract methods from methods that legitimately return unit via an
    /// explicit `{ }` body.
    pub is_signature_only: bool,
    /// Doc comment immediately preceding the decl token (or the `pub`
    /// keyword on a `pub fn`). Collected by the parser from `--` line
    /// comments and/or `{- ... -}` block comments that end on the line
    /// immediately above the declaration with no blank line in between.
    /// Multiple adjacent comment segments are concatenated with `\n`.
    /// LSP hover / completion / signature-help render this as Markdown.
    pub doc: Option<String>,
}

#[derive(Debug, Clone)]
pub enum TypeBody {
    Enum(Vec<EnumVariant>),
    Record(Vec<RecordField>),
    /// Type alias: `type Bytes = List(Int)` or `type Pair(a) = (a, a)`.
    /// The right-hand side is any TypeExpr the parser produces for fn
    /// parameter annotations. Aliases are transparent: every mention of
    /// the alias name reduces to the target's canonical form for
    /// typechecking, dispatch, and runtime. Parametric aliases bind their
    /// `params` in the target so `type Pair(a) = (a, a)` can be
    /// instantiated as `Pair(Int)` and substitute `a -> Int` in the
    /// target before canonicalisation.
    ///
    /// Phase D of the canonical type-equality refactor (see
    /// `src/types/canonical.rs` module doc) — the canonicaliser owns
    /// alias expansion via a global registry the typechecker populates
    /// on decl processing.
    Alias(TypeExpr),
}

#[derive(Debug, Clone)]
pub struct EnumVariant {
    pub name: Symbol,
    /// Span of the variant-name identifier itself (the `Circle` in
    /// `Circle(Int)`). Mirrors `FnDecl::name_span` / `TypeDecl::name_span`:
    /// LSP rename / references / goto-def need the name
    /// token's range, not the enclosing decl's `type`-keyword span —
    /// without it, renaming a variant from a usage site rewrote the
    /// `type` keyword.
    pub name_span: Span,
    pub fields: Vec<TypeExpr>,
}

#[derive(Debug, Clone)]
pub struct RecordField {
    pub name: Symbol,
    /// Span of the field-name identifier.
    pub name_span: Span,
    pub ty: TypeExpr,
}

#[derive(Debug, Clone)]
pub struct TypeDecl {
    pub name: Symbol,
    pub params: Vec<Symbol>,
    pub body: TypeBody,
    pub is_pub: bool,
    /// `pub opaque type`: other modules see the type, not what is in it.
    pub is_opaque: bool,
    pub span: Span,
    /// Span of the declared name identifier itself (the `Foo` in
    /// `type Foo { ... }`). Mirrors `FnDecl::name_span`; see that doc
    /// for the rationale (LSP rename / references need the name range,
    /// not the `type` keyword range).
    pub name_span: Span,
    /// Doc comment immediately preceding the decl token. See `FnDecl::doc`.
    pub doc: Option<String>,
}

/// A reference to a trait in a supertrait list: `Equal`,
/// `m.Describe`, `TryInto(Int)`. `span` is the span of
/// the trait name itself.
#[derive(Debug, Clone)]
pub struct TraitRef {
    pub module: Option<Qualifier>,
    pub name: Symbol,
    pub args: Vec<TypeExpr>,
    pub span: Span,
    /// What the name names; filled in by the resolver.
    pub res: Option<Res>,
}

impl TraitRef {
    /// The where-clause `type_param: <self>`.
    pub fn bound_on(self, type_param: Symbol) -> WhereClause {
        WhereClause {
            type_param,
            trait_module: self.module,
            trait_name: self.name,
            trait_args: self.args,
            trait_name_span: self.span,
            trait_res: self.res,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TraitDecl {
    pub name: Symbol,
    /// Span of the trait-name identifier (the `Foo` in
    /// `trait Foo { ... }`). Distinct from `span`, which points at the
    /// `trait` keyword. LSP rename / references / goto-def
    /// need the *identifier* range so rename edits replace the name and
    /// not the keyword. For synthesized TraitDecls (built-in trait
    /// signatures) this falls back to `span`.
    pub name_span: Span,
    /// Type parameters on the trait itself: `trait TryInto(b) { ... }`
    /// yields `[b]`. Each lowercase ident binds a fresh type variable
    /// that is in scope throughout the trait's method signatures.
    /// Empty for parameter-less traits (the common case).
    pub params: Vec<Symbol>,
    /// Supertrait references (e.g. `trait Ordered: Equal + Hash` yields
    /// `Equal` and `Hash`). Implementing this trait on a type requires
    /// the type to also implement every supertrait. Inside a
    /// `where a: Ordered` context, methods from supertraits are also
    /// callable on `a`. Parameterized supertraits carry type expressions
    /// that may reference the enclosing trait's own params:
    /// `trait Sub(a): Super(a)`. Each reference's span points at the
    /// supertrait-name identifier in source so LSP rename / references
    /// can edit the supertrait reference.
    pub supertraits: Vec<TraitRef>,
    /// Where bounds on the trait's own type parameters, e.g.
    /// `trait HashTable(k) where k: Hash + Equal { ... }`. Every impl
    /// is required to supply type args that satisfy each bound;
    /// verified at `register_trait_impl` time.
    pub param_where_clauses: Vec<WhereClause>,
    pub methods: Vec<FnDecl>,
    /// True for `pub trait`.
    pub is_pub: bool,
    pub span: Span,
    /// Doc comment immediately preceding the decl token. See `FnDecl::doc`.
    pub doc: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TraitImpl {
    /// The trait's module qualifier: `trait m.Describe for T`.
    pub trait_module: Option<Qualifier>,
    pub trait_name: Symbol,
    /// What the trait name names; filled in by the resolver.
    pub trait_res: Option<Res>,
    /// Span of the trait-name identifier in `trait <Name> for ...`.
    /// Used by LSP rename / references so cursor on the impl's trait
    /// reference resolves to the trait declaration.
    pub trait_name_span: Span,
    /// Arguments supplied to the trait at impl time:
    /// `trait TryInto(Int) for String { ... }` yields `[Int]`.
    /// Empty for traits declared without parameters.
    pub trait_args: Vec<TypeExpr>,
    /// The target's module qualifier: `trait Display for m.Pt`.
    pub target_module: Option<Qualifier>,
    /// Head symbol of the impl target. For `trait X for Box(a)` this is
    /// `Box`; for the bare-target form `trait X for Int` it is `Int`.
    /// Kept as a Symbol so method_table keys, qualified-name emission in
    /// the compiler, and coherence checks can reference the impl by head
    /// name without having to inspect the type arguments.
    pub target_type: Symbol,
    /// What the target's head names; filled in by the resolver.
    pub target_res: Option<Res>,
    /// Span of the target-type head-name identifier in `... for <Target>`
    /// (e.g. `Int` in `for Int`, `Box` in `for Box(a)`). Used by LSP
    /// rename / references on the impl-target reference.
    pub target_type_span: Span,
    /// Span of the impl's header up to its target type, arguments
    /// included (`trait Functor for Option(_)`): where a message about
    /// the header points.
    pub header_span: Span,
    /// Type arguments on the target, if any. `trait X for Box(a)` yields
    /// `[TypeExpr::Named("a")]`; the bare `trait X for Int` yields `[]`.
    /// Each lowercase `Named` entry binds a fresh type variable in the
    /// impl's methods' signatures and bodies via param_map; the lowercase
    /// convention matches fn-signature polymorphism elsewhere in silt.
    pub target_type_args: Vec<TypeExpr>,
    /// Lowercase type-variable names extracted from `target_type_args`
    /// (deduplicated, in source order). Populated by the parser during
    /// impl-header parsing. The typechecker pre-seeds each method's
    /// param_map with fresh TyVars keyed on these names so method bodies
    /// see `a` as a concrete (but polymorphic) tyvar instead of a lexical
    /// ident. Empty for the bare-target form.
    pub target_param_names: Vec<Symbol>,
    /// Impl-level `where` clauses on the target's type parameters, e.g.
    /// `trait Greet for Box(a) where a: Greet { ... }`. Each clause is
    /// `(type_var_name, trait_name)` — multi-trait bounds via `+` are
    /// flattened into separate entries sharing a type_var. Constraints
    /// here apply to every method in the impl, and the typechecker
    /// appends them to each method's scheme during register_trait_impl.
    /// The `where` clause syntax matches fn-decl syntax exactly,
    /// including multi-trait bounds via `+`.
    pub where_clauses: Vec<WhereClause>,
    pub methods: Vec<FnDecl>,
    pub span: Span,
    /// What the impl proves of its type from the predicates of its
    /// header: its trait's supertraits, the `where` clauses on the
    /// trait's parameters; written by the typechecker.
    pub evidence: crate::evidence::ImplEvidence,
    /// Its trait arguments, its key beside its trait and type
    /// (`crate::defs::ImplArgs`); written by the typechecker.
    pub args_key: crate::defs::ImplArgs,
    /// Its trait arguments as a message writes them (`(List(Int))`;
    /// nothing for a trait of no parameters), which name its dictionary;
    /// written by the typechecker.
    pub shown_args: String,
    /// Its type in full where it is an instance of a generic type,
    /// `Box(Int)` of `trait X for Box(Int)` (none for a type without
    /// parameters, or one over type variables, `Box(a)`): what `Self`
    /// is given as in a default body of its trait; written by the
    /// typechecker.
    pub instance: Option<Type>,
}

#[derive(Debug, Clone)]
pub enum ImportTarget {
    Module(Symbol),
    /// `import m.{ a, b }`: the module and each item with its own span.
    Items(Symbol, Vec<(Symbol, Span)>),
    /// `import m as a`: the module, the alias and the alias's span.
    Alias(Symbol, Symbol, Span),
}

impl ImportTarget {
    /// The module the import names.
    pub fn module(&self) -> Symbol {
        match self {
            ImportTarget::Module(module)
            | ImportTarget::Items(module, _)
            | ImportTarget::Alias(module, _, _) => *module,
        }
    }

    /// The import as `silt fmt` writes it behind `import`, on one
    /// line: `m`, `m as a`, `m.{ a, b }`, `m.{}`.
    pub fn written(&self) -> String {
        match self {
            ImportTarget::Module(module) => module.to_string(),
            ImportTarget::Items(module, items) if items.is_empty() => format!("{module}.{{}}"),
            ImportTarget::Items(module, items) => {
                let items: Vec<String> = items.iter().map(|(item, _)| item.to_string()).collect();
                format!("{module}.{{ {} }}", items.join(", "))
            }
            ImportTarget::Alias(module, alias, _) => format!("{module} as {alias}"),
        }
    }
}

/// The one order of a file's imports: the indices of `imports` in the
/// order `silt fmt` writes them in, which is the order the modules they
/// name are read, checked and initialised in (each after its own
/// imports, once). The order the imports are written in carries no
/// meaning.
///
/// The imports are sorted by their text (`m`, `m as a`, `m.{ a, b }`),
/// byte by byte; two that read the same (`import m.{ a }` written
/// twice is one binding, and both lines stay) keep their order. So
/// modules come in the order of their names, digits before capital
/// letters before `_` before small letters, and of one module the
/// plain import comes before the alias and the alias before the items
/// (an empty list, `m.{}`, behind the lists that name something).
pub(crate) fn import_order<'a>(imports: impl IntoIterator<Item = &'a ImportTarget>) -> Vec<usize> {
    let mut order: Vec<(String, usize)> = imports
        .into_iter()
        .enumerate()
        .map(|(index, import)| (import.written(), index))
        .collect();
    order.sort();
    order.into_iter().map(|(_, index)| index).collect()
}

/// The `import` declarations among `decls`, in their one order
/// ([`import_order`]).
pub(crate) fn imports_in_order(decls: &[Decl]) -> Vec<&Decl> {
    let imports: Vec<(&Decl, &ImportTarget)> = decls
        .iter()
        .filter_map(|decl| match decl {
            Decl::Import(target, _) => Some((decl, target)),
            _ => None,
        })
        .collect();
    import_order(imports.iter().map(|(_, target)| *target))
        .into_iter()
        .map(|at| imports[at].0)
        .collect()
}

/// The declarations of a file in the order `silt fmt` writes them: the
/// imports first, in their one order ([`imports_in_order`]), then the
/// others as they are written. Whoever asks which of two declarations
/// comes first asks here, so the answer does not depend on where the
/// import lines stand.
pub(crate) fn decls_as_formatted(decls: &[Decl]) -> Vec<&Decl> {
    let mut formatted = imports_in_order(decls);
    formatted.extend(
        decls
            .iter()
            .filter(|decl| !matches!(decl, Decl::Import(..))),
    );
    formatted
}

#[derive(Debug, Clone)]
pub enum Decl {
    Fn(FnDecl),
    Type(TypeDecl),
    Trait(TraitDecl),
    TraitImpl(TraitImpl),
    Import(ImportTarget, Span),
    Let {
        pattern: Pattern,
        ty: Option<TypeExpr>,
        value: Expr,
        is_pub: bool,
        span: Span,
        /// Doc comment immediately preceding the decl token. See `FnDecl::doc`.
        doc: Option<String>,
    },
}

impl Decl {
    /// The span of the declaration.
    pub(crate) fn span(&self) -> Span {
        match self {
            Decl::Fn(f) => f.span,
            Decl::Type(t) => t.span,
            Decl::Trait(t) => t.span,
            Decl::TraitImpl(i) => i.span,
            Decl::Import(_, span) | Decl::Let { span, .. } => *span,
        }
    }

    /// The declaration made public by the `pub` at `start`, whose line's
    /// doc comment, if it has one, is the declaration's.
    pub(crate) fn published(mut self, start: Span, doc: Option<String>) -> Decl {
        let (is_pub, span, own_doc) = match &mut self {
            Decl::Fn(f) => (&mut f.is_pub, &mut f.span, &mut f.doc),
            Decl::Type(t) => (&mut t.is_pub, &mut t.span, &mut t.doc),
            Decl::Trait(t) => (&mut t.is_pub, &mut t.span, &mut t.doc),
            Decl::Let {
                is_pub,
                span,
                doc: own,
                ..
            } => (is_pub, span, own),
            Decl::TraitImpl(_) | Decl::Import(..) => return self,
        };
        *is_pub = true;
        *span = start.to(*span);
        if doc.is_some() {
            *own_doc = doc;
        }
        self
    }
}

// ── Program ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct Program {
    pub decls: Vec<Decl>,
    /// The names that declarations which did not parse would have bound
    /// (a type and its variants, a trait, what an `import` brings, a
    /// `let`): they are declared, and what they mean is unknown, so a
    /// use of one is no error of its own. Empty for a text that parses.
    pub unknown: Vec<Symbol>,
    /// The impls refused at their header for a trait name in lower case
    /// (`trait shape for Box(a)`). The refusal is the error: a use of the
    /// trait for a type the impl would be for is not reported again.
    pub refused_impls: Vec<RefusedImpl>,
    pub statements: StatementMarks,
    /// For a REPL input: the evidence of predicates earlier inputs left
    /// to it (`crate::evidence::Evidence::Pending`), which it decided;
    /// written by the typechecker.
    pub late_evidence: Vec<(crate::evidence::Late, crate::evidence::Evidence)>,
    /// The definitions that take dictionaries, by the span that names
    /// them (`crate::evidence::Evidence::Param`), with what they take;
    /// written by the typechecker.
    pub dict_owners: Vec<(Span, crate::evidence::Shape)>,
    /// Each name a `let` general in a bound binds with a pattern of
    /// several names, by the span of the name in the pattern: the place
    /// of each of the name's bounds among those of the `let`'s value;
    /// written by the typechecker.
    pub pattern_lets: Vec<(Span, Vec<u16>)>,
    /// Each parameter with no annotation that holds a type (`t` of `fn
    /// f(t) { List(t).mk(s) }`), by the span of its name: the type
    /// variable it holds; written by the typechecker.
    pub held_types: Vec<(Span, Type)>,
    /// For a REPL input: what its own code would run with a dictionary
    /// no type decides (`list.sum([])`), refused when the input is run,
    /// not when only its type is asked (`:type`); written by the
    /// typechecker.
    pub run_refusals: Vec<crate::diagnostic::Diagnostic>,
}

/// What the parser saw of statements that the tree does not hold.
#[derive(Debug, Clone, Default)]
pub struct StatementMarks {
    /// The statements that start with a parenthesis: the span of the
    /// statement's expression, which starts behind its own parentheses
    /// (`(a + 1) * 2`, `(f)()`, `((a))`), and the statement's extent,
    /// from its first token to its last.
    pub parenthesised: Vec<(Span, Span)>,
}

// ── Walking the tree ─────────────────────────────────────────────────
//
// The one listing of what is inside each form: a pass that only needs
// "every expression", "every pattern" or "every name a pattern binds"
// walks the tree with these and matches on the forms it cares about,
// so a new form is added here and nowhere else. Each listing is an
// exhaustive match: a new variant does not compile until it is listed.

/// A node directly inside an expression: an expression or a pattern.
#[derive(Clone, Copy)]
pub(crate) enum Node<E, P> {
    Expr(E),
    Pattern(P),
}

pub(crate) type Child<'a> = Node<&'a Expr, &'a Pattern>;

/// A node directly inside an expression, to change it.
type ChildMut<'a> = Node<&'a mut Expr, &'a mut Pattern>;

/// The one listing of the nodes directly inside the expression `$expr`,
/// in source order: each is given to `$f` as a `$child`, until `$f`
/// breaks. `$($mut)?` makes it the listing that changes them.
macro_rules! each_node {
    ($expr:expr, $child:ident, $f:ident $(, $mut:tt)?) => {{
        match & $($mut)? $expr.kind {
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Bool(_)
            | ExprKind::StringLit(_)
            | ExprKind::Ident(_)
            | ExprKind::Unit
            | ExprKind::Return(None) => {}
            ExprKind::StringInterp(parts) => {
                for part in parts {
                    if let StringPart::Expr(e) = part {
                        $f($child::Expr(e))?;
                    }
                }
            }
            ExprKind::List(elems) => {
                for elem in elems {
                    match elem {
                        ListElem::Single(e) | ListElem::Spread(e) => $f($child::Expr(e))?,
                    }
                }
            }
            ExprKind::Map(entries) => {
                for (k, v) in entries {
                    $f($child::Expr(k))?;
                    $f($child::Expr(v))?;
                }
            }
            ExprKind::SetLit(elems) | ExprKind::Tuple(elems) => {
                for e in elems {
                    $f($child::Expr(e))?;
                }
            }
            ExprKind::FieldAccess(e, ..)
            | ExprKind::Unary(_, e)
            | ExprKind::QuestionMark(e)
            | ExprKind::Ascription(e, _)
            | ExprKind::Return(Some(e)) => $f($child::Expr(e))?,
            ExprKind::Binary(l, _, r) | ExprKind::Pipe(l, r) | ExprKind::Range(l, r) => {
                $f($child::Expr(l))?;
                $f($child::Expr(r))?;
            }
            ExprKind::Call(callee, args) => {
                $f($child::Expr(callee))?;
                for e in args {
                    $f($child::Expr(e))?;
                }
            }
            ExprKind::Lambda { params, body } => {
                for param in params {
                    $f($child::Pattern(& $($mut)? param.pattern))?;
                }
                $f($child::Expr(body))?;
            }
            ExprKind::RecordCreate { fields, .. } => {
                for (_, e) in fields {
                    $f($child::Expr(e))?;
                }
            }
            ExprKind::RecordUpdate { expr, fields, .. } => {
                $f($child::Expr(expr))?;
                for (_, e) in fields {
                    $f($child::Expr(e))?;
                }
            }
            ExprKind::Match { expr, arms } => {
                if let Some(e) = expr {
                    $f($child::Expr(e))?;
                }
                for arm in arms {
                    $f($child::Pattern(& $($mut)? arm.pattern))?;
                    if let Some(guard) = & $($mut)? arm.guard {
                        $f($child::Expr(guard))?;
                    }
                    $f($child::Expr(& $($mut)? arm.body))?;
                }
            }
            ExprKind::Block(stmts) => {
                for stmt in stmts {
                    match stmt {
                        Stmt::Let { pattern, value, .. } => {
                            $f($child::Pattern(pattern))?;
                            $f($child::Expr(value))?;
                        }
                        Stmt::When {
                            pattern,
                            expr,
                            else_body,
                        } => {
                            $f($child::Pattern(pattern))?;
                            $f($child::Expr(expr))?;
                            $f($child::Expr(else_body))?;
                        }
                        Stmt::WhenBool {
                            condition,
                            else_body,
                        } => {
                            $f($child::Expr(condition))?;
                            $f($child::Expr(else_body))?;
                        }
                        Stmt::Expr(e) => $f($child::Expr(e))?,
                    }
                }
            }
        }
        ControlFlow::Continue(())
    }};
}

impl Expr {
    /// Whether initialising a `let` with `self` runs no code, the value
    /// restriction's syntactic values: a literal, a name, a closure, `as`
    /// of one (`({ x -> x } as Fn(a) -> a)` is the closure), a name
    /// through its module, enum, trait or type (`m.f`, `Color.Red`,
    /// `Greet.greet`, `Box.default`, an alias's too), and a tuple, list,
    /// record, map, set or variant (`Some(1)`) of them. Each name it reads
    /// outside closures, and each variant it applies, goes to `read`.
    /// Told from the definitions `defs`; the builtin environment, which
    /// has none, knows the builtins' and applies no variant.
    pub(crate) fn is_syntactic_value(
        &self,
        defs: Option<&crate::defs::DefTable>,
        read: &mut impl FnMut(Option<Res>),
    ) -> bool {
        use crate::defs::DefKind;
        let kind = |res: Option<Res>| match (res, defs) {
            (Some(Res::Def(id)), Some(defs)) => Some(defs.get(id).kind),
            (Some(Res::Def(id)), None) => {
                crate::typechecker::names::builtin_def(id).map(|d| d.kind)
            }
            _ => None,
        };
        match &self.kind {
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Bool(_)
            | ExprKind::StringLit(..)
            | ExprKind::Unit
            | ExprKind::Lambda { .. } => true,
            ExprKind::Ident(_) => {
                read(self.res);
                true
            }
            ExprKind::Ascription(inner, _) => inner.is_syntactic_value(defs, read),
            ExprKind::FieldAccess(obj, ..) => {
                read(self.res);
                matches!(self.res, Some(Res::Def(_)))
                    || matches!(
                        kind(obj.res),
                        Some(DefKind::Trait(_) | DefKind::Type(_) | DefKind::TypeAlias)
                    )
            }
            ExprKind::Tuple(elems) | ExprKind::SetLit(elems) => {
                elems.iter().all(|e| e.is_syntactic_value(defs, read))
            }
            ExprKind::List(elems) => elems.iter().all(|e| match e {
                ListElem::Single(e) => e.is_syntactic_value(defs, read),
                ListElem::Spread(_) => false,
            }),
            ExprKind::RecordCreate { fields, .. } => {
                fields.iter().all(|(_, e)| e.is_syntactic_value(defs, read))
            }
            ExprKind::Map(entries) => entries
                .iter()
                .all(|(k, v)| k.is_syntactic_value(defs, read) && v.is_syntactic_value(defs, read)),
            ExprKind::Call(callee, args) => {
                defs.is_some() && matches!(kind(callee.res), Some(DefKind::Variant { .. })) && {
                    read(callee.res);
                    args.iter().all(|e| e.is_syntactic_value(defs, read))
                }
            }
            _ => false,
        }
    }

    /// Call `f` with each node directly inside `self`, in source order,
    /// until it breaks: the subexpressions, and the patterns of a
    /// closure's parameters, of a `match` arm, of a `let` and a `when`.
    pub(crate) fn try_for_each_node<'a, B>(
        &'a self,
        f: &mut impl FnMut(Child<'a>) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        each_node!(self, Child, f)
    }

    /// Call `f` with each expression directly inside `self`, in source
    /// order.
    pub(crate) fn for_each_child<'a>(&'a self, mut f: impl FnMut(&'a Expr)) {
        let _ = self.try_for_each_node(&mut |child| {
            if let Child::Expr(e) = child {
                f(e);
            }
            ControlFlow::<()>::Continue(())
        });
    }

    /// Whether `f` holds of an expression directly inside `self` (the
    /// first one it holds of ends the walk).
    pub(crate) fn any_child<'a>(&'a self, mut f: impl FnMut(&'a Expr) -> bool) -> bool {
        self.try_for_each_node(&mut |child| match child {
            Child::Expr(e) if f(e) => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        })
        .is_break()
    }

    /// Call `f` with `self` and with every expression inside it, each
    /// before the ones inside it.
    pub(crate) fn for_each_expr<'a>(&'a self, f: &mut impl FnMut(&'a Expr)) {
        f(self);
        self.for_each_child(|child| child.for_each_expr(f));
    }

    /// Whether `f` holds of `self` or of an expression inside it.
    pub(crate) fn any_expr<'a>(&'a self, f: &mut impl FnMut(&'a Expr) -> bool) -> bool {
        f(self) || self.any_child(|child| child.any_expr(f))
    }

    /// Call `f` with each expression directly inside `self`, in source
    /// order, to change it: the expressions [`Expr::for_each_child`]
    /// visits.
    pub(crate) fn for_each_child_mut(&mut self, mut f: impl FnMut(&mut Expr)) {
        let _ = self.try_for_each_node_mut(&mut |child| {
            if let ChildMut::Expr(e) = child {
                f(e);
            }
            ControlFlow::<()>::Continue(())
        });
    }

    fn try_for_each_node_mut<'a, B>(
        &'a mut self,
        f: &mut impl FnMut(ChildMut<'a>) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        each_node!(self, ChildMut, f, mut)
    }

    /// Call `f` with `self` and with every expression inside it, each
    /// before the ones inside it, to change it.
    pub(crate) fn for_each_expr_mut(&mut self, f: &mut impl FnMut(&mut Expr)) {
        f(self);
        self.for_each_child_mut(|child| child.for_each_expr_mut(f));
    }
}

impl Pattern {
    /// Call `f` with each pattern directly inside `self`, in source
    /// order, until it breaks: every alternative of an or-pattern, the
    /// rest of a list pattern after its elements.
    pub(crate) fn try_for_each_child<'a, B>(
        &'a self,
        f: &mut impl FnMut(&'a Pattern) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        match &self.kind {
            PatternKind::Wildcard
            | PatternKind::Ident(_)
            | PatternKind::Int(_)
            | PatternKind::Float(_)
            | PatternKind::Bool(_)
            | PatternKind::StringLit(_)
            | PatternKind::Range(..)
            | PatternKind::FloatRange(..)
            | PatternKind::Pin(..) => ControlFlow::Continue(()),
            PatternKind::Tuple(ps)
            | PatternKind::Or(ps)
            | PatternKind::Constructor { args: ps, .. } => ps.iter().try_for_each(f),
            PatternKind::Record { fields, .. } => fields
                .iter()
                .filter_map(|(_, _, p)| p.as_ref())
                .try_for_each(f),
            PatternKind::List(elems, rest) => elems.iter().chain(rest.as_deref()).try_for_each(f),
            PatternKind::Map(entries) => entries.iter().try_for_each(|(_, _, p)| f(p)),
            PatternKind::As { pattern, .. } => f(pattern),
        }
    }

    /// Call `f` with each pattern directly inside `self`, in source order.
    pub(crate) fn for_each_child<'a>(&'a self, mut f: impl FnMut(&'a Pattern)) {
        let _ = self.try_for_each_child(&mut |p| {
            f(p);
            ControlFlow::<()>::Continue(())
        });
    }

    /// Whether `f` holds of a pattern directly inside `self`.
    pub(crate) fn any_child<'a>(&'a self, mut f: impl FnMut(&'a Pattern) -> bool) -> bool {
        self.try_for_each_child(&mut |p| match f(p) {
            true => ControlFlow::Break(()),
            false => ControlFlow::Continue(()),
        })
        .is_break()
    }

    /// Call `f` with each name `self` binds, in source order: the name,
    /// the span of the name, and the pattern that binds it (the name
    /// itself, or the record pattern of a shorthand field `{ x }`). The
    /// alternatives of an or-pattern bind the same names: they are those
    /// of the first.
    pub(crate) fn for_each_binder<'a>(&'a self, f: &mut impl FnMut(Symbol, Span, &'a Pattern)) {
        match &self.kind {
            PatternKind::Ident(name) => f(*name, self.span, self),
            PatternKind::Record { fields, .. } => {
                for (field, field_span, sub) in fields {
                    match sub {
                        Some(sub) => sub.for_each_binder(f),
                        None => f(*field, *field_span, self),
                    }
                }
            }
            PatternKind::Or(alts) => {
                if let Some(first) = alts.first() {
                    first.for_each_binder(f);
                }
            }
            PatternKind::As {
                pattern,
                name,
                name_span,
            } => {
                pattern.for_each_binder(f);
                f(*name, *name_span, self);
            }
            _ => self.for_each_child(|child| child.for_each_binder(f)),
        }
    }

    /// The names `self` binds, with the span of each, in source order.
    pub(crate) fn binders(&self) -> Vec<(Symbol, Span)> {
        let mut out = Vec::new();
        self.for_each_binder(&mut |name, span, _| out.push((name, span)));
        out
    }

    /// The names `self` binds, in source order.
    pub(crate) fn binder_names(&self) -> Vec<Symbol> {
        let mut out = Vec::new();
        self.for_each_binder(&mut |name, _, _| out.push(name));
        out
    }

    /// Whether `self`, or any alternative of an or-pattern in it, binds a
    /// name.
    pub(crate) fn binds_any(&self) -> bool {
        match &self.kind {
            PatternKind::Ident(_) | PatternKind::As { .. } => true,
            PatternKind::Record { fields, .. } if fields.iter().any(|(_, _, p)| p.is_none()) => {
                true
            }
            _ => self.any_child(Pattern::binds_any),
        }
    }
}

#[cfg(test)]
mod walk_tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;
    use crate::source::FileId;

    /// The name of each form, by an exhaustive match: a new form does not
    /// compile here until it is named, and then fails the test below
    /// until the program there writes it.
    fn form(kind: &ExprKind) -> &'static str {
        match kind {
            ExprKind::Int(_) => "Int",
            ExprKind::Float(_) => "Float",
            ExprKind::Bool(_) => "Bool",
            ExprKind::StringLit(_) => "StringLit",
            ExprKind::StringInterp(_) => "StringInterp",
            ExprKind::List(_) => "List",
            ExprKind::Map(_) => "Map",
            ExprKind::SetLit(_) => "SetLit",
            ExprKind::Tuple(_) => "Tuple",
            ExprKind::Ident(_) => "Ident",
            ExprKind::FieldAccess(..) => "FieldAccess",
            ExprKind::Binary(..) => "Binary",
            ExprKind::Unary(..) => "Unary",
            ExprKind::Pipe(..) => "Pipe",
            ExprKind::Range(..) => "Range",
            ExprKind::QuestionMark(_) => "QuestionMark",
            ExprKind::Ascription(..) => "Ascription",
            ExprKind::Call(..) => "Call",
            ExprKind::Lambda { .. } => "Lambda",
            ExprKind::RecordCreate { .. } => "RecordCreate",
            ExprKind::RecordUpdate { .. } => "RecordUpdate",
            ExprKind::Match { .. } => "Match",
            ExprKind::Return(_) => "Return",
            ExprKind::Block(_) => "Block",
            ExprKind::Unit => "Unit",
        }
    }

    const ALL_FORMS: &[&str] = &[
        "Int",
        "Float",
        "Bool",
        "StringLit",
        "StringInterp",
        "List",
        "Map",
        "SetLit",
        "Tuple",
        "Ident",
        "FieldAccess",
        "Binary",
        "Unary",
        "Pipe",
        "Range",
        "QuestionMark",
        "Ascription",
        "Call",
        "Lambda",
        "RecordCreate",
        "RecordUpdate",
        "Match",
        "Return",
        "Block",
        "Unit",
    ];

    /// A program that writes every form of expression, every statement,
    /// and every form inside another.
    const EVERY_FORM: &str = r#"
type P { x: Int, y: Int }
fn f(r: Result(Int, String)) -> Result(Int, String) {
  let v = r?
  let t = (v, 1.5, true, "s", "i{v}", ())
  let xs = [1, ..[2, 3]]
  let m = #{ "k": -v }
  let s = #[1, 2]
  let p = P { x: v + 1, y: 2 }
  let q = p.{ x: 3 }
  let g = { a: Int -> a * 2 }
  when let Ok(w) = r else { return Err("no") }
  when v > 0 else { return Ok(0) }
  let n = match v >= 3 {
    true -> v
    false -> 0
  }
  let k = match q {
    P { x, .. } when x > 0 -> x
    _ -> 0
  }
  let z = 1..3
  let c = v |> g
  Ok(p.x + w + n + k + (c as Int) + xs.length() + q.y)
}
"#;

    fn program() -> Program {
        let lexed = (Lexer::new(FileId::default(), EVERY_FORM)
            .tokenize()
            .checked())
        .expect("the program lexes");
        Parser::new(lexed, EVERY_FORM)
            .parse_program()
            .expect("the program parses")
    }

    #[test]
    fn the_shared_and_the_mutable_walk_visit_the_same_expressions_in_one_order() {
        let mut program = program();
        let mut shared = Vec::new();
        for decl in &program.decls {
            if let Decl::Fn(f) = decl {
                f.body
                    .for_each_expr(&mut |e| shared.push((form(&e.kind), e.span)));
            }
        }
        let mut mutable = Vec::new();
        for decl in &mut program.decls {
            if let Decl::Fn(f) = decl {
                f.body
                    .for_each_expr_mut(&mut |e| mutable.push((form(&e.kind), e.span)));
            }
        }
        assert_eq!(shared, mutable);
        for name in ALL_FORMS {
            assert!(
                shared.iter().any(|(form, _)| form == name),
                "the program writes no `{name}`, or a walk does not reach it"
            );
        }
        // The shared walk reaches the patterns of a closure, an arm, a
        // `let` and a `when`, in source order.
        let mut patterns = 0;
        if let Some(Decl::Fn(f)) = program.decls.iter().find(|d| matches!(d, Decl::Fn(_))) {
            fn count(e: &Expr, n: &mut usize) {
                let _ = e.try_for_each_node(&mut |child| {
                    match child {
                        Child::Expr(e) => count(e, n),
                        Child::Pattern(_) => *n += 1,
                    }
                    ControlFlow::<()>::Continue(())
                });
            }
            count(&f.body, &mut patterns);
        }
        // 12 lets, 1 `when let`, 1 closure parameter, 4 match arms.
        assert_eq!(patterns, 12 + 1 + 1 + 4);
    }
}

#[cfg(test)]
mod import_order_tests {
    use super::{ImportTarget, import_order};
    use crate::intern::intern;
    use crate::source::Span;

    /// The imports `written`, each `m`, `m as a`, `m.{ a, b }` or
    /// `m.{}`, in their one order.
    fn ordered(written: &[&str]) -> Vec<String> {
        let imports: Vec<ImportTarget> = written
            .iter()
            .map(|import| {
                if let Some((module, alias)) = import.split_once(" as ") {
                    ImportTarget::Alias(intern(module), intern(alias), Span::BUILTIN)
                } else if let Some(module) = import.strip_suffix(".{}") {
                    ImportTarget::Items(intern(module), Vec::new())
                } else if let Some((module, items)) = import.split_once(".{ ") {
                    let items = items.trim_end_matches(" }").split(", ");
                    ImportTarget::Items(
                        intern(module),
                        items.map(|item| (intern(item), Span::BUILTIN)).collect(),
                    )
                } else {
                    ImportTarget::Module(intern(import))
                }
            })
            .collect();
        import_order(&imports)
            .into_iter()
            .map(|at| written[at].to_string())
            .collect()
    }

    /// Modules come in the order of their names, byte by byte, whatever
    /// the form of the import and whatever order they are written in.
    #[test]
    fn modules_come_in_the_order_of_their_names() {
        assert_eq!(ordered(&["c", "a", "b"]), ["a", "b", "c"]);
        assert_eq!(ordered(&["b", "c", "a"]), ordered(&["a", "c", "b"]));
        assert_eq!(
            ordered(&["c.{ x }", "list", "b as z", "a"]),
            ["a", "b as z", "c.{ x }", "list"]
        );
        // Digits, capital letters, `_`, small letters.
        assert_eq!(
            ordered(&["b", "_b", "B", "b2", "a9", "a"]),
            ["B", "_b", "a", "a9", "b", "b2"]
        );
        // A name that begins with another's comes behind every form of
        // the other.
        assert_eq!(
            ordered(&["ab", "a.{ x }", "a_b", "a as z", "a2", "a"]),
            ["a", "a as z", "a.{ x }", "a2", "a_b", "ab"]
        );
    }

    /// Of one module the plain import comes first, then the alias, then
    /// the items.
    #[test]
    fn the_forms_of_one_module_have_an_order() {
        assert_eq!(
            ordered(&["a.{ y }", "a.{ x }", "a as z", "a", "a as b"]),
            ["a", "a as b", "a as z", "a.{ x }", "a.{ y }"]
        );
        assert_eq!(import_order(&[]), Vec::<usize>::new());
    }

    /// The key is the text `silt fmt` writes: an empty list is `b.{}`,
    /// without a space, which comes behind `b.{ fb }`.
    #[test]
    fn an_empty_list_of_items_is_ordered_as_it_is_written() {
        assert_eq!(
            ordered(&["b.{}", "b.{ fb }", "b as z", "b2", "b"]),
            ["b", "b as z", "b.{ fb }", "b.{}", "b2"]
        );
    }

    /// Two imports that read the same keep their order: the item form
    /// written twice is one binding, and `silt fmt` keeps both lines.
    #[test]
    fn two_imports_that_read_the_same_keep_their_order() {
        let items = || ImportTarget::Items(intern("a"), vec![(intern("fa"), Span::BUILTIN)]);
        let twice = [items(), ImportTarget::Module(intern("a")), items()];
        assert_eq!(import_order(&twice), [1, 0, 2]);
    }
}
