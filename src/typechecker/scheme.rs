use super::*;

impl TypeChecker {
    /// Whether the module checked sees the record type `ty`: its own (in
    /// a REPL cell, an earlier cell's), a public one of a module it
    /// imports, a builtin module's it imports.
    fn sees_record(&self, ty: TypeRef) -> bool {
        let Some(def) = self.def(ty.id.0) else {
            return false;
        };
        // (In a REPL cell, also an earlier cell's not declared again.)
        if def.module == self.module || (self.is_cell && self.named_types.contains(&ty.id.0)) {
            return true;
        }
        if def.module.builtin_name().is_some() {
            return self.builtin_imports.contains(&def.module);
        }
        def.module.is_builtin()
            || (def.vis == crate::defs::Vis::Pub && self.seen_modules.contains(&def.module))
    }

    /// The help of a field read whose record nothing decides: the
    /// annotation to write (`user: User`), with each record type in sight
    /// that has the field; for a call the checker read as a field
    /// because traits have a method of the name that makes a value, also
    /// the type parameter that calls the method.
    fn annotate_record_help(&self, field: Symbol, at: &super::solve::ReadAt) -> String {
        let mut types: Vec<String> = (self.tables.records.iter())
            .filter(|(ty, rec)| {
                rec.fields.iter().any(|(n, _)| *n == field) && self.sees_record(**ty)
            })
            .map(|(ty, _)| {
                let params = (self.tables.record_param_var_ids.get(ty)).map_or(0, Vec::len);
                let args: Vec<String> = (b'a'..)
                    .take(params)
                    .map(|c| (c as char).to_string())
                    .collect();
                match args.is_empty() {
                    true => self.written_type(*ty),
                    false => format!("{}({})", self.written_type(*ty), args.join(", ")),
                }
            })
            .collect();
        types.sort();
        types.dedup();
        let record = match (at.name, types.as_slice()) {
            // (A name a plain `let` binds takes the annotation there.)
            (Some((_, false)), types) if let Some(name) = at.let_name => {
                let written: Vec<String> = match types {
                    [] => vec![format!("`let {name}: SomeRecord`")],
                    types => types
                        .iter()
                        .map(|ty| format!("`let {name}: {ty}`"))
                        .collect(),
                };
                format!("annotate the record: {}", written.join(" or "))
            }
            // (A name bound by a pattern takes no annotation where it is
            // bound: the value it comes from is annotated.)
            (Some((name, false)), []) => {
                format!("annotate the value `{name}` comes from with its record type")
            }
            (Some((name, false)), types) => format!(
                "annotate the value `{name}` comes from with its record type, `{}`",
                types.join("` or `")
            ),
            (name, types) => {
                let name = name.map_or_else(|| "r".to_string(), |(name, _)| resolve(name));
                let written: Vec<String> = match types {
                    [] => vec![format!("`{name}: SomeRecord`")],
                    types => types.iter().map(|ty| format!("`{name}: {ty}`")).collect(),
                };
                format!("annotate the record: {}", written.join(" or "))
            }
        };
        match self.type_parameter_help(at) {
            Some(how) => format!("{record}; or, {how}"),
            None => record,
        }
    }

    /// For a call the checker read as a field because traits have a
    /// method of the name that makes a value (`t.mk()`): the type
    /// parameter that calls the method instead, "for the method of trait
    /// 'A': give 'go' a type parameter ...".
    pub(super) fn type_parameter_help(&self, at: &super::solve::ReadAt) -> Option<String> {
        let first = at.traits.first().copied()?;
        let param = at
            .name
            .map_or_else(|| "t".to_string(), |(name, _)| resolve(name));
        let of: Vec<String> = (at.traits.iter())
            .map(|t| format!("trait '{}'", self.show_trait(*t)))
            .collect();
        let bound = self.show_trait(first);
        let named = at
            .function
            .filter(|(_, declared)| *declared)
            .map(|(name, _)| name);
        let how = match (self.of_constructors_trait(first), named) {
            (true, function) => {
                let a = if param == "a" { "b" } else { "a" };
                let example = format!(
                    "`fn wrap(x: {a}, type {param}) -> {param}({a}) where {param}: {bound}`"
                );
                match function {
                    Some(function) => format!(
                        "give '{function}' a type parameter with its bound, and write it with \
                         its type argument, as in {example}"
                    ),
                    None => format!(
                        "a closure cannot take a type parameter: declare a named function with \
                         one and its bound, as in {example}"
                    ),
                }
            }
            (false, Some(function)) => format!(
                "give '{function}' a type parameter with its bound, \
                 `fn {function}(type {param}) where {param}: {bound}`"
            ),
            (false, None) => format!(
                "a closure cannot take a type parameter: declare a named function with one and \
                 its bound, `where {param}: {bound}`"
            ),
        };
        Some(format!("for the method of {}: {how}", of.join(" or of ")))
    }

    // ── Generalization / Instantiation ──────────────────────────────

    /// Generalize a type into a scheme: quantify its unresolved variables
    /// that nothing outside the scope `exit_level` just left mentions
    /// (see [`TyVarSupply`]). The predicates the scope's uses still owe
    /// for a quantified variable (`let f = constrained_fn`,
    /// `fn wrap(x) { constrained_fn(x) }`) are the scheme's: each use of
    /// it owes them again.
    pub(super) fn generalize(&mut self, ty: &Type) -> Scheme {
        // What the scope owes for a subject it has decided since is
        // checked first: what that leaves owed is on variables.
        self.decide_closed();
        self.generalize_decided(ty)
    }

    /// The scheme of a `let` inside a function. A `?`, an update, a
    /// field read or a call of a method several traits declare that
    /// still waits for its type is not decided here: the function goes on, and a use of the
    /// `let` may decide it. So the `let` is not general in what such a
    /// goal mentions.
    pub(super) fn generalize_local(&mut self, ty: &Type) -> Scheme {
        self.reopen_level();
        self.solve_wanted(self.closed_mark);
        self.close_level();
        // (A call of a method one trait declares, or none, is decided as
        // anywhere: the `let` is general in a receiver bounded by the
        // trait.)
        self.decide_tries();
        for i in self.closed_mark..self.wanted.len() {
            if self.wanted[i].solved {
                continue;
            }
            let mentioned: Vec<Type> = match &self.wanted[i].goal {
                // A use whose trait arguments are still undecided: what
                // decides them may come later in the definition, so the
                // `let` is not general in them.
                Goal::Pred(Pred::Trait {
                    tr, args, subject, ..
                }) if !matches!(self.apply(subject), Type::Var(_) | Type::Rigid(_))
                    && self.waits_for_trait_args(*tr, subject, args) =>
                {
                    args.clone()
                }
                Goal::Pred(_) => continue,
                Goal::Select {
                    recv, args, result, ..
                } => (args.iter().flatten())
                    .chain([recv, result])
                    .cloned()
                    .collect(),
                Goal::Update { base, value, .. } => vec![base.clone(), value.clone()],
                Goal::Try { operand, ok, ret } => {
                    ret.iter().chain([operand, ok]).cloned().collect()
                }
            };
            for ty in mentioned {
                self.keep_monomorphic(&ty);
            }
        }
        self.generalize_decided(ty)
    }

