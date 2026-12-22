//! Module system utilities: what the builtin modules are, as the
//! builtin registry (`crate::builtins::registry`) declares them, and
//! the diagnostic for a module file that cannot be loaded.

use std::sync::OnceLock;

use crate::builtins::registry::{TypeShape, registry};

/// The builtin modules, built or not, in the order of their ids
/// ([`crate::defs::ModuleId::builtin`]): their functions
/// (`module.func`) are builtins, not loaded from files.
pub fn builtin_modules() -> &'static [&'static str] {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    NAMES.get_or_init(|| registry().modules.iter().map(|m| m.name).collect())
}

/// Whether `name` (written after `import`, or a module file's name) can
/// name a module: lowercase letters, digits and `_`, not starting with a
/// digit, and not a keyword (`import match` cannot parse), the rule of a
/// package name ([`crate::manifest::is_silt_identifier`],
/// [`crate::manifest::is_reserved_keyword`]).
pub(crate) fn is_module_name(name: &str) -> bool {
    crate::manifest::is_silt_identifier(name) && !crate::manifest::is_reserved_keyword(name)
}

/// The silt name (`[a-z_][a-z0-9_]*`) that the file or directory name
/// `text` stands for, when no letter of it is lost: the ASCII capitals
/// lowercase, `-`, `.`, `+` and a space as `_`, and `_` before a
/// leading digit (`My-App` is `my_app`, `2fast` is `_2fast`). `None`
/// for any other character (`café`, `a@b`) and for the empty text. The
/// one rule of the package name `silt init` gives and of the module name
/// a misnamed module file or import is told to take.
pub(crate) fn silt_name_of(text: &str) -> Option<String> {
    let mut name: String = text
        .chars()
        .map(|c| match c {
            '-' | '.' | '+' | ' ' => '_',
            c => c.to_ascii_lowercase(),
        })
        .collect();
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert(0, '_');
    }
    crate::manifest::is_silt_identifier(&name).then_some(name)
}

/// The module name to suggest for the file or import name `name`, which
/// is not one: its silt name ([`silt_name_of`]), unless that is a keyword
/// or a builtin module's, which no file can take.
pub(crate) fn suggested_module_name(name: &str) -> Option<String> {
    silt_name_of(name).filter(|s| is_module_name(s) && !is_builtin_module(s))
}

/// Returns true if `name` is a builtin module (io, string, int, etc.).
pub(crate) fn is_builtin_module(name: &str) -> bool {
    registry().module(name).is_some()
}

/// The cargo feature the builtin module `name` needs and this build
/// lacks; `None` for a module that is built and for any other name.
pub(crate) fn missing_feature(name: &str) -> Option<&'static str> {
    let module = registry().module(name)?;
    if module.enabled { None } else { module.feature }
}

/// The cargo feature the member `name` of the builtin module `module`
/// needs and this build lacks, when the module itself is built
/// (`tcp-tls` for `tcp.connect_tls`); `None` for a member that is built
/// and for any other name.
pub(crate) fn member_missing_feature(module: &str, name: &str) -> Option<&'static str> {
    let module = registry().module(module).filter(|m| m.enabled)?;
    let row = module.rows.iter().find(|row| row.name == name)?;
    if row.enabled { None } else { row.feature }
}

/// What to say of a builtin module or member that needs the cargo
/// feature `feature`, which this build lacks: `what` "is not part of
/// this build of silt: ...".
pub(crate) fn needs_feature(what: &str, feature: &str) -> String {
    format!("{what} is not part of this build of silt: it needs the cargo feature `{feature}`")
}

/// Names of the built-in primitive type descriptors (uppercase) usable
/// as `type a` arguments and for static-style trait dispatch
/// (`Int.parse(...)`, etc.). The compiler emits each one, used as a
/// value, as a `Value::TypeDescriptor` constant of the builtin type; the
/// typechecker binds each as `TypeOf(<inner>)`.
pub const BUILTIN_PRIMITIVE_NAMES: &[&str] = &["Int", "Float", "String", "Bool"];

/// Names of the built-in generic container type descriptors (uppercase)
/// usable as `type a` arguments and for static-style trait dispatch
/// (`List.empty()`, etc.). The compiler emits each one, used as a value,
/// as a `Value::TypeDescriptor` constant of the builtin type; the
/// typechecker binds each but `Tuple` as a polymorphic
/// `TypeOf(Container(...))`.
pub(crate) const BUILTIN_GENERIC_CONTAINER_NAMES: &[&str] =
    &["List", "Map", "Set", "Channel", "Tuple"];

