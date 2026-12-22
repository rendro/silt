use super::*;
pub(crate) use crate::defs::ImplArgs;

// ── Type declaration info ───────────────────────────────────────────

/// Information about a declared enum type.
#[derive(Debug, Clone)]
pub(super) struct EnumInfo {
    pub(super) params: Vec<Symbol>,
    /// The actual TyVar ids assigned to each type parameter (same order as `params`).
    pub(super) param_var_ids: Vec<TyVar>,
    pub(super) variants: Vec<VariantInfo>,
}

#[derive(Debug, Clone)]
pub(super) struct VariantInfo {
    pub(super) name: Symbol,
    pub(super) field_types: Vec<Type>,
}

/// Information about a declared record type.
#[derive(Debug, Clone, Default)]
pub(super) struct RecordInfo {
    pub(super) fields: Vec<(Symbol, Type)>,
    /// The names of its type parameters, in the order of
    /// `record_param_var_ids`.
    pub(super) params: Vec<Symbol>,
}

/// Information about a declared trait.
#[derive(Debug, Clone)]
pub(super) struct TraitInfo {
    /// Type-parameter names on the trait itself (e.g.
    /// `trait TryInto(b)` yields `[b]`). Empty for parameter-less
    /// traits — the common case.
    pub(super) params: Vec<Symbol>,
    /// Fresh TyVars allocated for each trait parameter at
    /// `register_trait_decl`. Stored so impls (and where clauses with
    /// trait args) can substitute their args into the trait's method
    /// signatures via `substitute_vars`. Parallel to `params`.
    pub(super) param_var_ids: Vec<TyVar>,
    /// Bounds declared directly on trait params, e.g.
    /// `trait HashTable(k) where k: Hash`, `where k: Conv(Int)`. Each
    /// `(param_name, trait_name, trait_args)` entry is checked against
    /// the type the impl supplies for that param; the trait arguments are
    /// written with the trait's parameters (`param_var_ids`).
    pub(super) param_where_clauses: Vec<(Symbol, TraitKey, Vec<Type>)>,
    /// Supertrait names (e.g. `trait Ordered: Equal` yields `[Equal]`).
    /// Implementing this trait on a type requires every supertrait to also
    /// be implemented for the same type (validated in
    /// `validate_trait_impls`). `expand_with_supertraits` walks this list
    /// transitively, so a `where` bound gives its supertraits' bounds
    /// too.
    pub(super) supertraits: Vec<TraitKey>,
    /// Parallel to `supertraits`: the arguments written for each
    /// supertrait, resolved by `resolve_type_expr` where the trait is
    /// declared, with the trait's parameters `param_var_ids` (a name that
    /// is neither a type nor a parameter is no type: `Type::Error`). For
    /// `trait Sub(a): Super(List(a))` the entry for `Super` is
    /// `[List(a)]`. Empty when the supertrait is referenced without args.
    /// `supertrait_args_at` gives them at a use's arguments.
    pub(super) supertrait_args: Vec<Vec<Type>>,
    /// The methods, each with its type: a complete signature, in which
    /// `Self` is `self_var` and the trait's parameters are
    /// `param_var_ids`. An impl's method has this type, with the impl's
    /// type for `Self` and its trait arguments for the parameters.
    pub(super) methods: Vec<(Symbol, Type)>,
    /// The methods that take a receiver: those whose first parameter is
    /// written `self`. An impl writes `self` where its trait does, and
    /// only there.
    pub(super) receivers: std::collections::HashSet<Symbol>,
    /// The bounds each method's own `where` clauses put on its type
    /// variables, with the bound's trait arguments. They are part of the
    /// method's signature: in force in its default body and in every
    /// impl's body, and owed by every call.
    pub(super) method_bounds: HashMap<Symbol, Vec<Pred>>,
    /// The variable `Self` is in the methods' types.
    pub(super) self_var: TyVar,
    /// Whether the trait is a trait of type constructors: its methods
    /// write `Self` with a type argument (`xs: Self(a)`), or a
    /// supertrait is one. `Self` then stands for a constructor
    /// (`Option(_)`), and its methods' types apply `self_var`.
    pub(super) constructor: bool,
    /// The name of each variable the trait's declaration writes: `Self`,
    /// the parameters, and the type variables of the methods'
    /// annotations. Where a body is checked against a method's type (a
    /// default method's, an impl's), the variables are rigid, by these
    /// names.
    pub(super) var_names: Vec<(TyVar, Symbol)>,
    /// Default method bodies declared inside the trait. Maps method name
    /// to the FnDecl as written. Impls that omit a method whose name
    /// appears here are not "missing method" errors: the method is
    /// registered for the impl's type with the trait's signature, and
    /// the impl's method is the trait's body, which is checked once
    /// with the trait and compiled once.
    pub(super) default_method_bodies: HashMap<Symbol, FnDecl>,
    /// The module that declares the trait without `pub`, and its name:
    /// the trait's methods can be called only in that module. `None` for
    /// a `pub` trait.
    pub(super) private_to: Option<(crate::defs::ModuleId, Symbol)>,
    /// What the default methods' bodies ask of their annotation
    /// variables (`var_names`) for the builtins they give them to, once
    /// the trait's module is checked: an impl in another module that
    /// takes a default asks it of the types a call gives.
    /// (By each variable and the default method's name.)
    pub(super) builtin_needs: HashMap<(TyVar, Symbol), Vec<BuiltinCheck>>,
    /// The trait methods those bodies call on a value whose type is one
    /// of their annotation variables (`Pred::Via`), as the trait's module
    /// decided them.
    pub(super) via_needs: HashMap<(TyVar, Symbol), Vec<super::builtin_needs::ViaNeed>>,
}

impl TraitInfo {
    /// The arguments of the supertrait `i` where the trait's own are
    /// `args`: each parameter of the trait replaced by its argument (one
    /// that `args` has none for is no type).
    pub(super) fn supertrait_args_at(&self, i: usize, args: &[Type]) -> Vec<Type> {
        let Some(written) = self.supertrait_args.get(i) else {
            return Vec::new();
        };
        let mapping: HashMap<TyVar, Type> = (self.param_var_ids.iter().enumerate())
            .map(|(k, var)| (*var, args.get(k).cloned().unwrap_or(Type::Error)))
            .collect();
        (written.iter())
            .map(|ty| crate::types::substitute_vars(ty, &mapping))
            .collect()
    }
}