    fn generalize_decided(&mut self, ty: &Type) -> Scheme {
        let fixed = self.fix_statement_calls(false);
        self.recheck_fixed(&fixed, |checker| {
            checker.reopen_level();
            checker.solve_wanted(checker.closed_mark);
            checker.close_level();
        });
        let ty = self.apply(ty);
        let mut vars: Vec<TyVar> = free_vars_in(&ty)
            .into_iter()
            .filter(|v| self.tables.vars.is_generalizable(*v))
            .collect();
        let mut preds: Vec<Pred> = Vec::new();
        // The module of each predicate, if another module's definition
        // owes it (`let_owners`).
        let mut owners: Vec<Option<crate::defs::ModuleId>> = Vec::new();
        // The evidence of each trait predicate the scheme takes: a bound
        // of the definition.
        let mut taken = Vec::new();
        // The variables of a function's parameters: a type one of them
        // gives a builtin, the function passes on.
        let passed: Vec<TyVar> = match (&ty, self.passing_on) {
            (Type::Fun(params, _), Some(_)) => params.iter().flat_map(free_vars_in).collect(),
            _ => Vec::new(),
        };
        let passer_of = |owner: Option<Symbol>, subject: TyVar| match passed.contains(&subject) {
            true => self.passing_on,
            false => owner,
        };
        // A trait method's call: the function passes on what its
        // parameters give the method beyond the receiver (a function that
        // returns a closure making the call passes nothing on).
        let via_passer = |owner: Option<Symbol>, receiver: &Type, method_ty: &Type| {
            let receiver = free_vars_in(receiver);
            let given = free_vars_in(method_ty)
                .into_iter()
                .filter(|v| !receiver.contains(v));
            match given.into_iter().any(|v| passed.contains(&v)) {
                true => self.passing_on,
                false => owner,
            }
        };
        // What no bound of the scheme can say, reported once the
        // scheme's predicates are taken.
        let mut refused = Vec::new();
        if !vars.is_empty() {
            for i in self.closed_mark..self.wanted.len() {
                if self.wanted[i].solved {
                    continue;
                }
                let Goal::Pred(pred) = &self.wanted[i].goal.clone() else {
                    continue;
                };
                // A trait method called on an annotation variable of the
                // enclosing function, by a closure general in the type it
                // gives (`{ t -> l.load(t) }`): each use of the closure
                // owes it at the type that use gives.
                if let Pred::Via {
                    receiver,
                    method_ty,
                    ..
                } = pred
                    && !matches!(self.apply(receiver), Type::Var(_))
                {
                    let method_ty = self.apply(method_ty);
                    let receiver_ty = self.apply(receiver);
                    let mentioned = free_vars_in(&method_ty)
                        .into_iter()
                        .chain(free_vars_in(&receiver_ty));
                    if mentioned.into_iter().any(|v| vars.contains(&v)) {
                        self.wanted[i].solved = true;
                        if let Pred::Via {
                            tr, method, passer, ..
                        } = pred
                        {
                            let passer = via_passer(*passer, &receiver_ty, &method_ty);
                            let at = given_at(&method_ty, self.wanted[i].origin.span);
                            let pred = Pred::Via {
                                tr: *tr,
                                method: *method,
                                receiver: receiver_ty,
                                method_ty,
                                passer,
                                at,
                            };
                            take_pred(&mut preds, &mut owners, pred, None);
                        }
                    }
                    continue;
                }
                // A trait owed of a type constructor variable the scheme
                // quantifies, applied (`m(Int)`): no bound of the scheme
                // can say it, as no annotation can.
                if let Pred::Trait {
                    tr, args, subject, ..
                } = pred
                    && let Type::App(head, _) = self.apply(subject)
                    && matches!(self.apply(&head), Type::Var(m) if vars.contains(&m))
                {
                    self.wanted[i].solved = true;
                    let args: Vec<Type> = args.iter().map(|t| self.apply(t)).collect();
                    let subject = self.apply(subject);
                    refused.push((*tr, args, subject, self.wanted[i].origin));
                    continue;
                }
                let Type::Var(subject) = self.apply(pred.subject()) else {
                    continue;
                };
                if !vars.contains(&subject) {
                    continue;
                }
                self.wanted[i].in_scheme = true;
                if let Pred::Trait { tr, args, .. } = pred {
                    let node = super::evidence::EvNode::Bound {
                        var: subject,
                        tr: *tr,
                        args: args.iter().map(|t| self.apply(t)).collect(),
                    };
                    taken.push((self.wanted[i].ev, node));
                }
                // A `json.Encode` the body owes: each way it hands the
                // type to, for the note of a refusal at a use
                // (`encoded_through`).
                if let Pred::Trait { tr, .. } = pred
                    && tr.is_builtin("Encode")
                    && let Some(asker) = self.encode_asker(i)
                {
                    let mut owners = self.owners_at(Some(self.wanted[i].ev));
                    owners.retain(|module| module.builtin_name().is_none());
                    self.encode_askers
                        .entry(subject)
                        .or_default()
                        .push((owners, asker));
                }
                // A `json.Decode` the body owes for a function or method
                // it gives a parameter's type to, which the definition
                // passes on: the scheme's variable asks what that one
                // asks, as a declared bound does, so a note names every
                // link (`passed_through`). Of two it passes it on to, the
                // first in the body is the one a note names.
                let asker = match pred {
                    Pred::Trait {
                        asker: Some(asker), ..
                    } if passed.contains(&subject) && self.passing_on.is_some() => {
                        self.bound_askers.entry(subject).or_insert(*asker);
                        Some(Asker {
                            by: Asked::Bound(subject),
                            passer: self.passing_on,
                        })
                    }
                    Pred::Trait { asker, .. } => asker.map(|asker| Asker {
                        passer: passer_of(asker.passer, subject),
                        ..asker
                    }),
                    _ => None,
                };
                let pred = match pred {
                    // (The definition passes a `json.Decode` it owes of
                    // a parameter's type on.)
                    Pred::Trait { tr, args, .. } => Pred::Trait {
                        tr: *tr,
                        args: args.iter().map(|t| self.apply(t)).collect(),
                        subject: Type::Var(subject),
                        asker,
                    },
                    // The definition passes the type on to the builtin;
                    // each use names its own type (`written`).
                    // (Through the function it passed it to: `tw` passes
                    // it to `tonly`, `passer_path`.)
                    Pred::Builtin { check, passer, .. } => Pred::Builtin {
                        check: check.unwritten(),
                        subject: Type::Var(subject),
                        passer: match (passer_of(*passer, subject), *passer) {
                            (Some(outer), Some(inner)) if outer != inner => {
                                let (head, links) = super::builtin_checks::passer_path(inner);
                                let links: Vec<Symbol> =
                                    std::iter::once(head).chain(links).collect();
                                Some(super::builtin_checks::join_passer_path(outer, &links))
                            }
                            (outer, _) => outer,
                        },
                    },
                    Pred::Via {
                        tr,
                        method,
                        method_ty,
                        passer,
                        ..
                    } => Pred::Via {
                        tr: *tr,
                        method: *method,
                        receiver: Type::Var(subject),
                        method_ty: self.apply(method_ty),
                        passer: via_passer(*passer, &Type::Var(subject), &self.apply(method_ty)),
                        at: given_at(&self.apply(method_ty), self.wanted[i].origin.span),
                    },
                    Pred::Given {
                        given,
                        passer,
                        body,
                        group,
                        ..
                    } => Pred::Given {
                        subject: Type::Var(subject),
                        given: *given,
                        written: None,
                        passer: passer_of(Some(*passer), subject).unwrap_or(*passer),
                        body: *body,
                        group: *group,
                    },
                };
                let owner = self.owed_for.get(&self.wanted[i].ev).copied();
                // (The modules a json bound taken into the scheme reaches,
                // for a use in another module: `let k = mail.load`.)
                let json_key = match &pred {
                    Pred::Trait {
                        tr,
                        subject: Type::Var(v),
                        ..
                    } if Self::is_decode(*tr) || tr.is_builtin("Encode") => {
                        Some((*v, tr.is_builtin("Encode")))
                    }
                    Pred::Builtin {
                        check: BuiltinCheck::Decodes { .. },
                        subject: Type::Var(v),
                        ..
                    } => Some((*v, false)),
                    _ => None,
                };
                if let Some(key) = json_key {
                    let mut found = self.owners_at(Some(self.wanted[i].ev));
                    found.retain(|module| module.builtin_name().is_none());
                    let known = self
                        .scheme_owners
                        .entry(key)
                        .or_insert_with(|| found.clone());
                    known.retain(|module| found.contains(module));
                }
                take_pred(&mut preds, &mut owners, pred, owner);
            }
            // A type the scope gives a function's annotation variable,
            // if the definition is general in it.
            // (The types one use gives belong together: a use the
            // definition is general in goes into the scheme whole, with
            // the types it gives that are known already.)
            let mut general: HashMap<usize, Option<Symbol>> = HashMap::new();
            for k in self.given_closed..self.given_waiting.len() {
                let use_ = &self.given_waiting[k];
                let mentioned = free_vars_in(&self.apply(&use_.subject));
                if mentioned.iter().any(|v| vars.contains(v)) {
                    let passes = mentioned.iter().any(|v| passed.contains(v));
                    let passer = general.entry(use_.use_id).or_insert(None);
                    if passes {
                        *passer = self.passing_on;
                    }
                }
            }
            for k in self.given_closed..self.given_waiting.len() {
                let use_ = &self.given_waiting[k];
                let Some(passer) = general.get(&use_.use_id) else {
                    continue;
                };
                let pred = Pred::Given {
                    subject: self.apply(&use_.subject),
                    given: use_.given,
                    written: None,
                    passer: passer.unwrap_or(use_.passer),
                    body: use_.body,
                    group: Some(use_.use_id),
                };
                let owner = use_.owner;
                take_pred(&mut preds, &mut owners, pred, owner);
                // (Each use of the definition owes it now.)
                self.given_waiting[k].taken = true;
            }
            // A variable only a predicate's trait arguments mention is
            // the scheme's as well.
            for pred in &preds {
                for v in pred.args().iter().flat_map(free_vars_in) {
                    if self.tables.vars.is_generalizable(v) && !vars.contains(&v) {
                        vars.push(v);
                    }
                }
            }
        }
        for (ev, node) in taken {
            self.ev_set(Some(ev), node);
        }
        // (One error for one type at one place, as `solve_wanted` says.)
        for (tr, args, subject, origin) in refused {
            if self.lacking.insert((origin.span, self.show_type(&subject))) {
                self.applied_constructor_var(tr, &args, &subject, origin);
            }
        }
        self.generalized_owners = owners;
        Scheme { vars, preds, ty }
    }

