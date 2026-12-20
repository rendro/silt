use super::names::{IMPL_BOUNDS, IMPL_TYPE_VARS};
use super::typeexpr::type_expr_text;
use super::*;

/// What a trait asks of a type variable for a type to have it: the
/// variable, the trait and the trait arguments (none: any).
type Need = (TyVar, TraitKey, Vec<Type>);

/// What `method_where_clause` reads of the impl method it checks a
/// `where` clause of (`declare_impl_method`).
#[derive(Clone, Copy)]
struct MethodAt<'a> {
    ti: &'a TraitImpl,
    method: &'a FnDecl,
    target_type: TypeRef,
    has_declared_type: bool,
    misshapen: bool,
}

/// What the methods of an impl share, from its header and its `where`
/// clauses: `declare_trait_impl` hands it to `declare_impl_method`.
#[derive(Clone, Copy)]
struct ImplMethods<'a> {
    trait_key: TraitKey,
    impl_trait: TraitKey,
    target_type: TypeRef,
    args_key: ImplArgs,
    impl_key: ImplKey,
    self_type: &'a Type,
    body_self: &'a Type,
    impl_level_constraints: &'a Vec<Pred>,
    rigid: &'a Vec<RigidId>,
    impl_names: &'a HashMap<Symbol, Type>,
    trait_info: &'a Option<TraitInfo>,
    seed: &'a HashMap<TyVar, Type>,
    self_sym: Symbol,
}

impl TypeChecker {
    /// Whether the impl of `tr` for `head` was reported for a type
    /// variable of its type that its header does not give a trait the
    /// supertrait `sup`, at the trait arguments `sup_args`, asks of it at
    /// that type (`'a' needs 'Equal'`, `'a' needs 'Sup(Int)'`).
    fn supertrait_needs_reported(
        &mut self,
        key: ImplKey,
        sup: TraitKey,
        sup_args: &[Type],
        span: Span,
    ) -> bool {
        let (tr, _, _) = key;
        let Some(self_ty) = self.tables.impl_self_types.get(&key).cloned() else {
            return false;
        };
        let mut needs: Vec<Need> = Vec::new();
        if !self.trait_needs(sup, sup_args, &self_ty, 0, &mut needs) {
            // (A part that is no variable lacks it: the impl's type has no
            // impl of the supertrait. Of the form with trait arguments,
            // the caller says which it has.)
            if !sup_args.is_empty() {
                return false;
            }
            // (The impl's whole type: `Box(String)` of impls of the
            // supertrait for other instantiations.)
            let rigid: Vec<RigidId> = (self.impl_var_names.get(&key))
                .into_iter()
                .flatten()
                .map(|&(var, name)| RigidId { var, name })
                .collect();
            let (ty, tr, sup) = (
                self.show_type(&rigidify(&self_ty, &rigid)),
                self.show_trait(tr),
                self.show_trait(sup),
            );
            self.error(
                Code::MissingTraitImpl,
                format!("type '{ty}' implements '{tr}' but does not implement supertrait '{sup}'"),
                span,
            );
            return true;
        }
        let missing = self.unmet_needs(key, &needs);
        let Some((var, trait_needed, needed_args)) = missing.first().cloned() else {
            return false;
        };
        let (names, named, mapping) = self.impl_var_naming(key, &self_ty);
        let shown_ty = self.show_type(&substitute_vars(&self_ty, &mapping));
        let name_of = |var: TyVar| {
            (names.iter())
                .find(|(v, _)| *v == var)
                .map_or_else(|| "a".to_string(), |(_, name)| resolve(*name))
        };
        let var_name = name_of(var);
        // (Of traits with parameters, at the impl's and the supertrait's
        // trait arguments.)
        let impl_args = self
            .tables
            .impl_trait_args
            .get(&key)
            .cloned()
            .unwrap_or_default();
        // (Each type written with the names the impl's header gives its
        // variables, as the help is to be written: `where a: Conv(b)`.)
        let in_names = |args: &[Type]| -> Vec<Type> {
            (args.iter())
                .map(|arg| substitute_vars(&self.apply(arg), &mapping))
                .collect()
        };
        let (tr_shown, sup_shown, needed) = (
            self.show_bound(tr, &in_names(&impl_args)),
            self.show_bound(sup, &in_names(sup_args)),
            self.show_bound(trait_needed, &in_names(&needed_args)),
        );
        // The help names every variable that needs a bound.
        let bounds: Vec<String> = (missing.iter())
            .map(|(v, t, args)| {
                format!("{}: {}", name_of(*v), self.show_bound(*t, &in_names(args)))
            })
            .collect();
        let bounds = bounds.join(", ");
        // (An impl for every tuple names no part, and no bound can
        // help: the supertrait holds for a tuple by its parts.)
        if !named && key.1.is_builtin("Tuple") {
            let message = format!(
                "trait '{tr_shown}' cannot be implemented for every tuple: its supertrait \
                 '{sup_shown}' holds for a tuple only when it holds for the tuple's parts, and \
                 an impl for every tuple has no bounds on its parts"
            );
            self.error(Code::MissingTraitImpl, message, span);
            return true;
        }
        let help = match named {
            true => format!("add `where {bounds}` to the impl"),
            false => format!("write the impl for `{shown_ty}`, with `where {bounds}`"),
        };
        self.error_help(
            Code::MissingTraitImpl,
            (
                format!(
                    "type '{shown_ty}' implements '{tr_shown}' but does not implement supertrait \
                     '{sup_shown}': '{var_name}' needs '{needed}'"
                ),
                Some(help),
            ),
            span,
        );
        true
    }