/// A method a type has: an impl's (a row of [`ImplMethods`]), or a
/// structural trait's (`structural`), which is no row: every declared
/// type has those four names, and whether it has the trait is the
/// structural judgement's to say (`TypeChecker::method_entry`).
#[derive(Debug, Clone)]
pub(crate) struct MethodEntry {
    pub(super) method_type: Type,
    pub(super) structural: bool,
    /// The trait whose impl provides the method. `None` for a
    /// structural trait's method (`structural`), which is no impl's.
    pub(super) trait_name: Option<TraitKey>,
    /// What every use of the method owes, on the variables of
    /// `method_type`: the `where` clauses of the impl's header
    /// (`trait Greet for Box(a) where a: Greet`) and the bounds the
    /// trait declares for the method. None for a structural trait's.
    pub(super) preds: Vec<Pred>,
}

/// A table of the session (a map or a set, `M`, with keys `K`) that
/// notes each row when it is entered: `take_added` gives the keys
/// entered since it was last asked that are still in the table. Read
/// like the map or set it holds; `insert` and `entry` are its own.
///
/// A row belongs to the module whose check entered it, and
/// [`Tables::forget`] removes exactly those: no check writes over a row
/// of another module (`overwritten` counts the attempts, which are a
/// fault of the checker; the earlier row is kept).
#[derive(Clone)]
pub(super) struct Table<M, K> {
    rows: M,
    added: Vec<K>,
    /// The keys of `added`, to ask whether a row is the check's own.
    own: std::collections::HashSet<K>,
    overwritten: usize,
}

impl<M: Default, K> Default for Table<M, K> {
    fn default() -> Self {
        Table {
            rows: M::default(),
            added: Vec::new(),
            own: std::collections::HashSet::new(),
            overwritten: 0,
        }
    }
}

impl<M, K> std::ops::Deref for Table<M, K> {
    type Target = M;
    fn deref(&self) -> &M {
        &self.rows
    }
}

/// (For `get_mut`, `remove` and `retain`: what enters a row goes
/// through `insert` or `entry` below, which a call finds first.)
impl<M, K> std::ops::DerefMut for Table<M, K> {
    fn deref_mut(&mut self) -> &mut M {
        &mut self.rows
    }
}

impl<'a, M, K> IntoIterator for &'a Table<M, K>
where
    &'a M: IntoIterator,
{
    type Item = <&'a M as IntoIterator>::Item;
    type IntoIter = <&'a M as IntoIterator>::IntoIter;
    fn into_iter(self) -> Self::IntoIter {
        (&self.rows).into_iter()
    }
}

impl<K: Copy + Eq + std::hash::Hash, V> Table<HashMap<K, V>, K> {
    /// Enter the row, or write the check's own row again. A row of
    /// another module's check stays as it is.
    pub(super) fn insert(&mut self, key: K, value: V) -> Option<V> {
        if self.rows.contains_key(&key) && !self.own.contains(&key) {
            self.overwritten += 1;
            return Some(value);
        }
        let before = self.rows.insert(key, value);
        if before.is_none() {
            self.added.push(key);
            self.own.insert(key);
        }
        before
    }

    pub(super) fn entry(&mut self, key: K) -> std::collections::hash_map::Entry<'_, K, V> {
        if !self.rows.contains_key(&key) {
            self.added.push(key);
            self.own.insert(key);
        }
        self.rows.entry(key)
    }

    fn take_added(&mut self) -> Vec<K> {
        let mut added = std::mem::take(&mut self.added);
        self.own.clear();
        added.retain(|key| self.rows.contains_key(key));
        added
    }

    /// Whether the check under way entered the row of `key`.
    pub(super) fn is_own(&self, key: &K) -> bool {
        self.own.contains(key)
    }

    /// The keys of the rows the check under way entered, in no order:
    /// as many as it entered, however many rows the session has (a walk
    /// of every row for its own made a chain of n modules with a trait
    /// each take time n squared).
    pub(super) fn own_keys(&self) -> impl Iterator<Item = &K> + '_ {
        (self.own.iter()).filter(|key| self.rows.contains_key(key))
    }

    /// How often the check under way tried to write over a row that is
    /// not its own, since this was last asked.
    fn take_overwritten(&mut self) -> usize {
        std::mem::take(&mut self.overwritten)
    }
}

impl<K: Copy + Eq + std::hash::Hash> Table<std::collections::HashSet<K>, K> {
    pub(super) fn insert(&mut self, key: K) -> bool {
        let new = self.rows.insert(key);
        if new {
            self.added.push(key);
            self.own.insert(key);
        }
        new
    }

    /// The keys entered so far by the check under way, in the order
    /// they were entered.
    pub(super) fn added(&self) -> impl Iterator<Item = K> + '_ {
        self.added
            .iter()
            .copied()
            .filter(|key| self.rows.contains(key))
    }

    fn take_added(&mut self) -> Vec<K> {
        let mut added = std::mem::take(&mut self.added);
        self.own.clear();
        added.retain(|key| self.rows.contains(key));
        added
    }
}

/// The key of an impl: its trait, the head of the type it is for, and
/// its trait arguments (`crate::defs::ImplArgs`).
pub(super) type ImplKey = (TraitKey, TypeRef, ImplArgs);

/// The key of an impl's method: the type the impl is for, the method's
/// name, the impl's trait and its trait arguments.
pub(super) type ImplMethodKey = (TypeRef, Symbol, TraitKey, ImplArgs);

/// The methods of the session's impls: one row for each method of each
/// impl, by its type, its name and its trait, entered by the module that
/// writes the impl. The impls of two traits that each have a method `m`
/// for one type are two rows; what `T.m(..)` means in a module is decided
/// from the rows each time (`TypeChecker::method_entry`), never written
/// back. `providers` is an index of the rows, kept with them.
#[derive(Clone, Default)]
pub(super) struct ImplMethods {
    rows: Table<HashMap<ImplMethodKey, MethodEntry>, ImplMethodKey>,
    /// For a type and a method name, the traits whose impls have rows.
    by_name: HashMap<(TypeRef, Symbol), Vec<TraitKey>>,
    /// For a type, a method name and a trait, the trait arguments of the
    /// impls that have rows.
    args_of: HashMap<(TypeRef, Symbol, TraitKey), Vec<ImplArgs>>,
    /// For a trait, the keys of its impls' rows.
    of_trait: HashMap<TraitKey, Vec<ImplMethodKey>>,
}

