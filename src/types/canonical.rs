//! Canonical type-equality relation.
//!
//! `canonicalize(t)` reduces a [`Type`] to its canonical form. Two types
//! are considered "the same" iff their canonical forms are structurally
//! equal modulo type-var alpha-equivalence. This is the single source
//! of truth for type identity across the typechecker, compiler, and VM.
//!
//! The current reduction set is:
//!
//! - User `type Foo = Bar` alias expansion: a `Type::Generic(name, args)`
//!   whose `name` is registered in the [`Resolver`] alias registry
//!   expands to its stored target with `args` substituted (Phase D),
//!   up to [`EXPANSION_LIMIT`] parts.
//!
//! ## Phase history (A through D — all live)
//!
//! Phase A originally shipped this module standalone — exposing
//! `canonicalize`, `types_equal`, and `canonical_name` with unit
//! coverage but no callers. That is no longer true: phase B routed the
//! unifier (`unify` in `src/typechecker/mod.rs`) and the typechecker's
//! `resolve_type_expr` / `type_name_for_impl` through `canonicalize`;
//! phase C pointed the VM's runtime dispatch (via
//! `crate::value::dispatch_type_for_value`) and the compiler's keying of impl
//! methods (via `canonical_head`) at the canonical-name oracle;
//! phase D added the alias registry described below.
//!
//! ## Display vs canonical name
//!
//! `canonical_name` is the runtime-dispatch oracle, not a diagnostic
//! renderer: an alias written in the source is shown as the type it
//! stands for.
//!
//! ## Phase D: user type aliases (and the alias registry)
//!
//! Phase D introduces user-declared type aliases (`type Bytes = List(Int)`
//! and `type Pair(a) = (a, a)`). Aliases are transparent: every mention
//! reduces to the target's canonical form for typechecking, dispatch, and
//! runtime. The alias name is preserved in user-facing diagnostics where
//! the user wrote it (the value-side `Display` of `Type` is unchanged);
//! internally-inferred types continue to spell themselves out (e.g. `let x:
//! Bytes = ...; let y = x` infers `y : List(Int)` for diagnostics on `y`).
//!
//! Phase A's `canonicalize` was a pure function with no shared state.
//! Phase D adds a compile-session-scoped alias registry — see
//! [`Resolver::register_alias`] / [`Resolver::lookup_alias`] — that
//! the typechecker populates at decl-processing time and the
//! canonicaliser reads when expanding alias references. Implementation
//! notes:
//!
//! - The registry lives on a [`Resolver`] instance in the checker
//!   tables a compilation session holds (`typechecker::Tables`): every
//!   module's check of the session reads and adds to the one
//!   `Resolver`, so module B importing module A sees A's aliases, and
//!   nothing leaks between sessions.
//! - An alias is keyed by its [`TypeId`]: two modules may each declare
//!   an alias of one name.
//! - Phase A unit tests in this module continue to pass because they
//!   exercise built-in types only — no aliases registered.
//! - The typechecker assigns one fresh `TyVar` per alias parameter at
//!   registration time; an expansion puts the arguments in for them
//!   (`Resolver::written_out`).

use crate::defs::TypeId;
use crate::intern::Symbol;
use crate::types::{Container, TyVar, Type, TypeRef};
use std::borrow::Cow;
use std::collections::HashMap;
use std::rc::Rc;

/// Resolved type-alias entry stored in the global alias registry.
///
/// Populated by the typechecker when it processes a `TypeBody::Alias`
/// declaration: the target [`crate::ast::TypeExpr`] is resolved to a [`Type`], a
/// fresh `TyVar` is allocated for each alias parameter, and the result
/// is registered here. The canonicaliser then expands an alias
/// reference by substituting the call-site type arguments into the
/// stored `target_param_var_ids` and recursively canonicalising.
///
/// The `TyVar`s used for params here come from the same global TyVar
/// space as the rest of inference; this is fine because they are only
/// ever observed inside the substitution mapping local to one
/// canonicalisation call.
#[derive(Debug, Clone)]
pub struct AliasInfo {
    /// Type-parameter names in source order (e.g. `[a]` for
    /// `type Pair(a) = (a, a)`). Empty for non-parametric aliases.
    pub params: Vec<Symbol>,
    /// `TyVar` ids allocated for each parameter at registration time,
    /// parallel to `params`. The target carries `Type::Var(id)` at
    /// every position where the user wrote the param name; expansion
    /// substitutes through these ids.
    pub param_var_ids: Vec<TyVar>,
    /// The resolved target type: the right-hand side of the alias decl
    /// after `resolve_type_expr`. This is *not* canonicalised here —
    /// the canonicaliser expands it at each use, then substitutes the
    /// call-site args.
    pub target: Type,
}

