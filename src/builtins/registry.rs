//! The builtin registry: every builtin module as rows.
//!
//! A builtin function is a [`Row`]: its signature as silt text (`fn
//! trim(s: String) -> String`), a one-line summary, and what a call
//! runs: a Rust function of the arguments as Rust types
//! (`builtins::typed`).
//! A builtin module ([`Module`]) is its rows, the types it declares (silt
//! `pub type` text) and its reference page (`docs/stdlib/*.md`). The
//! modules are listed in `registry/modules.rs`, one `module!` each.
//!
//! Everything else that knows the builtins reads it here:
//!
//! - the checker's builtin environment parses each module's text
//!   (`Module::text`) and elaborates it as it elaborates a host
//!   module's signatures, so parameter names, `where` bounds and type
//!   declarations come from the one string;
//! - the resolver's builtin definitions, the run time's builtin types
//!   and the lists of `crate::module` are the names of the rows and of
//!   the declared types;
//! - completion, hover and signature help show the signatures and the
//!   reference pages, and the generated parts of the pages (each
//!   module's summary table, each function's signature block) are
//!   written from the rows ([`docs::render_page`]);
//! - a call of a builtin carries its row's number ([`BuiltinId`]),
//!   which the compiler took from the row it names, and runs the row's
//!   body; a builtin function as a value is that number.
//!
//! A module of a cargo feature that is not built keeps its rows; the
//! checker does not enter them, and `import` of the module is an error
//! that names the feature.

pub mod decoding;
#[cfg(any(feature = "lsp", feature = "repl", test, feature = "test-hooks"))]
pub mod docs;
mod modules;

pub(crate) use decoding::Decoding;

use std::collections::HashMap;
use std::sync::OnceLock;

use super::typed::TypedCall;
use crate::ast::{self, Decl, ParamKind, PatternKind, TypeBody};
use crate::defs::BuiltinId;
use crate::intern::resolve;
use crate::lexer::Lexer;
use crate::parser::Parser;
use crate::source::FileId;
use crate::value::Value;
use crate::vm::{Step, Vm, VmError};

/// The text of a variant of a module's error enum, by the variant's
/// name and its fields: `None` if they are no variant of it.
pub(crate) type ErrorText = fn(&str, &[Value]) -> Option<String>;

/// The text of the variant `tag` with `fields` of a module's error enum
/// whose variants read as `texts` says: the variant's template, with the
/// text of field `i` (a String as it is, an Int in digits) for each
/// `{i}`. `None` if they are no variant of it.
pub(crate) fn shown(tag: &str, fields: &[Value], texts: &[(&str, &str)]) -> Option<String> {
    let (_, template) = texts.iter().find(|(name, _)| *name == tag)?;
    let fields = fields.iter().map(|field| match field {
        Value::String(text, _) => Some(text.to_string()),
        Value::Int(n) => Some(n.to_string()),
        _ => None,
    });
    let fields: Vec<String> = fields.collect::<Option<_>>()?;
    let (mut text, mut rest, mut used) = (String::new(), *template, 0);
    while let Some((before, after)) = rest.split_once('{') {
        let (at, after) = after.split_once('}')?;
        text.push_str(before);
        text.push_str(fields.get(at.parse::<usize>().ok()?)?);
        (rest, used) = (after, used + 1);
    }
    text.push_str(rest);
    (used == fields.len()).then_some(text)
}

/// What a row is at run time.
pub(crate) enum Body {
    /// A function: its typed body.
    Typed(TypedCall),
    /// A constant (`math.pi`).
    Const(Value),
    /// A row of a feature that is not built.
    Off,
}

impl std::fmt::Display for BuiltinId {
    /// The row's name as a program calls it: `list.map`, `println`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match registry().builtin(*self) {
            Some(row) => f.write_str(&row.qualified()),
            None => write!(f, "{}", self.0),
        }
    }
}

/// One builtin function or constant.
pub struct Row {
    /// A function's header, `fn trim(s: String) -> String`, read by the
    /// checker like a module's `pub fn`; a constant's name and type,
    /// `pi: Float`.
    pub signature: &'static str,
    /// One line that says what it does: the description column of the
    /// module's summary table. (The docs module reads it.)
    #[cfg_attr(
        not(any(feature = "lsp", feature = "repl", feature = "test-hooks")),
        allow(dead_code)
    )]
    pub summary: &'static str,
    /// The name, from the signature.
    pub name: &'static str,
    /// The module the row is of.
    pub module: &'static str,
    /// A function's parameter names, from the signature (`a` for a
    /// `type a` parameter). Empty for a constant.
    pub params: Vec<&'static str>,
    /// The number of dictionaries a call passes before the arguments:
    /// one for each bound of a trait whose impls are passed
    /// (`list.traverse`'s `where m: Applicative`).
    pub dicts: usize,
    /// Whether one of those dictionaries can be of an impl a program
    /// writes: a bound of a trait of type constructors (`where m:
    /// Applicative`), whose methods the row calls. (Number's impls are
    /// all builtin.)
    pub(crate) program_dicts: bool,
    /// The cargo feature the row needs beyond its module's, if any.
    pub feature: Option<&'static str>,
    /// Whether the row's feature and its module's are built.
    pub enabled: bool,
    /// What a decoding builtin decodes into: the type its last
    /// argument names.
    pub decoding: Option<Decoding>,
    /// What a writing builtin writes so that the decoder of `decoding`
    /// reads it back: the elements of the list its first argument is
    /// (`csv.stringify(rows)`). Their type is checked as that decoder's
    /// type argument is.
    pub writes: Option<Decoding>,
    /// Whether the row runs a statement: its third argument is the
    /// statement's parameters, a tuple.
    pub statement: bool,
    /// Whether the row's first argument is a connection: a `PgPool` or
    /// a `PgTx`, whose type is a variable in its signature.
    pub connection: bool,
    /// Whether the row changes the collection it is given in place where
    /// the call's argument alone holds it (`map.set`): the reading ahead
    /// lets go of the frame's copy of it before the call
    /// (`bytecode::ahead::puts`).
    pub(crate) in_place: bool,
    pub id: BuiltinId,
    pub(crate) body: Body,
}

