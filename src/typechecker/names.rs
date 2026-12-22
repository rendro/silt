//! The resolver: what each name of a module means.
//!
//! It runs on a module after parsing and before inference. It enters the
//! module's top-level declarations in the session's [`DefTable`], builds
//! the module's [`ModuleScope`] from them and from its imports, and writes
//! a [`Res`] on every AST node that names something: identifiers, the
//! head of `m.f` when `m` is a module, constructor and record patterns,
//! record literals, type names and trait references.
//!
//! The import rule lives here:
//!
//! - `import m` binds `m`, and only `m`: a member is written `m.x`.
//! - `import m.{ a, B }` binds `a` and `B`, each of which must be a
//!   member of `m`; importing an enum does not bind its variants.
//! - `import m as n` is `import m`, bound as `n`.
//! - The builtin modules follow the same rule; the prelude (primitive
//!   types, `Option`, `Result`, their variants, `print`, `println` and
//!   `panic`) needs no import, and a module's own declarations and
//!   imports shadow it.
//! - Two enums of a scope may have variants of one name: a bare use of
//!   the name is ambiguous, and `C.Red` / `D.Red` say which.
//!
//! A name that resolves to nothing is reported here, with the module or
//! the import that would supply it. A name from a module that failed to
//! load resolves to [`Res::Error`] silently: that module is reported once,
//! at its import.

use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use crate::ast::*;
use crate::defs::{
    BuiltinDefs, Def, DefId, DefKind, DefTable, ModuleId, Res, TraitId, TypeId, Vis, builtin_types,
};
use crate::diagnostic::{Code, Diagnostic};
use crate::intern::{Symbol, intern, resolve};
use crate::parser::{NO_BREAK, NO_IF, NO_IF_HELP, NO_LOOP, NO_WHILE_FOR};
use crate::source::Span;

use super::suggest::{Guesser, Kind, suggest_similar};

/// What a top-level name of a scope is bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Binding {
    Def(DefId),
    Module(ModuleId),
    /// Variants of several enums with one name: a bare use is an error.
    Ambiguous(Vec<DefId>),
    /// A name from a module that failed to load.
    Poisoned,
}

/// The names a module offers its importers.
#[derive(Clone, Debug, Default)]
pub struct Exports {
    pub values: HashMap<Symbol, Binding>,
    pub types: HashMap<Symbol, Binding>,
    /// The module's own definitions that are not `pub`, so that an
    /// importer asking for one is told it is private.
    pub private: HashMap<Symbol, DefId>,
    /// The module's traits refused at their declaration (`trait Int`,
    /// `names::refused_trait`): an importer naming one as a trait is not
    /// told again.
    pub(crate) refused_traits: HashSet<Symbol>,
}

impl Exports {
    /// The member `name`: a value, else a type or trait.
    fn member(&self, name: Symbol) -> Option<&Binding> {
        self.values.get(&name).or_else(|| self.types.get(&name))
    }
}

/// The top-level names of a module: its own declarations and what its
/// imports bind, in two namespaces (values; types and traits).
#[derive(Clone, Debug, Default)]
pub struct ModuleScope {
    pub values: HashMap<Symbol, Binding>,
    pub types: HashMap<Symbol, Binding>,
    /// For a REPL cell: the variants of the enums it imports from the
    /// earlier cell, which a later cell sees as the earlier one did. Its
    /// own declarations shadow them.
    implied: HashMap<Symbol, Binding>,
    /// What an importer of the module sees.
    pub exports: Exports,
    /// The traits the module declares or imports that take no name, being
    /// named like a type or a variant it sees (`refused_trait`): a use of
    /// one where a trait stands is reported at the trait, not again.
    pub(crate) refused_traits: HashSet<Symbol>,
    /// Of those, each imported by item, with the module it was imported
    /// from (`import mi.{ Int }`): an impl of it by the bare name is an
    /// impl of that module's trait (`TypeChecker::refused_own_trait`).
    pub(crate) refused_imports: HashMap<Symbol, ModuleId>,
}

impl ModuleScope {
    /// For a REPL cell: the variants of the enums it imports from the
    /// earlier cell.
    #[cfg(any(feature = "repl", test, feature = "test-hooks"))]
    pub fn implied(&self) -> &HashMap<Symbol, Binding> {
        &self.implied
    }

    /// The names a program sees after the module, for an editor to
    /// offer, each with the definition it names (none for a module): what
    /// it declares, the items it imports, and for each module bound by an
    /// import (`import list`, `import list as l`) its members, `l.map`,
    /// and for each enum its variants, `C.Red`, `time.Weekday.Monday`. A
    /// variant name that is ambiguous for the next REPL input (the input's
    /// own `type D { Red }` beside an earlier `type C { Red }`) and a name
    /// of a module that failed to load are left out. Sorted, each once.
    #[cfg(any(
        feature = "lsp",
        feature = "repl",
        feature = "playground",
        test,
        feature = "test-hooks"
    ))]
    pub fn completion_names<'a>(
        &self,
        defs: &DefTable,
        exports_of: impl Fn(ModuleId) -> Option<&'a Exports>,
    ) -> Vec<(String, Option<DefId>)> {
        let (_, builtin_scopes) = builtins();
        let mut names = Vec::new();
        let named = |names: &mut Vec<_>, name: String, binding: &Binding| {
            let Binding::Def(id) = binding else {
                return names.push((name, None));
            };
            for v in defs.variants(*id) {
                names.push((format!("{name}.{}", defs.get(*v).name), Some(*v)));
            }
            names.push((name, Some(*id)));
        };
        for (name, binding) in self.values.iter().chain(&self.types).chain(&self.implied) {
            match binding {
                Binding::Def(_)
                    if matches!(self.exports.values.get(name), Some(Binding::Ambiguous(_))) => {}
                Binding::Def(_) => named(&mut names, resolve(*name), binding),
                Binding::Module(id) => {
                    names.push((resolve(*name), None));
                    let exports = match id.is_builtin() {
                        true => builtin_scopes.modules.get(id),
                        false => exports_of(*id),
                    };
                    // (An enum of the module offers its variants too:
                    // `time.Weekday.Monday`.)
                    let members = exports
                        .into_iter()
                        .flat_map(|e| e.values.iter().chain(&e.types));
                    for (member, binding) in members {
                        named(&mut names, format!("{name}.{member}"), binding);
                    }
                }
                Binding::Ambiguous(_) | Binding::Poisoned => {}
            }
        }
        names.sort();
        names.dedup_by(|a, b| a.0 == b.0);
        names
    }
}

/// The names a program sees without an import, for an editor to offer:
/// the prelude's values and types, each with the definition it names.
#[cfg(any(feature = "lsp", feature = "repl", feature = "playground"))]
pub(crate) fn prelude_names() -> Vec<(Symbol, DefId)> {
    let (_, scopes) = builtins();
    let prelude = &scopes.prelude;
    (prelude.values.iter().chain(&prelude.types))
        .filter_map(|(name, binding)| match binding {
            Binding::Def(id) => Some((*name, *id)),
            _ => None,
        })
        .collect()
}

/// What an import of a module names, for the resolver.
#[derive(Clone, Copy)]
pub(crate) enum Imported<'a> {
    /// A builtin module (its pseudo-module).
    Builtin(ModuleId),
    /// A module of the graph, resolved already.
    Module(ModuleId, &'a ModuleScope),
    /// An earlier REPL cell.
    Cell(ModuleId, &'a ModuleScope),
    /// A module that failed to load, or closes a cycle.
    Poisoned,
}

/// What kind of module is resolved.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModuleKind {
    File,
    /// A REPL cell: it offers everything it declares and everything it
    /// sees through the earlier cell.
    Cell,
    /// An embedder's host module: bodiless signatures.
    Host,
}

/// What resolving a module gives.
pub(crate) struct Resolution {
    pub scope: ModuleScope,
    pub diagnostics: Vec<Diagnostic>,
    /// The accesses `m.x` whose `m` is a local that hides an imported
    /// module `m` with a member `x`.
    pub hidden_modules: Vec<HiddenModule>,
    /// The module's guesses of unknown names so far: the checker's go on
    /// from them, under the same cap.
    pub(crate) guesser: Guesser,
    /// The accesses `v.f` where a local `f` hides the item `f` an
    /// import binds: a help that calls the function there does not
    /// write it bare.
    pub(crate) hidden_items: HashSet<Span>,
}

/// An access `m.x` whose head `m` is a local, where the module `m` that
/// it hides is imported and has a member `x`: if the local has no field
/// or method `x`, the module was meant.
#[derive(Clone, Debug)]
pub(crate) struct HiddenModule {
    /// The access, `m.x`.
    pub access: Span,
    /// The name `m`, of the local and of the import.
    pub name: Symbol,
    /// The module's own name: `m`, or `list` of `import list as m`.
    pub module: Symbol,
    /// What hides the module.
    pub by: HiddenBy,
}

/// What hides a module that an access means.
#[derive(Clone, Copy, Debug)]
pub(crate) enum HiddenBy {
    /// A local, bound at this span.
    Local(Span),
    /// In the REPL, the `let` of an earlier entry, which binds the name
    /// an earlier entry imported the module by.
    EarlierEntry,
}

/// What the resolver reads of a module besides its declarations.
pub(crate) struct Source<'a> {
    /// The module's text, which the quick fixes edit.
    pub text: &'a str,
    /// Whether its declarations are all of the text: a declaration that
    /// did not parse may use any import.
    pub complete: bool,
    /// For a REPL entry: each name that the `let` of an earlier entry
    /// binds where an earlier entry imported a module by that name, with
    /// the module.
    pub hidden_imports: &'a HashMap<Symbol, Symbol>,
    /// For a REPL entry: the modules that earlier entries which were
    /// refused imported.
    pub(crate) refused_imports: &'a HashSet<Symbol>,
    /// Whether `import name` would load a module other than this one:
    /// a module of the package or a key of its `[dependencies]`.
    pub importable: &'a dyn Fn(Symbol) -> bool,
}

/// The code of a string's interpolation being resolved
/// (`Resolver::interpolation`).
struct Interpolation {
    /// Whether the code is a bare name (`"\p{L}"`).
    whole: bool,
    /// Whether the code is a call of a bare name (`"{total(xs)}"`): meant
    /// as code, not as literal braces.
    call: bool,
    /// Whether a name in it resolves.
    resolved: bool,
    /// The diagnostic of its first undefined name with no help, and the
    /// name.
    first: Option<(usize, Symbol)>,
}

/// What an import of a module binds a name to, for the warning about a
/// local that hides it.
#[derive(Clone, Copy)]
enum ImportedName {
    /// The module, by its own name or an alias.
    Module(Symbol),
    /// An item of `import m.{ name }`, of the module `m`.
    Item(Symbol),
}

// ── The builtins ─────────────────────────────────────────────────────

/// The builtin pseudo-modules: what the prelude binds and what each
/// builtin module offers.
#[derive(Debug, Default)]
pub(crate) struct BuiltinScopes {
    pub prelude: Exports,
    pub modules: HashMap<ModuleId, Exports>,
}

/// The builtin definitions and scopes, built once for the process.
pub(crate) fn builtins() -> (Arc<BuiltinDefs>, Arc<BuiltinScopes>) {
    static BUILTINS: std::sync::OnceLock<(Arc<BuiltinDefs>, Arc<BuiltinScopes>)> =
        std::sync::OnceLock::new();
    let (defs, scopes) = BUILTINS.get_or_init(|| {
        let (defs, scopes) = build_builtins();
        (Arc::new(defs), Arc::new(scopes))
    });
    (defs.clone(), scopes.clone())
}

/// The builtin definition `id`; `None` for the id of a module's
/// definition.
pub(crate) fn builtin_def(id: DefId) -> Option<Def> {
    builtins().0.defs.get(id.0 as usize).cloned()
}

/// A new definition table over the builtins.
pub(crate) fn new_def_table() -> DefTable {
    DefTable::new(builtins().0)
}

/// The builtin definitions, from the builtin registry: the types, the
/// traits, each enum's variants, the prelude's functions, then each
/// module's rows. A row of a cargo feature that is not built is not
/// offered; neither are the rows of a module that is not built.
fn build_builtins() -> (BuiltinDefs, BuiltinScopes) {
    let registry = crate::builtins::registry::registry();
    let enums: HashMap<&str, &[(&str, usize)]> = registry
        .types()
        .map(|(_, ty)| (ty.name, ty.variants()))
        .filter(|(_, variants)| !variants.is_empty())
        .collect();
    let mut defs = BuiltinDefs::default();
    let mut scopes = BuiltinScopes::default();
    let add = |defs: &mut BuiltinDefs, module: ModuleId, name: Symbol, kind: DefKind| {
        let id = DefId(defs.defs.len() as u32);
        defs.defs.push(Def {
            module,
            name,
            span: Span::BUILTIN,
            vis: Vis::Pub,
            kind,
        });
        id
    };
    // The types first, so that their ids are those of
    // `defs::builtin_types`; then each enum's variants.
    let mut prelude_exports = Exports::default();
    let mut module_exports: HashMap<ModuleId, Exports> = HashMap::new();
    let mut types = Vec::new();
    for (k, (name, module)) in builtin_types().iter().enumerate() {
        let ty = TypeId(DefId(k as u32));
        let module_id = module.map_or(ModuleId::PRELUDE, |m| {
            ModuleId::builtin(m).expect("a builtin module")
        });
        let name = intern(name);
        let id = add(&mut defs, module_id, name, DefKind::Type(ty));
        debug_assert_eq!(id, ty.0);
        // (The unit type `()` is written as punctuation, never as a
        // name a scope binds.)
        if resolve(name) != "()" {
            let exports = match module {
                None => &mut prelude_exports,
                Some(_) => module_exports.entry(module_id).or_default(),
            };
            exports.types.insert(name, Binding::Def(id));
        }
        types.push((id, module_id, name));
    }
    // The traits, so that their ids are those of
    // `defs::builtin_trait_id`: the prelude's, then a module's
    // (`json.Encode`), which its module exports.
    let mut traits = Vec::new();
    for (name, module) in crate::defs::builtin_traits() {
        let name = intern(name);
        let trait_id = TraitId(DefId(defs.defs.len() as u32));
        let module_id = module.map_or(ModuleId::PRELUDE, |m| {
            ModuleId::builtin(m).expect("a builtin module")
        });
        let id = add(&mut defs, module_id, name, DefKind::Trait(trait_id));
        match module {
            None => traits.push((id, name)),
            Some(_) => {
                let exports = module_exports.entry(module_id).or_default();
                exports.types.insert(name, Binding::Def(id));
            }
        }
    }
    for (id, module_id, name) in types {
        let Some(variants) = enums.get(resolve(name).as_str()) else {
            continue;
        };
        let exports = if module_id == ModuleId::PRELUDE {
            &mut prelude_exports
        } else {
            module_exports.entry(module_id).or_default()
        };
        let mut ids = Vec::new();
        for (ordinal, (variant, arity)) in variants.iter().enumerate() {
            let variant = intern(variant);
            let v = add(
                &mut defs,
                module_id,
                variant,
                DefKind::Variant {
                    ty: TypeId(id),
                    ordinal: u16::try_from(ordinal).expect("a builtin enum's ordinal fits"),
                    arity: u16::try_from(*arity).expect("a builtin variant's arity fits"),
                },
            );
            exports.values.insert(variant, Binding::Def(v));
            ids.push(v);
        }
        defs.variants.insert(id, ids);
    }

    // The prelude's functions and traits.
    let prelude = ModuleId::PRELUDE;
    let mut exports = prelude_exports;
    for name in crate::module::builtin_free_function_names() {
        let name = intern(name);
        let id = add(&mut defs, prelude, name, DefKind::Fn);
        exports.values.insert(name, Binding::Def(id));
    }
    for (id, name) in traits {
        exports.types.insert(name, Binding::Def(id));
    }
    scopes.prelude = exports;

    // The builtin modules' functions and constants. A module that is
    // not built keeps its types and variants, so that a use of one is
    // answered with the module and the feature it needs; nothing can
    // import it (the session rejects the import).
    for module in &registry.modules {
        let id = ModuleId::builtin(module.name).expect("a builtin module");
        let mut exports = module_exports.remove(&id).unwrap_or_default();
        let mut members: Vec<Symbol> = module.enabled_rows().map(|row| intern(row.name)).collect();
        members.sort_by_key(|m| resolve(*m));
        for member in members {
            let def = add(&mut defs, id, member, DefKind::Fn);
            exports.values.insert(member, Binding::Def(def));
        }
        scopes.modules.insert(id, exports);
    }
    (defs, scopes)
}

// ── Resolving a module ───────────────────────────────────────────────