/// Compile-session-scoped storage for the alias registry: one per
/// session, shared by every module's check.
///
/// An alias is keyed by its definition, so two modules' aliases of one
/// name are two entries.
#[derive(Debug, Clone, Default)]
pub struct Resolver {
    aliases: HashMap<TypeId, AliasInfo>,
    /// The size of each alias's target with its aliases expanded, as
    /// they were when the alias was registered: the checker registers
    /// an alias after the aliases its target names
    /// (`TypeChecker::declare_aliases`). So the size of a type is counted
    /// in the time it takes to read it, however many parts it has.
    sizes: HashMap<TypeId, Size>,
}

/// The parts a type has with its aliases expanded, counted without
/// expanding one.
#[derive(Debug, Clone, Default)]
struct Size {
    /// The parts that are no type variable.
    fixed: usize,
    /// How often each type variable stands in it.
    vars: HashMap<TyVar, usize>,
    /// Whether a part of it is refused already (`Type::Error`).
    holds_error: bool,
    /// Whether it is an alias past the limit around a part refused
    /// already: it is `Type::Error` whole, and nothing is told again.
    refused: bool,
    /// The first alias in it whose expansion passes the limit.
    too_large: Option<TypeRef>,
}

impl Size {
    fn parts(&self) -> usize {
        self.vars
            .values()
            .fold(self.fixed, |n, k| n.saturating_add(*k))
    }

    /// Count `part` in, `times` times.
    fn add(&mut self, mut part: Size, times: usize) {
        self.fixed = (self.fixed).saturating_add(part.fixed.saturating_mul(times));
        self.holds_error |= part.holds_error;
        self.too_large = self.too_large.or(part.too_large);
        // (The fewer variables into the more: a type nested deep is
        // counted in the time it takes to read it.)
        if times == 1 && part.vars.len() > self.vars.len() {
            std::mem::swap(&mut self.vars, &mut part.vars);
        }
        for (var, k) in part.vars {
            let count = self.vars.entry(var).or_default();
            *count = count.saturating_add(k.saturating_mul(times));
        }
    }
}

impl Resolver {
    /// Allocate a fresh resolver with empty maps.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a user-declared type alias. Called by the typechecker
    /// at decl-processing time. Registering the same alias again (its
    /// module is checked again) replaces the entry.
    pub fn register_alias(&mut self, alias: TypeRef, info: AliasInfo) {
        self.sizes.insert(alias.id, self.size_of(&info.target));
        self.aliases.insert(alias.id, info);
    }

    /// The alias that passes [`EXPANSION_LIMIT`] where the target of
    /// `alias` is expanded, if one does.
    pub(crate) fn past_limit(&self, alias: TypeRef) -> Option<TooLarge> {
        self.sizes.get(&alias.id)?.too_large.map(TooLarge)
    }

    /// The size of `ty` with its aliases expanded.
    fn size_of(&self, ty: &Type) -> Size {
        let (name, args, target, info) = match ty {
            Type::Var(v) => {
                return Size {
                    vars: HashMap::from([(*v, 1)]),
                    ..Size::default()
                };
            }
            Type::Generic(name, args)
                if let Some(target) = self.sizes.get(&name.id)
                    && let Some(info) = self.aliases.get(&name.id) =>
            {
                (name, args, target, info)
            }
            _ => {
                let mut size = Size {
                    fixed: 1,
                    holds_error: *ty == Type::Error,
                    ..Size::default()
                };
                ty.parts().for_each(|part| size.add(self.size_of(part), 1));
                return size;
            }
        };
        let args: Vec<Size> = args.iter().map(|arg| self.size_of(arg)).collect();
        let around_error = args.iter().any(|arg| arg.holds_error);
        let mut size = Size {
            fixed: target.fixed,
            holds_error: target.holds_error,
            too_large: (args.iter().find_map(|arg| arg.too_large)).or(target.too_large),
            ..Size::default()
        };
        let mut given: HashMap<TyVar, Size> =
            info.param_var_ids.iter().copied().zip(args).collect();
        for (&var, &times) in &target.vars {
            let part = given.remove(&var).unwrap_or_else(|| Size {
                vars: HashMap::from([(var, 1)]),
                ..Size::default()
            });
            size.add(part, times);
        }
        if size.too_large.is_none() && size.parts() > EXPANSION_LIMIT {
            if around_error {
                return Size {
                    fixed: 1,
                    holds_error: true,
                    refused: true,
                    ..Size::default()
                };
            }
            size.too_large = Some(*name);
        }
        size
    }

