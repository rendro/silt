use super::*;

/// What a function's declaration says of its type, as its body sees it:
/// each annotation variable is rigid, each part the declaration leaves
/// out is a variable the body decides.
#[derive(Debug, Clone)]
pub(crate) struct FnSig {
    pub(super) params: Vec<Type>,
    pub(super) ret: Type,
    /// The annotation variables, by name: an annotation in the body that
    /// writes one of the names means the same variable.
    pub(super) names: HashMap<Symbol, Type>,
    /// The annotation variables.
    pub(super) rigid: Vec<RigidId>,
    /// The bounds the `where` clauses declare, each on the variable an
    /// annotation variable is in the function's scheme.
    pub(super) bounds: Vec<Pred>,
    /// Whether the declaration leaves nothing out: every parameter and
    /// the result are annotated, and no annotation has a hole (a generic
    /// type written without its arguments). The function's scheme is
    /// then known before any body is checked.
    pub(super) complete: bool,
}

impl FnSig {
    /// The function's type, as its body sees it.
    pub(super) fn ty(&self) -> Type {
        Type::Fun(self.params.clone(), Box::new(self.ret.clone()))
    }
}

impl TypeChecker {
    // ── Register function declarations ──────────────────────────────

    /// The error of a function whose return type has the type variable
    /// `name` that no parameter's type has and a bound names, as it is
    /// written (`fn zero() -> a where a: Monoid`, a trait's method of
    /// that form). Which impl the bound means would be what each caller
    /// asks of it. (An inferred one: `return_only_variables`.)
    pub(super) fn return_only_variable(&mut self, name: Symbol, span: Span) {
        let n = resolve(name);
        self.error(
            Code::InvalidTypeAnnotation,
            format!(
                "type variable '{n}' in return type is not introduced by any parameter; \
                 add a `type {n}` parameter or anchor it on an existing parameter's type"
            ),
            span,
        );
    }

    /// Hold `scheme`, the inferred type of the function at `span`, to
    /// the rule its written return type is held to: an error when its
    /// return type has a type variable that no parameter's type has and
    /// a bound names, the function `name` having written no name for it
    /// (`'mk' returns `H(_)`, ...`). One that no bound
    /// names is general, as `fn e() { [] }` gives every caller the list
    /// it wants; and a return type that is a variable nothing else names
    /// is that of a body that never returns (`panic`, `process.exit`, a
    /// call of itself): `Never`, as the program would write it. A body
    /// that has an error of its own is not judged: its type is not
    /// known.
    pub(super) fn return_only_variables(&mut self, scheme: &mut Scheme, name: Symbol, span: Span) {
        let Type::Fun(params, ret) = &scheme.ty else {
            return;
        };
        let erred = self.errors.iter().any(|d| {
            d.severity == crate::diagnostic::Severity::Error
                && d.span.file == span.file
                && d.span.start >= span.start
                && d.span.end <= span.end
        });
        if erred || scheme.ty.holds_error() {
            return;
        }
        let given: Vec<TyVar> = params.iter().flat_map(free_vars_in).collect();
        // A field read in it that nothing decides is refused with its
        // annotation at the scope's end, the cause of what its result
        // leaves undecided (`fn i(p) { p.a + p.d }`): its result is an
        // error, which its callers do not judge again.
        let undecided_read = (self.wanted.iter()).any(|w| {
            !w.solved
                && matches!(&w.goal, Goal::Select { recv, .. }
                    if matches!(self.apply(recv), Type::Var(v) if scheme.vars.contains(&v)))
                && w.origin.span.file == span.file
                && w.origin.span.start >= span.start
                && w.origin.span.end <= span.end
        });
        if undecided_read {
            scheme.ty = Type::Fun(params.clone(), Box::new(Type::Error));
            scheme
                .preds
                .retain(|pred| given.iter().any(|v| pred.mentions(*v)));
            return;
        }
        // (A variable the scheme does not quantify is an outer
        // definition's, which a later one may decide.)
        if let Type::Var(v) = **ret
            && scheme.vars.contains(&v)
            && !given.contains(&v)
            && !scheme.preds.iter().any(|pred| pred.mentions(v))
        {
            scheme.ty = Type::Fun(params.clone(), Box::new(Type::Never));
            scheme.vars.retain(|var| *var != v);
            return;
        }
        // The first such variable, by the first bound that names it:
        // the function wrote no name for it, so the message shows its
        // result with `_` for what is not known.
        let bound = return_only(params, ret).into_iter().find_map(|var| {
            scheme.preds.iter().find_map(|pred| match pred {
                Pred::Trait { tr, .. } | Pred::Via { tr, .. } if pred.mentions(var) => Some(*tr),
                _ => None,
            })
        });
        let Some(tr) = bound else {
            return;
        };
        let shown = self.show_type(ret);
        let undecided = match **ret {
            Type::Var(_) => "it".to_string(),
            _ => "its `_`".to_string(),
        };
        let trait_name = self.show_trait(tr);
        self.error_help(
            Code::InvalidTypeAnnotation,
            (
                format!(
                    "'{name}' returns `{shown}`, and no parameter decides {undecided}: trait \
                     '{trait_name}' needs it, and each caller could mean another impl"
                ),
                Some(format!(
                    "annotate '{name}': add a `type` parameter for that type, or take a value \
                     of it as a parameter"
                )),
            ),
            span,
        );
    }