impl Row {
    pub(crate) fn is_constant(&self) -> bool {
        !self.signature.starts_with("fn ")
    }

    /// Whether a call runs code a program writes: a decoder decodes with
    /// the `json.Decode` impls of the type it decodes into and of its
    /// fields' types, and a row bounded by a trait of type constructors
    /// (`list.sequence`) calls the methods of the impl it is passed.
    pub(crate) fn runs_program_impls(&self) -> bool {
        self.decoding.is_some() || self.program_dicts
    }

    /// The number of values a call passes: the dictionaries, then the
    /// arguments.
    pub(crate) fn arity(&self) -> usize {
        self.dicts + self.params.len()
    }

    /// The signature as a call site shows it, `fn string.trim(s: String)
    /// -> String`; with the module `""`, as the prelude's, `fn
    /// println(value: a) -> () where a: Display`; and where each
    /// parameter is in it (byte offsets). Its module's names are written
    /// with the module (`json.Value`, [`docs::signature`]). `None` for a
    /// constant.
    #[cfg(any(feature = "lsp", feature = "repl", test, feature = "test-hooks"))]
    pub(crate) fn qualified_signature(&self, module: &str) -> Option<(String, Vec<[u32; 2]>)> {
        if self.is_constant() {
            return None;
        }
        let program = parse(&self.header());
        let Some(Decl::Fn(f)) = program.decls.first() else {
            return None;
        };
        let prefix = match module {
            "" => "fn ".to_string(),
            module => format!("fn {module}."),
        };
        let q = registry().module(self.module).map(docs::Qualify::of);
        Some(docs::signature(&prefix, f, q.as_ref()))
    }

    /// The row's name as a program calls it: `list.map`; the bare name
    /// of a function of the prelude (`println`).
    pub fn qualified(&self) -> String {
        match self.module {
            "" => self.name.to_string(),
            module => format!("{module}.{}", self.name),
        }
    }

    /// The row as a value: a constant's value, a function.
    pub fn value(&self) -> Value {
        match &self.body {
            Body::Const(value) => value.clone(),
            _ => Value::BuiltinFn(self.id),
        }
    }

    /// Call the row with the values of the VM's stack from the slot `at`
    /// on as its arguments ([`TypedCall`]). (Inlined into `Vm::enter_row`:
    /// see `catch_builtin_panic`.)
    #[inline(always)]
    pub(crate) fn call(&self, vm: &mut Vm, at: usize) -> Result<Step, Box<VmError>> {
        match &self.body {
            Body::Typed(call) => call(vm, at).unwrap_or_else(|| {
                let args = vm.stack.get(at..).unwrap_or_default();
                Err(Box::new(self.misfit(args)))
            }),
            Body::Const(_) | Body::Off => Err(Box::new(VmError::new(format!(
                "{} is not a function",
                self.qualified()
            )))),
        }
    }

    /// The error of a call whose arguments are not the row's: not as
    /// many, or one of another kind than its parameter's type. It is
    /// the one such error of every builtin, and no checked program
    /// meets it: the checker read the same signature.
    #[cold]
    #[inline(never)]
    fn misfit(&self, args: &[Value]) -> VmError {
        let params = self
            .signature
            .find('(')
            .zip(self.signature.rfind(") ->"))
            .map_or("()", |(open, close)| &self.signature[open..=close]);
        let kinds: Vec<&str> = args.iter().map(Value::kind).collect();
        VmError::type_confusion(format!(
            "{} takes {params}, but was called with ({})",
            self.qualified(),
            kinds.join(", ")
        ))
    }

    /// The row as the checker reads it: a function's header; for a
    /// constant, a function of no parameters that returns its type.
    fn header(&self) -> String {
        match self.signature.split_once(": ") {
            Some((name, ty)) if self.is_constant() => format!("fn {name}() -> {ty}"),
            _ => self.signature.to_string(),
        }
    }
}