    /// Whether the impl `key` was reported for a trait argument that
    /// lacks what the trait's own `where` clause asks of its parameter
    /// (`trait Tbl(k) where k: G`, `trait Tbl(a) for B(a)` without
    /// `where a: G`): its variables must have it by the impl's header.
    /// (A part that is no variable and lacks it is reported where the
    /// impl is registered.)
    fn param_bounds_reported(&mut self, key: ImplKey, info: &TraitInfo, span: Span) -> bool {
        let Some(self_ty) = self.tables.impl_self_types.get(&key).cloned() else {
            return false;
        };
        let impl_args = (self.tables.impl_trait_args.get(&key))
            .cloned()
            .unwrap_or_default();
        // (The trait's parameters are the impl's trait arguments.)
        let at_impl: HashMap<TyVar, Type> = (info.param_var_ids.iter().copied())
            .zip(impl_args.iter().cloned())
            .collect();
        // (The trait's parameters by their names, as its declaration
        // writes them.)
        let declared: HashMap<TyVar, Type> = (info.param_var_ids.iter().zip(&info.params))
            .map(|(var, name)| {
                (
                    *var,
                    Type::Rigid(RigidId {
                        var: *var,
                        name: *name,
                    }),
                )
            })
            .collect();
        for (param, bound, written_args) in &info.param_where_clauses {
            let Some(arg) =
                (info.params.iter().position(|p| p == param)).and_then(|i| impl_args.get(i))
            else {
                continue;
            };
            let bound_args: Vec<Type> = (written_args.iter())
                .map(|ty| substitute_vars(ty, &at_impl))
                .collect();
            let mut needs: Vec<Need> = Vec::new();
            if !self.trait_needs(*bound, &bound_args, arg, 0, &mut needs) {
                // (A concrete argument without it is reported where the
                // impl is registered; one built from the impl's variables
                // has no impl at every type the variables stand for.)
                if !free_vars_in(&self.apply(arg)).is_empty()
                    || (bound_args.iter()).any(|ty| !free_vars_in(&self.apply(ty)).is_empty())
                {
                    let (_, _, mapping) = self.impl_var_naming(key, &self_ty);
                    let shown = |args: &[Type], names: &HashMap<TyVar, Type>| -> Vec<Type> {
                        (args.iter())
                            .map(|arg| substitute_vars(&self.apply(arg), names))
                            .collect()
                    };
                    let arg_shown = self.show_type(&substitute_vars(&self.apply(arg), &mapping));
                    let found: Vec<String> = (self.type_name_for_impl(&self.apply(arg)))
                        .map(|head| {
                            (self.tables.impl_args_of(*bound, head).iter())
                                .filter_map(|at| {
                                    let at = (*bound, head, *at);
                                    let args = self.tables.impl_trait_args.get(&at)?.clone();
                                    let ty = self.tables.impl_self_types.get(&at)?.clone();
                                    let (_, _, names) = self.impl_var_naming(at, &ty);
                                    Some(format!(
                                        "impl {} for {}",
                                        self.show_bound(*bound, &shown(&args, &names)),
                                        self.show_type(&substitute_vars(&self.apply(&ty), &names))
                                    ))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    // (The innermost part that lacks it, where it is a
                    // part of the argument: the impl of the argument's own
                    // head fits, `Box(a)` inside does not.)
                    let part = self
                        .lacking_part(*bound, &bound_args, &self.apply(arg), 0)
                        .filter(|part| *part != self.apply(arg));
                    let found = match (part, found.is_empty()) {
                        (Some(part), _) => format!(
                            "its part '{}' has no impl of '{}'",
                            self.show_type(&substitute_vars(&part, &mapping)),
                            self.show_bound(*bound, &shown(&bound_args, &mapping))
                        ),
                        (None, true) => "there is no impl of it".to_string(),
                        (None, false) => format!("found {}", found.join(" and ")),
                    };
                    let message = format!(
                        "type '{}' implements '{}', whose argument '{arg_shown}' must implement \
                         '{}' (trait '{}' declares `where {}: {}`) for every type the impl \
                         stands for, but {found}",
                        self.show_type(&substitute_vars(&self_ty, &mapping)),
                        self.show_bound(key.0, &shown(&impl_args, &mapping)),
                        self.show_bound(*bound, &shown(&bound_args, &mapping)),
                        self.show_trait(key.0),
                        param,
                        self.show_bound(*bound, &shown(written_args, &declared)),
                    );
                    self.error(Code::MissingTraitImpl, message, span);
                    return true;
                }
                continue;
            }
            let missing = self.unmet_needs(key, &needs);
            let Some((var, trait_needed, needed_args)) = missing.first().cloned() else {
                continue;
            };
            let (names, named, mapping) = self.impl_var_naming(key, &self_ty);
            let name_of = |var: TyVar| {
                (names.iter())
                    .find(|(v, _)| *v == var)
                    .map_or_else(|| "a".to_string(), |(_, name)| resolve(*name))
            };
            let shown = |args: &[Type], names: &HashMap<TyVar, Type>| -> Vec<Type> {
                (args.iter())
                    .map(|arg| substitute_vars(arg, names))
                    .collect()
            };
            let shown_args = shown(&impl_args, &mapping);
            let bounds: Vec<String> = (missing.iter())
                .map(|(v, t, args)| {
                    format!(
                        "{}: {}",
                        name_of(*v),
                        self.show_bound(*t, &shown(args, &mapping))
                    )
                })
                .collect();
            let bounds = bounds.join(", ");
            // (Of an argument built from the variable, which part needs
            // it.)
            let part = match self.apply(arg) {
                Type::Var(v) if v == var => String::new(),
                _ => format!(
                    ": '{}' needs '{}'",
                    name_of(var),
                    self.show_bound(trait_needed, &shown(&needed_args, &mapping))
                ),
            };
            let message = format!(
                "type '{}' implements '{}', whose argument '{}' must implement '{}' (trait '{}' \
                 declares `where {}: {}`){part}",
                self.show_type(&substitute_vars(&self_ty, &mapping)),
                self.show_bound(key.0, &shown_args),
                self.show_type(&substitute_vars(arg, &mapping)),
                self.show_bound(*bound, &shown(&bound_args, &mapping)),
                self.show_trait(key.0),
                param,
                self.show_bound(*bound, &shown(written_args, &declared)),
            );
            let help = match named {
                true => format!("add `where {bounds}` to the impl"),
                false => format!(
                    "write the impl for `{}`, with `where {bounds}`",
                    self.show_type(&substitute_vars(&self_ty, &mapping))
                ),
            };
            self.error_help(Code::MissingTraitImpl, (message, Some(help)), span);
            return true;
        }
        false
    }

    /// Whether a part of the type of the impl `key` that is no variable
    /// lacks the supertrait `sup` at `sup_args` (`trait_needs`).
    fn supertrait_lacking(&self, key: ImplKey, sup: TraitKey, sup_args: &[Type]) -> bool {
        let Some(self_ty) = self.tables.impl_self_types.get(&key) else {
            return false;
        };
        !self.trait_needs(sup, sup_args, self_ty, 0, &mut Vec::new())
    }

    /// The types of the impl `key`'s trait arguments (or of any written
    /// with its variables) with the names its header gives them.
    fn impl_args_named(&self, key: ImplKey) -> impl Fn(&[Type]) -> Vec<Type> + '_ {
        let names = match self.tables.impl_self_types.get(&key) {
            Some(ty) => self.impl_var_naming(key, ty).2,
            None => HashMap::new(),
        };
        move |args: &[Type]| {
            (args.iter())
                .map(|arg| substitute_vars(&self.apply(arg), &names))
                .collect()
        }
    }

    /// The type of the impl `key` with the names its header gives its
    /// variables: `W(Box(a))`.
    fn impl_type_named(&self, key: ImplKey) -> String {
        let Some(ty) = self.tables.impl_self_types.get(&key) else {
            return self.show_type(&Type::Generic(key.1, Vec::new()));
        };
        let (_, _, names) = self.impl_var_naming(key, ty);
        self.show_type(&substitute_vars(&self.apply(ty), &names))
    }

    /// Whether the impl `key` of a supertrait, whose trait arguments are
    /// `actual`, gives the impl whose type is `ours` (with the trait
    /// arguments `ours_args`) the supertrait at `expected`: its type is
    /// matched with `ours` and its trait arguments then are what they
    /// say, with the variables of `ours` each one type of their own.
    pub(super) fn super_args_hold(
        &self,
        key: ImplKey,
        ours: &Type,
        ours_args: &[Type],
        expected: &[Type],
        actual: &[Type],
    ) -> bool {
        let canon = |ty: &Type| {
            crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty))
        };
        let ours = canon(ours);
        let mut mapping: HashMap<TyVar, Type> = HashMap::new();
        if let Some(theirs) = self.tables.impl_self_types.get(&key) {
            let theirs = canon(theirs);
            let (their_args, our_args) = (self.type_args_of(&theirs), self.type_args_of(&ours));
            if their_args.len() == our_args.len()
                && !(their_args.iter().zip(&our_args))
                    .all(|(t, o)| super::solve::match_one_way(t, o, &mut mapping))
            {
                return false;
            }
        }
        let mut own: Vec<TyVar> = free_vars_in(&ours);
        own.extend(ours_args.iter().flat_map(|arg| free_vars_in(&canon(arg))));
        let rigid: Vec<RigidId> = (own.into_iter())
            .map(|var| RigidId {
                var,
                name: intern("_"),
            })
            .collect();
        let expected: Vec<Type> = (expected.iter())
            .map(|ty| rigidify(&canon(ty), &rigid))
            .collect();
        let actual: Vec<Type> = (actual.iter())
            .map(|ty| rigidify(&substitute_vars(&canon(ty), &mapping), &rigid))
            .collect();
        self.could_unify(&expected, &actual).is_some()
    }

    /// Of `needs`, what the header of the impl `key` does not give its
    /// type variables: each once, in order.
    fn unmet_needs(&self, key: ImplKey, needs: &[Need]) -> Vec<Need> {
        // What the header gives, with the supertraits of each bound (at
        // any trait arguments: those of a bound's supertraits are not
        // read here).
        let mut given: Vec<(TyVar, TraitKey, Option<Vec<Type>>)> = Vec::new();
        for pred in self.tables.impl_preds.get(&key).into_iter().flatten() {
            if let Pred::Trait {
                tr: bound,
                subject: Type::Var(v),
                args,
                ..
            } = pred
            {
                given.push((*v, *bound, Some(args.clone())));
                given.extend((self.supertraits_of(*bound).into_iter()).map(|s| (*v, s, None)));
            }
        }
        // (A bound at other trait arguments gives no need at these: one
        // impl is no other.)
        let gives = |(v, t, args): &Need| {
            (given.iter()).any(|(gv, gt, gargs)| {
                gv == v
                    && gt == t
                    && (args.is_empty()
                        || gargs.as_ref().is_none_or(|gargs| {
                            gargs.len() == args.len()
                                && (gargs.iter().zip(args))
                                    .all(|(g, a)| self.apply(g) == self.apply(a))
                        }))
            })
        };
        let mut missing: Vec<Need> = Vec::new();
        for need in needs.iter().filter(|need| !gives(need)) {
            if !missing.contains(need) {
                missing.push(need.clone());
            }
        }
        missing
    }

    /// The impl's type variables by the names its header writes
    /// (letters for those it does not name: a `Tuple` impl's), whether
    /// the header names any, and each as a rigid variable of its name.
    fn impl_var_naming(
        &self,
        key: ImplKey,
        self_ty: &Type,
    ) -> (Vec<(TyVar, Symbol)>, bool, HashMap<TyVar, Type>) {
        let mut names: Vec<(TyVar, Symbol)> =
            self.impl_var_names.get(&key).cloned().unwrap_or_default();
        let named = !names.is_empty();
        // (A header's variable as it stands now: one bound to another
        // variable is named by its name too.)
        for (v, name) in names.clone() {
            if let Type::Var(w) = self.apply(&Type::Var(v))
                && w != v
                && !names.iter().any(|(known, _)| *known == w)
            {
                names.push((w, name));
            }
        }
        for v in free_vars_in(&self.apply(self_ty)) {
            if !names.iter().any(|(known, _)| *known == v) {
                let letter = char::from(b'a' + (names.len() % 26) as u8);
                names.push((v, intern(&letter.to_string())));
            }
        }
        let mapping: HashMap<TyVar, Type> = names
            .iter()
            .map(|(v, name)| {
                (
                    *v,
                    Type::Rigid(RigidId {
                        var: *v,
                        name: *name,
                    }),
                )
            })
            .collect();
        (names, named, mapping)
    }

    /// The error of `written`, a trait name (resolved to `res`) that
    /// names no trait, at `span`, as `message` says where: with what
    /// the name is where it is something else (`: \`Box\` is a type`),
    /// else with the trait it is closest to (`similar_trait_help`).
    pub(super) fn unknown_trait(
        &mut self,
        message: String,
        (module, name): (Option<Qualifier>, Symbol),
        res: Option<crate::defs::Res>,
        span: Span,
    ) {
        let (message, help) = match self.what_the_name_is(res, (module, name), true) {
            Some(is) => (format!("{message}: {is}"), None),
            None => {
                let help = module
                    .is_none()
                    .then(|| self.similar_trait_help(name, true));
                (message, help.flatten())
            }
        };
        self.error_help(Code::UnknownTrait, (message, help), span);
    }

    /// The help for a trait name `name` that names no trait: the trait
    /// it is closest to, of those the place can name: the program's own,
    /// the prelude's (for an impl, `bound` false, but the sealed ones:
    /// `Equal`, `Compare`, `Hash`, `Number` are derived), and a
    /// module's, written with its module (`json.Decode`).
    fn similar_trait_help(&self, name: Symbol, bound: bool) -> Option<String> {
        // (The candidates are known before the module's traits are
        // registered: its own by its definitions, the others' by their
        // checks, which came first.)
        let (_, shown) = (self.guesser.borrow_mut()).guess(
            super::suggest::Kind::Trait { bound },
            &resolve(name),
            0,
            || self.traits_offered(bound),
        )?;
        Some(format!("did you mean {shown}?"))
    }

    /// The traits a "did you mean" may offer where a trait is wanted, by
    /// name, each as this module can write it: of a name, the first
    /// spelling in text order. The module's own, whether registered yet
    /// or not (top-level declarations are in no order); the prelude's
    /// (for an impl, `bound` false, but the sealed ones); a module's, as
    /// `similar_trait_help` says.
    fn traits_offered(&self, bound: bool) -> HashMap<String, String> {
        // (Each candidate: the name compared, and how the help writes it.)
        // (A trait of another module, as this one writes it
        // (`spelling_in_reach`), else with the import to add where one
        // written here can reach the module; else not offered.)
        let spelled = |module: crate::defs::ModuleId, name: &str| -> Option<String> {
            match self.spelling_in_reach(module, name) {
                Some(written) => Some(format!("`{written}`")),
                None => {
                    let path = self.import_path(module)?;
                    Some(format!(
                        "`{path}.{name}` (a trait of module `{path}`, after `import {path}`)"
                    ))
                }
            }
        };
        let mut candidates: Vec<(String, String)> = Vec::new();
        for key in self.tables.traits.keys() {
            let shown = resolve(key.name);
            match crate::defs::builtin_trait_of_id(key.id.0) {
                Some((_, None)) => {}
                Some((builtin, Some(module))) => {
                    let spelling =
                        crate::defs::ModuleId::builtin(module).and_then(|id| spelled(id, builtin));
                    if let Some(spelling) = spelling {
                        candidates.push((builtin.to_string(), spelling));
                    }
                }
                None => {
                    let Some(def) = self.def(key.id.0) else {
                        continue;
                    };
                    if def.module == self.module {
                        candidates.push((shown.clone(), format!("`{shown}`")));
                    } else if def.vis != crate::defs::Vis::Private
                        && let Some(spelling) = spelled(def.module, &shown)
                    {
                        candidates.push((shown.clone(), spelling));
                    }
                }
            }
        }
        for prelude in crate::defs::PRELUDE_TRAITS {
            if bound || !crate::defs::SEALED_TRAITS.contains(prelude) {
                candidates.push((prelude.to_string(), format!("`{prelude}`")));
            }
        }
        if let Some(defs) = &self.defs {
            for id in defs.of_module(self.module) {
                let def = defs.get(*id);
                if matches!(def.kind, crate::defs::DefKind::Trait(_)) {
                    let shown = resolve(def.name);
                    candidates.push((shown.clone(), format!("`{shown}`")));
                }
            }
        }
        let mut offered: HashMap<String, String> = HashMap::new();
        for (name, shown) in candidates {
            match offered.get(&name) {
                Some(known) if *known <= shown => {}
                _ => {
                    offered.insert(name, shown);
                }
            }
        }
        offered
    }

    /// What `part`, which the `where` clause of the impl `key` asks the
    /// trait `tr` at `args` of, lacks of it, in a decoder's words: the
    /// part of it that has no impl (`lacking_part`), if one.
    pub(super) fn unmet_clause(
        &self,
        key: ImplKey,
        tr: TraitKey,
        args: &[Type],
        part: &Type,
    ) -> Option<String> {
        let lacking = self.lacking_part(tr, args, part, 0)?;
        Some(format!(
            "`{}` does not implement `{}`, which the impl for `{}` asks of it",
            self.show_type(&lacking),
            self.show_bound(tr, args),
            self.impl_type_named(key)
        ))
    }

    /// The innermost part of `ty` (itself, or a type argument of it at
    /// any depth) that lacks the trait `tr` at `args` (`trait_needs`),
    /// for a message to name it. None where `ty` has it.
    fn lacking_part(&self, tr: TraitKey, args: &[Type], ty: &Type, depth: usize) -> Option<Type> {
        if depth > 16 || self.trait_needs(tr, args, ty, 0, &mut Vec::new()) {
            return None;
        }
        // (A part is looked into only where the impl of the type that
        // fits it asks something of its parts, by its header, or the
        // trait does by structure: `Box(Int)` lacks `Conv(a)` itself when
        // `Conv(a) for Box(a)` asks nothing of `Int`.)
        let asks = |head| {
            self.by_structure(tr, head)
                || (self.impls_fitting(tr, head, Some(ty), args).first())
                    .and_then(|key| self.tables.impl_preds.get(key))
                    .is_some_and(|preds| !preds.is_empty())
        };
        if !(self.type_name_for_impl(ty)).is_some_and(asks) {
            return Some(ty.clone());
        }
        let parts: Vec<&Type> = match ty {
            Type::Container(c) => c.parts().collect(),
            Type::Generic(_, ts) => ts.iter().collect(),
            _ => Vec::new(),
        };
        (parts.into_iter())
            .find_map(|part| self.lacking_part(tr, args, &self.apply(part), depth + 1))
            .or_else(|| Some(ty.clone()))
    }

    /// What the trait `tr` at the trait arguments `args` asks of the
    /// type variables of `ty` for `ty` to have it, gathered into
    /// `needs`: the variable itself; a part of a type that has the trait
    /// by its structure; what the header of the impl written for the
    /// type's head (at those trait arguments) asks, at the type's
    /// arguments. `false` where a part that is no variable lacks it.
    fn trait_needs(
        &self,
        tr: TraitKey,
        args: &[Type],
        ty: &Type,
        depth: usize,
        needs: &mut Vec<Need>,
    ) -> bool {
        if depth > 16 {
            return true;
        }
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
        if let Type::Var(v) = ty {
            let need = (v, tr, args.to_vec());
            if !needs.contains(&need) {
                needs.push(need);
            }
            return true;
        }
        let Some(head) = self.type_name_for_impl(&ty) else {
            return true;
        };
        if self.by_structure(tr, head) {
            // (What json decodes is the decoder's to say.)
            if Self::is_decode(tr) {
                return true;
            }
            let mut walk = super::solve::Walk::default();
            if self.structure_gap(tr, &ty, &mut walk, 0).is_some() {
                return false;
            }
            for part in walk.open {
                if let Type::Var(v) = part
                    && !needs.contains(&(v, tr, Vec::new()))
                {
                    needs.push((v, tr, Vec::new()));
                }
            }
            return (walk.written.iter())
                .all(|part| self.trait_needs(tr, &[], part, depth + 1, needs));
        }
        if !self.tables.trait_impl_set.contains(&(tr, head)) {
            return false;
        }
        // (The impl a part's type reaches: of a trait with parameters,
        // the one at the trait arguments, or the one impl it has for the
        // type if it has one.)
        // (Of impls for some instantiations of the type, the one for
        // every type `ty` stands for: an impl for `Box(Int)` is none for
        // `Box(a)`.)
        let key = match self.has_instances(tr, head) {
            true => {
                let fitting: Vec<ImplKey> = (self.impls_fitting(tr, head, Some(&ty), args))
                    .into_iter()
                    .filter(|key| {
                        self.impl_instance(key).is_none_or(|instance| {
                            super::solve::match_one_way(&instance, &ty, &mut HashMap::new())
                        })
                    })
                    .collect();
                match fitting.as_slice() {
                    [key] => *key,
                    _ => return false,
                }
            }
            false => {
                // (Of a trait with parameters, an impl whose trait
                // arguments and type do not fit the use's is none: `Get(a)
                // for Box(a)` at `Box(Int)` is no `Get(String)`.)
                match self.impls_fitting(tr, head, Some(&ty), args).as_slice() {
                    [key] => *key,
                    [] if !args.is_empty() => return false,
                    _ => match self.tables.one_impl(tr, head) {
                        Some(key) => key,
                        None => return true,
                    },
                }
            }
        };
        // (That impl at every type `ty` stands for: its trait arguments,
        // its type matched with `ty`, are the asked ones with the
        // variables of `ty` each one type. `Conv(a) for Box(a)` is
        // `Conv(Int)` of `Box(a)` only where `a` is Int: no impl here.)
        if !args.is_empty() {
            let written = (self.tables.impl_trait_args.get(&key))
                .cloned()
                .unwrap_or_default();
            if written.len() != args.len() || !self.super_args_hold(key, &ty, args, args, &written)
            {
                return false;
            }
        }
        if !self.tables.impl_self_types.contains_key(&key) {
            return true;
        }
        let mapping = self.impl_vars_at(key, &ty, args);
        (self.tables.impl_preds.get(&key).into_iter().flatten()).all(|pred| match pred {
            Pred::Trait {
                tr: bound,
                subject,
                args: bound_args,
                ..
            } => {
                let bound_args: Vec<Type> = (bound_args.iter())
                    .map(|arg| substitute_vars(arg, &mapping))
                    .collect();
                self.trait_needs(
                    *bound,
                    &bound_args,
                    &substitute_vars(subject, &mapping),
                    depth + 1,
                    needs,
                )
            }
            _ => true,
        })
    }

    /// The type of the impl `key` as a message names it: by its head
    /// (`Box`), a type constructor as its header writes it
    /// (`Result(_, e)`).
    fn impl_type_shown(&self, key: &ImplKey) -> String {
        match self.tables.impl_self_types.get(key) {
            Some(con @ Type::Con(..)) => {
                let rigid: Vec<RigidId> = (self.impl_var_names.get(key))
                    .into_iter()
                    .flatten()
                    .map(|&(var, name)| RigidId { var, name })
                    .collect();
                self.show_type(&rigidify(con, &rigid))
            }
            _ => self.show_type(&Type::Generic(key.1, Vec::new())),
        }
    }

    // ── Validate trait implementations ────────────────────────────────

    pub(super) fn validate_trait_impls(&mut self) {
        // (a) An unknown supertrait is reported where the trait is
        // registered (`register_trait_decl_inner`).

        // The impls this module writes: an impl is validated where it
        // is written, once, and not again by every module checked after
        // it in the session.
        let impl_keys: Vec<ImplKey> = self.tables.impl_keys.added().collect();
        for impl_key in &impl_keys {
            let (trait_name, type_name, args_key) = (&impl_key.0, &impl_key.1, impl_key.2);
            // The impl block, for the messages. (A row without one is
            // no written impl: nothing to validate.)
            let Some(&diag_span) = self.tables.trait_impl_spans.get(impl_key) else {
                continue;
            };

            // Check that the trait exists first.
            let Some(trait_info) = self.tables.traits.get(trait_name).cloned() else {
                let help = self.similar_trait_help(trait_name.name, false);
                self.error_help(
                    Code::UnknownTrait,
                    (format!("trait '{trait_name}' is not declared"), help),
                    diag_span,
                );
                continue;
            };

            // (b) Supertrait obligation: implementing a trait on a type
            // requires every supertrait to also be implemented for the
            // same type. A structural supertrait (Display/Equal/Hash/
            // Compare) is the judgement's to answer (`head_has_trait`),
            // so `trait Ordered: Equal { ... }` followed by
            // `trait Ordered for MyType { ... }` holds when MyType has
            // Equal by its structure.
            //
            // When the supertrait reference carries args
            // (`trait Holds(b): Carry(b)` + `impl Holds(Int) for Bag`),
            // resolve those args through the enclosing trait's
            // params→impl-args mapping and require the matching impl to
            // exist with positionally-compatible args. Otherwise
            // `impl Carry(String) for Bag` would silently satisfy the
            // obligation for `impl Holds(Int) for Bag`, causing a
            // runtime method-resolution failure.
            // A trait that has `json.Decode` among its supertraits decodes
            // the impl's type, through a bound, a type call or a value
            // call: the type is what the json decoder decodes, as the
            // type's own module sees it.
            let self_type = self.tables.impl_self_types.get(impl_key).cloned();
            if let Some(refusal) =
                self.decode_impl_refusal(*trait_name, *type_name, self_type, diag_span)
            {
                self.errors.push(refusal);
                continue;
            }
            // (c) What the trait's own `where` clause asks of its
            // parameters, the impl's trait arguments have.
            if self.param_bounds_reported(*impl_key, &trait_info, diag_span) {
                continue;
            }
            let enclosing_args: Vec<Type> = self
                .tables
                .impl_trait_args
                .get(impl_key)
                .cloned()
                .unwrap_or_default();
            for (i, supertrait) in trait_info.supertraits.iter().enumerate() {
                // (`json.Decode` is the decoder's judgement, above.)
                if Self::is_decode(*supertrait) {
                    continue;
                }
                if !self.head_has_trait(*supertrait, *type_name) {
                    // (The supertrait with its arguments, `Conv(Int)`, as
                    // the trait declares it for this impl.)
                    let sup_args: Vec<Type> = trait_info.supertrait_args_at(i, &enclosing_args);
                    let (ty, tr, sup) = {
                        let named = self.impl_args_named(*impl_key);
                        (
                            self.impl_type_shown(impl_key),
                            self.show_bound(*trait_name, &named(&enclosing_args)),
                            self.show_bound(*supertrait, &named(&sup_args)),
                        )
                    };
                    self.error(Code::MissingTraitImpl,
                        format!(
                            "type '{ty}' implements '{tr}' but does not implement supertrait '{sup}'"
                        ),
                        diag_span,
                    );
                    continue;
                }
                // Resolve the supertrait's expected args against the
                // enclosing trait's impl args (none for the bare
                // `: Super` form).
                let expected_super_args: Vec<Type> =
                    trait_info.supertrait_args_at(i, &enclosing_args);
                // The supertrait holds at the impl's own type, its type
                // variables having what the impl's header gives them
                // (`trait Same for Box(a) where a: Equal`), not at the
                // head alone: a `Box(a)` has `Equal` when its `a` does,
                // `Sup(Int)` when its `a` has `Sup(Int)`.
                if self.supertrait_needs_reported(
                    *impl_key,
                    *supertrait,
                    &expected_super_args,
                    diag_span,
                ) {
                    continue;
                }
                // (Skipped for the bare form.)
                if expected_super_args.is_empty() {
                    continue;
                }
                // (The supertrait's impl for those trait arguments.)
                let self_type = self.tables.impl_self_types.get(impl_key).cloned();
                let super_key = self.impl_for_use(
                    (*supertrait, *type_name),
                    self_type.as_ref(),
                    &enclosing_args,
                    &expected_super_args,
                );
                let actual_super_args = (super_key)
                    .and_then(|key| self.tables.impl_trait_args.get(&key))
                    .cloned()
                    .unwrap_or_default();
                let len_ok = actual_super_args.len() == expected_super_args.len();
                let pos_ok = len_ok
                    && match super_key.zip(self_type.as_ref()) {
                        // That impl at this impl's type: its trait arguments
                        // are what its type's variables are here (`Get(a)
                        // for Box(a)` at `Box(Int)` is `Get(Int)`), and this
                        // impl's own variables are each one type.
                        Some((key, ours)) => self.super_args_hold(
                            key,
                            ours,
                            &enclosing_args,
                            &expected_super_args,
                            &actual_super_args,
                        ),
                        None => expected_super_args
                            .iter()
                            .zip(actual_super_args.iter())
                            .all(|(e, a)| {
                                let e = self.apply(e);
                                let a = self.apply(a);
                                self.trait_arg_compatible(&e, &a)
                            }),
                    };
                // (The impl it found is at those trait arguments, but what
                // that impl's header asks, a part of this impl's type lacks:
                // `Conv(Int) for W(a) where a: Conv(Int)` is no `Conv(Int)`
                // of `W(Box(Bool))`.)
                if pos_ok && self.supertrait_lacking(*impl_key, *supertrait, &expected_super_args) {
                    let ty = self.impl_type_named(*impl_key);
                    let (tr, sup) = {
                        let named = self.impl_args_named(*impl_key);
                        (
                            self.show_bound(*trait_name, &named(&enclosing_args)),
                            self.show_bound(*supertrait, &named(&expected_super_args)),
                        )
                    };
                    self.error(
                        Code::MissingTraitImpl,
                        format!(
                            "type '{ty}' implements '{tr}' but does not implement supertrait '{sup}'"
                        ),
                        diag_span,
                    );
                    continue;
                }
                if !pos_ok {
                    // (Each impl named by its trait arguments and its type,
                    // with the names its header gives its variables:
                    // `impl Get(a) for Box(a)`.)
                    let shown = |checker: &Self, key: ImplKey, tr: TraitKey, args: &[Type]| {
                        let ty = (checker.tables.impl_self_types.get(&key).cloned())
                            .unwrap_or_else(|| Type::Generic(key.1, Vec::new()));
                        let (_, _, names) = checker.impl_var_naming(key, &ty);
                        let args: Vec<Type> = (args.iter())
                            .map(|arg| substitute_vars(&checker.apply(arg), &names))
                            .collect();
                        let ty = checker.show_type(&substitute_vars(&checker.apply(&ty), &names));
                        (checker.show_bound(tr, &args), ty)
                    };
                    let (ours, ty) = shown(self, *impl_key, *trait_name, &enclosing_args);
                    let (wanted, _) = shown(self, *impl_key, *supertrait, &expected_super_args);
                    let sup = self.show_trait(*supertrait);
                    // (The impls the type has, where none is the one: each at
                    // its trait arguments.)
                    let keys: Vec<ImplKey> = match super_key {
                        Some(key) => vec![key],
                        None => (self.tables.impl_args_of(*supertrait, *type_name).iter())
                            .map(|at| (*supertrait, *type_name, *at))
                            .collect(),
                    };
                    let found: Vec<String> = (keys.into_iter())
                        .filter_map(|key| {
                            let args = self.tables.impl_trait_args.get(&key)?.clone();
                            let (bound, ty) = shown(self, key, *supertrait, &args);
                            Some(format!("impl {bound} for {ty}"))
                        })
                        .collect();
                    let found = match found.is_empty() {
                        true => format!("found no impl of {sup} for {ty}"),
                        false => format!("found {}", found.join(" and ")),
                    };
                    self.error(
                        Code::InvalidTraitImpl,
                        format!(
                            "impl {ours} for {ty} requires impl {wanted} for {ty}, but {found}"
                        ),
                        diag_span,
                    );
                }
            }

            // Every method the trait declares is registered for the type:
            // written in the impl, or the trait's default
            // (`register_trait_impl`).
            for (method_name, method_ty) in &trait_info.methods {
                let provided = self
                    .tables
                    .impl_methods
                    .get_at(*type_name, *method_name, *trait_name, args_key)
                    .is_some();
                if !provided && !trait_info.default_method_bodies.contains_key(method_name) {
                    // No impl method AND the trait does not provide a
                    // default body — the impl is genuinely missing a
                    // required method.
                    // (A trait with parameters is named at the impl's.)
                    let shown = match self.tables.impl_trait_args.get(impl_key) {
                        Some(args) if !args.is_empty() => self.show_bound(*trait_name, args),
                        _ => self.show_trait(*trait_name),
                    };
                    let target = self.impl_type_shown(impl_key);
                    self.error(
                        Code::InvalidTraitImpl,
                        format!(
                            "trait impl '{}' for '{}' is missing method '{}'",
                            shown, target, method_name
                        ),
                        diag_span,
                    );
                    // That is the impl's one error. The type has the
                    // trait by this impl for every question, a call of
                    // the method among them: it is entered with the
                    // type the trait declares, so a use of it is not
                    // reported as well.
                    let impl_key = *impl_key;
                    let mut mapping: HashMap<TyVar, Type> = HashMap::new();
                    if let Some(self_type) = self.tables.impl_self_types.get(&impl_key) {
                        mapping.insert(trait_info.self_var, self_type.clone());
                    }
                    if let Some(args) = self.tables.impl_trait_args.get(&impl_key)
                        && args.len() == trait_info.param_var_ids.len()
                    {
                        mapping.extend(trait_info.param_var_ids.iter().copied().zip(args.clone()));
                    }
                    for v in free_vars_in(method_ty) {
                        mapping.entry(v).or_insert_with(|| self.fresh_var());
                    }
                    let mut preds = self
                        .tables
                        .impl_preds
                        .get(&impl_key)
                        .cloned()
                        .unwrap_or_default();
                    preds.extend(Self::bounds_under(&trait_info, *method_name, &mapping));
                    self.register_method_entry(
                        *type_name,
                        *method_name,
                        args_key,
                        MethodEntry {
                            method_type: substitute_vars(method_ty, &mapping),
                            structural: false,
                            trait_name: Some(*trait_name),
                            preds,
                        },
                    );
                }
            }
        }
    }

    // ── Register trait declarations ─────────────────────────────────

    /// User-source entry point for trait declaration registration.
    /// The builtin traits are `TraitDecl` nodes too
    /// (`builtin_trait_decls()`), fed to `register_trait_decl_inner`
    /// directly: they skip only the redefinition guard, which is about
    /// what a program writes.
    pub(super) fn register_trait_decl_user(&mut self, t: &TraitDecl) {
        // Reject redefinition of builtin trait names. The compiler has
        // already preregistered TraitInfo and the structural traits for these
        // names; letting a user `trait Equal { fn eq(self) -> Bool }`
        // overwrite them would produce a cascade of bogus
        // "missing method" errors when validate_trait_impls runs the
        // preregistered impls against the user's new body.
        let trait_name_str = resolve(t.name);
        if crate::defs::PRELUDE_TRAITS.contains(&trait_name_str.as_str()) {
            self.error(
                Code::InvalidTraitDeclaration,
                format!("trait '{trait_name_str}' is a builtin trait and cannot be redefined"),
                t.name_span,
            );
            return;
        }
        // A trait named like a type of the prelude (`trait Int`, `trait
        // Option`) would take the name from the type in the module: every
        // `Int` written there, the trait's own methods included, would be
        // an unknown type. It is refused at its declaration, as a type of
        // such a name is (`register_type_decl`). (The names the resolver
        // binds no trait to are the same: `names::refused_trait`.)
        // A trait named like a variant of the prelude (`trait Some`) or of
        // the module (`trait Foo` beside `type T { Foo(Int) }`): in an
        // expression the name is the variant, so no method of the trait
        // could be called (`Foo.hop(x)` names the variant, in the module
        // and through it, `m.Foo`). Refused at the trait, whichever of
        // the two comes first; the variant keeps working.
        let own_variant = (self.defs.as_ref()).and_then(|defs| {
            (defs.named(self.module, t.name).iter()).find_map(|id| match defs.get(*id).kind {
                crate::defs::DefKind::Variant { ty, .. } => Some(defs.get(ty.0).name),
                _ => None,
            })
        });
        let refusal = if crate::builtins::registry::is_prelude_type(&trait_name_str) {
            Some((
                format!("trait '{trait_name_str}' shadows builtin type '{trait_name_str}'"),
                "choose a different name".to_string(),
            ))
        } else if crate::builtins::registry::is_prelude_variant(&trait_name_str) {
            Some((
                format!("trait '{trait_name_str}' shadows builtin variant '{trait_name_str}'"),
                "choose a different name".to_string(),
            ))
        } else {
            own_variant.map(|enum_name| {
                (
                    format!(
                        "trait '{trait_name_str}' takes the name of variant \
                         '{enum_name}.{trait_name_str}' of this module"
                    ),
                    format!(
                        "choose a different name: in an expression `{trait_name_str}` is the \
                         variant, so no method of the trait could be called"
                    ),
                )
            })
        };
        if let Some((message, help)) = refusal {
            self.errors.push(
                Diagnostic::error(Code::InvalidTraitDeclaration, t.name_span, message)
                    .with_help(help),
            );
            self.refused_traits.insert(t.name);
            (self.tables.refused_trait_methods).extend(t.methods.iter().map(|m| (t.name, m.name)));
            let key = self.own_trait(t.name);
            self.tables.refused_trait_keys.insert(key);
            // The trait takes no name, but it is declared all the same
            // (under its key, which no name of the module reaches): its
            // default methods and its impls are checked as any trait's,
            // so an error in their bodies shows now, not once the trait
            // is renamed.
        }
        self.register_trait_decl_inner(t);
    }

    /// Whether `tr` is a trait of type constructors (`Functor`), not of
    /// types.
    pub(super) fn is_constructor_trait(&self, tr: TraitKey) -> bool {
        self.constructor_traits.contains(&tr)
            || self
                .tables
                .traits
                .get(&tr)
                .is_some_and(|info| info.constructor)
    }

    /// Settle which traits of `decls` are traits of type constructors
    /// (`constructor_traits`), before any is registered: a trait whose
    /// methods write `Self` with a type argument, and a trait that writes
    /// it in neither form and has such a supertrait. What a trait
    /// declares against its kind is reported.
    pub(super) fn settle_trait_kinds(&mut self, decls: &[Decl]) {
        let traits: Vec<&TraitDecl> = (decls.iter())
            .filter_map(|decl| match decl {
                Decl::Trait(t) => Some(t),
                _ => None,
            })
            .collect();
        let keys: Vec<TraitKey> = traits.iter().map(|t| self.own_trait(t.name)).collect();
        for key in &keys {
            self.constructor_traits.remove(key);
        }
        // How each trait's methods write `Self`: with a type argument
        // (`Some(true)`), without one, or not at all.
        let mut written: Vec<Option<bool>> = Vec::with_capacity(traits.len());
        for (t, key) in traits.iter().zip(&keys) {
            let mut applied: Option<Symbol> = None;
            let mut bare: Option<(Symbol, Span)> = None;
            for m in &t.methods {
                let mut uses = SelfUses::default();
                for param in &m.params {
                    if let (ParamKind::Data, Some(te)) = (&param.kind, &param.ty) {
                        uses.read(te);
                    }
                }
                if let Some(te) = &m.return_type {
                    uses.read(te);
                }
                if uses.applied && applied.is_none() {
                    applied = Some(m.name);
                }
                if let Some(span) = uses.bare
                    && bare.is_none()
                {
                    bare = Some((m.name, span));
                }
            }
            if let (Some(with), Some((without, span))) = (applied, bare) {
                let message = format!(
                    "'Self' is written with a type argument in '{with}' and without one in \
                     '{without}': a trait is for types or for type constructors, not both"
                );
                self.error(Code::KindMismatch, message, span);
            }
            written.push(match (applied, bare) {
                (Some(_), _) => Some(true),
                (None, Some(_)) => Some(false),
                (None, None) => None,
            });
            if applied.is_some() {
                self.constructor_traits.insert(*key);
            }
        }
        // A trait that does not say is of its supertraits' kind.
        loop {
            let mut changed = false;
            for (i, t) in traits.iter().enumerate() {
                if written[i].is_some() || self.constructor_traits.contains(&keys[i]) {
                    continue;
                }
                let of_constructors = (t.supertraits.iter()).any(|r| {
                    self.named_trait(r.res, r.name)
                        .is_some_and(|sup| self.is_constructor_trait(sup))
                });
                if of_constructors {
                    self.constructor_traits.insert(keys[i]);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for (i, t) in traits.iter().enumerate() {
            let constructor = self.constructor_traits.contains(&keys[i]);
            for r in &t.supertraits {
                let Some(sup) = self.named_trait(r.res, r.name) else {
                    continue;
                };
                if self.is_constructor_trait(sup) == constructor {
                    continue;
                }
                let sup_name = self.show_trait(sup);
                let message = match constructor {
                    true => format!(
                        "trait '{}' is a trait of type constructors; its supertrait '{sup_name}' \
                         is a trait of types",
                        t.name
                    ),
                    false => format!(
                        "trait '{}' is a trait of types; its supertrait '{sup_name}' is a trait \
                         of type constructors",
                        t.name
                    ),
                };
                self.error(Code::KindMismatch, message, r.span);
            }
            if !constructor {
                continue;
            }
            if !t.params.is_empty() {
                let params: Vec<String> = t.params.iter().map(|p| resolve(*p)).collect();
                let message = format!(
                    "a trait of type constructors has no type parameters: '{}({})'",
                    t.name,
                    params.join(", ")
                );
                self.error(Code::InvalidTraitDeclaration, message, t.name_span);
            }
            for m in &t.methods {
                if let Some(param) = m.params.first()
                    && writes_self(m)
                    && param.ty.is_none()
                {
                    self.error(
                        Code::InvalidTraitDeclaration,
                        "a trait of type constructors names its parameters: write `xs: Self(a)` \
                         instead of `self`",
                        param.pattern.span,
                    );
                }
            }
        }
    }

    /// Refuse every cycle among the supertraits of the module's traits
    /// (`trait A: B`, `trait B: A`, or `trait A: A`), once per cycle, at
    /// its first trait, with its path. (A trait of another module is
    /// declared before this one's: a cycle is the module's own.)
    pub(super) fn refuse_supertrait_cycles(&mut self, decls: &[Decl]) {
        let traits: Vec<&TraitDecl> = (decls.iter())
            .filter_map(|d| match d {
                Decl::Trait(t) => Some(t),
                _ => None,
            })
            .collect();
        let index: HashMap<TraitKey, usize> = (traits.iter().enumerate())
            .map(|(i, t)| (self.own_trait(t.name), i))
            .collect();
        // (Each edge with the place its supertrait is written.)
        let edges: Vec<Vec<(usize, Span)>> = (traits.iter())
            .map(|t| {
                (t.supertraits.iter())
                    .filter_map(|r| {
                        let sup = self.named_trait(r.res, r.name)?;
                        Some((*index.get(&sup)?, r.span))
                    })
                    .collect()
            })
            .collect();
        let next: Vec<Vec<usize>> = (edges.iter())
            .map(|e| e.iter().map(|(to, _)| *to).collect())
            .collect();
        let nodes: Vec<usize> = (0..traits.len()).collect();
        let mut rings: Vec<Vec<usize>> = super::order::strong_parts(&nodes, &next)
            .into_iter()
            .filter(|part| super::order::is_ring(part, &next))
            .collect();
        for ring in &mut rings {
            ring.sort_unstable();
        }
        rings.sort_unstable();
        for ring in rings {
            // The shortest way from the ring's first trait back to it, at
            // the place its first supertrait is written.
            let start = ring[0];
            let next = |node: usize| {
                edges[node]
                    .iter()
                    .filter(|(to, _)| ring.contains(to))
                    .copied()
            };
            let way = super::order::way_to(next, start, start);
            let Some(&(_, at)) = way.first() else {
                continue;
            };
            let shown: Vec<String> = (std::iter::once(start).chain(way.iter().map(|s| s.0)))
                .map(|i| traits[i].name.to_string())
                .collect();
            self.error(
                Code::InvalidTraitDeclaration,
                format!(
                    "trait '{}' is its own supertrait: {}",
                    traits[start].name,
                    shown.join(" -> ")
                ),
                at,
            );
        }
    }

    /// Report each supertrait of `t`, and each bound of its methods (with a
    /// body or without), written with another number of type arguments
    /// than its trait has parameters (`trait Bad: Holds(Int, String)` for
    /// `trait Holds(a)`).
    pub(super) fn check_trait_arity(&mut self, t: &TraitDecl) {
        for m in &t.methods {
            for wc in &m.where_clauses {
                if let Some(tr) = (self.named_trait(wc.trait_res, wc.trait_name))
                    .filter(|tr| self.tables.traits.contains_key(tr))
                {
                    self.trait_args_fit(
                        tr,
                        (wc.trait_module, wc.trait_name),
                        wc.trait_args.len(),
                        (m.span, false),
                    );
                }
            }
        }
        let own: std::collections::HashSet<Symbol> = t.params.iter().copied().collect();
        for r in &t.supertraits {
            let Some(sup) = (self.named_trait(r.res, r.name))
                .filter(|sup| self.tables.traits.contains_key(sup))
            else {
                continue;
            };
            self.trait_args_fit(sup, (r.module, r.name), r.args.len(), (r.span, false));
            // (A supertrait's arguments are types and the trait's own
            // parameters: what else they wrote was read as no type at all,
            // which every impl's type then met.)
            for arg in &r.args {
                let mut parts = Vec::new();
                no_supertrait_parts(arg, &own, &mut parts);
                for NoTypePart { what, at: span, .. } in parts {
                    let message = match what.as_str() {
                        "'Never'" => super::typeexpr::NEVER_ELSEWHERE.to_string(),
                        _ => format!(
                            "{what} is no argument of a supertrait: write a type or one of the \
                             parameters of '{}'",
                            t.name
                        ),
                    };
                    self.error(Code::InvalidTypeAnnotation, message, span);
                }
            }
        }
    }

    /// Shared trait-registration body. Runs for both user-source decls
    /// (after the redefinition guard in `register_trait_decl_user`) and
    /// built-in synthetic decls (via `builtin_trait_decls`).
    pub(super) fn register_trait_decl_inner(&mut self, t: &TraitDecl) {
        let key = self.own_trait(t.name);
        let constructor = self.constructor_traits.contains(&key);
        // The supertraits. A trait name that names no trait is reported here, unless the resolver
        // reported it.
        let mut supertraits: Vec<(TraitKey, Vec<TypeExpr>)> = Vec::new();
        for r in &t.supertraits {
            match self.named_trait(r.res, r.name) {
                Some(sup) => supertraits.push((sup, r.args.clone())),
                None if r.res == Some(crate::defs::Res::Error) => {}
                None => self.unknown_trait(
                    format!(
                        "trait '{}' lists unknown supertrait '{}'",
                        t.name,
                        Qualifier::written(r.module, r.name)
                    ),
                    (r.module, r.name),
                    r.res,
                    r.span,
                ),
            }
        }
        // A method name written twice in a trait declaration is an
        // error, one per duplicate: the two would otherwise disagree
        // (the first wins a method lookup, the second the HashMap-based
        // bookkeeping like `default_method_bodies`).
        {
            let mut seen: std::collections::HashSet<Symbol> = std::collections::HashSet::new();
            for m in &t.methods {
                if !seen.insert(m.name) {
                    self.error(
                        Code::DuplicateDeclaration,
                        format!("duplicate method '{}' in trait '{}'", m.name, t.name),
                        m.span,
                    );
                }
            }
        }

        let private_to = (!t.is_pub).then_some((self.module, self.module_name));

        let self_var = self.fresh_var();
        // Allocate a fresh TyVar for each trait-level parameter. These
        // are in scope across every method signature — writing
        // `trait TryInto(b) { fn try_into(self) -> Result(b, Error) }`
        // makes `b` resolve to the same TyVar in the method.
        let trait_param_vars: Vec<(Symbol, Type)> =
            t.params.iter().map(|p| (*p, self.fresh_var())).collect();
        let param_var_ids: Vec<TyVar> = trait_param_vars
            .iter()
            .map(|(_, ty)| match ty {
                Type::Var(v) => *v,
                _ => unreachable!("fresh_var always returns Type::Var"),
            })
            .collect();
        let Type::Var(self_var_id) = self_var else {
            unreachable!("fresh_var always returns Type::Var")
        };
        let self_sym = intern("Self");
        let mut var_names: Vec<(TyVar, Symbol)> = vec![(self_var_id, self_sym)];
        if constructor {
            self.constructor_vars.insert(self_var_id);
            self.tables.constructor_names.insert(self_var_id, self_sym);
        }
        var_names.extend(param_var_ids.iter().copied().zip(t.params.iter().copied()));
        // (The variables of `var_names` and the trait's parameters, in
        // sets: a trait may have many parameters, which each method's
        // annotations would be compared with one by one.)
        let mut known_vars: std::collections::HashSet<TyVar> =
            var_names.iter().map(|(v, _)| *v).collect();
        let param_var_set: std::collections::HashSet<TyVar> =
            param_var_ids.iter().copied().collect();
        // A trait declares complete signatures: each parameter but `self`
        // is annotated, and a method without a return type returns `()`.
        // An impl's method has the declared type whatever the impl
        // writes, and a default body is checked against it.
        let mut methods: Vec<(Symbol, Type)> = Vec::with_capacity(t.methods.len());
        let mut receivers: std::collections::HashSet<Symbol> = std::collections::HashSet::new();
        let mut method_bounds: HashMap<Symbol, Vec<Pred>> = HashMap::new();
        for m in &t.methods {
            if writes_self(m) {
                receivers.insert(m.name);
            }
            let mut param_map = HashMap::new();
            param_map.insert(self_sym, self_var.clone());
            for (name, ty) in &trait_param_vars {
                param_map.insert(*name, ty.clone());
            }
            // (A default method of more parameters and bounds than a
            // function has does not run; a method without a body is
            // refused in the impls that write it.)
            if !m.is_signature_only {
                self.refuse_past_bounds(m, m.params.len(), self.written_bounds(m));
            }
            // (A default body's names are checked with the body; a
            // method without one names its parameters once all the same.)
            if m.is_signature_only {
                self.check_duplicate_bindings(m.params.iter().map(|p| &p.pattern));
            }
            let applied = self.check_signature_kinds(m);
            let outer_signature = std::mem::replace(&mut self.resolving_signature, true);
            let mut param_types = Vec::new();
            for param in &m.params {
                let ty = match param.kind {
                    ParamKind::Type => {
                        let name = match &param.pattern.kind {
                            PatternKind::Ident(n) => *n,
                            _ => {
                                unreachable!("parser guarantees `type` params use an Ident pattern")
                            }
                        };
                        let var = self.type_param_var(&mut param_map, name, param.pattern.span);
                        if let Type::Var(v) = var {
                            self.valued_vars.insert(v);
                        }
                        Type::type_of(var)
                    }
                    ParamKind::Data => {
                        if let Some(te) = &param.ty {
                            self.resolve_type_expr(te, &mut param_map)
                        } else if matches!(&param.pattern.kind,
                            PatternKind::Ident(n) if *n == intern("self"))
                        {
                            // Bare `self` is `Self`.
                            self_var.clone()
                        } else {
                            let what = match &param.pattern.kind {
                                PatternKind::Ident(n) => format!("parameter '{n}'"),
                                _ => "a parameter".to_string(),
                            };
                            self.errors.push(
                                Diagnostic::error(
                                    Code::InvalidTraitDeclaration,
                                    param.pattern.span,
                                    format!(
                                        "{what} of trait method '{}.{}' has no type annotation",
                                        t.name, m.name
                                    ),
                                )
                                .with_help(
                                    "a trait declares complete signatures: annotate each \
                                     parameter but `self` (`other: Self`, `x: Int`, `x: a`)",
                                ),
                            );
                            Type::Error
                        }
                    }
                };
                param_types.push(ty);
            }
            let ret_type = match &m.return_type {
                Some(te) => self.resolve_type_expr(te, &mut param_map),
                None => Type::Unit,
            };
            self.resolving_signature = outer_signature;
            self.remember_constructor_labels(applied, &param_map);
            // The type variables the method's annotations introduce.
            let mut own: Vec<(TyVar, Symbol)> = param_map
                .iter()
                .filter_map(|(name, ty)| match ty {
                    Type::Var(v) if !known_vars.contains(v) => Some((*v, *name)),
                    _ => None,
                })
                .collect();
            own.sort_by_key(|(v, _)| *v);
            known_vars.extend(own.iter().map(|(v, _)| *v));
            var_names.extend(own);
            // The method's own bounds. (An unknown trait in one is
            // reported here; another number of trait arguments once every
            // trait of the module is declared, `check_trait_arity`.)
            let mut bounds: Vec<Pred> = Vec::new();
            for wc in &m.where_clauses {
                // (A trait method's bound on a variable its signature
                // does not write, or on a type, is an error, as a
                // function's is, with a body or without.)
                if !param_map.contains_key(&wc.type_param) {
                    self.where_not_introduced(m, wc.type_param, wc.trait_name, None);
                    continue;
                }
                // (A trait of the module declared further down is known
                // here as one declared above: the order of declarations
                // does not matter.)
                let bound = self
                    .named_trait(wc.trait_res, wc.trait_name)
                    .filter(|bound| {
                        self.tables.traits.contains_key(bound)
                            || *bound == key
                            || self.own_traits.values().any(|own| own == bound)
                    });
                if bound.is_none() && wc.trait_res != Some(crate::defs::Res::Error) {
                    self.unknown_bound(wc);
                }
                let (Some(Type::Var(tv)), Some(bound)) =
                    (param_map.get(&wc.type_param).cloned(), bound)
                else {
                    continue;
                };
                if !self.bound_fits_kind(
                    &Type::Var(tv),
                    (wc.type_param, true),
                    bound,
                    wc.trait_name_span,
                ) {
                    continue;
                }
                let args: Vec<Type> = wc
                    .trait_args
                    .iter()
                    .map(|te| self.resolve_type_expr(te, &mut param_map))
                    .collect();
                if bound.is_builtin("Decode") {
                    (self.bound_methods).insert(tv, intern(&format!("{}.{}", t.name, m.name)));
                }
                bounds.push(Pred::bound(tv, bound, args));
            }
            // A type variable of the method's result that no parameter
            // has and a bound names: as of a function's
            // (`register_fn_decl`), which impl the bound means would be
            // each caller's to choose.
            let result_only = super::declare_fns::return_only(&param_types, &ret_type);
            let mut written: Vec<(TyVar, Symbol)> = (param_map.iter())
                .filter_map(|(name, ty)| match ty {
                    Type::Var(v) if *v != self_var_id && !param_var_set.contains(v) => {
                        Some((*v, *name))
                    }
                    _ => None,
                })
                .filter(|(v, _)| result_only.contains(v))
                .filter(|(v, _)| bounds.iter().any(|pred| pred.mentions(*v)))
                .collect();
            written.sort_by_key(|(v, _)| *v);
            for (_, name) in written {
                self.return_only_variable(name, m.span);
            }
            if !bounds.is_empty() {
                method_bounds.insert(m.name, bounds);
            }
            methods.push((m.name, Type::Fun(param_types, Box::new(ret_type))));
        }

        // Collect default-bodied methods. Methods whose `is_signature_only`
        // flag is false carry a real (non-placeholder) body and are eligible
        // to be cloned into impls that omit them.
        let default_method_bodies: HashMap<Symbol, FnDecl> = t
            .methods
            .iter()
            .filter(|m| !m.is_signature_only)
            .map(|m| (m.name, (*m).clone()))
            .collect();

        // Trait-level where bounds on params, with their trait arguments
        // (`where k: Conv(Int)`), written with the trait's parameters.
        let mut param_names: HashMap<Symbol, Type> = trait_param_vars.iter().cloned().collect();
        let param_where_clauses: Vec<(Symbol, TraitKey, Vec<Type>)> = t
            .param_where_clauses
            .iter()
            .filter_map(|wc| {
                let Some(bound) = self.named_trait(wc.trait_res, wc.trait_name) else {
                    if wc.trait_res != Some(crate::defs::Res::Error) {
                        self.unknown_bound(wc);
                    }
                    return None;
                };
                let args: Vec<Type> = (wc.trait_args.iter())
                    .map(|te| self.resolve_type_expr(te, &mut param_names))
                    .collect();
                Some((wc.type_param, bound, args))
            })
            .collect();

        let supertrait_names: Vec<TraitKey> = supertraits.iter().map(|(s, _)| *s).collect();
        let supertrait_args = self.resolve_supertrait_args(&supertraits, &trait_param_vars);

        self.tables.traits.insert(
            key,
            TraitInfo {
                params: t.params.clone(),
                param_var_ids,
                supertraits: supertrait_names,
                supertrait_args,
                param_where_clauses,
                methods,
                receivers,
                method_bounds,
                self_var: self_var_id,
                constructor,
                var_names,
                default_method_bodies,
                private_to,
                builtin_needs: HashMap::new(),
                via_needs: HashMap::new(),
            },
        );
    }

    /// The arguments of each supertrait in `supertraits`, read as types
    /// are (`resolve_type_expr`), with the trait's parameters
    /// `trait_param_vars`, and what is wrong in them reported as it is in
    /// any type (`Carry(Int(b))`, `Carry(Tuple)`). An argument that is no
    /// type at all (`Self`, a name that is neither a type nor a
    /// parameter) is reported in the words for a supertrait's argument
    /// (`check_trait_arity`), not here, and is no type.
    fn resolve_supertrait_args(
        &mut self,
        supertraits: &[(TraitKey, Vec<TypeExpr>)],
        trait_param_vars: &[(Symbol, Type)],
    ) -> Vec<Vec<Type>> {
        if supertraits.iter().all(|(_, args)| args.is_empty()) {
            return vec![Vec::new(); supertraits.len()];
        }
        let params: std::collections::HashSet<Symbol> =
            trait_param_vars.iter().map(|(p, _)| *p).collect();
        let mut names: HashMap<Symbol, Type> = trait_param_vars.iter().cloned().collect();
        let resolved: Vec<Vec<Type>> = (supertraits.iter())
            .map(|(_, args)| {
                (args.iter())
                    .map(|te| {
                        let reported = self.errors.len();
                        let ty = self.resolve_type_expr(te, &mut names);
                        // (What `check_trait_arity` reports in its own
                        // words is not reported again here; what else is
                        // wrong in the argument is, as in any type. An
                        // argument the resolver had nothing to say of
                        // needs no look.)
                        if self.errors.len() == reported {
                            return ty;
                        }
                        let mut hidden = Vec::new();
                        no_supertrait_parts(te, &params, &mut hidden);
                        if !hidden.is_empty() {
                            let kept: Vec<Diagnostic> = (self.errors.drain(reported..))
                                .filter(|d| !hidden.iter().any(|part| part.hides(d.span)))
                                .collect();
                            self.errors.extend(kept);
                        }
                        ty
                    })
                    .collect()
            })
            .collect();
        let no_type: HashMap<TyVar, Type> = (names.iter())
            .filter(|(name, _)| !params.contains(*name))
            .filter_map(|(_, ty)| match ty {
                Type::Var(v) => Some((*v, Type::Error)),
                _ => None,
            })
            .collect();
        if no_type.is_empty() {
            return resolved;
        }
        (resolved.into_iter())
            .map(|args| {
                (args.iter())
                    .map(|ty| crate::types::substitute_vars(ty, &no_type))
                    .collect()
            })
            .collect()
    }

    /// The signature a default method's body is checked against, once,
    /// in its trait: the method's declared type with `Self`, the trait's
    /// parameters and the method's own type variables rigid. `Self` is
    /// bounded by the trait (and so by its supertraits), and each
    /// parameter by the trait's `where` clauses: the body may use what
    /// those promise of every implementing type, and nothing else.
    pub(super) fn default_method_sig(&self, trait_name: Symbol, method: Symbol) -> Option<FnSig> {
        // (A redeclared builtin trait is rejected, not registered: it has
        // no entry.)
        let key = self.own_trait(trait_name);
        let info = self.tables.traits.get(&key)?;
        let (_, Type::Fun(params, ret)) = info.methods.iter().find(|(n, _)| *n == method)? else {
            return None;
        };
        let rigid: Vec<RigidId> = info
            .var_names
            .iter()
            .map(|(var, name)| RigidId {
                var: *var,
                name: *name,
            })
            .collect();
        // `Self` implements the trait, at the trait's own parameters.
        let own_args = info.param_var_ids.iter().map(|v| Type::Var(*v)).collect();
        let mut bounds = vec![Pred::bound(info.self_var, key, own_args)];
        for (param, tr, args) in &info.param_where_clauses {
            if let Some(i) = info.params.iter().position(|p| p == param) {
                bounds.push(Pred::bound(info.param_var_ids[i], *tr, args.clone()));
            }
        }
        bounds.extend(
            info.method_bounds
                .get(&method)
                .into_iter()
                .flatten()
                .cloned(),
        );
        Some(FnSig {
            params: params.iter().map(|t| rigidify(t, &rigid)).collect(),
            ret: rigidify(ret, &rigid),
            names: rigid.iter().map(|r| (r.name, Type::Rigid(*r))).collect(),
            rigid,
            bounds,
            complete: true,
        })
    }

    // ── Register trait implementations ──────────────────────────────

    /// Reject every hand-written impl of `Equal`, `Compare` or `Hash` and
    /// drop it from `decls`. These traits are sealed: every type has
    /// them by its structure, and `==` / `<` never dispatch to an impl,
    /// so a hand-written one could only disagree with them.
    pub(super) fn reject_sealed_trait_impls(&mut self, decls: &mut Vec<Decl>) {
        let mut errors = Vec::new();
        decls.retain(|decl| match decl {
            Decl::TraitImpl(ti)
                if self.impl_trait(ti).is_some_and(|t| {
                    crate::defs::SEALED_TRAITS.iter().any(|n| t.is_builtin(n))
                }) =>
            {
                errors.push((ti.trait_name, ti.span));
                false
            }
            _ => true,
        });
        for (trait_name, span) in errors {
            let text = if resolve(trait_name) == "Number" {
                let message = "trait 'Number' cannot be implemented by hand: it is the \
                               types arithmetic is on, Int and Float";
                (message.to_string(), None)
            } else {
                let message = format!(
                    "trait '{trait_name}' cannot be implemented by hand: it is derived \
                     structurally for every type whose fields support it — remove this \
                     impl; Equal, Compare and Hash are derived"
                );
                let help = "to compare, order or hash by something else (a key, a \
                            normalised value), see \"Equality and order idioms\" in \
                            docs/language/traits.md";
                (message, Some(help.to_string()))
            };
            self.error_help(Code::InvalidTraitImpl, text, span);
        }
    }

    /// Whether the impl `ti`, of a trait for the type `target_type`, is
    /// written where an impl may be: in the module that declares its
    /// trait or in the module that declares its type. If not, that is
    /// reported, with the modules it may be written in.
    ///
    /// A builtin trait or type is declared in no module: an impl of
    /// `Display` goes with its type, an impl for `Int` with its trait.
    /// The entries of one REPL session count as one module: each is run
    /// to its end before the next is read.
    ///
    /// What this gives: no two modules can each write the impl, and the
    /// impl's module is initialised before the impl is called from
    /// another module. Why, for the impl of trait `T` for type `Y`,
    /// written in module `I` (`T`'s or `Y`'s):
    ///
    /// - A call that names the impl where it is written (`T.m(y)` with
    ///   `y: Y`), in a module `X`: `X` has `T` and `Y` in its
    ///   types. A type comes into a module's types only through what
    ///   the module imports, and a method of `T` is selected only where
    ///   `T`'s module is imported, directly or through imports
    ///   (`method_entry`). So `X` imports `I`, or is `I`.
    /// - A call decided where the code runs (`T.m(x)` with `x: a where
    ///   a: T`, a default method, the formatter for `Display`), in a
    ///   module that need not import `Y`'s module. If `I` is `T`'s
    ///   module, the calling code names `T`, so its module imports `I`,
    ///   or is `I`. If `I` is `Y`'s module, the call has a value of
    ///   `Y` in hand: one exists only once code of `Y`'s module made
    ///   it, or code of a module that imports it; in the second case
    ///   `I` is complete.
    /// - What is left is `I` calling its own impl, or handing a value
    ///   to code outside that does, while `I` is initialised: the order
    ///   of one module's `let`s, which `init_order` decides (a function
    ///   of another module that is named reaches every impl `I` writes
    ///   for traits it does not declare).
    fn impl_in_its_module(&mut self, ti: &TraitImpl, target_type: TypeRef) -> bool {
        if self.impl_is_here(ti, target_type) {
            return true;
        }
        let Some(defs) = self.defs.clone() else {
            return true;
        };
        let Some(tr) = self.impl_trait(ti) else {
            return true;
        };
        // (An alias by the type it names, `shapes.Box(String)`: the
        // module declares the alias, not the type.)
        let ty = match ti.target_type == target_type.name {
            true => self.impl_target_name(ti, target_type),
            false => {
                self.enter_level();
                let written = self.impl_written_args(ti, false);
                let head = (written.head.as_ref()).filter(|head| self.is_instance(head));
                let ty = match head {
                    Some(head) => self.show_type(&self.with_names(head, &written.names)),
                    None => self.show_type(&Type::Generic(target_type, Vec::new())),
                };
                self.exit_level();
                ty
            }
        };
        let of_trait = defs.get(tr.id.0).module;
        let of_type = defs.get(target_type.id.0).module;
        let named = |module: crate::defs::ModuleId| {
            (!module.is_builtin()).then(|| {
                self.tables
                    .module_names
                    .get(&module)
                    .map_or_else(|| "?".to_string(), |name| resolve(*name))
            })
        };
        let tr = self.show_trait(tr);
        let place = match (named(of_trait), named(of_type)) {
            (Some(t), Some(y)) if t == y => {
                format!("it may be written in module '{t}', which declares both")
            }
            (Some(t), Some(y)) => format!(
                "it may be written in module '{t}', which declares the trait, \
                 or in module '{y}', which declares the type"
            ),
            (Some(t), None) => {
                format!("it may be written in module '{t}', which declares the trait")
            }
            (None, Some(y)) => {
                format!("it may be written in module '{y}', which declares the type")
            }
            (None, None) => "both are builtin, so no module may write it".to_string(),
        };
        self.error(
            Code::ImplElsewhere,
            format!(
                "the impl of trait '{tr}' for type '{ty}' is written in module '{}', which \
                 declares neither the trait nor the type; {place}",
                resolve(self.module_name),
            ),
            ti.span,
        );
        false
    }

    /// Whether both the trait `tr` and the type `ty` are builtin.
    fn trait_and_type_are_builtin(&self, tr: TraitKey, ty: TypeRef) -> bool {
        self.defs.as_ref().is_some_and(|defs| {
            defs.get(tr.id.0).module.is_builtin() && defs.get(ty.id.0).module.is_builtin()
        })
    }

    /// The trait the impl `ti` implements, as messages name it: as a
    /// program writes it, a trait of another module with its module
    /// (`json.Encode`, `traits.Area`, whatever the impl wrote).
    fn impl_trait_name(&self, ti: &TraitImpl) -> String {
        self.impl_trait(ti)
            .map_or_else(|| resolve(ti.trait_name), |tr| self.show_trait(tr))
    }

    /// The trait of the impl `ti` with the arguments it writes
    /// (`Conv(Int)`), as a header a help writes names it.
    fn impl_trait_written(&self, ti: &TraitImpl) -> String {
        // (A `_` trait argument is no type: the trait's parameter in its
        // place, by a name the header does not use, as the arity help
        // writes `Q(t)`.)
        let params: Vec<Symbol> = (self.impl_trait(ti))
            .and_then(|tr| self.tables.traits.get(&tr))
            .map_or_else(Vec::new, |info| info.params.clone());
        let taken = |name: &str| ti.target_param_names.iter().any(|p| resolve(*p) == name);
        let mut spare = ('a'..='z')
            .map(|c| c.to_string())
            .filter(|name| !taken(name));
        let args: Vec<String> = (ti.trait_args.iter().enumerate())
            .map(|(i, arg)| match is_hole(arg) {
                true => match params.get(i).map(|p| resolve(*p)) {
                    Some(param) if !taken(&param) => param,
                    _ => spare.next().unwrap_or_else(|| "_".to_string()),
                },
                false => type_expr_text(arg),
            })
            .collect();
        match args.is_empty() {
            true => self.impl_trait_name(ti),
            false => format!("{}({})", self.impl_trait_name(ti), args.join(", ")),
        }
    }

    /// The target of the impl `ti`, for the type `target_type`, as
    /// messages name it: as the impl writes it (an alias of the type
    /// keeps its name), a type of another module with its module
    /// (`time.Date`, `shapes.Square`).
    fn impl_target_name(&self, ti: &TraitImpl, target_type: TypeRef) -> String {
        let head = match self.is_other_module(target_type) && ti.target_type == target_type.name {
            true => self.written_type(target_type),
            false => ti.target_type.to_string(),
        };
        // A type constructor, with its arguments (`Result(_, e)`).
        match ti.target_type_args.iter().any(is_hole) {
            true => {
                let args: Vec<String> = ti.target_type_args.iter().map(type_expr_text).collect();
                format!("{head}({})", args.join(", "))
            }
            false => head,
        }
    }

    /// The bounds of an impl's header as a use of its method `passer`
    /// (`Bx.mk`) owes them: a `json.Decode` bound's type is passed to
    /// the method, which a note names. (The method of a `json.Decode`
    /// impl is the decoder itself: `impl_asker`.)
    fn header_passed_to(header: &[Pred], tr: TraitKey, passer: Symbol) -> Vec<Pred> {
        let mut preds = header.to_vec();
        if Self::is_decode(tr) {
            return preds;
        }
        for pred in &mut preds {
            if let Pred::Trait {
                asker: Some(asker), ..
            } = pred
                && asker.passer.is_none()
            {
                asker.passer = Some(passer);
            }
        }
        preds
    }

    /// Whether the arguments after the `_` of an impl of a trait of type
    /// constructors are type variables (`trait Functor for Result(_, e)`).
    /// A type there (`Two(_, Int)`) is reported, with the header that has
    /// a variable in its place.
    fn header_rest_are_variables(&mut self, ti: &TraitImpl, trait_name: &str, head: &str) -> bool {
        let is_variable = |arg: &TypeExpr| {
            matches!(&arg.kind, TypeExprKind::Named { module: None, name, .. }
                if resolve(*name).starts_with(char::is_lowercase))
        };
        let Some(typed) = ti
            .target_type_args
            .iter()
            .skip(1)
            .find(|arg| !is_variable(arg))
        else {
            return true;
        };
        let mut fresh = ('b'..='z')
            .map(|c| c.to_string())
            .filter(|name| !ti.target_param_names.iter().any(|p| resolve(*p) == *name));
        let args: Vec<String> = std::iter::once("_".to_string())
            .chain(
                ti.target_type_args
                    .iter()
                    .skip(1)
                    .map(|arg| match is_variable(arg) {
                        true => type_expr_text(arg),
                        false => fresh.next().unwrap_or_else(|| "_".to_string()),
                    }),
            )
            .collect();
        let message = format!(
            "the type arguments after '_' in an impl of '{trait_name}' are type variables, \
             not types: '{}' is a type",
            type_expr_text(typed)
        );
        let help = format!(
            "write `trait {} for {head}({})`; a `where` on the impl may bound a variable",
            self.impl_trait_written(ti),
            args.join(", ")
        );
        self.error_help(Code::KindMismatch, (message, Some(help)), typed.span);
        false
    }

    /// Whether the header of the impl `ti` of `tr`, for the type
    /// `written`, fits the trait's kind: an impl of a trait of type
    /// constructors writes `_` for its type's first type argument
    /// (`trait Functor for Result(_, e)`), an impl of a trait of types
    /// names every type argument. What does not fit is reported.
    /// The parser's rules for an impl's target, a named type whose type
    /// variables are each written once, judged of the type an alias in
    /// the header stands for: `type Same(a) = Box((a, a))` makes `trait T
    /// for Same(a)` a header that writes `a` twice, `type F = Fn(Int) ->
    /// Int` makes `trait T for F` one for a function type. (An alias of a
    /// tuple names a `Tuple(..)` the header could write.)
    fn alias_header_refusal(&mut self, ti: &TraitImpl, written: TypeRef) -> Option<Diagnostic> {
        let info = self.tables.resolver.lookup_alias(written)?.clone();
        // (Given another number of arguments than it takes: that error.)
        let args = ti.target_type_args.len();
        if args != 0 && args != info.params.len() {
            return None;
        }
        let mut names: HashMap<Symbol, Type> = HashMap::new();
        for &name in &ti.target_param_names {
            names.insert(name, self.fresh_var());
        }
        // (The alias's own parameters stand for themselves where the
        // header writes none.)
        let mut named: Vec<(TyVar, Symbol)> = Vec::new();
        let mut mapping: HashMap<TyVar, Type> = HashMap::new();
        let reported = self.errors.len();
        for (i, (&param, &var)) in info.params.iter().zip(&info.param_var_ids).enumerate() {
            let arg = match ti.target_type_args.get(i) {
                Some(te) if is_hole(te) => continue,
                Some(te) => self.resolve_type_expr(te, &mut names),
                None if ti.target_type_args.is_empty() => {
                    let (ty, fresh) = self.fresh_tv();
                    named.push((fresh, param));
                    ty
                }
                None => continue,
            };
            mapping.insert(var, arg);
        }
        self.errors.truncate(reported);
        for (name, ty) in &names {
            if let Type::Var(var) = ty {
                named.push((*var, *name));
            }
        }
        let expanded = crate::types::canonical::canonicalize(
            &self.tables.resolver,
            &substitute_vars(&info.target, &mapping),
        );
        let note = format!(
            "'{}' is an alias of `{}`",
            impl_target_written(ti),
            self.show_type(&self.with_names(&expanded, &named))
        );
        let span = Span {
            start: ti.target_type_span.start,
            ..ti.header_span
        };
        if matches!(expanded, Type::Fun(..)) {
            let message = crate::ast::IMPL_TARGET_NOT_NAMED;
            return Some(Diagnostic::error(Code::InvalidTraitImpl, span, message).with_note(note));
        }
        let mut count: HashMap<TyVar, usize> = HashMap::new();
        expanded.each(&mut |t| {
            if let Type::Var(var) = t {
                *count.entry(*var).or_default() += 1;
            }
        });
        let (_, twice) = (named.iter()).find(|(var, _)| count.get(var).is_some_and(|n| *n > 1))?;
        let message = crate::ast::binder_written_twice(*twice);
        Some(Diagnostic::error(Code::InvalidTraitImpl, span, message).with_note(note))
    }

    fn impl_header_fits(&mut self, ti: &TraitImpl, tr: TraitKey, written: TypeRef) -> bool {
        // A type variable of the target is a type: one written applied
        // (`Box(m(Int))`) fits no type.
        let mut applied: Vec<Symbol> = Vec::new();
        for arg in &ti.target_type_args {
            arg.each_type_var(&mut |name, at, is_applied| {
                if is_applied && !applied.contains(&name) {
                    applied.push(name);
                    let message = format!(
                        "type variable '{name}' of the impl for '{}' is written with a type \
                         argument: the type variables of an impl's target are types",
                        ti.target_type
                    );
                    self.error(Code::KindMismatch, message, at);
                }
            });
        }
        if !applied.is_empty() {
            return false;
        }
        if let Some(refusal) = self.alias_header_refusal(ti, written) {
            self.errors.push(refusal);
            return false;
        }
        let holes: Vec<usize> = (ti.target_type_args.iter().enumerate())
            .filter(|(_, arg)| is_hole(arg))
            .map(|(i, _)| i)
            .collect();
        // (The trait's name for a message is made where one is written:
        // made for every impl, it looked at every trait of the session for
        // one of the same name, and n modules with an impl each took time
        // n squared.)
        let head = resolve(ti.target_type);
        let arity = (self.type_arity(written))
            .or_else(|| builtin_type_name(written).and_then(builtin_arity));
        // (A type of no type arguments is no constructor, whatever the
        // trait: `trait Greet for Int(_)` as `trait Functor for Int(_)`.)
        let constructor = self.is_constructor_trait(tr);
        if arity == Some(0) && (constructor || !holes.is_empty()) {
            let message =
                format!("type '{head}' takes no type arguments, so it is not a type constructor");
            self.error(Code::KindMismatch, message, ti.header_span);
            return false;
        }
        // Another number of type arguments than the type takes, in the one
        // form (`W(_)` for a trait of type constructors): no impl, so its
        // uses owe no second error.
        if let Some(expected) = arity
            && !ti.target_type_args.is_empty()
            && expected != ti.target_type_args.len()
        {
            let message = match constructor {
                true => self.constructor_arguments_message(written),
                false => self.type_arguments_message(written),
            };
            let span = Span {
                start: ti.target_type_span.start,
                ..ti.header_span
            };
            self.error(Code::ArityMismatch, message, span);
            return false;
        }
        if !constructor {
            // (`trait Q for Box()`: the parser refused the empty
            // parentheses, which is the one error; the header then ends
            // behind them, not at the type's name.)
            let empty_parens = ti.header_span.end > ti.target_type_span.end;
            if ti.target_type_args.is_empty() && empty_parens {
                return false;
            }
            if ti.target_type_args.is_empty() {
                let shown = Qualifier::written(ti.target_module, ti.target_type);
                return !self.bare_generic(&shown, written, ti.target_type_span);
            }
            if holes.is_empty() {
                return true;
            }
            let trait_name = self.impl_trait_name(ti);
            // Each `_` a name the header does not use yet.
            let mut letters = ('a'..='z')
                .map(|c| c.to_string())
                .filter(|name| !ti.target_param_names.iter().any(|p| resolve(*p) == *name));
            let args: Vec<String> = (ti.target_type_args.iter())
                .map(|arg| match is_hole(arg) {
                    true => letters.next().unwrap_or_else(|| "_".to_string()),
                    false => type_expr_text(arg),
                })
                .collect();
            let message = format!(
                "trait '{trait_name}' is for types, not type constructors: name every type argument"
            );
            let help = format!(
                "write `trait {} for {head}({})`",
                self.impl_trait_written(ti),
                args.join(", ")
            );
            self.error_help(Code::KindMismatch, (message, Some(help)), ti.header_span);
            return false;
        }
        let trait_name = self.impl_trait_name(ti);
        // An alias stands for a type constructor only where it renames
        // one (`type B(a) = Box(List(a))` is no constructor of `a`): no
        // impl, so its methods owe no second error.
        if holes.as_slice() == [0]
            && let Some(target) = self.alias_no_constructor(written)
        {
            let message = format!(
                "'{head}' is an alias of `{target}`, which no type constructor stands for: an \
                 impl for a type constructor names one, or an alias that renames one, its \
                 first parameter the constructor's first type argument (`type Opt(a) = \
                 Option(a)`)"
            );
            self.error(Code::KindMismatch, message, ti.header_span);
            return false;
        }
        match holes.as_slice() {
            [0] => self.header_rest_are_variables(ti, &trait_name, &head),
            // No `_`, or one more after the first: the header with `_`
            // first and names after it.
            [] | [0, ..] => {
                // The header with `_` first: the arguments it writes after
                // the first (a name for a second `_`), else the type's
                // parameters.
                let mut fresh = ('b'..='z')
                    .map(|c| c.to_string())
                    .filter(|name| !ti.target_param_names.iter().any(|p| resolve(*p) == *name));
                let rest: Vec<String> = match ti.target_type_args.split_first() {
                    Some((_, rest)) => (rest.iter())
                        .map(|arg| match is_hole(arg) {
                            true => fresh.next().unwrap_or_else(|| "_".to_string()),
                            false => type_expr_text(arg),
                        })
                        .collect(),
                    None => {
                        let declared: Vec<String> = (self.tables.enums.get(&written))
                            .map(|e| e.params.iter().skip(1).map(|p| resolve(*p)).collect())
                            .unwrap_or_default();
                        let mut letters = ('b'..='z').map(|c| c.to_string());
                        (1..arity.unwrap_or(1))
                            .map(|i| match declared.get(i - 1) {
                                Some(name) => name.clone(),
                                None => letters.next().unwrap_or_else(|| "_".to_string()),
                            })
                            .collect()
                    }
                };
                let args: Vec<String> = std::iter::once("_".to_string()).chain(rest).collect();
                let message = format!(
                    "trait '{trait_name}' is for type constructors: its impl writes '_' for the \
                     first type argument"
                );
                let help = format!(
                    "write `trait {} for {head}({})`",
                    self.impl_trait_written(ti),
                    args.join(", ")
                );
                self.error_help(Code::KindMismatch, (message, Some(help)), ti.header_span);
                false
            }
            _ => {
                let message = format!(
                    "'_' must be the first type argument of '{head}': a type constructor stands \
                     for its first type argument"
                );
                let help = match builtin_type_name(written) {
                    Some("Result") => Some(format!(
                        "to change the error of a Result, use `{}`",
                        self.written_builtin("result.map_err")
                    )),
                    Some(_) => None,
                    None => Some(format!(
                        "to map another argument of '{head}', declare it first in '{head}'"
                    )),
                };
                self.error_help(Code::KindMismatch, (message, help), ti.header_span);
                false
            }
        }
    }

    /// Whether the impl `ti`, for the type `target_type`, is written
    /// where it may be: in the module of its trait or of its type (the
    /// rule `impl_in_its_module` reports). An impl elsewhere is that
    /// error; it is registered all the same, so its callers are not
    /// refused too, but it decides no structural trait
    /// (`settle_structural_traits`).
    pub(super) fn impl_is_here(&self, ti: &TraitImpl, target_type: TypeRef) -> bool {
        let Some(defs) = &self.defs else {
            return true;
        };
        // An unknown trait is reported elsewhere.
        let Some(tr) = self.impl_trait(ti) else {
            return true;
        };
        let here = |module: crate::defs::ModuleId| {
            module == self.module || (self.is_cell && self.cells.contains(&module))
        };
        here(defs.get(tr.id.0).module) || here(defs.get(target_type.id.0).module)
    }

    /// Refuse `ti`, a REPL entry's `json.Decode` impl with a `where`
    /// clause for `target_type`, a type an earlier entry declared:
    /// what an earlier entry checked decodes the type without the
    /// clause, and nothing checks that again (the impl would run where
    /// the clause does not hold). A module that declares both, imported,
    /// is checked whole. Whether it is refused.
    fn decode_impl_after_its_type(
        &mut self,
        ti: &TraitImpl,
        target_type: TypeRef,
        trait_key: TraitKey,
    ) -> bool {
        let earlier = self.is_cell
            && (self.defs.as_ref())
                .is_some_and(|defs| defs.get(target_type.id.0).module != self.module);
        if !earlier || !trait_key.is_builtin("Decode") || ti.where_clauses.is_empty() {
            return false;
        }
        let ty = Qualifier::written(ti.target_module, ti.target_type);
        let message = format!(
            "a `{}` impl with a `where` clause cannot be entered after its type: `{ty}` is \
             declared in an earlier entry, where it is decoded without the clause",
            self.written_builtin("json.Decode")
        );
        let help = "declare the type and its impl in a module of their own, and import \
                    it: an entry holds one declaration";
        self.errors.push(
            Diagnostic::error(Code::InvalidTraitImpl, ti.header_span, message).with_help(help),
        );
        true
    }

    /// Register the impl `ti`: its methods for its type, with the types
    /// its trait declares, and what its bodies are checked against. (One
    /// level deep, as every declaration: its variables are a
    /// declaration's, not an outer value's.)
    pub(super) fn register_trait_impl(&mut self, ti: &TraitImpl) {
        self.enter_level();
        self.declare_trait_impl(ti);
        self.exit_level();
    }

    fn declare_trait_impl(&mut self, ti: &TraitImpl) {
        let Some((written, target_type, trait_key)) = self.impl_head(ti) else {
            return;
        };
        if self.decode_impl_after_its_type(ti, target_type, trait_key) {
            return;
        }
        let args_key = self.impl_args_key_of(ti);
        let impl_key = (trait_key, target_type, args_key);

        // Coherence check: one impl for a trait, a type and its trait
        // arguments: two whose trait arguments could be one are two impls
        // one use could mean.
        // An impl whose trait arguments name an unknown type is that
        // error and no impl.
        let header = self.impl_written_args(ti, false);
        if header.args.iter().any(Type::holds_error) {
            self.impl_written_args(ti, true);
            self.duplicated_impls.insert((trait_key, target_type));
            return;
        }
        // A builtin trait's impl for a builtin type is no module's to
        // write, though silt has one (`trait Functor for List(_)`): that
        // is the error, not a duplicate of silt's, nor any other of the
        // impl (nothing makes it one a module may write).
        if self.trait_and_type_are_builtin(trait_key, target_type)
            && !self.impl_in_its_module(ti, target_type)
        {
            return;
        }
        if Self::reached_at_any_depth(trait_key)
            && !trait_key.is_builtin("Decode")
            && let Some(head) = (header.head.as_ref()).filter(|head| self.is_instance(head))
        {
            self.instance_impl_reached_by_type(ti, trait_key, target_type, head, &header);
            self.duplicated_impls.insert((trait_key, target_type));
            return;
        }
        let met = self.impl_met(ti, trait_key, target_type, args_key);
        if let Some(met) = met {
            self.duplicate_impl(ti, trait_key, target_type, args_key, met);
            self.duplicated_impls.insert((trait_key, target_type));
            return;
        }
        (self.impl_written).insert(impl_key, header);
        if self
            .tables
            .trait_impl_set
            .contains(&(trait_key, target_type))
            && self.tables.impl_args_of(trait_key, target_type).is_empty()
        {
            // A builtin type is stamped with the structural traits it
            // has: that is no impl. (Where an impl of one may be
            // written is `impl_in_its_module`'s to say.)
            let structural_method = (crate::defs::STRUCTURAL_TRAITS.iter())
                .find(|name| trait_key.is_builtin(name))
                .map(|name| intern(&name.to_ascii_lowercase()));
            let stamp = structural_method.is_some_and(|method| {
                self.tables
                    .impl_methods
                    .get(target_type, method, trait_key)
                    .is_none()
            });
            if !stamp {
                self.error(
                    Code::DuplicateDeclaration,
                    format!(
                        "duplicate implementation of trait '{}' for type '{}'",
                        self.impl_trait_name(ti),
                        self.impl_target_name(ti, target_type)
                    ),
                    ti.span,
                );
                return;
            }
        }

        // An impl written elsewhere is that error, and registered all
        // the same: the code that calls it is sound, and is not to be
        // told that the type lacks the trait. (No program with the
        // error runs.)
        self.impl_in_its_module(ti, target_type);
        // Build the impl-level parameter map. For a parameterized target
        // like `trait X for Box(a)`, each lowercase binder in
        // `target_param_names` becomes a fresh type variable that is
        // shared across every method in the impl — so `fn get(self) -> a`
        // and `fn put(self, x: a)` in the same impl refer to the SAME
        // type variable, mirroring the fn-signature convention.
        let mut impl_param_map: HashMap<Symbol, Type> = HashMap::new();
        for &param_name in &ti.target_param_names {
            impl_param_map.insert(param_name, self.fresh_var());
        }
        let self_type = self.impl_self_type(ti, written, target_type, &mut impl_param_map);
        // A variable the header writes that the type an alias in it stands
        // for drops (`a` of `Ph(a)`, `type Ph(a) = List(Int)`, in its type
        // or in a trait argument) is no variable of the impl's, as of
        // `trait Sz for List(Int)`: a `where` clause on it is not in its
        // header (`impl_where_clause`).
        let dropped = self.dropped_by_aliases(ti, &self_type, &impl_param_map);
        impl_param_map.retain(|name, _| !dropped.contains(name));
        // A decoder numbers the header's type variables (each one a name
        // the header writes) with a `u16`: an impl of more is refused,
        // and not entered.
        if impl_param_map.len() > IMPL_TYPE_VARS.1 {
            self.refuse_past_limit(impl_param_map.len(), IMPL_TYPE_VARS, ti.span);
            return;
        }

        // (The same of a trait that has `json.Decode` among its
        // supertraits, for a generic type, of the program or a builtin
        // container, over type variables (`Box(a)`, `List(a)`): its impl
        // would be a way to decode the type, of whatever `a` is, unless
        // its header asks `json.Decode` of each of them: its dictionary
        // then carries the type in full, `Box(Int)`, which the decoder
        // builds. An instance, `Box(Int)`, is the decoder's to judge
        // (`decode_impl_refusal`).)
        let undecoded: Vec<String> = (ti.target_param_names.iter())
            .filter(|param| {
                !(ti.where_clauses.iter()).any(|wc| {
                    wc.type_param == **param
                        && self
                            .named_trait(wc.trait_res, wc.trait_name)
                            .is_some_and(Self::is_decode)
                })
            })
            .map(|param| resolve(*param))
            .collect();
        if self.generic_for_decode(target_type)
            && self.implies_decode(trait_key)
            && !free_vars_in(&self.apply(&self_type)).is_empty()
            && !undecoded.is_empty()
        {
            self.refuse_undecoded_impl(ti, &undecoded);
            return;
        }

        self.tables.add_impl(impl_key);
        // Record the impl block's real span for validate_trait_impls
        // to use when reporting missing-method diagnostics.
        self.tables.trait_impl_spans.insert(impl_key, ti.span);

        // Record the impl's full self type under the canonical head key so
        // `verify_trait_obligation` can compare an obligated type's
        // positional args against the impl's — closing the alias-expansion
        // soundness hole where `trait Total for Bytes2` (with
        // `type Bytes2 = List(Int)`) satisfied a where-bound for ANY
        // `List(T)`. Overwrites are fine: coherence rejects duplicate user
        // impls above, and the one permitted overwrite (a user Display
        // impl in the place of the structural one) should win here too.
        self.tables
            .impl_self_types
            .insert(impl_key, self_type.clone());
        // The names the header gives the impl's type variables, for a
        // message about one (`validate_trait_impls`).
        let names: Vec<(TyVar, Symbol)> = (impl_param_map.iter())
            .filter_map(|(name, ty)| match self.apply(ty) {
                Type::Var(v) => Some((v, *name)),
                _ => None,
            })
            .collect();
        self.tables.impl_var_names.insert(impl_key, names.clone());
        self.impl_var_names.insert(impl_key, names);

        // Resolve impl-level where clauses (e.g. `trait X for Box(a) where
        // a: Show`) to `(TyVar, trait)` pairs against the impl_param_map.
        // These apply to every method in the impl: they are the bounds
        // in scope in each method's body (its `FnSig`), and each call of
        // a method owes them (its MethodEntry).
        //
        // Multi-trait bounds (`where a: Show + Hash`) arrive pre-flattened
        // from parse_where_clauses_opt as separate (tv, trait) entries
        // sharing a type_var, so the resolution loop handles both forms
        // with a single path.
        let mut impl_level_constraints: Vec<Pred> = Vec::new();
        let impl_trait = trait_key;
        for wc in &ti.where_clauses {
            self.impl_where_clause(
                ti,
                wc,
                impl_trait,
                target_type,
                (&mut impl_param_map, &dropped),
                &mut impl_level_constraints,
            );
        }
        self.refuse_past_limit(impl_level_constraints.len(), IMPL_BOUNDS, ti.span);
        if !impl_level_constraints.is_empty() {
            self.tables
                .impl_preds
                .insert(impl_key, impl_level_constraints.clone());
        }

        // A method of the impl whose name the trait does not declare is
        // rejected, and so is each second (and later) method of one
        // name in the impl: neither enters the method_table.
        // Validate trait_args against the trait's declared parameter
        // count. `trait Foo(a, b)` must be implemented as `trait Foo(X, Y) for T`;
        // a parameterless trait must be `trait Foo for T` (no args).
        // When the count matches and the trait declared param-level
        // where bounds, verify that each supplied arg satisfies the
        // declared bounds — concrete types are checked now via
        // `verify_trait_obligation`; unresolved tyvars are added as
        // impl-level constraints so body checking sees them.
        let trait_info_clone = self.tables.traits.get(&trait_key).cloned();
        self.check_impl_trait_args(ti, &trait_info_clone, impl_key, &mut impl_param_map);

        self.check_impl_method_names(ti, trait_key);

        // ── The methods ─────────────────────────────────────────────
        //
        // An impl's method has the type its trait declares, with the
        // impl's type for `Self` and the impl's trait arguments for the
        // trait's parameters. What the impl writes (annotations, or
        // none) must agree with it; the body is checked against it.
        //
        // In the bodies the type variables of the impl's header are
        // rigid.
        let mut rigid: Vec<RigidId> = Vec::new();
        let mut impl_names: HashMap<Symbol, Type> = HashMap::new();
        for (name, ty) in &impl_param_map {
            if let Type::Var(var) = ty {
                let id = RigidId {
                    var: *var,
                    name: *name,
                };
                rigid.push(id);
                impl_names.insert(*name, Type::Rigid(id));
            }
        }
        rigid.sort_by_key(|r| r.var);
        // The type variables of a target written without its arguments
        // (`trait T for Box`, `trait T for List`) are rigid as well: the
        // impl is for every `Box(a)`. They take the first free letters.
        let mut letters = ('a'..='z').map(|c| intern(&c.to_string()));
        for var in free_vars_in(&self.apply(&self_type)) {
            if rigid.iter().any(|r| r.var == var) {
                continue;
            }
            // (The self type of an impl for every function or tuple
            // is shown by the target's name.)
            let name = match self.shape_vars.contains_key(&var) {
                true => target_type.name,
                false => letters
                    .by_ref()
                    .find(|name| !impl_param_map.contains_key(name))
                    .unwrap_or_else(|| intern("_")),
            };
            rigid.push(RigidId { var, name });
        }
        let body_self = rigidify(&self_type, &rigid);
        impl_names.insert(intern("Self"), body_self.clone());
        let trait_info = trait_info_clone;
        let mut seed: HashMap<TyVar, Type> = HashMap::new();
        if let Some(info) = &trait_info {
            seed.insert(info.self_var, self_type.clone());
            let args = self
                .tables
                .impl_trait_args
                .get(&impl_key)
                .cloned()
                .unwrap_or_default();
            if args.len() == info.param_var_ids.len() {
                seed.extend(info.param_var_ids.iter().copied().zip(args));
            }
        }

        let self_sym = intern("self");
        let shared = ImplMethods {
            trait_key,
            impl_trait,
            target_type,
            args_key,
            impl_key,
            self_type: &self_type,
            body_self: &body_self,
            impl_level_constraints: &impl_level_constraints,
            rigid: &rigid,
            impl_names: &impl_names,
            trait_info: &trait_info,
            seed: &seed,
            self_sym,
        };
        for method in &ti.methods {
            self.declare_impl_method(ti, method, shared);
        }

        self.declare_impl_defaults(ti, shared);
    }

    /// `declare_trait_impl`: what the impl's header names, the type as written,
    /// its head and the trait; `None` for a header refused (reported here, or by
    /// the resolver), whose impl is then not declared.
    fn impl_head(&mut self, ti: &TraitImpl) -> Option<(TypeRef, TypeRef, TraitKey)> {
        // An impl of a trait or for a type the resolver resolved to
        // nothing: it reported why.
        // So is an impl of a trait of the module refused at its
        // declaration (`trait Int`).
        // An impl of a trait of the module refused at its declaration
        // (`trait Int`) is checked as an impl of that trait, which the
        // name no longer reaches (`register_trait_decl_user`).
        let refused_own = self.refused_own_trait(ti);
        if (ti.trait_res == Some(crate::defs::Res::Error) && refused_own.is_none())
            || ti.target_res == Some(crate::defs::Res::Error)
        {
            return None;
        }
        // Reject trait impls whose target type was never
        // declared: `trait Greet for Widget { ... }` with no `type
        // Widget` would attach methods to a phantom type. A lowercase
        // target (`trait Display for a { ... }`) names a type variable,
        // not a type: an impl is for a declared type, never for every
        // type.
        if self.names_rejected(ti.target_res, ti.target_type) {
            return None;
        }
        let Some(written) = self.named_type(ti.target_res, ti.target_type) else {
            let name_str = resolve(ti.target_type);
            let message = format!("trait impl target '{name_str}' is not a declared type");
            // (A type variable is no misspelt type.)
            let error = match name_str.starts_with(char::is_uppercase) {
                true => self.unknown_type_message(
                    Some(message),
                    (ti.target_module, &name_str),
                    ti.target_res,
                ),
                false => (message, None),
            };
            self.error_help(Code::UnknownType, error, ti.span);
            if name_str.starts_with(char::is_lowercase)
                && let Some(tr) = self.impl_trait(ti)
            {
                self.blanket_traits.insert(tr);
            }
            return None;
        };
        let target_type = canonical_head(&self.tables.resolver, written);
        let Some(trait_key) = self.impl_trait(ti) else {
            let message = format!("trait '{}' is not declared", ti.trait_name);
            // (An error type of another language's kind: an error is
            // shown as any value is.)
            // An impl of Display can be written only for a type of this
            // module; any other type is shown by the Display it has.
            let own = matches!(ti.target_res, Some(crate::defs::Res::Def(id))
                if self.defs.as_ref().is_some_and(|defs| defs.get(id).module == self.module));
            let help = (ti.trait_module.is_none() && resolve(ti.trait_name) == "Error").then(|| {
                let ty = Qualifier::written(ti.target_module, ti.target_type);
                match own {
                    true => format!(
                        "an error is shown as any value is: to say how `{ty}` is shown (by \
                         `{{e}}`, and as the error of main), write `trait Display for {ty}`"
                    ),
                    false => format!(
                        "an error is shown as any value is: `{ty}` is shown (by `{{e}}`, and as \
                         the error of main) by the Display it has"
                    ),
                }
            });
            // (A trait name mistyped: the trait it is closest to, of the
            // module's own and the prelude's, as an unknown value gets.)
            let help = help.or_else(|| {
                (ti.trait_module.is_none())
                    .then(|| self.similar_trait_help(ti.trait_name, false))
                    .flatten()
            });
            self.error_help(Code::UnknownTrait, (message, help), ti.span);
            return None;
        };
        if !self.impl_header_fits(ti, trait_key, written)
            || !self.trait_args_fit(
                trait_key,
                (ti.trait_module, ti.trait_name),
                ti.trait_args.len(),
                (ti.span, true),
            )
        {
            let kind = match ti.target_type_args.is_empty() {
                true => TypeExprKind::Named {
                    module: ti.target_module,
                    name: ti.target_type,
                    name_span: ti.target_type_span,
                },
                false => TypeExprKind::Generic {
                    module: ti.target_module,
                    name: ti.target_type,
                    name_span: ti.target_type_span,
                    args: ti.target_type_args.clone(),
                },
            };
            let target = TypeExpr {
                res: ti.target_res,
                ..TypeExpr::new(kind, ti.target_type_span)
            };
            self.refuse_header(trait_key, &ti.trait_args, &target, Some(target_type));
            return None;
        }
        Some((written, target_type, trait_key))
    }

    /// `declare_trait_impl`: a method the impl leaves out that the trait has a
    /// default for is the impl's, with the default's body.
    fn declare_impl_defaults(&mut self, ti: &TraitImpl, shared: ImplMethods<'_>) {
        let ImplMethods {
            trait_key,
            impl_trait,
            target_type,
            args_key,
            impl_level_constraints,
            trait_info,
            seed,
            ..
        } = shared;
        // A method the impl leaves out that the trait has a default for:
        // the type has it, with the declared type. Its body is the
        // trait's, checked there.
        if let Some(info) = &trait_info {
            for (name, ty) in &info.methods {
                if ti.methods.iter().any(|m| m.name == *name)
                    || !info.default_method_bodies.contains_key(name)
                {
                    continue;
                }
                let mut mapping = seed.clone();
                for v in free_vars_in(ty) {
                    mapping.entry(v).or_insert_with(|| self.fresh_var());
                }
                let passer = intern(&format!("{target_type}.{name}"));
                let mut method_constraints =
                    Self::header_passed_to(impl_level_constraints, impl_trait, passer);
                // (A `json.Decode` bound asks what the trait's body asks.)
                method_constraints.extend(
                    Self::bounds_under(info, *name, &mapping)
                        .into_iter()
                        .map(|pred| match pred {
                            Pred::Trait {
                                tr,
                                args,
                                subject,
                                asker: Some(asker),
                            } => Pred::Trait {
                                tr,
                                args,
                                subject,
                                asker: Some(Asker {
                                    passer: Some(passer),
                                    ..asker
                                }),
                            },
                            other => other,
                        }),
                );
                method_constraints
                    .extend(self.given_to_default(trait_key, info, *name, &mapping, passer));
                self.register_method_entry(
                    target_type,
                    *name,
                    args_key,
                    MethodEntry {
                        method_type: substitute_vars(ty, &mapping),
                        structural: false,
                        trait_name: Some(trait_key),
                        preds: method_constraints,
                    },
                );
            }
        }
    }

    /// `declare_trait_impl`: each method of the impl is one its trait declares,
    /// and is written once.
    fn check_impl_method_names(&mut self, ti: &TraitImpl, trait_key: TraitKey) {
        let trait_method_names: Option<std::collections::HashSet<Symbol>> = self
            .tables
            .traits
            .get(&trait_key)
            .map(|info| info.methods.iter().map(|(n, _)| *n).collect());
        let mut seen_impl_methods: std::collections::HashSet<Symbol> =
            std::collections::HashSet::new();
        for method in &ti.methods {
            if !seen_impl_methods.insert(method.name) {
                self.error(
                    Code::DuplicateDeclaration,
                    format!(
                        "duplicate method '{}' in trait impl '{} for {}'",
                        method.name,
                        self.impl_trait_name(ti),
                        ti.target_type
                    ),
                    method.span,
                );
            }
            if let Some(names) = &trait_method_names
                && !names.contains(&method.name)
            {
                self.error(
                    Code::InvalidTraitImpl,
                    format!(
                        "method '{}' is not declared in trait '{}'",
                        method.name,
                        self.impl_trait_name(ti)
                    ),
                    method.span,
                );
            }
        }
    }

    /// `declare_trait_impl`: the impl's trait arguments against the trait's
    /// parameters, their number and the bounds the trait puts on them.
    fn check_impl_trait_args(
        &mut self,
        ti: &TraitImpl,
        trait_info_clone: &Option<TraitInfo>,
        impl_key: ImplKey,
        impl_param_map: &mut HashMap<Symbol, Type>,
    ) {
        if let Some(trait_info) = &trait_info_clone {
            // (Of another number than the trait's parameters, the impl was
            // refused at its header: `impl_head`.)
            if !ti.trait_args.is_empty() {
                // Resolve each supplied trait arg through impl_param_map
                // so lowercase names bind to the same fresh tyvars used
                // by the impl's methods. Stash for later verification by
                // `verify_trait_obligation` (closes the trait-args
                // soundness hole: `where a: TryInto(Int)` against a
                // `trait TryInto(Float) for String` impl must now reject).
                let resolved_trait_args: Vec<Type> = ti
                    .trait_args
                    .iter()
                    .map(|te| self.resolve_type_expr(te, impl_param_map))
                    .collect();
                self.tables
                    .impl_trait_args
                    .insert(impl_key, resolved_trait_args.clone());
                // (A variable only the trait arguments write, `r` of
                // `Conv(r) for Box(a)`, has its name for a message too.)
                let known = self.impl_var_names.entry(impl_key).or_default();
                for (name, ty) in impl_param_map.iter() {
                    if let Type::Var(v) = ty
                        && !known.iter().any(|(k, _)| k == v)
                    {
                        known.push((*v, *name));
                    }
                }
                let known = known.clone();
                self.tables.impl_var_names.insert(impl_key, known);
                if !trait_info.param_where_clauses.is_empty() {
                    // (The trait's parameters are the impl's trait
                    // arguments in the bound's own arguments too.)
                    let at_impl: HashMap<TyVar, Type> = (trait_info.param_var_ids.iter().copied())
                        .zip(resolved_trait_args.iter().cloned())
                        .collect();
                    for (param_name, bound_trait, written_args) in &trait_info.param_where_clauses {
                        let Some(idx) = trait_info.params.iter().position(|p| p == param_name)
                        else {
                            continue;
                        };
                        let Some(arg_ty) = resolved_trait_args.get(idx) else {
                            continue;
                        };
                        let applied = self.apply(arg_ty);
                        match &applied {
                            // (An argument with a variable of the impl in
                            // it, `a` or `Box(a)`, is judged at every type
                            // the variable stands for once the impls are
                            // known (`param_bounds_reported`): checking it
                            // here would decide the impl's variable.)
                            _ if !free_vars_in(&applied).is_empty() => {}
                            _ => {
                                let bound_args: Vec<Type> = (written_args.iter())
                                    .map(|ty| substitute_vars(ty, &at_impl))
                                    .collect();
                                // (So is a bound whose trait arguments have
                                // one: `Q: Conv(a)` of `Tbl(Q, a)`.)
                                if (bound_args.iter())
                                    .all(|ty| free_vars_in(&self.apply(ty)).is_empty())
                                {
                                    self.verify_declared(
                                        *bound_trait,
                                        &bound_args,
                                        &applied,
                                        ti.span,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// `declare_trait_impl`: the error of an impl of a trait that has `json.Decode` as
    /// a supertrait, for a generic type whose parameters `undecoded` are not bounded by it.
    fn refuse_undecoded_impl(&mut self, ti: &TraitImpl, undecoded: &[String]) {
        // (Named: the parameters without the bound, and the bounds
        // that are the fix.)
        let trait_name = self.impl_trait_name(ti);
        let header = format!(
            "{}({})",
            Qualifier::written(ti.target_module, ti.target_type),
            (ti.target_type_args.iter())
                .map(type_expr_text)
                .collect::<Vec<_>>()
                .join(", ")
        );
        let missing = (undecoded.iter())
            .map(|param| format!("`{param}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let decode = self.written_builtin("json.Decode");
        let bounds = (undecoded.iter())
            .map(|param| format!("{param}: {decode}"))
            .collect::<Vec<_>>()
            .join(", ");
        let message = format!(
            "trait `{trait_name}` for `{header}` needs `{decode}` of each type parameter, \
             as `{trait_name}` has `{decode}` as a supertrait: {missing} {} not bounded by it",
            if undecoded.len() == 1 { "is" } else { "are" }
        );
        let help = match ti.where_clauses.is_empty() {
            true => format!("write `trait {trait_name} for {header} where {bounds}`"),
            false => format!("add `{bounds}` to the impl's `where` clause"),
        };
        self.error_help(Code::InvalidTraitImpl, (message, Some(help)), ti.span);
    }

    /// `declare_trait_impl`: the variables the header `ti` writes that the
    /// types it names hold none of, aliases expanded: its type `self_type`
    /// and its trait arguments, read as `check_impl_trait_args` reads
    /// them (which says their errors).
    fn dropped_by_aliases(
        &mut self,
        ti: &TraitImpl,
        self_type: &Type,
        impl_param_map: &HashMap<Symbol, Type>,
    ) -> std::collections::HashSet<Symbol> {
        let mut names = impl_param_map.clone();
        let reported = self.errors.len();
        let mut parts = vec![self.apply(self_type)];
        for te in &ti.trait_args {
            let ty = self.resolve_type_expr(te, &mut names);
            parts.push(self.apply(&ty));
        }
        self.errors.truncate(reported);
        // (A set: an impl may write tens of thousands of variables.)
        let mut held: std::collections::HashSet<TyVar> = std::collections::HashSet::new();
        let mut error = false;
        for part in &parts {
            part.each(&mut |t| match t {
                Type::Var(v) => {
                    held.insert(*v);
                }
                Type::Error => error = true,
                _ => {}
            });
        }
        if error {
            return std::collections::HashSet::new();
        }
        (names.into_iter())
            .filter(|(_, ty)| !matches!(self.apply(ty), Type::Var(v) if held.contains(&v)))
            .map(|(name, _)| name)
            .collect()
    }

    /// One `where` clause of the impl `ti` in `declare_trait_impl`: the
    /// bound it puts on the impl's type variables, or the error it is.
    fn impl_where_clause(
        &mut self,
        ti: &TraitImpl,
        wc: &WhereClause,
        impl_trait: TraitKey,
        target_type: TypeRef,
        (impl_param_map, dropped): (
            &mut HashMap<Symbol, Type>,
            &std::collections::HashSet<Symbol>,
        ),
        impl_level_constraints: &mut Vec<Pred>,
    ) {
        let unknown = wc.trait_res == Some(crate::defs::Res::Error)
            || self
                .named_trait(wc.trait_res, wc.trait_name)
                .is_none_or(|t| !self.tables.traits.contains_key(&t));
        if unknown && let Some(Type::Var(tv)) = impl_param_map.get(&wc.type_param) {
            self.unknown_bounds.insert(*tv);
        }
        // A bound the resolver resolved to nothing: it reported why.
        if wc.trait_res == Some(crate::defs::Res::Error) {
            return;
        }
        let type_param = &wc.type_param;
        let trait_args = &wc.trait_args;
        let Some(trait_key) = self
            .named_trait(wc.trait_res, wc.trait_name)
            .filter(|t| self.tables.traits.contains_key(t))
        else {
            let message = format!(
                "unknown trait '{}' in where clause on trait impl '{} for {}'",
                Qualifier::written(wc.trait_module, wc.trait_name),
                self.impl_trait_name(ti),
                resolve(ti.target_type)
            );
            let written = (wc.trait_module, wc.trait_name);
            self.unknown_trait(message, written, wc.trait_res, wc.trait_name_span);
            return;
        };
        let trait_name = &trait_key;
        // The runtime runs an impl of a builtin trait found by the
        // value (println shows a value, json.stringify encodes it)
        // with no caller to pass what a bound of a program's trait
        // needs: such an impl asks only builtin traits. (`Number`
        // too: its operators are found by the values; a method that
        // reads its dictionary, `a.from_int`, is refused when the
        // evidence is written, `settle_silent_numbers`.)
        if !super::evidence::has_dictionary(impl_trait)
            && super::evidence::has_dictionary(*trait_name)
            && !trait_name.is_builtin("Number")
        {
            self.refuse_bound_with_dictionary(ti, impl_trait);
            // (What the body asks of the variable is not reported
            // again.)
            if let Some(Type::Var(tv)) = impl_param_map.get(type_param) {
                self.unknown_bounds.insert(*tv);
            }
            return;
        }
        // The bound's arity must match the trait's
        // declared param count in BOTH directions (see
        // trait_args_fit). Skip registering the malformed
        // bound — a length-mismatched arg list would sail past
        // verify_trait_obligation's equal-length zip guard and
        // degrade to a bare "implements the trait" check.
        if !self.trait_args_fit(
            *trait_name,
            (wc.trait_module, wc.trait_name),
            trait_args.len(),
            (ti.span, false),
        ) {
            return;
        }
        // Resolve the bound's trait args through the impl's
        // param_map so any lowercase tyvars from the impl header
        // bind to the impl's fresh tyvars. For concrete args
        // (e.g. `where a: Conv(Int)`) this is the identity walk.
        // Empty when the bound trait has no args.
        let resolved_bound_args: Vec<Type> = trait_args
            .iter()
            .map(|te| self.resolve_type_expr(te, impl_param_map))
            .collect();
        // (Not a variable an alias there drops.)
        let names_it = |te: &TypeExpr| {
            let mut vars = Vec::new();
            super::names::type_vars_of(te, &mut vars);
            vars.contains(type_param) && !dropped.contains(type_param)
        };
        // (A variable only a trait argument writes is that, also once a
        // bound the trait declares has given it a variable: what follows
        // does not depend on the order of the bounds.)
        let trait_arg_only =
            !ti.target_param_names.contains(type_param) && ti.trait_args.iter().any(names_it);
        match impl_param_map.get(type_param).filter(|_| !trait_arg_only) {
            Some(ty) => {
                let resolved = self.apply(ty);
                if !self.bound_fits_kind(
                    &resolved,
                    (*type_param, false),
                    *trait_name,
                    wc.trait_name_span,
                ) {
                    if let Type::Var(tv) = resolved {
                        self.unknown_bounds.insert(tv);
                    }
                    return;
                }
                if let Type::Var(tv) = resolved {
                    // (A note follows the type a use gives the
                    // variable through the impl: `json_decode`'s
                    // `impl_asker`.)
                    if Self::is_decode(*trait_name) {
                        let at = (impl_trait, target_type.name);
                        self.impl_decode_vars.insert(self.rigid_rep_var(tv), at);
                    }
                    impl_level_constraints.push(Pred::bound(
                        tv,
                        *trait_name,
                        resolved_bound_args.clone(),
                    ));
                }
                // If resolved is concrete (shouldn't happen — impl_param_map
                // only inserts fresh Var entries) treat it as a tautology
                // and register no positional obligation.
            }
            // A variable the impl's trait arguments write (`a` of `trait
            // Conv(a) for W` or of `trait Conv(Map(String, a)) for W`):
            // every use of the impl owes its bound, as it owes one on a
            // variable of the target type, and the impl's methods have
            // it.
            None if ti.trait_args.iter().any(names_it) => {
                let tv = match impl_param_map.get(type_param) {
                    Some(tv) => tv.clone(),
                    None => self.fresh_var(),
                };
                impl_param_map.insert(*type_param, tv.clone());
                if let Type::Var(tv) = tv {
                    impl_level_constraints.push(Pred::bound(
                        tv,
                        *trait_name,
                        resolved_bound_args.clone(),
                    ));
                }
            }
            None if self.where_subject_is_type(*type_param, ti.span) => {}
            None => {
                let shown = format!(
                    "the impl of '{}' for '{}'",
                    self.impl_trait_name(ti),
                    impl_target_written(ti)
                );
                let help = format!("remove the bound `{type_param}: {}`", wc.trait_name);
                self.where_not_written(*type_param, (&shown, "its header"), help, ti.span);
                // (Written in the header, and dropped by an alias it names.)
                if dropped.contains(type_param)
                    && let Some(error) = self.errors.last_mut()
                {
                    let written = match ti.target_param_names.contains(type_param) {
                        true => impl_target_written(ti),
                        false => (ti.trait_args.iter())
                            .find(|te| {
                                let mut vars = Vec::new();
                                super::names::type_vars_of(te, &mut vars);
                                vars.contains(type_param)
                            })
                            .map(type_expr_text)
                            .unwrap_or_default(),
                    };
                    error.notes.push(format!(
                        "'{written}' names an alias that drops '{type_param}'"
                    ));
                }
            }
        }
    }

    /// `impl_where_clause`: the error of a bound by a program's trait on an impl of
    /// a builtin trait the runtime runs by the value (`Display`, json's), which no
    /// caller passes a dictionary to.
    fn refuse_bound_with_dictionary(&mut self, ti: &TraitImpl, impl_trait: TraitKey) {
        let shown = self.show_trait(impl_trait);
        let [encode_trait, decode_trait] =
            // (Each name given to the naming function: not a text)
            ["json.Encode", "json.Decode"].map(|name| self.written_builtin(name));
        let message = format!(
            "an impl of '{shown}' can ask only 'Display', 'Equal', 'Compare', 'Hash', \
             '{encode_trait}', '{decode_trait}' or 'Number' of its type's variables: \
             the runtime runs it with nothing else"
        );
        // (Each help points at what the impl can do instead.)
        let help = [
            (
                "Display",
                "show the part with `{x}` and bound it by Display".to_string(),
            ),
            (
                "Encode",
                format!(
                    "encode the part with `{}(x)` and bound it by {encode_trait}",
                    self.written_builtin("json.encode")
                ),
            ),
            (
                "Decode",
                format!(
                    "decode the part with `{}` and bound it by {decode_trait}",
                    self.written_builtin("json.decode")
                ),
            ),
        ]
        .iter()
        .find(|(tr, _)| impl_trait.is_builtin(tr))
        .map(|(_, help)| help.to_string());
        self.error_help(Code::InvalidTraitImpl, (message, help), ti.span);
    }

    /// One method of the impl `ti` in `declare_trait_impl`: its declared type
    /// for this impl, its bounds, and its check against the trait's.
    fn declare_impl_method(&mut self, ti: &TraitImpl, method: &FnDecl, shared: ImplMethods<'_>) {
        let ImplMethods {
            trait_key,
            impl_trait,
            target_type,
            args_key,
            impl_key,
            self_type,
            body_self,
            impl_level_constraints,
            rigid,
            impl_names,
            trait_info,
            seed,
            self_sym,
        } = shared;
        // The declared type, for this impl. The method's own type
        // variables are new ones for this impl, rigid in its body
        // under the names the trait wrote.
        let mut method_rigid = rigid.clone();
        let declared = trait_info.as_ref().and_then(|info| {
            let (_, ty) = info.methods.iter().find(|(n, _)| *n == method.name)?;
            Some((info, ty))
        });
        // The bounds the trait declares for the method, on this
        // impl's variables.
        let mut declared_bounds: Vec<Pred> = Vec::new();
        let seeded: Option<Type> = declared.map(|(info, ty)| {
            let mut mapping = seed.clone();
            // (By a map: a method may have thousands of variables.)
            let mut names: HashMap<TyVar, Symbol> = HashMap::new();
            for (known, name) in info.var_names.iter().rev() {
                names.insert(*known, *name);
            }
            for v in free_vars_in(ty) {
                if mapping.contains_key(&v) {
                    continue;
                }
                let (fresh, fresh_id) = self.fresh_tv();
                mapping.insert(v, fresh);
                if let Some(name) = names.get(&v) {
                    method_rigid.push(RigidId {
                        var: fresh_id,
                        name: *name,
                    });
                }
            }
            declared_bounds = Self::bounds_under(info, method.name, &mapping);
            // A `json.Decode` bound asks what this body asks of its
            // variable; a note names the method `Src.load`.
            let passer = intern(&format!("{target_type}.{}", method.name));
            for pred in &mut declared_bounds {
                if let Pred::Trait {
                    subject: Type::Var(var),
                    asker: Some(asker),
                    ..
                } = pred
                {
                    if let Asked::Bound(declared) = asker.by {
                        self.bound_impls.entry(declared).or_default().push(*var);
                    }
                    *asker = Asker {
                        by: Asked::Bound(*var),
                        passer: Some(passer),
                    };
                }
            }
            substitute_vars(ty, &mapping)
        });
        let has_declared_type = seeded.is_some();
        // Whether the trait declares the method with a receiver.
        let declared_receiver = declared.map(|(info, _)| info.receivers.contains(&method.name));
        let expected = seeded.as_ref().map(|ty| rigidify(ty, &method_rigid));
        let (expected_params, expected_ret) = match &expected {
            Some(Type::Fun(params, ret)) => (params.clone(), Some((**ret).clone())),
            _ => (Vec::new(), None),
        };

        // An impl's method takes the dictionaries of the bounds the
        // trait declares for it: past what a function has, it does
        // not run.
        let passed = (declared_bounds.iter())
            .filter(|pred| super::evidence::passes_dictionary(pred))
            .count();
        self.refuse_past_bounds(method, method.params.len(), passed);

        // What the impl writes. A part it leaves out is the declared
        // one.
        let applied = self.check_signature_kinds(method);
        let outer_signature = std::mem::replace(&mut self.resolving_signature, true);
        let mut param_map = impl_names.clone();
        let (param_types, ret_type) = self.impl_method_signature(
            method,
            &mut param_map,
            (&expected_params, expected_ret),
            self_sym,
            body_self,
        );
        self.resolving_signature = outer_signature;
        self.remember_constructor_labels(applied, &param_map);
        let written = Type::Fun(param_types, Box::new(ret_type));
        // Where the two disagree, the body is checked against what
        // the impl wrote, so the disagreement is reported once.
        // (Whether the impl's method is no method of the trait's
        // shape: its variables are then not the trait's, and its
        // bounds are not compared with the trait's.)
        let mut misshapen = false;
        let body_type = match &expected {
            // The impl writes the parameters the trait declares, the
            // receiver among them: one more or one less is not a
            // method of the trait.
            Some(Type::Fun(declared, _)) if declared.len() != method.params.len() => {
                self.impl_method_arity(ti, method, declared.len());
                misshapen = true;
                written
            }
            // And the receiver where the trait declares one, there
            // only: `self` is no name for a parameter of a method
            // that is called on the type.
            Some(_) if declared_receiver.is_some_and(|takes| takes != writes_self(method)) => {
                self.impl_method_receiver(ti, method);
                misshapen = true;
                written
            }
            Some(expected) => {
                let unified = self.unify_types(&written, expected);
                match unified {
                    Ok(()) => {
                        // (The trait's declared type, unseeded: where it
                        // writes `Self`.)
                        let declared_type = declared.map(|(info, ty)| (info.self_var, ty.clone()));
                        self.refuse_variables_the_trait_types(
                            ti,
                            method,
                            (&param_map, impl_names),
                            declared_type,
                        );
                        expected.clone()
                    }
                    Err(mismatch) => {
                        // A variable of the trait's method named like one
                        // of the impl's header (`a` of `for Box(a)`): in
                        // the impl the name is the header's, so the two
                        // `a`s of the mismatch would read alike.
                        let own = &method_rigid[rigid.len()..];
                        let mut writes = Vec::new();
                        let written_types = (method.params.iter().filter_map(|p| p.ty.as_ref()))
                            .chain(method.return_type.as_ref());
                        for te in written_types {
                            super::names::type_vars_of(te, &mut writes);
                        }
                        let mut clashes: Vec<Symbol> = (own.iter())
                            .map(|r| r.name)
                            .filter(|name| impl_names.contains_key(name) && writes.contains(name))
                            .collect();
                        clashes.sort_by_key(|name| writes.iter().position(|w| w == name));
                        clashes.dedup();
                        match clashes.is_empty() {
                            false => self.method_variable_is_the_impls(
                                ti,
                                method,
                                &clashes,
                                (own, &writes),
                            ),
                            true => {
                                let mismatch =
                                    self.of_whole_signatures(mismatch, &written, expected);
                                self.report_mismatch(mismatch, method.span)
                            }
                        }
                        written
                    }
                }
            }
            None => written,
        };
        // Callers see the declared type.
        let fn_type = match seeded {
            Some(ty) => ty,
            None => unrigidify(&self.apply(&body_type)).0,
        };

        // Two traits may each provide a method of one name for one
        // type (two modules' `Show` for `Int`): each impl is kept, by
        // its trait, and a call means the one whose trait the module
        // of the call sees (`method_entry`); a call that
        // sees both is ambiguous.

        // What a use of the method owes: the bounds of the impl's
        // header and the bounds the trait declares for the method.
        // The method's own `where` clauses may restate these; one
        // that adds a bound is an error below.
        let passer = intern(&format!("{target_type}.{}", method.name));
        let mut method_constraints =
            Self::header_passed_to(impl_level_constraints, impl_trait, passer);
        method_constraints.extend(declared_bounds);
        // What the declared bounds say of each variable, supertraits
        // included: made once, not once for each bound the method
        // writes.
        let mut declared_of: HashMap<TyVar, Vec<(TraitKey, Vec<Type>)>> = HashMap::new();
        for pred in &method_constraints {
            if let Pred::Trait {
                tr,
                args,
                subject: Type::Var(var),
                ..
            } = pred
            {
                let said = declared_of.entry(*var).or_default();
                self.bound_closure(said, *tr, args.clone());
            }
        }
        let at = MethodAt {
            ti,
            method,
            target_type,
            has_declared_type,
            misshapen,
        };
        for wc in &method.where_clauses {
            self.method_where_clause(
                wc,
                at,
                &mut param_map,
                &mut method_constraints,
                &mut declared_of,
            );
        }

        self.register_method_entry(
            target_type,
            method.name,
            args_key,
            MethodEntry {
                method_type: fn_type,
                structural: false,
                trait_name: Some(trait_key),
                preds: (method_constraints.iter().cloned())
                    .chain(self.given_to(&method_rigid, impl_key, method.name))
                    .collect(),
            },
        );

        // What the body is checked against (`check_decl_bodies`).
        // A self type that is a variable (an impl for every function
        // or tuple) has the trait in the body: `self.other()` is
        // the impl's own method.
        let mut body_bounds = method_constraints;
        if let Type::Var(var) = &self_type
            && self.shape_vars.contains_key(var)
        {
            body_bounds.push(Pred::Trait {
                tr: trait_key,
                args: self
                    .tables
                    .impl_trait_args
                    .get(&impl_key)
                    .cloned()
                    .unwrap_or_default(),
                subject: self_type.clone(),
                asker: None,
            });
        }
        if let Type::Fun(params, ret) = body_type {
            self.impl_sigs.insert(
                (target_type, method.name, trait_key, args_key),
                FnSig {
                    params,
                    ret: *ret,
                    names: param_map,
                    rigid: method_rigid,
                    bounds: body_bounds,
                    complete: true,
                },
            );
        }
    }

    /// `declare_impl_method`: the types the impl's method writes for its parameters
    /// and its result, each part it leaves out the declared one.
    fn impl_method_signature(
        &mut self,
        method: &FnDecl,
        param_map: &mut HashMap<Symbol, Type>,
        (expected_params, expected_ret): (&[Type], Option<Type>),
        self_sym: Symbol,
        body_self: &Type,
    ) -> (Vec<Type>, Type) {
        let mut param_types = Vec::new();
        for (i, param) in method.params.iter().enumerate() {
            let ty = match param.kind {
                ParamKind::Type => {
                    let name = match &param.pattern.kind {
                        PatternKind::Ident(n) => *n,
                        _ => {
                            unreachable!("parser guarantees `type` params use an Ident pattern")
                        }
                    };
                    let var = self.type_param_var(param_map, name, param.pattern.span);
                    if let Type::Var(v) = var {
                        self.valued_vars.insert(v);
                    }
                    Type::type_of(var)
                }
                ParamKind::Data => {
                    if let Some(te) = &param.ty {
                        self.resolve_type_expr(te, param_map)
                    } else if let Some(declared) = expected_params.get(i) {
                        declared.clone()
                    } else if i == 0
                        && matches!(&param.pattern.kind, PatternKind::Ident(n) if *n == self_sym)
                    {
                        // Bare `self` of a method the trait does not
                        // declare (reported above): the impl's type.
                        body_self.clone()
                    } else {
                        self.fresh_var()
                    }
                }
            };
            param_types.push(ty);
        }
        let ret_type = match (&method.return_type, expected_ret) {
            (Some(te), _) => self.resolve_type_expr(te, param_map),
            (None, Some(declared)) => declared,
            (None, None) => self.fresh_var(),
        };
        (param_types, ret_type)
    }

    /// The error of the impl method `method` whose signature uses `names`,
    /// type variables of the impl's header, where the trait declares the
    /// method with variables of those names of its own (`own`, the
    /// method's variables): the impl's method is not for any type there.
    /// Said with the two of each name told apart, every one of them named,
    /// and a name each of the method's variables can take.
    fn method_variable_is_the_impls(
        &mut self,
        ti: &TraitImpl,
        method: &FnDecl,
        names: &[Symbol],
        (own, writes): (&[RigidId], &[Symbol]),
    ) {
        // (A name the trait's method, the impl's header or the method's
        // own signature already has is no name to offer.)
        let taken = |c: &str| {
            let c = intern(c);
            own.iter().any(|r| r.name == c)
                || ti.target_param_names.contains(&c)
                || writes.contains(&c)
        };
        let mut fresh: Vec<String> = ('b'..='z')
            .map(|c| c.to_string())
            .filter(|c| !taken(c))
            .take(names.len())
            .collect();
        for name in names.iter().skip(fresh.len()) {
            fresh.push(format!("{name}2"));
        }
        // "`a`", "`a` and `b`", "`a`, `b` and `c`".
        let listed = |items: Vec<String>| match items.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => items.concat(),
        };
        let quoted = |q: &str| listed(names.iter().map(|n| format!("{q}{n}{q}")).collect());
        let trait_name = self.impl_trait_name(ti);
        let offered = listed(fresh.iter().map(|n| format!("`{n}`")).collect());
        let (message, help) = match names {
            [name] => (
                format!(
                    "the type variable '{name}' of method '{}' is the impl's '{name}' here, not \
                     the method's own",
                    method.name
                ),
                format!(
                    "trait '{trait_name}' declares `{}` with a type variable `{name}` of its \
                     own, which stands for any type: write it with another name in this impl, \
                     such as {offered}",
                    method.name
                ),
            ),
            _ => (
                format!(
                    "the type variables {} of method '{}' are the impl's {} here, not the \
                     method's own",
                    quoted("'"),
                    method.name,
                    quoted("'")
                ),
                format!(
                    "trait '{trait_name}' declares `{}` with type variables {} of its own, \
                     which stand for any types: write them with other names in this impl, \
                     such as {offered}",
                    method.name,
                    quoted("`")
                ),
            ),
        };
        self.errors.push(
            Diagnostic::error(Code::TypeMismatch, method.span, message)
                .with_label(ti.header_span, format!("the impl's {}", quoted("`")))
                .with_help(help),
        );
    }

    /// The trait the bound `wc` of a function or an impl's method (at
    /// `span`) names, judged where the signature is registered: none where
    /// it names no trait (`unknown_bound`; a bound the resolver resolved
    /// to nothing, it reported why) or is given another number of trait
    /// arguments (`trait_args_fit`).
    pub(super) fn judge_bound(&mut self, wc: &WhereClause, span: Span) -> Option<TraitKey> {
        if wc.trait_res == Some(crate::defs::Res::Error) {
            return None;
        }
        let Some(tr) = (self.named_trait(wc.trait_res, wc.trait_name))
            .filter(|t| self.tables.traits.contains_key(t))
        else {
            self.unknown_bound(wc);
            return None;
        };
        self.trait_args_fit(
            tr,
            (wc.trait_module, wc.trait_name),
            wc.trait_args.len(),
            (span, false),
        )
        .then_some(tr)
    }

    /// The error of the bound `wc` that names no trait, in a `where`
    /// clause of a function, a trait's header, a trait's or an impl's
    /// method or a host function: at the trait's name.
    pub(super) fn unknown_bound(&mut self, wc: &WhereClause) {
        let message = format!(
            "unknown trait '{}' in where clause for '{}'",
            Qualifier::written(wc.trait_module, wc.trait_name),
            wc.type_param
        );
        let written = (wc.trait_module, wc.trait_name);
        self.unknown_trait(message, written, wc.trait_res, wc.trait_name_span);
    }

    /// One `where` clause of the impl method `method` in `declare_impl_method`:
    /// the bound it puts on the method's type variables, or the error it is.
    fn method_where_clause(
        &mut self,
        wc: &WhereClause,
        at: MethodAt<'_>,
        param_map: &mut HashMap<Symbol, Type>,
        method_constraints: &mut Vec<Pred>,
        declared_of: &mut HashMap<TyVar, Vec<(TraitKey, Vec<Type>)>>,
    ) {
        let MethodAt {
            ti,
            method,
            target_type,
            has_declared_type,
            misshapen,
        } = at;
        let Some(trait_key) = self.judge_bound(wc, method.span) else {
            return;
        };
        let (type_param, trait_args, trait_name) = (&wc.type_param, &wc.trait_args, &trait_key);
        // Resolve the bound's trait args through the method's
        // param_map (which sees both the impl-level binders
        // and any method-local type annos). Empty for
        // parameterless trait bounds. Without storing these
        // alongside the (tv, trait) pair, downstream
        // `verify_trait_obligation` would fall back to the
        // bare "trait implemented" check — letting
        // `where a: Conv(Int)` accept any `Conv(*) for ...`.
        let resolved_bound_args: Vec<Type> = trait_args
            .iter()
            .map(|te| {
                let arg = self.resolve_type_expr(te, param_map);
                unrigidify(&self.apply(&arg)).0
            })
            .collect();
        match param_map.get(type_param) {
            Some(ty) => {
                // The bound is on the variable as callers see
                // it: the one the rigid variable is in the
                // method's type.
                let bounded = match self.apply(ty) {
                    Type::Var(tv) => Some(tv),
                    Type::Rigid(r) => Some(r.var),
                    _ => None,
                };
                if let Some(tv) = bounded {
                    // The trait's signature is what a caller
                    // through the trait knows: the impl's method
                    // may restate a bound the trait or the impl's
                    // header declares, not add one.
                    let declared =
                        self.bound_follows(declared_of, tv, *trait_name, &resolved_bound_args);
                    if !declared && has_declared_type && !misshapen {
                        let of_trait_arg = (ti.trait_args.iter()).any(|te| {
                            let mut vars = Vec::new();
                            super::names::type_vars_of(te, &mut vars);
                            vars.contains(type_param)
                        });
                        self.errors.push(
                            Diagnostic::error(
                                Code::InvalidTraitImpl,
                                method.span,
                                format!(
                                    "method '{}' of the impl of '{}' for '{}' adds the bound \
                                     `{}: {}`, which the trait does not declare for it",
                                    method.name,
                                    self.impl_trait_name(ti),
                                    self.impl_target_name(ti, target_type),
                                    type_param,
                                    self.show_bound(*trait_name, &resolved_bound_args)
                                ),
                            )
                            .with_help(
                                match of_trait_arg || !ti.target_param_names.contains(type_param) {
                                    // (A trait argument's bound is
                                    // refused on the impl's header, and
                                    // so is one of a variable the header
                                    // does not write: the method's own.)
                                    true => format!(
                                        "a call through the trait would not owe it: declare \
                                     the bound on the method in trait '{}'",
                                        self.impl_trait_name(ti)
                                    ),
                                    false => format!(
                                        "a call through the trait would not owe it: declare \
                                     the bound on the method in trait '{}', or on the \
                                     impl's header",
                                        self.impl_trait_name(ti)
                                    ),
                                },
                            ),
                        );
                        // (A bound refused beside the trait's
                        // own bound of its trait is not the
                        // method's: its body has the trait's,
                        // and no second error comes of the two.)
                        let of_trait = method_constraints.iter().any(|pred| {
                            matches!(pred, Pred::Trait { tr, subject, .. }
                                if tr == trait_name && *subject == Type::Var(tv))
                        });
                        if of_trait {
                            return;
                        }
                    }
                    method_constraints.push(Pred::bound(
                        tv,
                        *trait_name,
                        resolved_bound_args.clone(),
                    ));
                    let said = declared_of.entry(tv).or_default();
                    self.bound_closure(said, *trait_name, resolved_bound_args.clone());
                }
            }
            None => {
                self.where_not_introduced(method, *type_param, wc.trait_name, Some(ti.target_type));
            }
        }
    }

    /// Refuse each type variable the impl method `method` writes of its
    /// own (`fn mk(self) -> b`) where its trait declares a type (`->
    /// Int`): the two agree only because the variable takes the type,
    /// and a variable of a signature stands for any type. And refuse two
    /// of its variables that stand for one type (`x: a, y: b` for the
    /// trait's `x: t, y: t`, or where the impl's header or `Self` makes
    /// them one): they are one only because the trait says so. And refuse
    /// one that stands for a variable of the impl's header (`y: b` where
    /// the trait declares the impl's `a`, through a trait argument or
    /// `Self`): in the impl that type is the header's, which the method
    /// writes by its name. So each of the method's own variables is a
    /// variable of the trait's method, a different one each (owner, card
    /// TV-1). `names` are the variables of the method's signature,
    /// `impl_names` the impl header's; `declared` the trait's type of the
    /// method, with its `Self` variable. A type the help writes names the
    /// trait's variables as the method does (`List(b)` where the method
    /// calls the trait's `a` `b`).
    fn refuse_variables_the_trait_types(
        &mut self,
        ti: &TraitImpl,
        method: &FnDecl,
        (names, impl_names): (&HashMap<Symbol, Type>, &HashMap<Symbol, Type>),
        declared: Option<(TyVar, Type)>,
    ) {
        let mut own: Vec<(Symbol, TyVar)> = (names.iter())
            .filter(|(name, _)| !impl_names.contains_key(*name))
            .filter_map(|(name, ty)| match ty {
                Type::Var(var) => Some((*name, *var)),
                _ => None,
            })
            .collect();
        own.sort_by_key(|(_, var)| self.var_written.get(var).map(|s| (s.start, s.end)));
        let at = |checker: &Self, var: &TyVar| {
            checker.var_written.get(var).copied().unwrap_or(method.span)
        };
        // The impl header's variables, by what each is now.
        let header: HashMap<TyVar, Symbol> = (impl_names.iter())
            .filter_map(|(name, ty)| match self.apply(ty) {
                Type::Var(v) => Some((v, *name)),
                Type::Rigid(r) => Some((r.var, *name)),
                _ => None,
            })
            .collect();
        // The method's name for each variable of the trait it writes one
        // for, the first written.
        let mut written: HashMap<TyVar, Symbol> = HashMap::new();
        // The method's own variables that stand for one of the header's.
        let mut for_header: Vec<(Symbol, TyVar, Symbol)> = Vec::new();
        for (name, var) in &own {
            let variable = match self.apply(&Type::Var(*var)) {
                Type::Var(v) => v,
                Type::Rigid(r) => r.var,
                _ => continue,
            };
            if let Some(impls) = header.get(&variable) {
                for_header.push((*name, *var, *impls));
                continue;
            }
            match written.get(&variable) {
                None => {
                    written.insert(variable, *name);
                }
                Some(first) => {
                    let first = *first;
                    self.error_help(
                        Code::TypeMismatch,
                        (
                            format!(
                                "method '{}' writes two type variables, `{first}` and `{name}`, \
                                 for one type",
                                method.name
                            ),
                            Some(format!(
                                "the two places take the same type here: write `{first}` in both"
                            )),
                        ),
                        at(self, var),
                    );
                }
            }
        }
        for (name, var, impls) in for_header {
            let (message, help) = match self
                .trait_writes_self_where(method, name, declared.as_ref())
                .is_some()
            {
                true => {
                    let target = impl_target_written(ti);
                    (
                        format!(
                            "method '{}' writes its own type variable `{name}` where trait '{}' \
                             declares `Self`, `{target}`",
                            method.name, ti.trait_name
                        ),
                        format!("write `{target}`, or `Self`"),
                    )
                }
                false => (
                    format!(
                        "method '{}' writes its own type variable `{name}` where trait '{}' \
                         declares `{impls}`, the impl's",
                        method.name, ti.trait_name
                    ),
                    format!("in this impl that type is the header's `{impls}`: write `{impls}`"),
                ),
            };
            self.error_help(Code::TypeMismatch, (message, Some(help)), at(self, &var));
        }
        let as_written = |ty: &Type| {
            let rename = |var: TyVar| written.get(&var).map(|name| RigidId { var, name: *name });
            let ty = map_rigid(ty, &mut |r| Type::Rigid(rename(r.var).unwrap_or(r)));
            let vars: HashMap<TyVar, Type> = (written.keys())
                .filter_map(|var| Some((*var, Type::Rigid(rename(*var)?))))
                .collect();
            substitute_vars(&ty, &vars)
        };
        let trait_type = declared.as_ref();
        for (name, var) in own {
            let declared = self.apply(&Type::Var(var));
            if matches!(declared, Type::Var(_) | Type::Rigid(_) | Type::Error) {
                continue;
            }
            let declared = self.show_type(&as_written(&declared));
            // (Where the trait writes `Self` for the whole variable, the
            // help offers both forms, as for a header's variable there.)
            let (said, written) = match self.trait_writes_self_where(method, name, trait_type) {
                Some(true) => (
                    format!("`Self`, `{declared}`"),
                    format!("`{declared}`, or `Self`"),
                ),
                _ => (
                    format!("`{declared}`"),
                    format!("`{declared}`, as the trait does"),
                ),
            };
            self.error_help(
                Code::TypeMismatch,
                (
                    format!(
                        "method '{}' writes the type variable `{name}` where trait '{}' declares \
                         {said}",
                        method.name, ti.trait_name
                    ),
                    Some(format!(
                        "a type variable stands for any type: write {written}"
                    )),
                ),
                at(self, &var),
            );
        }
    }

    /// Where the impl method `method` first writes its variable `name` (the
    /// first parameter or result whose written type has it), whether the
    /// trait's type there (`declared`, with its `Self` variable) is `Self`:
    /// `Some(true)` for `Self` itself, `Some(false)` for a type made of
    /// `Self` and nothing else of the trait's (`List(Self)`), `None`
    /// otherwise.
    fn trait_writes_self_where(
        &self,
        method: &FnDecl,
        name: Symbol,
        declared: Option<&(TyVar, Type)>,
    ) -> Option<bool> {
        let Some((self_var, Type::Fun(params, ret))) = declared else {
            return None;
        };
        let has = |te: &TypeExpr| {
            let mut vars = Vec::new();
            super::names::type_vars_of(te, &mut vars);
            vars.contains(&name)
        };
        let at = (method.params.iter().enumerate())
            .find(|(_, p)| p.ty.as_ref().is_some_and(has))
            .map(|(i, _)| params.get(i))
            .or_else(|| {
                method
                    .return_type
                    .as_ref()
                    .filter(|te| has(te))
                    .map(|_| Some(&**ret))
            });
        let at = at.flatten()?;
        if matches!(at, Type::Var(v) if v == self_var) {
            return Some(true);
        }
        let vars = free_vars_in(at);
        (vars.contains(self_var) && vars.len() == 1).then_some(false)
    }

    /// Report the impl method `method`, written with a number of
    /// parameters other than the `declared` ones of its trait.
    fn impl_method_arity(&mut self, ti: &TraitImpl, method: &FnDecl, declared: usize) {
        let (name, tr) = (method.name, self.impl_trait_name(ti));
        let written = method.params.len();
        let takes_self = writes_self(method);
        let mut d = Diagnostic::error(
            Code::ArityMismatch,
            method.span,
            format!(
                "method `{name}` takes {written} {} in this impl, but trait `{tr}` \
                 declares it with {declared}",
                super::inference::plural(written, "parameter", "parameters")
            ),
        );
        if declared == 0 && takes_self {
            d = d.with_help(format!(
                "trait `{tr}` declares `{name}` without `self`: it is called on the type \
                 (`{}.{name}()`), not on a value",
                resolve(ti.target_type)
            ));
        } else if declared == 1 && written == 0 {
            d = d.with_help(format!(
                "trait `{tr}` declares `{name}` with a receiver: write `fn {name}(self)`"
            ));
        }
        self.errors.push(d);
    }

    /// Report the impl method `method`, written with `self` where its
    /// trait declares none, or without where it declares one (with as
    /// many parameters as the trait's).
    fn impl_method_receiver(&mut self, ti: &TraitImpl, method: &FnDecl) {
        let (name, tr) = (method.name, self.impl_trait_name(ti));
        let (message, help) = match writes_self(method) {
            true => (
                format!(
                    "method `{name}` takes `self` in this impl, but trait `{tr}` declares it \
                     without"
                ),
                format!(
                    "trait `{tr}` declares `{name}` without `self`: it is called on the type \
                     (`{}.{name}(..)`), not on a value; name the parameter as the trait does",
                    resolve(ti.target_type)
                ),
            ),
            false => (
                format!(
                    "method `{name}` takes no `self` in this impl, but trait `{tr}` declares \
                     it with one"
                ),
                format!(
                    "trait `{tr}` declares `{name}` with a receiver: write `self` as its first \
                     parameter"
                ),
            ),
        };
        self.errors
            .push(Diagnostic::error(Code::ArityMismatch, method.span, message).with_help(help));
    }

    /// Whether `var: tr(args)` follows from the bounds `declared` says
    /// of each variable, supertraits included: it is one of them at the
    /// same trait arguments.
    fn bound_follows(
        &self,
        declared: &HashMap<TyVar, Vec<(TraitKey, Vec<Type>)>>,
        var: TyVar,
        tr: TraitKey,
        args: &[Type],
    ) -> bool {
        let said = declared.get(&var).map_or(&[][..], Vec::as_slice);
        said.iter().any(|(said_tr, said_args)| {
            *said_tr == tr
                && said_args.len() == args.len()
                && said_args
                    .iter()
                    .zip(args)
                    .all(|(a, b)| self.apply(a) == self.apply(b))
        })
    }

    /// The bounds the trait `info` declares for its method `method`,
    /// with the trait's variables replaced as `mapping` says.
    fn bounds_under(info: &TraitInfo, method: Symbol, mapping: &HashMap<TyVar, Type>) -> Vec<Pred> {
        info.method_bounds
            .get(&method)
            .into_iter()
            .flatten()
            .map(|pred| pred.substitute(mapping))
            .collect()
    }

    /// Enter a method of an impl among the impls' methods, by its type,
    /// its name and its trait: the row is the module's that writes the
    /// impl.
    /// What a use of the method `method` of an impl for `target` owes
    /// for the annotation variables `rigid` of its body: what the body
    /// asks of each for the builtins it gives it to (`Pred::Given`); a
    /// note names it `Src.load`.
    fn given_to(&self, rigid: &[RigidId], impl_key: ImplKey, method: Symbol) -> Vec<Pred> {
        if self.registry_rows {
            return Vec::new();
        }
        let (trait_key, target, _) = impl_key;
        let passer = intern(&format!("{target}.{method}"));
        let body = super::builtin_needs::body_key(trait_key, &impl_owner(impl_key), method);
        (rigid.iter())
            .map(|r| Pred::Given {
                subject: Type::Var(r.var),
                given: r.var,
                written: None,
                passer,
                body: Some(body),
                group: None,
            })
            .collect()
    }

    /// What a use of the default method of the trait `info` (`key`) that
    /// an impl takes owes, its variables as `mapping` makes them the
    /// impl's: what the trait's body asks of each. The trait of another
    /// module is checked: what it asks is known.
    fn given_to_default(
        &self,
        key: TraitKey,
        info: &TraitInfo,
        method: Symbol,
        mapping: &HashMap<TyVar, Type>,
        passer: Symbol,
    ) -> Vec<Pred> {
        let body = super::builtin_needs::body_key(key, "", method);
        if self.registry_rows {
            return Vec::new();
        }
        let own = self.tables.traits.is_own(&key);
        // The variables of this method's body: `Self`, the trait's
        // parameters and the method's own.
        let of_method: Vec<TyVar> = (info.methods.iter())
            .filter(|(name, _)| *name == method)
            .flat_map(|(_, ty)| free_vars_in(ty))
            .chain([info.self_var])
            .chain(info.param_var_ids.iter().copied())
            .collect();
        let mut preds = Vec::new();
        for (var, _) in info
            .var_names
            .iter()
            .filter(|(var, _)| of_method.contains(var))
        {
            let subject = substitute_vars(&Type::Var(*var), mapping);
            if own {
                preds.push(Pred::Given {
                    subject,
                    given: *var,
                    written: None,
                    passer,
                    body: Some(body),
                    group: None,
                });
                continue;
            }
            for check in info
                .builtin_needs
                .get(&(*var, method))
                .into_iter()
                .flatten()
            {
                preds.push(Pred::Builtin {
                    check: *check,
                    subject: subject.clone(),
                    passer: Some(passer),
                });
            }
            for via in info.via_needs.get(&(*var, method)).into_iter().flatten() {
                preds.push(Pred::Via {
                    tr: via.tr,
                    method: via.method,
                    receiver: substitute_vars(&via.receiver, mapping),
                    method_ty: substitute_vars(&via.method_ty, mapping),
                    passer: Some(passer),
                    at: None,
                });
            }
        }
        preds
    }

    /// The type the impl `ti` is for, its type variables those of
    /// `impl_param_map`: `written` is the type its header names, of the
    /// head `target_type`.
    fn impl_self_type(
        &mut self,
        ti: &TraitImpl,
        written: TypeRef,
        target_type: TypeRef,
        impl_param_map: &mut HashMap<Symbol, Type>,
    ) -> Type {
        // The impl of a trait of type constructors is for the
        // constructor its header writes, `_` for the argument it maps
        // over (`impl_header_fits`): the self type is read with `_` a
        // variable, and is that type's constructor.
        let hole = intern("_");
        let mapped = (ti.target_type_args.iter().any(is_hole))
            .then(|| self.fresh_tv())
            .map(|(ty, var)| {
                impl_param_map.insert(hole, ty);
                var
            });

        // Construct the self_type. Three cases:
        //   1. Bare-target form (`trait X for Int`): target_type_args is
        //      empty. For primitive types, fall through to `Type::named`.
        //      A generic type written bare (`trait X for Box`) is refused
        //      (`impl_header_fits`); what reads such an impl's header
        //      after sees its type with a fresh variable per parameter.
        //   2. Parameterized user type (`trait X for Box(a)`): resolve
        //      each arg through impl_param_map. Arity enforced against
        //      the record's param_var_ids or the enum's declared params.
        //   3. Built-in parameterized form (`trait X for List(a)`):
        //      resolve_type_expr handles List/Map/Set/Channel/Tuple/Fn
        //      already; reuse it.
        //
        // A builtin type, or a record, enum or alias type: a target the
        // checker does not know (a builtin type with no impls, `Tuple`
        // aside) is reported.
        {
            let name_str = resolve(written.name);
            let known = match builtin_type_name(written) {
                Some(builtin) => {
                    crate::types::builtins::lookup(builtin).is_some()
                        || crate::defs::opaque_type_arity(builtin).is_some()
                        || self.tables.enums.contains_key(&written)
                        || self.tables.records.contains_key(&written)
                }
                None => {
                    self.tables.records.contains_key(&written)
                        || self.tables.enums.contains_key(&written)
                        || self.tables.type_aliases.contains(&written)
                }
            };
            if !known {
                self.error(
                    Code::UnknownType,
                    format!("trait impl target '{name_str}' is not a declared type"),
                    ti.span,
                );
            }
        }

        let self_type = if ti.target_type_args.is_empty() {
            // Phase D: if the bare target is a user alias, synthesize
            // the self-type from the alias's canonical target rather
            // than treating the alias name as a nominal head. Without
            // this, `trait T for Bytes` (where `Bytes = List(Int)`)
            // would produce a `Generic("Bytes", [])` self-type that
            // would never unify with any concrete `List(Int)`
            // receiver. Callers downstream still see the canonical
            // form (`canonical_head` collapses the impl_key
            // to `"List"`), so the dispatch lookup arrives at the
            // right method.
            if let Some(info) = self.tables.resolver.lookup_alias(written) {
                // Build a fresh-var instantiation per alias parameter so
                // the impl methods see polymorphic vars rather than
                // shared template tyvars. For `Bytes = List(Int)` (no
                // params), the substitution is identity and the result
                // is `List(Int)` after canonicalisation. For
                // `Pair(a) = (a, a)`, params get fresh vars and the
                // self-type is `(a', a')`.
                let mut mapping: HashMap<TyVar, Type> = HashMap::new();
                for &var_id in &info.param_var_ids {
                    mapping.insert(var_id, self.fresh_var());
                }
                let substituted = crate::types::substitute_vars(&info.target, &mapping);
                crate::types::canonical::canonicalize(&self.tables.resolver, &substituted)
            } else {
                let user_arity = self
                    .tables
                    .record_param_var_ids
                    .get(&written)
                    .map(|v| v.len())
                    .or_else(|| self.tables.enums.get(&written).map(|e| e.params.len()))
                    .unwrap_or(0);
                if user_arity == 0 {
                    // A refused bare container target (`trait T for
                    // List`, Map/Set/Channel): a fresh var per element
                    // slot, as for a generic user type.
                    //
                    // `Fn` and `Tuple` have no one shape: the impl is
                    // for every function, or every tuple, and its self
                    // type is a variable of the impl (`shape_vars`),
                    // which a use decides by the receiver's type. In
                    // the impl's bodies it is rigid like the `a` of
                    // `List(a)`: `self` is some function, to be handed
                    // on but not called, and not a function of any
                    // signature one may wish for.
                    let container = Head::of(target_type);
                    match builtin_type_name(target_type) {
                        _ if let Some(arity) = container.container_arity() => {
                            let args = (0..arity).map(|_| self.fresh_var()).collect();
                            container.with_args(args).unwrap_or(Type::Error)
                        }
                        Some(shape @ ("Fn" | "Tuple")) => {
                            let (ty, var) = self.fresh_tv();
                            let about = match shape {
                                "Fn" => ("function", "its parameters and its result"),
                                _ => ("tuple", "its elements"),
                            };
                            self.shape_vars.insert(var, about);
                            ty
                        }
                        _ => Type::named(target_type, Vec::new()),
                    }
                } else {
                    let args: Vec<Type> = (0..user_arity).map(|_| self.fresh_var()).collect();
                    Type::Generic(target_type, args)
                }
            }
        } else {
            // Arity check. Covers user-declared record/enum targets via
            // record_param_var_ids / self.tables.enums, AND the builtin
            // types whose arities are fixed by the language: the
            // containers (List, Set, Channel, Map) and the primitives,
            // which take none. Without the builtin arm, `trait X for
            // List(a, b)` or `trait X for Int(a)` fell through to
            // `_ => Type::Generic(..)` below, silently producing a phantom
            // type that no value has. Derive fixed-arity builtin entries
            // from the authoritative table, and that of an opaque type of
            // the table (`regex.Regex`, `Bytes`) from the registry, as
            // a type expression does. `Tuple` and `Fn` carry `arity: None`
            // and do not take part in this trait-impl arity check.
            let builtin_arity: Option<usize> = builtin_type_name(written).and_then(builtin_arity);
            // User-declared type aliases are in the arity table too:
            // `trait Show for Pair(a)` where `type Pair(a) = (a, a)` is
            // checked for its arity, and does not fall through to the
            // `_ => Type::Generic("Pair", [tv])` arm at the bottom, an
            // impl whose self_type would never unify with a concrete
            // `(Int, Int)` receiver.
            // (A record, an enum or an alias; a record of no type
            // parameters takes none: `trait Q for W(Int)`.)
            let expected_arity = self.type_arity(written).or(builtin_arity);
            // (In the one form for a number of type arguments, as an
            // annotation's: `Box(Int, Int)`, `Int(a)`.)
            if let Some(expected) = expected_arity
                && expected != ti.target_type_args.len()
            {
                let message = self.type_arguments_message(written);
                let span = Span {
                    start: ti.target_type_span.start,
                    ..ti.header_span
                };
                self.error(Code::ArityMismatch, message, span);
            }
            // Resolve through a dedicated Generic form so the head symbol
            // is preserved alongside the impl-level tyvar args.
            // A header that is a type expression of the type's own arity
            // (`for Box(a)`, `for List(a)`, `for Pair(a)`) is the type it
            // names, read as every type expression is. (`Tuple(a, b)` and
            // a primitive given arguments are no type expression; a header
            // of another arity was refused above and is read as before.)
            let a_type = expected_arity == Some(ti.target_type_args.len())
                && builtin_arity != Some(0)
                && !matches!(builtin_type_name(written), Some("Tuple" | "Fn"));
            if a_type {
                let header = TypeExpr {
                    kind: TypeExprKind::Generic {
                        module: ti.target_module,
                        name: ti.target_type,
                        name_span: ti.target_type_span,
                        args: ti.target_type_args.clone(),
                    },
                    span: ti.target_type_span,
                    res: ti.target_res,
                };
                self.resolve_type_expr(&header, impl_param_map)
            } else {
                let resolved_args: Vec<Type> = ti
                    .target_type_args
                    .iter()
                    .map(|arg_te| self.resolve_type_expr(arg_te, impl_param_map))
                    .collect();
                // A parametric alias given another number of arguments
                // than it takes (refused above): the alias's target with
                // the arguments there are for its parameters, as the
                // bare-alias path above reads it with fresh variables.
                if let Some(info) = self.tables.resolver.lookup_alias(written) {
                    let mut mapping: HashMap<TyVar, Type> = HashMap::new();
                    for (i, &var_id) in info.param_var_ids.iter().enumerate() {
                        if let Some(arg_ty) = resolved_args.get(i) {
                            mapping.insert(var_id, arg_ty.clone());
                        }
                    }
                    let substituted = crate::types::substitute_vars(&info.target, &mapping);
                    crate::types::canonical::canonicalize(&self.tables.resolver, &substituted)
                } else {
                    match builtin_type_name(written).unwrap_or_default() {
                        // A tuple of the impl's arity: `(a, b)` of
                        // `Tuple(a, b)`, which a pair's type is.
                        "Tuple" if resolved_args.len() >= 2 => {
                            Type::Container(Container::Tuple(resolved_args))
                        }
                        // A primitive takes no arguments (the error above
                        // says so): the impl is for the type itself, not a
                        // phantom `Int(_)` that no value has.
                        _ if builtin_arity == Some(0) => Type::named(target_type, Vec::new()),
                        // A builtin container of its arity is its own
                        // variant (`List(a)`), any other type `Generic`.
                        _ => Type::container_or_generic(written, resolved_args),
                    }
                }
            }
        };
        match mapped {
            None => self_type,
            Some(var) => {
                impl_param_map.remove(&hole);
                match self.apply(&self_type).split_constructor() {
                    Some((head, rest, Type::Var(first)))
                        if first == var && !rest.iter().any(|t| free_vars_in(t).contains(&var)) =>
                    {
                        Type::Con(head, rest)
                    }
                    // (An alias whose first parameter is not its type's
                    // first argument.)
                    _ => {
                        let message = format!(
                            "'_' must be the first type argument of '{}': a type constructor \
                             stands for its first type argument",
                            resolve(ti.target_type)
                        );
                        self.error(Code::KindMismatch, message, ti.span);
                        Type::Error
                    }
                }
            }
        }
    }

    pub(super) fn register_method_entry(
        &mut self,
        target_type: TypeRef,
        method: Symbol,
        args: ImplArgs,
        entry: MethodEntry,
    ) {
        let trait_key = entry.trait_name.expect("an impl's method has its trait");
        self.tables
            .impl_methods
            .insert(target_type, method, trait_key, args, entry);
    }

    /// The key of the trait arguments `ti` writes, and of the type it is
    /// for where it is for some instantiations of its type only
    /// (`ImplArgs`). Kept by the impl's span for what reads the impl
    /// after (`impl_args_keys`).
    pub(super) fn impl_args_key_of(&mut self, ti: &TraitImpl) -> ImplArgs {
        if let Some(key) = self.impl_args_keys.get(&ti.span) {
            return *key;
        }
        let written = self.impl_written_args(ti, false);
        // (A trait whose method shows or encodes a value at any depth is
        // reached by the value's type alone, whatever its type arguments:
        // of it, a type has one impl. A decoder is given the type in
        // full: each instantiation may have its own `json.Decode` impl.)
        let by_type = (self.impl_trait(ti))
            .is_some_and(|tr| Self::reached_at_any_depth(tr) && !tr.is_builtin("Decode"));
        let instance = (written.head.as_ref()).filter(|head| !by_type && self.is_instance(head));
        let key = self.impl_args_key(&written.args, instance);
        self.impl_args_keys.insert(ti.span, key);
        key
    }

    /// The trait arguments `ti` writes and the type it is for, each type
    /// variable of its header a new one, with the names of the
    /// variables. What is wrong with the trait arguments is reported with
    /// `report`, else where the impl's trait arguments are resolved for
    /// good; what is wrong with the type, where the impl's self type is.
    fn impl_written_args(&mut self, ti: &TraitImpl, report: bool) -> WrittenImpl {
        let mut scratch: HashMap<Symbol, Type> = HashMap::new();
        for &name in &ti.target_param_names {
            scratch.insert(name, self.fresh_var());
        }
        let reported = self.errors.len();
        let args: Vec<Type> = (ti.trait_args.iter())
            .map(|te| self.resolve_type_expr(te, &mut scratch))
            .collect();
        if !report {
            self.errors.truncate(reported);
        }
        let reported = self.errors.len();
        let head = (self.named_type(ti.target_res, ti.target_type)).map(|written| {
            let target_type = canonical_head(&self.tables.resolver, written);
            let head = self.impl_self_type(ti, written, target_type, &mut scratch);
            crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(&head))
        });
        self.errors.truncate(reported);
        let names = (scratch.iter())
            .filter_map(|(name, ty)| match self.apply(ty) {
                Type::Var(v) => Some((v, *name)),
                _ => None,
            })
            .collect();
        WrittenImpl { args, head, names }
    }

    /// Whether the impls of `tr` are reached by the type of a value
    /// alone, at any depth of a value shown, encoded or decoded
    /// (`Display`, `json.Encode`, `json.Decode`): a type has one.
    fn reached_at_any_depth(tr: TraitKey) -> bool {
        (crate::defs::STRUCTURAL_TRAITS.iter()).any(|name| tr.is_builtin(name))
    }

    /// Whether the impl `ti` is for some instantiations of its type only
    /// (`trait Display for Box(Int)`, or through `type IB = Box(Int)`).
    pub(super) fn impl_for_instance(&mut self, ti: &TraitImpl) -> bool {
        self.enter_level();
        let written = self.impl_written_args(ti, false);
        let instance = (written.head.as_ref()).is_some_and(|head| self.is_instance(head));
        self.exit_level();
        instance
    }

    /// Report the impl `ti` of `tr` for `head`, some instantiations of
    /// the type `ty` (`trait Display for Box(Int)`), of `Display` or
    /// `json.Encode`, whose impls a value's type alone reaches: of these
    /// a type has one impl, for every instantiation.
    fn instance_impl_reached_by_type(
        &mut self,
        ti: &TraitImpl,
        tr: TraitKey,
        ty: TypeRef,
        head: &Type,
        written: &WrittenImpl,
    ) {
        let trait_name = self.impl_trait_name(ti);
        let instance = self.show_type(&self.with_names(head, &written.names));
        let done = match tr.is_builtin("Encode") {
            true => "encoded",
            false => "shown",
        };
        let params: Vec<String> = (('a'..='z').map(|c| c.to_string()))
            .take(self.type_arity(ty).unwrap_or(1))
            .collect();
        let every = format!(
            "{}({})",
            self.show_type(&Type::Generic(ty, Vec::new())),
            params.join(", ")
        );
        self.error_help(
            Code::InvalidTraitImpl,
            (
                format!(
                    "an impl of trait '{trait_name}' for '{instance}' alone cannot be: a value \
                     is {done} by the impl of its type, whatever its type arguments"
                ),
                Some(format!(
                    "write it for every instantiation: `trait {trait_name} for {every}`"
                )),
            ),
            ti.header_span,
        );
    }

    /// `ty`, each type variable by its name in `names`.
    pub(super) fn with_names(&self, ty: &Type, names: &[(TyVar, Symbol)]) -> Type {
        let mapping: HashMap<TyVar, Type> = (names.iter())
            .map(|(var, name)| {
                let rigid = RigidId {
                    var: *var,
                    name: *name,
                };
                (*var, Type::Rigid(rigid))
            })
            .collect();
        substitute_vars(&self.apply(ty), &mapping)
    }

    /// The trait `tr` at the trait arguments `args`, each type variable
    /// by its name in `names` (`_` for one without).
    fn show_named(&self, tr: TraitKey, args: &[Type], names: &[(TyVar, Symbol)]) -> String {
        let named: Vec<Type> = (args.iter())
            .map(|arg| self.with_names(arg, names))
            .collect();
        self.show_bound(tr, &named)
    }

    /// The impl of `tr` for `ty` written before that one use could mean
    /// as well as `ti`: whose trait arguments could be those `ti` writes,
    /// and whose type could be the one `ti` is for (`Box(a)` and
    /// `Box(Int)`).
    fn impl_met(
        &mut self,
        ti: &TraitImpl,
        tr: TraitKey,
        ty: TypeRef,
        args: ImplArgs,
    ) -> Option<ImplArgs> {
        let written = self.impl_written_args(ti, false);
        // (Only the earlier impls whose trait arguments, or type, could be
        // the new one's by their outer types are unified with it, in the
        // order they were written.)
        let at = self.impls_met_could_be(tr, ty, args, &written);
        let impls = self.tables.impl_args_of(tr, ty);
        let earlier: Vec<ImplArgs> = at.into_iter().map(|i| impls[i]).collect();
        (earlier.into_iter()).find(|earlier| {
            let key = (tr, ty, *earlier);
            let theirs = (self.tables.impl_trait_args.get(&key)).map_or(&[][..], Vec::as_slice);
            let (mine, theirs) = match (&written.head, self.tables.impl_self_types.get(&key)) {
                (Some(_), Some(head)) => (
                    written.full(),
                    theirs.iter().chain([head]).cloned().collect(),
                ),
                _ => (written.args.clone(), theirs.to_vec()),
            };
            *earlier == args || self.could_unify(&mine, &theirs).is_some()
        })
    }

    /// The positions, among the impls of `tr` for `ty`, of those that
    /// `impl_met` unifies with the new impl at the trait arguments `args`,
    /// which writes `written`, in order: the impl at `args` itself, and
    /// each whose outer type where their comparison starts is the new
    /// one's or a variable (`MetIndex`). Each impl is entered once, so
    /// a type with many impls of a trait costs what its impls do, not
    /// their pairs.
    fn impls_met_could_be(
        &mut self,
        tr: TraitKey,
        ty: TypeRef,
        args: ImplArgs,
        written: &WrittenImpl,
    ) -> Vec<usize> {
        let impls = self.tables.impl_args_of(tr, ty).len();
        let removed = self.tables.impl_stamp(tr, ty).removed;
        let mut index = self.impl_met_index.remove(&(tr, ty)).unwrap_or_default();
        // (Impls are added after those there are; one forgotten since the
        // index was built makes it another list.)
        if index.removed != removed || index.seen > impls {
            index = MetIndex {
                removed,
                ..MetIndex::default()
            };
        }
        for at in index.seen..impls {
            let earlier = self.tables.impl_args_of(tr, ty)[at];
            let key = (tr, ty, earlier);
            let theirs = (self.tables.impl_trait_args.get(&key)).map_or(&[][..], Vec::as_slice);
            let key = match theirs.first() {
                Some(first) => MetKey::Arg(self.outer_of(first)),
                None => MetKey::Head(
                    (self.tables.impl_self_types.get(&key).cloned())
                        .and_then(|head| self.outer_of_first_part(&head)),
                ),
            };
            index.enter(at, earlier, key);
        }
        index.seen = impls;
        let mine = match written.args.first() {
            Some(first) => MetKey::Arg(self.outer_of(first)),
            None => MetKey::Head(
                (written.head.as_ref()).and_then(|head| self.outer_of_first_part(head)),
            ),
        };
        let at = index.could_be(args, mine);
        self.impl_met_index.insert((tr, ty), index);
        at
    }

    /// The outer type of `ty` as `could_unify` reads it (canonical, its
    /// variables followed): none for what meets anything.
    fn outer_of(&self, ty: &Type) -> Option<super::solve::OuterHead> {
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
        super::solve::outer_head(&ty)
    }

    /// The outer type of the first part of the type `head` an impl is for
    /// (`Int` of `Box(Int)`), which `could_unify` compares first of two
    /// impls without trait arguments: none for what meets anything.
    fn outer_of_first_part(&self, head: &Type) -> Option<super::solve::OuterHead> {
        let head = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(head));
        super::solve::first_part(&head).and_then(super::solve::outer_head)
    }

    /// Report the impl `ti` of `tr` for `ty` at the trait arguments
    /// `args`, which one use could mean as well as the impl written before
    /// at `met`.
    fn duplicate_impl(
        &mut self,
        ti: &TraitImpl,
        tr: TraitKey,
        ty: TypeRef,
        args: ImplArgs,
        met: ImplArgs,
    ) {
        let trait_name = self.impl_trait_name(ti);
        let target = self.impl_target_name(ti, ty);
        let mine = self.impl_written_args(ti, false);
        let instance = |checker: &Self, written: &WrittenImpl| {
            (written.head.as_ref()).is_some_and(|head| checker.is_instance(head))
        };
        let written = match mine.args.is_empty() {
            true => trait_name.clone(),
            false => self.show_named(tr, &mine.args, &mine.names),
        };
        // (An impl for every tuple or every function overlaps one for
        // some of them, by its type: said as two impls for one type.)
        let every_shape = |checker: &Self, head: Option<&Type>| match head.map(|h| checker.apply(h))
        {
            Some(Type::Var(v)) => checker.shape_vars.contains_key(&v),
            Some(Type::Rigid(r)) => checker.shape_vars.contains_key(&r.var),
            _ => false,
        };
        let earlier_head = (self.impl_written.get(&(tr, ty, met)))
            .and_then(|earlier| earlier.head.clone())
            .or_else(|| self.tables.impl_self_types.get(&(tr, ty, met)).cloned());
        let shaped =
            every_shape(self, mine.head.as_ref()) || every_shape(self, earlier_head.as_ref());
        let (message, help) = if args == met || shaped {
            // (Of an impl for some instantiations of its type, the type.)
            let target = match (mine.head.as_ref()).filter(|_| instance(self, &mine) && !shaped) {
                Some(head) => self.show_type(&self.with_names(head, &mine.names)),
                None => target,
            };
            (
                format!("duplicate implementation of trait '{written}' for type '{target}'"),
                None,
            )
        } else {
            // (The trait arguments and the type a use of both would have.
            // The impls' variables by their names, as written.)
            let earlier = match self.impl_written.get(&(tr, ty, met)) {
                Some(earlier) => earlier.clone(),
                None => WrittenImpl {
                    args: (self.tables.impl_trait_args.get(&(tr, ty, met)))
                        .cloned()
                        .unwrap_or_default(),
                    head: self.tables.impl_self_types.get(&(tr, ty, met)).cloned(),
                    names: Vec::new(),
                },
            };
            let by_type = instance(self, &mine) || instance(self, &earlier);
            let (mine_all, earlier_all) = match by_type {
                true => (mine.full(), earlier.full()),
                false => (mine.args.clone(), earlier.args.clone()),
            };
            let subst = self
                .could_unify(&mine_all, &earlier_all)
                .unwrap_or_default();
            let both = WrittenImpl {
                args: Vec::new(),
                head: None,
                names: (mine.names.iter().chain(&earlier.names)).copied().collect(),
            };
            let both_all: Vec<Type> = (mine_all.iter())
                .map(|arg| {
                    let mut arg = arg.clone();
                    for _ in 0..=subst.len() {
                        arg = substitute_vars(&arg, &subst);
                    }
                    arg
                })
                .collect();
            let n = mine.args.len();
            let show = |checker: &Self, all: &[Type], names: &[(TyVar, Symbol)]| {
                let args = checker.show_named(tr, &all[..n.min(all.len())], names);
                let head =
                    (all.get(n)).map(|head| checker.show_type(&checker.with_names(head, names)));
                (args, head.unwrap_or_default())
            };
            let (earlier_args, earlier_head) = show(self, &earlier_all, &earlier.names);
            let (written_args, written_head) = show(self, &mine_all, &mine.names);
            let (both_args, both_head) = show(self, &both_all, &both.names);
            match (by_type, n) {
                (false, _) => (
                    format!(
                        "duplicate implementation of trait '{trait_name}' for type '{target}': the \
                         impls of '{earlier_args}' and '{written_args}' overlap: both are for \
                         '{both_args}'"
                    ),
                    Some(
                        "give each impl trait arguments of its own, which no other impl's could be"
                            .to_string(),
                    ),
                ),
                (true, 0) => (
                    format!(
                        "duplicate implementation of trait '{trait_name}' for type '{target}': the \
                         impls for '{earlier_head}' and '{written_head}' overlap: both are for \
                         '{both_head}'"
                    ),
                    Some(
                        "give each impl a type of its own, which no other impl's could be"
                            .to_string(),
                    ),
                ),
                (true, _) => (
                    format!(
                        "duplicate implementation of trait '{trait_name}' for type '{target}': the \
                         impls of '{earlier_args}' for '{earlier_head}' and '{written_args}' for \
                         '{written_head}' overlap: both are of '{both_args}' for '{both_head}'"
                    ),
                    Some(
                        "give each impl trait arguments or a type of its own, which no other \
                         impl's could be"
                            .to_string(),
                    ),
                ),
            }
        };
        self.error_help(Code::DuplicateDeclaration, (message, help), ti.span);
    }

    /// Whether the trait `tr` is given as many type arguments, `got`, as it
    /// has parameters, at an impl's header, a where clause or a
    /// supertrait; if not, reported at `span` in the one form for a number
    /// of type arguments, as a type's, with the trait as it is `written`
    /// there: "`Sup` takes no type arguments: write `Sup`", "`geo.Holds`
    /// takes 1 type argument here: write `geo.Holds(a)`". An impl's
    /// `header` may name the trait's parameters, a bound or a supertrait
    /// writes types: "write a type for it, as in `Holds(Int)`". (`true`
    /// for a trait not known: reported where it is named.)
    ///
    /// A bound of another number is no bare "implements Cast" check:
    /// `verify_trait_obligation` compares the arguments only at one
    /// number, so `where a: Cast(Int, String)` of `trait Cast(to)` would
    /// meet any `Cast(*)` impl.
    pub(super) fn trait_args_fit(
        &mut self,
        tr: TraitKey,
        written: (Option<Qualifier>, Symbol),
        got: usize,
        (span, header): (Span, bool),
    ) -> bool {
        let Some(info) = self.tables.traits.get(&tr) else {
            return true;
        };
        let params: Vec<String> = info.params.iter().map(|p| resolve(*p)).collect();
        if got == params.len() {
            return true;
        }
        let name = Qualifier::written(written.0, written.1);
        let n = params.len();
        let what = inference::plural(n, "type argument", "type arguments");
        let msg = match (n, header) {
            (0, _) => format!("`{name}` takes no type arguments: write `{name}`"),
            (_, true) => format!(
                "`{name}` takes {n} {what} here: write `{name}({})`",
                params.join(", ")
            ),
            // (Of a bound or a supertrait, a parameter of the trait is no
            // type the place has.)
            (1, false) => {
                format!("`{name}` takes 1 {what} here: write a type for it, as in `{name}(Int)`")
            }
            (_, false) => format!(
                "`{name}` takes {n} {what} here: write a type for each, as in `{name}({})`",
                vec!["Int"; n].join(", ")
            ),
        };
        self.error(Code::ArityMismatch, msg, span);
        false
    }
}

/// The number of type arguments of the builtin type `name` where it is
/// fixed: one of the table's (`List`, `Int`) or an opaque type of a
/// builtin module (`postgres.PgCursor`). `None` of `Tuple` and `Fn`.
fn builtin_arity(name: &str) -> Option<usize> {
    (crate::types::builtins::lookup(name).and_then(|b| b.arity))
        .map(|a| a as usize)
        .or_else(|| crate::defs::opaque_type_arity(name))
}

/// Whether the impl header argument `arg` is `_`, the argument an impl
/// of a trait of type constructors maps over.
fn is_hole(arg: &TypeExpr) -> bool {
    matches!(&arg.kind, TypeExprKind::Named { module: None, name, .. } if resolve(*name) == "_")
}

/// Where a signature writes `Self`: with a type argument somewhere
/// (`Self(a)`), and the first place without one.
#[derive(Default)]
struct SelfUses {
    applied: bool,
    bare: Option<Span>,
}

impl SelfUses {
    fn read(&mut self, te: &TypeExpr) {
        match &te.kind {
            TypeExprKind::SelfType => {
                self.bare.get_or_insert(te.span);
            }
            TypeExprKind::Generic {
                module, name, args, ..
            } => {
                if module.is_none() && resolve(*name) == "Self" {
                    self.applied = true;
                }
                for arg in args {
                    self.read(arg);
                }
            }
            TypeExprKind::Tuple(parts) => {
                for part in parts {
                    self.read(part);
                }
            }
            TypeExprKind::Function(params, ret) => {
                for part in params.iter().chain([&**ret]) {
                    self.read(part);
                }
            }
            TypeExprKind::Named { .. } => {}
        }
    }
}

/// Whether the method `method` is written with a receiver: its first
/// parameter is `self`.
fn writes_self(method: &FnDecl) -> bool {
    method.params.first().is_some_and(
        |param| matches!(&param.pattern.kind, PatternKind::Ident(n) if resolve(*n) == "self"),
    )
}

/// What the header of an impl writes, each type variable a new one
/// (`TypeChecker::impl_written_args`).
#[derive(Clone)]
pub(crate) struct WrittenImpl {
    /// Its trait arguments.
    pub(crate) args: Vec<Type>,
    /// The type it is for (`Box(a)`, `Box(Int)`), where its type is known.
    pub(crate) head: Option<Type>,
    /// The names of its type variables.
    pub(crate) names: Vec<(TyVar, Symbol)>,
}

impl WrittenImpl {
    /// Its trait arguments, then the type it is for.
    fn full(&self) -> Vec<Type> {
        self.args.iter().chain(&self.head).cloned().collect()
    }
}

/// Where `impl_met`'s comparison of two impls of a trait for a type
/// starts: the outer type of the first trait argument (`Arg`), or, of an
/// impl without trait arguments, of the first part of the type it is for
/// (`Head`: `Int` of `Box(Int)`). `None` for a variable, or what else
/// meets anything. Two impls whose outer types there differ are two that
/// no use could mean both of.
#[derive(PartialEq, Eq, Hash, Clone, Copy)]
enum MetKey {
    Arg(Option<super::solve::OuterHead>),
    Head(Option<super::solve::OuterHead>),
}

/// The impls of a trait for a type that `impl_met` has seen, by their
/// `MetKey`, as their positions among the impls (`impl_args_of`).
#[derive(Default, Clone)]
pub(crate) struct MetIndex {
    /// How many of the impls are entered, and the stamp of the last
    /// removal of one before they were (`Tables::impl_stamp`).
    seen: usize,
    removed: u64,
    /// The position of each impl, by its trait arguments.
    at_args: HashMap<ImplArgs, usize>,
    /// The impls by their key, where it names an outer type.
    keyed: HashMap<MetKey, Vec<usize>>,
    /// The impls whose key names none: every impl could be one of them.
    open: Vec<usize>,
    /// The impls with trait arguments, and those without.
    with_args: Vec<usize>,
    without_args: Vec<usize>,
}

impl MetIndex {
    /// Enter the impl at `args`, at the position `at`, by its `key`.
    fn enter(&mut self, at: usize, args: ImplArgs, key: MetKey) {
        self.at_args.entry(args).or_insert(at);
        match key {
            MetKey::Arg(_) => self.with_args.push(at),
            MetKey::Head(_) => self.without_args.push(at),
        }
        match key {
            MetKey::Arg(None) | MetKey::Head(None) => self.open.push(at),
            key => self.keyed.entry(key).or_default().push(at),
        }
    }

    /// The positions, in order, of the impls a new impl at `args` whose
    /// key is `mine` could be one of.
    fn could_be(&self, args: ImplArgs, mine: MetKey) -> Vec<usize> {
        let mut at: Vec<usize> = match mine {
            MetKey::Arg(None) | MetKey::Head(None) => return (0..self.seen).collect(),
            MetKey::Arg(Some(_)) => (self.keyed.get(&mine).into_iter().flatten())
                .chain(&self.without_args)
                .copied()
                .collect(),
            MetKey::Head(Some(_)) => (self.keyed.get(&mine).into_iter().flatten())
                .chain(&self.with_args)
                .copied()
                .collect(),
        };
        at.extend(&self.open);
        at.extend(self.at_args.get(&args));
        at.sort_unstable();
        at.dedup();
        at
    }
}

/// A part of a supertrait argument that is no type there (`Self`, a name
/// that is neither a type nor one of the trait's parameters, a parameter
/// given type arguments): what the error names it, where it is, and which
/// of the resolver's reports are about it: one at the part's whole span,
/// or for a name applied, the report of that name (at its own span or the
/// whole application's) and none of those about its arguments.
struct NoTypePart {
    what: String,
    at: Span,
    whole: Span,
    applied: bool,
}

impl NoTypePart {
    fn hides(&self, at: Span) -> bool {
        let within = |outer: Span| at.start >= outer.start && at.end <= outer.end;
        match self.applied {
            false => within(self.whole),
            true => within(self.at) || at == self.whole,
        }
    }
}

/// Every part of the supertrait argument `te` that is no type there, in
/// the order they are written: what `resolve_supertrait_args` reads as
/// no type at all.
fn no_supertrait_parts(
    te: &TypeExpr,
    params: &std::collections::HashSet<Symbol>,
    out: &mut Vec<NoTypePart>,
) {
    // (A name the resolver refused it reported.)
    let unread = |name: Symbol| {
        te.res != Some(crate::defs::Res::Error)
            && !params.contains(&name)
            && super::inference::written_type(te, name).is_none()
    };
    let part = |what: String, at: Span, applied: bool| NoTypePart {
        what,
        at,
        whole: te.span,
        applied,
    };
    match &te.kind {
        TypeExprKind::SelfType => out.push(part("'Self'".to_string(), te.span, false)),
        TypeExprKind::Named { name, .. } if unread(*name) => {
            out.push(part(format!("'{}'", resolve(*name)), te.span, false))
        }
        TypeExprKind::Generic {
            name,
            name_span,
            args,
            ..
        } if unread(*name) => {
            out.push(part(format!("'{}'", resolve(*name)), *name_span, true));
            args.iter()
                .for_each(|arg| no_supertrait_parts(arg, params, out));
        }
        // (A parameter is a type: it takes no type arguments.)
        TypeExprKind::Generic { name, .. } if params.contains(name) => {
            out.push(part(format!("'{}'", type_expr_text(te)), te.span, false))
        }
        TypeExprKind::Generic { args, .. } | TypeExprKind::Tuple(args) => args
            .iter()
            .for_each(|arg| no_supertrait_parts(arg, params, out)),
        TypeExprKind::Function(params_te, ret) => (params_te.iter())
            .chain(std::iter::once(ret.as_ref()))
            .for_each(|arg| no_supertrait_parts(arg, params, out)),
        TypeExprKind::Named { .. } => {}
    }
}

/// The impl's type as its header writes it (`Box(a)`, `m.Shape`), for a
/// message that says what `Self` is in the impl.
pub(super) fn impl_target_written(ti: &TraitImpl) -> String {
    let head = Qualifier::written(ti.target_module, ti.target_type);
    match ti.target_type_args.is_empty() {
        true => head,
        false => {
            let args: Vec<String> = ti.target_type_args.iter().map(type_expr_text).collect();
            format!("{head}({})", args.join(", "))
        }
    }
}