    /// The definition of the module's function `name` (of a host
    /// module, its host function).
    fn fn_def_id(&self, name: Symbol) -> Option<crate::defs::DefId> {
        let defs = self.defs.as_ref()?;
        (defs.named(self.module, name).iter().copied()).find(|id| {
            matches!(
                defs.get(*id).kind,
                crate::defs::DefKind::Fn | crate::defs::DefKind::Host
            )
        })
    }

    /// The error of the `where` clause `type_param: trait_name` of the
    /// function or method `f` whose signature does not write the
    /// variable. `of_impl` is the type of the impl a method is in: its
    /// header may introduce the variable too. The help names a parameter
    /// without a type to write it on, if there is one.
    pub(super) fn where_not_introduced(
        &mut self,
        f: &FnDecl,
        type_param: Symbol,
        trait_name: Symbol,
        of_impl: Option<Symbol>,
    ) {
        if self.where_subject_is_type(type_param, f.span) {
            return;
        }
        let (shown, place) = match of_impl {
            Some(target) => (
                format!("{}.{}", resolve(target), f.name),
                "its signature or the impl's type",
            ),
            None => (resolve(f.name), "its signature"),
        };
        let untyped = (f.params.iter())
            .filter(|p| p.ty.is_none() && !matches!(p.kind, ParamKind::Type))
            .find_map(|p| match &p.pattern.kind {
                PatternKind::Ident(n) if resolve(*n) != "self" => Some(resolve(*n)),
                _ => None,
            });
        let help = match untyped {
            Some(name) => format!(
                "write it as the type of a parameter (`{name}: {type_param}`), or remove the \
                 bound `{type_param}: {trait_name}`"
            ),
            None => format!(
                "write it in the type of a parameter or of the result, or remove the bound \
                 `{type_param}: {trait_name}`"
            ),
        };
        self.where_not_written(type_param, (&format!("'{shown}'"), place), help, f.span);
    }

    /// The error of a `where` clause on `type_param`, a variable that
    /// `place` of the function, method or impl `shown` does not write.
    pub(super) fn where_not_written(
        &mut self,
        type_param: Symbol,
        (shown, place): (&str, &str),
        help: String,
        span: Span,
    ) {
        self.error_help(
            Code::InvalidTypeAnnotation,
            (
                format!(
                    "type variable '{type_param}' in the where clause of {shown} is not in \
                     {place}"
                ),
                Some(help),
            ),
            span,
        );
    }

    /// Whether the subject of a `where` clause is a type, not a variable
    /// (`where Int: Show2`), at a function, a method or an impl's header:
    /// then reported at `span`. (Whether the type implements the trait is
    /// the uses' to say.)
    pub(super) fn where_subject_is_type(&mut self, type_param: Symbol, span: Span) -> bool {
        if !resolve(type_param).starts_with(char::is_uppercase) {
            return false;
        }
        let message = format!(
            "a where clause bounds a type variable; `{type_param}` is a type, not a variable: \
             drop the bound"
        );
        self.error(Code::InvalidTypeAnnotation, message, span);
        true
    }

    /// The bounds of `f` that pass a dictionary, as its `where` clauses
    /// write them: of a trait that has dictionaries, on a variable its
    /// parameters or its result write. (A bound on another variable is
    /// an error of its own.)
    pub(super) fn written_bounds(&self, f: &FnDecl) -> usize {
        self.written_bounds_of(f, |_| true)
    }

    /// Of [`written_bounds`](Self::written_bounds), those of `Number`.
    pub(super) fn written_number_bounds(&self, f: &FnDecl) -> usize {
        self.written_bounds_of(f, |t| t.is_builtin("Number"))
    }