/// A row as a `module!` lists it, before its module is known.
pub(crate) struct RowSpec {
    signature: &'static str,
    summary: &'static str,
    /// The typed body of a function row that has one.
    typed: Option<TypedCall>,
    constant: Option<Value>,
    feature: Option<(&'static str, bool)>,
    decoding: Option<Decoding>,
    writes: Option<Decoding>,
    statement: bool,
    connection: bool,
    in_place: bool,
}

/// A function row with its typed body (see [`super::typed`]).
fn f(signature: &'static str, summary: &'static str, body: TypedCall) -> RowSpec {
    RowSpec {
        typed: Some(body),
        ..off(signature, summary)
    }
}

/// A function row of a feature that is not built: no body.
fn off(signature: &'static str, summary: &'static str) -> RowSpec {
    RowSpec {
        signature,
        summary,
        typed: None,
        constant: None,
        feature: None,
        decoding: None,
        writes: None,
        statement: false,
        connection: false,
        in_place: false,
    }
}

/// The value of a constant row: a Float or an Int.
trait Constant {
    fn value(self) -> Value;
}

impl Constant for f64 {
    fn value(self) -> Value {
        Value::Float(
            crate::value::Float::new(self).expect("a constant of the registry is a finite number"),
        )
    }
}

impl Constant for i64 {
    fn value(self) -> Value {
        Value::Int(self)
    }
}

/// A constant row, `name: Type`, with its value.
fn k(signature: &'static str, summary: &'static str, value: impl Constant) -> RowSpec {
    RowSpec {
        constant: Some(value.value()),
        ..off(signature, summary)
    }
}

impl RowSpec {
    /// The row needs the cargo feature `name`, which is built or not:
    /// `.feature("tcp-tls", cfg!(feature = "tcp-tls"))`.
    fn feature(mut self, name: &'static str, built: bool) -> RowSpec {
        self.feature = Some((name, built));
        self
    }

    /// The row decodes into the type its last argument names, as
    /// `decoding` says.
    fn decodes(mut self, decoding: Decoding) -> RowSpec {
        self.decoding = Some(decoding);
        self
    }

    /// The row writes the elements of the list its first argument is, so
    /// that a decoder of `decoding` reads them back.
    fn writes(mut self, decoding: Decoding) -> RowSpec {
        self.writes = Some(decoding);
        self
    }

    /// The row runs a statement whose parameters are its third argument.
    fn statement(mut self) -> RowSpec {
        self.statement = true;
        self
    }

    /// The row's first argument is a connection, a pool or a
    /// transaction.
    fn connection(mut self) -> RowSpec {
        self.connection = true;
        self
    }

    /// The row changes the collection it is given in place where the
    /// call's argument alone holds it.
    fn in_place(mut self) -> RowSpec {
        self.in_place = true;
        self
    }
}

/// A record or enum type a builtin module declares.
pub struct TypeDecl {
    pub name: &'static str,
    pub shape: TypeShape,
    /// The builtin traits the type derives: all four (`DERIVED`) unless
    /// its module says otherwise (`derives:`).
    pub derives: &'static [&'static str],
}

/// The builtin traits a declared type derives when its module says
/// nothing else: the structural traits of the prelude.
pub(crate) const DERIVED: &[&str] = crate::defs::STRUCTURAL_TRAITS.split_at(4).0;

pub enum TypeShape {
    /// The variants in declaration order, each with its number of
    /// fields.
    Enum(Vec<(&'static str, usize)>),
    /// The field names in declaration order.
    Record(Vec<&'static str>),
}

impl TypeDecl {
    /// The variants of an enum; none for a record.
    pub(crate) fn variants(&self) -> &[(&'static str, usize)] {
        match &self.shape {
            TypeShape::Enum(variants) => variants,
            TypeShape::Record(_) => &[],
        }
    }
}

/// One builtin module.
pub struct Module {
    /// The name programs import it by.
    pub name: &'static str,
    /// The cargo feature the module needs, if any.
    pub feature: Option<&'static str>,
    /// Whether that feature is built (true of a module that needs none).
    pub enabled: bool,
    /// The file of the module's reference page under `docs/stdlib/`
    /// (`io-fs.md`), and its text: the part under the `# <name>` heading
    /// is the module's. (The docs module reads it.)
    #[cfg_attr(
        not(any(feature = "lsp", feature = "repl", feature = "test-hooks")),
        allow(dead_code)
    )]
    pub page_file: &'static str,
    #[cfg_attr(
        not(any(feature = "lsp", feature = "repl", feature = "test-hooks")),
        allow(dead_code)
    )]
    pub page: &'static str,
    /// The record and enum types the module declares, as silt `pub type`
    /// declarations.
    pub types: &'static str,
    /// Those types, read from the text.
    pub type_decls: Vec<TypeDecl>,
    /// The traits the module declares, as silt `pub trait` declarations
    /// (`json.Encode`): a program names them with the module, and the
    /// checker registers them as it does the builtin traits.
    pub traits: &'static str,
    /// The names of those traits, in the order of the text.
    pub trait_names: Vec<&'static str>,
    /// The module's opaque types, each with the number of its type
    /// arguments (`("Regex", 0)` for `regex.Regex`): handles a
    /// program names in a type but that have no fields or variants to
    /// declare.
    pub opaque: &'static [(&'static str, usize)],
    /// The module's error enum, which is shown as its message.
    pub error: Option<&'static str>,
    /// What each variant of the error enum reads as where it is shown
    /// (found by the enum's type, `Registry::error_module`); none
    /// where the module is not built.
    pub text: Option<ErrorText>,
    pub rows: Vec<Row>,
}

