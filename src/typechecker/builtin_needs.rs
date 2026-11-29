//! What a function or a method passes on to builtins (`Pred::Given`,
//! `Pred::Via`): a body that gives an annotation variable of its
//! signature to a decoder, a postgres connection or a statement's
//! parameters, or calls a trait method on a value whose type is one,
//! asks of the type each use gives the variable what the builtin, or the
//! method of that type's impl, asks. What a body asks is known once the
//! bodies of its module are checked: the uses wait until then
//! (`settle_builtin_needs`).

use super::solve::{Goal, Origin};
use super::*;
use std::rc::Rc;

/// A use of a function or a method that gives a type to an annotation
/// variable of its signature (`Pred::Given`), waiting for the bodies of
/// the module.
#[derive(Clone, Debug)]
pub(crate) struct GivenUse {
    pub(super) given: TyVar,
    pub(super) subject: Type,
    /// The alias the use names the type by, if it names it by one.
    pub(super) written: Option<Symbol>,
    /// The function or method a note names.
    pub(super) passer: Symbol,
    /// The functions `passer` passes the type to on the way to the
    /// definition whose bound it is (`boxed` of `twice(boxed, Bool)`):
    /// a note names each.
    pub(super) through: Vec<Symbol>,
    /// The method body whose variable `given` is (`Pred::Given`).
    pub(super) body: Option<Symbol>,
    /// The method body the use is in: what its subject asks, if the
    /// subject is an annotation variable, is that body's.
    pub(super) in_body: Option<Symbol>,
    pub(super) origin: Origin,
    /// Whether `origin` is the argument of the call that gives the type:
    /// no later call is its place.
    pub(super) placed: bool,
    /// The instantiation that owes it: the uses of one call share it.
    pub(super) use_id: usize,
    /// Whether a definition took it into its scheme: each use of that
    /// owes it, not this.
    pub(super) taken: bool,
    /// The module of the definition used, when it is another module's:
    /// what its body asks of its own opaque types holds (`opaque_encode_refusal`).
    pub(super) owner: Option<crate::defs::ModuleId>,
    /// With `owner`: the modules the definition's bound hands the type on
    /// to (`TypeTables::def_owners`).
    pub(super) also: Vec<crate::defs::ModuleId>,
}

/// What a body asks of the type an annotation variable of its signature
/// stands for: a call of the method `method` of the trait `tr` on a
/// value of the type `receiver`, with the method's type `method_ty` at
/// the call (a `Pred::Via` whose receiver is the variable).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ViaNeed {
    pub(super) tr: TraitKey,
    pub(super) method: Symbol,
    pub(super) receiver: Type,
    pub(super) method_ty: Type,
}

/// Each argument of a call: its place, the alias it names a type by,
/// and its type.
pub(super) type CallArguments = [(Span, Option<Symbol>, Type)];

/// The types a use gives, each with its place and the alias it names
/// the type by.
pub(super) type Places = Vec<(Type, Origin, Option<Symbol>)>;

/// Each parameter of a trait method's type at its call: the argument
/// that gives it, with the alias it names a type by (none for the
/// receiver a method call takes).
pub(super) type Arguments = Vec<Option<(Origin, Option<Symbol>)>>;

/// A call of a trait method on a value of a known type, waiting for the
/// bodies of the module: in the body `in_body`, at `origin`, a note
/// naming `passer`.
#[derive(Clone, Debug)]
pub(crate) struct ViaUse {
    pub(super) need: ViaNeed,
    pub(super) passer: Option<Symbol>,
    pub(super) origin: Origin,
    /// The types the call gives the method, each at its argument.
    pub(super) places: Places,
    /// The call's arguments, if it is the call of the method itself.
    pub(super) arguments: Arguments,
    pub(super) in_body: Option<Symbol>,
}

/// What a trait method of a type asks (`TypeChecker::leaves`): a check of
/// a type it gives a builtin, or a call of a trait method on a value
/// whose type is an annotation variable of a caller.
#[derive(Clone, Debug)]
pub(crate) enum Leaf {
    /// The check, the type, and the parameter of the method whose type
    /// it is, if one is (not for a method the method calls in turn).
    Check(BuiltinCheck, Type, Option<usize>),
    Via(ViaNeed),
}

/// Where a use's checks go: the types it gives, at their places, and the
/// function its caller called.
struct Placing {
    passer: Option<Symbol>,
    origin: Origin,
    places: Places,
    arguments: Arguments,
}

/// The keys `TypeChecker::leaves` keeps what it found by.
pub(crate) type LeafMemo = HashMap<(Symbol, u64), Vec<(TraitKey, Type, Type, Rc<Vec<Leaf>>)>>;

/// The method `method` of the impl of `tr` for `owner` (for a trait's
/// default, `owner` is empty), as the needs of its body are kept: an
/// impl's methods share its parameters, a trait's defaults its `Self`.
pub(super) fn body_key(tr: TraitKey, owner: &str, method: Symbol) -> Symbol {
    intern(&format!("{tr:?}/{owner}.{method}"))
}

impl TypeChecker {
    /// The name a note gives the function or method `passer` at a use
    /// whose callee is written `origin.callee`: as the call writes it
    /// (`store.load`), if that is the function.
    pub(super) fn passer_at(&self, passer: Symbol, origin: &Origin) -> Symbol {
        self.passer_label(passer, origin)
    }

    /// `passer_at` of the passer of a `Pred::Builtin`, a path
    /// (`passer_path`): its first function as the call writes it, and,
    /// where that is another module's (`other.tw`), each function after
    /// it of that module named so (`other.tonly`).
    pub(super) fn passer_path_at(&self, passer: Symbol, origin: &Origin) -> Symbol {
        let (head, links) = super::builtin_checks::passer_path(passer);
        let label = self.passer_at(head, origin);
        let module = (resolve(label).split_once('.'))
            .filter(|_| label != head)
            .map(|(module, _)| module.to_string());
        let links: Vec<Symbol> = (links.into_iter())
            .map(|link| match &module {
                Some(module) if !resolve(link).contains('.') => intern(&format!("{module}.{link}")),
                _ => link,
            })
            .collect();
        super::builtin_checks::join_passer_path(label, &links)
    }

    /// `passer_at`'s rule.
    fn passer_label(&self, passer: Symbol, origin: &Origin) -> Symbol {
        match origin.callee {
            Some(label) if label == passer || resolve(label).ends_with(&format!(".{passer}")) => {
                label
            }
            _ => passer,
        }
    }

    /// What the body of its function (or the method body `body`) asks of
    /// the annotation variable `var` for the builtins it gives it to.
    pub(super) fn builtin_needs_of(&self, var: TyVar, body: Option<Symbol>) -> Vec<BuiltinCheck> {
        (self.builtin_needs.get(&(self.rigid_rep_var(var), body)))
            .cloned()
            .unwrap_or_default()
    }

    /// The modules of the definitions of other modules on the way to the
    /// builtin of the need `index` of `var` (`need_owners`).
    fn need_owners_of(
        &self,
        var: TyVar,
        body: Option<Symbol>,
        index: usize,
    ) -> Vec<crate::defs::ModuleId> {
        (self.need_owners.get(&(self.rigid_rep_var(var), body)))
            .and_then(|owners| owners.get(index))
            .cloned()
            .unwrap_or_default()
    }

    /// The functions and methods the body passes `var` through to the
    /// builtin of its need `index` (`builtin_needs_of`).
    fn need_path(&self, var: TyVar, body: Option<Symbol>, index: usize) -> Vec<Symbol> {
        (self.need_paths.get(&(self.rigid_rep_var(var), body)))
            .and_then(|paths| paths.get(index))
            .cloned()
            .unwrap_or_default()
    }

    /// The type the body gives a decoder with `var` inside it, of its
    /// need `index` (`need_within`), with `subject` for `var`: if nothing
    /// else in it is left open.
    fn within_at(
        &self,
        var: TyVar,
        body: Option<Symbol>,
        index: usize,
        subject: &Type,
    ) -> Option<Type> {
        let whole = self.within_given(var, body, index, subject)?;
        let mut rigid = false;
        map_rigid(&whole, &mut |r| {
            rigid = true;
            Type::Rigid(r)
        });
        (free_vars_in(&whole).is_empty() && !rigid).then_some(whole)
    }