    fn written_bounds_of(&self, f: &FnDecl, of: impl Fn(TraitKey) -> bool) -> usize {
        let mut vars = Vec::new();
        for te in (f.params.iter().filter_map(|p| p.ty.as_ref())).chain(f.return_type.as_ref()) {
            super::names::type_vars_of(te, &mut vars);
        }
        let mut vars: std::collections::HashSet<Symbol> = vars.into_iter().collect();
        vars.extend(
            f.params
                .iter()
                .filter_map(|p| match (&p.kind, &p.pattern.kind) {
                    (ParamKind::Type, PatternKind::Ident(name)) => Some(*name),
                    _ => None,
                }),
        );
        (f.where_clauses.iter())
            .filter(|wc| vars.contains(&wc.type_param))
            .filter(|wc| {
                (self.named_trait(wc.trait_res, wc.trait_name))
                    .is_some_and(|t| super::evidence::has_dictionary(t) && of(t))
            })
            .count()
    }

    /// Refuse the function or method `f` of `params` parameters and
    /// `bounds` bounds that pass a dictionary when they are more than a
    /// function has, with the compiler's text: it does not run, so its
    /// body is not checked (`refused_bodies`). Whether it was refused.
    pub(super) fn refuse_past_bounds(&mut self, f: &FnDecl, params: usize, bounds: usize) -> bool {
        let Some(refusal) = crate::bytecode::emit::bounds_past_limit(params, bounds, f.span) else {
            return false;
        };
        self.errors.push(refusal);
        self.refused_bodies.insert(f.body.span);
        true
    }

    /// The signature of the refused function `f` as its callers see it:
    /// of its parameters, each of an unknown type, to an unknown type.
    fn refused_signature(&mut self, f: &FnDecl, env: &mut TypeEnv) -> FnSig {
        let sig = FnSig {
            params: vec![Type::Error; f.params.len()],
            ret: Type::Error,
            names: HashMap::new(),
            rigid: Vec::new(),
            bounds: Vec::new(),
            complete: true,
        };
        env.define(
            f.name,
            Scheme {
                vars: Vec::new(),
                preds: Vec::new(),
                ty: sig.ty(),
            },
        );
        sig
    }

    /// The written signature `ty` of the function or method `f` held to
    /// the limit of a type as a whole, at its name (a use holds each
    /// part alone, `apply`).
    pub(super) fn signature_whole(&mut self, ty: &Type, f: &FnDecl) {
        use crate::types::canonical::{EXPANSION_LIMIT, size_within};
        if !ty.holds_error() && size_within(ty, &HashMap::new()) > EXPANSION_LIMIT {
            let message = super::typeexpr::too_large_text();
            (self.errors).push(Diagnostic::error(
                Code::InvalidTypeAnnotation,
                f.name_span,
                message,
            ));
        }
    }

    /// Read the signature of `f`. A function with a complete signature
    /// (see [`FnSig::complete`]) is bound in `env` with its scheme; any
    /// other is bound when its body is checked, in the order the
    /// definitions refer to each other.
    pub(super) fn register_fn_decl(&mut self, f: &FnDecl, env: &mut TypeEnv) -> FnSig {
        // Recovery-stub special case (Option B): record the name and bind
        // its signature just like a real fn, so downstream references in
        // unrelated code do not cascade into "undefined variable" errors.
        // What is wrong with the signature of one is not said: the
        // syntax error that cut it short is its error, and what was read
        // of it may be a part of what was meant (`-> Result` of `->
        // Result<Int, String>`).
        if f.is_recovery_stub {
            self.recovery_stub_names.insert(f.name);
            let said = self.errors.len();
            let sig = self.register_fn_signature(f, env);
            self.errors.truncate(said);
            return sig;
        }
        self.register_fn_signature(f, env)
    }