impl Module {
    /// The rows whose features are built.
    pub(crate) fn enabled_rows(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter().filter(|row| row.enabled)
    }

    /// The row named `name`, if its features are built.
    pub(crate) fn row(&self, name: &str) -> Option<&Row> {
        self.enabled_rows().find(|row| row.name == name)
    }

    /// The module as the checker reads it: its type declarations, then
    /// the header of each row whose features are built.
    pub(crate) fn text(&self) -> String {
        let mut text = String::from(self.types);
        for row in self.enabled_rows() {
            text.push_str(&row.header());
            text.push('\n');
        }
        text
    }
}

/// The module `$name`: see [`Module`] for the fields. With a
/// `feature`, the rows' bodies are compiled only when the feature is
/// built.
macro_rules! module {
    (
        name: $name:literal,
        $(feature: $feature:literal,)?
        page: $page:literal,
        $(types: $types:expr,)?
        $(traits: $traits:expr,)?
        $(derives: $derives:expr,)?
        $(opaque: $opaque:expr,)?
        $(error: $error:literal => $text:expr,)?
        rows: [$(
            $row:ident ( $($arg:expr),* $(,)? ) $(. $with:ident ( $($with_arg:tt)* ))*
        ),* $(,)?] $(,)?
    ) => {{
        #[allow(unused_mut, unused_assignments)]
        let mut feature: Option<&'static str> = None;
        #[allow(unused_mut, unused_assignments)]
        let mut built = true;
        $(
            feature = Some($feature);
            built = cfg!(feature = $feature);
        )?
        #[allow(unused_mut, unused_assignments)]
        let mut types: &'static str = "";
        $(types = $types;)?
        #[allow(unused_mut, unused_assignments)]
        let mut traits: &'static str = "";
        $(traits = $traits;)?
        #[allow(unused_mut, unused_assignments)]
        let mut derives: &'static [(&'static str, &'static [&'static str])] = &[];
        $(derives = &$derives;)?
        #[allow(unused_mut, unused_assignments)]
        let mut opaque: &'static [(&'static str, usize)] = &[];
        $(opaque = &$opaque;)?
        #[allow(unused_mut, unused_assignments)]
        let mut error: Option<(&'static str, Option<$crate::builtins::registry::ErrorText>)> = None;
        module!(@error error, [$($feature)?], [$($error => $text)?]);
        let rows;
        module!(
            @rows rows, [$($feature)?],
            [$({ $row ($($arg),*) [$(. $with ($($with_arg)*))*] })*]
        );
        build_module(
            $name,
            (feature, built),
            ($page, include_str!(concat!("../../../docs/stdlib/", $page))),
            (types, traits, derives, opaque),
            error,
            rows,
        )
    }};
    // The module's error enum: its name and what its variants read as,
    // which is compiled only where the module's feature is built.
    (@error $slot:ident, [$($of:literal)?], []) => {};
    (@error $slot:ident, [$($of:literal)?], [$error:literal => $text:expr]) => {{
        #[cfg(all($(feature = $of,)?))]
        let text: Option<$crate::builtins::registry::ErrorText> = Some($text);
        #[cfg(not(all($(feature = $of,)?)))]
        let text: Option<$crate::builtins::registry::ErrorText> = None;
        $slot = Some(($error, text));
    }};
    (@rows $slot:ident, [], [$({ $($row:tt)* })*]) => {
        $slot = vec![$(module!(@row [] $($row)*)),*];
    };
    (@rows $slot:ident, [$feature:literal], [$({ $($row:tt)* })*]) => {
        $slot = vec![$(module!(@row [$feature] $($row)*)),*];
    };
    // A function row, `f(signature, summary, body)`: alone, or first
    // with `.feature("name")`, the cargo feature the row needs beyond
    // its module's; then what the row is besides (`.decodes(..)`,
    // `.statement()`, `.connection()`).
    (
        @row [$($of:literal)?] f ($signature:expr, $summary:expr, $body:expr)
        [. feature ($own:literal) $(. $with:ident ($($with_arg:tt)*))*]
    ) => {
        module!(@typed [$($of)?] [$own] $signature, $summary, $body)
            .feature($own, cfg!(feature = $own))
            $(. $with ($($with_arg)*))*
    };
    (
        @row [$($of:literal)?] f ($signature:expr, $summary:expr, $body:expr)
        [$(. $with:ident ($($with_arg:tt)*))*]
    ) => {
        module!(@typed [$($of)?] [] $signature, $summary, $body)
            $(. $with ($($with_arg)*))*
    };
    // Any other row: a constant.
    (@row [$($of:literal)?] $row:ident ($($arg:expr),*) [$($with:tt)*]) => {
        $row($($arg),*) $($with)*
    };
    // A function row of a module with the feature `$of`, with the
    // feature `$own` of its own: where one of them is not built, its
    // body is not compiled, and the row is its signature and its summary.
    (
        @typed [$($of:literal)?] [$($own:literal)?]
        $signature:expr, $summary:expr, $body:expr
    ) => {{
        #[cfg(all($(feature = $of,)? $(feature = $own,)?))]
        let row = $crate::builtins::registry::f($signature, $summary, $body);
        #[cfg(not(all($(feature = $of,)? $(feature = $own,)?)))]
        let row = $crate::builtins::registry::off($signature, $summary);
        row
    }};
}
use module;