    /// The type the body gives a decoder with `var` inside it, of its
    /// need `index`, with `subject` for `var`, whatever else in it is
    /// left open (another annotation variable: `Option(u)` of a body
    /// that passes its own `u` on).
    fn within_given(
        &self,
        var: TyVar,
        body: Option<Symbol>,
        index: usize,
        subject: &Type,
    ) -> Option<Type> {
        let rep = self.rigid_rep_var(var);
        let within = (self.need_within.get(&(rep, body)))
            .and_then(|within| within.get(index).cloned().flatten())?;
        let whole = map_rigid(&within, &mut |r| match self.rigid_rep_var(r.var) == rep {
            true => subject.clone(),
            false => Type::Rigid(r),
        });
        Some(self.apply(&whole))
    }

    /// Whether the decoder of `check` refuses `ty`, given whole.
    fn decodes_whole_refused(
        &self,
        check: BuiltinCheck,
        ty: &Type,
        owner: &[crate::defs::ModuleId],
    ) -> bool {
        let BuiltinCheck::Decodes {
            builtin, decoding, ..
        } = check
        else {
            return false;
        };
        let ty = crate::types::canonical::canonicalize(self.tables.resolver(), &self.apply(ty));
        (self.decode_refusal(&resolve(builtin), decoding, None, &ty, owner, Span::BUILTIN))
            .is_some()
    }

    /// The trait methods the body of its function calls on a value of
    /// the type of the annotation variable `var`, over the variables of
    /// the signature (each as the variable of its representative).
    pub(super) fn via_needs_of(&self, var: TyVar, body: Option<Symbol>) -> Vec<ViaNeed> {
        let rep = |checker: &Self, ty: &Type| {
            map_rigid(&checker.apply(ty), &mut |r| {
                Type::Var(checker.rigid_rep_var(r.var))
            })
        };
        (self
            .via_needs
            .get(&(self.rigid_rep_var(var), body))
            .into_iter()
            .flatten())
        .map(|need| ViaNeed {
            tr: need.tr,
            method: need.method,
            receiver: rep(self, &need.receiver),
            method_ty: rep(self, &need.method_ty),
        })
        .collect()
    }

    /// How often (`add_via_need`) each part of the need `held`, at
    /// `index` of the variable `var` of `body`, grew, and once more
    /// for each part a use that hands it on as `handed` gives a larger
    /// type than `held` has there.
    fn handed_growth(
        &self,
        (var, body, index): (TyVar, Option<Symbol>, usize),
        held: &ViaNeed,
        handed: &ViaNeed,
    ) -> Rc<[u8]> {
        let grown = (self.via_growth.get(&(self.rigid_rep_var(var), body)))
            .and_then(|growth| growth.get(index))
            .cloned();
        grown_parts(grown.as_deref().unwrap_or(&[]), held, handed)
    }

    /// `via_needs_of`, kept while the needs do not grow (`via_cache`).
    fn vias_of(&mut self, var: TyVar, body: Option<Symbol>) -> Rc<Vec<ViaNeed>> {
        let key = (self.rigid_rep_var(var), body);
        if let Some(found) = self.via_cache.get(&key) {
            return found.clone();
        }
        let found = Rc::new(self.via_needs_of(var, body));
        self.via_cache.insert(key, found.clone());
        found
    }

    /// A call of a trait method owed (`Pred::Via`), its receiver known
    /// now: on an annotation variable, a need of the body the call is in
    /// (`in_body`); on a type, decided with the module's bodies
    /// (`via_waiting`), at `origin` (each type the call gives at its
    /// place in `places`), naming `passer`. Whether a need grew.
    pub(super) fn via_owed(
        &mut self,
        need: ViaNeed,
        passer: Option<Symbol>,
        origin: Origin,
        (places, arguments): (Places, Arguments),
        in_body: Option<Symbol>,
    ) -> bool {
        match self.apply(&need.receiver) {
            Type::Var(_) | Type::Error | Type::Never => false,
            Type::Rigid(r) => self.add_via_need(r, need, in_body, Rc::from([])),
            _ => {
                self.via_waiting.push(ViaUse {
                    need,
                    passer,
                    origin,
                    places,
                    arguments,
                    in_body,
                });
                false
            }
        }
    }

    /// The body `in_body` calls a trait method on a value of the type of
    /// its annotation variable `r`. Whether that is news.
    ///
    /// `grown` is how often each part of the need (the receiver, each
    /// parameter of the method's type, its result: `need_parts`) grew on
    /// its way: a use that hands it on with a larger type in a part than
    /// it was given there counts for that part (`handed_growth`; none for
    /// a call the body makes itself). A function that calls itself at a
    /// growing type (`rot(n - 1, x, [y])` of a `rot` that calls
    /// `Pick.pick(x, y)`) hands its need on one level deeper each time
    /// round, without end: a need is gathered while no part of it grew
    /// more than `GROWTH_STEPS` times. A part that only takes another
    /// part's type (`rot(n - 1, x, R(u), w, t)` moves `w` and `t` on)
    /// grows when that type is larger, and not otherwise, so a type that
    /// moves round the parts is followed to every part, each part up to
    /// two levels of growth past the types the body's own calls give,
    /// whatever the other parts did meanwhile. That ends: each part's
    /// type grows at most twice, by at most a type a use writes, so every
    /// need gathered is of bounded size over the finitely many type names
    /// and variables of the module. A need found again with less growth
    /// keeps the lesser count, part by part, and is handed on again.
    fn add_via_need(
        &mut self,
        r: RigidId,
        need: ViaNeed,
        in_body: Option<Symbol>,
        grown: Rc<[u8]>,
    ) -> bool {
        if grown.iter().any(|&g| g > GROWTH_STEPS) {
            return false;
        }
        let grown = match grown.is_empty() {
            true => vec![0; need_parts(&need).len()].into(),
            false => grown,
        };
        let key = (self.rigid_rep_var(r.var), in_body);
        let needs = self.via_needs.entry(key).or_default();
        let growth = self.via_growth.entry(key).or_default();
        growth.resize(needs.len(), Rc::from([]));
        let hash = shape_hash(&[&need.receiver, &need.method_ty]);
        let bucket = (self.via_index.entry(key).or_default())
            .entry(hash)
            .or_default();
        if let Some(&at) = bucket.iter().find(|&&at| needs[at] == need) {
            let held = &growth[at];
            let least: Rc<[u8]> = (held.iter().zip(grown.iter()))
                .map(|(a, b)| *a.min(b))
                .collect();
            if held.len() != grown.len() || least == *held {
                return false;
            }
            growth[at] = least;
            self.via_cache.remove(&key);
            self.grown_needs.push(key);
            return true;
        }
        bucket.push(needs.len());
        growth.push(grown);
        needs.push(need);
        self.via_cache.remove(&key);
        self.grown_needs.push(key);
        true
    }

    /// The body `in_body` gives its annotation variable `r` to a builtin
    /// that asks `check` of it, through the functions and methods `path`.
    /// Whether that is news.
    /// `within` is the type the builtin is given with `r` inside it,
    /// if the need came with one (`need_within`).
    fn add_builtin_need(
        &mut self,
        r: RigidId,
        check: BuiltinCheck,
        in_body: Option<Symbol>,
        (path, owners): (Vec<Symbol>, Vec<crate::defs::ModuleId>),
        within: Option<Type>,
    ) -> bool {
        let key = (self.rigid_rep_var(r.var), in_body);
        let needs = self.builtin_needs.entry(key).or_default();
        if needs.contains(&check.unwritten()) {
            return false;
        }
        needs.push(check.unwritten());
        self.need_paths.entry(key).or_default().push(path);
        self.need_owners.entry(key).or_default().push(owners);
        self.need_within.entry(key).or_default().push(within);
        self.grown_needs.push(key);
        true
    }