    /// `register_fn_decl` of any function.
    fn register_fn_signature(&mut self, f: &FnDecl, env: &mut TypeEnv) -> FnSig {
        // A function of more parameters and bounds than a function can
        // have does not run: its signature is read for its own errors,
        // and its body is not checked (`refuse_past_bounds`).
        // (A `Number` bound passes a dictionary only where the body
        // reads it, `settle_silent_numbers`: the compiler counts it then.)
        let written = self.written_bounds(f) - self.written_number_bounds(f);
        let refused = self.refuse_past_bounds(f, f.params.len(), written);
        let applied = self.check_signature_kinds(f);
        if let Some(id) = self.fn_def_id(f.name) {
            let type_params = (f.params.iter().enumerate())
                .filter_map(|(i, param)| match (&param.kind, &param.pattern.kind) {
                    (ParamKind::Type, PatternKind::Ident(name)) => Some((i, *name)),
                    _ => None,
                })
                .collect();
            self.tables.fn_type_params.insert(id, type_params);
        }
        let outer_signature = std::mem::replace(&mut self.resolving_signature, true);
        let mut param_map = HashMap::new();
        let mut param_types = Vec::new();

        // B2: populate the span hint used by `resolve_type_expr` for any
        // arity error on parameter / return type annotations.
        let prev_type_span = self.current_type_anno_span.replace(f.span);
        for param in &f.params {
            let ty = match param.kind {
                ParamKind::Type => {
                    // `type a` parameter — seed `a` as a fresh type variable
                    // in `param_map` so it is in scope for the rest of the
                    // signature and any where clauses. The parameter's own
                    // compile-time type is the runtime type descriptor
                    // `TypeOf(a)`, which unifies with record / primitive
                    // descriptors at call sites.
                    let name = match &param.pattern.kind {
                        PatternKind::Ident(n) => *n,
                        _ => unreachable!("parser guarantees `type` params use an Ident pattern"),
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
                    } else if f.is_recovery_stub {
                        // What a recovery stub was meant to take is not
                        // known: no use of it is judged.
                        Type::Error
                    } else {
                        self.fresh_var()
                    }
                }
            };
            param_types.push(ty);
        }

        // Binding rule: a lowercase type variable of the written return
        // annotation that no parameter introduces (regular annotation or
        // `type a`) and a where clause names is an error, once the where
        // clauses are read. Detected by snapshotting `param_map` before
        // resolving the return annotation: any new key added afterwards
        // is a variable that only appears in the return.
        let pre_return_keys: std::collections::HashSet<Symbol> =
            param_map.keys().copied().collect();
        let ret_type = if let Some(te) = &f.return_type {
            // `-> Never`, the whole annotation, is the one place a
            // program writes `Never`.
            let never = matches!(&te.kind, TypeExprKind::Named { module: None, name, .. }
                if resolve(*name) == "Never");
            let prev_never = std::mem::replace(&mut self.never_return, never);
            let resolved = self.resolve_type_expr(te, &mut param_map);
            self.never_return = prev_never;
            resolved
        } else if f.is_recovery_stub {
            // Nor what it was meant to give: `inc(1) + inc(2)` of a
            // stub `inc` asks no bound of its result.
            Type::Error
        } else {
            self.fresh_var()
        };
        self.current_type_anno_span = prev_type_span;
        self.resolving_signature = outer_signature;
        self.remember_constructor_labels(applied, &param_map);

        let fn_type = Type::Fun(param_types.clone(), Box::new(ret_type.clone()));
        self.signature_whole(&fn_type, f);
        let mut bounds: Vec<Pred> = Vec::new();

        // Each where clause is a predicate of the scheme. Its type
        // variable must be one the signature's annotations write; its
        // trait arguments (`a: TryInto(b)`) are resolved through
        // `param_map`.
        for wc in &f.where_clauses {
            // (The registry's bounds name traits declared after it.)
            if !self.registry_rows {
                self.judge_bound(wc, f.span);
            }
            let type_param = &wc.type_param;
            let trait_name = &wc.trait_name;
            let trait_args = &wc.trait_args;
            if let Some(ty) = param_map.get(type_param) {
                let resolved = self.apply(ty);
                // Of an unknown trait (reported above), what the variable
                // is bounded by is not known.
                if let Type::Var(tv) = resolved
                    && self
                        .named_trait(wc.trait_res, *trait_name)
                        .is_none_or(|t| !self.tables.traits.contains_key(&t))
                {
                    self.unknown_bounds.insert(tv);
                }
                // A type is bounded by a trait of types, a type
                // constructor by a trait of type constructors.
                if let Type::Var(tv) = resolved
                    && let Some(tr) = self.named_trait(wc.trait_res, *trait_name)
                    && !self.bound_fits_kind(&resolved, (*type_param, true), tr, wc.trait_name_span)
                {
                    self.unknown_bounds.insert(tv);
                    continue;
                }
                if let Type::Var(tv) = resolved
                    && let Some(trait_name) = self.named_trait(wc.trait_res, *trait_name)
                {
                    let args: Vec<Type> = trait_args
                        .iter()
                        .map(|te| self.resolve_type_expr(te, &mut param_map))
                        .collect();
                    bounds.push(Pred::Trait {
                        tr: trait_name,
                        args,
                        subject: Type::Var(tv),
                        asker: Asker::of_bound(trait_name, tv).map(|asker| Asker {
                            passer: Some(f.name),
                            ..asker
                        }),
                    });
                }
            } else {
                self.where_not_introduced(f, *type_param, *trait_name, None);
            }
        }

        // (In one order, whatever order the clauses are written in.)
        let mut none = vec![(); bounds.len()];
        let written = bounds.clone();
        super::scheme::order_trait_preds(&fn_type, &mut bounds, &mut none, &written);

        let written_return_only: Vec<(Symbol, TyVar)> = (param_map.iter())
            .filter(|(name, _)| !pre_return_keys.contains(*name))
            .filter_map(|(name, ty)| match ty {
                Type::Var(v) => Some((*name, *v)),
                _ => None,
            })
            .collect();
        let result_only = return_only(&param_types, &ret_type);
        for (name, var) in written_return_only {
            if !self.registry_rows
                && result_only.contains(&var)
                && bounds.iter().any(|pred| pred.mentions(var))
            {
                self.return_only_variable(name, f.span);
            }
        }

        // The annotation variables: rigid in the body.
        let mut rigid: Vec<RigidId> = Vec::new();
        let mut names: HashMap<Symbol, Type> = HashMap::new();
        let mut body_view: HashMap<TyVar, Type> = HashMap::new();
        for (name, ty) in &param_map {
            let Type::Var(var) = ty else { continue };
            let id = RigidId {
                var: *var,
                name: *name,
            };
            if !self.registry_rows {
                // What the body asks of the variable for the builtins it
                // gives it to, each use asks of the type it gives.
                bounds.push(Pred::Given {
                    subject: Type::Var(*var),
                    given: *var,
                    written: None,
                    passer: f.name,
                    body: None,
                    group: None,
                });
            }
            rigid.push(id);
            names.insert(*name, Type::Rigid(id));
            body_view.insert(*var, Type::Rigid(id));
        }
        rigid.sort_by_key(|r| r.var);
        let annotated = f
            .params
            .iter()
            .all(|p| matches!(p.kind, ParamKind::Type) || p.ty.is_some())
            && f.return_type.is_some();
        let free = free_vars_in(&fn_type);
        // A recovery stub and a host function have no body: what they
        // leave out is never decided, so it is general.
        let bodiless = f.is_recovery_stub || self.signatures_only;
        let complete = bodiless || (annotated && free.iter().all(|v| body_view.contains_key(v)));
        if refused {
            return self.refused_signature(f, env);
        }
        if complete {
            // A variable only a bound's trait arguments name
            // (`where a: TryInto(b)`) is the scheme's as well.
            let mut scheme_vars: Distinct<TyVar> = free.into_iter().collect();
            for pred in &bounds {
                for v in pred.args().iter().flat_map(free_vars_in) {
                    scheme_vars.push(v);
                }
            }
            let scheme_vars = scheme_vars.items;
            env.define(
                f.name,
                Scheme {
                    vars: scheme_vars,
                    preds: bounds.clone(),
                    ty: fn_type,
                },
            );
        }
        FnSig {
            params: param_types
                .iter()
                .map(|t| substitute_vars(t, &body_view))
                .collect(),
            ret: substitute_vars(&ret_type, &body_view),
            names,
            rigid,
            bounds,
            complete,
        }
    }
}

