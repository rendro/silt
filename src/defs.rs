//! Definitions: every name a module declares at its top level, and every
//! builtin type, variant and function, is a [`Def`] with a [`DefId`].
//!
//! The session holds one [`DefTable`]. The builtins are defs of
//! pseudo-modules, the prelude and one per builtin module (`list`,
//! `channel`, ...), registered once per process and shared by every
//! table. A module's defs are entered when the resolver
//! (`typechecker::names`) builds its scope; when the module is checked
//! again (an editor changed it), its defs are entered again in the same
//! slots.
//!
//! The resolver writes a [`Res`] on each AST node that names something:
//! what the name means at that place.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};

use crate::intern::Symbol;
use crate::source::Span;

/// A definition: an index into the [`DefTable`].
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct DefId(pub u32);

/// A record or enum type, named by its definition.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct TypeId(pub DefId);

/// A trait, named by its definition.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct TraitId(pub DefId);

/// The trait arguments of an impl, in full, as one key beside its trait
/// and the head of its type: an impl of a trait for a type is one of its
/// trait arguments (`From(List(Int)) for A` and `From(List(String)) for
/// A` are two). The key is the arguments' canonical text, which the
/// typechecker writes (aliases expanded, the impl's type variables
/// numbered as they first appear); a trait of no parameters has
/// [`ImplArgs::none`].
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct ImplArgs(crate::intern::Symbol);

impl ImplArgs {
    /// The key of the impls of a trait of no parameters.
    pub fn none() -> ImplArgs {
        ImplArgs(crate::intern::intern(""))
    }

    /// The key of the trait arguments whose canonical text is `text`.
    pub fn of(text: &str) -> ImplArgs {
        ImplArgs(crate::intern::intern(text))
    }
}

/// Whether other modules may name a definition.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Vis {
    Pub,
    Private,
    /// A `pub opaque type`: every module names it, and only its own
    /// sees what is in it.
    Opaque,
}

/// What a definition is.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum DefKind {
    Fn,
    Let,
    TypeAlias,
    /// A record or enum type.
    Type(TypeId),
    /// A variant of the enum `ty`, the `ordinal`th declared, with `arity`
    /// fields.
    Variant {
        ty: TypeId,
        ordinal: u16,
        arity: u16,
    },
    Trait(TraitId),
    /// A function of an embedder's host module.
    Host,
}

/// One definition.
#[derive(Copy, Clone, Debug)]
pub struct Def {
    pub module: ModuleId,
    pub name: Symbol,
    /// The span of the name where it is declared; a builtin's is
    /// [`Span::BUILTIN`].
    pub span: Span,
    pub vis: Vis,
    pub kind: DefKind,
}

impl Def {
    pub fn is_type(&self) -> bool {
        matches!(self.kind, DefKind::Type(_) | DefKind::TypeAlias)
    }
}

/// What a name means where it is written.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Res {
    /// A binding of the enclosing function, lambda, pattern or block, or
    /// a type variable.
    Local,
    Def(DefId),
    /// An imported module (or the alias of one).
    Module(ModuleId),
    /// Nothing: the resolver reported why, or the name comes from a
    /// module that failed to load, which is reported at its import.
    Error,
}

/// A row's number: what a call of a builtin carries
/// ([`Instr::CallBuiltin`](crate::bytecode::Instr)) and what a builtin
/// function is as a value ([`crate::value::Value::BuiltinFn`]). It is the row's place
/// among all rows ([`crate::builtins::registry::Registry::builtin`]) in this build of silt, and
/// means nothing in another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BuiltinId(pub(crate) u16);

/// A module: of a session's module graph, an index into
/// `crate::session::ModuleGraph::modules`; or a builtin pseudo-module
/// (the prelude, `list`, ...). Defined here, below the session, as the
/// checker and the compiler name modules too.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, PartialOrd, Ord, Default)]
pub struct ModuleId(pub u32);

impl ModuleId {
    /// The module's index in its graph.
    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// The first id of the builtin pseudo-modules: the prelude is
/// `ModuleId(BUILTIN_MODULE_BASE)`, the `k`th builtin module of
/// [`crate::module::builtin_modules`] is `ModuleId(BUILTIN_MODULE_BASE +
/// 1 + k)`. A module graph never has that many modules.
const BUILTIN_MODULE_BASE: u32 = 0xFFFF_0000;

impl ModuleId {
    /// The prelude: the names every module sees without an import.
    pub const PRELUDE: ModuleId = ModuleId(BUILTIN_MODULE_BASE);