impl ImplMethods {
    /// Enter the method `method` of the impl of `tr` for `ty` at the
    /// trait arguments `args`.
    pub(super) fn insert(
        &mut self,
        ty: TypeRef,
        method: Symbol,
        tr: TraitKey,
        args: ImplArgs,
        entry: MethodEntry,
    ) {
        if self.rows.insert((ty, method, tr, args), entry).is_none() {
            let traits = self.by_name.entry((ty, method)).or_default();
            if !traits.contains(&tr) {
                traits.push(tr);
            }
            self.args_of.entry((ty, method, tr)).or_default().push(args);
            self.of_trait
                .entry(tr)
                .or_default()
                .push((ty, method, tr, args));
        }
    }

    /// The keys of the rows of the impls of `tr`.
    pub(super) fn of_trait(&self, tr: TraitKey) -> &[ImplMethodKey] {
        self.of_trait.get(&tr).map_or(&[], Vec::as_slice)
    }

    /// The method `method` of the impl of `tr` for `ty` at the trait
    /// arguments `args`.
    pub(super) fn get_at(
        &self,
        ty: TypeRef,
        method: Symbol,
        tr: TraitKey,
        args: ImplArgs,
    ) -> Option<&MethodEntry> {
        self.rows.get(&(ty, method, tr, args))
    }

    /// The method `method` of the impl of `tr` for `ty`, when the trait
    /// has one impl for the type: what a trait of no parameters has (of a
    /// trait with parameters, which impl a use reaches its trait arguments
    /// say).
    pub(super) fn get(&self, ty: TypeRef, method: Symbol, tr: TraitKey) -> Option<&MethodEntry> {
        match self.args_of.get(&(ty, method, tr)).map(Vec::as_slice) {
            Some([args]) => self.rows.get(&(ty, method, tr, *args)),
            _ => None,
        }
    }

    /// The trait arguments of the impls of `tr` for `ty` that have a
    /// method `method`.
    pub(super) fn args_of(&self, ty: TypeRef, method: Symbol, tr: TraitKey) -> &[ImplArgs] {
        self.args_of
            .get(&(ty, method, tr))
            .map_or(&[], |args| args.as_slice())
    }

    /// The traits whose impls give the type `ty` a method `method`.
    pub(super) fn providers(&self, ty: TypeRef, method: Symbol) -> &[TraitKey] {
        self.by_name
            .get(&(ty, method))
            .map_or(&[], |traits| traits.as_slice())
    }

    /// Every row's key (for the editor's and the REPL tests' walks of
    /// every row; a check asks for its own, `own_keys`, or a trait's).
    #[cfg(any(feature = "lsp", all(test, feature = "repl")))]
    pub(super) fn keys(&self) -> impl Iterator<Item = &ImplMethodKey> {
        self.rows.keys()
    }

    /// The keys of the rows the check under way entered.
    pub(super) fn own_keys(&self) -> Vec<ImplMethodKey> {
        self.rows.own.iter().copied().collect()
    }

    /// The row of `key`, which the check under way entered, to change.
    pub(super) fn own_mut(&mut self, key: &ImplMethodKey) -> Option<&mut MethodEntry> {
        if !self.rows.own.contains(key) {
            return None;
        }
        self.rows.rows.get_mut(key)
    }

    fn remove(&mut self, key: &ImplMethodKey) {
        if self.rows.remove(key).is_none() {
            return;
        }
        if let Some(keys) = self.of_trait.get_mut(&key.2) {
            keys.retain(|k| k != key);
            if keys.is_empty() {
                self.of_trait.remove(&key.2);
            }
        }
        let of = (key.0, key.1, key.2);
        if let Some(args) = self.args_of.get_mut(&of) {
            args.retain(|args| *args != key.3);
            if !args.is_empty() {
                return;
            }
            self.args_of.remove(&of);
        }
        let name = (key.0, key.1);
        if let Some(traits) = self.by_name.get_mut(&name) {
            traits.retain(|tr| *tr != key.2);
            if traits.is_empty() {
                self.by_name.remove(&name);
            }
        }
    }
}