    /// `ty`, no alias of which passes the limit, with its aliases
    /// expanded and the variables of `given` as the types they have
    /// there: each alias as its target, with its arguments, expanded,
    /// for its parameters. (An alias given fewer arguments than it has
    /// parameters, a bare name of a generic one, keeps the variables of
    /// the others.)
    fn written_out(&self, ty: &Type, given: &[(TyVar, Rc<Type>)]) -> Type {
        type Given = [(TyVar, Rc<Type>)];
        fn of(given: &Given, var: TyVar) -> Option<&Rc<Type>> {
            given.iter().find_map(|(v, ty)| (*v == var).then_some(ty))
        }
        let (mut ty, mut given) = (ty, Cow::Borrowed(given));
        // (An alias of an alias is one more round, not one level deeper.)
        loop {
            match ty {
                Type::Var(v) => {
                    return of(&given, *v).map_or_else(|| ty.clone(), |ty| Type::clone(ty));
                }
                Type::Generic(name, args)
                    if let Some(info) = self.aliases.get(&name.id)
                        && let Some(target) = self.sizes.get(&name.id) =>
                {
                    if self.size_of(ty).refused {
                        return Type::Error;
                    }
                    // (An argument the target has no place for is not
                    // written out: the size does not count it.)
                    let args = (info.param_var_ids.iter().copied().zip(args))
                        .filter(|(var, _)| target.vars.contains_key(var))
                        .map(|(var, arg)| match arg {
                            Type::Var(v) if let Some(ty) = of(&given, *v) => (var, ty.clone()),
                            _ => (var, Rc::new(self.written_out(arg, &given))),
                        })
                        .collect();
                    (ty, given) = (&info.target, Cow::Owned(args));
                }
                _ => return ty.map_parts(|part| self.written_out(part, &given)),
            }
        }
    }

    /// Look up a registered alias. Returns `None` for a type that is
    /// not an alias.
    pub fn lookup_alias(&self, alias: TypeRef) -> Option<AliasInfo> {
        self.aliases.get(&alias.id).cloned()
    }

    /// Remove a registered alias: what its module's check declared is
    /// forgotten.
    pub fn unregister_alias(&mut self, alias: TypeRef) {
        self.aliases.remove(&alias.id);
        self.sizes.remove(&alias.id);
    }

    /// What the registry holds, for a test that compares two states of
    /// a session: each alias, in a fixed order.
    #[cfg(test)]
    pub fn fingerprint(&self) -> Vec<String> {
        let mut rows: Vec<String> = self
            .aliases
            .keys()
            .map(|id| format!("alias {id:?}"))
            .collect();
        rows.sort();
        rows
    }
}

/// Reduce a type to its canonical form.
///
/// Recursive structural walk. The current reduction set is:
///
/// - `Type::Generic(name, args)` whose `name` is a registered alias ->
///   the alias's stored target with `args` substituted into its
///   parameters, then canonicalised. (A name cannot be declared as
///   both a record and an alias: a declared record's `Generic` head is
///   never an alias.)
///
/// Every other variant is rebuilt structurally with each contained
/// type recursively canonicalised. Primitive variants and type
/// variables are returned unchanged. A type an alias would expand past
/// [`EXPANSION_LIMIT`] is `Type::Error` ([`expand`] says which alias).
pub(crate) fn canonicalize(resolver: &Resolver, ty: &Type) -> Type {
    expand(resolver, ty).unwrap_or(Type::Error)
}

/// The most parts a type may have where an alias is expanded: a type
/// node (`Int`, `Pr(_, _)`, a tuple, a function) is one part. An alias
/// that doubles its argument (`type D(x) = Pr(x, x)`) gives `2^k`
/// parts in `D(D(...(Int)))` written `k` deep.
pub(crate) const EXPANSION_LIMIT: usize = 100_000;

/// The alias whose expansion would have more than [`EXPANSION_LIMIT`]
/// parts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TooLarge(pub(crate) TypeRef);

/// [`canonicalize`], or the alias whose expansion passes
/// [`EXPANSION_LIMIT`]. The size of each expansion is counted before
/// it is built, so nothing larger than the limit is ever built.
pub(crate) fn expand(resolver: &Resolver, ty: &Type) -> Result<Type, TooLarge> {
    // (Most types name no alias, and apply no type constructor.)
    if !ty.any(&mut |t| match t {
        Type::Generic(name, _) => resolver.aliases.contains_key(&name.id),
        Type::App(..) => true,
        _ => false,
    }) {
        return Ok(ty.clone());
    }
    match resolver.size_of(ty).too_large {
        Some(alias) => Err(TooLarge(alias)),
        None => Ok(resolver.written_out(ty, &[])),
    }
}

/// The number of parts of `ty`, which names no alias, counted up to one
/// past [`EXPANSION_LIMIT`].
pub(crate) fn size_within(ty: &Type) -> usize {
    ty.parts().fold(1, |sum, part| match sum > EXPANSION_LIMIT {
        true => sum,
        false => sum + size_within(part),
    })
}

/// Type identity check.
///
/// Two types are equal iff their canonical forms are structurally
/// equal. Phase A uses `PartialEq` for the structural comparison; this
/// matches the existing conventions in `inference.rs` where the
/// unifier alpha-renames before its own equality checks. Full
/// alpha-equivalence (different fresh ids in structurally identical
/// positions count as equal) is a phase-B+ concern: the unifier will
/// continue to handle var-binding via its substitution map, and
/// [`types_equal`] is only consulted on already-substituted types.
#[cfg(test)]
pub(crate) fn types_equal(resolver: &Resolver, a: &Type, b: &Type) -> bool {
    canonicalize(resolver, a) == canonicalize(resolver, b)
}