/// Parse `text`, declarations of the builtins. The registry's text is
/// silt's own: it parses, or the registry is wrong.
pub(crate) fn parse(text: &str) -> ast::Program {
    let tokens = Lexer::new(FileId::BUILTIN, text)
        .tokenize()
        .checked()
        .unwrap_or_else(|e| panic!("the builtin registry does not lex: {}\n{text}", e.message));
    Parser::new(tokens, text)
        .with_signatures()
        .parse_program()
        .unwrap_or_else(|e| panic!("the builtin registry does not parse: {}\n{text}", e.message))
}

/// A name of the registry, kept for the life of the process.
fn leak(name: String) -> &'static str {
    Box::leak(name.into_boxed_str())
}

/// The types `text` declares.
fn type_decls(
    text: &str,
    derives: &'static [(&'static str, &'static [&'static str])],
) -> Vec<TypeDecl> {
    for (name, _) in derives {
        assert!(
            text.contains(&format!("pub type {name}")),
            "`derives` names {name}, which the module does not declare"
        );
    }
    parse(text)
        .decls
        .iter()
        .map(|decl| {
            let Decl::Type(td) = decl else {
                panic!("the builtin registry declares something other than a type:\n{text}");
            };
            let shape = match &td.body {
                TypeBody::Enum(variants) => TypeShape::Enum(
                    variants
                        .iter()
                        .map(|v| (leak(resolve(v.name)), v.fields.len()))
                        .collect(),
                ),
                TypeBody::Record(fields) => {
                    TypeShape::Record(fields.iter().map(|f| leak(resolve(f.name))).collect())
                }
                TypeBody::Alias(_) => {
                    panic!("the builtin registry declares the alias {}", td.name)
                }
            };
            let name = leak(resolve(td.name));
            TypeDecl {
                name,
                shape,
                derives: derives
                    .iter()
                    .find(|(ty, _)| *ty == name)
                    .map_or(DERIVED, |(_, traits)| traits),
            }
        })
        .collect()
}

/// The names of the traits `text` declares.
fn trait_names(text: &str) -> Vec<&'static str> {
    parse(text)
        .decls
        .iter()
        .map(|decl| match decl {
            Decl::Trait(td) => leak(resolve(td.name)),
            _ => panic!("the builtin registry declares something other than a trait:\n{text}"),
        })
        .collect()
}

fn build_module(
    name: &'static str,
    (feature, enabled): (Option<&'static str>, bool),
    (page_file, page): (&'static str, &'static str),
    (types, traits, derives, opaque): (
        &'static str,
        &'static str,
        &'static [(&'static str, &'static [&'static str])],
        &'static [(&'static str, usize)],
    ),
    error: Option<(&'static str, Option<ErrorText>)>,
    specs: Vec<RowSpec>,
) -> Module {
    Module {
        name,
        feature,
        enabled,
        page_file,
        page,
        types,
        type_decls: type_decls(types, derives),
        traits,
        trait_names: trait_names(traits),
        opaque,
        error: error.map(|(error, _)| error),
        text: error.and_then(|(_, text)| text),
        rows: rows(name, enabled, specs),
    }
}

/// The rows of `specs`, of the module `name` (of the prelude: `""`),
/// which is built or not.
fn rows(name: &'static str, enabled: bool, specs: Vec<RowSpec>) -> Vec<Row> {
    let mut rows: Vec<Row> = specs
        .into_iter()
        .map(|spec| {
            let on = enabled && spec.feature.is_none_or(|(_, built)| built);
            Row {
                signature: spec.signature,
                summary: spec.summary,
                name: "",
                module: name,
                params: Vec::new(),
                dicts: 0,
                program_dicts: false,
                feature: spec.feature.map(|(feature, _)| feature),
                enabled: on,
                decoding: spec.decoding,
                writes: spec.writes,
                statement: spec.statement,
                connection: spec.connection,
                in_place: spec.in_place,
                // (Its place among all rows: the registry's to say.)
                id: BuiltinId(0),
                body: match (spec.constant, spec.typed) {
                    _ if !on => Body::Off,
                    (Some(value), _) => Body::Const(value),
                    (None, Some(typed)) => Body::Typed(typed),
                    (None, None) => {
                        panic!("the row `{}` of {name} has no body", spec.signature)
                    }
                },
            }
        })
        .collect();
    // The names, from the signatures: every row's header, parsed as one
    // text.
    let headers: String = rows.iter().map(|row| row.header() + "\n").collect();
    let program = parse(&headers);
    assert_eq!(
        program.decls.len(),
        rows.len(),
        "each row of {name} is one signature"
    );
    for (row, decl) in rows.iter_mut().zip(&program.decls) {
        let Decl::Fn(f) = decl else {
            panic!("the row `{}` of {name} is not a signature", row.signature);
        };
        row.name = leak(resolve(f.name));
        row.dicts = (f.where_clauses.iter())
            .filter(|wc| !crate::defs::STRUCTURAL_TRAITS.contains(&&*resolve(wc.trait_name)))
            .count();
        row.program_dicts = (f.where_clauses.iter())
            .any(|wc| crate::defs::CONSTRUCTOR_TRAITS.contains(&&*resolve(wc.trait_name)));
        if !row.is_constant() {
            row.params = f
                .params
                .iter()
                .map(|p| match (&p.kind, &p.pattern.kind) {
                    (ParamKind::Data | ParamKind::Type, PatternKind::Ident(n)) => leak(resolve(*n)),
                    _ => panic!("a parameter of {name}.{} is not a name", row.name),
                })
                .collect();
        }
    }
    rows
}