    /// The pseudo-module of the builtin module `name` (`list`, ...).
    pub fn builtin(name: &str) -> Option<ModuleId> {
        crate::module::builtin_modules()
            .iter()
            .position(|m| *m == name)
            .map(|k| ModuleId(BUILTIN_MODULE_BASE + 1 + k as u32))
    }

    /// Whether this is the prelude or a builtin module.
    pub fn is_builtin(self) -> bool {
        self.0 >= BUILTIN_MODULE_BASE
    }

    /// The name of a builtin pseudo-module: `None` for the prelude and
    /// for a module of the graph.
    pub fn builtin_name(self) -> Option<&'static str> {
        let k = self.0.checked_sub(BUILTIN_MODULE_BASE + 1)?;
        crate::module::builtin_modules().get(k as usize).copied()
    }
}

/// The number of type arguments of the builtin type `name` when it is
/// opaque (`Bytes`, `tcp.TcpStream`, `TypeOf(a)`): it
/// has no variants and no fields, and the builtin registry lists it with
/// its module. `None` for any other name.
pub(crate) fn opaque_type_arity(name: &str) -> Option<usize> {
    crate::builtins::registry::registry().opaque_arity(name)
}

/// The type of a type written as a value (`json.parse(s, Pt)`, a `type a`
/// parameter): `TypeOf(Pt)`, a prelude type.
pub(crate) const TYPE_OF: &str = "TypeOf";

/// Every builtin type, with the builtin module that declares it (`None`
/// for the prelude), in the order of their ids: the `k`th is
/// `TypeId(DefId(k))`. The builtin definitions begin with them, so their
/// ids are known before anything else of the builtins is built. The
/// first are [`crate::typeinfo::RUNTIME_BUILTIN_TYPES`], whose ids are
/// the constants of [`crate::typeinfo::ty`]; then the prelude's, then
/// each module's: the records and enums the builtin registry declares
/// for it and its opaque handles.
pub(crate) fn builtin_types() -> &'static [(&'static str, Option<&'static str>)] {
    static TYPES: OnceLock<Vec<(&'static str, Option<&'static str>)>> = OnceLock::new();
    TYPES.get_or_init(|| {
        let registry = crate::builtins::registry::registry();
        // A module's types: the declared ones, then the opaque ones.
        let of_module = |m: &'static crate::builtins::registry::Module| {
            m.type_decls
                .iter()
                .map(|ty| ty.name)
                .chain(m.opaque.iter().map(|(name, _)| *name))
        };
        let module_of = |name: &str| {
            registry
                .modules
                .iter()
                .find(|m| of_module(m).any(|ty| ty == name))
                .map(|m| m.name)
        };
        let mut types: Vec<(&'static str, Option<&'static str>)> =
            crate::typeinfo::RUNTIME_BUILTIN_TYPES
                .iter()
                .map(|name| (*name, module_of(name)))
                .collect();
        let mut add = |name: &'static str, module: Option<&'static str>| {
            if !types.iter().any(|(known, _)| *known == name) {
                types.push((name, module));
            }
        };
        for ty in crate::types::builtins::BUILTIN_TYPES {
            if module_of(ty.name).is_some() {
                continue;
            }
            add(ty.name, None);
        }
        for ty in &registry.prelude_types {
            add(ty.name, None);
        }
        for (name, _) in crate::builtins::registry::PRELUDE_OPAQUE {
            add(name, None);
        }
        for module in &registry.modules {
            for name in of_module(module) {
                add(name, Some(module.name));
            }
        }
        types
    })
}

/// The traits of the prelude: the first of [`builtin_traits`]. No
/// program declares a trait of one of these names.
pub(crate) const PRELUDE_TRAITS: &[&str] = &[
    "Compare",
    "Display",
    "Equal",
    "Hash",
    "Number",
    "Functor",
    "Applicative",
    "Monad",
];