/// What the checks of one session share: the type variables, the
/// types, traits and impls every module declares (the builtins' first),
/// and the scheme of every definition a module offers, once the module
/// is checked. A module's own top-level values are in its check's
/// environment while it is checked.
#[derive(Clone, Default)]
pub(crate) struct Tables {
    pub(super) vars: TyVarSupply,
    /// Declared enum types.
    pub(super) enums: Table<HashMap<TypeRef, EnumInfo>, TypeRef>,
    /// Declared record types.
    pub(super) records: Table<HashMap<TypeRef, RecordInfo>, TypeRef>,
    /// Declared traits.
    pub(super) traits: Table<HashMap<TraitKey, TraitInfo>, TraitKey>,
    /// The methods of the traits refused at their declaration, by the
    /// trait's name (`(Int, go)` of a refused `trait Int { fn go .. }`):
    /// a call through the name in a module that declares or imports the
    /// refused trait is not reported again (`TypeChecker::refused_traits`).
    pub(super) refused_trait_methods: std::collections::HashSet<(Symbol, Symbol)>,
    /// The traits refused at their declaration, by key: they are declared
    /// (their bodies and impls are checked) but take no name, so no help
    /// in any module offers one (`TypeChecker::sees_trait`).
    pub(super) refused_trait_keys: std::collections::HashSet<TraitKey>,
    /// The methods of every impl, by type, name and trait.
    pub(super) impl_methods: ImplMethods,
    /// Tracks which (trait_name, type) pairs have been implemented.
    pub(super) trait_impl_set:
        Table<std::collections::HashSet<(TraitKey, TypeRef)>, (TraitKey, TypeRef)>,
    /// The impls the session's modules write, by their keys: the rows of
    /// `trait_impl_spans`, `impl_preds`, `impl_trait_args`,
    /// `impl_self_types` and `impl_var_names`.
    pub(super) impl_keys: Table<std::collections::HashSet<ImplKey>, ImplKey>,
    /// For a trait and the head of a type, the trait arguments of the
    /// impls written (`impl_keys`).
    pub(super) impl_args: HashMap<(TraitKey, TypeRef), Vec<ImplArgs>>,
    /// For a trait and the head of a type, the stamps of the last change
    /// of its impls (`impl_args`): what an index of them is built at.
    pub(super) impl_stamps: HashMap<(TraitKey, TypeRef), ImplStamp>,
    /// The span of each impl's `trait T for U { ... }` declaration, so
    /// the missing-method diagnostic in `validate_trait_impls` can point
    /// at the impl block's real source location.
    pub(super) trait_impl_spans: HashMap<ImplKey, Span>,
    /// What each impl's header asks of its type variables
    /// (`trait Greet for Box(a) where a: Greet`), on the variables of the
    /// impl's self type (`impl_self_types`): a use that the impl answers
    /// owes them at the subject's parts (`verify_trait_obligation`).
    pub(super) impl_preds: HashMap<ImplKey, Vec<Pred>>,
    /// Of a decoded type with impls for some instantiations only, at
    /// variables parameters holding a type give (`json.parse(s, Box(t))`):
    /// by the variable a `Pred::Given` gives the tuple of those variables,
    /// the type, the variables and the decoder's check. Each use judges
    /// the type it gives whole, in whichever module or REPL entry
    /// (`owe_held_decode`).
    pub(super) held_needs: HashMap<TyVar, (Type, Vec<TyVar>, crate::types::BuiltinCheck)>,
    /// Of each top-level function whose `json.Decode` or `json.Encode`
    /// bound (`true`: encode) on a variable of its scheme is handed on to
    /// other modules' definitions on every route: those modules, any of
    /// which decodes or encodes its own opaque types in the type a use
    /// in another module (or a later REPL input) gives it.
    pub(super) def_owners:
        HashMap<crate::defs::DefId, HashMap<(TyVar, bool), Vec<crate::defs::ModuleId>>>,
    /// Of each function of a module (or a REPL input) whose `json.Encode`
    /// bound on a variable of its scheme hands the type to an encoder:
    /// the encoder and the functions on the way (`Asked::Through`), which
    /// the note of a refusal in another module names.
    pub(super) def_encoders: HashMap<crate::defs::DefId, HashMap<TyVar, crate::types::Asked>>,
    /// The `type` parameters of each function of the program, by their
    /// places: what a message about a value given for one calls it.
    pub(super) fn_type_params: HashMap<crate::defs::DefId, Vec<(usize, Symbol)>>,
    /// Maps `(trait_name, target_head)` → the resolved trait args supplied
    /// at impl site. For `trait TryInto(Float) for String { ... }` this
    /// stores `(TryInto, String) -> [Float]`. `verify_trait_obligation`
    /// consults this when the where-clause bound also carries trait args
    /// (e.g. `where a: TryInto(Int)`) so that a concrete mismatch (Int vs
    /// Float) is rejected — closing the soundness hole where parameterized-
    /// trait where-clause verification previously ignored trait args.
    /// Absent for parameter-less traits.
    pub(super) impl_trait_args: HashMap<ImplKey, Vec<Type>>,
    /// The name an annotation gives each type constructor variable (`m`
    /// of `m(Int)`), which every use of its scheme writes it by.
    pub(super) constructor_names: HashMap<TyVar, Symbol>,
    /// Maps `(trait_name, target_head)` → the impl's full (canonicalized)
    /// self type as constructed by `register_trait_impl`. Coherence
    /// guarantees at most one user impl per key. Consulted by
    /// `verify_trait_obligation` AFTER the head-membership check so that
    /// an alias-expanded impl with concrete self-type args (e.g.
    /// `type Bytes2 = List(Int)`; `trait Total for Bytes2` stores
    /// `List(Int)`) rejects obligations on a mismatched instantiation
    /// like `List(String)`. Without this, where-bound verification was
    /// head-keyed only: `(Total, "List")` in `trait_impl_set` satisfied
    /// ANY `List(T)`, and the Int-assuming method body ran on String
    /// elements at runtime. Generic impls (`for List(a)`) store `Var`
    /// args, which the positional comparison treats as wildcards, so
    /// they keep matching every instantiation. Absent for impls that
    /// never pass through `register_trait_impl` (the stamps of the
    /// structural traits) — the check silently skips those.
    pub(super) impl_self_types: HashMap<ImplKey, Type>,
    /// The names each impl's header gives its type variables (`a` of
    /// `trait Conv(List(a)) for W`): a message about a bound of the
    /// header, in a later module or REPL entry, writes them so.
    pub(super) impl_var_names: HashMap<ImplKey, Vec<(TyVar, Symbol)>>,
    /// Maps record type names to their type parameter TyVar ids.
    pub(super) record_param_var_ids: HashMap<TypeRef, Vec<TyVar>>,
    /// Phase D: declared type aliases. Tracks every alias the
    /// typechecker has seen this run so `resolve_type_expr`
    /// knows whether an uppercase identifier should fall through to
    /// the builtins / record-or-enum lookup or be treated as an
    /// alias. The actual alias body lives on
    /// [`crate::types::canonical::Resolver`] (the session-scoped
    /// alias store the canonicaliser reads); this
    /// set is just a fast-path so the typechecker doesn't have to go
    /// through the resolver on every type-expr resolution.
    pub(super) type_aliases: Table<std::collections::HashSet<TypeRef>, TypeRef>,
    /// Phase D: parameter arity of each declared alias, for arity-
    /// error diagnostics at use sites. Parallel to `type_aliases`
    /// (the alias is in `type_aliases` iff it is a key here).
    pub(super) type_alias_arity: HashMap<TypeRef, usize>,
    /// The session's canonical alias registry. Populated as the
    /// typechecker processes user `type ... = ...` decls; consumed by
    /// `canonicalize` and `canonical_head` at every read site, and by
    /// the compiler when it keys impl methods.
    pub(super) resolver: crate::types::canonical::Resolver,
    /// The scheme of each definition of a checked module: a function, a
    /// `let`, a variant's constructor, a type written as a value. (A
    /// builtin's is the builtin scope's.)
    pub(super) schemes: Table<HashMap<crate::defs::DefId, Scheme>, crate::defs::DefId>,
    /// The signature of each function of a checked module, as an editor
    /// and `:doc` write it (`TypeChecker::written_signature`). (Its
    /// scheme is a row of `schemes`, which forgets it with the module.)
    pub(super) signatures: HashMap<crate::defs::DefId, super::Signature>,
    /// The `Number` bounds of a top-level function or `let` that pass no
    /// dictionary, by the variable its scheme writes (`raw_var`): its
    /// body only does arithmetic at that variable, which the VM does by
    /// the values, and calls nothing that reads the dictionary. Every
    /// use leaves them out (`write_evidence`).
    pub(super) silent_numbers: HashMap<crate::defs::DefId, Vec<TyVar>>,
    /// The parameters of a function (or of the closure a top-level
    /// `let` holds) whose function type returns `()` because the body
    /// calls them as a statement: the parameter's index and the
    /// statement. A module that calls the function of another names the
    /// statement too.
    pub(super) statement_units: HashMap<crate::defs::DefId, Vec<(usize, Span)>>,
    /// What the check of each REPL cell left waiting for the type of a
    /// `let` that a later cell may decide (see [`Waiting`]).
    pub(super) waiting: std::collections::BTreeMap<crate::defs::ModuleId, Waiting>,
    /// The declarations of REPL cells that failed when they ran and were
    /// forgotten: code of theirs may be held still (`still_runs`).
    pub(super) failed: Vec<CellDecl>,
    /// Each function of a REPL cell that a later cell defined again in
    /// its place, with the one that did.
    pub(crate) replaced: HashMap<crate::defs::DefId, crate::defs::DefId>,
    /// Where the code of the REPL cells is written that a value or a task
    /// holds (`crate::vm::held`), as the next cell is added.
    pub(crate) held: Vec<Span>,
    /// What the committed cells bind to each name then.
    pub(crate) named: HashMap<Symbol, crate::defs::DefId>,
    /// What each module's check added to the tables, so that it can be
    /// forgotten when the module is checked again.
    pub(super) rows: HashMap<crate::defs::ModuleId, Rows>,
    /// The name of each module checked, to tell two types of one name
    /// apart in a message (`a.Pt`, `b.Pt`).
    pub(super) module_names: HashMap<crate::defs::ModuleId, Symbol>,
    /// The package of each module checked.
    pub(super) module_packages: HashMap<crate::defs::ModuleId, crate::package_graph::PackageId>,
    /// The name of each package a checked module is of, from its
    /// `silt.toml`: a type of a module no import reaches is described by
    /// it (`InErr of package inner`).
    pub(super) package_names: HashMap<crate::package_graph::PackageId, Symbol>,
}