/// The prelude's opaque types: `Bytes`, and `TypeOf(a)`, the type of a
/// type used as a value (`Int`, a `type a` parameter).
pub(crate) const PRELUDE_OPAQUE: &[(&str, usize)] = &[("Bytes", 0), (crate::defs::TYPE_OF, 1)];

/// `Option` and `Result` derive no `Compare`; `Step` derives all four.
const PRELUDE_DERIVES: &[(&str, &[&str])] = &[
    ("Result", &["Equal", "Hash", "Display"]),
    ("Option", &["Equal", "Hash", "Display"]),
];

/// The enums of the prelude, declared like a module's types.
pub(crate) const PRELUDE_TYPES: &str = "\
pub type Result(a, e) { Ok(a), Err(e) }
pub type Option(a) { Some(a), None }
pub type Step(a) { Stop(a), Continue(a) }
";

/// Whether `name` is the name of a type of the prelude, which every
/// module sees by its bare name: a builtin type that no builtin module
/// declares (`Int`, `List`, `Never`; [`is_prelude_name`]) or an enum of
/// [`PRELUDE_TYPES`] (`Option`, `Result`, `Step`). The unit type `()` is no name.
///
/// [`is_prelude_name`]: crate::types::builtins::is_prelude_name
pub(crate) fn is_prelude_type(name: &str) -> bool {
    (crate::types::builtins::is_prelude_name(name) && name != "()")
        || registry().prelude_types.iter().any(|ty| ty.name == name)
}

/// The enum of [`PRELUDE_TYPES`] whose variant is named `name`: `Step`
/// for `Stop`.
pub(crate) fn prelude_enum_of(name: &str) -> Option<&'static str> {
    (registry().prelude_types.iter())
        .find(|ty| ty.variants().iter().any(|(variant, _)| *variant == name))
        .map(|ty| ty.name)
}

/// Whether `name` is a variant of an enum of [`PRELUDE_TYPES`] (`Some`,
/// `None`, `Ok`, `Err`, `Stop`, `Continue`), which every module sees by
/// its bare name.
pub(crate) fn is_prelude_variant(name: &str) -> bool {
    (registry().prelude_types.iter())
        .any(|ty| ty.variants().iter().any(|(variant, _)| *variant == name))
}

/// Every builtin module, and what is derived from all of them at once.
pub struct Registry {
    pub modules: Vec<Module>,
    /// The types of `PRELUDE_TYPES`.
    pub prelude_types: Vec<TypeDecl>,
    /// The functions of the prelude, called by their bare names
    /// (`println`): rows of no module.
    pub prelude: Vec<Row>,
    /// The methods of the built-in impls that are no module's
    /// functions, each a row of its type (`List.map2`), which the
    /// impl's dictionary holds: rows of no module's table, which no
    /// program names.
    pub impls: Vec<Row>,
    /// Each module's place in `modules`, by name.
    by_name: HashMap<&'static str, usize>,
    /// Where each row is, by its id.
    by_id: Vec<Place>,
}

/// Where a row is in the registry.
#[derive(Clone, Copy)]
enum Place {
    /// The row of this place in the rows of the module of this place.
    Row(usize, usize),
    /// The function of the prelude of this place.
    Prelude(usize),
    /// The method of a built-in impl of this place.
    Impl(usize),
}

impl Registry {
    /// The row with the id.
    pub fn builtin(&self, id: BuiltinId) -> Option<&Row> {
        match *self.by_id.get(usize::from(id.0))? {
            Place::Row(module, row) => self.modules[module].rows.get(row),
            Place::Prelude(row) => self.prelude.get(row),
            Place::Impl(row) => self.impls.get(row),
        }
    }

    /// The method `method` of a built-in impl for the type `ty` that is
    /// no module's function: `List.map2`.
    pub(crate) fn impl_row(&self, ty: &str, method: &str) -> Option<&Row> {
        (self.impls.iter()).find(|row| row.module == ty && row.name == method)
    }