    /// Decide the call `need` of a trait method, in the body `in_body`:
    /// on an annotation variable, a need of that body; on a type, what
    /// the method of the type's impl (or the trait's default) asks of the
    /// types the call gives it (`leaves`). With `placing`, the checks of
    /// types are made, each where the use gave its type; without, only
    /// what the body's annotation variables owe is gathered. Whether a
    /// need grew.
    fn apply_via(
        &mut self,
        need: &ViaNeed,
        in_body: Option<Symbol>,
        placing: Option<&Placing>,
        grown: Rc<[u8]>,
    ) -> bool {
        match self.apply(&need.receiver) {
            Type::Var(_) | Type::Error | Type::Never => false,
            Type::Rigid(r) => self.add_via_need(r, need.clone(), in_body, grown),
            receiver => {
                let leaves = self.leaves(need.tr, need.method, &receiver, &need.method_ty);
                // (The method of the type's impl a note names, `H.again`.)
                let link = (self.type_name_for_impl(&receiver))
                    .map(|head| intern(&format!("{head}.{}", need.method)));
                let mut added = false;
                for leaf in leaves.iter() {
                    match leaf {
                        Leaf::Check(check, ty, param) => match self.apply(ty) {
                            Type::Rigid(r) => {
                                added |= self.add_builtin_need(
                                    r,
                                    *check,
                                    in_body,
                                    (Vec::new(), Vec::new()),
                                    None,
                                )
                            }
                            Type::Var(_) | Type::Error | Type::Never => {}
                            ty => match placing {
                                Some(placing) => {
                                    self.check_placed(*check, &ty, *param, placing, link)
                                }
                                // (What the parts of a type made of the body's
                                // own variables owe: `R(u)` of a method that
                                // calls itself with it.)
                                None => {
                                    let origin = Origin {
                                        span: Span::BUILTIN,
                                        callee: None,
                                        op: None,
                                        header: None,
                                    };
                                    added |= self.owe_parts_quietly(
                                        *check,
                                        &ty,
                                        (in_body, None, &[]),
                                        origin,
                                    );
                                }
                            },
                        },
                        Leaf::Via(via) => {
                            if let Type::Rigid(r) = self.apply(&via.receiver) {
                                let grown = grown_parts(&grown, need, via);
                                added |= self.add_via_need(r, via.clone(), in_body, grown);
                            }
                        }
                    }
                }
                added
            }
        }
    }

    /// What the annotation variables of the body `in_body` in `ty`, a type
    /// a use gives a builtin's check `check` (through `passer`, of the
    /// modules `owners`), owe as its parts (`check_builtin_argument`,
    /// `owe_for_variables_inside`): `u` in a cell of `R(u)` given to
    /// `csv.parse`. Gathered without the errors, which the use's own
    /// check gives once the needs are known. Whether a need grew.
    fn owe_parts_quietly(
        &mut self,
        check: BuiltinCheck,
        ty: &Type,
        (in_body, passer, owners): (Option<Symbol>, Option<Symbol>, &[crate::defs::ModuleId]),
        origin: Origin,
    ) -> bool {
        let rigid = super::inference::rigid_vars(ty);
        if rigid.is_empty() || !free_vars_in(ty).is_empty() {
            return false;
        }
        let keys: Vec<(TyVar, Option<Symbol>)> = (rigid.iter())
            .map(|r| (self.rigid_rep_var(r.var), in_body))
            .collect();
        let count = |checker: &Self| {
            (keys.iter())
                .map(|key| checker.builtin_needs.get(key).map_or(0, Vec::len))
                .sum::<usize>()
        };
        let before = count(self);
        let errors = self.errors.len();
        let lacking = self.lacking.clone();
        let body = std::mem::replace(&mut self.body_owner, in_body);
        self.check_builtin_argument(check, ty, (passer, &[]), owners, origin);
        self.body_owner = body;
        self.errors.truncate(errors);
        self.lacking = lacking;
        if count(self) == before {
            return false;
        }
        self.grown_needs.extend(keys);
        true
    }

    /// Check `check` of the type `ty`, where the use `placing` gave it,
    /// naming the function the caller called and `link`, the method of the
    /// impl the call reaches.
    fn check_placed(
        &mut self,
        check: BuiltinCheck,
        ty: &Type,
        param: Option<usize>,
        placing: &Placing,
        link: Option<Symbol>,
    ) {
        // (At the argument of the method's parameter whose type it is,
        // if the call is the method's own; else where a type argument
        // gives it.)
        let argument = param.and_then(|param| placing.arguments.get(param).copied().flatten());
        // (A type made of one the call gives, `List(Meta)` of a function
        // that wraps the `Meta` it is given: where that one is given.)
        let argument = argument.or_else(|| {
            // (Of two arguments that give it, the first: `Int, Int`.)
            let exact = (placing.places.iter())
                .filter(|(given, ..)| self.apply(given) == *ty)
                .min_by_key(|(_, origin, _)| origin.span.start);
            let within = || {
                (placing.places.iter())
                    .filter(|(given, ..)| {
                        let given = self.apply(given);
                        !matches!(given, Type::Var(_)) && part_of(&given, ty)
                    })
                    .max_by_key(|(given, origin, _)| {
                        (
                            type_size(&self.apply(given)),
                            std::cmp::Reverse(origin.span.start),
                        )
                    })
            };
            (exact.or_else(within)).map(|(_, origin, written)| (*origin, *written))
        });
        let (origin, written) = argument.unwrap_or((placing.origin, None));
        let check = match check {
            BuiltinCheck::Decodes {
                builtin, decoding, ..
            } => BuiltinCheck::Decodes {
                builtin,
                decoding,
                written,
            },
            other => other,
        };
        // (The call of the method itself names it already.)
        let through: Vec<Symbol> = link
            .filter(|link| placing.passer != Some(*link))
            .into_iter()
            .collect();
        self.check_builtin_argument(check, ty, (placing.passer, &through), &[], origin);
    }

    /// The method `method` of the impl of `tr` for the type `receiver`
    /// that a call of the type `method_ty` reaches: of a trait with
    /// parameters, the impl at the trait arguments that type gives them
    /// (the trait's own signature read against it); none while they are
    /// undecided.
    fn reached_method(
        &self,
        tr: TraitKey,
        receiver: &Type,
        method: Symbol,
        method_ty: &Type,
    ) -> Option<&MethodEntry> {
        let head = self.type_name_for_impl(receiver)?;
        if let Some(entry) = self.tables.impl_methods.get(head, method, tr) {
            return Some(entry);
        }
        let info = self.tables.traits.get(&tr)?;
        let (_, declared) = info.methods.iter().find(|(name, _)| *name == method)?;
        let mut vars = info.param_var_ids.clone();
        vars.push(info.self_var);
        vars.extend(free_vars_in(declared));
        let mut mapping: HashMap<TyVar, Type> = HashMap::new();
        match_type(declared, method_ty, &vars, &mut mapping);
        let args: Vec<Type> = (info.param_var_ids.iter())
            .map(|v| mapping.get(v).cloned().unwrap_or(Type::Var(*v)))
            .collect();
        let (_, _, at) = self.impl_reached(tr, head, Some(receiver), &args)?;
        self.tables.impl_methods.get_at(head, method, tr, at)
    }