    /// The scheme of a top-level function whose body is checked: `ty`,
    /// its type as its body sees it, with the annotation variables
    /// quantified again and bounded as its `where` clauses say (`bounds`).
    pub(super) fn generalize_fn(&mut self, ty: &Type, bounds: &[Pred]) -> Scheme {
        let (ty, rigid_vars) = unrigidify(&self.apply(ty));
        let mut scheme = self.generalize(&ty);
        // A trait method's call on the function's own annotation variable
        // that a closure it returns makes: on the variable the scheme
        // quantifies.
        let own = |ty: &Type| {
            map_rigid(ty, &mut |r| match rigid_vars.contains(&r.var) {
                true => Type::Var(r.var),
                false => Type::Rigid(r),
            })
        };
        for pred in &mut scheme.preds {
            if let Pred::Via {
                receiver,
                method_ty,
                ..
            } = pred
            {
                *receiver = own(receiver);
                *method_ty = own(method_ty);
            }
        }
        for v in rigid_vars {
            if !scheme.vars.contains(&v) {
                scheme.vars.push(v);
            }
        }
        for bound in bounds {
            if matches!(bound.subject(), Type::Var(v) if scheme.vars.contains(v))
                && !scheme.preds.contains(bound)
            {
                scheme.preds.push(bound.clone());
            }
        }
        let mut owners = std::mem::take(&mut self.generalized_owners);
        owners.resize(scheme.preds.len(), None);
        order_trait_preds(&scheme.ty, &mut scheme.preds, &mut owners, bounds);
        self.generalized_owners = owners;
        self.keep_owners(&scheme);
        scheme
    }

    /// Keep, for `scheme`, generalised last, the module of each variable
    /// and predicate that came from a use of another module's definition
    /// (`let_owners`): each use of the scheme is a use of that
    /// definition (`let g = mail.name_any`, `fn wrap(r) { mail.name_any(r) }`).
    pub(super) fn keep_owners(&mut self, scheme: &Scheme) {
        let owners = std::mem::take(&mut self.generalized_owners);
        if let Some(&first) = scheme.vars.first()
            && (owners.iter().any(Option::is_some)
                || scheme.vars.iter().any(|v| self.use_owners.contains_key(v)))
        {
            self.let_owners.insert(first, owners);
        }
    }