    /// The module whose error enum the type `id` is (`IoError`: `io`),
    /// found by the type's id; `None` for any other type.
    pub(crate) fn error_module(&self, id: crate::defs::TypeId) -> Option<&Module> {
        // Each builtin type's module, if the type is its error enum,
        // in the order of the builtin types' ids.
        static BY_TYPE: OnceLock<Vec<Option<usize>>> = OnceLock::new();
        let by_type = BY_TYPE.get_or_init(|| {
            crate::defs::builtin_types()
                .iter()
                .map(|(ty, module)| {
                    let module = *self.by_name.get((*module)?)?;
                    (self.modules[module].error == Some(*ty)).then_some(module)
                })
                .collect()
        });
        let module = (*by_type.get(id.0.0 as usize)?)?;
        Some(&self.modules[module])
    }

    /// The row a program names `qualified`: `list.map`, or a function
    /// of the prelude by its bare name; if its features are built.
    pub fn named(&self, qualified: &str) -> Option<&Row> {
        match qualified.split_once('.') {
            Some((module, function)) => self.row(module, function),
            None => self.prelude.iter().find(|row| row.name == qualified),
        }
    }

    /// The prelude's functions as the checker reads them: each row's
    /// header.
    pub(crate) fn prelude_text(&self) -> String {
        self.prelude.iter().map(|row| row.header() + "\n").collect()
    }

    /// The module `name`, built or not.
    pub fn module(&self, name: &str) -> Option<&Module> {
        self.by_name.get(name).map(|k| &self.modules[*k])
    }

    /// The row `module.function`, if its features are built.
    pub(crate) fn row(&self, module: &str, function: &str) -> Option<&Row> {
        self.module(module)?.row(function)
    }

    /// The number of type arguments of the opaque type `name` (of the
    /// prelude or of a module, built or not); `None` for any other name.
    pub(crate) fn opaque_arity(&self, name: &str) -> Option<usize> {
        PRELUDE_OPAQUE
            .iter()
            .chain(self.modules.iter().flat_map(|m| m.opaque))
            .find(|(opaque, _)| *opaque == name)
            .map(|(_, arity)| *arity)
    }

    /// The modules whose feature is built.
    pub(crate) fn enabled_modules(&self) -> impl Iterator<Item = &Module> {
        self.modules.iter().filter(|m| m.enabled)
    }

    /// Every declared type with the module that declares it (`None` for
    /// the prelude), built or not.
    pub(crate) fn types(&self) -> impl Iterator<Item = (Option<&'static str>, &TypeDecl)> {
        self.prelude_types.iter().map(|ty| (None, ty)).chain(
            self.modules
                .iter()
                .flat_map(|m| m.type_decls.iter().map(|ty| (Some(m.name), ty))),
        )
    }
}