    /// What the method `method` of the impl of `tr` for `receiver` (or
    /// the trait's default it takes), called with the type `method_ty`,
    /// asks: the checks of the types it gives builtins, and the trait
    /// methods it calls on an annotation variable of a caller, through
    /// the methods it calls in turn. Kept by the method and the types
    /// (`leaf_memo`): each call of the method on them reads it.
    fn leaves(
        &mut self,
        tr: TraitKey,
        method: Symbol,
        receiver: &Type,
        method_ty: &Type,
    ) -> Rc<Vec<Leaf>> {
        let receiver = self.apply(receiver);
        let method_ty = self.apply(method_ty);
        let key = (method, shape_hash(&[&receiver, &method_ty]));
        let same = |at: &(TraitKey, Type, Type, Rc<Vec<Leaf>>)| {
            at.0 == tr && same_shape(&[&at.1, &at.2], &[&receiver, &method_ty])
        };
        if let Some(found) = self
            .leaf_memo
            .get(&key)
            .and_then(|at| at.iter().find(|at| same(at)))
        {
            return found.3.clone();
        }
        // A method that calls itself on the same types: what it asks is
        // what the outer call gathers. One that calls itself at another
        // type (a default method's `Nest.nest(self, [x], n - 1)`) would
        // ask at a new type each round: past the second round, what it
        // asks is what the rounds before it gather.
        let mut rounds = 0;
        for (t, m, r, ty) in &self.leaf_busy {
            if *t == tr && *m == method && same_shape(&[r], &[&receiver]) {
                if same_shape(&[ty], &[&method_ty]) {
                    return Rc::new(Vec::new());
                }
                rounds += 1;
            }
        }
        if rounds >= 2 {
            return Rc::new(Vec::new());
        }
        let mut out = Vec::new();
        let entry = (self.reached_method(tr, &receiver, method, &method_ty))
            .filter(|entry| !entry.structural)
            .cloned();
        if let Some(entry) = entry {
            self.leaf_busy
                .push((tr, method, receiver.clone(), method_ty.clone()));
            let scheme = self.method_scheme(&entry);
            // (The method's type read against the call's: no variable of
            // the session is bound.)
            let mut mapping: HashMap<TyVar, Type> = HashMap::new();
            match_type(&scheme.ty, &method_ty, &scheme.vars, &mut mapping);
            let preds: Vec<Pred> = (scheme.preds.iter())
                .map(|pred| pred.substitute(&mapping))
                .collect();
            let given: HashMap<TyVar, Type> = (preds.iter())
                .filter_map(|pred| match pred {
                    Pred::Given { subject, given, .. } => {
                        Some((self.rigid_rep_var(*given), self.apply(subject)))
                    }
                    _ => None,
                })
                .collect();
            // (The parameter of the method whose type a predicate's
            // subject is in.)
            let param_of = |subject: &Type| {
                let (Type::Var(v), Type::Fun(params, _)) = (subject, &scheme.ty) else {
                    return None;
                };
                (params.iter()).position(|param| free_vars_in(param).contains(v))
            };
            for (pred, written) in preds.iter().zip(&scheme.preds) {
                match pred {
                    Pred::Builtin { check, subject, .. } => {
                        let param = param_of(written.subject());
                        out.push(Leaf::Check(*check, self.apply(subject), param));
                    }
                    Pred::Given {
                        subject,
                        given: var,
                        body,
                        ..
                    } => {
                        let param = param_of(written.subject());
                        for check in self.builtin_needs_of(*var, *body) {
                            out.push(Leaf::Check(check, self.apply(subject), param));
                        }
                        for via in self.vias_of(*var, *body).iter() {
                            let via = self.at_use(via, &given);
                            self.expand(via, &mut out);
                        }
                    }
                    Pred::Via {
                        tr,
                        method,
                        receiver,
                        method_ty,
                        ..
                    } => {
                        let via = ViaNeed {
                            tr: *tr,
                            method: *method,
                            receiver: self.apply(receiver),
                            method_ty: self.apply(method_ty),
                        };
                        self.expand(via, &mut out);
                    }
                    _ => {}
                }
            }
            self.leaf_busy.pop();
        }
        // (Each once: methods that call each other give the same checks
        // many times over.)
        let mut leaves: Vec<Leaf> = Vec::with_capacity(out.len());
        for leaf in out {
            let known = leaves.iter().any(|seen| match (seen, &leaf) {
                (Leaf::Check(a, x, p), Leaf::Check(b, y, q)) => a == b && x == y && p == q,
                (Leaf::Via(a), Leaf::Via(b)) => a == b,
                _ => false,
            });
            if !known {
                leaves.push(leaf);
            }
        }
        let out = Rc::new(leaves);
        (self.leaf_memo.entry(key).or_default()).push((tr, receiver, method_ty, out.clone()));
        out
    }

    /// The leaves of the trait-method call `via`, gathered into `out`.
    fn expand(&mut self, via: ViaNeed, out: &mut Vec<Leaf>) {
        match self.apply(&via.receiver) {
            Type::Rigid(_) => out.push(Leaf::Via(via)),
            Type::Var(_) | Type::Error | Type::Never => {}
            receiver => {
                // (A method the method calls: its parameters are none of
                // the call's.)
                let leaves = self.leaves(via.tr, via.method, &receiver, &via.method_ty);
                out.extend(leaves.iter().map(|leaf| match leaf {
                    Leaf::Check(check, ty, _) => Leaf::Check(*check, ty.clone(), None),
                    via => via.clone(),
                }));
            }
        }
    }

    /// Whether the call `via` names an annotation variable.
    fn names_a_variable(&self, via: &ViaNeed) -> bool {
        let mut found = false;
        for ty in [&via.receiver, &via.method_ty] {
            map_rigid(&self.apply(ty), &mut |r| {
                found = true;
                Type::Rigid(r)
            });
        }
        found
    }

    /// The call `via` of a body's need at a use that gives the body's
    /// variables the types `given`.
    fn at_use(&self, via: &ViaNeed, given: &HashMap<TyVar, Type>) -> ViaNeed {
        ViaNeed {
            receiver: substitute_vars(&via.receiver, given),
            method_ty: substitute_vars(&via.method_ty, given),
            ..via.clone()
        }
    }

    /// The types each waiting use gives the signature's variables.
    fn given_by_use(&self) -> HashMap<usize, HashMap<TyVar, Type>> {
        let mut given_by_use: HashMap<usize, HashMap<TyVar, Type>> = HashMap::new();
        for use_ in &self.given_waiting {
            (given_by_use.entry(use_.use_id).or_default())
                .insert(self.rigid_rep_var(use_.given), self.apply(&use_.subject));
        }
        given_by_use
    }

    /// Each waiting use whose variable a body calls trait methods on,
    /// with those calls at the types the use gives the signature's
    /// variables, and the places it gives them at.
    fn uses_with_vias(&mut self) -> Vec<(GivenUse, Vec<ViaNeed>, Places)> {
        let mut given_by_use: HashMap<usize, HashMap<TyVar, Type>> = HashMap::new();
        let mut places_by_use: HashMap<usize, Places> = HashMap::new();
        for use_ in &self.given_waiting {
            let ty = self.apply(&use_.subject);
            (given_by_use.entry(use_.use_id).or_default())
                .insert(self.rigid_rep_var(use_.given), ty.clone());
            (places_by_use.entry(use_.use_id).or_default()).push((ty, use_.origin, use_.written));
        }
        let mut out = Vec::new();
        for k in 0..self.given_waiting.len() {
            let use_ = self.given_waiting[k].clone();
            if use_.taken {
                continue;
            }
            let vias = self.vias_of(use_.given, use_.body);
            if vias.is_empty() {
                continue;
            }
            let given = &given_by_use[&use_.use_id];
            let vias = vias.iter().map(|via| self.at_use(via, given)).collect();
            let places = places_by_use[&use_.use_id].clone();
            out.push((use_, vias, places));
        }
        out
    }