/// Every builtin trait, with the builtin module that declares it
/// (`None` for the prelude), in the order of their ids: the `k`th is
/// `TraitId(DefId(builtin_types().len() + k))`. The builtin definitions
/// enter them right after the builtin types. The prelude's come first,
/// then those the builtin registry declares for a module
/// (`json.Encode`).
pub(crate) fn builtin_traits() -> &'static [(&'static str, Option<&'static str>)] {
    static TRAITS: OnceLock<Vec<(&'static str, Option<&'static str>)>> = OnceLock::new();
    TRAITS.get_or_init(|| {
        let registry = crate::builtins::registry::registry();
        let prelude = PRELUDE_TRAITS.iter().map(|name| (*name, None));
        let modules = registry
            .modules
            .iter()
            .flat_map(|module| (module.trait_names.iter()).map(|name| (*name, Some(module.name))));
        prelude.chain(modules).collect()
    })
}

/// The builtin trait of the id `id`, with the builtin module that
/// declares it; `None` for the id of any other definition.
pub(crate) fn builtin_trait_of_id(id: DefId) -> Option<(&'static str, Option<&'static str>)> {
    let k = (id.0 as usize).checked_sub(builtin_types().len())?;
    builtin_traits().get(k).copied()
}

/// The builtin trait whose method `method` is (`display` of Display,
/// `encode` of json.Encode); `None` for any other name.
pub(crate) fn builtin_trait_of_method(method: &str) -> Option<TraitId> {
    builtin_trait_id(
        STRUCTURAL_TRAITS
            .iter()
            .find(|name| name.to_ascii_lowercase() == method)?,
    )
}

/// The builtin traits a type has by its structure: the prelude's four,
/// which a builtin type derives (`crate::builtins::registry::DERIVED`),
/// then json's two. Each has one method, its name in lower case
/// (`display` of Display). They are found by the value: a value of a
/// type with one reaches its impl where the code runs, and no dictionary
/// is passed for it (`crate::evidence`). The others, `Number` and the
/// traits of type constructors (Functor, Applicative, Monad), are
/// passed with dictionaries as a program's traits are: `a.from_int(0)`
/// and `m.pure(x)` have no value of the type to find its impl by.
/// (An operator on numbers is still found by the value: the VM's
/// arithmetic reads it.)
pub(crate) const STRUCTURAL_TRAITS: &[&str] =
    &["Equal", "Compare", "Hash", "Display", "Encode", "Decode"];

/// The builtin traits a program cannot implement by hand: a type has
/// them by its structure (`Number`: `Int` and `Float`).
pub(crate) const SEALED_TRAITS: &[&str] = &["Equal", "Compare", "Hash", "Number"];

/// The structural traits a type has unless an impl of the trait is
/// written for it: `Display`, `json.Encode` and `json.Decode`.
pub(crate) fn writable_structural() -> impl Iterator<Item = &'static str> {
    (STRUCTURAL_TRAITS.iter().copied()).filter(|name| !SEALED_TRAITS.contains(name))
}

/// The builtin traits of type constructors: a program writes impls of
/// them, and a builtin bounded by one (`list.sequence`) calls the
/// methods of the impl it is passed.
pub(crate) const CONSTRUCTOR_TRAITS: &[&str] = &["Functor", "Applicative", "Monad"];

/// Whether a value of a type with the trait `t` is passed with the
/// trait's dictionary: a trait a program declares, or a builtin one that
/// is not found by the value ([`STRUCTURAL_TRAITS`]).
pub(crate) fn has_dictionary(t: TraitId) -> bool {
    // (Asked of every predicate the checker meets: by the builtin
    // trait's place, not its name.)
    static FOUND_BY_VALUE: OnceLock<Vec<bool>> = OnceLock::new();
    let found_by_value = FOUND_BY_VALUE.get_or_init(|| {
        (builtin_traits().iter())
            .map(|(name, _)| STRUCTURAL_TRAITS.contains(name))
            .collect()
    });
    let k = (t.0.0 as usize).wrapping_sub(builtin_types().len());
    !found_by_value.get(k).copied().unwrap_or(false)
}

/// The id of the builtin trait `name`; `None` when no builtin trait has
/// that name.
pub(crate) fn builtin_trait_id(name: &str) -> Option<TraitId> {
    builtin_traits()
        .iter()
        .position(|(t, _)| *t == name)
        .map(|k| TraitId(DefId((builtin_types().len() + k) as u32)))
}

/// The id of the builtin type `name`; `None` when no builtin type has
/// that name. Builtin type names are unique.
pub(crate) fn builtin_type_id(name: &str) -> Option<TypeId> {
    static INDEX: OnceLock<HashMap<&'static str, u32>> = OnceLock::new();
    INDEX
        .get_or_init(|| {
            builtin_types()
                .iter()
                .enumerate()
                .map(|(k, (name, _))| (*name, k as u32))
                .collect()
        })
        .get(name)
        .map(|k| TypeId(DefId(*k)))
}