/// The registry, built on first use.
pub fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut modules = modules::modules();
        let mut prelude = rows("", true, modules::prelude());
        let mut impls: Vec<Row> = (modules::impls().into_iter())
            .flat_map(|(ty, specs)| rows(ty, true, specs))
            .collect();
        let by_name = modules
            .iter()
            .enumerate()
            .map(|(k, m)| (m.name, k))
            .collect();
        // Every row's id: its place among all rows, the modules' in
        // their order, then the prelude's, then the built-in impls'.
        let mut by_id = Vec::new();
        let mut number = |row: &mut Row, place: Place| {
            let id = u16::try_from(by_id.len()).expect("more builtins than an id counts");
            row.id = BuiltinId(id);
            by_id.push(place);
        };
        for (m, module) in modules.iter_mut().enumerate() {
            for (k, row) in module.rows.iter_mut().enumerate() {
                number(row, Place::Row(m, k));
            }
        }
        for (k, row) in prelude.iter_mut().enumerate() {
            number(row, Place::Prelude(k));
        }
        for (k, row) in impls.iter_mut().enumerate() {
            number(row, Place::Impl(k));
        }
        Registry {
            modules,
            prelude_types: type_decls(PRELUDE_TYPES, PRELUDE_DERIVES),
            prelude,
            impls,
            by_name,
            by_id,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_is_named_once() {
        for module in &registry().modules {
            let mut seen = std::collections::HashSet::new();
            for row in &module.rows {
                assert!(seen.insert(row.name), "{}.{} twice", module.name, row.name);
                assert!(!row.summary.is_empty(), "{}.{}", module.name, row.name);
            }
        }
    }

    /// The result of a row holds no type variable that nothing decides:
    /// each one occurs in a parameter (a value's type, or a `type a`
    /// parameter). A free one would let a caller write any type for
    /// what the builtin gives (`Channel(Cents)` for a channel of rows)
    /// and take the value apart as that type. The rows that have one on
    /// purpose are listed, each with what decides its variable.
    #[test]
    fn a_type_variable_of_a_result_is_one_of_a_parameter() {
        use crate::ast::TypeExpr;
        const DECIDED_BY_USE: &[(&str, &str)] = &[
            ("channel.new", "the channel is empty: what is sent on it"),
            (
                "channel.timeout",
                "nothing is ever sent on it: it only closes",
            ),
            ("Result.pure", "it is no Err: the error type of the use"),
        ];
        fn variables(ty: &TypeExpr, out: &mut Vec<String>) {
            ty.each_type_var(&mut |name, _, _| out.push(resolve(name)));
        }
        let registry = registry();
        let rows = registry
            .modules
            .iter()
            .flat_map(|m| m.rows.iter())
            .chain(&registry.prelude)
            .chain(&registry.impls);
        let mut free = Vec::new();
        let mut listed = Vec::new();
        for row in rows.filter(|row| !row.is_constant()) {
            let program = parse(&row.header());
            let [Decl::Fn(f)] = program.decls.as_slice() else {
                panic!("{} is no signature", row.qualified());
            };
            let mut given = Vec::new();
            for param in &f.params {
                match (&param.kind, &param.pattern.kind, &param.ty) {
                    (ParamKind::Type, PatternKind::Ident(name), _) => given.push(resolve(*name)),
                    (_, _, Some(ty)) => variables(ty, &mut given),
                    _ => {}
                }
            }
            let mut result = Vec::new();
            if let Some(ty) = &f.return_type {
                variables(ty, &mut result);
            }
            if result.iter().all(|v| given.contains(v)) {
                continue;
            }
            match DECIDED_BY_USE
                .iter()
                .any(|(name, _)| *name == row.qualified())
            {
                true => listed.push(row.qualified()),
                false => free.push(row.signature),
            }
        }
        assert!(
            free.is_empty(),
            "a result with a variable nothing decides: {free:#?}"
        );
        // Every listed row is one that needs its place in the list
        // (they are in the order of the registry).
        let names: Vec<&str> = DECIDED_BY_USE.iter().map(|(name, _)| *name).collect();
        assert_eq!(listed, names);
    }

    /// An error enum is found by the enum's type, has no `message` of
    /// any kind (a program shows it with `{e}`), and is shown as the
    /// text its module says its variants read as.
    #[test]
    fn an_error_enum_is_found_by_its_type_and_shown_as_its_text() {
        let registry = registry();
        let mut seen = 0;
        for module in registry.enabled_modules() {
            let Some(error) = module.error else { continue };
            seen += 1;
            let ty = crate::types::TypeRef::builtin(error).id;
            let found = registry.error_module(ty).expect(error);
            assert_eq!(found.name, module.name);
            assert!(module.text.is_some(), "{error}");
            for name in [
                format!("{}.message", module.name),
                format!("{error}.message"),
            ] {
                assert!(registry.named(&name).is_none(), "{name}");
            }
        }
        assert!(seen >= 8, "{seen} error enums");
        // A type that is no module's error enum has none.
        let option = crate::types::TypeRef::builtin("Option").id;
        assert!(registry.error_module(option).is_none());
        // A variant is shown as its text.
        let interrupted = Value::variant(crate::typeinfo::bv::IO_INTERRUPTED, []);
        let Value::Variant(variant) = &interrupted else {
            unreachable!()
        };
        let text = crate::builtins::error_text(variant).expect("IoError's text");
        assert_eq!(interrupted.to_string(), text);
        assert_ne!(text, "Interrupted");
    }

    /// A call whose arguments are not the row's (which no checked
    /// program makes) is the one error of its kind, with one wording:
    /// what the builtin takes, and the kinds of what it was given.
    #[test]
    fn arguments_that_are_not_the_row_s_are_one_error() {
        // (A call of the row with `args` on the stack, as a call of a
        // builtin makes it.)
        fn call(
            row: &Row,
            vm: &mut Vm,
            args: &[Value],
        ) -> Result<crate::vm::Step, Box<crate::vm::VmError>> {
            let at = vm.stack.len();
            vm.stack.extend_from_slice(args);
            let called = row.call(vm, at);
            vm.stack.truncate(at);
            called
        }
        let mut vm = Vm::new(crate::vm::HostIo::process());
        let abs = registry().row("int", "abs").expect("int.abs");
        let map = Value::Map(crate::value::Map::new());
        for (args, said) in [
            (
                vec![map.clone()],
                "int.abs takes (n: Int), but was called with (Map)",
            ),
            (vec![], "int.abs takes (n: Int), but was called with ()"),
            (
                vec![Value::Int(1), Value::string("x")],
                "int.abs takes (n: Int), but was called with (Int, String)",
            ),
        ] {
            let Err(error) = call(abs, &mut vm, &args) else {
                panic!("{said}");
            };
            assert_eq!(error.message, said);
            assert!(error.type_confusion);
        }
        // An error of the builtin's own is no such error.
        let Err(overflow) = call(abs, &mut vm, &[Value::Int(i64::MIN)]) else {
            panic!("abs of the least Int");
        };
        assert!(!overflow.type_confusion, "{}", overflow.message);
        let random = registry().row("math", "random").expect("math.random");
        let Err(error) = call(random, &mut vm, &[map]) else {
            panic!("math.random of a map");
        };
        assert_eq!(
            error.message,
            "math.random takes (), but was called with (Map)"
        );
    }

    #[test]
    fn a_module_s_error_enum_is_one_of_its_types() {
        for module in &registry().modules {
            if let Some(error) = module.error {
                assert!(
                    module.type_decls.iter().any(|ty| ty.name == error),
                    "{} declares {error}",
                    module.name
                );
            }
        }
    }
}