    /// Point what a decoder asks of its type argument, still owed in the
    /// scope, at the argument of this call that gives the type (`given`):
    /// a decoder held in a list, a record or an Option, returned by a
    /// function, or given to a function the call passes the type to
    /// (`apply(json.parse, s, Blob)`). Where the call gives the callee a
    /// value that holds the decoder as well, the callee passes the type
    /// on: a note names it (`passer`, a function of the program).
    pub(super) fn point_at_type_arguments(
        &mut self,
        given: &CallArguments,
        passer: Option<Symbol>,
        callee_owes: std::ops::Range<usize>,
    ) {
        let type_of = |checker: &Self, ty: &Type| match checker.apply(ty) {
            Type::Generic(name, args) if name.is_builtin(crate::defs::TYPE_OF) => {
                args.first().map(|arg| checker.apply(arg))
            }
            _ => None,
        };
        let types: Vec<(usize, Span, Option<Symbol>, Type)> = (given.iter().enumerate())
            .filter_map(|(i, (span, alias, ty))| Some((i, *span, *alias, type_of(self, ty)?)))
            .collect();
        if types.is_empty() {
            return;
        }
        // Whether an argument other than the one at `at` holds a decoder
        // of the type `subject`.
        let holds_decoder = |checker: &Self, at: usize, subject: &Type| {
            (given.iter().enumerate()).any(|(i, (_, _, ty))| {
                i != at && mentions_type_of(&checker.apply(ty), subject, &|t| checker.apply(t))
            })
        };
        // The other arguments that hold a decoder of the type, as their
        // names write them, in order (`twice` of `thrice(twice, mid,
        // Bool)`): the call passes the type through them on the way to
        // the definition given at `from`.
        let between = |checker: &Self, at: usize, from: Span, subject: &Type| -> Vec<Symbol> {
            (given.iter().enumerate())
                .filter(|(i, (span, _, ty))| {
                    *i != at
                        && *span != from
                        && mentions_type_of(&checker.apply(ty), subject, &|t| checker.apply(t))
                })
                .filter_map(|(_, (span, ..))| checker.arg_names.get(span).copied())
                .collect()
        };
        let scope = self.wanted_marks.last().copied().unwrap_or(0);
        // (Only the decoders whose type was unknown when they were owed:
        // `waiting_decoders`, kept small as they are decided.)
        let len = self.wanted.len();
        self.waiting_decoders
            .retain(|&k| k < len && !self.wanted[k].solved);
        let candidates: Vec<usize> = (self.waiting_decoders.iter().copied())
            .filter(|&k| k >= scope)
            .collect();
        for k in candidates {
            if self.wanted[k].solved {
                continue;
            }
            let subject = match &self.wanted[k].goal {
                Goal::Pred(Pred::Builtin {
                    check: BuiltinCheck::Decodes { .. },
                    subject,
                    ..
                }) => subject,
                Goal::Pred(Pred::Trait { tr, subject, .. }) if Self::is_decode(*tr) => subject,
                _ => continue,
            };
            let subject = self.apply(subject);
            if matches!(subject, Type::Error) {
                continue;
            }
            let Some(&(at, span, alias, _)) = types.iter().find(|(.., ty)| *ty == subject) else {
                continue;
            };
            if self.wanted[k].origin.span == span {
                continue;
            }
            let passed_on = passer.filter(|_| holds_decoder(self, at, &subject));
            let through = between(self, at, self.wanted[k].origin.span, &subject);
            let wanted = &mut self.wanted[k];
            wanted.origin.span = span;
            self.decode_places.insert(span);
            match &mut wanted.goal {
                Goal::Pred(Pred::Builtin {
                    check: BuiltinCheck::Decodes { written, .. },
                    passer: owner,
                    ..
                }) => {
                    *written = alias;
                    *owner = passed_on.or(*owner);
                }
                // (`json.Decode`.)
                Goal::Pred(Pred::Trait { asker, .. }) => {
                    if let (Some(asker), Some(passer)) = (asker, passed_on) {
                        // (The definition the call passes it to, whose
                        // body decodes it: a link of the note,
                        // `passed_to`.)
                        if let Some(before) = asker.passer.filter(|before| *before != passer) {
                            let links = self.passed_to.entry(span).or_default();
                            links.insert(0, before);
                            links.splice(0..0, through);
                        }
                        asker.passer = Some(passer);
                    }
                    if let Some(alias) = alias {
                        self.decode_aliases.insert(span, alias);
                    }
                }
                _ => {}
            }
            // Decided here: a later call that gives a decoder the same
            // type is no place of this one.
            if !matches!(subject, Type::Var(_)) {
                let origin = self.wanted[k].origin;
                match self.wanted[k].goal.clone() {
                    Goal::Pred(Pred::Builtin {
                        check,
                        subject,
                        passer,
                    }) => {
                        self.wanted[k].solved = true;
                        let owners = self.owners_at(Some(self.wanted[k].ev));
                        let (passer, links) = super::builtin_checks::passer_links(passer);
                        self.check_builtin_argument(
                            check,
                            &subject,
                            (passer, &links),
                            &owners,
                            origin,
                        );
                        self.note_builtin_outcome(check, &subject, origin.span);
                    }
                    Goal::Pred(Pred::Trait {
                        tr,
                        args,
                        subject,
                        asker,
                    }) => {
                        self.wanted[k].solved = true;
                        let ev = Some(self.wanted[k].ev);
                        let reported = self.errors.len();
                        self.verify_trait_obligation(tr, &args, &subject, origin, asker, ev);
                        self.note_trait_outcome(tr, &subject, reported);
                    }
                    _ => {}
                }
            }
        }
        // The same for a type given to an annotation variable of a
        // function the scope holds.
        let scope = self.given_marks.last().copied().unwrap_or(0);
        self.unplaced.retain(|&k| !self.given_waiting[k].placed);
        // (Not the uses this call owes: they are at its arguments.)
        let candidates: Vec<usize> = (self.unplaced.iter().copied())
            .filter(|&k| k >= scope && !callee_owes.contains(&k))
            .collect();
        for k in candidates {
            let subject = self.apply(&self.given_waiting[k].subject);
            if matches!(subject, Type::Error) {
                continue;
            }
            let Some(&(at, span, alias, _)) = types.iter().find(|(.., ty)| *ty == subject) else {
                continue;
            };
            if self.given_waiting[k].origin.span == span {
                continue;
            }
            let passed_on = passer.filter(|_| holds_decoder(self, at, &subject));
            let through = between(self, at, self.given_waiting[k].origin.span, &subject);
            if self
                .decode_places
                .contains(&self.given_waiting[k].origin.span)
            {
                self.decode_places.insert(span);
            }
            let use_ = &mut self.given_waiting[k];
            use_.origin.span = span;
            use_.placed = !matches!(subject, Type::Var(_));
            use_.written = alias;
            if let Some(passer) = passed_on
                && passer != use_.passer
            {
                let before = std::mem::replace(&mut use_.passer, passer);
                use_.through.insert(0, before);
                use_.through.splice(0..0, through);
            }
        }
    }

    /// The calls of trait methods owed in the scope whose type argument
    /// is still unknown.
    pub(super) fn open_vias(&mut self) -> Vec<usize> {
        let len = self.wanted.len();
        // (A call whose method's type has no variable left takes no type
        // argument any more: it waits for none.)
        let waiting = std::mem::take(&mut self.waiting_vias);
        self.waiting_vias = (waiting.into_iter())
            .filter(|&k| {
                k < len
                    && !self.wanted[k].solved
                    && match &self.wanted[k].goal {
                        Goal::Pred(Pred::Via { method_ty, .. }) => self.has_variable(method_ty),
                        _ => true,
                    }
            })
            .collect();
        let scope = self.wanted_marks.last().copied().unwrap_or(0);
        (self.waiting_vias.iter().copied())
            .filter(|&k| k >= scope)
            .filter(|&k| match &self.wanted[k].goal {
                Goal::Pred(Pred::Via { method_ty, .. }) => self.takes_open_type(method_ty),
                _ => false,
            })
            .collect()
    }

    /// Whether the method type `ty`, as the session has it now, takes a
    /// type argument still unknown (`type_of_var` of it applied), read
    /// without building it: every call reads each waiting call's.
    fn takes_open_type(&self, ty: &Type) -> bool {
        match self.resolved(ty) {
            Type::Generic(name, args) if name.is_builtin(crate::defs::TYPE_OF) => {
                (args.first()).is_some_and(|arg| matches!(self.resolved(arg), Type::Var(_)))
            }
            Type::Fun(params, ret) => {
                (params.iter().chain([&**ret])).any(|ty| self.takes_open_type(ty))
            }
            _ => false,
        }
    }

    /// Whether `ty`, as the session has it now, has a variable nothing
    /// decided yet, read without building it.
    fn has_variable(&self, ty: &Type) -> bool {
        match self.resolved(ty) {
            Type::Var(_) => true,
            Type::Fun(params, ret) => {
                params.iter().any(|t| self.has_variable(t)) || self.has_variable(ret)
            }
            Type::Generic(_, ts) => ts.iter().any(|t| self.has_variable(t)),
            Type::Container(c) => c.parts().any(|t| self.has_variable(t)),
            _ => false,
        }
    }

    /// `ty` with the variables it is at its outside followed to what they
    /// stand for.
    fn resolved<'a>(&'a self, mut ty: &'a Type) -> &'a Type {
        while let Type::Var(v) = ty
            && let Some(Some(bound)) = self.tables.vars.subst.get(*v)
        {
            ty = bound;
        }
        ty
    }

    /// Point each of the calls `open` of trait methods whose type argument
    /// this call gave at the argument that gave it (`given`).
    pub(super) fn point_vias_at_type_arguments(&mut self, given: &CallArguments, open: &[usize]) {
        for &k in open {
            let Goal::Pred(Pred::Via {
                method_ty,
                at: None,
                ..
            }) = &self.wanted[k].goal
            else {
                continue;
            };
            // The first type argument the method takes, as the call has
            // it now.
            let Some(taken) = type_of_first(&self.apply(method_ty)) else {
                continue;
            };
            let taken = self.apply(&taken);
            if matches!(taken, Type::Var(_)) {
                continue;
            }
            let place = given.iter().find(|(_, _, ty)| match self.apply(ty) {
                Type::Generic(name, args) if name.is_builtin(crate::defs::TYPE_OF) => {
                    args.first().is_some_and(|arg| self.apply(arg) == taken)
                }
                _ => false,
            });
            if let Some((span, ..)) = place {
                self.wanted[k].origin.span = *span;
            }
        }
    }