/// The builtin definitions, shared by every [`DefTable`]: ids
/// `0..defs.len()`.
#[derive(Debug, Default)]
pub struct BuiltinDefs {
    pub defs: Vec<Def>,
    /// The variants of each builtin enum, in declaration order.
    pub variants: HashMap<DefId, Vec<DefId>>,
}

/// Every definition of a session.
#[derive(Clone, Debug)]
pub struct DefTable {
    builtins: Arc<BuiltinDefs>,
    /// The session's definitions: id `builtins.defs.len() + i` is
    /// `defs[i]`. A slot whose module was entered again and declares
    /// fewer names is `None` until it is reused.
    defs: Vec<Option<Def>>,
    /// The definitions of each module, in the order they were entered.
    by_module: HashMap<ModuleId, Vec<DefId>>,
    /// The definitions of each module by name, each name's in the order
    /// they were entered: [`DefTable::named`], so that finding one name
    /// does not read the whole module.
    by_name: HashMap<(ModuleId, Symbol), Vec<DefId>>,
    /// The variants of each enum of the session, in declaration order.
    variants: HashMap<DefId, Vec<DefId>>,
    /// The slots of each module that was cleared, to be reused.
    free: HashMap<ModuleId, VecDeque<DefId>>,
    /// The type each alias of the session names by its head (`Color`
    /// for `type C = Color`, `Box` for `type IntBox = Box(Int)`), when
    /// that is a type with a definition.
    alias_types: HashMap<DefId, DefId>,
    /// What [`DefTable::get`] answers for an empty slot: a private `let`
    /// named `_` of no module, which no name reaches.
    vacant: Def,
}

impl DefTable {
    pub fn new(builtins: Arc<BuiltinDefs>) -> DefTable {
        DefTable {
            builtins,
            defs: Vec::new(),
            by_module: HashMap::new(),
            by_name: HashMap::new(),
            variants: HashMap::new(),
            free: HashMap::new(),
            alias_types: HashMap::new(),
            vacant: Def {
                module: ModuleId(u32::MAX),
                name: crate::intern::intern("_"),
                span: Span::BUILTIN,
                vis: Vis::Private,
                kind: DefKind::Let,
            },
        }
    }

    /// Record that the alias `alias` names the type `ty` by its head.
    pub fn set_alias_type(&mut self, alias: DefId, ty: DefId) {
        self.alias_types.insert(alias, ty);
    }

    /// The type `id` names: an alias's type (through aliases of
    /// aliases), any other definition itself.
    pub fn through_alias(&self, id: DefId) -> DefId {
        let mut at = id;
        // (No chain has more links than there are aliases: a cycle, which
        // is rejected where it is declared, ends too.)
        for _ in 0..=self.alias_types.len() {
            match self.alias_types.get(&at) {
                Some(next) => at = *next,
                None => break,
            }
        }
        at
    }

    /// The definition `id`. Panics on an id of another table. An id
    /// whose module was entered again and no longer declares it (one an
    /// editor still holds from an earlier check) names a `let` that no
    /// name reaches: what asks for it finds nothing to use.
    pub fn get(&self, id: DefId) -> &Def {
        let index = id.0 as usize;
        let builtin = self.builtins.defs.len();
        if index < builtin {
            return &self.builtins.defs[index];
        }
        self.defs[index - builtin].as_ref().unwrap_or(&self.vacant)
    }

    /// The variants of the enum `ty`, in declaration order.
    pub fn variants(&self, ty: DefId) -> &[DefId] {
        self.builtins
            .variants
            .get(&ty)
            .or_else(|| self.variants.get(&ty))
            .map_or(&[], Vec::as_slice)
    }

    /// The type a variant belongs to; `None` for any other definition.
    pub fn variant_type(&self, variant: DefId) -> Option<&Def> {
        match self.get(variant).kind {
            DefKind::Variant { ty, .. } => Some(self.get(ty.0)),
            _ => None,
        }
    }

    /// The definitions of module `module`, in the order they were entered.
    pub fn of_module(&self, module: ModuleId) -> &[DefId] {
        self.by_module.get(&module).map_or(&[], Vec::as_slice)
    }