    /// Settle what the scope `exit_level` just left still owes or waits
    /// to decide, once everything the scope defines is generalised. What
    /// is on a variable that is still unresolved and belongs to an outer
    /// binding (a top-level `let` that is not generalised) waits on: it
    /// is decided when a later definition decides the variable. What
    /// nothing can decide any more is an error, or, for a builtin
    /// structural trait, fixes its subject to `()`.
    pub(super) fn settle_bounds(&mut self) {
        self.decide_closed();
        let fixed = self.fix_statement_calls(false);
        self.recheck_fixed(&fixed, Self::decide_closed);
        let mut recorded = self.wanted.split_off(self.closed_mark);
        // A use whose trait arguments nothing decided, of a type that has
        // impls of the trait at several: which impl it means is unknown
        // (before anything else is decided for its lack). The definition
        // the use is in decides them, a top-level `let` as a function: no
        // later one does.
        for wanted in &mut recorded {
            let Goal::Pred(Pred::Trait {
                tr,
                args,
                subject,
                asker,
            }) = &wanted.goal
            else {
                continue;
            };
            if wanted.solved
                || matches!(self.apply(subject), Type::Var(_) | Type::Rigid(_))
                || !self.waits_for_trait_args(*tr, subject, args)
            {
                continue;
            }
            wanted.solved = true;
            // (A generic type written alone, `json.parse(s, Box)`: the
            // decoder's refusal, as without impls.)
            if self.written_alone(*tr, subject, wanted.origin.span) {
                self.open_type_arguments.insert(wanted.origin.span);
                let subject = self.apply(subject);
                let ev = Some(wanted.ev);
                self.verify_trait_obligation(*tr, args, &subject, wanted.origin, *asker, ev);
                continue;
            }
            for arg in args {
                (self.reported_trait_args).extend(free_vars_in(&self.apply(arg)));
            }
            let error = self.undecided_trait_args(*tr, args, subject, wanted.origin);
            self.errors.push(error);
        }
        // A type nothing decides that an impl's header asks `json.Decode`
        // of, where the impl's dictionary carries its type in full
        // (`twice([], s)`, `Dec.again(None, s)`): the decoder is given
        // it where the code runs, and nothing gives it a value. (First:
        // what fixes a structural trait's subject to `()` must not
        // decide it. Refused once every check is done, where nothing
        // else refuses the use as needing its type in full:
        // `settle_undecided_decodes`.)
        for wanted in &mut recorded {
            let Goal::Pred(Pred::Trait { tr, subject, .. }) = &wanted.goal else {
                continue;
            };
            let Some((key, _)) = wanted.origin.header else {
                continue;
            };
            if wanted.solved
                || wanted.in_scheme
                || !Self::is_decode(*tr)
                || !matches!(self.apply(subject), Type::Var(_))
                || self.waits_for_outer(subject)
                || !self.carries_full_type(key)
                || self.full_type_refused.contains(&wanted.origin.span)
                || (self.undecided_decodes.iter()).any(|(at, _)| *at == wanted.origin.span)
            {
                continue;
            }
            wanted.solved = true;
            let bound = self.show_bound(*tr, &[]);
            let what = match wanted.origin.callee {
                Some(callee) => format!("this use of '{callee}'"),
                None => "this".to_string(),
            };
            let error = Diagnostic::error(
                Code::AmbiguousType,
                wanted.origin.span,
                format!("cannot infer the type {what} needs to implement trait '{bound}'"),
            )
            .with_help("annotate the value it is given");
            self.undecided_decodes.push((wanted.origin.span, error));
        }
        // (What stood at the places the scope's goals leave is gone.)
        let kept = self.closed_mark;
        self.waiting_decoders.retain(|&k| k < kept);
        self.waiting_vias.retain(|&k| k < kept);
        // The variables nothing decides that a trait with impls is asked
        // of: the use is refused below, whichever of its traits comes
        // first, so a structural trait asked of the same variable
        // (`println(list.sum([]))`) does not make it `()` first.
        let undecided: std::collections::HashSet<TyVar> = (recorded.iter())
            .filter(|wanted| !wanted.solved && !wanted.in_scheme)
            .filter_map(|wanted| match &wanted.goal {
                Goal::Pred(Pred::Trait { tr, subject, .. })
                    if !tr.is_builtin("Decode")
                        && !STRUCTURAL_METHODS
                            .iter()
                            .any(|(name, _)| tr.is_builtin(name))
                        && !self.waits_for_outer(subject) =>
                {
                    match self.apply(subject) {
                        Type::Var(v) => Some(v),
                        _ => None,
                    }
                }
                _ => None,
            })
            .collect();
        // The results of the reads refused below: a read of a field of
        // one (`o.a.b`, behind `o.a`) is refused with it, not again.
        let mut refused_reads: std::collections::HashSet<TyVar> = std::collections::HashSet::new();
        for wanted in recorded {
            if wanted.solved {
                continue;
            }
            if self.waits_for_outer(wanted.goal.waits_on()) {
                self.wanted.push(wanted);
                continue;
            }
            let (tr, args, subject) = match &wanted.goal {
                Goal::Pred(Pred::Trait {
                    tr, args, subject, ..
                }) => (tr, args, subject),
                // A type nothing decides is no type a builtin is given:
                // nothing to check.
                Goal::Pred(Pred::Builtin { .. } | Pred::Given { .. }) => continue,
                // A trait method called on an annotation variable of the
                // scope's function: a need of its body.
                Goal::Pred(Pred::Via {
                    tr,
                    method,
                    receiver,
                    method_ty,
                    passer,
                    ..
                }) => {
                    if !wanted.in_scheme && !matches!(self.apply(receiver), Type::Var(_)) {
                        let need = super::builtin_needs::ViaNeed {
                            tr: *tr,
                            method: *method,
                            receiver: receiver.clone(),
                            method_ty: method_ty.clone(),
                        };
                        let in_body = self.body_owner;
                        let places = (wanted.places.clone(), wanted.arguments.clone());
                        self.via_owed(need, *passer, wanted.origin, places, in_body);
                    }
                    continue;
                }
                Goal::Try { .. } => {
                    self.errors.push(
                        Diagnostic::error(
                            Code::AmbiguousType,
                            wanted.origin.span,
                            "cannot infer the type `?` is applied to: a Result or an Option",
                        )
                        .with_help(
                            "annotate the value, or give the function it is in a return type",
                        ),
                    );
                    continue;
                }
                Goal::Select {
                    name,
                    args,
                    at,
                    recv,
                    result,
                } => {
                    let behind_a_refused =
                        matches!(self.apply(recv), Type::Var(v) if refused_reads.contains(&v));
                    if let Type::Var(v) = self.apply(result) {
                        refused_reads.insert(v);
                    }
                    if behind_a_refused {
                        continue;
                    }
                    let what = match args {
                        Some(_) => "this calls",
                        None => "this reads",
                    };
                    let help = self.annotate_record_help(*name, at);
                    self.errors.push(
                        Diagnostic::error(
                            Code::AmbiguousType,
                            wanted.origin.span,
                            format!("cannot infer the record type whose field '{name}' {what}"),
                        )
                        .with_help(help),
                    );
                    continue;
                }
                Goal::Update { field, .. } => {
                    self.errors.push(
                        Diagnostic::error(
                            Code::AmbiguousType,
                            wanted.origin.span,
                            format!(
                                "cannot infer the record type whose field '{field}' this update sets"
                            ),
                        )
                        .with_help("annotate the record: `r: SomeRecord`"),
                    );
                    continue;
                }
            };
            if wanted.in_scheme || !matches!(self.apply(subject), Type::Var(_)) {
                continue;
            }
            // Nothing decides the subject and no definition is general
            // in it. For a trait every type implements by its structure
            // it does not matter which type it is: it is `()`
            // (`println([])`, `json.stringify(Ok(1))`). A type nothing
            // decides is no type a decoder is given (`let _ =
            // json.parse`): `json.Decode` of it asks nothing.
            if tr.is_builtin("Decode") {
                continue;
            }
            if STRUCTURAL_METHODS
                .iter()
                .any(|(name, _)| tr.is_builtin(name))
            {
                if let Type::Var(v) = self.apply(subject)
                    && !undecided.contains(&v)
                {
                    self.defaulted_vars.insert(v);
                    let _ = self.unify_types(subject, &Type::Unit);
                }
                self.ev_set(Some(wanted.ev), super::evidence::EvNode::Structural(*tr));
                continue;
            }
            {
                // Nothing decides the subject, and no definition is
                // general in it: which impl the use means is unknown.
                let bound = self.show_bound(*tr, args);
                let what = match wanted.origin.callee {
                    Some(callee) => format!("this use of '{callee}'"),
                    None => "this".to_string(),
                };
                // A value that never is (`tg(todo())`) decides no type,
                // whatever is written of it later: it is given one by an
                // annotated `let`, or by a stub of that type.
                let help = match self.never_alone(subject) {
                    true => match self.never_example(*tr, args) {
                        Some((ty, name)) => format!(
                            "a value that never is decides no type: give it the type it stands \
                             for, as in `let v: {ty} = todo()`, or use a stub of that type, as in \
                             `fn todo_{name}() -> {ty} {{ todo() }}`"
                        ),
                        None => "a value that never is decides no type: give it the type it \
                                 stands for in an annotated `let`, or use a stub function that \
                                 returns that type"
                            .to_string(),
                    },
                    false => "annotate the value it is given".to_string(),
                };
                self.errors.push(
                    Diagnostic::error(
                        Code::AmbiguousType,
                        wanted.origin.span,
                        format!("cannot infer the type {what} needs to implement trait '{bound}'"),
                    )
                    .with_help(help),
                );
            }
        }
    }