    /// Decide what waited for the bodies of the module's functions: what
    /// each type given to an annotation variable of a signature must be.
    /// A body that gives its own annotation variable to another function
    /// asks of it what that function asks; a trait method called on a
    /// value of such a variable's type asks, at each use, what the method
    /// of the type the use gives asks.
    pub(super) fn settle_builtin_needs(&mut self) {
        // What each body's annotation variables owe, through the
        // functions and trait methods they are given to, until it stops
        // growing; then each use's checks.
        // The uses of each variable, by the variable's representative and
        // its body: a use is looked at again when what its variable owes
        // grows (`grown_needs`).
        let mut by_given: HashMap<(TyVar, Option<Symbol>), Vec<usize>> = HashMap::new();
        for (k, use_) in self.given_waiting.iter().enumerate() {
            let key = (self.rigid_rep_var(use_.given), use_.body);
            by_given.entry(key).or_default().push(k);
        }
        let given_by_use = self.given_by_use();
        self.grown_needs.clear();
        // (Kept by variable from here on: each new need drops its own.)
        self.via_cache.clear();
        let mut queue: std::collections::VecDeque<usize> = (0..self.given_waiting.len()).collect();
        let mut queued = vec![true; self.given_waiting.len()];
        loop {
            while let Some(k) = queue.pop_front() {
                queued[k] = false;
                let use_ = self.given_waiting[k].clone();
                if use_.taken {
                    continue;
                }
                let subject = self.apply(&use_.subject);
                if !matches!(subject, Type::Rigid(_)) {
                    // (A type made of the caller's own variables, `R(u)` of
                    // `rot(n - 1, text, R(u), w, t)`: what its parts owe.)
                    let mut owners: Vec<crate::defs::ModuleId> = use_.owner.into_iter().collect();
                    owners.extend(use_.also.iter().copied());
                    for check in self.builtin_needs_of(use_.given, use_.body) {
                        let at = (use_.in_body, Some(use_.passer), owners.as_slice());
                        self.owe_parts_quietly(check, &subject, at, use_.origin);
                    }
                }
                if let Type::Rigid(r) = subject {
                    let needs = self.builtin_needs_of(use_.given, use_.body);
                    for (index, check) in needs.into_iter().enumerate() {
                        let mut path = vec![use_.passer];
                        path.extend(self.need_path(use_.given, use_.body, index));
                        let mut owners: Vec<crate::defs::ModuleId> =
                            use_.owner.into_iter().collect();
                        owners.extend(use_.also.iter().copied());
                        owners.extend(self.need_owners_of(use_.given, use_.body, index));
                        // (The type the builtin is given, with this
                        // body's own variable for the one passed on:
                        // `Option(u)` where `read` decodes `Option(t)`
                        // and is given `u`.)
                        let within =
                            self.within_given(use_.given, use_.body, index, &Type::Rigid(r));
                        self.add_builtin_need(r, check, use_.in_body, (path, owners), within);
                    }
                }
                // (A call on types that name no annotation variable owes
                // none of a body's: its checks are made below.)
                let vias = self.vias_of(use_.given, use_.body);
                for (index, held) in vias.iter().enumerate() {
                    let via = self.at_use(held, &given_by_use[&use_.use_id]);
                    if self.names_a_variable(&via) {
                        let grown = self.handed_growth((use_.given, use_.body, index), held, &via);
                        self.apply_via(&via, use_.in_body, None, grown);
                    }
                }
                for key in std::mem::take(&mut self.grown_needs) {
                    for &u in by_given.get(&key).into_iter().flatten() {
                        if !queued[u] {
                            queued[u] = true;
                            queue.push_back(u);
                        }
                    }
                }
            }
            let mut grown = false;
            for k in 0..self.via_waiting.len() {
                let use_ = self.via_waiting[k].clone();
                if self.names_a_variable(&use_.need) {
                    grown |= self.apply_via(&use_.need, use_.in_body, None, Rc::from([]));
                }
            }
            for key in std::mem::take(&mut self.grown_needs) {
                for &u in by_given.get(&key).into_iter().flatten() {
                    if !queued[u] {
                        queued[u] = true;
                        queue.push_back(u);
                    }
                }
            }
            if !grown && queue.is_empty() {
                break;
            }
        }
        // (What a method asks may have grown with what its body's
        // variables owe.)
        self.leaf_memo.clear();
        for (use_, vias, places) in self.uses_with_vias() {
            let placing = Placing {
                passer: Some(use_.passer),
                origin: use_.origin,
                places,
                arguments: Vec::new(),
            };
            for via in vias {
                self.apply_via(&via, use_.in_body, Some(&placing), Rc::from([]));
            }
        }
        // (The traits an impl's method of which asks something of what it
        // is given, or calls a trait method that may: a call on a type of
        // another trait's method has nothing to place. Asked of the traits
        // called here only, each once: a look at every impl of the
        // session for each module's check made a chain of n modules with
        // an impl each take time n squared.)
        let mut asking: HashMap<TraitKey, bool> = HashMap::new();
        let asks = |checker: &Self, tr: TraitKey| {
            (checker.tables.impl_methods.of_trait(tr).iter()).any(|key| {
                (checker
                    .tables
                    .impl_methods
                    .get_at(key.0, key.1, key.2, key.3))
                .is_some_and(|entry| {
                    (entry.preds.iter()).any(|pred| {
                        matches!(
                            pred,
                            Pred::Builtin { .. } | Pred::Given { .. } | Pred::Via { .. }
                        )
                    })
                })
            })
        };
        for use_ in std::mem::take(&mut self.via_waiting) {
            // (A call on a type whose method asks nothing of what it is
            // given has nothing to place.)
            let receiver = self.apply(&use_.need.receiver);
            if !matches!(
                receiver,
                Type::Var(_) | Type::Rigid(_) | Type::Error | Type::Never
            ) {
                let need = &use_.need;
                let asked = *asking.entry(need.tr).or_insert_with(|| asks(self, need.tr));
                if !asked
                    || self
                        .leaves(need.tr, need.method, &receiver, &need.method_ty)
                        .is_empty()
                {
                    continue;
                }
            }
            // (A type the calling function writes as the method's type
            // argument itself, `x.one(List(Int))`, is none the call
            // gives: no place names it.)
            let mut written = Vec::new();
            written_type_arguments(&use_.need.method_ty, &mut written);
            let written: Vec<Type> = written.iter().map(|ty| self.apply(ty)).collect();
            let places = (use_.places.into_iter())
                .filter(|(given, ..)| !written.contains(&self.apply(given)))
                .collect();
            // (The call of a trait method itself names the method of the
            // impl it reaches, as a call on the type does: `S.ex`.)
            let passer = use_.passer.or_else(|| {
                let receiver = self.apply(&use_.need.receiver);
                let head = self.type_name_for_impl(&receiver)?;
                (!use_.arguments.is_empty())
                    .then(|| intern(&format!("{head}.{}", use_.need.method)))
            });
            let placing = Placing {
                passer,
                origin: use_.origin,
                places,
                arguments: use_.arguments,
            };
            self.apply_via(&use_.need, use_.in_body, Some(&placing), Rc::from([]));
        }
        // What another module, or a later REPL entry, reads of this
        // module's impls and traits: the needs, decided.
        for key in self.tables.impl_methods.own_keys() {
            let Some(entry) = (self.tables.impl_methods).get_at(key.0, key.1, key.2, key.3) else {
                continue;
            };
            let settled = self.settled_preds(&entry.preds);
            if let Some(entry) = self.tables.impl_methods.own_mut(&key) {
                entry.preds = settled;
            }
        }
        let own_traits: Vec<TraitKey> = self.tables.traits.own_keys().copied().collect();
        for key in own_traits {
            let Some(info) = self.tables.traits.get(&key) else {
                continue;
            };
            // Each default's variables: `Self`, the trait's parameters and
            // the method's own.
            let methods: Vec<(Symbol, Vec<TyVar>)> = (info.methods.iter())
                .filter(|(name, _)| info.default_method_bodies.contains_key(name))
                .map(|(name, ty)| {
                    let mut vars = free_vars_in(ty);
                    vars.push(info.self_var);
                    vars.extend(info.param_var_ids.iter().copied());
                    (*name, vars)
                })
                .collect();
            let mut needs: HashMap<(TyVar, Symbol), Vec<BuiltinCheck>> = HashMap::new();
            let mut vias: HashMap<(TyVar, Symbol), Vec<ViaNeed>> = HashMap::new();
            for (method, vars) in methods {
                let body = Some(body_key(key, "", method));
                for var in &vars {
                    let of_var = self.builtin_needs_of(*var, body);
                    if !of_var.is_empty() {
                        needs.insert((*var, method), of_var);
                    }
                    let of_var = self.via_needs_of(*var, body);
                    if !of_var.is_empty() {
                        vias.insert((*var, method), of_var);
                    }
                }
            }
            if let Some(info) = self.tables.traits.get_mut(&key) {
                info.builtin_needs = needs;
                info.via_needs = vias;
            }
        }
        // (`unplaced` holds places in `given_waiting`.)
        self.unplaced.clear();
        for use_ in std::mem::take(&mut self.given_waiting) {
            if use_.taken {
                continue;
            }
            // (A decoded type with impls for some instantiations only is
            // judged at the type the use gives, an annotation variable of
            // the caller too: `Box(c)` is no instantiation with an impl,
            // as where the caller decodes it itself.)
            if self.tables.held_needs.contains_key(&use_.given) {
                self.judge_held_decode(&use_);
                continue;
            }
            if matches!(self.apply(&use_.subject), Type::Rigid(_)) {
                continue;
            }
            let needs = self.builtin_needs_of(use_.given, use_.body);
            for (index, check) in needs.into_iter().enumerate() {
                let check = match check {
                    BuiltinCheck::Decodes {
                        builtin, decoding, ..
                    } => BuiltinCheck::Decodes {
                        builtin,
                        decoding,
                        written: use_.written,
                    },
                    other => other,
                };
                let mut through = use_.through.clone();
                through.extend(self.need_path(use_.given, use_.body, index));
                let passer = (Some(use_.passer), through.as_slice());
                // (The modules on the way: the definition's, those its
                // bound hands the type to, those the body's need passes.)
                let mut owners: Vec<crate::defs::ModuleId> = use_.owner.into_iter().collect();
                owners.extend(use_.also.iter().copied());
                owners.extend(self.need_owners_of(use_.given, use_.body, index));
                // (The type the body gives the decoder, judged whole where
                // it refuses it: the decoder's own refusal of it. Also
                // where the type given alone has a decoder and the whole
                // has none: `Option(t)` of `Option(Int)` is an Option in
                // an Option.)
                let (check, subject) =
                    match self.within_at(use_.given, use_.body, index, &use_.subject) {
                        Some(whole) if self.decodes_whole_refused(check, &whole, &owners) => {
                            (check.unwritten(), whole)
                        }
                        // (An Option in an Option whatever else is open:
                        // `read(s, Option(u))` where `read` decodes
                        // `Option(t)`.)
                        _ => match self.within_given(use_.given, use_.body, index, &use_.subject) {
                            Some(whole) if super::builtin_checks::nests_option(&whole) => {
                                (check.unwritten(), whole)
                            }
                            _ => (check, use_.subject.clone()),
                        },
                    };
                self.check_builtin_argument(check, &subject, passer, &owners, use_.origin);
            }
        }
    }