/// Names of silt's builtin global free functions, callable without a
/// module prefix: `print(...)`, not `io.print(...)`. Used as a value,
/// each is a `BuiltinFn` constant. They are the prelude's rows of the
/// builtin registry. Alphabetic.
pub fn builtin_free_function_names() -> &'static [&'static str] {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names: Vec<&'static str> = registry().prelude.iter().map(|row| row.name).collect();
        names.sort_unstable();
        names
    })
}

/// The record and enum types the builtin modules declare, built or not:
/// uppercase names a program writes in type position (`time.Date`) but
/// the stdlib owns, which editors highlight and the LSP refuses to
/// rename.
#[cfg(any(test, feature = "test-hooks"))]
pub fn builtin_module_types() -> &'static [&'static str] {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    NAMES.get_or_init(|| {
        registry()
            .modules
            .iter()
            .flat_map(|m| m.type_decls.iter().map(|ty| ty.name))
            .collect()
    })
}

/// The builtin module that declares the record or enum type `name`:
/// `time` for `Weekday`, `http` for `Request`. `None` for the prelude
/// types and for any other name. A module's types are reached as
/// `time.Weekday`; their variants as `time.Monday` (see
/// [`builtin_module_variants`]).
#[cfg(feature = "lsp")]
pub(crate) fn builtin_type_module(name: &str) -> Option<&'static str> {
    registry()
        .modules
        .iter()
        .find(|m| m.type_decls.iter().any(|ty| ty.name == name))
        .map(|m| m.name)
}

/// The variants of the enums the builtin module `module` declares, which
/// are reached as `module.Variant`: `Message` and `Recv` for `channel`,
/// `Monday` for `time`. Two modules may have a variant of one name
/// (`tcp.Timeout`, `http.Timeout`). Empty for any other name.
#[cfg(any(feature = "lsp", feature = "playground"))]
pub(crate) fn builtin_module_variants(module: &str) -> Vec<&'static str> {
    registry()
        .modules
        .iter()
        .filter(|m| m.name == module)
        .flat_map(|m| &m.type_decls)
        .flat_map(|ty| ty.variants().iter().map(|(variant, _)| *variant))
        .collect()
}

/// The `(enum, [(variant, arity)])` listing of the builtin enums `keep`
/// accepts, given each with whether it is its module's error enum.
fn enums_with_arity(
    keep: impl Fn(bool) -> bool,
) -> Vec<(&'static str, &'static [(&'static str, usize)])> {
    let registry = registry();
    let mut out = Vec::new();
    let errors: Vec<&str> = registry.modules.iter().filter_map(|m| m.error).collect();
    for (_, ty) in registry.types() {
        if let TypeShape::Enum(variants) = &ty.shape
            && keep(errors.contains(&ty.name))
        {
            out.push((ty.name, &*Box::leak(variants.clone().into_boxed_slice())));
        }
    }
    out
}

/// The `(variant_name, arity)` listing of every builtin module's error
/// enum (`IoError`, `JsonError`, ...), built or not: the enums that
/// are shown as their message.
pub fn builtin_error_enum_variants_with_arity()
-> &'static [(&'static str, &'static [(&'static str, usize)])] {
    static ENUMS: OnceLock<Vec<(&'static str, &'static [(&'static str, usize)])>> = OnceLock::new();
    ENUMS.get_or_init(|| enums_with_arity(|is_error| is_error))
}

/// The `(variant_name, arity)` listing of every other builtin enum:
/// `Result`, `Option`, `Step`, `ChannelResult`, `ChannelOp`, `Selected`,
/// `Weekday`, `Method`.
pub(crate) fn builtin_prelude_enum_variants_with_arity()
-> &'static [(&'static str, &'static [(&'static str, usize)])] {
    static ENUMS: OnceLock<Vec<(&'static str, &'static [(&'static str, usize)])>> = OnceLock::new();
    ENUMS.get_or_init(|| enums_with_arity(|is_error| !is_error))
}

/// The builtin enums as `(enum_name, variant_names)` pairs: the prelude
/// enums (Result, Option) and the enums of the builtin modules, whose
/// variants the playground offers (`all_builtin_constructor_names`).
/// (Equality, order, hash and display of a builtin variant are the
/// runtime's own: no derived impl names one.)
#[cfg(any(feature = "playground", test, feature = "test-hooks"))]
pub fn builtin_enum_variants() -> &'static [(&'static str, Vec<&'static str>)] {
    static ENUMS: OnceLock<Vec<(&'static str, Vec<&'static str>)>> = OnceLock::new();
    ENUMS.get_or_init(|| {
        builtin_prelude_enum_variants_with_arity()
            .iter()
            .chain(builtin_error_enum_variants_with_arity())
            .map(|(name, variants)| (*name, variants.iter().map(|(v, _)| *v).collect()))
            .collect()
    })
}

/// Every builtin enum variant name across all builtin enums, for
/// completion in the playground.
#[cfg(feature = "playground")]
pub(crate) fn all_builtin_constructor_names() -> impl Iterator<Item = &'static str> {
    builtin_enum_variants()
        .iter()
        .flat_map(|(_, variants)| variants.iter().copied())
}

/// The functions of the builtin module `module` whose features are
/// built: for "string", `["char_code", "chars", ...]`.
#[cfg(any(feature = "lsp", feature = "playground", test, feature = "test-hooks"))]
pub fn builtin_module_functions(module: &str) -> Vec<&'static str> {
    registry().module(module).map_or_else(Vec::new, |m| {
        m.enabled_rows()
            .filter(|row| !row.is_constant())
            .map(|row| row.name)
            .collect()
    })
}