/// Resolve `program`, the module `module`: enter its definitions in
/// `defs`, bind its imports (`imports`, by the module name written after
/// `import`), and write what each name means on the AST. `source` is
/// what the warnings and their quick fixes read of the module.
pub(crate) fn resolve_module(
    program: &mut Program,
    module: ModuleId,
    kind: ModuleKind,
    imports: &HashMap<Symbol, Imported<'_>>,
    defs: &mut DefTable,
    source: Source<'_>,
) -> Resolution {
    defs.clear_module(module);
    let (_, builtins) = builtins();
    let mut scope = ModuleScope::default();
    let mut diagnostics = Vec::new();
    declare(program, module, kind, defs, &mut scope, &mut diagnostics);
    bind_imports(
        program,
        kind,
        imports,
        defs,
        &builtins,
        &mut scope,
        &mut diagnostics,
    );
    // What a declaration that did not parse would have bound is
    // declared, and what it means is unknown: a use of it is no error.
    // (A name that is declared, imported or silt's own is what it is:
    // the names are read from the tokens of what failed, and a type
    // among a variant's fields can be among them.)
    for name in &program.unknown {
        if !builtins.prelude.values.contains_key(name) {
            scope.values.entry(*name).or_insert(Binding::Poisoned);
        }
        if !builtins.prelude.types.contains_key(name) {
            scope.types.entry(*name).or_insert(Binding::Poisoned);
        }
    }
    // `let MAX_SIZE = 10`: refused, and what the name means is unknown.
    for decl in &program.decls {
        if let Decl::Let { pattern, .. } = decl
            && let Some(name) = lone_capital(pattern)
            && !scope.values.contains_key(&name)
            && !scope.types.contains_key(&name)
            && !builtins.prelude.values.contains_key(&name)
            && !builtins.prelude.types.contains_key(&name)
            && !imports.values().any(|imported| match imported {
                Imported::Cell(_, scope) => scope.exports.values.contains_key(&name),
                _ => false,
            })
        {
            diagnostics.push(capital_value(name, pattern.span));
            scope.values.insert(name, Binding::Poisoned);
        }
    }
    // The trait of an impl that names no trait is reported at the impl;
    // a call through the trait is not reported again.
    for decl in &program.decls {
        if let Decl::TraitImpl(ti) = decl
            && ti.trait_module.is_none()
            && !scope.values.contains_key(&ti.trait_name)
            && !scope.types.contains_key(&ti.trait_name)
            && !builtins.prelude.values.contains_key(&ti.trait_name)
            && !builtins.prelude.types.contains_key(&ti.trait_name)
        {
            scope.values.insert(ti.trait_name, Binding::Poisoned);
        }
    }
    // The names the imports bind, for the warning about a local that
    // hides one. (Of a REPL entry, the earlier entries' imports too,
    // which the session writes before its own declarations.)
    let mut imported_names = HashMap::new();
    for decl in &program.decls {
        let Decl::Import(target, _) = decl else {
            continue;
        };
        let module = target.module();
        if !matches!(
            imports.get(&module),
            Some(Imported::Builtin(_) | Imported::Module(..))
        ) {
            continue;
        }
        match target {
            ImportTarget::Module(name) | ImportTarget::Alias(_, name, _) => {
                imported_names.insert(*name, ImportedName::Module(module));
            }
            ImportTarget::Items(_, items) => {
                for (item, _) in items {
                    imported_names.insert(*item, ImportedName::Item(module));
                }
            }
        }
    }
    // The methods each type of the module has by an impl in it, by the
    // type's name: a misspelt name before `.m` is offered a type with `m`.
    let traits: HashMap<Symbol, &TraitDecl> = (program.decls.iter())
        .filter_map(|decl| match decl {
            Decl::Trait(t) => Some((t.name, t)),
            _ => None,
        })
        .collect();
    let mut methods = HashSet::new();
    for decl in &program.decls {
        if let Decl::TraitImpl(ti) = decl
            && ti.target_module.is_none()
        {
            let declared = (ti.trait_module.is_none()).then(|| traits.get(&ti.trait_name));
            let inherited = declared.flatten().into_iter().flat_map(|t| &t.methods);
            for m in ti.methods.iter().chain(inherited) {
                methods.insert((ti.target_type, m.name));
            }
        }
    }
    let mut resolver = Resolver {
        defs,
        methods,
        defining: Vec::new(),
        arguments: None,
        kind,
        scope: &scope,
        imports,
        builtins: &builtins,
        imported_names,
        hidden_imports: source.hidden_imports,
        refused_imports: source.refused_imports,
        importable: source.importable,
        locals: Vec::new(),
        previous: HashMap::new(),
        named_closures: Vec::new(),
        bound_now: Vec::new(),
        interpolation: None,
        text: source.text,
        own_aliases: HashMap::new(),
        diagnostics,
        hidden_modules: Vec::new(),
        first_names: first_import_names(program, &scope),
        type_vars: Vec::new(),
        header_vars: Vec::new(),
        type_receiver: false,
        used: RefCell::new(HashSet::new()),
        guesser: RefCell::new(Guesser::default()),
        hidden_items: HashSet::new(),
        first_argument: None,
    };
    resolver.alias_heads(program);
    for decl in &mut program.decls {
        resolver.decl(decl);
    }
    // What an impl refused at its header names, without a word: the
    // refusal is its error (`Program::refused_impls`).
    let reported = resolver.diagnostics.len();
    for refused in &mut program.refused_impls {
        // (The trait the module has, or of another module that module
        // exports, `geo.my_shape`, of that name but for case and `_`, if
        // it has one such: the session writes it in the refusal's help.)
        if let Some(name) = resolver.trait_spelled(refused.trait_module, refused.trait_name) {
            refused.trait_name = name;
        }
        refused.trait_res = resolver.trait_name(
            refused.trait_module,
            refused.trait_name,
            refused.trait_name_span,
        );
        // (The help names a trait the module has and may write an impl
        // of: no sealed one.)
        refused.implementable = match refused.trait_res {
            Some(Res::Def(id)) => {
                let def = resolver.defs.get(id);
                matches!(def.kind, DefKind::Trait(_))
                    && !(def.module.is_builtin()
                        && crate::defs::SEALED_TRAITS.contains(&resolve(def.name).as_str()))
            }
            _ => false,
        };
        for arg in &mut refused.trait_args {
            resolver.type_expr(arg);
        }
        resolver.type_expr(&mut refused.target);
    }
    resolver.diagnostics.truncate(reported);
    // A REPL entry's imports are for the entries after it.
    if kind == ModuleKind::File && source.complete {
        let used = resolver.used.take();
        resolver.unused_imports(program, &used, source.text);
        resolver.unused_functions(program);
    }
    let own_aliases = std::mem::take(&mut resolver.own_aliases);
    let mut diagnostics = resolver.diagnostics;
    one_error_per_module(&mut diagnostics);
    let hidden_modules = resolver.hidden_modules;
    let guesser = resolver.guesser.into_inner();
    let hidden_items = resolver.hidden_items;
    for (alias, ty) in own_aliases {
        defs.set_alias_type(alias, ty);
    }
    Resolution {
        scope,
        diagnostics,
        hidden_modules,
        guesser,
        hidden_items,
    }
}

/// Keep, of the errors of a module not imported, the first of each
/// module: one import mends every use, which the note counts.
fn one_error_per_module(diagnostics: &mut Vec<Diagnostic>) {
    let mut first: HashMap<String, (usize, usize)> = HashMap::new();
    let mut keep = Vec::with_capacity(diagnostics.len());
    for d in std::mem::take(diagnostics) {
        if d.code == Code::ModuleNotImported {
            if let Some((_, more)) = first.get_mut(&d.message) {
                *more += 1;
                continue;
            }
            first.insert(d.message.clone(), (keep.len(), 0));
        }
        keep.push(d);
    }
    for (_, (at, more)) in first {
        if more > 0 {
            let places = if more == 1 { "place" } else { "places" };
            keep[at].notes.push(format!(
                "the module is used without its import in {more} more {places}"
            ));
        }
    }
    *diagnostics = keep;
}

/// A type has at most 65,536 variants: an ordinal is a `u16`.
const VARIANTS: (&str, usize) = ("variants of a type", u16::MAX as usize + 1);
/// A variant has at most 65,535 fields: its arity is a `u16`.
const VARIANT_FIELDS: (&str, usize) = ("fields of a variant", u16::MAX as usize);
/// A type has at most 65,536 parameters: the index of one is a `u16`.
const TYPE_PARAMS: (&str, usize) = ("parameters of a type", u16::MAX as usize + 1);
/// An impl's header has at most 65,536 type variables: a decoder
/// numbers them as a type's parameters.
pub(super) const IMPL_TYPE_VARS: (&str, usize) =
    ("type variables of an impl", u16::MAX as usize + 1);
/// An impl's header has at most 65,536 bounds, a definition (with its
/// impl's header, for a method) as many: the place of one is a `u16`.
pub(super) const IMPL_BOUNDS: (&str, usize) = ("bounds of an impl", u16::MAX as usize + 1);
pub(super) const DEFINITION_BOUNDS: (&str, usize) =
    ("bounds of a definition", u16::MAX as usize + 1);

/// Refuse `count` of `what` past `max`, with the wording of every
/// compile limit, at `span`.
pub(super) fn refuse_past_limit(
    count: usize,
    (what, max): (&'static str, usize),
    span: Span,
    diagnostics: &mut Vec<Diagnostic>,
) {
    if count > max {
        let limit = crate::bytecode::ops::Limit { what, count, max };
        diagnostics.push(crate::bytecode::emit::limit_diagnostic(limit, span));
    }
}

/// The name of a pattern that is a capital name alone, `MAX_SIZE`: a
/// variant without fields, or a value's name with the wrong letter.
fn lone_capital(pattern: &Pattern) -> Option<Symbol> {
    match &pattern.kind {
        PatternKind::Constructor {
            qualifier,
            name,
            args,
            ..
        } if qualifier.is_empty() && args.is_empty() && pattern.res.is_none() => Some(*name),
        _ => None,
    }
}

/// The error of a `let` or a parameter at `span` whose whole pattern is
/// the capital name `name`, no variant in scope.
fn capital_value(name: Symbol, span: Span) -> Diagnostic {
    let text = resolve(name);
    Diagnostic::error(
        Code::NameCase,
        span,
        format!("'{text}' starts with a capital: a value's name starts with a lower-case letter"),
    )
    .with_help(format!("write `{}`", crate::parser::lower_name(&text)))
}

/// Enter the definitions of `program` and bind them in `scope`. A type
/// with more variants, variant fields or parameters than their numbers
/// can say is refused here, into `diagnostics`.
fn declare(
    program: &Program,
    module: ModuleId,
    kind: ModuleKind,
    defs: &mut DefTable,
    scope: &mut ModuleScope,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let vis = |is_pub: bool| {
        if is_pub || kind != ModuleKind::File {
            Vis::Pub
        } else {
            Vis::Private
        }
    };
    let mut own: Vec<(Symbol, DefId, bool)> = Vec::new();
    // (The module's variants, whichever declarations come first: a trait
    // of one of their names is refused and takes no name, `refused_trait`.)
    let own_variants = own_variant_names(program);
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) => {
                let def_kind = if kind == ModuleKind::Host {
                    DefKind::Host
                } else {
                    DefKind::Fn
                };
                let id = defs.add(Def {
                    module,
                    name: f.name,
                    span: f.name_span,
                    vis: vis(f.is_pub),
                    kind: def_kind,
                });
                own.push((f.name, id, false));
            }
            Decl::Let {
                pattern, is_pub, ..
            } => {
                for (name, span) in pattern.binders() {
                    let id = defs.add(Def {
                        module,
                        name,
                        span,
                        vis: vis(*is_pub),
                        kind: DefKind::Let,
                    });
                    own.push((name, id, false));
                }
            }
            Decl::Type(td) => {
                let placeholder = DefKind::TypeAlias;
                // (A REPL entry's types are every later entry's. A host
                // module's opaque type is built by its functions only.)
                let type_vis = match td.is_opaque && kind != ModuleKind::Cell {
                    true => Vis::Opaque,
                    false => vis(td.is_pub),
                };
                let id = defs.add(Def {
                    module,
                    name: td.name,
                    span: td.name_span,
                    vis: type_vis,
                    kind: placeholder,
                });
                let ty = TypeId(id);
                refuse_past_limit(td.params.len(), TYPE_PARAMS, td.name_span, diagnostics);
                match &td.body {
                    TypeBody::Alias(_) => {}
                    TypeBody::Record(_) => set_kind(defs, id, DefKind::Type(ty)),
                    TypeBody::Enum(variants) => {
                        set_kind(defs, id, DefKind::Type(ty));
                        refuse_past_limit(variants.len(), VARIANTS, td.name_span, diagnostics);
                        for (ordinal, variant) in variants.iter().enumerate() {
                            let arity = variant.fields.len();
                            refuse_past_limit(
                                arity,
                                VARIANT_FIELDS,
                                variant.name_span,
                                diagnostics,
                            );
                            // (A refused type's numbers past the limit
                            // are never read: the program does not run.)
                            let v = defs.add(Def {
                                module,
                                name: variant.name,
                                span: variant.name_span,
                                vis: vis(td.is_pub),
                                kind: DefKind::Variant {
                                    ty,
                                    ordinal: u16::try_from(ordinal).unwrap_or(u16::MAX),
                                    arity: u16::try_from(arity).unwrap_or(u16::MAX),
                                },
                            });
                            defs.add_variant(id, v);
                            own.push((variant.name, v, false));
                        }
                    }
                }
                own.push((td.name, id, true));
            }
            Decl::Trait(t) => {
                let id = defs.add(Def {
                    module,
                    name: t.name,
                    span: t.name_span,
                    vis: vis(t.is_pub),
                    kind: DefKind::TypeAlias,
                });
                set_kind(defs, id, DefKind::Trait(TraitId(id)));
                // A trait named like a type or a variant of the prelude,
                // or like a variant of the module, is refused where it is
                // declared (`register_trait_decl_user`) and takes no name:
                // `Int` in the module stays the type, `Some` and `Foo` the
                // variants.
                match refused_trait(t.name, |name| own_variants.contains(&name)) {
                    true => {
                        scope.refused_traits.insert(t.name);
                        scope.exports.refused_traits.insert(t.name);
                    }
                    false => own.push((t.name, id, true)),
                }
            }
            Decl::TraitImpl(_) | Decl::Import(..) => {}
        }
    }
    for (name, id, is_type) in own {
        let def = *defs.get(id);
        let namespace = if is_type {
            &mut scope.types
        } else {
            &mut scope.values
        };
        bind_variant_aware(namespace, name, id, defs);
        if def.vis != Vis::Private {
            let exported = if is_type {
                &mut scope.exports.types
            } else {
                &mut scope.exports.values
            };
            bind_variant_aware(exported, name, id, defs);
        } else {
            scope.exports.private.entry(name).or_insert(id);
        }
    }
}

/// The names of the variants `program` declares.
fn own_variant_names(program: &Program) -> HashSet<Symbol> {
    (program.decls.iter())
        .filter_map(|decl| match decl {
            Decl::Type(td) => match &td.body {
                TypeBody::Enum(variants) => Some(variants.iter().map(|v| v.name)),
                _ => None,
            },
            _ => None,
        })
        .flatten()
        .collect()
}

/// Whether a trait named `name` is refused at its declaration
/// (`TypeChecker::register_trait_decl_user` says why): a name of a type or
/// a variant of the prelude (`trait Int`, `trait Some`), or of a variant of
/// the module itself (`is_own_variant`). Such a trait takes no name.
pub(crate) fn refused_trait(name: Symbol, is_own_variant: impl Fn(Symbol) -> bool) -> bool {
    let text = resolve(name);
    crate::builtins::registry::is_prelude_type(&text)
        || crate::builtins::registry::is_prelude_variant(&text)
        || is_own_variant(name)
}

/// Change the kind of the definition `id`, entered a moment ago: a type
/// or trait is named by its own id, known once it has one.
fn set_kind(defs: &mut DefTable, id: DefId, kind: DefKind) {
    defs.set_kind(id, kind);
}