    /// Refuse each use `settle_bounds` found to give a decoder a type
    /// nothing decides (`undecided_decodes`), once at its place: a
    /// refusal there of the use as needing its type in full (`twice(Box
    /// { v: [] }, s)`: `Box(List(a))`) is the one error; else this one,
    /// in the place of what a decoder said of the type the scope's end
    /// picked for the part (`toml.parse` of `R(())`), which nobody wrote.
    /// Settle each use refused as needing its type in full (`twice` needs
    /// the type `List(a)` in full here) where no parameter can take the
    /// type: in a function whose return type the same type leaves
    /// undecided (`fn f(s) { twice([], s) }`), that error is the one; in
    /// `main` (a closure in it too) and outside any function (a top-level
    /// `let`, the REPL), nothing decides the type, and the use says so as
    /// one that nothing decides does.
    pub(super) fn settle_in_full_refusals(&mut self) {
        let within = |outer: Span, inner: Span| {
            outer.file == inner.file && outer.start <= inner.start && inner.end <= outer.end
        };
        let return_errors: Vec<Span> = (self.errors.iter())
            .filter(|e| {
                e.code == Code::InvalidTypeAnnotation
                    && e.message.contains("and no parameter decides")
            })
            .map(|e| e.span)
            .collect();
        let fns = std::mem::take(&mut self.fn_spans);
        let closures = std::mem::take(&mut self.closure_spans);
        let mut kept = Vec::new();
        for mut error in std::mem::take(&mut self.errors) {
            let in_full =
                error.code == Code::InvalidMethodCall && error.message.contains(" in full here: ");
            if !in_full {
                kept.push(error);
                continue;
            }
            let span = error.span;
            if return_errors.iter().any(|at| within(*at, span)) {
                continue;
            }
            // In a closure, a letter its function's signature does not
            // write is no type the program can take as a parameter: the
            // impl would be picked from a value (`{ x -> Dec.again(Box { v:
            // x }, s) }`), which the help says, with the type route.
            let letter = in_full_letter(&error.message);
            // (`Self` of a trait's default method, in a type made of it,
            // `R { v: self }`: no annotation gives it in full, a type
            // parameter the method takes and hands on does.)
            if letter == Some(intern("Self")) {
                let help = match in_full_type(&error.message) {
                    Some(shown) => format!(
                        "take the type as a parameter, `type t`, and hand on `{}`",
                        with_letter(&shown, "Self", "t")
                    ),
                    None => "take the type as a parameter, `type t`".to_string(),
                };
                error.help = vec![help];
                kept.push(error);
                continue;
            }
            let closure = (closures.iter())
                .filter(|(at, written)| {
                    within(*at, span) && letter.is_some_and(|l| !written.contains(&l))
                })
                .min_by_key(|(at, _)| at.end - at.start)
                .map(|(at, _)| *at);
            // A closure a `let` keeps for its later use to decide: that
            // use is in its function, whose parameter may take the type.
            let decided = closure.is_some_and(|at| self.decided_closures.contains(&at));
            // In a function, likewise: the help writes the function with
            // a type parameter of its own (`fn held2(x: t, s, type t)`).
            let function = (closure.is_none() || decided)
                .then(|| {
                    (fns.iter())
                        .filter(|site| within(site.span, span))
                        .min_by_key(|site| site.span.end - site.span.start)
                })
                .flatten();
            let unwritten =
                function.filter(|site| letter.is_some_and(|l| !site.written.contains(&l)));
            if closure.is_some() || function.is_none() || unwritten.is_some() {
                let head = in_full_head(&error.message);
                // (Named by what the use calls, as written.)
                let callee = (self.use_callees.get(&span).map(|callee| resolve(*callee)))
                    .or_else(|| in_full_callee(&error.message));
                // (A builtin that writes what a decoder reads back,
                // `csv.stringify`, decodes nothing: it writes rows. The
                // refusal names it by its own name; the use as written.)
                let writer = (in_full_callee(&error.message))
                    .and_then(|shown| self.builtin_of_written(&shown))
                    .is_some_and(|builtin| super::builtin_checks::writes(&builtin));
                let what = match callee {
                    Some(callee) => format!("this use of '{callee}'"),
                    None => "this".to_string(),
                };
                error.code = Code::AmbiguousType;
                if writer {
                    error.message = format!("cannot infer the type of the rows {what} writes");
                    error.help = vec!["annotate the list it is given".to_string()];
                    kept.push(error);
                    continue;
                }
                error.message = format!(
                    "cannot infer the type {what} needs to implement trait '{}'",
                    self.written_builtin("json.Decode")
                );
                error.help = vec!["annotate the value it is given".to_string()];
                if closure.is_some() && !decided {
                    let example = head.map_or_else(|| "Box(t)".to_string(), |h| format!("{h}(t)"));
                    error.help.push(format!(
                        "the impl is picked from a type, not from a value: take the type as a \
                         parameter, as in `{{ t -> {}(s, {example}) }}`",
                        self.written_builtin("json.parse")
                    ));
                } else if let Some(example) =
                    unwritten.and_then(|site| self.with_type_parameter(site))
                {
                    error.help.push(format!(
                        "the impl is picked from a type, not from a value: take the type as a \
                         parameter, as in `{example}`"
                    ));
                }
            }
            kept.push(error);
        }
        self.errors = kept;
    }

    /// The function `site` written with a type parameter of its own, the
    /// type of its first parameter whose type is not known, bounded as the
    /// decode needs: `fn held2(x: t, s, type t) where t: json.Decode`.
    /// None where every parameter's type is
    /// known: the value is not one the function is given.
    fn with_type_parameter(&self, site: &super::FnSite) -> Option<String> {
        let taken = |name: &str| {
            (site.params.iter()).any(|(p, _)| resolve(*p) == name)
                || site.written.iter().any(|w| resolve(*w) == name)
        };
        let letter = ["t", "u", "v", "w"]
            .into_iter()
            .find(|l| !taken(l))
            .unwrap_or("t");
        let mut typed = false;
        let mut params: Vec<String> = (site.params.iter())
            .map(|(name, ty)| {
                let open = matches!(self.apply(ty), Type::Var(_));
                match open && !typed {
                    true => {
                        typed = true;
                        format!("{name}: {letter}")
                    }
                    false => resolve(*name).to_string(),
                }
            })
            .collect();
        params.push(format!("type {letter}"));
        // (With the bound the decode needs, so it checks as written.)
        typed.then(|| {
            format!(
                "fn {}({}) where {letter}: {}",
                site.name,
                params.join(", "),
                self.written_builtin("json.Decode")
            )
        })
    }

    pub(super) fn settle_undecided_decodes(&mut self) {
        for (span, error) in std::mem::take(&mut self.undecided_decodes) {
            let in_full = |e: &Diagnostic| {
                e.span == span
                    && e.code == Code::InvalidMethodCall
                    && e.message.contains(" in full here: ")
            };
            match self.errors.iter().position(in_full) {
                Some(first) => {
                    let mut index = 0;
                    self.errors.retain(|e| {
                        let keep = e.span != span || index == first;
                        index += 1;
                        keep
                    });
                }
                None => {
                    self.errors.retain(|e| e.span != span);
                    self.errors.push(error);
                }
            }
        }
    }