    /// Judge, at the use `use_` gives the variables of a decoded type
    /// with impls for some instantiations only (`held_needs`), the type
    /// whole: `Box(Bool)` has no impl, nor a part of `List(Box(Bool))`.
    fn judge_held_decode(&mut self, use_: &super::builtin_needs::GivenUse) {
        let Some(&(_, _, check)) = self.tables.held_needs.get(&use_.given) else {
            return;
        };
        let Some(whole) = self.held_whole(use_.given, &use_.subject) else {
            return;
        };
        if !free_vars_in(&whole).is_empty() {
            return;
        }
        // (An annotation variable of the caller gives it, `wrap(text: String,
        // type c)` of `boxed(text, c)`: no instantiation the impls are for
        // is `Box(c)`, as where the caller decodes it itself.)
        if !super::inference::rigid_vars(&whole).is_empty() {
            self.refuse_held_at_variable(use_, check, &whole);
            return;
        }
        let builtin = check.builtin();
        // (A note names a decoder of a module, `json.parse`; a type's
        // `decode` method, `Box(t).decode(v)`, is no link a note writes.)
        let note = use_.passer != builtin && resolve(builtin).contains('.');
        let mut owners: Vec<crate::defs::ModuleId> = use_.owner.into_iter().collect();
        owners.extend(use_.also.iter().copied());
        if self.decodes_whole_refused(check, &whole, &owners) {
            let passer = (note.then_some(use_.passer), &use_.through[..]);
            self.check_builtin_argument(check, &whole, passer, &owners, use_.origin);
        }
    }

    /// Refuse, at the use `use_`, the decoded type `whole` of a held need
    /// where it names an annotation variable of the caller: a type in it
    /// with impls for some instantiations only (`Box(c)` beside an impl
    /// for `Box(Int)`) is none of them.
    fn refuse_held_at_variable(&mut self, use_: &GivenUse, check: BuiltinCheck, whole: &Type) {
        let Some(part) = self.held_lacking(whole) else {
            return;
        };
        let Type::Generic(head, _) = &part else {
            return;
        };
        let decode = self.written_builtin("json.Decode");
        let message = match self.only_decode_impl(*head) {
            Some(only) => format!(
                "type `{}` does not implement trait `{decode}`: the only impl is for `{}`",
                self.show_type(&part),
                self.show_type(&only)
            ),
            None => format!(
                "type '{}' does not implement trait '{decode}'",
                self.show_type(&part)
            ),
        };
        let span = use_.origin.span;
        if !self.lacking.insert(self.refused_argument(span, &part)) {
            return;
        }
        let mut diagnostic = Diagnostic::error(Code::MissingTraitImpl, span, message);
        let builtin = check.builtin();
        if use_.passer != builtin && resolve(builtin).contains('.') {
            let (passer, links) =
                self.through_let(use_.origin.callee, use_.passer, use_.through.clone());
            let builtin = intern(&self.written_builtin(&resolve(builtin)));
            diagnostic =
                diagnostic.with_note(super::builtin_checks::passes_note(passer, &links, builtin));
        }
        self.errors.push(diagnostic);
    }

    /// The type in `ty`, a decoded type, with `json.Decode` impls for
    /// some instantiations only and none at its arguments, which name an
    /// annotation variable (`held_instance_in` of a caller's variable).
    fn held_lacking(&self, ty: &Type) -> Option<Type> {
        let tr = TraitKey::builtin("Decode");
        match ty {
            Type::Generic(head, args) => {
                if self.has_instances(tr, *head)
                    && !super::inference::rigid_vars(ty).is_empty()
                    && !self.has_decode_impl_at(*head, args)
                {
                    return Some(ty.clone());
                }
                args.iter().find_map(|arg| self.held_lacking(arg))
            }
            Type::Container(c) => c.parts().find_map(|part| self.held_lacking(part)),
            _ => None,
        }
    }

    /// The decoded type of the held need `stand` (`held_needs`) at the
    /// types `subject` gives its variables.
    fn held_whole(&self, stand: TyVar, subject: &Type) -> Option<Type> {
        let (whole, vars, _) = self.tables.held_needs.get(&stand)?;
        let given = match (vars.len(), self.apply(subject)) {
            (1, one) => vec![one],
            (_, Type::Container(Container::Tuple(given))) => given,
            _ => return None,
        };
        let mapping: HashMap<TyVar, Type> = vars.iter().copied().zip(given).collect();
        Some(self.apply(&substitute_vars(whole, &mapping)))
    }

    /// The predicates of a scheme as another module reads them: what a
    /// body asks of an annotation variable of its signature is decided.
    pub(super) fn settled_preds(&self, preds: &[Pred]) -> Vec<Pred> {
        // The types the scheme gives its signature's variables.
        let given: HashMap<TyVar, Type> = (preds.iter())
            .filter_map(|pred| match pred {
                Pred::Given { subject, given, .. } => {
                    Some((self.rigid_rep_var(*given), subject.clone()))
                }
                _ => None,
            })
            .collect();
        let mut settled = Vec::new();
        for pred in preds {
            match pred {
                // (A decoded type a parameter holding a type gives parts
                // of: judged at each use, `owe_held_decode`.)
                Pred::Given { given: var, .. } if self.tables.held_needs.contains_key(var) => {
                    settled.push(pred.clone());
                }
                Pred::Given {
                    subject,
                    given: var,
                    passer,
                    body,
                    ..
                } => {
                    for check in self.builtin_needs_of(*var, *body) {
                        settled.push(Pred::Builtin {
                            check,
                            subject: subject.clone(),
                            passer: Some(*passer),
                        });
                    }
                    for via in self.via_needs_of(*var, *body) {
                        settled.push(Pred::Via {
                            tr: via.tr,
                            method: via.method,
                            receiver: substitute_vars(&via.receiver, &given),
                            method_ty: substitute_vars(&via.method_ty, &given),
                            passer: Some(*passer),
                            at: None,
                        });
                    }
                }
                // What a declared `json.Decode` bound asks for, decided.
                Pred::Trait {
                    tr,
                    args,
                    subject,
                    asker: Some(asker),
                } => settled.push(Pred::Trait {
                    tr: *tr,
                    args: args.clone(),
                    subject: subject.clone(),
                    asker: self.settled_asker(Some(*asker)),
                }),
                other => settled.push(other.clone()),
            }
        }
        settled
    }
}