/// Bind `name` to the definition `id` in `namespace`. A variant whose name
/// another enum's variant has already is bound to the ambiguity set of
/// both; any other name keeps its first binding (a name declared twice is
/// reported by the parser).
fn bind_variant_aware(
    namespace: &mut HashMap<Symbol, Binding>,
    name: Symbol,
    id: DefId,
    defs: &DefTable,
) {
    let is_variant = |id: DefId| matches!(defs.get(id).kind, DefKind::Variant { .. });
    match namespace.get_mut(&name) {
        None => {
            namespace.insert(name, Binding::Def(id));
        }
        Some(Binding::Def(existing)) if is_variant(*existing) && is_variant(id) => {
            if *existing != id {
                let first = *existing;
                namespace.insert(name, Binding::Ambiguous(vec![first, id]));
            }
        }
        Some(Binding::Ambiguous(ids)) if is_variant(id) => {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        Some(_) => {}
    }
}

/// Bind the names the imports of `program` bring, the imports taken in
/// their one order (`crate::ast::imports_in_order`): of two imports
/// that bind one name, which the parser reports, the one `silt fmt`
/// writes first is the binding, whichever line stands first.
fn bind_imports(
    program: &Program,
    kind: ModuleKind,
    imports: &HashMap<Symbol, Imported<'_>>,
    defs: &DefTable,
    builtins: &BuiltinScopes,
    scope: &mut ModuleScope,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut item_bindings: HashMap<Symbol, (Binding, Span)> = HashMap::new();
    for decl in crate::ast::imports_in_order(&program.decls) {
        let Decl::Import(target, span) = decl else {
            continue;
        };
        let module = target.module();
        let imported = imports.get(&module).copied().unwrap_or(Imported::Poisoned);
        let exports: Option<&Exports> = match imported {
            Imported::Builtin(id) => builtins.modules.get(&id),
            Imported::Module(_, s) | Imported::Cell(_, s) => Some(&s.exports),
            Imported::Poisoned => None,
        };
        let module_binding = match imported {
            Imported::Builtin(id) | Imported::Module(id, _) | Imported::Cell(id, _) => {
                Binding::Module(id)
            }
            Imported::Poisoned => Binding::Poisoned,
        };
        match target {
            ImportTarget::Module(m) => {
                bind_module(scope, *m, module_binding, *span, defs);
            }
            ImportTarget::Alias(module, alias, alias_span) => {
                // `list.` always means the builtin `list`, so no other
                // module can be imported under its name. (An import that
                // failed is reported where it is, once.)
                if *alias != *module
                    && !matches!(imported, Imported::Poisoned)
                    && crate::module::is_builtin_module(&alias.to_string())
                {
                    diagnostics.push(Diagnostic::error(
                        Code::ModuleNamedLikeBuiltin,
                        *alias_span,
                        format!(
                            "`{alias}` is a builtin module: import `{module}` under another name"
                        ),
                    ));
                }
                bind_module(scope, *alias, module_binding, *span, defs);
            }
            ImportTarget::Items(m, items) => {
                let is_cell = matches!(imported, Imported::Cell(..));
                for (item, item_span) in items {
                    // An item two `import m.{ ... }` lines bind: fine when
                    // both name one definition, an error otherwise.
                    let named = exports.and_then(|e| e.member(*item)).cloned();
                    match item_bindings.get(item) {
                        Some((first, _)) if Some(first) == named.as_ref() => continue,
                        Some((_, first_span)) => {
                            diagnostics.push(
                                Diagnostic::error(
                                    Code::DuplicateTopLevel,
                                    *item_span,
                                    format!(
                                        "'{item}' is bound twice at the top level: by the import \
                                         and by the import here"
                                    ),
                                )
                                .with_label(*first_span, "first bound here, by the import")
                                .with_note("a top-level name can be bound only once"),
                            );
                            continue;
                        }
                        None => {
                            if let Some(binding) = &named {
                                item_bindings.insert(*item, (binding.clone(), *item_span));
                            }
                        }
                    }
                    let Some(exports) = exports else {
                        scope.values.entry(*item).or_insert(Binding::Poisoned);
                        scope.types.entry(*item).or_insert(Binding::Poisoned);
                        continue;
                    };
                    let value = exports.values.get(item).cloned();
                    let ty = exports.types.get(item).cloned();
                    // A trait the module refused at its declaration: it
                    // was reported there, and it binds nothing here
                    // (`Int` stays the prelude's type, `Some` its
                    // variant); a use of it as a trait is not
                    // reported again.
                    if value.is_none() && ty.is_none() && exports.refused_traits.contains(item) {
                        scope.refused_traits.insert(*item);
                        if let Imported::Module(id, _)
                        | Imported::Cell(id, _)
                        | Imported::Builtin(id) = imported
                        {
                            scope.refused_imports.insert(*item, id);
                        }
                        continue;
                    }
                    if value.is_none() && ty.is_none() {
                        let builtin = match imported {
                            Imported::Builtin(id) => id.builtin_name(),
                            _ => None,
                        };
                        diagnostics.push(missing_item(*m, builtin, *item, *item_span, exports));
                        scope.values.entry(*item).or_insert(Binding::Poisoned);
                        continue;
                    }
                    if let Some(Binding::Ambiguous(ids)) = &value {
                        diagnostics.push(ambiguous_import(*m, *item, *item_span, ids, defs));
                        scope.values.entry(*item).or_insert(Binding::Poisoned);
                        continue;
                    }
                    if let Some(binding) = value {
                        bind_imported(&mut scope.values, *item, binding.clone(), defs);
                        if kind == ModuleKind::Cell && is_cell {
                            bind_imported(&mut scope.exports.values, *item, binding, defs);
                        }
                    }
                    // A REPL session is one module: a trait of an earlier
                    // entry and a variant of the entry at hand of one name
                    // are refused, as in a file (`refused_trait`); the entry
                    // that comes second is the one refused.
                    if is_cell {
                        refuse_across_entries(
                            program,
                            *item,
                            ty.as_ref(),
                            defs,
                            scope,
                            diagnostics,
                        );
                    }
                    // A trait imported by item that a variant of the module
                    // names: in an expression the name is the variant, so
                    // none of its methods could be called here. Refused at
                    // the import, as a trait declared so is; it takes no
                    // name. (A REPL session is one module: the variant may
                    // be an earlier entry's, and the import an earlier
                    // entry's, carried here; then the variant, which comes
                    // second, is the one refused.)
                    if !is_cell
                        && let Some(Binding::Def(id)) = &ty
                        && matches!(defs.get(*id).kind, DefKind::Trait(_))
                        && let Some((enum_name, own_span)) =
                            variant_of_name(program, scope, defs, *item)
                    {
                        let diagnostic = match own_span {
                            // The import is an earlier entry's.
                            Some(variant_span)
                                if kind == ModuleKind::Cell
                                    && item_span.file != variant_span.file =>
                            {
                                Diagnostic::error(
                                    Code::InvalidTraitDeclaration,
                                    variant_span,
                                    format!(
                                        "variant '{enum_name}.{item}' takes the name of trait \
                                         '{item}', which an earlier entry imported from `{m}`"
                                    ),
                                )
                                .with_help(format!(
                                    "choose another name for the variant: in an expression \
                                     `{item}` would be the variant, so no method of the trait \
                                     could be called"
                                ))
                            }
                            _ => Diagnostic::error(
                                Code::InvalidTraitDeclaration,
                                *item_span,
                                format!(
                                    "the trait '{item}' imported here takes the name of variant \
                                     '{enum_name}.{item}' of {}",
                                    match own_span {
                                        Some(_) => "this module",
                                        None => "an earlier entry",
                                    }
                                ),
                            )
                            .with_help(format!(
                                "import the module and write the trait with it, `import {m}` and \
                                 `{m}.{item}`: in an expression `{item}` is the variant, so no \
                                 method of the trait could be called"
                            )),
                        };
                        diagnostics.push(diagnostic);
                        scope.refused_traits.insert(*item);
                        continue;
                    }
                    if let Some(binding) = ty {
                        // An enum imported from an earlier REPL cell
                        // brings its variants: the cell saw them.
                        if is_cell && let Binding::Def(id) = &binding {
                            for v in defs.variants(*id).to_vec() {
                                let name = defs.get(v).name;
                                bind_variant_aware(&mut scope.implied, name, v, defs);
                                if kind == ModuleKind::Cell {
                                    bind_variant_aware(&mut scope.exports.values, name, v, defs);
                                }
                            }
                        }
                        bind_imported(&mut scope.types, *item, binding.clone(), defs);
                        if kind == ModuleKind::Cell && is_cell {
                            bind_imported(&mut scope.exports.types, *item, binding, defs);
                        }
                    }
                }
            }
        }
    }
}

/// The variants the module names bare, each with its enum: its own, the
/// ones it imports (an earlier REPL entry's among them) and the
/// prelude's. A message about a name wanted as a type or a trait says so
/// where the name is one of them (`TypeChecker::what_the_name_is`).
pub(crate) fn bare_variants(
    scope: &ModuleScope,
    defs: &DefTable,
) -> HashMap<Symbol, crate::defs::TypeId> {
    let (_, builtins) = builtins();
    let mut out = HashMap::new();
    let bindings = (scope.values.iter())
        .chain(scope.implied.iter())
        .chain(builtins.prelude.values.iter());
    for (name, binding) in bindings {
        if let Binding::Def(id) = binding
            && let DefKind::Variant { ty, .. } = defs.get(*id).kind
        {
            out.entry(*name).or_insert(ty);
        }
    }
    out
}

/// Each module the module binds by a name (`import m`, `import m as n`),
/// with the name of its first import: a module imported twice is named by
/// its first import in messages and in the editor alike (`import da`, then
/// `import da as errs`: `da`). The bindings of the scope come in no order;
/// the imports of `program` do.
pub(crate) fn first_import_names(
    program: &Program,
    scope: &ModuleScope,
) -> HashMap<ModuleId, Symbol> {
    let mut out = HashMap::new();
    for decl in &program.decls {
        let Decl::Import(target, _) = decl else {
            continue;
        };
        let bound = match target {
            ImportTarget::Module(name) | ImportTarget::Alias(_, name, _) => *name,
            ImportTarget::Items(..) => continue,
        };
        if let Some(Binding::Module(id)) = scope.values.get(&bound) {
            out.entry(*id).or_insert(bound);
        }
    }
    out
}

/// The enum of a variant named `name` the module sees, and where the
/// module declares it: one of its own (with its span), or, in a REPL
/// entry, one of an earlier entry's enum (no span: the entry sees it
/// through the enum, `scope.implied`). None for no such variant.
fn variant_of_name(
    program: &Program,
    scope: &ModuleScope,
    defs: &DefTable,
    name: Symbol,
) -> Option<(Symbol, Option<Span>)> {
    let own = (program.decls.iter()).find_map(|decl| match decl {
        Decl::Type(td) => match &td.body {
            TypeBody::Enum(vs) => vs
                .iter()
                .find(|v| v.name == name)
                .map(|v| (td.name, Some(v.name_span))),
            _ => None,
        },
        _ => None,
    });
    own.or_else(|| {
        let id = match scope.implied.get(&name)? {
            Binding::Def(id) => *id,
            Binding::Ambiguous(ids) => *ids.first()?,
            _ => return None,
        };
        match defs.get(id).kind {
            DefKind::Variant { ty, .. } => Some((defs.get(ty.0).name, None)),
            _ => None,
        }
    })
}

/// For a REPL entry `program`, the item `item` it takes from the earlier
/// entries (`ty`, its binding as a type or trait): a trait of an earlier
/// entry beside a variant the entry declares is refused at the variant;
/// an enum of an earlier entry with a variant the entry declares a trait
/// of is refused at the trait, with the wording of a file. (A REPL session
/// is one module, `refused_trait`.)
fn refuse_across_entries(
    program: &Program,
    item: Symbol,
    ty: Option<&Binding>,
    defs: &DefTable,
    scope: &mut ModuleScope,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(Binding::Def(id)) = ty else {
        return;
    };
    let variants_declared = (program.decls.iter()).filter_map(|decl| match decl {
        Decl::Type(td) => match &td.body {
            TypeBody::Enum(vs) => Some(vs.iter().map(move |v| (td.name, v))),
            _ => None,
        },
        _ => None,
    });
    let traits_declared = (program.decls.iter()).filter_map(|decl| match decl {
        Decl::Trait(t) => Some(t),
        _ => None,
    });
    match defs.get(*id).kind {
        // An earlier entry's trait; a variant of its name here.
        DefKind::Trait(_) => {
            for (enum_name, variant) in variants_declared.flatten() {
                if variant.name == item {
                    diagnostics.push(
                        Diagnostic::error(
                            Code::InvalidTraitDeclaration,
                            variant.name_span,
                            format!(
                                "variant '{enum_name}.{item}' takes the name of trait '{item}' \
                                 of an earlier entry"
                            ),
                        )
                        .with_help(format!(
                            "choose another name for the variant or the trait: in an expression \
                             `{item}` would be the variant, so no method of the trait could be \
                             called"
                        )),
                    );
                }
            }
        }
        // An earlier entry's enum; a trait here named like one of its
        // variants.
        DefKind::Type(_) => {
            for variant in defs.variants(*id).to_vec() {
                let name = defs.get(variant).name;
                // (Once: the entry may see two enums with a variant of
                // the name, or declare one itself, `declare`.)
                if scope.refused_traits.contains(&name) {
                    continue;
                }
                for t in traits_declared.clone().filter(|t| t.name == name) {
                    diagnostics.push(
                        Diagnostic::error(
                            Code::InvalidTraitDeclaration,
                            t.name_span,
                            format!(
                                "trait '{name}' takes the name of variant '{item}.{name}' of an \
                                 earlier entry"
                            ),
                        )
                        .with_help(format!(
                            "choose another name for the trait: in an expression `{name}` is the \
                             variant, so no method of the trait could be called"
                        )),
                    );
                    scope.refused_traits.insert(name);
                    if matches!(scope.types.get(&name), Some(Binding::Def(own)) if matches!(defs.get(*own).kind, DefKind::Trait(_)))
                    {
                        scope.types.remove(&name);
                    }
                }
            }
        }
        _ => {}
    }
}

/// Bind the module that the import at `span` names. A function or a
/// `let` of the same file that has the name too is bound twice, which
/// the parser reports; what a use of the name means is unknown then, and
/// no further error. (An import of an earlier REPL entry gives way.)
fn bind_module(
    scope: &mut ModuleScope,
    name: Symbol,
    module: Binding,
    span: Span,
    defs: &DefTable,
) {
    let held = scope.values.entry(name).or_insert_with(|| module);
    if let Binding::Def(id) = held {
        let def = defs.get(*id);
        if def.span.file == span.file && !matches!(def.kind, DefKind::Variant { .. }) {
            *held = Binding::Poisoned;
        }
    }
}

/// Bind an imported item: a variant joins the ambiguity set of a
/// same-named variant in scope; anything else keeps the binding in scope
/// (the parser reports a name bound twice).
fn bind_imported(
    namespace: &mut HashMap<Symbol, Binding>,
    name: Symbol,
    binding: Binding,
    defs: &DefTable,
) {
    match binding {
        Binding::Def(id) => bind_variant_aware(namespace, name, id, defs),
        other => {
            namespace.entry(name).or_insert(other);
        }
    }
}

/// The help for a type of the prelude written through a module
/// (`channel.Channel`, `time.Int`, `result.Result`):
/// a builtin type that no builtin module declares, or `Option` and
/// `Result`. The bare name is the type.
fn prelude_type_help(name: &str) -> Option<String> {
    crate::builtins::registry::is_prelude_type(name)
        .then(|| format!("`{name}` is in the prelude: write `{name}` without a module"))
}

/// `import m.{ item }` where `m` does not offer `item`.
fn missing_item(
    module: Symbol,
    builtin: Option<&str>,
    item: Symbol,
    span: Span,
    exports: &Exports,
) -> Diagnostic {
    // A member of a builtin module that this build lacks.
    if let Some(builtin) = builtin
        && let Some(feature) = crate::module::member_missing_feature(builtin, &resolve(item))
    {
        return Diagnostic::error(
            Code::NotExported,
            span,
            crate::module::needs_feature(&format!("`{builtin}.{item}`"), feature),
        )
        .with_help(format!("rebuild silt with `--features {feature}`"));
    }
    if exports.private.contains_key(&item) {
        return Diagnostic::error(
            Code::PrivateItem,
            span,
            format!("'{item}' is private to module '{module}'"),
        )
        .with_help(format!(
            "mark it `pub` in module '{module}' to import it from another module"
        ));
    }
    let candidates: Vec<String> = exports
        .values
        .keys()
        .chain(exports.types.keys())
        .map(|name| resolve(*name))
        .collect();
    let mut d = Diagnostic::error(
        Code::NotExported,
        span,
        format!("module '{module}' has no member '{item}'"),
    );
    if let Some(help) = prelude_type_help(&resolve(item)) {
        d = d.with_help(help);
    } else if let Some(similar) = suggest_similar(&resolve(item), candidates.iter()) {
        d = d.with_help(format!("did you mean `{similar}`?"));
    }
    d
}

/// `import m.{ Red }` where two enums of `m` declare `Red`.
fn ambiguous_import(
    module: Symbol,
    item: Symbol,
    span: Span,
    ids: &[DefId],
    defs: &DefTable,
) -> Diagnostic {
    let enums: Vec<String> = ids
        .iter()
        .filter_map(|id| defs.variant_type(*id))
        .map(|ty| resolve(ty.name))
        .collect();
    let mut d = Diagnostic::error(
        Code::AmbiguousVariant,
        span,
        format!(
            "'{item}' is a variant of more than one enum of module '{module}' ({})",
            enums.join(", ")
        ),
    );
    if let Some(first) = enums.first() {
        d = d.with_help(format!(
            "import the enum instead and write `{first}.{item}`: `import {module}.{{ {first} }}`"
        ));
    }
    d
}

// ── The walk ─────────────────────────────────────────────────────────

/// What a name in a value position is.
enum Found {
    Local,
    Binding(Binding),
}

/// How a name is written, for messages: `Red`, `m.Red`, `m.C.Red`.
fn written(segments: &[Symbol]) -> String {
    segments
        .iter()
        .map(|s| resolve(*s))
        .collect::<Vec<_>>()
        .join(".")
}

/// The help for a `_` written as a value outside a call's arguments.
const PLACEHOLDER_VALUE_HELP: &str = "`_` matches anything in a pattern; it is not a value";

/// Whether `e` is a `_` written as a value.
pub(super) fn is_placeholder(e: &Expr) -> bool {
    matches!(e.kind, ExprKind::Ident(name) if resolve(name) == "_")
}

/// The help for a call with `_` among its arguments, `piped` when the
/// call is the right side of `|>`: the closure that takes the value in
/// the place of the `_`, written with the callee and the arguments that
/// are a name or a short literal (others are `...`). The closure's
/// parameters are names that `in_scope` says name nothing, so that none
/// hides what an argument uses. After `|>` the closure takes the piped
/// value; a `_` that is the first argument there is what `|>` already
/// does.
fn placeholder_help(
    callee: &Expr,
    args: &[Expr],
    piped: bool,
    in_scope: impl Fn(&str) -> bool,
) -> String {
    const NONE: &str = "silt has no placeholder arguments; write a closure";
    let Some(callee) = shown_path(callee) else {
        return NONE.to_string();
    };
    let holes = args.iter().filter(|a| is_placeholder(a)).count();
    if piped && holes > 1 {
        return NONE.to_string();
    }
    if piped && args.first().is_some_and(is_placeholder) {
        let rest: Vec<String> = args[1..].iter().map(shown_arg).collect();
        let call = match rest.is_empty() {
            true => callee,
            false => format!("{callee}({})", rest.join(", ")),
        };
        return format!("`|>` passes the value as the first argument: write `|> {call}`");
    }
    let shown: Vec<String> = args.iter().map(shown_arg).collect();
    let params: Vec<String> = ["x", "y", "z", "a", "b", "c"]
        .into_iter()
        .map(str::to_string)
        .chain((1..).map(|n| format!("x{n}")))
        .filter(|name| !in_scope(name))
        .take(holes)
        .collect();
    let mut fill = params.iter();
    let written: Vec<&str> = args
        .iter()
        .zip(&shown)
        .map(|(a, shown)| match is_placeholder(a) {
            true => fill.next().map_or("", String::as_str),
            false => shown.as_str(),
        })
        .collect();
    let closure = format!(
        "{{ {} -> {callee}({}) }}",
        params.join(", "),
        written.join(", ")
    );
    match piped {
        true => format!("{NONE}: `|> {closure}`"),
        false => format!("{NONE}: `{closure}`"),
    }
}

/// `f`, `list.map`, `a.b.c` as written, for a name or a field access of
/// names.
pub(super) fn shown_path(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Ident(name) if !is_placeholder(e) => Some(resolve(*name)),
        ExprKind::FieldAccess(base, field, _) => Some(format!("{}.{field}", shown_path(base)?)),
        _ => None,
    }
}

/// An argument as the help shows it: as written when it is a name, a
/// field of one or a short literal; `{ ... }` for a closure, `...` for
/// anything else.
pub(super) fn shown_arg(e: &Expr) -> String {
    match &e.kind {
        ExprKind::Int(n) => n.to_string(),
        ExprKind::Float(f) => {
            let written = format!("{f:?}");
            match f.is_finite() && !written.contains('e') {
                true => written,
                false => "...".to_string(),
            }
        }
        ExprKind::Unary(UnaryOp::Neg, n)
            if matches!(n.kind, ExprKind::Int(_) | ExprKind::Float(_)) =>
        {
            format!("-{}", shown_arg(n))
        }
        ExprKind::Bool(b) => b.to_string(),
        ExprKind::StringLit(s) => {
            crate::diagnostic::short_string_literal(s).unwrap_or_else(|| "...".to_string())
        }
        ExprKind::Unit => "()".to_string(),
        ExprKind::Lambda { .. } => "{ ... }".to_string(),
        _ => shown_path(e).unwrap_or_else(|| "...".to_string()),
    }
}

/// A type given as a value, as a program writes it: `Int`, `json.Value`,
/// `List(Int)`, `(Int, String)`, a `Tuple(Int, Int)` in it as the tuple
/// type `(Int, Int)`; `None` when a part is no type spelling, or is a
/// `Tuple(..)` of fewer than two parts, which no tuple type is.
pub(super) fn shown_type(e: &Expr) -> Option<String> {
    let all = |es: &[Expr]| -> Option<String> {
        Some(
            es.iter()
                .map(shown_type)
                .collect::<Option<Vec<_>>>()?
                .join(", "),
        )
    };
    match &e.kind {
        ExprKind::Call(callee, args) if is_tuple_name(callee) => match args.len() {
            0 | 1 => None,
            _ => Some(format!("({})", all(args)?)),
        },
        ExprKind::Call(callee, args) => Some(format!("{}({})", shown_path(callee)?, all(args)?)),
        ExprKind::Tuple(elems) => Some(format!("({})", all(elems)?)),
        ExprKind::Unit => Some("()".to_string()),
        _ => shown_path(e),
    }
}

/// Whether `e` is the bare name `Tuple`.
pub(super) fn is_tuple_name(e: &Expr) -> bool {
    matches!(e.kind, ExprKind::Ident(name) if resolve(name) == "Tuple")
}

struct Resolver<'a> {
    defs: &'a DefTable,
    kind: ModuleKind,
    scope: &'a ModuleScope,
    imports: &'a HashMap<Symbol, Imported<'a>>,
    builtins: &'a BuiltinScopes,
    /// What each name an import binds is bound to.
    imported_names: HashMap<Symbol, ImportedName>,
    /// See [`Source::hidden_imports`].
    hidden_imports: &'a HashMap<Symbol, Symbol>,
    /// See [`Source::refused_imports`].
    refused_imports: &'a HashSet<Symbol>,
    /// See [`Source::importable`].
    importable: &'a dyn Fn(Symbol) -> bool,
    /// The local bindings in scope, innermost last.
    locals: Vec<Vec<Local>>,
    /// Top-level names that mean an earlier REPL cell's definition while
    /// the initializer of a cell's `let` that binds them again is
    /// resolved (`let x = x + 1`).
    previous: HashMap<Symbol, Binding>,
    /// The closures of `let f = { … }` being resolved, innermost last:
    /// in each, `f` is the closure itself.
    named_closures: Vec<NamedClosure>,
    /// The names of the local `let`s whose value, not a closure, is
    /// being resolved: a name there is not yet bound.
    bound_now: Vec<Symbol>,
    /// The code of a string's interpolation being resolved, if any. When
    /// no name in it resolves, it was most likely meant as text
    /// (`"\p{L}"`, `"fn f(x) { x + 1 }"`): its first undefined name is
    /// told about literal braces.
    interpolation: Option<Interpolation>,
    /// The module's text: whether a string literal is a raw one.
    text: &'a str,
    /// The type each alias the module declares names by its head (see
    /// `DefTable::through_alias`, which has those of other modules).
    own_aliases: HashMap<DefId, DefId>,
    diagnostics: Vec<Diagnostic>,
    hidden_modules: Vec<HiddenModule>,
    /// Each module the module binds by a name, by the name of its first
    /// import (`first_import_names`): a message names a module so.
    first_names: HashMap<ModuleId, Symbol>,
    /// The type variables of the signature of the function or method
    /// being resolved and of the header of its impl: `a.empty()` calls a
    /// method of a bound of `a` where no value is named `a`.
    type_vars: Vec<Symbol>,
    /// The type parameters of the header of the impl whose methods are
    /// resolved, and `Self` there and in a trait's default bodies: a call
    /// may give one as a type (`json.decode(v, Tree(a))`).
    header_vars: Vec<Symbol>,
    /// Whether the call resolved next is a type before a dot (`Box(a)`
    /// of `Box(a).zero()`), whose arguments may name type variables of
    /// `type_vars` as types.
    type_receiver: bool,
    /// The top-level names looked up: an import whose name is not among
    /// them is unused.
    used: RefCell<HashSet<Symbol>>,
    /// The module's guesses of what an unknown name meant.
    guesser: RefCell<Guesser>,
    /// See [`Resolution::hidden_items`].
    hidden_items: HashSet<Span>,
    /// The builtin module of the literal first argument of the call whose
    /// callee is resolved (`list` of `length([1])`).
    first_argument: Option<&'static str>,
    /// The number of arguments of the call whose callee is resolved.
    arguments: Option<usize>,
    /// Each type of the module with a method of an impl in it, by name.
    methods: HashSet<(Symbol, Symbol)>,
    /// The names the top-level `let` whose value is resolved binds: no
    /// guess offers one.
    defining: Vec<String>,
}

/// A local binding in scope.
struct Local {
    name: Symbol,
    /// Where it is bound.
    at: Span,
    /// Whether a use of it was resolved.
    used: bool,
    /// The edits that rename it to `_name`, for a `let` or pattern name,
    /// which is warned about when nothing uses it. `None` for a
    /// parameter, which a caller, a trait or a callback fixes.
    rename: Option<Vec<(Span, std::string::String)>>,
    /// A raw string in its scope with `{name}` in it, as text: what
    /// may have been meant as a use.
    in_raw_string: Option<Span>,
}