/// The checks a REPL cell made on a type still unknown when its check
/// ended: the type of a `let` of the session that is not generalised
/// (`let ch = channel.new(4)`). The cell that decides the type is held
/// to them.
#[derive(Clone, Default)]
pub(super) struct Waiting {
    /// The cell's functions and `let`s. A check in the body of one
    /// waits for as long as something can still run that body.
    pub(super) decls: Vec<CellDecl>,
    pub(super) wanted: Vec<super::solve::Wanted>,
}

/// A function, a `let`, an impl or a trait of a REPL cell.
#[derive(Clone)]
pub(super) struct CellDecl {
    /// Where it is, from its first token to the end of its body.
    pub(super) span: Span,
    /// The name of a function or a `let` (the first).
    pub(super) name: Option<Symbol>,
    /// Whether it is an impl or a trait: its code can run for as long as
    /// the session does.
    pub(super) stays: bool,
    /// What it defines.
    pub(super) defs: Vec<crate::defs::DefId>,
    /// The definitions its code refers to.
    pub(super) refers: Vec<crate::defs::DefId>,
    /// Whether its code may hand on something that asks a trait of a type
    /// and is no code of the session: a builtin or a trait's method used
    /// as a value, a stream's stage.
    pub(super) hands_on: bool,
}

/// What one module's check added to the session's [`Tables`].
#[derive(Clone, Default)]
pub(crate) struct Rows {
    /// The earlier modules' variables the check bound.
    trail: Vec<TyVar>,
    types: Vec<TypeRef>,
    traits: Vec<TraitKey>,
    impl_methods: Vec<ImplMethodKey>,
    impls: Vec<(TraitKey, TypeRef)>,
    impl_keys: Vec<ImplKey>,
    schemes: Vec<crate::defs::DefId>,
}

impl Tables {
    /// The tables a session starts from: the builtins'.
    pub(crate) fn for_session() -> Tables {
        builtin_env().tables.clone()
    }

    /// The records of the tables: each record type with its fields.
    #[cfg(feature = "lsp")]
    pub(crate) fn record_fields(&self) -> HashMap<TypeRef, Vec<(Symbol, Type)>> {
        self.records
            .iter()
            .map(|(ty, info)| (*ty, info.fields.clone()))
            .collect()
    }

    /// The methods called on the type `ty` (`Int.empty()`): each method
    /// that takes no value of its trait's type, of each impl `ty` has
    /// rows of, by trait and name.
    #[cfg(feature = "lsp")]
    pub(crate) fn makers_of(&self, ty: crate::defs::TypeId) -> Vec<(crate::defs::TraitId, Symbol)> {
        let mut found: Vec<(crate::defs::TraitId, Symbol)> = Vec::new();
        for (of, name, tr, _) in self.impl_methods.keys() {
            let Some(info) = (of.id == ty).then(|| self.traits.get(tr)).flatten() else {
                continue;
            };
            let takes_self = (info.methods.iter()).any(|(n, method)| {
                n == name
                    && matches!(method, Type::Fun(params, _)
                        if params.iter().any(|p| matches!(p, Type::Var(v) if *v == info.self_var)))
            });
            if !takes_self && !found.contains(&(tr.id, *name)) {
                found.push((tr.id, *name));
            }
        }
        found
    }