/// The type variables of the return type `ret` of a function of the
/// parameters `params` that only its results hold: none of `params` has
/// it, and no parameter of a function type inside `ret` has it either
/// (`a` of `Fn(String) -> Fn(List(a)) -> List(String)` is the returned
/// closure's caller's to give).
pub(super) fn return_only(params: &[Type], ret: &Type) -> Vec<TyVar> {
    // (Sets: a signature may have thousands of variables.)
    fn results(ty: &Type, given: &mut Distinct<TyVar>, out: &mut Vec<TyVar>) {
        match ty {
            Type::Fun(params, ret) => {
                (params.iter().flat_map(free_vars_in)).for_each(|v| {
                    given.push(v);
                });
                results(ret, given, out);
            }
            Type::Container(c) => c.parts().for_each(|t| results(t, given, out)),
            Type::Generic(_, args) => args.iter().for_each(|t| results(t, given, out)),
            other => out.extend(free_vars_in(other)),
        }
    }
    let mut given: Distinct<TyVar> = params.iter().flat_map(free_vars_in).collect();
    let mut out = Vec::new();
    results(ret, &mut given, &mut out);
    let mut only: Distinct<TyVar> = Distinct::default();
    for var in out {
        if !given.contains(&var) {
            only.push(var);
        }
    }
    only.items
}