/// Single canonical built-in type name used by the runtime, compiler,
/// and typechecker for dispatch lookup.
///
/// Returns `String` (rather than the `&'static str` the design sketch
/// originally suggested) because a user-declared type's
/// `Type::Generic` carries a runtime-interned [`Symbol`]
/// names whose backing string is owned by the interner pool, not a
/// `'static` literal. Built-in names (`"Int"`, `"List"`, `"Map"`, ...)
/// match the entries in [`crate::types::builtins::BUILTIN_TYPES`]; the
/// parity-lock test in this module asserts that every built-in entry
/// has a corresponding [`Type`] producing the same string.
///
/// For user-defined types the identity *is* the name: a `Record`
/// declared as `type Point { x: Int, y: Int }` canonicalises to
/// `"Point"`, and a parameterised `Type::Generic("Result", [Int, String])`
/// canonicalises to `"Result"` (parameters are stripped because dispatch
/// lookup is by head constructor).
pub(crate) fn canonical_name(ty: &Type) -> String {
    match ty {
        // ── Primitives, containers, tuples, functions ──────────────
        Type::Int
        | Type::Float
        | Type::Bool
        | Type::String
        | Type::Unit
        | Type::Container(_)
        | Type::Fun(..) => ty.builtin_name().unwrap_or_default().to_string(),

        Type::Generic(name, _) => crate::intern::resolve(name.name),

        // ── Diagnostic / inference-internal shapes ─────────────────
        // These should never reach a dispatch-name consumer in
        // production code (Var has been substituted, Error has been
        // suppressed, Never is bottom). Return descriptive placeholder
        // strings so an accidental phase-C wiring failure is debug-
        // visible rather than silently producing "" (which collides
        // with the empty-name case in lookup tables).
        Type::Var(_) => "_".to_string(),
        Type::Rigid(r) => r.name.to_string(),
        Type::Error => "_".to_string(),
        Type::Never => "Never".to_string(),
        // A constructor variable applied: as a variable. A constructor:
        // its head.
        Type::App(..) => "_".to_string(),
        Type::Con(head, _) => crate::intern::resolve(head.type_ref().name),
    }
}

/// The type a dispatch table knows `ty` by: the type itself, or for a
/// user alias, the head of the type it stands for.
///
/// Registered user aliases route to the canonical head of their
/// target: `type Bytes = List(Int)` collapses to `List`; chained
/// aliases collapse fully via recursion.
///
/// Any other type is its own head.
pub(crate) fn canonical_head(resolver: &Resolver, ty: TypeRef) -> TypeRef {
    if let Some(info) = resolver.lookup_alias(ty) {
        let canon_target = canonicalize(resolver, &info.target);
        if let Some(head) = head_of_canon(&canon_target) {
            return canonical_head(resolver, head);
        }
    }
    ty
}

/// The head type of a canonical type: the builtin type of a primitive
/// or container, the named type of a record or `Generic`. Used both by
/// this module's alias-routing logic and by the typechecker's trait-impl
/// registration path.
///
/// Returns `None` for shapes that have no nominal head (raw
/// type-variables, error / never sentinels).
pub(crate) fn head_of_canon(ty: &Type) -> Option<TypeRef> {
    match ty {
        Type::Int
        | Type::Float
        | Type::Bool
        | Type::String
        | Type::Unit
        | Type::Container(_)
        | Type::Fun(..) => ty.builtin_name().map(TypeRef::builtin),
        Type::Generic(name, _) => Some(*name),
        // A type constructor is keyed by its head, as its types are.
        Type::Con(head, _) => Some(head.type_ref()),
        Type::App(..) | Type::Var(_) | Type::Rigid(_) | Type::Error | Type::Never => None,
    }
}

/// The builtin type of each kind of value that is no record and no
/// variant, found once: a method call that finds its method where the
/// code runs asks for the type of its receiver every time.
pub(crate) struct KindTypes {
    pub(crate) int: TypeId,
    pub(crate) float: TypeId,
    pub(crate) bool: TypeId,
    pub(crate) string: TypeId,
    pub(crate) list: TypeId,
    pub(crate) map: TypeId,
    pub(crate) set: TypeId,
    pub(crate) tuple: TypeId,
    pub(crate) channel: TypeId,
    pub(crate) function: TypeId,
    pub(crate) unit: TypeId,
    pub(crate) bytes: TypeId,
    pub(crate) tcp_listener: TypeId,
    pub(crate) tcp_stream: TypeId,
    pub(crate) regex: TypeId,
    pub(crate) url: TypeId,
}