    /// The error of a use whose trait arguments nothing decides: which
    /// impl of `tr` for `subject` it means is not known (`origin`).
    fn undecided_trait_args(
        &self,
        tr: TraitKey,
        args: &[Type],
        subject: &Type,
        origin: Origin,
    ) -> Diagnostic {
        let what = match origin.callee {
            Some(callee) => format!("this use of '{callee}'"),
            None => "this".to_string(),
        };
        // (Trait arguments decided, of impls for some instantiations of
        // the subject's type: the subject's type arguments are what is
        // not decided.)
        let subject_ty = self.apply(subject);
        let instances: Vec<Type> = match (self.type_name_for_impl(&subject_ty))
            .filter(|_| (args.iter()).all(|arg| free_vars_in(&self.apply(arg)).is_empty()))
        {
            Some(head) => (self.impls_fitting(tr, head, Some(&subject_ty), args).iter())
                .filter_map(|key| self.impl_instance(key))
                .collect(),
            None => Vec::new(),
        };
        // (The help's example: an impl at written types where one is, so
        // that the annotation it gives is one a program can write.)
        let closed = instances
            .iter()
            .find(|instance| free_vars_in(instance).is_empty());
        if let Some(instance) = closed.or(instances.first()) {
            let message = format!(
                "cannot decide which impl of '{}' for '{}' {what} means: the type's arguments \
                 are not decided here",
                self.show_bound(tr, args),
                self.show_type(&subject_ty)
            );
            // (Its arguments are a closure's parameter's: the help names
            // the parameter, at the type the impl's instance gives it.)
            let open = free_vars_in(&subject_ty);
            let param = (self.closure_params.iter()).find(|(_, _, ty)| {
                let ty = self.apply(ty);
                !free_vars_in(&ty).is_empty() && free_vars_in(&ty).iter().all(|v| open.contains(v))
            });
            // (An argument the impl leaves open is written as an example
            // type, `Int`: a `_` is no annotation a program can write.)
            let example = |ty: &Type| {
                let open: HashMap<_, _> = free_vars_in(ty)
                    .into_iter()
                    .map(|v| (v, Type::Int))
                    .collect();
                crate::types::substitute_vars(ty, &open)
            };
            let help = match param {
                Some((_, name, ty)) => {
                    let mut mapping = HashMap::new();
                    super::builtin_needs::match_type(&subject_ty, instance, &open, &mut mapping);
                    let at = crate::types::substitute_vars(&self.apply(ty), &mapping);
                    format!(
                        "annotate the value it is given, `{name}: {}`",
                        self.show_type(&example(&at))
                    )
                }
                None => format!(
                    "annotate the value it is given, `let x: {} = ...`",
                    self.show_type(&example(instance))
                ),
            };
            let diagnostic =
                Diagnostic::error(Code::AmbiguousType, origin.span, message).with_help(help);
            // (A closure no `let` keeps for its later use to decide, as
            // one a function returns: a type the closure takes picks the
            // impl.)
            // (Only a decoder is given its type as a value; the impl of
            // any other trait is picked by what the closure is given.)
            let decodes = Self::is_decode(tr) || self.implies_decode(tr);
            return match param {
                Some((at, ..)) if decodes && !self.decided_closures.contains(at) => {
                    let example = match &subject_ty {
                        Type::Generic(head, args) if args.len() == 1 => {
                            format!("{}(t)", self.show_type(&Type::Generic(*head, Vec::new())))
                        }
                        _ => "Box(t)".to_string(),
                    };
                    diagnostic.with_help(format!(
                        "the impl is picked from a type, not from a value: take the type as a \
                         parameter, as in `{{ t -> {}(s, {example}) }}`",
                        self.written_builtin("json.parse")
                    ))
                }
                _ => diagnostic,
            };
        }
        let message = format!(
            "cannot decide which impl of '{}' for '{}' {what} means: its trait argument is not \
             decided here",
            self.show_bound(tr, args),
            self.show_type(&self.apply(subject))
        );
        let info = self.tables.traits.get(&tr);
        // The example: the trait arguments of the first impl the type has
        // at written types (a placeholder where it has only one for every
        // argument), and the method's type at them.
        let at_impl: Option<Vec<Type>> = (self.type_name_for_impl(&subject_ty)).and_then(|head| {
            (self.tables.impl_args_of(tr, head).iter())
                .filter_map(|at| self.tables.impl_trait_args.get(&(tr, head, *at)))
                .find(|args| args.iter().all(|arg| free_vars_in(arg).is_empty()))
                .cloned()
        });
        let example = match &at_impl {
            Some(impl_args) => self.show_bound(tr, impl_args),
            None => {
                let name = self.show_trait(tr);
                let places: Vec<&str> = (args.iter().zip(["T", "U", "V", "W"].iter().cycle()))
                    .map(|(_, letter)| *letter)
                    .collect();
                format!("{name}({})", places.join(", "))
            }
        };
        let declared = origin.callee.and_then(|method| {
            let (_, ty) = info?.methods.iter().find(|(name, _)| *name == method)?;
            Some((method, ty))
        });
        // The method's type at the example's trait arguments.
        let at_example = |ty: &Type| -> Option<Type> {
            let (info, impl_args) = (info?, at_impl.as_ref()?);
            let mut mapping: HashMap<TyVar, Type> = HashMap::new();
            mapping.insert(info.self_var, subject_ty.clone());
            mapping.extend(info.param_var_ids.iter().copied().zip(impl_args.clone()));
            Some(substitute_vars(ty, &mapping))
        };
        let mentions_param = |ty: &Type| {
            info.is_some_and(|info| {
                (free_vars_in(ty).iter()).any(|v| info.param_var_ids.contains(v))
            })
        };
        // (A method whose type mentions no parameter of its trait: no
        // annotation of what a call gives decides one.)
        let undecidable = declared.filter(|(_, ty)| !mentions_param(ty));
        // What a call gives, at the example, where that decides it.
        let given = declared.and_then(|(_, ty)| match ty {
            Type::Fun(_, ret) if mentions_param(ret) => at_example(ret),
            _ => None,
        });
        let given_shown =
            (given.as_ref()).map_or_else(|| "Int".to_string(), |ty| self.show_type(ty));
        // Else what a call is given, where that decides it (`A.from(x)`).
        let passed = declared.and_then(|(_, ty)| match ty {
            Type::Fun(params, _) => (params.iter()).find(|param| mentions_param(param)),
            _ => None,
        });
        let passed = passed.and_then(at_example);
        let statement = (args.iter()).any(
            |arg| matches!(self.apply(arg), Type::Var(v) if self.statement_trait_args.contains(&v)),
        );
        // A method taken as a value: the whole value of a `let`, whose
        // type says which.
        let value_let =
            (self.method_value_lets.get(&origin.span)).zip(self.method_values.get(&origin.span));
        let help = match (undecidable, value_let) {
            (Some((method, _)), _) => format!(
                "nothing a call of '{method}' gives decides the trait argument: call it where a \
                 bound decides it (`where t: {example}`)"
            ),
            (None, Some((name, written))) => {
                let shown = declared.and_then(|(_, ty)| at_example(ty));
                match shown {
                    Some(ty) => format!(
                        "annotate the function's type: `let {name}: {} = {written}`",
                        self.show_type(&ty)
                    ),
                    None => "annotate the function's type".to_string(),
                }
            }
            // (A statement's value: the `let` to write for it.)
            (None, None) if statement => {
                format!("annotate the value, `let s: {given_shown} = ...`")
            }
            (None, None) => match (&given, &passed) {
                (None, Some(passed)) => format!(
                    "annotate the value you pass (`let x: {} = ...`), or call it where a bound \
                     decides it (`where t: {example}`)",
                    self.show_type(passed)
                ),
                _ => format!(
                    "annotate the type the call gives (`let n: {given_shown} = ...`), or call it \
                     where a bound decides it (`where t: {example}`)"
                ),
            },
        };
        Diagnostic::error(Code::AmbiguousType, origin.span, message).with_help(help)
    }

    /// Whether `ty` is a variable still unresolved that the scope
    /// `exit_level` just left does not own.
    fn waits_for_outer(&self, ty: &Type) -> bool {
        matches!(self.apply(ty), Type::Var(v) if !self.tables.vars.is_generalizable(v))
    }