/// The names `pattern` binds, each with where it is bound and the edits
/// that rename it to `_name`: in every alternative of an or-pattern, and
/// as `field: _field` for a field of a record pattern written alone.
fn binder_renames(pattern: &Pattern) -> Vec<(Symbol, Span, Vec<(Span, std::string::String)>)> {
    fn walk(p: &Pattern, out: &mut Vec<(Symbol, Span, Vec<(Span, std::string::String)>)>) {
        match &p.kind {
            PatternKind::Ident(name) => {
                out.push((*name, p.span, vec![(p.span, format!("_{name}"))]))
            }
            PatternKind::Record { fields, .. } => {
                for (field, field_span, sub) in fields {
                    match sub {
                        Some(sub) => walk(sub, out),
                        None => out.push((
                            *field,
                            *field_span,
                            vec![(*field_span, format!("{field}: _{field}"))],
                        )),
                    }
                }
            }
            // The names are the first alternative's; each is renamed in
            // every alternative.
            PatternKind::Or(alts) => {
                let mut first = Vec::new();
                if let Some(alt) = alts.first() {
                    walk(alt, &mut first);
                }
                for alt in alts.iter().skip(1) {
                    let mut more = Vec::new();
                    walk(alt, &mut more);
                    for (name, _, edits) in more {
                        if let Some(binder) = first.iter_mut().find(|(n, ..)| *n == name) {
                            binder.2.extend(edits);
                        }
                    }
                }
                out.extend(first);
            }
            PatternKind::As {
                pattern,
                name,
                name_span,
            } => {
                walk(pattern, out);
                out.push((*name, *name_span, vec![(*name_span, format!("_{name}"))]));
            }
            _ => p.for_each_child(|sub| walk(sub, out)),
        }
    }
    let mut out = Vec::new();
    walk(pattern, &mut out);
    out
}

/// The bytes of the line, or the lines, that `span` is on in `text`,
/// with the line break after them: what removing a declaration of its
/// own lines removes. A comment behind the declaration stays, on a line
/// of its own: then only the declaration and the blanks behind it go.
fn lines_of(text: &str, span: Span) -> Range<u32> {
    let (start, end) = (span.start as usize, (span.end as usize).min(text.len()));
    let start = text[..start.min(text.len())]
        .rfind('\n')
        .map_or(0, |at| at + 1);
    let line_end = text[end..].find('\n').map_or(text.len(), |at| end + at + 1);
    let rest = &text[end..line_end];
    let end = match rest.trim().is_empty() {
        true => line_end,
        false => end + (rest.len() - rest.trim_start().len()),
    };
    start as u32..end as u32
}

/// The type variables `te` writes (`TypeExpr::each_type_var`), into
/// `out`.
pub(crate) fn type_vars_of(te: &TypeExpr, out: &mut Vec<Symbol>) {
    // (Each once, in the order first written: past a few, a set keeps a
    // signature of many of them from comparing each with all.)
    let mut written = Vec::new();
    te.each_type_var(&mut |name, _, _| written.push(name));
    if out.len() + written.len() <= 32 {
        for name in written {
            if !out.contains(&name) {
                out.push(name);
            }
        }
        return;
    }
    let mut seen: std::collections::HashSet<Symbol> = out.iter().copied().collect();
    out.extend(written.into_iter().filter(|name| seen.insert(*name)));
}

/// The closure of a local `let f = { … }`, whose own name is a local of
/// the scope `scope` (an index of `Resolver::locals`), around it.
struct NamedClosure {
    name: Symbol,
    /// The span of the name the `let` binds.
    span: Span,
    scope: usize,
    /// Whether `f` meant something else where the `let` stands: then
    /// the closure may not name itself, which would hide that meaning.
    hides: bool,
}