/// The constants (non-function values) of the builtin module `module`:
/// for "math", `["e", "pi"]`.
#[cfg(any(feature = "lsp", feature = "playground", test, feature = "test-hooks"))]
pub fn builtin_module_constants(module: &str) -> Vec<&'static str> {
    registry().module(module).map_or_else(Vec::new, |m| {
        m.enabled_rows()
            .filter(|row| row.is_constant())
            .map(|row| row.name)
            .collect()
    })
}

/// The diagnostic for an `import` at `span` whose module file, at
/// `attempted_path`, cannot be read: the I/O error, a note naming the
/// path that was tried (`attempted_display`, as it is shown), and, when
/// the file is not there, a did-you-mean for a near-miss sibling `.silt`
/// file and a pointer at `[dependencies]` in silt.toml. A permission or
/// encoding error on an existing file does not invite a rename hunt.
pub(crate) fn module_load_error(
    module_name: &str,
    attempted_path: &std::path::Path,
    attempted_display: &str,
    err: &std::io::Error,
    span: crate::source::Span,
) -> crate::diagnostic::Diagnostic {
    let mut d = crate::diagnostic::Diagnostic::error(
        crate::diagnostic::Code::ModuleNotFound,
        span,
        format!(
            "cannot load module '{module_name}': {}",
            crate::diagnostic::io_error_text(err)
        ),
    )
    .with_note(format!("looked for `{attempted_display}`"));
    if err.kind() == std::io::ErrorKind::NotFound {
        if let Some(hint) = sibling_module_suggestion(module_name, attempted_path) {
            // The file name comes from a directory the program does not
            // control (a dependency's), so it is shown through the
            // display rule like the path above.
            let hint = crate::git::escape_for_display(&hint);
            d = d.with_help(format!(
                "did you mean `{hint}`? (`{hint}.silt` exists in the same directory)"
            ));
        }
        d = d.with_help(match crate::source::pasteable(module_name) {
            true => format!(
                "if '{module_name}' is a separate package, declare it under \
                 `[dependencies]` in silt.toml (e.g. `silt add {module_name} --path <dir>`)"
            ),
            false => format!(
                "if '{module_name}' is a separate package, declare it under \
                 `[dependencies]` in silt.toml (`silt add` with its name and `--path`)"
            ),
        });
    }
    d
}

/// Scan the directory the failed import resolved against for sibling
/// `.silt` files and return a close-enough module-name candidate, if
/// any. Candidates are file stems (`util.silt` → `util`); the attempted
/// module's own stem can't appear (its file doesn't exist — that's why
/// we're here). Distance policy delegates to the typechecker's shared
/// suggest helper so import hints and identifier hints can't drift.
fn sibling_module_suggestion(
    module_name: &str,
    attempted_path: &std::path::Path,
) -> Option<String> {
    let dir = attempted_path.parent()?;
    let mut candidates: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("silt")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            candidates.push(stem.to_string());
        }
    }
    crate::typechecker::suggest::suggest_similar(module_name, candidates.iter())
}