    /// Instantiate a scheme: its type with a fresh variable for each
    /// quantified one. The use owes the scheme's predicates at those
    /// variables (`want`), whatever the use is: a call, a name passed as
    /// a value, a pipe, a pattern.
    pub(super) fn instantiate(&mut self, scheme: &Scheme) -> Type {
        // (The types this use gives a signature's variables are one use.)
        self.uses += 1;
        let use_id = self.uses;
        let mut mapping: HashMap<TyVar, Type> = HashMap::new();
        // A `let` of the body that holds a use of another module's
        // definition: each use of the `let` is a use of that definition.
        let owners = (scheme.vars.first()).and_then(|v| self.let_owners.get(v).cloned());
        for &v in &scheme.vars {
            let fresh = self.fresh_var();
            if owners.is_some()
                && let (Some(&module), Type::Var(w)) = (self.use_owners.get(&v), &fresh)
            {
                self.use_owners.insert(*w, module);
            }
            // (A type constructor variable keeps its name: `m(Int)`.)
            if let (Some(name), Type::Var(w)) = (self.tables.constructor_names.get(&v), &fresh) {
                let name = *name;
                self.tables.constructor_names.insert(*w, name);
            }
            if let Type::Var(w) = fresh
                && self.open_vars.contains(&v)
            {
                self.open_vars.insert(w);
                // (And the generic alias it is of: `L` of `let u = L`.)
                if let Some(&name) = self.open_var_names.get(&v) {
                    self.open_var_names.insert(w, name);
                }
            }
            mapping.insert(v, fresh);
        }
        self.ev.use_ev = None;
        // (An impl's method's scheme: its header's predicates come first.)
        let header = (self.instance_header.take())
            .map(|key| (key, self.tables.impl_preds.get(&key).map_or(0, Vec::len)));
        if !scheme.preds.is_empty() {
            let use_origin = self.use_origin();
            // (The uses a definition took from its body stay apart.)
            let mut groups: HashMap<usize, usize> = HashMap::new();
            // The evidence of each trait the use owes, for the use.
            let mut owed = Vec::new();
            for (k, pred) in scheme.preds.iter().enumerate() {
                let around = (owners.as_ref()).map(|owners| {
                    let owner = owners.get(k).copied().flatten();
                    std::mem::replace(&mut self.instantiating, owner)
                });
                // (A `json.Decode` or `json.Encode` bound of another
                // module's definition whose body hands the type to a third
                // module's definition is that module's to decode or
                // encode; one of this module's is decided by its routes.)
                let json_bound = match pred {
                    Pred::Trait {
                        tr,
                        subject: Type::Var(v),
                        ..
                    } if Self::is_decode(*tr) || tr.is_builtin("Encode") => {
                        Some((*v, tr.is_builtin("Encode")))
                    }
                    // (What toml's or postgres's decoder asks, of the same
                    // variable as its `json.Decode` bound.)
                    Pred::Builtin {
                        check: crate::types::BuiltinCheck::Decodes { .. },
                        subject: Type::Var(v),
                        ..
                    } => Some((*v, false)),
                    _ => None,
                };
                // (The modules the bound hands its type on to, beside the
                // definition's own.)
                let also = json_bound
                    .and_then(|key| {
                        (self.def_owners_now.as_ref()).and_then(|owners| owners.get(&key).cloned())
                    })
                    .unwrap_or_default();
                let also_around = std::mem::replace(&mut self.instantiating_also, also);
                let passing = match json_bound {
                    Some((v, true)) if owners.is_none() && self.instantiating.is_none() => {
                        Some(self.rigid_rep_var(v))
                    }
                    _ => None,
                };
                let passing_around = std::mem::replace(&mut self.encode_passing, passing);
                let asked = match json_bound {
                    // (Of this module's definition with no annotation: its
                    // body's, `encode_askers`.)
                    Some((v, true)) => (self.def_encoders_now.as_ref())
                        .and_then(|encoders| encoders.get(&v).copied())
                        .or_else(|| {
                            self.encode_askers
                                .contains_key(&v)
                                .then_some(Asked::Bound(v))
                        }),
                    _ => None,
                };
                let asked_around = std::mem::replace(&mut self.encode_asked, asked);
                // (A predicate decided now may make a use of its own.)
                self.use_id = match pred {
                    Pred::Given {
                        group: Some(group), ..
                    } => *groups.entry(*group).or_insert_with(|| {
                        self.uses += 1;
                        self.uses
                    }),
                    _ => use_id,
                };
                let origin = match header {
                    Some((key, count)) if k < count => Origin {
                        header: Some((key, k)),
                        ..use_origin
                    },
                    _ => use_origin,
                };
                let ev = self.want(pred.substitute(&mapping), origin);
                self.encode_passing = passing_around;
                self.encode_asked = asked_around;
                self.instantiating_also = also_around;
                if let (Some(var), Some(ev)) = (passing, ev) {
                    let ev = self.ev_here(ev);
                    self.encode_passed.insert(ev, var);
                }
                if let (Some(asked), Some(ev)) = (asked, ev) {
                    let ev = self.ev_here(ev);
                    self.encode_asked_at.insert(ev, asked);
                }
                if let Some(around) = around {
                    self.instantiating = around;
                }
                if let (true, Some(ev)) = (super::evidence::passes_dictionary(pred), ev) {
                    owed.push(ev);
                    // (Dropped where the definition's bound is silent.)
                    if let Pred::Trait { tr, subject, .. } = pred
                        && tr.is_builtin("Number")
                        && let Some(var) = super::evidence::raw_var(subject)
                    {
                        self.ev.number_vars.insert(ev, var);
                    }
                }
            }
            if !owed.is_empty() {
                self.ev.use_ev = Some(owed);
            }
        }
        self.named_use = None;
        substitute_vars(&scheme.ty, &mapping)
    }

    /// Enter the scheme of each definition the module declares in the
    /// session's tables, from the module's scope `env`: what an importer
    /// of the module reads.
    pub(super) fn enter_schemes(&mut self, env: &TypeEnv) {
        let Some(defs) = self.defs.clone() else {
            return;
        };
        for id in defs.of_module(self.module) {
            let def = defs.get(*id);
            // A variant's scheme is entered when its type is.
            if matches!(
                def.kind,
                crate::defs::DefKind::Variant { .. }
                    | crate::defs::DefKind::Trait(_)
                    | crate::defs::DefKind::TypeAlias
            ) {
                continue;
            }
            if let Some(scheme) = env.lookup(def.name) {
                let mut scheme = scheme.clone();
                // A `pub let` whose type is partly unknown is reported at
                // its declaration (`report_unknown_let_types`); its
                // importers see the unknown part as an error type, so no
                // importer fixes it.
                if def.kind == crate::defs::DefKind::Let
                    && def.vis == crate::defs::Vis::Pub
                    && !self.is_cell
                {
                    let ty = self.apply(&scheme.ty);
                    let unknown: HashMap<TyVar, Type> = free_vars_in(&ty)
                        .into_iter()
                        .filter(|v| !scheme.vars.contains(v))
                        .map(|v| (v, Type::Error))
                        .collect();
                    if !unknown.is_empty() {
                        scheme.ty = substitute_vars(&ty, &unknown);
                    }
                }
                scheme.preds = self.settled_preds(&scheme.preds);
                self.tables.schemes.insert(*id, scheme);
            }
        }
    }

    /// The scheme of a definition a name resolves to that is not one
    /// of the module's own functions and `let`s (those are in the
    /// module's scope): a variant's constructor, a type written as a
    /// value, a member of another module, a builtin.
    pub(super) fn def_scheme(
        &self,
        res: Option<crate::defs::Res>,
        env: &TypeEnv,
    ) -> Option<Scheme> {
        let Some(crate::defs::Res::Def(id)) = res else {
            return None;
        };
        let def = self.def(id)?;
        if def.module.is_builtin() {
            return builtin_scheme(&def);
        }
        if self.names_rejected(res, def.name) {
            return Some(Scheme::mono(Type::Error));
        }
        // An enum written as a value whose name a variant of it has too
        // (`type Box(a) { Box(a), Empty }`): the name is bound to the
        // variant, and the type's value is made here.
        if let crate::defs::DefKind::Type(t) = def.kind {
            let ty = TypeRef {
                id: t,
                name: def.name,
            };
            if let Some(info) = self.tables.enums.get(&ty)
                && info.variants.iter().any(|v| v.name == def.name)
            {
                let vars = info.param_var_ids.clone();
                let args = vars.iter().map(|v| Type::Var(*v)).collect();
                return Some(Scheme {
                    vars,
                    preds: Vec::new(),
                    ty: Type::type_of(Type::Generic(ty, args)),
                });
            }
        }
        if def.module == self.module && !matches!(def.kind, crate::defs::DefKind::Variant { .. }) {
            return env.lookup(def.name).cloned();
        }
        self.tables.schemes.get(&id).cloned()
    }

    /// The scheme of an impl's method: its type, general in its type
    /// variables (the impl's and the method's own), with what the impl's
    /// header, the trait and the method ask of them.
    pub(super) fn method_scheme(&self, entry: &MethodEntry) -> Scheme {
        let ty = self.apply(&entry.method_type);
        let mut vars = free_vars_in(&ty);
        for pred in &entry.preds {
            for v in pred
                .args()
                .iter()
                .chain([pred.subject()])
                .flat_map(free_vars_in)
            {
                if !vars.contains(&v) {
                    vars.push(v);
                }
            }
        }
        Scheme {
            vars,
            preds: entry.preds.clone(),
            ty,
        }
    }
}

/// Where a trait method's call gave its type argument (`at`), if the call
/// knows the type already: each use of a definition that takes the call
/// into its scheme reports it there.
fn given_at(method_ty: &Type, at: Span) -> Option<Span> {
    super::inference::type_of_var(method_ty)
        .is_none()
        .then_some(at)
}

/// Take `pred`, owed for `owner` (`let_owners`), into a scheme's
/// predicates once. (One owed twice, once for another module's definition
/// and once for no such definition, is owed for none.)
fn take_pred(
    preds: &mut Vec<Pred>,
    owners: &mut Vec<Option<crate::defs::ModuleId>>,
    pred: Pred,
    owner: Option<crate::defs::ModuleId>,
) {
    match preds.iter().position(|taken| *taken == pred) {
        Some(k) if owners[k] != owner => owners[k] = None,
        Some(_) => {}
        None => {
            preds.push(pred);
            owners.push(owner);
        }
    }
}