    /// The impls the session's modules write: each one's trait, the
    /// type it is for, and the span of its `trait T for U { ... }`.
    #[cfg(any(feature = "lsp", feature = "repl"))]
    pub(crate) fn written_impls(
        &self,
    ) -> impl Iterator<Item = (crate::defs::TraitId, crate::defs::TypeId, Span)> + '_ {
        (self.trait_impl_spans.iter())
            .filter(|(_, span)| span.is_in_source())
            .map(|((tr, of, _), span)| (tr.id, of.id, *span))
    }

    /// The fields of the record type `ty`, with their types, in
    /// declaration order; none for a type that is no record.
    pub(crate) fn record_fields_of(&self, ty: TypeRef) -> &[(Symbol, Type)] {
        self.records.get(&ty).map_or(&[], |info| &info.fields)
    }

    /// The record or enum type `ty` as its declaration gives it: its type
    /// parameters, and the types of its fields (one list for a record,
    /// one per variant of an enum, in declaration order). `None` for a
    /// type that is neither.
    pub(crate) fn declared_parts(&self, ty: TypeRef) -> Option<(Vec<TyVar>, Vec<Vec<Type>>)> {
        if let Some(info) = self.enums.get(&ty) {
            let parts = (info.variants.iter())
                .map(|v| v.field_types.clone())
                .collect();
            return Some((info.param_var_ids.clone(), parts));
        }
        let info = self.records.get(&ty)?;
        let params = (self.record_param_var_ids.get(&ty).cloned()).unwrap_or_default();
        let fields = info.fields.iter().map(|(_, ty)| ty.clone()).collect();
        Some((params, vec![fields]))
    }

    /// The variants of the enum type `ty`, each with the types of its
    /// fields, in declaration order; none for a type that is no enum.
    pub(crate) fn variant_fields_of(&self, ty: TypeRef) -> Vec<(Symbol, &[Type])> {
        self.enums.get(&ty).map_or_else(Vec::new, |info| {
            (info.variants.iter())
                .map(|v| (v.name, v.field_types.as_slice()))
                .collect()
        })
    }

    /// The fields of the record type `ty`, each with its type at the
    /// record's type arguments `args` (`item` of `Box(Int)`: `Int`);
    /// `None` if `ty` is no record.
    #[cfg(feature = "lsp")]
    pub(crate) fn record_fields_at(
        &self,
        ty: TypeRef,
        args: &[Type],
    ) -> Option<Vec<(Symbol, Type)>> {
        let info = self.records.get(&ty)?;
        let params = (self.record_param_var_ids.get(&ty)).map_or(&[][..], |ids| &ids[..]);
        let at: HashMap<TyVar, Type> = (params.iter().copied()).zip(args.iter().cloned()).collect();
        Some(
            (info.fields.iter())
                .map(|(name, t)| (*name, substitute_vars(t, &at)))
                .collect(),
        )
    }

    /// The types of the fields of the variant `variant` of the enum type
    /// `ty` at the enum's type arguments `args` (`Some` of `Option(Int)`:
    /// `[Int]`); `None` if `ty` has no such variant.
    #[cfg(feature = "lsp")]
    pub(crate) fn variant_fields_at(
        &self,
        ty: TypeRef,
        args: &[Type],
        variant: Symbol,
    ) -> Option<Vec<Type>> {
        let info = self.enums.get(&ty)?;
        let fields = &info
            .variants
            .iter()
            .find(|v| v.name == variant)?
            .field_types;
        let at: HashMap<TyVar, Type> = (info.param_var_ids.iter().copied())
            .zip(args.iter().cloned())
            .collect();
        Some(fields.iter().map(|t| substitute_vars(t, &at)).collect())
    }

    /// The scheme of the definition `id`: a builtin's as the builtin
    /// scope binds it, a module's as its check left it.
    #[cfg(any(feature = "lsp", feature = "repl"))]
    pub(crate) fn scheme_of(&self, id: crate::defs::DefId) -> Option<Scheme> {
        match names::builtin_def(id) {
            Some(def) => builtin_scheme(&def),
            None => self.schemes.get(&id).cloned(),
        }
    }

    /// The signature of the function `id` (`fn ident(x: a) -> a`), as the
    /// check of its module wrote it.
    #[cfg(any(feature = "lsp", feature = "repl"))]
    pub(crate) fn signature_of(&self, id: crate::defs::DefId) -> Option<&super::Signature> {
        self.signatures.get(&id)
    }

    /// Whether a value of the type `ty` can hold a function: a function
    /// type in it, a type variable under a `Channel` (a stream is one),
    /// or a field or variant of a declared type that can. A type
    /// variable anywhere else holds nothing: the value was made whole
    /// when its entry ran, and has no element of it (an empty list, the
    /// `Err` side of an `Ok`, a `None`), where a channel can still be
    /// sent a function. An opaque builtin type cannot; a type of no
    /// table that is not one can.
    #[cfg(feature = "repl")]
    pub(crate) fn can_hold_fn(&self, ty: &Type) -> bool {
        self.holds_fn(ty, Vars::Open, &mut Judged::default())
    }

    /// See `can_hold_fn`; whether a type variable counts is `vars`.
    #[cfg(feature = "repl")]
    fn holds_fn(&self, ty: &Type, vars: Vars, seen: &mut Judged) -> bool {
        match ty {
            Type::Int | Type::Float | Type::Bool | Type::String | Type::Unit | Type::Never => false,
            Type::Var(_) | Type::Rigid(_) => vars == Vars::Count,
            Type::Container(c) => match c {
                Container::Channel(t) => {
                    let vars = match vars {
                        Vars::Open => Vars::Count,
                        other => other,
                    };
                    self.holds_fn(t, vars, seen)
                }
                Container::List(t) | Container::Set(t) => self.holds_fn(t, vars, seen),
                Container::Map(k, v) => {
                    self.holds_fn(k, vars, seen) || self.holds_fn(v, vars, seen)
                }
                Container::Tuple(ts) => ts.iter().any(|t| self.holds_fn(t, vars, seen)),
            },
            Type::Generic(r, args) => {
                if args.iter().any(|t| self.holds_fn(t, vars, seen)) {
                    return true;
                }
                // (An opaque builtin type, `Bytes`, `Regex`, `Url`, a TCP or
                // postgres handle, keeps data, no function.)
                let Some((params, parts)) = self.declared_parts(*r) else {
                    return (crate::types::builtin_type_name(*r))
                        .and_then(|name| crate::builtins::registry::registry().opaque_arity(name))
                        .is_none();
                };
                // No argument holds a function: what is left of one that
                // counts is whether it leaves a variable open, which a field
                // can put under a `Channel`. So the fields are judged with
                // each argument an open variable (its parameter) or a type
                // that holds nothing (`()`), and each type is judged once
                // for each choice of open arguments: a type that several
                // fields reach, `T19 { a: Option(T20), b: Option(T20) }`,
                // also with arguments that grow on the way (`U12(List(a))`,
                // `U12((a, a))`), is not walked again for each.
                let open: Vec<bool> = match (vars, params.len() == args.len()) {
                    (Vars::Params, _) | (_, false) => Vec::new(),
                    _ => args.iter().map(leaves_open).collect(),
                };
                if let Some(&(.., holds)) = (seen.judged.get(r).into_iter().flatten())
                    .find(|(judged, at, _)| *at == vars && *judged == open)
                {
                    return holds;
                }
                // (One on the way to itself holds what the rest of it
                // holds: `type Tree { kids: List(Tree) }`. One reached
                // again with other open arguments, `T(_, ())` inside
                // `T((), _)` of `type T(a, b) { V(T(b, a)), C(Channel(a))
                // }`, holds no more than it does with every argument open:
                // it is judged so, which keeps a type on the way twice at
                // most for each choice of `vars`, not once for each choice
                // of open arguments.)
                let on_way = seen.path.entry(*r).or_default();
                if on_way.contains(&(open.clone(), vars)) {
                    return false;
                }
                if on_way.iter().any(|(_, at)| *at == vars) && open.iter().any(|open| !open) {
                    let all = params.iter().map(|param| Type::Var(*param)).collect();
                    return self.holds_fn(&Type::Generic(*r, all), vars, seen);
                }
                on_way.push((open.clone(), vars));
                // The fields with the arguments for the parameters: a
                // variable an argument leaves open counts where a field
                // puts it under a `Channel` (`Box(_)` of `type Box(a) { ch:
                // Channel(a) }`). (Of a parameter with no argument, as
                // a parameter.)
                let mut fields = parts.into_iter().flatten();
                let holds = match params.len() == args.len() && vars != Vars::Params {
                    true => {
                        let mapping: HashMap<TyVar, Type> = (params.iter().zip(&open))
                            .map(|(param, open)| match open {
                                true => (*param, Type::Var(*param)),
                                false => (*param, Type::Unit),
                            })
                            .collect();
                        fields.any(|t| self.holds_fn(&substitute_vars(&t, &mapping), vars, seen))
                    }
                    false => fields.any(|t| self.holds_fn(&t, Vars::Params, seen)),
                };
                if let Some(on_way) = seen.path.get_mut(r) {
                    on_way.pop();
                }
                (seen.judged.entry(*r).or_default()).push((open, vars, holds));
                holds
            }
            _ => true,
        }
    }

    /// Whether a value of the type `ty` has the method of the structural
    /// trait `tr` as a name: a builtin type when it is stamped with the
    /// trait, a type a program declares always (whether it has the
    /// trait is the structural judgement's to say).
    pub(super) fn has_structural_name(&self, tr: TraitKey, ty: TypeRef) -> bool {
        match builtin_type_name(ty) {
            Some(_) => self.trait_impl_set.contains(&(tr, ty)),
            None => self.records.contains_key(&ty) || self.enums.contains_key(&ty),
        }
    }

    /// Every row of every table, as text in a fixed order: for a test
    /// that compares two states of a session (what an entry that failed
    /// leaves behind is nothing).
    #[cfg(all(test, feature = "repl"))]
    pub(crate) fn fingerprint(&self) -> Vec<String> {
        fn keys<K: std::fmt::Debug>(table: &str, keys: impl Iterator<Item = K>) -> Vec<String> {
            keys.map(|key| format!("{table} {key:?}")).collect()
        }
        let mut rows = Vec::new();
        rows.extend(keys("enum", self.enums.keys()));
        rows.extend(keys("record", self.records.keys()));
        rows.extend(keys("record-params", self.record_param_var_ids.keys()));
        rows.extend(keys("alias", self.type_aliases.iter()));
        rows.extend(keys("alias-arity", self.type_alias_arity.keys()));
        rows.extend(keys("trait", self.traits.keys()));
        rows.extend(keys("impl", self.trait_impl_set.iter()));
        rows.extend(keys("impl-key", self.impl_keys.iter()));
        rows.extend(keys("impl-args", self.impl_args.keys()));
        rows.extend(keys("impl-span", self.trait_impl_spans.keys()));
        rows.extend(keys("impl-preds", self.impl_preds.keys()));
        rows.extend(keys("impl-trait-args", self.impl_trait_args.keys()));
        rows.extend(keys("impl-self", self.impl_self_types.keys()));
        rows.extend(keys("impl-var-names", self.impl_var_names.keys()));
        rows.extend(keys("method", self.impl_methods.keys()));
        rows.extend(keys(
            "method-index",
            self.impl_methods
                .by_name
                .iter()
                .flat_map(|(name, traits)| traits.iter().map(move |tr| (name, tr))),
        ));
        rows.extend(keys("scheme", self.schemes.keys()));
        rows.extend(keys("statement-units", self.statement_units.keys()));
        rows.extend(keys("waiting", self.waiting.keys()));
        rows.extend(keys("rows-of", self.rows.keys()));
        rows.extend(keys(
            "bound-variable",
            self.vars
                .subst
                .iter()
                .enumerate()
                .filter(|(_, bound)| bound.is_some())
                .map(|(var, _)| var),
        ));
        rows.extend(self.resolver.fingerprint());
        rows.sort();
        rows
    }

    /// How often the check under way tried to write over a row of
    /// another module, since this was last asked: a fault of the
    /// checker, reported as one.
    pub(super) fn take_overwritten(&mut self) -> usize {
        self.enums.take_overwritten()
            + self.records.take_overwritten()
            + self.traits.take_overwritten()
            + self.schemes.take_overwritten()
            + self.impl_methods.rows.take_overwritten()
    }

    /// Enter the impl `key`: the type has the trait (`trait_impl_set`).
    pub(super) fn add_impl(&mut self, key: ImplKey) {
        self.trait_impl_set.insert((key.0, key.1));
        if self.impl_keys.insert(key) {
            self.impl_args
                .entry((key.0, key.1))
                .or_default()
                .push(key.2);
            self.impl_stamps.entry((key.0, key.1)).or_default().changed = next_stamp();
        }
    }

    /// The stamps of the last change of the impls of `tr` for `ty`.
    pub(super) fn impl_stamp(&self, tr: TraitKey, ty: TypeRef) -> ImplStamp {
        self.impl_stamps.get(&(tr, ty)).copied().unwrap_or_default()
    }

    /// The trait arguments of the impls of `tr` for the type `ty`.
    pub(super) fn impl_args_of(&self, tr: TraitKey, ty: TypeRef) -> &[ImplArgs] {
        self.impl_args
            .get(&(tr, ty))
            .map_or(&[], |args| args.as_slice())
    }

    /// The type aliases of the session.
    pub(crate) fn resolver(&self) -> &crate::types::canonical::Resolver {
        &self.resolver
    }

    /// Start the account of what a module's check adds: the rows
    /// entered from here on are the module's (`take_rows`).
    pub(super) fn begin_rows(&mut self) {
        self.take_rows();
    }

    /// The rows entered since `begin_rows`, and still there. Each table
    /// notes a row when it is entered, so the account costs what the
    /// module adds, not what the session holds.
    pub(super) fn take_rows(&mut self) -> Rows {
        let mut types = self.enums.take_added();
        types.extend(self.records.take_added());
        types.extend(self.type_aliases.take_added());
        Rows {
            trail: self.vars.trail.clone(),
            types,
            traits: self.traits.take_added(),
            impl_methods: self.impl_methods.rows.take_added(),
            impls: self.trait_impl_set.take_added(),
            impl_keys: self.impl_keys.take_added(),
            schemes: self.schemes.take_added(),
        }
    }

    /// Whether the check of the REPL cell `cell` says something of a type
    /// an earlier cell left open: it decided one, or left a check waiting
    /// for one.
    #[cfg(feature = "repl")]
    pub(crate) fn bears_on_earlier(&self, cell: crate::defs::ModuleId) -> bool {
        (self.rows.get(&cell)).is_some_and(|rows| !rows.trail.is_empty())
            || (self.waiting.get(&cell)).is_some_and(|waiting| !waiting.wanted.is_empty())
    }

    /// The REPL cell `cell` failed when it ran, and is to be forgotten:
    /// keep what its code refers to, which a value or a task may hold.
    #[cfg(feature = "repl")]
    pub(crate) fn note_failed(&mut self, cell: crate::defs::ModuleId) {
        if let Some(waiting) = self.waiting.get(&cell) {
            let code = waiting.decls.iter().filter(|decl| !decl.stays).cloned();
            self.failed.extend(code);
        }
    }

    /// Whether a REPL cell left a check waiting: then what still runs of
    /// the cells' code matters (`Tables::held`).
    #[cfg(feature = "repl")]
    pub(crate) fn waits(&self) -> bool {
        self.waiting.values().any(|cell| !cell.wanted.is_empty())
    }

    /// Forget what the check of `module` added: it is checked again, or
    /// it was a REPL cell that is dropped.
    pub(crate) fn forget(&mut self, module: crate::defs::ModuleId) {
        self.waiting.remove(&module);
        let Some(rows) = self.rows.remove(&module) else {
            return;
        };
        self.vars.forget(module, &rows.trail);
        for ty in rows.types {
            self.enums.remove(&ty);
            self.records.remove(&ty);
            self.record_param_var_ids.remove(&ty);
            self.type_aliases.remove(&ty);
            self.type_alias_arity.remove(&ty);
            self.resolver.unregister_alias(ty);
        }
        for t in rows.traits {
            self.traits.remove(&t);
            self.refused_trait_keys.remove(&t);
        }
        for key in rows.impl_methods {
            self.impl_methods.remove(&key);
        }
        for key in rows.impl_keys {
            self.impl_keys.remove(&key);
            self.trait_impl_spans.remove(&key);
            self.impl_preds.remove(&key);
            self.impl_trait_args.remove(&key);
            self.impl_self_types.remove(&key);
            self.impl_var_names.remove(&key);
            if let Some(args) = self.impl_args.get_mut(&(key.0, key.1)) {
                args.retain(|args| *args != key.2);
                if args.is_empty() {
                    self.impl_args.remove(&(key.0, key.1));
                }
                let stamp = next_stamp();
                let stamps = self.impl_stamps.entry((key.0, key.1)).or_default();
                (stamps.changed, stamps.removed) = (stamp, stamp);
            }
        }
        for key in rows.impls {
            // (The type has the trait as long as an impl of an earlier
            // module gives it.)
            if !self.impl_args.contains_key(&key) {
                self.trait_impl_set.remove(&key);
            }
        }
        for id in rows.schemes {
            self.schemes.remove(&id);
            self.signatures.remove(&id);
            self.silent_numbers.remove(&id);
            self.statement_units.remove(&id);
        }
    }
}