/// Whether `ty` holds a value whose type mentions `TypeOf(subject)` (a
/// decoder of that type, in a record or a list too), each part read
/// through `apply`.
fn mentions_type_of(ty: &Type, subject: &Type, apply: &dyn Fn(&Type) -> Type) -> bool {
    let within = |t: &Type| mentions_type_of(&apply(t), subject, apply);
    match ty {
        Type::Generic(name, args) if name.is_builtin(crate::defs::TYPE_OF) => {
            args.first().is_some_and(|arg| apply(arg) == *subject)
        }
        Type::Generic(_, args) => args.iter().any(within),
        Type::Container(c) => c.parts().any(within),
        Type::Fun(params, ret) => params.iter().any(within) || within(ret),
        _ => false,
    }
}

/// A hash of the shape of `types`: each type variable by the place it
/// first comes at (what a call leaves general is new at each call; two
/// variables that are one stay one).
fn shape_hash(types: &[&Type]) -> u64 {
    use std::hash::{Hash, Hasher};
    fn walk(ty: &Type, h: &mut std::collections::hash_map::DefaultHasher, vars: &mut Vec<TyVar>) {
        std::mem::discriminant(ty).hash(h);
        match ty {
            Type::Var(v) => match vars.iter().position(|seen| seen == v) {
                Some(at) => at.hash(h),
                None => {
                    vars.len().hash(h);
                    vars.push(*v);
                }
            },
            Type::Generic(name, args) => {
                name.id.hash(h);
                args.iter().for_each(|t| walk(t, h, vars));
            }
            Type::Rigid(r) => r.var.hash(h),
            Type::Fun(params, ret) => {
                params.iter().for_each(|t| walk(t, h, vars));
                walk(ret, h, vars);
            }
            Type::Container(c) => c.parts().for_each(|t| walk(t, h, vars)),
            _ => {}
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut vars = Vec::new();
    for ty in types {
        walk(ty, &mut h, &mut vars);
    }
    h.finish()
}

/// How often a need a use hands on may have grown on its way
/// (`TypeChecker::add_via_need`).
const GROWTH_STEPS: u8 = 2;

/// The parts of the call `need` whose growth `TypeChecker::add_via_need`
/// counts: the receiver, and each parameter of the method's type and its
/// result.
fn need_parts(need: &ViaNeed) -> Vec<&Type> {
    let mut parts = vec![&need.receiver];
    match &need.method_ty {
        Type::Fun(params, ret) => parts.extend(params.iter().chain([&**ret])),
        other => parts.push(other),
    }
    parts
}

/// The growth (`TypeChecker::add_via_need`) of each part of `handed`,
/// handed on from `held`, whose parts grew `grown` times: one more for
/// each part with a larger type than `held` has there. Of calls of two
/// shapes (a method a method calls), each part takes the most any part
/// of `held` grew, and one more where `handed` is the larger.
fn grown_parts(grown: &[u8], held: &ViaNeed, handed: &ViaNeed) -> Rc<[u8]> {
    let (from, to) = (need_parts(held), need_parts(handed));
    let at = |k: usize| grown.get(k).copied().unwrap_or(0);
    if from.len() == to.len() {
        return (from.iter().zip(&to).enumerate())
            .map(|(k, (a, b))| at(k) + u8::from(type_size(b) > type_size(a)))
            .collect();
    }
    let most = grown.iter().copied().max().unwrap_or(0);
    let size = |parts: &[&Type]| parts.iter().map(|t| type_size(t)).sum::<usize>();
    let step = u8::from(size(&to) > size(&from));
    vec![most + step; to.len()].into()
}

/// How many types `ty` is made of, itself included.
fn type_size(ty: &Type) -> usize {
    1 + match ty {
        Type::Generic(_, parts) | Type::Con(_, parts) => parts.iter().map(type_size).sum(),
        Type::Fun(params, ret) => params.iter().map(type_size).sum::<usize>() + type_size(ret),
        Type::Container(c) => c.parts().map(type_size).sum(),
        Type::App(head, arg) => type_size(head) + type_size(arg),
        _ => 0,
    }
}

/// Whether `part` is `ty` or a type `ty` is made of.
fn part_of(part: &Type, ty: &Type) -> bool {
    part == ty
        || match ty {
            Type::Generic(_, parts) | Type::Con(_, parts) => parts.iter().any(|t| part_of(part, t)),
            Type::Fun(params, ret) => params.iter().any(|t| part_of(part, t)) || part_of(part, ret),
            Type::Container(c) => c.parts().any(|t| part_of(part, t)),
            Type::App(head, arg) => part_of(part, head) || part_of(part, arg),
            _ => false,
        }
}

/// Whether `a` and `b` have one shape: equal, with their type variables
/// renamed one to one.
fn same_shape(a: &[&Type], b: &[&Type]) -> bool {
    fn walk(a: &Type, b: &Type, names: &mut Vec<(TyVar, TyVar)>) -> bool {
        let all = |xs: &[Type], ys: &[Type], names: &mut Vec<(TyVar, TyVar)>| {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| walk(x, y, names))
        };
        match (a, b) {
            (Type::Var(x), Type::Var(y)) => match names.iter().find(|(p, q)| p == x || q == y) {
                Some((p, q)) => p == x && q == y,
                None => {
                    names.push((*x, *y));
                    true
                }
            },
            (Type::Generic(x, xs), Type::Generic(y, ys)) => x == y && all(xs, ys, names),
            (Type::Fun(xs, x), Type::Fun(ys, y)) => all(xs, ys, names) && walk(x, y, names),
            // (Two kinds of container, or tuples of two lengths, are no
            // one shape.)
            (Type::Container(x), Type::Container(y)) => match x.zip_parts(y) {
                Some(mut pairs) => pairs.all(|(x, y)| walk(x, y, names)),
                None => false,
            },
            (x, y) => x == y,
        }
    }
    let mut names = Vec::new();
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| walk(x, y, &mut names))
}

/// Bind each of the variables `vars` of `pattern` to the part of `ty` at
/// its place, into `mapping` (the first place a variable is at decides).
pub(super) fn match_type(
    pattern: &Type,
    ty: &Type,
    vars: &[TyVar],
    mapping: &mut HashMap<TyVar, Type>,
) {
    let mut zip = |xs: &[Type], ys: &[Type]| {
        for (x, y) in xs.iter().zip(ys) {
            match_type(x, y, vars, mapping);
        }
    };
    match (pattern, ty) {
        (Type::Var(v), _) if vars.contains(v) => {
            mapping.entry(*v).or_insert_with(|| ty.clone());
        }
        (Type::Generic(x, xs), Type::Generic(y, ys)) if x == y => zip(xs, ys),
        (Type::Con(x, xs), Type::Con(y, ys)) if x == y => zip(xs, ys),
        (Type::App(x, xa), Type::App(y, ya)) => {
            match_type(x, y, vars, mapping);
            match_type(xa, ya, vars, mapping);
        }
        (Type::Container(Container::Tuple(xs)), Type::Container(Container::Tuple(ys))) => {
            zip(xs, ys)
        }
        (Type::Fun(xs, x), Type::Fun(ys, y)) => {
            zip(xs, ys);
            match_type(x, y, vars, mapping);
        }
        // (Two tuples are matched element by element above, as far as the
        // shorter goes.)
        (Type::Container(x), Type::Container(y)) if let Some(pairs) = x.zip_parts(y) => {
            for (x, y) in pairs {
                match_type(x, y, vars, mapping);
            }
        }
        _ => {}
    }
}

/// The type arguments (`TypeOf(t)`) of `ty`, a method's type at a call,
/// that name no type variable: the types the calling function writes,
/// gathered into `out`.
fn written_type_arguments(ty: &Type, out: &mut Vec<Type>) {
    match ty {
        Type::Generic(name, args) if name.is_builtin(crate::defs::TYPE_OF) => {
            out.extend(
                (args.first())
                    .filter(|arg| free_vars_in(arg).is_empty())
                    .cloned(),
            );
        }
        Type::Fun(params, ret) => {
            for part in params.iter().chain([&**ret]) {
                written_type_arguments(part, out);
            }
        }
        _ => {}
    }
}

/// The type the first type argument (`TypeOf(t)`) of the function type
/// `ty` gives: `t`.
fn type_of_first(ty: &Type) -> Option<Type> {
    match ty {
        Type::Generic(name, args) if name.is_builtin(crate::defs::TYPE_OF) => args.first().cloned(),
        Type::Fun(params, ret) => params.iter().chain([&**ret]).find_map(type_of_first),
        _ => None,
    }
}