    /// The definitions of module `module` named `name`, in the order
    /// they were entered: those of [`DefTable::of_module`] with that
    /// name.
    pub fn named(&self, module: ModuleId, name: Symbol) -> &[DefId] {
        self.by_name.get(&(module, name)).map_or(&[], Vec::as_slice)
    }

    /// Forget the definitions of `module` before it is entered again:
    /// its slots are reused by [`DefTable::add`].
    pub fn clear_module(&mut self, module: ModuleId) {
        let builtin = self.builtins.defs.len();
        let ids = self.by_module.remove(&module).unwrap_or_default();
        for id in &ids {
            if let Some(def) = &self.defs[id.0 as usize - builtin] {
                self.by_name.remove(&(module, def.name));
            }
            self.defs[id.0 as usize - builtin] = None;
            self.variants.remove(id);
            self.alias_types.remove(id);
        }
        self.free.entry(module).or_default().extend(ids);
    }

    /// Enter `def` as a definition of its module, in a slot the module
    /// had before if one is free.
    pub fn add(&mut self, def: Def) -> DefId {
        let builtin = self.builtins.defs.len();
        let module = def.module;
        let name = def.name;
        let id = match self.free.get_mut(&module).and_then(|free| free.pop_front()) {
            Some(id) => {
                self.defs[id.0 as usize - builtin] = Some(def);
                id
            }
            None => {
                self.defs.push(Some(def));
                DefId((builtin + self.defs.len() - 1) as u32)
            }
        };
        self.by_module.entry(module).or_default().push(id);
        self.by_name.entry((module, name)).or_default().push(id);
        id
    }

    /// Change the kind of the definition `id` of this session.
    pub fn set_kind(&mut self, id: DefId, kind: DefKind) {
        let builtin = self.builtins.defs.len();
        if let Some(def) = self.defs[id.0 as usize - builtin].as_mut() {
            def.kind = kind;
        }
    }

    /// Record `variant` as the next variant of the enum `ty`.
    pub fn add_variant(&mut self, ty: DefId, variant: DefId) {
        self.variants.entry(ty).or_default().push(variant);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intern::intern;

    fn def(module: u32, name: &str, kind: DefKind) -> Def {
        Def {
            module: ModuleId(module),
            name: intern(name),
            span: Span::BUILTIN,
            vis: Vis::Private,
            kind,
        }
    }

    /// The definitions of one name, as `named` gives them: those of
    /// `of_module` with that name, in the same order.
    fn by_reading(defs: &DefTable, module: u32, name: &str) -> Vec<DefId> {
        (defs.of_module(ModuleId(module)).iter().copied())
            .filter(|id| defs.get(*id).name == intern(name))
            .collect()
    }

    /// `named` finds what reading the whole module finds, in the order
    /// the definitions were entered, after a module is entered again
    /// in fewer and reused slots too.
    #[test]
    fn named_is_the_module_read_for_one_name() {
        let mut defs = crate::typechecker::names::new_def_table();
        let f = defs.add(def(1, "f", DefKind::Fn));
        let g = defs.add(def(1, "g", DefKind::Fn));
        let f_let = defs.add(def(1, "f", DefKind::Let));
        let other = defs.add(def(2, "f", DefKind::Fn));
        assert_eq!(defs.named(ModuleId(1), intern("f")), [f, f_let]);
        assert_eq!(defs.named(ModuleId(1), intern("g")), [g]);
        assert_eq!(defs.named(ModuleId(2), intern("f")), [other]);
        assert!(defs.named(ModuleId(1), intern("h")).is_empty());

        defs.clear_module(ModuleId(1));
        assert!(defs.named(ModuleId(1), intern("f")).is_empty());
        assert!(defs.named(ModuleId(1), intern("g")).is_empty());
        assert_eq!(defs.named(ModuleId(2), intern("f")), [other]);

        let h = defs.add(def(1, "h", DefKind::Fn));
        let f_again = defs.add(def(1, "f", DefKind::Fn));
        assert_eq!(defs.named(ModuleId(1), intern("h")), [h]);
        assert_eq!(defs.named(ModuleId(1), intern("f")), [f_again]);
        assert!(defs.named(ModuleId(1), intern("g")).is_empty());
        for (module, name) in [(1, "f"), (1, "g"), (1, "h"), (2, "f")] {
            assert_eq!(
                defs.named(ModuleId(module), intern(name)),
                by_reading(&defs, module, name),
                "{module} {name}"
            );
        }
    }
}