pub(crate) fn kind_types() -> &'static KindTypes {
    static KINDS: std::sync::OnceLock<KindTypes> = std::sync::OnceLock::new();
    KINDS.get_or_init(|| {
        let of = |ty: Type| TypeRef::builtin(&canonical_name(&ty)).id;
        let unit = || Box::new(Type::Unit);
        KindTypes {
            int: of(Type::Int),
            float: of(Type::Float),
            bool: of(Type::Bool),
            string: of(Type::String),
            list: of(Type::Container(Container::List(unit()))),
            map: of(Type::Container(Container::Map(unit(), unit()))),
            set: of(Type::Container(Container::Set(unit()))),
            tuple: of(Type::Container(Container::Tuple(vec![]))),
            channel: of(Type::Container(Container::Channel(unit()))),
            function: of(Type::Fun(vec![], unit())),
            unit: of(Type::Unit),
            bytes: TypeRef::builtin("Bytes").id,
            tcp_listener: TypeRef::builtin("TcpListener").id,
            tcp_stream: TypeRef::builtin("TcpStream").id,
            regex: TypeRef::builtin("Regex").id,
            url: TypeRef::builtin("Url").id,
        }
    })
}

/// Whether `id` is an opaque type of a builtin module whose values are a
/// kind of their own: `tcp.TcpListener`, `tcp.TcpStream`, `regex.Regex`,
/// `url.Url`, and the handles of `postgres` (`PgPool`, `PgTx`,
/// `PgCursor`), variants of types of their own that no program can make.
pub(crate) fn is_opaque_value_type(id: TypeId) -> bool {
    let kinds = kind_types();
    [
        kinds.tcp_listener,
        kinds.tcp_stream,
        kinds.regex,
        kinds.url,
        crate::typeinfo::ty::PG_POOL,
        crate::typeinfo::ty::PG_TX,
        crate::typeinfo::ty::PG_CURSOR,
    ]
    .contains(&id)
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A type of a module, with an id no definition table hands out.
    fn user_type(name: &str) -> TypeRef {
        let k = name
            .bytes()
            .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32))
            % 1000;
        TypeRef {
            id: crate::defs::TypeId(crate::defs::DefId(u32::MAX - 1 - k)),
            name: intern::intern(name),
        }
    }
    use crate::intern;
    use crate::types::builtins::{BUILTIN_TYPES, BuiltinKind};

    // Helper: build the smallest Type instance whose head constructor
    // matches a given builtin surface name. Used to parity-lock
    // canonical_name against BUILTIN_TYPES.
    fn type_for_builtin(name: &str) -> Option<Type> {
        match name {
            "Int" => Some(Type::Int),
            "Float" => Some(Type::Float),
            "Bool" => Some(Type::Bool),
            "String" => Some(Type::String),
            "()" => Some(Type::Unit),
            "List" => Some(Type::Container(Container::List(Box::new(Type::Int)))),
            "Map" => Some(Type::Container(Container::Map(
                Box::new(Type::Int),
                Box::new(Type::Int),
            ))),
            "Set" => Some(Type::Container(Container::Set(Box::new(Type::Int)))),
            "Channel" => Some(Type::Container(Container::Channel(Box::new(Type::Int)))),
            "Tuple" => Some(Type::Container(Container::Tuple(vec![
                Type::Int,
                Type::Int,
            ]))),
            "Fn" => Some(Type::Fun(vec![Type::Int], Box::new(Type::Int))),
            _ => None,
        }
    }

    // ── canonicalize: reductions ───────────────────────────────────

    #[test]
    fn canonicalize_idempotent() {
        // canonicalize(canonicalize(t)) == canonicalize(t) for a
        // representative cross-section of shapes. Locks in the
        // fixed-point property: the canonical form is the unique
        // representative of an equivalence class, so re-running the
        // reducer must not change it.
        let cases = [
            Type::Int,
            Type::Container(Container::List(Box::new(Type::Container(Container::List(
                Box::new(Type::Int),
            ))))),
            Type::Fun(
                vec![Type::Container(Container::List(Box::new(Type::Int)))],
                Box::new(Type::Container(Container::Set(Box::new(Type::Bool)))),
            ),
            Type::Container(Container::Tuple(vec![
                Type::Container(Container::List(Box::new(Type::Int))),
                Type::Bool,
            ])),
            Type::Container(Container::Map(
                Box::new(Type::Int),
                Box::new(Type::Container(Container::List(Box::new(Type::String)))),
            )),
            Type::Var(7),
            Type::Error,
            Type::Never,
            Type::Unit,
        ];
        let res = Resolver::new();
        for t in &cases {
            let once = canonicalize(&res, t);
            let twice = canonicalize(&res, &once);
            assert_eq!(
                once, twice,
                "canonicalize is not idempotent for {t:?}: once={once:?} twice={twice:?}"
            );
        }
    }

    #[test]
    fn canonicalize_leaves_primitives_unchanged() {
        let res = Resolver::new();
        for t in [Type::Int, Type::Float, Type::Bool, Type::String, Type::Unit] {
            assert_eq!(canonicalize(&res, &t), t);
        }
    }

    #[test]
    fn canonicalize_leaves_special_shapes_unchanged() {
        let res = Resolver::new();
        assert_eq!(canonicalize(&res, &Type::Var(0)), Type::Var(0));
        assert_eq!(canonicalize(&res, &Type::Error), Type::Error);
        assert_eq!(canonicalize(&res, &Type::Never), Type::Never);
    }

    // ── types_equal ────────────────────────────────────────────────

    #[test]
    fn types_equal_distinct_primitives_not_equal() {
        let res = Resolver::new();
        assert!(!types_equal(&res, &Type::Int, &Type::Float));
        assert!(!types_equal(&res, &Type::Int, &Type::Bool));
        assert!(!types_equal(&res, &Type::String, &Type::Bool));
        assert!(!types_equal(&res, &Type::Unit, &Type::Int));
    }

    #[test]
    fn types_equal_distinct_inner_types_not_equal() {
        let res = Resolver::new();
        assert!(!types_equal(
            &res,
            &Type::Container(Container::List(Box::new(Type::Int))),
            &Type::Container(Container::List(Box::new(Type::String)))
        ));
    }

    #[test]
    fn types_equal_reflexive() {
        let res = Resolver::new();
        for t in [
            Type::Int,
            Type::Container(Container::List(Box::new(Type::Int))),
            Type::Fun(vec![Type::Int], Box::new(Type::Bool)),
            Type::Container(Container::Tuple(vec![Type::Int, Type::String])),
            Type::Var(3),
        ] {
            assert!(
                types_equal(&res, &t, &t),
                "types_equal not reflexive for {t:?}"
            );
        }
    }

    #[test]
    fn types_equal_alpha_equivalence_phase_a_uses_structural() {
        // Phase A intentionally uses plain structural equality. The
        // existing unifier in src/typechecker/inference.rs binds vars
        // through its substitution map *before* equality is consulted,
        // so structurally-identical-but-different-id type-vars never
        // reach types_equal in production. Full alpha-equivalence is
        // a phase-B+ concern (tracked in this module's docstring).
        //
        // This test locks in current behaviour: identical TyVar ids
        // compare equal, distinct ids do not.
        let res = Resolver::new();
        assert!(types_equal(&res, &Type::Var(0), &Type::Var(0)));
        assert!(!types_equal(&res, &Type::Var(0), &Type::Var(1)));
    }

    // ── canonical_name ─────────────────────────────────────────────

    #[test]
    fn canonical_name_primitives() {
        assert_eq!(canonical_name(&Type::Int), "Int");
        assert_eq!(canonical_name(&Type::Float), "Float");
        assert_eq!(canonical_name(&Type::Bool), "Bool");
        assert_eq!(canonical_name(&Type::String), "String");
        assert_eq!(canonical_name(&Type::Unit), "()");
    }

    #[test]
    fn canonical_name_int_is_int() {
        assert_eq!(canonical_name(&Type::Int), "Int");
    }

    #[test]
    fn canonical_name_containers() {
        assert_eq!(
            canonical_name(&Type::Container(Container::List(Box::new(Type::Int)))),
            "List"
        );
        assert_eq!(
            canonical_name(&Type::Container(Container::Map(
                Box::new(Type::Int),
                Box::new(Type::Bool)
            ))),
            "Map"
        );
        assert_eq!(
            canonical_name(&Type::Container(Container::Set(Box::new(Type::Int)))),
            "Set"
        );
        assert_eq!(
            canonical_name(&Type::Container(Container::Channel(Box::new(Type::Int)))),
            "Channel"
        );
        assert_eq!(
            canonical_name(&Type::Container(Container::Tuple(vec![
                Type::Int,
                Type::Bool
            ]))),
            "Tuple"
        );
        assert_eq!(
            canonical_name(&Type::Fun(vec![Type::Int], Box::new(Type::Bool))),
            "Fn"
        );
    }

    #[test]
    fn canonical_name_user_record_uses_name() {
        let sym = user_type("Point");
        let r = Type::Generic(sym, Vec::new());
        assert_eq!(canonical_name(&r), "Point");
    }

    #[test]
    fn canonical_name_user_generic_uses_name() {
        let sym = TypeRef::builtin("Result");
        let g = Type::Generic(sym, vec![Type::Int, Type::String]);
        // Parameters are stripped: dispatch is by head constructor.
        assert_eq!(canonical_name(&g), "Result");
    }

    #[test]
    fn canonical_name_inference_internals_are_placeholder() {
        // Var/Error use the same `_` placeholder Display uses for
        // unknown/error types. Never has its own name. None of these
        // should reach a real dispatch consumer; the placeholder is
        // for debug visibility if a phase-C wiring bug routes them
        // through.
        assert_eq!(canonical_name(&Type::Var(0)), "_");
        assert_eq!(canonical_name(&Type::Error), "_");
        assert_eq!(canonical_name(&Type::Never), "Never");
    }

    // ── Parity lock against BUILTIN_TYPES ──────────────────────────

    #[test]
    fn canonical_name_covers_every_builtin_with_a_type_variant() {
        // For every entry in BUILTIN_TYPES that maps onto a Type
        // variant, canonical_name on that variant must equal the
        // builtin's surface name.
        for b in BUILTIN_TYPES {
            let Some(t) = type_for_builtin(b.name) else {
                continue; // e.g. Handle: no Type variant
            };
            let got = canonical_name(&t);
            let expected = b.name;
            assert_eq!(
                got, expected,
                "canonical_name mismatch for builtin {} (kind={:?}): got {got:?}, expected {expected:?}",
                b.name, b.kind
            );
        }
    }

    #[test]
    fn canonical_name_primitive_parity_with_builtin_kind() {
        // Every BUILTIN_TYPES entry tagged as Primitive that maps
        // onto a Type variant produces a canonical_name equal to
        // its surface name.
        for b in BUILTIN_TYPES
            .iter()
            .filter(|b| b.kind == BuiltinKind::Primitive)
        {
            let Some(t) = type_for_builtin(b.name) else {
                continue;
            };
            let got = canonical_name(&t);
            assert_eq!(got, b.name, "primitive parity failed for {}", b.name);
        }
    }

    // ── canonical_head ─────────────────────────────────────────────

    #[test]
    fn canonical_head_round_trips_unrelated_types() {
        let res = Resolver::new();
        let types = ["Int", "List", "Map", "Set", "Tuple"]
            .map(TypeRef::builtin)
            .into_iter()
            .chain([user_type("Foo"), user_type("Bar")]);
        for ty in types {
            assert_eq!(canonical_head(&res, ty), ty, "expected round-trip for {ty}");
        }
    }

    // ── Phase D: alias registry + expansion in canonicalize ──────────

    /// `canonicalize` expands a registered non-parametric alias to its
    /// stored target. Test isolation: each unit test owns a fresh
    /// `Resolver` so cross-test contamination is impossible by
    /// construction (post-refactor).
    #[test]
    fn alias_expansion_simple() {
        let mut res = Resolver::new();
        let name = user_type("CanonTest_Bytes");
        res.register_alias(
            name,
            AliasInfo {
                params: vec![],
                param_var_ids: vec![],
                target: Type::Container(Container::List(Box::new(Type::Int))),
            },
        );
        let ty = Type::Generic(name, vec![]);
        assert_eq!(
            canonicalize(&res, &ty),
            Type::Container(Container::List(Box::new(Type::Int)))
        );
    }

    /// Parametric alias: the target's TyVar is substituted with the
    /// call-site argument before canonicalisation.
    #[test]
    fn alias_expansion_parametric() {
        let mut res = Resolver::new();
        let name = user_type("CanonTest_PairOf");
        // `type CanonTest_PairOf(a) = (a, a)` with a hand-rolled
        // TyVar id of 999.
        let var_id: TyVar = 999;
        res.register_alias(
            name,
            AliasInfo {
                params: vec![intern::intern("a")],
                param_var_ids: vec![var_id],
                target: Type::Container(Container::Tuple(vec![
                    Type::Var(var_id),
                    Type::Var(var_id),
                ])),
            },
        );
        let ty = Type::Generic(name, vec![Type::Int]);
        assert_eq!(
            canonicalize(&res, &ty),
            Type::Container(Container::Tuple(vec![Type::Int, Type::Int]))
        );
    }

    /// An expansion is counted before it is built: `type Twice(a) = (a,
    /// a)` written 15 deep (65,535 parts) expands, 16 deep (131,071) is
    /// refused with the alias named, and 60 deep (about 2^61 parts, which
    /// could never be built) is refused once, at the innermost alias past
    /// the limit.
    #[test]
    fn an_expansion_past_the_limit_is_refused_before_it_is_built() {
        let mut res = Resolver::new();
        let name = user_type("CanonTest_Twice");
        let var_id: TyVar = 999;
        res.register_alias(
            name,
            AliasInfo {
                params: vec![intern::intern("a")],
                param_var_ids: vec![var_id],
                target: Type::Container(Container::Tuple(vec![
                    Type::Var(var_id),
                    Type::Var(var_id),
                ])),
            },
        );
        let deep = |k: usize| (0..k).fold(Type::Int, |t, _| Type::Generic(name, vec![t]));
        let size = |t: Type| size_within(&t);
        assert_eq!(expand(&res, &deep(15)).map(size), Ok(65_535));
        assert_eq!(expand(&res, &deep(16)), Err(TooLarge(name)));
        assert_eq!(expand(&res, &deep(60)), Err(TooLarge(name)));
        assert_eq!(canonicalize(&res, &deep(16)), Type::Error);
        // Around a part already refused nothing is refused again.
        let around_error = (0..16).fold(Type::Error, |t, _| Type::Generic(name, vec![t]));
        assert_eq!(expand(&res, &around_error), Ok(Type::Error));
    }

    /// Chained alias: `B = A; A = List(Int)` — `B` canonicalises to
    /// `List(Int)` because the recursive walk inside `canonicalize`
    /// re-enters expansion on the substituted target.
    #[test]
    fn alias_expansion_chained() {
        let mut res = Resolver::new();
        let a = user_type("CanonTest_ChainA");
        let b = user_type("CanonTest_ChainB");
        res.register_alias(
            a,
            AliasInfo {
                params: vec![],
                param_var_ids: vec![],
                target: Type::Container(Container::List(Box::new(Type::Int))),
            },
        );
        res.register_alias(
            b,
            AliasInfo {
                params: vec![],
                param_var_ids: vec![],
                target: Type::Generic(a, vec![]),
            },
        );
        let ty = Type::Generic(b, vec![]);
        assert_eq!(
            canonicalize(&res, &ty),
            Type::Container(Container::List(Box::new(Type::Int)))
        );
    }

    /// `canonical_head` follows alias chains to the head constructor —
    /// `Bytes -> List(Int) -> List` registers and dispatches under the
    /// same key as a direct `List` impl.
    #[test]
    fn canonical_head_follows_alias_to_head() {
        let mut res = Resolver::new();
        let name = user_type("CanonTest_Bytes2");
        res.register_alias(
            name,
            AliasInfo {
                params: vec![],
                param_var_ids: vec![],
                target: Type::Container(Container::List(Box::new(Type::Int))),
            },
        );
        assert_eq!(
            canonical_head(&res, name),
            TypeRef::builtin("List"),
            "alias name should route to its target's canonical head"
        );
    }

    /// The size of a type counted by the aliases' own sizes is that of
    /// the type written out, whatever its parameters are given: one
    /// written twice, one never written, one alias given to another, a
    /// bare name of a generic alias.
    #[test]
    fn the_counted_size_is_that_of_the_type_written_out() {
        let mut res = Resolver::new();
        let [twice, drops, around, short] =
            ["Twice", "Drops", "Around", "Short"].map(|n| user_type(&format!("CanonTest_{n}")));
        let pair = |a: Type, b: Type| Type::Container(Container::Tuple(vec![a, b]));
        let list = |a: Type| Type::Container(Container::List(Box::new(a)));
        let of = |alias, args: Vec<Type>| Type::Generic(alias, args);
        let (x, y) = (Type::Var(900_001), Type::Var(900_002));
        for (alias, vars, target) in [
            (twice, vec![900_001], pair(x.clone(), x.clone())),
            (drops, vec![900_001, 900_002], list(y.clone())),
            (
                around,
                vec![900_001, 900_002],
                of(
                    twice,
                    vec![of(drops, vec![y.clone(), pair(x.clone(), y.clone())])],
                ),
            ),
            (short, vec![], of(around, vec![Type::Int])),
        ] {
            let info = AliasInfo {
                params: vars
                    .iter()
                    .map(|v| intern::intern(&format!("p{v}")))
                    .collect(),
                param_var_ids: vars,
                target,
            };
            res.register_alias(alias, info);
        }
        let mut cases = vec![of(short, vec![]), Type::Fun(vec![x.clone()], Box::new(y))];
        for arg in [
            Type::Int,
            x,
            list(of(short, vec![])),
            of(twice, vec![Type::Bool]),
        ] {
            cases.push(of(twice, vec![arg.clone()]));
            cases.push(of(drops, vec![of(twice, vec![arg.clone()]), arg.clone()]));
            cases.push(list(of(around, vec![of(twice, vec![arg.clone()]), arg])));
        }
        for ty in cases {
            let written = expand(&res, &ty).expect("no alias is past the limit");
            assert_eq!(res.size_of(&ty).parts(), size_within(&written), "{ty:?}");
            assert_eq!(expand(&res, &written), Ok(written));
        }
    }

    /// Two `Resolver` instances do not share alias state — locks the
    /// post-refactor isolation contract. Pre-refactor this would have
    /// failed because the alias registry was a process-global
    /// `RwLock<HashMap>`.
    #[test]
    fn two_resolvers_do_not_share_aliases_unit() {
        let mut a = Resolver::new();
        let b = Resolver::new();
        let name = user_type("CanonTest_IsolatedAlias");
        a.register_alias(
            name,
            AliasInfo {
                params: vec![],
                param_var_ids: vec![],
                target: Type::Container(Container::List(Box::new(Type::Int))),
            },
        );
        assert!(a.lookup_alias(name).is_some());
        assert!(b.lookup_alias(name).is_none());
    }
}