impl Resolver<'_> {
    fn error(&mut self, d: Diagnostic) {
        self.diagnostics.push(d);
    }

    /// The binding of the module-level value `name`, which is used here:
    /// a module qualifier.
    fn top_value(&self, name: Symbol) -> Option<&Binding> {
        self.used.borrow_mut().insert(name);
        self.scope.values.get(&name)
    }

    /// Warn of each import of `program` whose name nothing looked up
    /// (`used`): an `import m` or `import m as n` by its line, an item
    /// of `import m.{ a, b }` by itself, but `main`, which the file's
    /// entry point is. An import of a module that failed to load is
    /// reported as that.
    fn unused_imports(&mut self, program: &Program, used: &HashSet<Symbol>, text: &str) {
        let span_of = |range: Range<u32>, like: Span| Span {
            file: like.file,
            start: range.start,
            end: range.end,
        };
        // An import that is an error already (a name the module does not
        // have, a private one, one this build lacks, one bound twice) is
        // not reported again as unused: the errors, by where they start.
        let mut errors: Vec<Span> = (self.diagnostics.iter())
            .filter(|d| d.is_error())
            .map(|d| d.span)
            .collect();
        errors.sort_by_key(|at| at.start);
        let erred = |at: Span| {
            let from = errors.partition_point(|error| error.start < at.start);
            (errors[from..].iter())
                .take_while(|error| error.start <= at.end)
                .any(|error| error.file == at.file && error.end <= at.end)
        };
        for decl in &program.decls {
            let Decl::Import(target, span) = decl else {
                continue;
            };
            let module = target.module();
            if matches!(
                self.imports.get(&module),
                None | Some(Imported::Poisoned | Imported::Cell(..))
            ) {
                continue;
            }
            if !matches!(target, ImportTarget::Items(..)) && erred(*span) {
                continue;
            }
            let line = format!("import {}", target.written());
            let whole_line = |title: String| {
                (
                    title,
                    vec![(span_of(lines_of(text, *span), *span), String::new())],
                )
            };
            match target {
                ImportTarget::Module(name) | ImportTarget::Alias(_, name, _) => {
                    if used.contains(name) {
                        continue;
                    }
                    let help = format!("remove the line `{line}`");
                    let (title, edits) = whole_line(help.clone());
                    self.diagnostics.push(
                        Diagnostic::warning(
                            Code::UnusedImport,
                            *span,
                            format!("unused import '{module}'"),
                        )
                        .with_help(help)
                        .with_fix(title, edits),
                    );
                }
                ImportTarget::Items(_, items) => {
                    for (at, (item, item_span)) in items.iter().enumerate() {
                        // (An imported `main` is the file's entry point:
                        // running the file uses it.)
                        let entry = *item == intern(crate::program::ENTRY_POINT);
                        if used.contains(item) || entry || erred(*item_span) {
                            continue;
                        }
                        let help = format!("remove `{item}` from the import");
                        // The item and the comma beside it; the line when
                        // it is the only item.
                        let (title, edits) = match (items.get(at + 1), at.checked_sub(1)) {
                            (Some((_, next)), _) => (
                                help.clone(),
                                vec![(span_of(item_span.start..next.start, *span), String::new())],
                            ),
                            (None, Some(before)) => (
                                help.clone(),
                                vec![(
                                    span_of(items[before].1.end..item_span.end, *span),
                                    String::new(),
                                )],
                            ),
                            (None, None) => whole_line(help.clone()),
                        };
                        self.diagnostics.push(
                            Diagnostic::warning(
                                Code::UnusedImport,
                                *item_span,
                                format!("unused import '{item}' from module '{module}'"),
                            )
                            .with_help(help)
                            .with_fix(title, edits),
                        );
                    }
                }
            }
        }
    }

    /// Warn of each private top-level function of `program` that nothing
    /// reaches. What is reached: what `main`, a test (`test_*`,
    /// `skip_test_*`), a `pub` function, an impl's or a trait's method or
    /// a top-level `let` names, and what a function reached names. So a
    /// function that only calls itself (or only functions that call it
    /// back) is unused, and so is one that only unused functions call.
    fn unused_functions(&mut self, program: &Program) {
        // The private functions, by their definition: each one's
        // declaration. A name bound twice at the top level is the error
        // of that, and no function of the name is warned of.
        let mut bound: HashMap<Symbol, usize> = HashMap::new();
        for decl in &program.decls {
            match decl {
                Decl::Fn(f) => *bound.entry(f.name).or_default() += 1,
                Decl::Let { pattern, .. } => {
                    pattern.for_each_binder(&mut |name, _, _| *bound.entry(name).or_default() += 1)
                }
                _ => {}
            }
        }
        let mut private: HashMap<DefId, &FnDecl> = HashMap::new();
        for decl in &program.decls {
            let Decl::Fn(f) = decl else {
                continue;
            };
            let name = resolve(f.name);
            if f.is_pub
                || bound.get(&f.name).is_some_and(|n| *n > 1)
                || f.is_recovery_stub
                || name == crate::program::ENTRY_POINT
                || crate::program::test_kind(&name).is_some()
            {
                continue;
            }
            if let Some(Binding::Def(id)) = self.scope.values.get(&f.name)
                && self.defs.get(*id).span == f.name_span
            {
                private.insert(*id, f);
            }
        }
        if private.is_empty() {
            return;
        }
        // The private functions an expression names.
        let named = |body: &Expr, out: &mut Vec<DefId>| {
            body.for_each_expr(&mut |e| {
                if let Some(Res::Def(id)) = e.res
                    && private.contains_key(&id)
                {
                    out.push(id);
                }
            });
        };
        let mut queue = Vec::new();
        for decl in &program.decls {
            match decl {
                Decl::Fn(f) => {
                    let own = matches!(
                        self.scope.values.get(&f.name),
                        Some(Binding::Def(id)) if private.get(id).is_some_and(|p| std::ptr::eq(*p, f))
                    );
                    if !own {
                        named(&f.body, &mut queue);
                    }
                }
                Decl::Trait(t) => t.methods.iter().for_each(|m| named(&m.body, &mut queue)),
                Decl::TraitImpl(ti) => ti.methods.iter().for_each(|m| named(&m.body, &mut queue)),
                Decl::Let { value, .. } => named(value, &mut queue),
                Decl::Type(_) | Decl::Import(..) => {}
            }
        }
        let mut reached = HashSet::new();
        while let Some(id) = queue.pop() {
            if reached.insert(id) {
                named(&private[&id].body, &mut queue);
            }
        }
        let mut unused: Vec<&FnDecl> = (private.iter())
            .filter(|(id, _)| !reached.contains(*id))
            .map(|(_, f)| *f)
            .collect();
        unused.sort_by_key(|f| f.name_span.start);
        for f in unused {
            self.diagnostics.push(
                Diagnostic::warning(
                    Code::UnusedFunction,
                    f.name_span,
                    format!("function '{}' is never used", resolve(f.name)),
                )
                .with_help("remove it, or make it pub"),
            );
        }
    }

    /// The error for `module.x` (at `span`) where nothing imports the
    /// module `module`, a builtin one or one the file can import.
    fn not_imported(&mut self, module: Symbol, span: Span) {
        let module_str = resolve(module);
        let mut d = Diagnostic::error(
            Code::ModuleNotImported,
            span,
            format!("module '{module_str}' is not imported"),
        )
        .with_help(self.import_help(&module_str));
        // An import of a module this build lacks would not help.
        if crate::module::missing_feature(&module_str).is_none() {
            d = d.with_fix(
                format!("Add import for `{module_str}`"),
                vec![(Span::point(span.file, 0), format!("import {module_str}\n"))],
            );
        }
        self.error(d);
    }

    /// The help for a module used without its import.
    fn import_help(&self, module: &str) -> String {
        if let Some(feature) = crate::module::missing_feature(module) {
            return crate::module::needs_feature(&format!("module `{module}`"), feature);
        }
        match self.kind {
            ModuleKind::Cell if self.refused_imports.contains(&intern(module)) => format!(
                "the entry with `import {module}` was refused for the errors shown with it; \
                 enter `import {module}` again"
            ),
            ModuleKind::Cell => format!("enter `import {module}` first"),
            _ => format!("add `import {module}` at the top of the file"),
        }
    }

    /// The text at `span`, where it is on one line.
    fn written_text(&self, span: Span) -> Option<String> {
        (self.text.get(span.start as usize..span.end as usize))
            .filter(|text| !text.contains('\n'))
            .map(str::to_string)
    }

    // ── Scopes ──

    fn push(&mut self) {
        self.locals.push(Vec::new());
    }

    /// Leave the innermost scope, with a warning for each `let` or
    /// pattern name of it that nothing used. A name that starts with `_`
    /// is one nothing is meant to use.
    fn pop(&mut self) {
        for local in self.locals.pop().unwrap_or_default() {
            let Some(rename) = local.rename else {
                continue;
            };
            let name = resolve(local.name);
            if local.used || name.starts_with('_') {
                continue;
            }
            let mut warning = Diagnostic::warning(
                Code::UnusedName,
                local.at,
                format!("'{name}' is never used"),
            );
            if let Some(string) = local.in_raw_string {
                warning = warning
                    .with_label(string, format!("`{{{name}}}` in this raw string is text"))
                    .with_help(format!(
                        "a raw string `\"\"\"...\"\"\"` does not interpolate: to put the value of \
                         `{name}` in, write the text as a `\"...\"` string, with `\\{{` for a \
                         literal brace and `\\\"` for a quote"
                    ));
            }
            self.diagnostics.push(
                warning
                    .with_help(format!("remove it, or name it `_{name}`"))
                    .with_fix(format!("name it `_{name}`"), rename),
            );
        }
    }

    /// Bind the local `name` at `at`. `rename` is how a `let` or pattern
    /// name is renamed to `_name`; `None` for a parameter.
    fn bind_local(
        &mut self,
        name: Symbol,
        at: Span,
        rename: Option<Vec<(Span, std::string::String)>>,
    ) {
        self.warn_if_hiding(name, at);
        self.bind(name, at, rename);
    }

    fn bind(&mut self, name: Symbol, at: Span, rename: Option<Vec<(Span, std::string::String)>>) {
        if self.locals.is_empty() {
            self.push();
        }
        self.locals.last_mut().expect("a scope").push(Local {
            name,
            at,
            used: false,
            rename,
            in_raw_string: None,
        });
    }

    /// Bind the names of `pattern`, a `let`'s, a `when`'s or a match
    /// arm's.
    fn bind_pattern_locals(&mut self, pattern: &Pattern) {
        for (name, at, rename) in binder_renames(pattern) {
            self.bind_local(name, at, Some(rename));
        }
    }

    /// Bind the names of `pattern`, a parameter's.
    fn bind_params(&mut self, pattern: &Pattern) {
        for (name, at) in pattern.binders() {
            self.bind_local(name, at, None);
        }
    }

    /// Warn when the local `name`, bound at `at`, hides a module, an
    /// alias or a name that an import binds.
    fn warn_if_hiding(&mut self, name: Symbol, at: Span) {
        self.warn_hiding("local", name, at);
    }

    /// Warn when the `what` (a local, a type variable) `name` hides at
    /// `at` a name that an import binds.
    fn warn_hiding(&mut self, what: &str, name: Symbol, at: Span) {
        let Some(imported) = self.imported_names.get(&name).copied() else {
            return;
        };
        let d = match imported {
            ImportedName::Module(module) => {
                // The alias suggested is the shortest start of the
                // module's name that the module binds nothing to: `l`,
                // then `li`, ...
                let module_name = resolve(module);
                let alias = (1..module_name.len())
                    .filter(|end| module_name.is_char_boundary(*end))
                    .map(|end| &module_name[..end])
                    .find(|alias| {
                        let alias = intern(alias);
                        !self.scope.values.contains_key(&alias)
                            && !self.scope.types.contains_key(&alias)
                    });
                let help = match (name == module, alias) {
                    (true, Some(alias)) => format!(
                        "rename the {what}, or import the module under another name: \
                         `import {module} as {alias}`"
                    ),
                    _ => format!("rename the {what}, or import the module under another name"),
                };
                Diagnostic::warning(
                    Code::HiddenImport,
                    at,
                    format!("{what} '{name}' hides the imported module '{module}'"),
                )
                .with_help(help)
            }
            ImportedName::Item(module) => Diagnostic::warning(
                Code::HiddenImport,
                at,
                format!("{what} '{name}' hides '{name}', imported from module '{module}'"),
            )
            .with_help(format!("rename the {what}")),
        };
        self.diagnostics.push(d);
    }

    fn is_local(&self, name: Symbol) -> bool {
        self.local_at(name).is_some()
    }

    /// Where the local `name` in scope is bound.
    fn local_at(&self, name: Symbol) -> Option<Span> {
        self.locals
            .iter()
            .rev()
            .find_map(|scope| scope.iter().rev().find(|l| l.name == name))
            .map(|l| l.at)
    }

    /// The local `name` in scope is used here.
    /// A raw string (`"""..."""`) at `span` whose text has `{x}` in it,
    /// for an `x` in scope that nothing has used yet: noted on `x`,
    /// whose warning says that a raw string does not interpolate.
    fn raw_string_mentions(&mut self, text: &str, span: Span) {
        let start = span.start as usize;
        if !text.contains('{') || self.text.get(start..start + 3) != Some("\"\"\"") {
            return;
        }
        for local in self.locals.iter_mut().flatten() {
            if !local.used
                && local.in_raw_string.is_none()
                && text.contains(&format!("{{{}}}", resolve(local.name)))
            {
                local.in_raw_string = Some(span);
            }
        }
    }

    fn use_local(&mut self, name: Symbol) {
        if let Some(local) = (self.locals.iter_mut().rev())
            .find_map(|scope| scope.iter_mut().rev().find(|l| l.name == name))
        {
            local.used = true;
        }
    }

    /// The trait whose name is `name` but for case and `_` (`MyShape`
    /// of `My_shape`), if there is one such and its name starts with a
    /// capital (a help can write it): of the module's own and imported
    /// names, or of the exports of the module bound to `module`.
    fn trait_spelled(&self, module: Option<Qualifier>, name: Symbol) -> Option<Symbol> {
        let folded = |name: Symbol| crate::text::folded(&resolve(name));
        let types = match module {
            None => &self.scope.types,
            Some(module) => {
                let Some(Binding::Module(id)) = self.scope.values.get(&module.name) else {
                    return None;
                };
                &self.module_exports(*id)?.types
            }
        };
        let wanted = folded(name);
        let found: Vec<Symbol> = (types.iter())
            .filter(|(_, binding)| {
                matches!(binding, Binding::Def(def)
                    if matches!(self.defs.get(*def).kind, DefKind::Trait(_)))
            })
            .map(|(spelled, _)| *spelled)
            .filter(|spelled| {
                resolve(*spelled).starts_with(char::is_uppercase) && folded(*spelled) == wanted
            })
            .collect();
        match found.as_slice() {
            [one] => Some(*one),
            _ => None,
        }
    }

    /// The exports of the module a binding names.
    fn module_exports(&self, id: ModuleId) -> Option<&Exports> {
        if id.is_builtin() {
            return self.builtins.modules.get(&id);
        }
        self.imports.values().find_map(|imported| match imported {
            Imported::Module(m, scope) | Imported::Cell(m, scope) if *m == id => {
                Some(&scope.exports)
            }
            _ => None,
        })
    }

    /// The name of the module `id` as its import wrote it.
    fn module_name(&self, id: ModuleId) -> Option<Symbol> {
        if let Some(name) = id.builtin_name() {
            return Some(intern(name));
        }
        self.imports
            .iter()
            .find_map(|(name, imported)| match imported {
                Imported::Module(m, _) | Imported::Cell(m, _) if *m == id => Some(*name),
                _ => None,
            })
    }

    /// A top-level value name: the module's own and imported names, the
    /// types used as values, then the prelude.
    fn lookup_global_value(&self, name: Symbol) -> Option<Binding> {
        self.used.borrow_mut().insert(name);
        self.previous
            .get(&name)
            .or_else(|| self.scope.values.get(&name))
            .or_else(|| self.scope.types.get(&name))
            .or_else(|| self.scope.implied.get(&name))
            .or_else(|| self.builtins.prelude.values.get(&name))
            .or_else(|| self.builtins.prelude.types.get(&name))
            .cloned()
    }

    /// What an earlier REPL cell, imported into this one, binds `name`
    /// to.
    fn earlier_cell_value(&self, name: Symbol) -> Option<Binding> {
        self.imports.values().find_map(|imported| match imported {
            Imported::Cell(_, scope) => scope.exports.values.get(&name).cloned(),
            _ => None,
        })
    }

    fn lookup_value(&self, name: Symbol) -> Option<Found> {
        if self.is_local(name) {
            return Some(Found::Local);
        }
        self.lookup_global_value(name).map(Found::Binding)
    }

    /// A type or trait name.
    fn lookup_type(&self, name: Symbol) -> Option<Binding> {
        self.used.borrow_mut().insert(name);
        self.scope
            .types
            .get(&name)
            .or_else(|| self.builtins.prelude.types.get(&name))
            .cloned()
    }

    fn binding_res(&self, binding: &Binding) -> Res {
        match binding {
            Binding::Def(id) => Res::Def(*id),
            Binding::Module(id) => Res::Module(*id),
            Binding::Ambiguous(_) | Binding::Poisoned => Res::Error,
        }
    }

    /// Where `name`, which this module does not bind, can be found: each
    /// imported module that offers it (by the name the module is bound
    /// as, if it is bound), and each builtin module that offers it.
    fn elsewhere(&self, name: Symbol) -> Vec<(Symbol, Option<Symbol>)> {
        self.elsewhere_as(name, None)
    }

    /// `elsewhere`, for a name wanted as a trait (`Some(true)`) or as a
    /// type (`Some(false)`): only the modules that offer one of that kind
    /// by the name (a module's variant `Foo` is no trait `Foo` a bound
    /// could import).
    fn elsewhere_as(&self, name: Symbol, as_trait: Option<bool>) -> Vec<(Symbol, Option<Symbol>)> {
        let offers = |exports: &Exports| match as_trait {
            None => exports.member(name).is_some(),
            Some(as_trait) => match exports.types.get(&name) {
                Some(Binding::Def(id)) => {
                    matches!(self.defs.get(*id).kind, DefKind::Trait(_)) == as_trait
                }
                Some(_) => true,
                None => false,
            },
        };
        let mut found: Vec<(Symbol, Option<Symbol>)> = Vec::new();
        let mut seen: HashSet<Symbol> = HashSet::new();
        // Modules bound by a name in this module.
        let mut bound: Vec<(Symbol, ModuleId)> = self
            .scope
            .values
            .iter()
            .filter_map(|(n, b)| match b {
                Binding::Module(id) => Some((*n, *id)),
                _ => None,
            })
            .collect();
        bound.sort_by_key(|(n, _)| resolve(*n));
        for (bound_as, id) in bound {
            if let (Some(exports), Some(module)) = (self.module_exports(id), self.module_name(id))
                && offers(exports)
                && seen.insert(module)
            {
                found.push((module, Some(bound_as)));
            }
        }
        let mut imported: Vec<(Symbol, ModuleId)> = self
            .imports
            .iter()
            .filter_map(|(n, i)| match i {
                Imported::Module(id, _) | Imported::Builtin(id) => Some((*n, *id)),
                _ => None,
            })
            .collect();
        imported.sort_by_key(|(n, _)| resolve(*n));
        for (module, id) in imported {
            if let Some(exports) = self.module_exports(id)
                && offers(exports)
                && seen.insert(module)
            {
                found.push((module, None));
            }
        }
        // A builtin module that is not imported is named for a type or a
        // variant only: a lowercase name is too common a word.
        if !resolve(name).starts_with(char::is_uppercase) {
            return found;
        }
        for module in crate::module::builtin_modules() {
            let module_sym = intern(module);
            if let Some(id) = ModuleId::builtin(module)
                && let Some(exports) = self.builtins.modules.get(&id)
                && offers(exports)
                && seen.insert(module_sym)
            {
                found.push((module_sym, None));
            }
        }
        found
    }

    /// An imported module (by its import name) that declares `name`
    /// without `pub`.
    fn private_in_import(&self, name: Symbol) -> Option<Symbol> {
        let mut found: Vec<Symbol> = self
            .imports
            .iter()
            .filter_map(|(module, imported)| match imported {
                Imported::Module(_, scope) if scope.exports.private.contains_key(&name) => {
                    Some(*module)
                }
                _ => None,
            })
            .collect();
        found.sort_by_key(|m| resolve(*m));
        found.first().copied()
    }

    /// The help for `name`, which resolves to nothing here but which the
    /// modules `elsewhere` offer. Several modules may offer a name
    /// (`tcp.Timeout`, `http.Timeout`): every one of them is named, the
    /// ones this module binds first, as they are reached here. A module
    /// that is not built is named only if no other offers the name.
    fn elsewhere_help(&self, name: Symbol, elsewhere: &[(Symbol, Option<Symbol>)]) -> String {
        let built: Vec<(Symbol, Option<Symbol>)> = elsewhere
            .iter()
            .copied()
            .filter(|(module, _)| crate::module::missing_feature(&resolve(*module)).is_none())
            .collect();
        let Some(&(first, _)) = built.first() else {
            let (module, _) = elsewhere[0];
            let feature = crate::module::missing_feature(&resolve(module)).unwrap_or_default();
            return format!(
                "`{name}` is in module `{module}`, which is not part of this build of silt: it \
                 needs the cargo feature `{feature}`"
            );
        };
        // "`a`, `b` or `c`".
        let listed = |items: Vec<String>, last: &str| match items.split_last() {
            Some((end, rest)) if !rest.is_empty() => {
                format!("{} {last} {end}", rest.join(", "))
            }
            _ => items.concat(),
        };
        let modules = |modules: Vec<Symbol>| match modules.len() {
            1 => format!("module `{}`", modules[0]),
            _ => format!(
                "modules {}",
                listed(modules.iter().map(|m| format!("`{m}`")).collect(), "and")
            ),
        };
        // The modules this module binds, each with the name it has
        // here, and the others.
        let bound: Vec<(Symbol, Symbol)> = built
            .iter()
            .filter_map(|(module, bound_as)| Some((*module, (*bound_as)?)))
            .collect();
        let others: Vec<Symbol> = built
            .iter()
            .filter(|(_, bound_as)| bound_as.is_none())
            .map(|(module, _)| *module)
            .collect();
        let Some(&(module, _)) = bound.first() else {
            // (No `import first` where the file binds `first`: it would
            // bind it twice.)
            if self.scope.values.contains_key(&first) {
                return format!(
                    "`{name}` is in {}: add `import {first}.{{ {name} }}`",
                    modules(others)
                );
            }
            return format!(
                "`{name}` is in {}: write `{first}.{name}` after `import {first}`, \
                 or add `import {first}.{{ {name} }}`",
                modules(others)
            );
        };
        let meant = listed(
            bound
                .iter()
                .map(|(_, bound_as)| format!("`{bound_as}.{name}`"))
                .collect(),
            "or",
        );
        let import = match bound.len() {
            1 => "import the name",
            _ => "import one of them by name",
        };
        let also = match others.is_empty() {
            true => String::new(),
            false => format!(" (`{name}` is also in {})", modules(others)),
        };
        format!("did you mean {meant}? or {import}: `import {module}.{{ {name} }}`{also}")
    }

    /// Report `AmbiguousVariant` for the bare use of `name` at `span`.
    fn ambiguous(&mut self, name: Symbol, span: Span, ids: &[DefId], qualifier: Option<Symbol>) {
        let enums: Vec<(String, Span)> = ids
            .iter()
            .filter_map(|id| {
                let ty = self.defs.variant_type(*id)?;
                Some((resolve(ty.name), self.defs.get(*id).span))
            })
            .collect();
        let prefix = qualifier.map(|q| format!("{q}.")).unwrap_or_default();
        let mut d = Diagnostic::error(
            Code::AmbiguousVariant,
            span,
            format!(
                "'{prefix}{name}' is ambiguous: it is a variant of {}",
                enums
                    .iter()
                    .map(|(e, _)| format!("'{prefix}{e}'"))
                    .collect::<Vec<_>>()
                    .join(" and ")
            ),
        );
        for (e, decl) in &enums {
            if *decl != Span::BUILTIN {
                d = d.with_label(*decl, format!("variant of '{e}'"));
            }
        }
        let options: Vec<String> = enums
            .iter()
            .map(|(e, _)| format!("`{prefix}{e}.{name}`"))
            .collect();
        d = d.with_help(format!("write {}", options.join(" or ")));
        self.error(d);
    }

    // ── Declarations ──

    fn decl(&mut self, decl: &mut Decl) {
        match decl {
            Decl::Fn(f) => self.fn_decl(f),
            Decl::Type(td) => match &mut td.body {
                TypeBody::Enum(variants) => {
                    for variant in variants {
                        for field in &mut variant.fields {
                            self.type_expr(field);
                        }
                    }
                }
                TypeBody::Record(fields) => {
                    for field in fields {
                        self.type_expr(&mut field.ty);
                    }
                }
                TypeBody::Alias(target) => self.type_expr(target),
            },
            Decl::Trait(t) => {
                for sup in &mut t.supertraits {
                    self.trait_ref(sup);
                }
                self.refuse_repeated_bounds(
                    (t.supertraits.iter()).map(|r| (t.name, r.name, r.res, &r.args[..], r.span)),
                );
                self.where_clauses(&mut t.param_where_clauses);
                // (`Self` is a type in a default body: `Self.empty()`.)
                self.methods_of(vec![intern("Self")], vec![intern("Self")], &mut t.methods);
            }
            Decl::TraitImpl(ti) => {
                ti.trait_res = self.trait_name(ti.trait_module, ti.trait_name, ti.trait_name_span);
                ti.target_res =
                    self.type_name(ti.target_module, ti.target_type, ti.target_type_span);
                for arg in &mut ti.trait_args {
                    self.type_expr(arg);
                }
                for arg in &mut ti.target_type_args {
                    self.type_expr(arg);
                }
                self.where_clauses(&mut ti.where_clauses);
                // (The header's type variables are its methods' too, and
                // `Self` is the type it is for.)
                let mut given = ti.target_param_names.clone();
                given.push(intern("Self"));
                let mut header = given.clone();
                for te in ti.trait_args.iter().chain(&ti.target_type_args) {
                    type_vars_of(te, &mut header);
                }
                header.extend(ti.where_clauses.iter().map(|wc| wc.type_param));
                self.methods_of(header, given, &mut ti.methods);
            }
            Decl::Let {
                pattern, ty, value, ..
            } => {
                if let Some(ty) = ty {
                    self.type_expr(ty);
                }
                // A REPL cell's `let` that binds a name an earlier cell
                // bound reads the earlier value in its initializer, but
                // in the closure it binds, written right there (also
                // under `as`), the name is that closure, as in a file's
                // top-level `let`.
                let own = match &pattern.kind {
                    PatternKind::Ident(name) if value.is_closure_literal() => Some(*name),
                    _ => None,
                };
                if self.kind == ModuleKind::Cell {
                    // (A shorthand field `{ x }` at the span of its record
                    // pattern.)
                    let mut binders = Vec::new();
                    pattern
                        .for_each_binder(&mut |name, _, binder| binders.push((name, binder.span)));
                    for (name, at) in binders {
                        if own != Some(name)
                            && let Some(binding) = self.earlier_cell_value(name)
                        {
                            self.previous.insert(name, binding);
                        }
                        // It replaces an import of an earlier entry, as
                        // a local hides one.
                        self.warn_if_hiding(name, at);
                    }
                }
                // (A name the `let` binds is not its value but in the
                // closure written right there.)
                pattern.for_each_binder(&mut |name, _, _| {
                    if own != Some(name) {
                        self.defining.push(resolve(name));
                    }
                });
                self.expr(value);
                self.defining.clear();
                self.previous.clear();
                // The binders are the module's definitions; the patterns'
                // constructors and records still name something.
                self.pattern(pattern);
            }
            Decl::Import(..) => {}
        }
    }

    /// The methods of a trait or an impl, in which `type_vars` are types
    /// and a call may give each of `header_vars` as one.
    fn methods_of(
        &mut self,
        type_vars: Vec<Symbol>,
        header_vars: Vec<Symbol>,
        methods: &mut [FnDecl],
    ) {
        let around = std::mem::replace(&mut self.type_vars, type_vars);
        let around_header = std::mem::replace(&mut self.header_vars, header_vars);
        for m in methods {
            self.fn_decl(m);
        }
        self.type_vars = around;
        self.header_vars = around_header;
    }

    fn where_clauses(&mut self, clauses: &mut [WhereClause]) {
        for wc in &mut *clauses {
            wc.trait_res = self.trait_name(wc.trait_module, wc.trait_name, wc.trait_name_span);
            for arg in &mut wc.trait_args {
                self.type_expr(arg);
            }
        }
        self.refuse_repeated_bounds(clauses.iter().map(|wc| {
            let args = &wc.trait_args[..];
            let at = wc.trait_name_span;
            (wc.type_param, wc.trait_name, wc.trait_res, args, at)
        }));
    }

    /// Refuse each of `bounds` (whose it is, a type variable's or a
    /// trait's; the trait, what that names, its arguments, its place)
    /// that an earlier one says already, under the same name or another
    /// (`a: m.Show + Show`): once for each bound, and the first few only
    /// (a list of thousands may stand on one line, which every error
    /// shows).
    fn refuse_repeated_bounds<'b>(
        &mut self,
        bounds: impl Iterator<Item = (Symbol, Symbol, Option<Res>, &'b [TypeExpr], Span)>,
    ) {
        const REPORTED: usize = 10;
        let mut reported = 0;
        // Where each bound is first written, and whether it is reported.
        let mut seen: HashMap<(Symbol, DefId, Vec<TypePart>), (Span, bool)> = HashMap::new();
        for (of, name, res, args, span) in bounds {
            // (A trait that is none is reported where it is written.)
            let Some(Res::Def(id)) = res else {
                continue;
            };
            let mut parts = Vec::new();
            type_parts(args, &mut parts);
            let (first, told) = match seen.entry((of, id, parts)) {
                Entry::Vacant(place) => {
                    place.insert((span, false));
                    continue;
                }
                Entry::Occupied(place) => place.into_mut(),
            };
            if std::mem::replace(told, true) {
                continue;
            }
            self.error(
                Diagnostic::error(
                    Code::InvalidTypeAnnotation,
                    span,
                    format!("'{name}' is written twice as a bound of '{of}': write it once"),
                )
                .with_label(*first, "first written here"),
            );
            reported += 1;
            if reported == REPORTED {
                break;
            }
        }
    }

    fn trait_ref(&mut self, r: &mut TraitRef) {
        r.res = self.trait_name(r.module, r.name, r.span);
        for arg in &mut r.args {
            self.type_expr(arg);
        }
    }

    fn fn_decl(&mut self, f: &mut FnDecl) {
        let around = self.type_vars.clone();
        for te in f
            .params
            .iter()
            .filter_map(|p| p.ty.as_ref())
            .chain(&f.return_type)
        {
            type_vars_of(te, &mut self.type_vars);
        }
        self.type_vars
            .extend(f.where_clauses.iter().map(|wc| wc.type_param));
        self.fn_decl_inner(f);
        self.type_vars = around;
    }

    fn fn_decl_inner(&mut self, f: &mut FnDecl) {
        self.where_clauses(&mut f.where_clauses);
        if let Some(ret) = &mut f.return_type {
            self.type_expr(ret);
        }
        self.push();
        for param in &mut f.params {
            if let Some(ty) = &mut param.ty {
                self.type_expr(ty);
            }
            self.binding_pattern(&mut param.pattern);
            self.bind_params(&param.pattern);
        }
        self.expr(&mut f.body);
        self.pop();
    }

    // ── Types and traits ──

    fn type_expr(&mut self, te: &mut TypeExpr) {
        match &mut te.kind {
            TypeExprKind::Named {
                module,
                name,
                name_span,
            } => {
                te.res = self.type_name(*module, *name, *name_span);
            }
            TypeExprKind::Generic {
                module,
                name,
                name_span,
                args,
            } => {
                te.res = self.type_name(*module, *name, *name_span);
                for arg in args {
                    self.type_expr(arg);
                }
            }
            TypeExprKind::Tuple(elems) => {
                for e in elems {
                    self.type_expr(e);
                }
            }
            TypeExprKind::Function(params, ret) => {
                for p in params {
                    self.type_expr(p);
                }
                self.type_expr(ret);
            }
            TypeExprKind::SelfType => {}
        }
    }

    /// A type name in a type position, `Shape` or `m.Shape`. A lowercase
    /// bare name is a type variable.
    fn type_name(&mut self, module: Option<Qualifier>, name: Symbol, span: Span) -> Option<Res> {
        self.type_or_trait(module, name, span, false)
    }

    fn trait_name(&mut self, module: Option<Qualifier>, name: Symbol, span: Span) -> Option<Res> {
        self.type_or_trait(module, name, span, true)
    }

    /// Resolve a type or trait name. `None` leaves a bare name no module
    /// offers to the checker, which reports it where it knows what the
    /// name was for.
    fn type_or_trait(
        &mut self,
        module: Option<Qualifier>,
        name: Symbol,
        span: Span,
        is_trait: bool,
    ) -> Option<Res> {
        let what = if is_trait { "trait" } else { "type" };
        let Some(module) = module else {
            let name_str = resolve(name);
            if name_str.starts_with(char::is_lowercase) {
                return Some(Res::Local);
            }
            // (A trait refused at its declaration or import: reported
            // there. Before the types: `trait Int` names the prelude's
            // type `Int` nowhere.)
            if is_trait && self.scope.refused_traits.contains(&name) {
                return Some(Res::Error);
            }
            if let Some(binding) = self.lookup_type(name) {
                return Some(self.binding_res(&binding));
            }
            // `_a` is a type variable, unless a type is named so.
            if name_str.starts_with('_') {
                return Some(Res::Local);
            }
            let elsewhere = self.elsewhere_as(name, Some(is_trait));
            if elsewhere.is_empty() {
                // A private type or trait of an imported module: the
                // checker would find it by its name.
                if let Some(module) = self.private_in_import(name) {
                    self.error(
                        Diagnostic::error(
                            Code::UnresolvedName,
                            span,
                            format!("unknown {what} '{name}'"),
                        )
                        .with_help(format!(
                            "module '{module}' has a {what} '{name}', but it is private there"
                        )),
                    );
                    return Some(Res::Error);
                }
                return None;
            }
            let help = self.elsewhere_help(name, &elsewhere);
            self.error(
                Diagnostic::error(
                    Code::UnresolvedName,
                    span,
                    format!("unknown {what} '{name}'"),
                )
                .with_help(help),
            );
            return Some(Res::Error);
        };
        // A host module's signatures name the types of the builtin
        // modules without an import: they have no file to write one in.
        let builtin = (self.kind == ModuleKind::Host)
            .then(|| ModuleId::builtin(&resolve(module.name)))
            .flatten()
            .filter(|id| self.module_exports(*id).is_some());
        let target = match (builtin, self.top_value(module.name)) {
            (Some(id), _) => id,
            (None, Some(Binding::Module(id))) => *id,
            (None, Some(Binding::Poisoned)) => return Some(Res::Error),
            _ => {
                self.not_a_module(module, &[name], what);
                return Some(Res::Error);
            }
        };
        let Some(exports) = self.module_exports(target) else {
            return Some(Res::Error);
        };
        match exports.types.get(&name).cloned() {
            Some(binding) => Some(self.binding_res(&binding)),
            // (A trait the module refused at its declaration: reported
            // there.)
            None if is_trait && exports.refused_traits.contains(&name) => Some(Res::Error),
            None => {
                let d = if exports.private.contains_key(&name) {
                    Diagnostic::error(
                        Code::PrivateItem,
                        span,
                        format!("{what} '{name}' is private to module '{}'", module.name),
                    )
                } else {
                    // (What the name is in the module where it is a variant,
                    // as the checker says it of a bare name:
                    // `TypeChecker::what_the_name_is`.)
                    // (The variant as written here; its enum by the
                    // module's name in the file, that of its first import.)
                    let is = match exports.values.get(&name) {
                        Some(Binding::Def(id)) => match self.defs.get(*id).kind {
                            DefKind::Variant { ty, .. } => format!(
                                ": `{}.{name}` is a variant of `{}.{}`",
                                module.name,
                                (self.first_names.get(&self.defs.get(ty.0).module))
                                    .copied()
                                    .unwrap_or(module.name),
                                self.defs.get(ty.0).name
                            ),
                            _ => String::new(),
                        },
                        _ => String::new(),
                    };
                    let mut d = Diagnostic::error(
                        Code::NotExported,
                        span,
                        format!("module '{}' has no {what} '{name}'{is}", module.name),
                    );
                    let name_str = resolve(name);
                    if let Some(help) = (!is_trait).then(|| prelude_type_help(&name_str)).flatten()
                    {
                        d = d.with_help(help);
                    } else if let Some(help) = self.member_guess(target, "type or trait", name) {
                        d = d.with_help(help);
                    }
                    d
                };
                self.error(d);
                Some(Res::Error)
            }
        }
    }

    /// `module.x...` where `module` is not an imported module.
    fn not_a_module(&mut self, module: Qualifier, rest: &[Symbol], what: &str) {
        let module_str = resolve(module.name);
        let mut segments = vec![module.name];
        segments.extend_from_slice(rest);
        if let Some(help) = self.alias_help(module.name) {
            let code = if what == "trait" {
                Code::UnknownTrait
            } else {
                Code::UndefinedType
            };
            self.error(
                Diagnostic::error(
                    code,
                    module.span,
                    format!("undefined {what} '{}'", written(&segments)),
                )
                .with_help(help),
            );
        } else if crate::module::is_builtin_module(&module_str) {
            self.error(
                Diagnostic::error(
                    Code::ModuleNotImported,
                    module.span,
                    format!("module '{module_str}' is not imported"),
                )
                .with_help(self.import_help(&module_str)),
            );
        } else {
            // (A host module has no imports: its signatures see the
            // builtin modules.)
            let message = match self.kind {
                ModuleKind::Host => format!(
                    "undefined {what} '{}': a host module names its own types and those of \
                     builtin modules",
                    written(&segments)
                ),
                // (An import is offered only of a module it would load.)
                _ if (self.importable)(module.name) => format!(
                    "undefined {what} '{}' — no module '{module_str}' in scope; import it with \
                     `import {module_str}`",
                    written(&segments)
                ),
                _ => format!(
                    "undefined {what} '{}' — no module '{module_str}' in scope",
                    written(&segments)
                ),
            };
            let mut d = Diagnostic::error(Code::UndefinedType, module.span, message);
            if self.kind != ModuleKind::Host
                && !(self.importable)(module.name)
                && let Some(help) = self.module_guess(module.name)
            {
                d = d.with_help(help);
            }
            if what == "trait" {
                d.code = Code::UnknownTrait;
            }
            self.error(d);
        }
    }

    // ── Patterns ──

    /// The pattern of a `let` or of a parameter. A capital name alone that
    /// is no variant is refused, and binds the value as a name does.
    fn binding_pattern(&mut self, pattern: &mut Pattern) {
        if let Some(name) = lone_capital(pattern)
            && self.lookup_global_value(name).is_none()
        {
            self.error(capital_value(name, pattern.span));
            pattern.kind = PatternKind::Ident(name);
        }
        self.pattern(pattern);
    }

    fn pattern(&mut self, pattern: &mut Pattern) {
        // (The parser refused it: `Some()`.)
        let refused = pattern.res == Some(Res::Error);
        let span = pattern.span;
        match &mut pattern.kind {
            PatternKind::Constructor {
                qualifier,
                name,
                name_span,
                args,
            } => {
                let res = self.constructor_pattern(qualifier, *name, *name_span, span, args.len());
                for arg in args {
                    self.pattern(arg);
                }
                pattern.res = if refused { Some(Res::Error) } else { res };
            }
            PatternKind::Record {
                module,
                name,
                name_span,
                fields,
                ..
            } => {
                let (module, name, name_span) = (*module, *name, *name_span);
                for (_, _, sub) in fields.iter_mut() {
                    if let Some(sub) = sub {
                        self.pattern(sub);
                    }
                }
                let written: Vec<String> = (fields.iter())
                    .map(|(_, field_span, sub)| match sub {
                        Some(sub) => self.written_text(sub.span),
                        None => self.written_text(*field_span),
                    })
                    .collect::<Option<_>>()
                    .unwrap_or_default();
                pattern.res = self.record_name(module, name, (name_span, span), true, &written);
            }
            PatternKind::Tuple(parts) | PatternKind::Or(parts) => {
                for p in parts {
                    self.pattern(p);
                }
            }
            PatternKind::List(elems, rest) => {
                for e in elems {
                    self.pattern(e);
                }
                if let Some(rest) = rest {
                    self.pattern(rest);
                }
            }
            PatternKind::Map(entries) => {
                for (_, _, sub) in entries {
                    self.pattern(sub);
                }
            }
            PatternKind::As { pattern, .. } => self.pattern(pattern),
            PatternKind::Wildcard
            | PatternKind::Ident(_)
            | PatternKind::Int(_)
            | PatternKind::Float(_)
            | PatternKind::Bool(_)
            | PatternKind::StringLit(..)
            | PatternKind::Range(..)
            | PatternKind::FloatRange(..) => {}
            // `^x`: the value the name has, a local or a top-level one;
            // a name that resolves to nothing as in an expression.
            PatternKind::Pin(name, _) => {
                pattern.res = Some(match self.lookup_value(*name) {
                    Some(Found::Local) => Res::Local,
                    Some(Found::Binding(binding)) => self.binding_res(&binding),
                    None => {
                        self.unresolved_value(*name, pattern.span, None, " in pin pattern");
                        Res::Error
                    }
                });
                if pattern.res == Some(Res::Local) {
                    self.use_local(*name);
                }
            }
        }
    }

    /// The variant a constructor pattern names: `Red`, `C.Red`, `m.Red`,
    /// `m.C.Red`.
    fn constructor_pattern(
        &mut self,
        qualifier: &[Qualifier],
        name: Symbol,
        name_span: Span,
        span: Span,
        arity: usize,
    ) -> Option<Res> {
        match qualifier {
            [] => match self.lookup_global_value(name) {
                Some(Binding::Def(id)) => match self.defs.get(id).kind {
                    DefKind::Variant { .. } => Some(Res::Def(id)),
                    // A record or another name: the checker says what
                    // pattern it wants instead.
                    _ => None,
                },
                Some(Binding::Ambiguous(ids)) => {
                    self.ambiguous(name, name_span, &ids, None);
                    Some(Res::Error)
                }
                Some(Binding::Poisoned) => Some(Res::Error),
                Some(Binding::Module(_)) => None,
                None => {
                    let elsewhere = self.elsewhere(name);
                    let mut d = Diagnostic::error(
                        Code::UnresolvedName,
                        span,
                        format!("undefined constructor '{name}' in pattern"),
                    );
                    if !elsewhere.is_empty() {
                        d = d.with_help(self.elsewhere_help(name, &elsewhere));
                    } else if let Some(help) = self.variant_guess(name, arity) {
                        d = d.with_help(help);
                    }
                    self.error(d);
                    Some(Res::Error)
                }
            },
            [q] => {
                // A module, or the owning enum.
                if self.is_local(q.name) {
                    return self.shadowed_qualifier(*q, name, span, true);
                }
                match self.lookup_global_value(q.name) {
                    Some(Binding::Module(id)) => self.module_variant(id, *q, &[], name, span),
                    Some(Binding::Poisoned) => Some(Res::Error),
                    Some(Binding::Def(ty)) if self.defs.get(ty).is_type() => {
                        self.enum_variant(ty, &resolve(q.name), name, span)
                    }
                    None if crate::module::is_builtin_module(&resolve(q.name)) => {
                        self.not_a_module(*q, &[name], "type");
                        Some(Res::Error)
                    }
                    _ => {
                        let mut d = Diagnostic::error(
                            Code::UndefinedConstructor,
                            span,
                            format!(
                                "undefined constructor '{}' in pattern — '{}' is neither an \
                                 imported module nor an enum type",
                                written(&[q.name, name]),
                                q.name
                            ),
                        );
                        if let Some(help) = self.items_only_help(q.name) {
                            d = d.with_help(help);
                        } else {
                            let elsewhere = self.elsewhere(q.name);
                            if !elsewhere.is_empty() {
                                d = d.with_help(self.elsewhere_help(q.name, &elsewhere));
                            } else if let Some(help) = self.qualifier_guess(q.name) {
                                d = d.with_help(help);
                            }
                        }
                        self.error(d);
                        Some(Res::Error)
                    }
                }
            }
            [m, e, ..] => match self.top_value(m.name).cloned() {
                Some(Binding::Module(id)) => self.module_variant(id, *m, &[*e], name, span),
                Some(Binding::Poisoned) => Some(Res::Error),
                _ => {
                    let why = match self.lookup_global_value(m.name) {
                        Some(Binding::Def(d)) if self.defs.get(d).is_type() => "an enum type",
                        _ => "not an imported module",
                    };
                    let why = if why == "an enum type" {
                        format!("'{}' is an enum type, not a module", m.name)
                    } else {
                        format!("'{}' is not an imported module", m.name)
                    };
                    let mut d = Diagnostic::error(
                        Code::UndefinedConstructor,
                        span,
                        format!(
                            "undefined constructor '{}' in pattern — {why}",
                            written(&[m.name, e.name, name])
                        ),
                    );
                    if let Some(help) = self.items_only_help(m.name) {
                        d = d.with_help(help);
                    } else if self.lookup_global_value(m.name).is_none()
                        && let Some(help) = self.module_guess(m.name)
                    {
                        d = d.with_help(help);
                    }
                    self.error(d);
                    Some(Res::Error)
                }
            },
        }
    }

    /// A pattern or literal qualified by a name a local binding shadows.
    fn shadowed_qualifier(
        &mut self,
        q: Qualifier,
        name: Symbol,
        span: Span,
        in_pattern: bool,
    ) -> Option<Res> {
        let module = matches!(self.scope.values.get(&q.name), Some(Binding::Module(_)));
        let where_ = if in_pattern { " in pattern" } else { "" };
        let d = if module {
            Diagnostic::error(
                Code::Shadowing,
                span,
                format!(
                    "cannot use '{q}' as a module qualifier for '{q}.{name}'{where_}: a local \
                     binding named '{q}' shadows module '{q}' here; rename the binding or the \
                     import",
                    q = q.name
                ),
            )
        } else if in_pattern {
            Diagnostic::error(
                Code::UndefinedConstructor,
                span,
                format!(
                    "undefined constructor '{q}.{name}' in pattern — '{q}' is neither an \
                     imported module nor an enum type",
                    q = q.name
                ),
            )
        } else {
            Diagnostic::error(
                Code::UndefinedType,
                span,
                format!(
                    "undefined type '{q}.{name}' — no module '{q}' in scope; import it with \
                     `import {q}`",
                    q = q.name
                ),
            )
        };
        self.error(d);
        Some(Res::Error)
    }

    /// The variant `name` of the module `id` (written `q`), through the
    /// enum `via` when it is written (`m.C.Red`).
    fn module_variant(
        &mut self,
        id: ModuleId,
        q: Qualifier,
        via: &[Qualifier],
        name: Symbol,
        span: Span,
    ) -> Option<Res> {
        let Some(exports) = self.module_exports(id) else {
            return Some(Res::Error);
        };
        if let [e] = via {
            return match exports.types.get(&e.name).cloned() {
                Some(Binding::Def(ty)) => {
                    let written = format!("{}.{}", q.name, e.name);
                    self.enum_variant(ty, &written, name, span)
                }
                Some(_) => Some(Res::Error),
                None => {
                    let variant_of = match exports.values.get(&e.name) {
                        Some(Binding::Def(v)) => self.defs.variant_type(*v).map(|ty| ty.name),
                        _ => None,
                    };
                    let d = if let Some(ty) = variant_of {
                        Diagnostic::error(
                            Code::NoSuchVariant,
                            e.span,
                            format!(
                                "'{q}.{e}' is a variant of enum '{q}.{ty}', not a type: write \
                                 `{q}.{e}` or `{q}.{ty}.{e}`",
                                q = q.name,
                                e = e.name
                            ),
                        )
                    } else if exports.private.contains_key(&e.name) {
                        Diagnostic::error(
                            Code::PrivateItem,
                            e.span,
                            format!("type '{}' is private to module '{}'", e.name, q.name),
                        )
                    } else {
                        let d = Diagnostic::error(
                            Code::NotExported,
                            e.span,
                            format!("module '{}' has no type '{}'", q.name, e.name),
                        );
                        match self.member_guess(id, "type", e.name) {
                            Some(help) => d.with_help(help),
                            None => d,
                        }
                    };
                    self.error(d);
                    Some(Res::Error)
                }
            };
        }
        match exports.values.get(&name).cloned() {
            Some(Binding::Def(v)) if matches!(self.defs.get(v).kind, DefKind::Variant { .. }) => {
                Some(Res::Def(v))
            }
            Some(Binding::Ambiguous(ids)) => {
                self.ambiguous(name, span, &ids, Some(q.name));
                Some(Res::Error)
            }
            Some(Binding::Poisoned) => Some(Res::Error),
            _ => {
                let d = if matches!(exports.types.get(&name), Some(Binding::Def(_))) {
                    Diagnostic::error(
                        Code::InvalidPatternUse,
                        span,
                        format!(
                            "'{name}' is a record type; use record-pattern syntax `{q}.{name} \
                             {{ ... }}` instead of constructor-pattern syntax",
                            q = q.name
                        ),
                    )
                } else if exports.private.contains_key(&name) {
                    Diagnostic::error(
                        Code::PrivateItem,
                        span,
                        format!("variant '{name}' is private to module '{}'", q.name),
                    )
                } else {
                    let mut d = Diagnostic::error(
                        Code::NoSuchVariant,
                        span,
                        format!("module '{}' has no variant '{name}'", q.name),
                    );
                    if let Some(help) = self.member_guess(id, "variant", name) {
                        d = d.with_help(help);
                    }
                    d
                };
                self.error(d);
                Some(Res::Error)
            }
        }
    }

    /// The type each alias the module declares names by its head, for
    /// the variants written through it (`C.Red` for `type C = Color`).
    /// What is wrong with a target is reported where the declaration is
    /// resolved.
    fn alias_heads(&mut self, program: &Program) {
        let reported = self.diagnostics.len();
        for decl in &program.decls {
            let Decl::Type(td) = decl else {
                continue;
            };
            let TypeBody::Alias(target) = &td.body else {
                continue;
            };
            let (TypeExprKind::Named {
                module,
                name,
                name_span,
            }
            | TypeExprKind::Generic {
                module,
                name,
                name_span,
                ..
            }) = &target.kind
            else {
                continue;
            };
            let Some(Binding::Def(alias)) = self.scope.types.get(&td.name).cloned() else {
                continue;
            };
            if let Some(Res::Def(ty)) = self.type_name(*module, *name, *name_span) {
                self.own_aliases.insert(alias, ty);
            }
        }
        self.diagnostics.truncate(reported);
    }

    /// The type `id` names: through an alias, the type the alias names.
    fn through_alias(&self, id: DefId) -> DefId {
        let mut at = id;
        // (Of a cycle, reported where it is declared, some type of it.)
        for _ in 0..=self.own_aliases.len() {
            match self.own_aliases.get(&at) {
                Some(next) => at = *next,
                None => break,
            }
        }
        self.defs.through_alias(at)
    }

    /// The variant `name` of the type `ty` (an alias: of the type it
    /// names), written `written`.
    fn enum_variant(&mut self, ty: DefId, written: &str, name: Symbol, span: Span) -> Option<Res> {
        let ty = self.through_alias(ty);
        if let Some(v) = self
            .defs
            .variants(ty)
            .iter()
            .copied()
            .find(|v| self.defs.get(*v).name == name)
        {
            return Some(Res::Def(v));
        }
        // The variant of another enum, if the name is one here.
        let owner = match self.lookup_global_value(name) {
            Some(Binding::Def(v)) => self.defs.variant_type(v).map(|ty| ty.name),
            _ => None,
        };
        let message = match owner {
            Some(owner) => {
                format!("'{name}' is not a variant of enum '{written}' (it belongs to '{owner}')")
            }
            None => format!("enum '{written}' has no variant '{name}'"),
        };
        let mut d = Diagnostic::error(Code::NoSuchVariant, span, message);
        if owner.is_none() {
            let defs = self.defs;
            let help = self.guess_help(Kind::VariantOf(ty), name, || {
                (defs.variants(ty).iter())
                    .map(|v| resolve(defs.get(*v).name))
                    .map(|v| (v.clone(), format!("`{v}`")))
                    .collect()
            });
            if let Some(help) = help {
                d = d.with_help(help);
            }
        }
        self.error(d);
        Some(Res::Error)
    }

    /// The record type of a record literal or pattern; `fields` are its
    /// fields' values or patterns as written, in their order.
    fn record_name(
        &mut self,
        module: Option<Qualifier>,
        name: Symbol,
        (name_span, span): (Span, Span),
        in_pattern: bool,
        fields: &[String],
    ) -> Option<Res> {
        match module {
            None => match self.lookup_type(name) {
                Some(binding) => {
                    if let Some(d) = self.enum_not_record(&binding, &resolve(name), None, name_span)
                    {
                        self.error(d);
                        return Some(Res::Error);
                    }
                    Some(self.binding_res(&binding))
                }
                None => {
                    if !self.is_local(name)
                        && let Some(binding) = self.lookup_global_value(name)
                        && let Some(d) =
                            self.variant_not_record(&binding, &resolve(name), name_span, fields)
                    {
                        self.error(d);
                        return Some(Res::Error);
                    }
                    let elsewhere = self.elsewhere(name);
                    if elsewhere.is_empty() {
                        return None;
                    }
                    let help = self.elsewhere_help(name, &elsewhere);
                    let where_ = if in_pattern { " in pattern" } else { "" };
                    self.error(
                        Diagnostic::error(
                            Code::UnresolvedName,
                            name_span,
                            format!("undefined record type '{name}'{where_}"),
                        )
                        .with_help(help),
                    );
                    Some(Res::Error)
                }
            },
            Some(q) => {
                if self.is_local(q.name) {
                    let module = matches!(self.scope.values.get(&q.name), Some(Binding::Module(_)));
                    if module {
                        return self.shadowed_qualifier(q, name, span, in_pattern);
                    }
                }
                let target = match self.top_value(q.name) {
                    Some(Binding::Module(id)) => *id,
                    Some(Binding::Poisoned) => return Some(Res::Error),
                    _ => {
                        let where_ = if in_pattern { " in pattern" } else { "" };
                        let d = match self.alias_help(q.name) {
                            Some(help) => Diagnostic::error(
                                Code::UndefinedType,
                                span,
                                format!("undefined type '{}.{name}'{where_}", q.name),
                            )
                            .with_help(help),
                            // (An import is offered only of a module it
                            // would load.)
                            None if (self.importable)(q.name)
                                || crate::module::is_builtin_module(&resolve(q.name)) =>
                            {
                                Diagnostic::error(
                                    Code::UndefinedType,
                                    span,
                                    format!(
                                        "undefined type '{m}.{name}'{where_} — no module '{m}' \
                                         in scope; import it with `import {m}`",
                                        m = q.name
                                    ),
                                )
                            }
                            None => {
                                let d = Diagnostic::error(
                                    Code::UndefinedType,
                                    span,
                                    format!(
                                        "undefined type '{m}.{name}'{where_} — no module '{m}' \
                                         in scope",
                                        m = q.name
                                    ),
                                );
                                match self.module_guess(q.name) {
                                    Some(help) => d.with_help(help),
                                    None => d,
                                }
                            }
                        };
                        self.error(d);
                        return Some(Res::Error);
                    }
                };
                let Some(exports) = self.module_exports(target) else {
                    return Some(Res::Error);
                };
                match exports.types.get(&name).cloned() {
                    Some(binding) => {
                        let written = format!("{}.{name}", q.name);
                        if let Some(d) =
                            self.enum_not_record(&binding, &written, Some(q.name), span)
                        {
                            self.error(d);
                            return Some(Res::Error);
                        }
                        Some(self.binding_res(&binding))
                    }
                    None => {
                        let written = format!("{}.{name}", q.name);
                        let variant = (exports.values.get(&name)).and_then(|binding| {
                            self.variant_not_record(binding, &written, span, fields)
                        });
                        let d = if let Some(d) = variant {
                            d
                        } else if exports.private.contains_key(&name) {
                            Diagnostic::error(
                                Code::PrivateItem,
                                span,
                                format!("type '{name}' is private to module '{}'", q.name),
                            )
                        } else {
                            let mut d = Diagnostic::error(
                                Code::UndefinedType,
                                span,
                                format!("module '{}' has no record type '{name}'", q.name),
                            );
                            if let Some(help) = self.member_guess(target, "record type", name) {
                                d = d.with_help(help);
                            }
                            d
                        };
                        self.error(d);
                        Some(Res::Error)
                    }
                }
            }
        }
    }

    /// The error for a record literal or pattern whose name, written
    /// `written`, is an enum type (`binding`): it names no record type,
    /// and a value of it is one of its variants. The help names the
    /// variant of the type's own name if it has one (`type Go { Go(Int),
    /// Other }`), else its variants, each as it is written here: through
    /// the module `module` if the type was, bare if the name reaches the
    /// variant, else through the type (`Light.Go`).
    fn enum_not_record(
        &self,
        binding: &Binding,
        written: &str,
        module: Option<Symbol>,
        span: Span,
    ) -> Option<Diagnostic> {
        let Binding::Def(id) = binding else {
            return None;
        };
        let def = self.defs.get(*id);
        if !matches!(def.kind, DefKind::Type(_)) {
            return None;
        }
        let variants = self.defs.variants(*id);
        if variants.is_empty() {
            return None;
        }
        let as_written = |variant: DefId| {
            let vname = self.defs.get(variant).name;
            match module {
                Some(m) => format!("{m}.{vname}"),
                None => match self.lookup_global_value(vname) {
                    Some(Binding::Def(found)) if found == variant && !self.is_local(vname) => {
                        resolve(vname)
                    }
                    _ => format!("{written}.{vname}"),
                },
            }
        };
        let call = |variant: DefId| {
            let shown = as_written(variant);
            match self.defs.get(variant).kind {
                DefKind::Variant { arity, .. } if arity > 0 => {
                    let fields: Vec<String> = crate::types::var_names('a'..='z')
                        .take(arity.into())
                        .collect();
                    format!("{shown}({})", fields.join(", "))
                }
                _ => shown,
            }
        };
        let help = if let Some(&own) = variants
            .iter()
            .find(|v| self.defs.get(**v).name == def.name)
        {
            format!(
                "`{}` is also the name of its variant: write `{}`",
                as_written(own),
                call(own)
            )
        } else {
            const SHOWN: usize = 6;
            let mut shown: Vec<String> = variants
                .iter()
                .take(SHOWN)
                .map(|v| format!("`{}`", call(*v)))
                .collect();
            if variants.len() > SHOWN {
                shown.push(format!("{} more", variants.len() - SHOWN));
            }
            match shown.split_last() {
                Some((last, [])) => format!("a value of `{written}` is its variant: write {last}"),
                Some((last, rest)) => format!(
                    "a value of `{written}` is one of its variants: write {} or {last}",
                    rest.join(", ")
                ),
                None => String::new(),
            }
        };
        Some(
            Diagnostic::error(
                Code::UndefinedType,
                span,
                format!("'{written}' is an enum type, not a record type"),
            )
            .with_help(help),
        )
    }

    /// The error for a record literal or pattern whose name, written
    /// `written`, is a variant (`binding`): it names no record type,
    /// and a variant is written alone or called with its fields. The help
    /// calls it with `fields`, the record's fields as written, where
    /// they are as many as the variant's.
    fn variant_not_record(
        &self,
        binding: &Binding,
        written: &str,
        span: Span,
        fields: &[String],
    ) -> Option<Diagnostic> {
        let Binding::Def(id) = binding else {
            return None;
        };
        let DefKind::Variant { ty, arity, .. } = self.defs.get(*id).kind else {
            return None;
        };
        let enum_name = self.defs.get(ty.0).name;
        let help = match arity {
            0 => format!("`{written}` has no fields: write `{written}`"),
            n => {
                let fields: Vec<String> = match fields.len() == usize::from(n) {
                    true => fields.to_vec(),
                    false => crate::types::var_names('a'..='z').take(n.into()).collect(),
                };
                let count = if n == 1 {
                    "1 field".to_string()
                } else {
                    format!("{n} fields")
                };
                format!(
                    "`{written}` takes {count}: write `{written}({})`",
                    fields.join(", ")
                )
            }
        };
        Some(
            Diagnostic::error(
                Code::UndefinedType,
                span,
                format!("'{written}' is a variant of '{enum_name}', not a record type"),
            )
            .with_help(help),
        )
    }

    // ── Expressions ──

    fn block(&mut self, stmts: &mut [Stmt]) {
        self.push();
        for stmt in stmts {
            match stmt {
                Stmt::Let { pattern, ty, value } => {
                    if let Some(ty) = ty {
                        self.type_expr(ty);
                    }
                    match (&pattern.kind, &value.kind) {
                        (PatternKind::Ident(name), _) if value.is_closure_literal() => {
                            self.named_closure(*name, pattern.span, value);
                        }
                        (PatternKind::Ident(name), _) => {
                            self.bound_now.push(*name);
                            self.expr(value);
                            self.bound_now.pop();
                        }
                        _ => self.expr(value),
                    }
                    self.binding_pattern(pattern);
                    self.bind_pattern_locals(pattern);
                }
                Stmt::When {
                    pattern,
                    expr,
                    else_body,
                } => {
                    self.expr(expr);
                    self.expr(else_body);
                    self.pattern(pattern);
                    self.bind_pattern_locals(pattern);
                }
                Stmt::WhenBool {
                    condition,
                    else_body,
                } => {
                    self.expr(condition);
                    self.expr(else_body);
                }
                Stmt::Expr(e) => self.expr(e),
            }
        }
        self.pop();
    }

    fn expr(&mut self, expr: &mut Expr) {
        let span = expr.span;
        match &mut expr.kind {
            ExprKind::StringLit(text) => self.raw_string_mentions(text, span),
            ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Bool(_) | ExprKind::Unit => {}
            ExprKind::StringInterp(parts) => {
                for part in parts {
                    if let StringPart::Expr(e) = part {
                        let outer = self.interpolation.replace(Interpolation {
                            whole: matches!(e.kind, ExprKind::Ident(_)),
                            call: matches!(&e.kind, ExprKind::Call(callee, _)
                                if matches!(callee.kind, ExprKind::Ident(_))),
                            resolved: false,
                            first: None,
                        });
                        self.expr(e);
                        let done = std::mem::replace(&mut self.interpolation, outer);
                        // (`"{" || c == "}"`: two strings of one brace
                        // each, read as one whose interpolation holds the
                        // text between them, its quotes against the braces.
                        // No program means that.)
                        let braced = |at: u32, brace: &str| {
                            self.text.get(at as usize..at as usize + 1) == Some(brace)
                        };
                        if let ExprKind::StringLit(text) = &e.kind
                            && e.span.start > 0
                            && braced(e.span.start - 1, "{")
                            && braced(e.span.end, "}")
                            && !text.contains('\n')
                        {
                            self.diagnostics.push(
                                Diagnostic::warning(
                                    Code::InterpolatedText,
                                    e.span,
                                    format!(
                                        "this interpolation holds only the text {:?}: a `{{` in a \
                                         string always opens one",
                                        text
                                    ),
                                )
                                .with_help("write `\\{` for a literal brace"),
                            );
                        }
                        // (A name that resolves in a string inside the
                        // code resolves in the code: `"{nope + "{n}"}"`.)
                        if let (Some(outer), Some(Interpolation { resolved: true, .. })) =
                            (&mut self.interpolation, &done)
                        {
                            outer.resolved = true;
                        }
                        self.literal_brace_help(done);
                    }
                }
            }
            ExprKind::List(elems) => {
                for elem in elems {
                    match elem {
                        ListElem::Single(e) | ListElem::Spread(e) => self.expr(e),
                    }
                }
            }
            ExprKind::Map(entries) => {
                for (k, v) in entries {
                    self.expr(k);
                    self.expr(v);
                }
            }
            // (A tuple of types, `(a, Int)`, names types as a call's
            // arguments do.)
            ExprKind::Tuple(elems) => {
                let of_type = std::mem::take(&mut self.type_receiver);
                for e in elems {
                    self.argument(e, of_type);
                }
            }
            ExprKind::SetLit(elems) => {
                for e in elems {
                    self.expr(e);
                }
            }
            ExprKind::Ident(name) => {
                let name = *name;
                let res = self.ident(name, span);
                self.note_resolved(res);
                expr.res = Some(res);
            }
            ExprKind::FieldAccess(..) => {
                expr.res = self.field_access(expr);
                if let ExprKind::FieldAccess(obj, ..) = &expr.kind
                    && let (ExprKind::Ident(_), Some(res)) = (&obj.kind, obj.res)
                {
                    self.note_resolved(res);
                }
            }
            ExprKind::Pipe(a, b) => {
                self.expr(a);
                match &mut b.kind {
                    ExprKind::Call(callee, args) => self.call(callee, args, true),
                    _ => self.expr(b),
                }
            }
            ExprKind::Binary(a, _, b) | ExprKind::Range(a, b) => {
                self.expr(a);
                self.expr(b);
            }
            ExprKind::Unary(_, e) | ExprKind::QuestionMark(e) => self.expr(e),
            ExprKind::Ascription(e, ty) => {
                self.expr(e);
                self.type_expr(ty);
            }
            ExprKind::Call(callee, args) => self.call(callee, args, false),
            ExprKind::Lambda { params, body } => {
                self.push();
                for param in params {
                    if let Some(ty) = &mut param.ty {
                        self.type_expr(ty);
                    }
                    self.binding_pattern(&mut param.pattern);
                    self.bind_params(&param.pattern);
                }
                self.expr(body);
                self.pop();
            }
            ExprKind::RecordCreate {
                module,
                name,
                name_span,
                fields,
                ..
            } => {
                let (module, name, name_span) = (*module, *name, *name_span);
                for (_, e) in fields.iter_mut() {
                    self.expr(e);
                }
                let written: Vec<String> = (fields.iter())
                    .map(|(_, e)| self.written_text(e.span))
                    .collect::<Option<_>>()
                    .unwrap_or_default();
                expr.res = self.record_name(module, name, (name_span, span), false, &written);
            }
            ExprKind::RecordUpdate {
                expr: base, fields, ..
            } => {
                self.expr(base);
                for (_, e) in fields {
                    self.expr(e);
                }
            }
            ExprKind::Match {
                expr: scrutinee,
                arms,
            } => {
                if let Some(s) = scrutinee {
                    self.expr(s);
                }
                for arm in arms {
                    self.push();
                    self.pattern(&mut arm.pattern);
                    self.bind_pattern_locals(&arm.pattern);
                    if let Some(g) = &mut arm.guard {
                        self.expr(g);
                    }
                    self.expr(&mut arm.body);
                    self.pop();
                }
            }
            ExprKind::Return(e) => {
                if let Some(e) = e {
                    self.expr(e);
                }
            }
            ExprKind::Block(stmts) => self.block(stmts),
        }
    }

    /// The closure of a local `let name = { … }`: in it, `name` is the
    /// closure itself.
    fn named_closure(&mut self, name: Symbol, span: Span, closure: &mut Expr) {
        let hides = !matches!(
            self.lookup_value(name),
            None | Some(Found::Binding(Binding::Poisoned))
        );
        // (Within the closure, its name is the closure: a binding of
        // its own, which no warning is about.)
        self.push();
        self.bind(name, span, None);
        self.named_closures.push(NamedClosure {
            name,
            span,
            scope: self.locals.len() - 1,
            hides,
        });
        self.expr(closure);
        self.named_closures.pop();
        self.pop();
    }

    /// A name in a value position.
    fn ident(&mut self, name: Symbol, span: Span) -> Res {
        match self.lookup_value(name) {
            Some(Found::Local) => {
                self.use_local(name);
                self.check_named_closure(name, span);
                Res::Local
            }
            // Modules and values are different namespaces: a bare name
            // where a module of the name is imported is the prelude's
            // value of that name when there is one (`import println`, then
            // `println("x")`); `println.hello()` is the module's.
            Some(Found::Binding(Binding::Module(_)))
                if let Some(binding @ Binding::Def(_)) =
                    self.builtins.prelude.values.get(&name) =>
            {
                self.binding_res(binding)
            }
            Some(Found::Binding(Binding::Ambiguous(ids))) => {
                self.ambiguous(name, span, &ids, None);
                Res::Error
            }
            Some(Found::Binding(binding)) => self.binding_res(&binding),
            None => {
                self.unresolved_value(name, span, None, "");
                Res::Error
            }
        }
    }

    /// A call, `piped` when it is the right side of `|>`. A `_` among
    /// its arguments is no value: silt has no placeholder arguments, and
    /// the help writes the closure that takes the value instead.
    fn call(&mut self, callee: &mut Expr, args: &mut [Expr], piped: bool) {
        let receiver = std::mem::take(&mut self.type_receiver);
        // (The module of the first argument written as a literal: a
        // builtin function the callee may name is offered of it first.)
        let literal = match args.first().map(|a| &a.kind).filter(|_| !piped) {
            Some(ExprKind::List(_)) => Some("list"),
            Some(ExprKind::StringLit(_) | ExprKind::StringInterp(_)) => Some("string"),
            Some(ExprKind::Map(_)) => Some("map"),
            Some(ExprKind::SetLit(_)) => Some("set"),
            _ => None,
        };
        let outer = std::mem::replace(&mut self.first_argument, literal);
        let outer_arguments = self.arguments.replace(args.len() + usize::from(piped));
        self.expr(callee);
        self.first_argument = outer;
        self.arguments = outer_arguments;
        // `Box(a).zero()`, `Box(Box(a)).zero()`: a type before a dot, whose
        // arguments are types; a type variable of the signature among
        // them is that type, as it is before a dot (`a.zero()`).
        let of_type = receiver
            && matches!(callee.res, Some(Res::Def(d))
                if self.defs.get(d).is_type() || self.defs.variant_type(d).is_some());
        // (A type given types, `Result(_, String)`: no closure is
        // meant.)
        let names_type = matches!(callee.res, Some(Res::Def(d)) if self.defs.get(d).is_type());
        let help = args.iter().any(is_placeholder).then(|| {
            (!names_type).then(|| {
                placeholder_help(callee, args, piped, |name| {
                    self.lookup_value(intern(name)).is_some()
                })
            })
        });
        for a in args {
            match &help {
                Some(help) if is_placeholder(a) => {
                    let d =
                        Diagnostic::error(Code::UnresolvedName, a.span, "undefined variable '_'");
                    self.error(match help {
                        Some(help) => d.with_help(help.clone()),
                        None => d,
                    });
                    a.res = Some(Res::Error);
                }
                _ => self.argument(a, of_type),
            }
        }
    }

    /// An argument of a call or a part of a tuple. A type variable of the
    /// impl's header, or `Self`, that no value is named is a type there
    /// (`json.parse(s, Self)`, `json.decode(v, (a, Int))`); of a type
    /// before a dot (`of_type`), each of the signature's is.
    fn argument(&mut self, e: &mut Expr, of_type: bool) {
        if let ExprKind::Ident(name) = e.kind
            && (self.header_vars.contains(&name) || (of_type && self.type_vars.contains(&name)))
            && self.no_value(name)
        {
            e.res = Some(Res::Local);
            return;
        }
        self.type_receiver = of_type && matches!(e.kind, ExprKind::Call(..) | ExprKind::Tuple(_));
        self.expr(e);
        self.type_receiver = false;
    }

    /// Whether `name`, a type variable, names no value here, so that it
    /// is the type: a module is no value.
    fn no_value(&self, name: Symbol) -> bool {
        matches!(
            self.lookup_value(name),
            None | Some(Found::Binding(Binding::Module(_)))
        )
    }

    /// A closure that names itself where its name meant something else
    /// before its `let` is an error: a reader could not tell which of
    /// the two is meant.
    fn check_named_closure(&mut self, name: Symbol, span: Span) {
        let Some(scope) = self
            .locals
            .iter()
            .rposition(|s| s.iter().any(|l| l.name == name))
        else {
            return;
        };
        let Some(closure) = self
            .named_closures
            .iter()
            .find(|c| c.scope == scope && c.name == name)
        else {
            return;
        };
        if !closure.hides {
            return;
        }
        let bound = closure.span;
        self.error(
            Diagnostic::error(
                Code::AmbiguousName,
                span,
                format!(
                    "`{name}` here is the closure that `let {name}` binds, and also the \
                     `{name}` in scope before that `let`"
                ),
            )
            .with_label(bound, format!("the closure is bound to `{name}` here"))
            .with_help(format!(
                "a closure can call itself by the name its `let` gives it; rename the \
                 closure or the earlier `{name}`"
            )),
        );
    }

    /// Report a value name that resolves to nothing.
    /// A name in a value position that nothing binds, `place` saying
    /// which where it is not an expression (` in pin pattern`);
    /// `member`: it is read with a field or method behind it
    /// (`user.name`), so it is meant as a value, a module or a type that
    /// has it, not as a builtin function of its name.
    fn unresolved_value(&mut self, name: Symbol, span: Span, member: Option<Symbol>, place: &str) {
        let name_str = resolve(name);
        if name_str == "if" {
            self.error(Diagnostic::error(Code::UnresolvedName, span, NO_IF).with_help(NO_IF_HELP));
            return;
        }
        // (A type with no value: a type value names it, as an annotation
        // does.)
        if name_str == "Never" && member.is_none() {
            self.error(Diagnostic::error(
                Code::InvalidTypeAnnotation,
                span,
                "`Never` has no value as a type: it is written only as the whole return type \
                 of a function declared with `fn`: `fn fail(message: String) -> Never`",
            ));
            return;
        }
        let mut message = format!("undefined variable '{name_str}'{place}");
        let foreign = match name_str.as_str() {
            "break" | "continue" => Some(NO_BREAK),
            "self" => Some(
                "`self` is bound only as the first parameter of a trait method; name the \
                 value as a parameter instead",
            ),
            "while" | "for" => Some(NO_WHILE_FOR),
            "loop" => Some(NO_LOOP),
            "deep" => Some(
                "`deep` marks a top-level function, `deep fn name(...)`: a closure cannot be \
                 deep, so make it a top-level `deep fn`",
            ),
            "_" => Some(PLACEHOLDER_VALUE_HELP),
            "try" => Some(
                "silt has no `try`: `?` passes an `Err` on, and `match` takes a `Result` apart",
            ),
            "nil" | "null" | "undefined" => Some(
                "silt has no null: a value that may be absent is an `Option`, `None` or \
                 `Some(x)`",
            ),
            _ => None,
        };
        let help = match foreign {
            Some(hint) => Some(hint.to_string()),
            None if self.bound_now.contains(&name) => Some(format!(
                "a `let` binds `{name}` only after its value, unless the value is a closure \
                 written right there: `let {name} = {{ … {name}(…) … }}`"
            )),
            // A module imported for some of its names only: that import
            // is what the name was meant to reach, before any name like it.
            None if let Some(help) = self.items_only_help(name) => Some(help),
            None => {
                let elsewhere = self.elsewhere(name);
                // A trait of a module: it is imported by its name.
                let trait_module = (elsewhere.first())
                    .filter(|(module, _)| {
                        crate::module::missing_feature(&resolve(*module)).is_none()
                    })
                    .filter(|(module, _)| self.is_trait_of(*module, name))
                    .map(|(module, _)| *module);
                if let Some(module) = trait_module {
                    message = format!("trait '{name_str}' is not in scope");
                    Some(format!("import it: `import {module}.{{ {name} }}`"))
                } else if !elsewhere.is_empty() {
                    Some(self.elsewhere_help(name, &elsewhere))
                } else if let Some(help) = self.alias_help(name) {
                    Some(help)
                } else if self.type_vars.contains(&name) {
                    // (A type variable of the signature is no misspelt
                    // value.)
                    None
                } else {
                    self.value_guess(name, member)
                        .map(|hint| format!("did you mean `{hint}`?"))
                        .or_else(|| {
                            // (A builtin function is offered by every
                            // module that has one of the name.)
                            let modules = self.builtin_function_modules(name);
                            (member.is_none() && !modules.is_empty())
                                .then(|| self.elsewhere_help(name, &modules))
                        })
                }
            }
        };
        let mut d = Diagnostic::error(Code::UnresolvedName, span, message);
        match help {
            Some(help) => d = d.with_help(help),
            // (The first name of an interpolation with no other help: told
            // about literal braces when nothing in it resolves.)
            None => {
                if let Some(interpolation) = &mut self.interpolation
                    && interpolation.first.is_none()
                {
                    interpolation.first = Some((self.diagnostics.len(), name));
                }
            }
        }
        self.error(d);
    }

    /// Mark the interpolation being resolved, if any, as one that names
    /// something when `res`, a name's meaning, is no error.
    fn note_resolved(&mut self, res: Res) {
        if let Some(interpolation) = &mut self.interpolation
            && !matches!(res, Res::Error)
        {
            interpolation.resolved = true;
        }
    }

    /// Of an interpolation just resolved (`done`) in which no name
    /// resolves: the help about literal braces, at its first undefined
    /// name (`"\p{L}"`, `"x{n}"` in a regex, code in a string).
    fn literal_brace_help(&mut self, done: Option<Interpolation>) {
        let Some(Interpolation {
            whole,
            call: false,
            resolved: false,
            first: Some((at, name)),
        }) = done
        else {
            return;
        };
        let help = match whole {
            true => format!(
                "`{{{name}}}` in a string is an interpolation: {}",
                crate::lexer::LITERAL_BRACE_HELP
            ),
            false => format!(
                "`{name}` is inside a `{{ }}` of a string, which is an interpolation: {}",
                crate::lexer::LITERAL_BRACE_HELP
            ),
        };
        if let Some(d) = self.diagnostics.get_mut(at) {
            d.help.push(help);
        }
    }

    /// Whether the module of the name `module` (bound here, imported, or
    /// a builtin one) offers a trait `name`.
    fn is_trait_of(&self, module: Symbol, name: Symbol) -> bool {
        let bound = (self.scope.values.values()).filter_map(|b| match b {
            Binding::Module(id) => Some(*id),
            _ => None,
        });
        let imported = (self.imports.values()).filter_map(|i| match i {
            Imported::Module(id, _) | Imported::Builtin(id) => Some(*id),
            _ => None,
        });
        let mut ids = bound
            .chain(imported)
            .chain(ModuleId::builtin(&resolve(module)));
        let Some(exports) = ids
            .find(|id| self.module_name(*id) == Some(module))
            .and_then(|id| self.module_exports(id))
        else {
            return false;
        };
        matches!(exports.member(name), Some(Binding::Def(d))
            if matches!(self.defs.get(*d).kind, DefKind::Trait(_)))
    }

    /// The name the module imported as `name` is bound as, when an
    /// `import name as n` binds it.
    fn alias_of(&self, name: Symbol) -> Option<Symbol> {
        let target = match self.imports.get(&name)? {
            Imported::Builtin(id) | Imported::Module(id, _) | Imported::Cell(id, _) => *id,
            Imported::Poisoned => return None,
        };
        let mut bound: Vec<Symbol> = self
            .scope
            .values
            .iter()
            .filter_map(|(n, b)| (*b == Binding::Module(target) && *n != name).then_some(*n))
            .collect();
        bound.sort_by_key(|n| resolve(*n));
        bound.first().copied()
    }

    /// The help for the module `name` used by its name where an `as`
    /// import binds it under another.
    fn alias_help(&self, name: Symbol) -> Option<String> {
        let bound_as = self.alias_of(name)?;
        Some(format!(
            "module `{name}` is imported as `{bound_as}` here: write `{bound_as}.<name>`"
        ))
    }

    /// The builtin modules with a function `name`, as `elsewhere` gives
    /// them (none bound here): that of a literal first argument of the
    /// call first (`first_argument`), then in the order of
    /// `builtin_modules`.
    fn builtin_function_modules(&self, name: Symbol) -> Vec<(Symbol, Option<Symbol>)> {
        let mut found: Vec<&str> = (crate::module::builtin_modules().iter().copied())
            .filter(|m| {
                ModuleId::builtin(m)
                    .and_then(|id| self.builtins.modules.get(&id))
                    .is_some_and(|exports| exports.values.contains_key(&name))
            })
            .collect();
        found.sort_by_key(|m| Some(*m) != self.first_argument);
        found.into_iter().map(|m| (intern(m), None)).collect()
    }

    /// "did you mean ...?" for the unknown name `name` of the kind
    /// `kind`: the module's guesser's guess among the candidates
    /// `offer` gives (each by name, as the help writes it).
    fn guess_help(
        &self,
        kind: Kind,
        name: Symbol,
        offer: impl FnOnce() -> HashMap<String, String>,
    ) -> Option<String> {
        let (_, shown) = (self.guesser.borrow_mut()).guess(kind, &resolve(name), 0, offer)?;
        Some(format!("did you mean {shown}?"))
    }

    /// The guess for `name`, which names no value here (`member` behind
    /// it): among the locals in scope, the module's top-level values and
    /// the prelude's (of the variants, those of as many fields as a call
    /// passes), and for a capitalised name the types that have a value as
    /// a type (`json.parse(s, Strng)` meant `String`), before `.member`
    /// those that have the member.
    fn value_guess(&self, name: Symbol, member: Option<Symbol>) -> Option<String> {
        let name_str = resolve(name);
        let types = name_str.starts_with(char::is_uppercase);
        // (The arguments of `m.f(x)` are the member's.)
        let arguments = self.arguments.filter(|_| member.is_none());
        let member = member.filter(|_| types);
        let (scope, builtins, defs, methods) =
            (self.scope, self.builtins, self.defs, &self.methods);
        // (A variant has its fields; a type its variants and its methods.)
        let fits = |id: DefId| match (defs.get(id).kind, arguments) {
            (DefKind::Variant { arity, .. }, Some(n)) => usize::from(arity) == n,
            _ => true,
        };
        let has_member = |type_name: Symbol, id: DefId| match member {
            None => true,
            Some(m) if resolve(m).starts_with(char::is_uppercase) => {
                (defs.variants(id).iter()).any(|v| defs.get(*v).name == m)
            }
            Some(m) => methods.contains(&(type_name, m)),
        };
        let offer = || {
            let values = (scope.values.iter().chain(&scope.implied))
                .chain(&builtins.prelude.values)
                // (Not a name whose meaning is unknown: one a declaration
                // that did not parse would have bound, or an import that
                // failed.)
                .filter(|(_, binding)| match binding {
                    Binding::Poisoned => false,
                    Binding::Def(id) => fits(*id),
                    _ => true,
                })
                .map(|(name, _)| *name);
            // (Not a trait, nor a type with no value as a type.)
            let type_names = (scope.types.iter().chain(builtins.prelude.types.iter()))
                .filter(|_| types)
                .filter(|(name, binding)| {
                    matches!(binding, Binding::Def(id) if defs.get(*id).is_type()
                        && has_member(**name, *id))
                        && !matches!(resolve(**name).as_str(), "Never" | "Fn" | "Tuple")
                })
                .map(|(name, _)| *name);
            (values.chain(type_names))
                .map(resolve)
                .filter(|n| n != "self")
                .map(|n| (n.clone(), n))
                .collect()
        };
        let locals = (self.locals.iter().flatten())
            .map(|local| resolve(local.name))
            .filter(|n| n != "self");
        let kind = Kind::Value {
            types,
            member,
            arguments,
        };
        (self.guesser.borrow_mut()).guess_with(kind, &name_str, offer, locals, &self.defining)
    }

    /// The guess for `name`, a constructor of a pattern of `arity`
    /// fields that names no variant: among the variants of that many
    /// fields the module and the prelude name bare.
    fn variant_guess(&self, name: Symbol, arity: usize) -> Option<String> {
        let (scope, builtins, defs) = (self.scope, self.builtins, self.defs);
        self.guess_help(Kind::Variant { arity }, name, || {
            (scope.values.iter().chain(builtins.prelude.values.iter()))
                .filter(|(_, binding)| {
                    matches!(binding, Binding::Def(id)
                        if matches!(defs.get(*id).kind, DefKind::Variant { arity: a, .. }
                            if usize::from(a) == arity))
                })
                .map(|(name, _)| resolve(*name))
                .map(|n| (n.clone(), format!("`{n}`")))
                .collect()
        })
    }

    /// The guess for `name`, the qualifier of a pattern's constructor
    /// that names neither a module nor a type: among the modules the
    /// module binds and the types it and the prelude name.
    fn qualifier_guess(&self, name: Symbol) -> Option<String> {
        let (scope, builtins, defs) = (self.scope, self.builtins, self.defs);
        self.guess_help(Kind::Qualifier, name, || {
            let modules = (scope.values.iter())
                .filter(|(_, binding)| matches!(binding, Binding::Module(_)))
                .map(|(name, _)| *name);
            let types = (scope.types.iter().chain(builtins.prelude.types.iter()))
                .filter(
                    |(_, binding)| matches!(binding, Binding::Def(id) if defs.get(*id).is_type()),
                )
                .map(|(name, _)| *name);
            (modules.chain(types))
                .map(resolve)
                .map(|n| (n.clone(), format!("`{n}`")))
                .collect()
        })
    }

    /// The guess for `name`, a qualifier that names no module: among the
    /// modules the module binds, and the builtin modules with the import
    /// each needs.
    fn module_guess(&self, name: Symbol) -> Option<String> {
        let scope = self.scope;
        self.guess_help(Kind::Module, name, || {
            let mut offered: HashMap<String, String> = HashMap::new();
            for module in crate::module::builtin_modules() {
                if crate::module::missing_feature(module).is_none() {
                    offered.insert(
                        module.to_string(),
                        format!("`{module}` (a module, after `import {module}`)"),
                    );
                }
            }
            for (name, binding) in &scope.values {
                if matches!(binding, Binding::Module(_)) {
                    let name = resolve(*name);
                    offered.insert(name.clone(), format!("`{name}`"));
                }
            }
            offered
        })
    }

    /// The guess for `name`, which the module `id` has no `what` of
    /// ("type", "variant", "record type", "type or trait"): among its
    /// exports of that kind.
    fn member_guess(&self, id: ModuleId, what: &'static str, name: Symbol) -> Option<String> {
        let defs = self.defs;
        let exports = self.module_exports(id)?;
        self.guess_help(Kind::Member(id, what), name, || {
            let kind_fits = |binding: &Binding| match (what, binding) {
                ("variant", Binding::Def(d)) => {
                    matches!(defs.get(*d).kind, DefKind::Variant { .. })
                }
                ("variant", Binding::Ambiguous(_)) => true,
                ("record type", Binding::Def(d)) => matches!(defs.get(*d).kind, DefKind::Type(_)),
                ("type", Binding::Def(d)) => defs.get(*d).is_type(),
                ("type or trait", _) => true,
                _ => false,
            };
            let members = match what {
                "variant" => &exports.values,
                _ => &exports.types,
            };
            (members.iter())
                .filter(|(_, binding)| kind_fits(binding))
                .map(|(name, _)| resolve(*name))
                .map(|n| (n.clone(), format!("`{n}`")))
                .collect()
        })
    }

    /// The module `name` names, when the module imports items of it but
    /// does not bind the module itself.
    fn items_import_of(&self, name: Symbol) -> Option<Symbol> {
        self.imports.contains_key(&name).then_some(name)
    }

    /// The help for the module `name` named where only some of its
    /// names are imported (`import m.{ a }`, then `m.b`), when it is not
    /// bound under an alias either (the alias's help says how to reach
    /// it then).
    fn items_only_help(&self, name: Symbol) -> Option<String> {
        if self.alias_of(name).is_some() {
            return None;
        }
        self.items_import_of(name).map(items_import_help)
    }

    /// A field access: `m.f`, `m.Circle`, `C.Red`, `m.C.Red` name a member
    /// (returned); anything else is a field or method of a value, whose
    /// head is resolved as an expression.
    fn field_access(&mut self, expr: &mut Expr) -> Option<Res> {
        let span = expr.span;
        let ExprKind::FieldAccess(obj, field, field_span) = &mut expr.kind else {
            return None;
        };
        let (field, field_span) = (*field, *field_span);
        // (A local that hides the function an import binds by item.)
        if self.is_local(field)
            && matches!(self.imported_names.get(&field), Some(ImportedName::Item(_)))
        {
            self.hidden_items.insert(span);
        }
        // `m.C.Red`: the inner access names a type of a module.
        if let ExprKind::FieldAccess(head, enum_name, enum_span) = &mut obj.kind
            && let ExprKind::Ident(m) = &head.kind
            && !self.is_local(*m)
            && let Some(Binding::Module(id)) = self.top_value(*m).cloned()
            && resolve(*enum_name).starts_with(char::is_uppercase)
            && resolve(field).starts_with(char::is_uppercase)
        {
            let (m, enum_name, enum_span) = (*m, *enum_name, *enum_span);
            head.res = Some(Res::Module(id));
            let res = self.module_variant(
                id,
                Qualifier {
                    name: m,
                    span: head.span,
                },
                &[Qualifier {
                    name: enum_name,
                    span: enum_span,
                }],
                field,
                field_span,
            );
            if let Some(Res::Def(v)) = res
                && let Some(ty) = self.defs.variant_type(v)
            {
                let ty_id = match ty.kind {
                    DefKind::Type(t) => Some(t.0),
                    _ => None,
                };
                obj.res = ty_id.map(Res::Def);
            } else {
                obj.res = Some(Res::Error);
            }
            return res;
        }
        let ExprKind::Ident(head_name) = obj.kind else {
            self.type_receiver = matches!(obj.kind, ExprKind::Call(..) | ExprKind::Tuple(_));
            self.expr(obj);
            self.type_receiver = false;
            // `m.Box.default()`: the type, not its variant of that name.
            if let Some(Res::Def(d)) = obj.res
                && let Some(ty) = self.type_named_like_its_variant(d)
                && !resolve(field).starts_with(char::is_uppercase)
            {
                obj.res = Some(Res::Def(ty));
            }
            return None;
        };
        let head_span = obj.span;
        if let Some(local) = self.local_at(head_name) {
            self.use_local(head_name);
            obj.res = Some(Res::Local);
            if let Some(Binding::Module(id)) = self.scope.values.get(&head_name)
                && self
                    .module_exports(*id)
                    .is_some_and(|exports| exports.member(field).is_some())
            {
                // The name the module is imported by, after `import`.
                let module = self
                    .imports
                    .iter()
                    .find(|(_, imported)| {
                        matches!(imported,
                            Imported::Builtin(m) | Imported::Module(m, _) | Imported::Cell(m, _)
                                if m == id)
                    })
                    .map_or(head_name, |(name, _)| *name);
                self.hidden_modules.push(HiddenModule {
                    access: span,
                    name: head_name,
                    module,
                    by: HiddenBy::Local(local),
                });
            }
            return None;
        }
        // `a.empty()`: a method of the bound of a type variable of the
        // signature, which no value is named.
        // (A module of its name is meant by `a.Greet`, as no method is
        // capitalised, and by `string.length` of `s: string`, a type
        // refused where it is written.)
        let module = || {
            let mut name = resolve(head_name);
            name[..1].make_ascii_uppercase();
            self.lookup_value(head_name).is_some()
                && (resolve(field).starts_with(char::is_uppercase)
                    || crate::builtins::registry::is_prelude_type(&name))
        };
        if self.type_vars.contains(&head_name) && self.no_value(head_name) && !module() {
            self.warn_hiding("type variable", head_name, head_span);
            obj.res = Some(Res::Local);
            return None;
        }
        match self.lookup_global_value(head_name) {
            Some(Binding::Module(id)) => {
                obj.res = Some(Res::Module(id));
                Some(self.module_member(id, head_name, field, span))
            }
            Some(Binding::Poisoned) => {
                obj.res = Some(Res::Error);
                Some(Res::Error)
            }
            Some(Binding::Def(d)) if self.defs.get(d).is_type() => {
                obj.res = Some(Res::Def(d));
                if resolve(field).starts_with(char::is_uppercase)
                    && self.enum_like(self.through_alias(d))
                {
                    self.enum_variant(d, &resolve(head_name), field, span)
                } else {
                    None
                }
            }
            Some(Binding::Ambiguous(ids)) => {
                self.ambiguous(head_name, head_span, &ids, None);
                obj.res = Some(Res::Error);
                None
            }
            Some(Binding::Def(d)) => {
                // In the REPL, `list.map` where an earlier entry's `let
                // list` hides the module `list` that an earlier entry
                // imported.
                if let Some(module) = self.hidden_imports.get(&head_name).copied()
                    && let Some(id) = ModuleId::builtin(&resolve(module))
                    && (self.module_exports(id)).is_some_and(|e| e.member(field).is_some())
                {
                    self.hidden_modules.push(HiddenModule {
                        access: span,
                        name: head_name,
                        module,
                        by: HiddenBy::EarlierEntry,
                    });
                }
                // `Box.default()` with `type Box(a) { Box(a), .. }`, or with
                // a type `Box` and a variant `Box` of another type: a
                // variant has no methods, the type of that name does.
                let ty = (self.defs.variant_type(d).is_some())
                    .then(|| match self.lookup_type(head_name) {
                        Some(Binding::Def(t)) if self.defs.get(t).is_type() => Some(t),
                        _ => self.type_named_like_its_variant(d),
                    })
                    .flatten();
                obj.res = Some(Res::Def(match ty {
                    Some(ty) if !resolve(field).starts_with(char::is_uppercase) => ty,
                    _ => d,
                }));
                None
            }
            None if crate::module::is_builtin_module(&resolve(head_name))
                && self.alias_of(head_name).is_none() =>
            {
                self.not_imported(head_name, span);
                obj.res = Some(Res::Error);
                Some(Res::Error)
            }
            // `m.x` after `import m.{ ... }` of a module that failed to
            // load: the failure is reported at the import.
            None if matches!(self.imports.get(&head_name), Some(Imported::Poisoned)) => {
                obj.res = Some(Res::Error);
                Some(Res::Error)
            }
            // `money.parse(s)` without `import money`: a module of the
            // package (`src/money.silt`) or a key of its `[dependencies]`.
            None if (self.importable)(head_name)
                && self.alias_of(head_name).is_none()
                && !self.imports.contains_key(&head_name) =>
            {
                self.not_imported(head_name, span);
                obj.res = Some(Res::Error);
                Some(Res::Error)
            }
            None => {
                self.unresolved_value(head_name, head_span, Some(field), "");
                obj.res = Some(Res::Error);
                Some(Res::Error)
            }
        }
    }

    /// The type of the variant `d` when it has the variant's name
    /// (`type Box(a) { Box(a), Empty }`): where a type is meant (a method
    /// through it, a `type a` argument) the name means it.
    pub(super) fn type_named_like_its_variant(&self, d: DefId) -> Option<DefId> {
        let def = self.defs.get(d);
        let ty = self.defs.variant_type(d)?;
        match ty.kind {
            DefKind::Type(t) if ty.name == def.name => Some(t.0),
            _ => None,
        }
    }

    /// Whether the type `d` is an enum (one with variants).
    fn enum_like(&self, d: DefId) -> bool {
        !self.defs.variants(d).is_empty()
    }

    /// The member `field` of the module `id`, bound as `bound_as`.
    fn module_member(&mut self, id: ModuleId, bound_as: Symbol, field: Symbol, span: Span) -> Res {
        let Some(exports) = self.module_exports(id) else {
            return Res::Error;
        };
        match exports.member(field).cloned() {
            Some(Binding::Ambiguous(ids)) => {
                self.ambiguous(field, span, &ids, Some(bound_as));
                Res::Error
            }
            Some(binding) => self.binding_res(&binding),
            // (A trait the module refused at its declaration: reported
            // there; so is a call through it, `m.Int.go(x)`.)
            None if exports.refused_traits.contains(&field) => Res::Error,
            None => {
                let d = missing_item(bound_as, id.builtin_name(), field, span, exports);
                self.error(d);
                Res::Error
            }
        }
    }
}

/// The help for a module `module` named where only some of its names
/// are imported (`import m.{ a }`, then `m.b`).
fn items_import_help(module: Symbol) -> String {
    format!(
        "`import {module}.{{ ... }}` binds only the names it lists; add `import {module}` to \
         write `{module}.<name>`"
    )
}