/// The function or method an in-full refusal names: `twice` of
/// "`twice` needs the type ...", `again` of "method 'again' of trait
/// 'Dec' needs the type ...".
fn in_full_callee(message: &str) -> Option<String> {
    if let Some(rest) = message.strip_prefix('`') {
        return rest.split('`').next().map(str::to_string);
    }
    let rest = message.strip_prefix("method '")?;
    rest.split('\'').next().map(str::to_string)
}

/// The letter an in-full refusal says is known only by its type: `a` of
/// "... `Box(a)` in full here: `a` is known only by its type".
fn in_full_letter(message: &str) -> Option<Symbol> {
    let (_, rest) = message.split_once(" in full here: `")?;
    rest.split('`').next().map(intern)
}

/// The type an in-full refusal names: `Box(a)` of "needs the type
/// `Box(a)` in full".
fn in_full_type(message: &str) -> Option<String> {
    let (_, rest) = message.split_once("needs the type `")?;
    rest.split('`').next().map(str::to_string)
}

/// `shown`, a type as a message shows it, with each name `letter` in it
/// written `by`: `R(t)` of `R(Self)`.
fn with_letter(shown: &str, letter: &str, by: &str) -> String {
    let mut out = String::new();
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        out.push_str(if word == letter { by } else { word });
        word.clear();
    };
    for c in shown.chars() {
        match c.is_alphanumeric() || c == '_' || c == '.' {
            true => word.push(c),
            false => {
                flush(&mut word, &mut out);
                out.push(c);
            }
        }
    }
    flush(&mut word, &mut out);
    out
}

/// The head of the type an in-full refusal names, if it names one with
/// type arguments: `Box` of "needs the type `Box(a)` in full".
fn in_full_head(message: &str) -> Option<String> {
    let (_, rest) = message.split_once("needs the type `")?;
    let (head, _) = rest.split_once('(')?;
    (!head.contains('`')).then(|| head.to_string())
}

impl TypeChecker {
    /// Whether only a value that never is left the type variable
    /// `subject` stands for undecided: a variable made one with it met
    /// one (`met_never`, `for_never`), and none is the type of a name
    /// bound to an open value of the program (`open_bindings`), such as
    /// `x` of `Some(x)` of `none()` in `match b { true -> panic("p")
    /// false -> x }`: there the help is the ordinary one.
    fn never_alone(&self, subject: &Type) -> bool {
        let Type::Var(root) = self.apply(subject) else {
            return false;
        };
        let at_root = |v: &TyVar| self.apply(&Type::Var(*v)) == Type::Var(root);
        self.met_never_class(root) && !self.open_bindings.iter().any(at_root)
    }

    /// Whether a variable made one with the variable `v` met a value
    /// that never is.
    pub(super) fn met_never_class(&self, v: TyVar) -> bool {
        let root = self.apply(&Type::Var(v));
        (self.met_never.iter().chain(&self.tables.vars.for_never))
            .any(|m| self.apply(&Type::Var(*m)) == root)
    }

    /// A type that has `tr` (the bound's arguments `args`), for the help
    /// of a value that never is given where `tr` is asked, as a program
    /// writes it and with a lower-case name for a stub of it: `Int`
    /// when it has it, else another primitive type that does, else the
    /// shortest of the types the program's impls are for that ask
    /// nothing of their parameters, each parameter `Int` (`List(Int)`
    /// of `trait T for List(a)`). `None` where no such type is known to
    /// work: a trait with arguments or of type constructors, impls that
    /// ask something of their parameters, no impl.
    fn never_example(&self, tr: TraitKey, args: &[Type]) -> Option<(String, String)> {
        if !args.is_empty() || self.is_constructor_trait(tr) {
            return None;
        }
        let impls = &self.tables.trait_impl_set;
        for ty in [Type::Int, Type::Float, Type::String, Type::Bool] {
            let name = ty.to_string();
            if impls.contains(&(tr, TypeRef::builtin(&name))) {
                let lower = name.to_lowercase();
                return Some((name, lower));
            }
        }
        let closed = |ty: &Type| {
            let ints: HashMap<_, _> = free_vars_in(ty)
                .into_iter()
                .map(|v| (v, Type::Int))
                .collect();
            crate::types::substitute_vars(ty, &ints)
        };
        let mut found: Vec<(String, String)> = (self.tables.impl_keys.iter())
            .filter(|key| key.0 == tr)
            .filter(|key| self.tables.impl_preds.get(*key).is_none_or(Vec::is_empty))
            .filter_map(|key| self.tables.impl_self_types.get(key))
            .map(|ty| self.apply(ty))
            .filter(|ty| !holds_constructor(ty))
            .map(|ty| {
                let ty = closed(&ty);
                let head = (super::builtin_checks::head_ref(&ty))
                    .map(|head| resolve(head.name).to_lowercase());
                let shown = self.show_type(&ty);
                let name = head.unwrap_or_else(|| "value".to_string());
                (shown, name)
            })
            .collect();
        found.sort_by(|a, b| (a.0.len(), &a.0).cmp(&(b.0.len(), &b.0)));
        found.into_iter().next()
    }
}

/// Whether `ty` has a type constructor applied or a variable of one,
/// which no example type is written for.
fn holds_constructor(ty: &Type) -> bool {
    match ty {
        Type::App(..) | Type::Con(..) => true,
        Type::Fun(params, ret) => params.iter().any(holds_constructor) || holds_constructor(ret),
        Type::Container(c) => c.parts().any(holds_constructor),
        Type::Generic(_, parts) => parts.iter().any(holds_constructor),
        _ => false,
    }
}

/// Put the trait predicates of a definition's scheme, `preds` of the
/// type `ty`, in one order of their variables whatever order its body
/// uses them in or its `where` clauses write them: by the place of the
/// variable each is on among the variables of `ty` as they first
/// appear. Of one variable, the bounds its `where` clauses write
/// (`written`) keep their order, as the messages name them; those the
/// body asks that pass a dictionary are in the order of their traits,
/// after the written ones wherever the body asks them. The other
/// predicates keep their places, and `owners` (one for each predicate)
/// goes with them. The definition's
/// dictionaries come in this order (`crate::evidence`): a function
/// written again with its type in a REPL entry takes them as the callers
/// of the old one pass them, however its body is written.
pub(super) fn order_trait_preds<T: Clone>(
    ty: &Type,
    preds: &mut [Pred],
    owners: &mut [T],
    written: &[Pred],
) {
    let vars = free_vars_in(ty);
    let key = |pred: &Pred| match pred {
        Pred::Trait { subject, .. } => {
            let at = match subject {
                Type::Var(v) => vars.iter().position(|w| w == v),
                Type::Rigid(r) => vars.iter().position(|w| *w == r.var),
                _ => None,
            };
            Some(at.unwrap_or(usize::MAX))
        }
        _ => None,
    };
    let places: Vec<usize> = (0..preds.len())
        .filter(|&i| matches!(preds[i], Pred::Trait { .. }))
        .collect();
    let is_written = |pred: &Pred| {
        written.iter().any(|w| match (w, pred) {
            (
                Pred::Trait {
                    tr, args, subject, ..
                },
                Pred::Trait {
                    tr: tr2,
                    args: args2,
                    subject: subject2,
                    ..
                },
            ) => tr == tr2 && args == args2 && subject == subject2,
            _ => false,
        })
    };
    // (The body's bounds that pass a dictionary after the others of
    // their variable, in the order of their traits.)
    let rank = |pred: &Pred| match pred {
        Pred::Trait { tr, .. } if super::evidence::passes_dictionary(pred) && !is_written(pred) => {
            (1, Some(tr.id))
        }
        _ => (0, None),
    };
    let mut order = places.clone();
    order.sort_by_key(|&i| (key(&preds[i]), rank(&preds[i])));
    if order == places {
        return;
    }
    let moved: Vec<(Pred, T)> = (order.iter())
        .map(|&i| (preds[i].clone(), owners[i].clone()))
        .collect();
    for (&at, (pred, owner)) in places.iter().zip(moved) {
        preds[at] = pred;
        owners[at] = owner;
    }
}