/// What [`Tables::can_hold_fn`] has judged of the declared types in
/// one judgement: the types on the way to the one judged now, and each
/// type it judged with its arguments, with the answer.
#[cfg(feature = "repl")]
#[derive(Default)]
struct Judged {
    /// The types on the way, each with the open arguments and `vars`
    /// it is judged with there.
    path: HashMap<TypeRef, Vec<(Vec<bool>, Vars)>>,
    judged: HashMap<TypeRef, Vec<(Vec<bool>, Vars, bool)>>,
}

/// Whether the type `ty` leaves a type variable open.
#[cfg(feature = "repl")]
fn leaves_open(ty: &Type) -> bool {
    ty.any(&mut |t| matches!(t, Type::Var(_) | Type::Rigid(_)))
}

/// Whether a type variable counts as able to hold a function, in
/// [`Tables::can_hold_fn`].
#[cfg(feature = "repl")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Vars {
    /// Not yet: under a `Channel` it does.
    Open,
    /// It does: under a `Channel` of the value's type.
    Count,
    /// It does not: in a declaration's fields it is a parameter, whose
    /// argument is seen where the type is named.
    Params,
}

/// The stamps of the last change of the impls of a trait for a type
/// (`Tables::impl_stamps`): of any (`changed`), and of the last removal
/// of one (`removed`; impls are otherwise only added, after those there
/// were). No stamp is taken twice in a process, so an index built at a
/// stamp is of the impls there are as long as the stamp is the same,
/// whatever the session forgot and entered between.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(crate) struct ImplStamp {
    pub(super) changed: u64,
    pub(super) removed: u64,
}

/// A stamp no other change took.
fn next_stamp() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Tables {
    /// The one impl of `tr` for the type `ty`, if it has one and no more.
    pub(super) fn one_impl(&self, tr: TraitKey, ty: TypeRef) -> Option<ImplKey> {
        match self.impl_args_of(tr, ty) {
            [args] => Some((tr, ty, *args)),
            _ => None,
        }
    }
}

/// The impl `key` as the body of one of its methods is named among the
/// bodies that ask builtin traits of their variables
/// (`builtin_needs::body_key`): its type, and its trait arguments
/// where it has some (two impls of `From` for one type are two).
pub(super) fn impl_owner(key: ImplKey) -> String {
    let (_, ty, args) = key;
    match args == ImplArgs::none() {
        true => ty.to_string(),
        false => format!("{ty}{args:?}"),
    }
}

#[cfg(test)]
mod stamp_tests {
    use super::*;

    /// An impl forgotten and another entered gives the impls of the
    /// trait for the type another stamp, though there are as many as
    /// before: an index built before is not taken for them.
    #[test]
    fn impls_forgotten_and_entered_have_another_stamp() {
        let mut tables = Tables::default();
        let (tr, ty) = (TraitKey::builtin("Display"), TypeRef::builtin("Int"));
        let module = crate::defs::ModuleId(1);
        tables.begin_rows();
        tables.add_impl((tr, ty, ImplArgs::none()));
        let rows = tables.take_rows();
        tables.rows.insert(module, rows);
        let before = tables.impl_stamp(tr, ty);
        tables.forget(module);
        assert!(tables.impl_args_of(tr, ty).is_empty());
        let forgotten = tables.impl_stamp(tr, ty);
        assert_ne!(forgotten, before);
        assert_ne!(forgotten.removed, before.removed);
        tables.add_impl((tr, ty, ImplArgs::none()));
        assert_eq!(tables.impl_args_of(tr, ty).len(), 1);
        let entered = tables.impl_stamp(tr, ty);
        assert_ne!(entered, before);
        assert_ne!(entered, forgotten);
        // (An impl added keeps the stamp of the last removal: the impls
        // before it are the same list.)
        assert_eq!(entered.removed, forgotten.removed);
    }
}
