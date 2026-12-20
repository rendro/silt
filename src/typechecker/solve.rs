use super::arena::Step;
use super::inference::*;
use super::*;
pub(super) use crate::builtins::registry::decoding::impls_named;
use crate::builtins::registry::decoding::{grows_at, shown_short};

/// A predicate a use owes (`TypeChecker::want`), until it is solved:
/// checked against the impls once its subject is known, or against the
/// declared bounds of an annotation variable; or taken into the scheme
/// of the definition that is generalised over its subject.
#[derive(Debug, Clone)]
pub(crate) struct Wanted {
    pub(super) goal: Goal,
    pub(super) origin: Origin,
    /// Whether it is checked already.
    pub(super) solved: bool,
    /// Whether a scheme has it: its subject is a variable a definition
    /// is general in (`generalize`), so each use of that owes it.
    pub(super) in_scheme: bool,
    /// For a call of a trait method (`Pred::Via`): the types the call
    /// gives the method, each at the argument that gives it.
    pub(super) places: super::builtin_needs::Places,
    /// For the call of a trait method itself (`Tr.m(x, ..)`, `x.m(..)`):
    /// each parameter of the method's type, the argument that gives it.
    pub(super) arguments: super::builtin_needs::Arguments,
    /// Its node in the module's evidence (`evidence::Ledger`).
    pub(super) ev: super::evidence::EvRef,
}

/// Where a field read whose receiver's type is unknown is written: what
/// the help of its error writes when nothing decides the type.
#[derive(Debug, Clone, Default)]
pub(crate) struct ReadAt {
    /// The name the receiver is written by, when it is a name, with
    /// whether it is a parameter of the function or closure the read is
    /// in (an annotation can stand there).
    pub(super) name: Option<(Symbol, bool)>,
    /// For a call `x.m(..)`: the traits whose method `m` makes a value,
    /// which the call does not choose between (`Reading::Field`).
    pub(super) traits: Vec<TraitKey>,
    /// The function the read is in, with whether it is a named function
    /// (`fn`), which can take a type parameter, and not a closure.
    pub(super) function: Option<(Symbol, bool)>,
    /// The name of the plain `let` without an annotation that the
    /// receiver's type comes from (`let v = fail("x")`), which can take
    /// one (`let v: A`).
    pub(super) let_name: Option<Symbol>,
}

/// What waits for a type to be known.
#[derive(Debug, Clone)]
pub(crate) enum Goal {
    /// A predicate a use owes.
    Pred(Pred),
    /// `recv.name` (`args` none), or the call `recv.name(args)`, with
    /// the result `result`, where the receiver's type was unknown: the
    /// field is read when the receiver's type is known (`select_call`).
    /// Like an update, it never enters a scheme: a field of a record
    /// nothing decides needs an annotation.
    Select {
        recv: Type,
        name: Symbol,
        args: Option<Vec<Type>>,
        result: Type,
        /// Where the read is: what the error's help writes.
        at: ReadAt,
    },
    /// `base.{ field: value }` where the type of `base` was unknown at
    /// the update: the field is checked when it is known. It never
    /// enters a scheme: an update of a record nothing decides needs an
    /// annotation.
    Update {
        base: Type,
        field: Symbol,
        value: Type,
    },
    /// `operand?`, with the result `ok`, in a function that returns `ret`
    /// (none outside any), where the operand's type was unknown. Like an
    /// update, it never enters a scheme.
    Try {
        operand: Type,
        ok: Type,
        ret: Option<Type>,
    },
}

impl Goal {
    /// The type the goal waits for.
    pub(super) fn waits_on(&self) -> &Type {
        match self {
            Goal::Pred(pred) => pred.subject(),
            Goal::Select { recv, .. } => recv,
            Goal::Update { base, .. } => base,
            Goal::Try { operand, .. } => operand,
        }
    }
}

/// That the type shown `ty` does not implement the trait shown `tr`:
/// with the impls there are at other arguments, shown `impls`, if any.
pub(super) fn not_implemented(ty: &str, tr: &str, impls: &[String]) -> String {
    match impls {
        [] => format!("type '{ty}' does not implement trait '{tr}'"),
        _ => format!(
            "type `{ty}` does not implement trait `{tr}`: {}",
            impls_named(impls)
        ),
    }
}

/// `ty` with each part that is `part` taken to be an error type, which
/// has every trait.
fn replace_part(ty: &Type, part: &Type) -> Type {
    if ty == part {
        return Type::Error;
    }
    let each = |types: &[Type]| types.iter().map(|t| replace_part(t, part)).collect();
    let one = |t: &Type| Box::new(replace_part(t, part));
    match ty {
        Type::Fun(params, ret) => Type::Fun(each(params), one(ret)),
        Type::Container(c) => Type::Container(c.map_parts(|t| replace_part(t, part))),
        Type::Generic(name, args) => Type::Generic(*name, each(args)),
        _ => ty.clone(),
    }
}

/// How many types deep the structural judgement looks (see
/// `structure_gap`).
const STRUCTURE_DEPTH: usize = 100;

const TOO_DEEP: &str = "it is nested too deeply, or its definition recurs at ever larger types";

/// The judgement's reason for a type holding more types at their
/// arguments than it looks into (`decodable::INSTANCE_LIMIT`): its
/// message names the count (`gap_message`).
const TOO_MANY: &str = "it holds too many types at their arguments";

/// What one structural judgement has gathered so far.
#[derive(Default)]
pub(super) struct Walk {
    /// The nominal types looked at, each at its arguments (a type that
    /// comes up again is not looked at twice), those it is inside, and
    /// whether it is in a field whose instances are the same at every
    /// argument (`f: Option(T(W(Int)))`), which do not grow.
    state: super::arena::WalkState,
    /// The types the judgement met.
    arena: super::arena::Arena,
    /// Of each type of containers and primitive types alone that holds
    /// the trait, the largest depth it was met at.
    plain: HashMap<(super::arena::Id, TraitKey), usize>,
    /// The parts whose type is unknown, or an annotation variable.
    pub(super) open: Vec<Type>,
    /// The parts that have a written `Display` impl.
    pub(super) written: Vec<Type>,
}

/// The part of a type that lacks a structural trait.
pub(super) struct Gap {
    /// The way to the part from the type: `field 'f'`, `element`.
    path: Vec<String>,
    /// The part's type.
    full: String,
    /// Why, when it is not simply that the part's type has no such
    /// trait.
    why: Option<&'static str>,
}

impl Gap {
    /// Whether it is the type itself that lacks the trait, not a part
    /// of it.
    pub(super) fn is_whole(&self) -> bool {
        self.path.is_empty() && self.why.is_none()
    }
}

/// The `op` of the `Origin` of what a pin pattern (`^x`) owes: it
/// compares as `==` does.
pub(super) const PIN: &str = "^";

/// Where a predicate is owed, and what asked for it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Origin {
    /// The use: a call, a name used as a value.
    pub(super) span: Span,
    /// The name of what is used, for a message (`hello`, `list.sort`).
    pub(super) callee: Option<Symbol>,
    /// The operator that owes it, as a message names it (`'+'`), when
    /// the use is an operator's operand.
    pub(super) op: Option<&'static str>,
    /// The impl whose header asks it, and which of the header's bounds
    /// it is: a note names the bound.
    pub(super) header: Option<(ImplKey, usize)>,
}

impl TypeChecker {
    /// A use owes `pred`. A subject that is known is checked now; an
    /// annotation variable must have the bound declared. A subject still
    /// unknown waits (`solve_wanted`): by the time the definitions being
    /// checked are done it is known, or it is generalised and the
    /// predicate is the scheme's (`generalize`), or it belongs to an
    /// outer binding and waits on.
    pub(super) fn want(&mut self, pred: Pred, origin: Origin) -> Option<super::evidence::EvId> {
        // (Where a decode is owed: `refuse_undecided_decoder_types`.)
        let decodes = match &pred {
            Pred::Trait { tr, .. } | Pred::Via { tr, .. } => {
                Self::is_decode(*tr) || self.implies_decode(*tr)
            }
            Pred::Builtin {
                check: BuiltinCheck::Decodes { .. },
                ..
            } => true,
            Pred::Given { given, body, .. } => {
                self.tables.held_needs.contains_key(given)
                    || (self.builtin_needs_of(*given, *body).iter())
                        .any(|check| matches!(check, BuiltinCheck::Decodes { .. }))
            }
            _ => false,
        };
        if decodes {
            self.decode_places.insert(origin.span);
        }
        let pred = match pred {
            Pred::Given {
                subject,
                given,
                written,
                passer,
                body,
                ..
            } => {
                let passer = self.passer_at(passer, &origin);
                self.unplaced.push(self.given_waiting.len());
                self.given_waiting.push(super::builtin_needs::GivenUse {
                    given,
                    subject,
                    written,
                    passer,
                    through: Vec::new(),
                    body,
                    in_body: self.body_owner,
                    origin,
                    placed: false,
                    use_id: self.use_id,
                    taken: false,
                    owner: self.instantiating,
                    also: self.instantiating_also.clone(),
                });
                return None;
            }
            Pred::Builtin {
                check,
                subject,
                passer: Some(passer),
            } => Pred::Builtin {
                check,
                subject,
                passer: Some(self.passer_path_at(passer, &origin)),
            },
            Pred::Via {
                tr,
                method,
                receiver,
                method_ty,
                passer: Some(passer),
                at,
            } => Pred::Via {
                tr,
                method,
                receiver,
                method_ty,
                passer: Some(self.passer_at(passer, &origin)),
                at,
            },
            // (Named as the use writes it, `mail.load`: another module's
            // link keeps its module.)
            Pred::Trait {
                tr,
                args,
                subject,
                asker: Some(asker),
            } => Pred::Trait {
                tr,
                args,
                subject,
                asker: Some(crate::types::Asker {
                    passer: asker.passer.map(|passer| self.passer_at(passer, &origin)),
                    ..asker
                }),
            },
            other => other,
        };
        // A bound of another module's definition, or what its body asks
        // of a builtin, at this use: that module's, for its opaque types.
        self.owing = match &pred {
            Pred::Trait { .. } | Pred::Builtin { .. } => self.instantiating,
            _ => None,
        };
        self.owing_also = match &pred {
            Pred::Trait { .. } | Pred::Builtin { .. } => self.instantiating_also.clone(),
            _ => Vec::new(),
        };
        let decoder = match &pred {
            Pred::Builtin {
                check: BuiltinCheck::Decodes { .. },
                ..
            } => true,
            Pred::Trait { tr, .. } => Self::is_decode(*tr),
            _ => false,
        };
        let k = self.wanted.len();
        let ev = self.want_goal(Goal::Pred(pred), origin);
        if decoder && !self.wanted[k].solved {
            self.waiting_decoders.push(k);
        }
        if let Goal::Pred(Pred::Via { .. }) = self.wanted[k].goal {
            self.waiting_vias.push(k);
        }
        Some(ev)
    }

    /// The trait obligation `tr` of `subject` is decided, the errors
    /// since `reported` its own: a missing trait is kept for
    /// `drop_errors_of_refused_calls`.
    pub(super) fn note_trait_outcome(&mut self, tr: TraitKey, subject: &Type, reported: usize) {
        if Self::is_decode(tr) {
            return;
        }
        let subject = self.apply(subject);
        let reports: Vec<(Span, String, TraitKey, Type)> = (self.errors[reported..].iter())
            .map(|error| (error.span, error.message.clone(), tr, subject.clone()))
            .collect();
        self.trait_reports.extend(reports);
    }

    /// The builtin's check `check` of `subject` at `span` is done: a
    /// decoder that refused it is kept for `drop_errors_of_refused_calls`.
    pub(super) fn note_builtin_outcome(&mut self, check: BuiltinCheck, subject: &Type, span: Span) {
        if !matches!(check, BuiltinCheck::Decodes { .. }) {
            return;
        }
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(subject));
        if self.refused.contains(&self.refused_argument(span, &ty)) {
            self.refused_calls.push(span);
        }
    }

    /// One error for one call: a missing trait of what a call whose
    /// decoder refused its type returns (`println(json.parse(text, T))`,
    /// its `T` refused) is no error of its own. Dropped is a structural
    /// trait's error at a use that holds the call, of a type that holds
    /// what the call returns, where the type has the trait once that
    /// part is taken to have it: a part beside it that lacks the trait
    /// (`(json.parse(text, T), f)`) keeps the error.
    pub(super) fn drop_errors_of_refused_calls(&mut self) {
        if self.refused_calls.is_empty() {
            return;
        }
        let within = |inner: Span, outer: Span| {
            inner.file == outer.file && outer.start <= inner.start && inner.end <= outer.end
        };
        // The type each refusing call returns: the innermost call that
        // holds the refusal.
        let mut refused: Vec<(Span, Type)> = Vec::new();
        for &at in &self.refused_calls {
            let call = (self.call_results.iter())
                .filter(|(call, _)| within(at, *call))
                .min_by_key(|(call, _)| call.end - call.start);
            if let Some((call, result)) = call {
                let result = crate::types::canonical::canonicalize(
                    &self.tables.resolver,
                    &self.apply(result),
                );
                refused.push((*call, result));
            }
        }
        for (span, message, tr, subject) in std::mem::take(&mut self.trait_reports) {
            let subject =
                crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(&subject));
            let of_refused = refused.iter().any(|(call, result)| {
                if !within(*call, span) {
                    return false;
                }
                let taken = replace_part(&subject, result);
                if taken == subject {
                    return false;
                }
                let mut walk = Walk::default();
                self.structure_gap(tr, &taken, &mut walk, 0).is_none()
                    && walk.open.is_empty()
                    && walk.written.is_empty()
            });
            if of_refused
                && let Some(at) = (self.errors.iter())
                    .position(|error| error.span == span && error.message == message)
            {
                self.errors.remove(at);
            }
        }
    }

    /// `goal` waits for its type, or is decided now if the type is known.
    /// Its node in the module's evidence.
    pub(super) fn want_goal(&mut self, goal: Goal, origin: Origin) -> super::evidence::EvId {
        let ev = self.ev_new(super::evidence::EvNode::Pending);
        if let Some(module) = self.owing.take() {
            self.owed_for.insert(self.ev_here(ev), module);
        }
        let also = std::mem::take(&mut self.owing_also);
        if !also.is_empty() {
            self.owed_also.insert(self.ev_here(ev), also);
        }
        self.wanted.push(Wanted {
            goal,
            origin,
            solved: false,
            in_scheme: false,
            places: Vec::new(),
            arguments: Vec::new(),
            ev: self.ev_here(ev),
        });
        self.solve_wanted(self.wanted.len() - 1);
        ev
    }

    /// Check each predicate owed since `from` whose subject is known by
    /// now. What the impl that answers one asks of the subject's parts
    /// (`trait Greet for Box(a) where a: Greet`) is owed in turn, by the
    /// same use: checked here if the part is known, waiting like any
    /// predicate if it is not.
    /// The key of the trait arguments `args` of an impl, and of the type
    /// `instance` it is for where it is for some instantiations of its
    /// type only (`ImplArgs`): their canonical text, aliases expanded,
    /// each type variable numbered as it first appears.
    pub(super) fn impl_args_key(&self, args: &[Type], instance: Option<&Type>) -> ImplArgs {
        if args.is_empty() && instance.is_none() {
            return ImplArgs::none();
        }
        let mut vars: HashMap<TyVar, usize> = HashMap::new();
        let mut text = |ty: &Type| {
            let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
            key_text(&ty, &mut vars)
        };
        let parts: Vec<String> = args.iter().map(&mut text).collect();
        let mut key = parts.join(",");
        if let Some(instance) = instance {
            key = format!("{key} for {}", text(instance));
        }
        ImplArgs::of(&key)
    }

    /// Whether the impl whose self type is `ty` is for some
    /// instantiations of its type only (`trait Sum for Box(Int)`, or
    /// `for Pair(a)` of `type Pair(a) = (a, a)`): not each argument of
    /// the type a variable of its own. An impl for tuples of one size is
    /// one too.
    pub(super) fn is_instance(&self, ty: &Type) -> bool {
        if matches!(ty, Type::Con(..)) {
            return false;
        }
        // (`Tuple(a, b)`: the tuples of one size, of all there are.)
        if matches!(ty, Type::Container(Container::Tuple(_))) {
            return true;
        }
        let mut vars: Vec<TyVar> = Vec::new();
        !(self.type_args_of(ty).iter()).all(|arg| match self.apply(arg) {
            Type::Var(v) if !vars.contains(&v) => {
                vars.push(v);
                true
            }
            _ => false,
        })
    }

    /// Whether an impl of `tr` for the type `head` is for some
    /// instantiations of the type only (`impl_instance`): which impl a use
    /// reaches the subject's whole type says, as trait arguments do.
    pub(super) fn has_instances(&self, tr: TraitKey, head: TypeRef) -> bool {
        (self.tables.impl_args_of(tr, head).iter())
            .any(|at| self.impl_instance(&(tr, head, *at)).is_some())
    }

    /// The type the impl `key` is for, where it is for some
    /// instantiations of its type only (`is_instance`).
    pub(super) fn impl_instance(&self, key: &ImplKey) -> Option<Type> {
        let ty = self.tables.impl_self_types.get(key)?;
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
        self.is_instance(&ty).then_some(ty)
    }

    /// The instantiations of `head` the impls of `tr` are for, shown
    /// (`Box(Int)`), where each impl is for one of its own; none else
    /// (`not_implemented`).
    pub(super) fn impls_shown(&self, tr: TraitKey, head: TypeRef) -> Vec<String> {
        let mut shown: Vec<String> = Vec::new();
        for at in self.tables.impl_args_of(tr, head) {
            let key = (tr, head, *at);
            // (Each variable of the header by its name there, `Box(List(a))`.)
            let named = |ty: Type| self.show_type(&self.with_names(&ty, self.impl_names(&key)));
            match self.impl_instance(&key).map(named) {
                Some(one) if !shown.contains(&one) => shown.push(one),
                _ => return Vec::new(),
            }
        }
        shown
    }

    /// Whether the types `a` and `b` could be one: unified each with a
    /// substitution of its own (no variable of the session is bound),
    /// aliases expanded. The substitution, if they could.
    pub(super) fn could_unify(&self, a: &[Type], b: &[Type]) -> Option<HashMap<TyVar, Type>> {
        if a.len() != b.len() {
            return None;
        }
        let canon = |ty: &Type| {
            crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty))
        };
        let mut subst: HashMap<TyVar, Type> = HashMap::new();
        (a.iter().zip(b))
            .all(|(a, b)| probe_unify(&canon(a), &canon(b), &mut subst))
            .then_some(subst)
    }

    /// The impls of `tr` for the type `head` whose trait arguments could
    /// be the use's `args`, and whose type the use's `subject` could be
    /// (of an impl for some instantiations of its type: `Box(Int)`).
    pub(super) fn impls_fitting(
        &self,
        tr: TraitKey,
        head: TypeRef,
        subject: Option<&Type>,
        args: &[Type],
    ) -> Vec<ImplKey> {
        let impls = self.tables.impl_args_of(tr, head);
        let subject = subject.map(|subject| {
            crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(subject))
        });
        let for_subject = |key: &ImplKey| match (&subject, self.impl_instance(key)) {
            (Some(subject), Some(instance)) => probe_unify(subject, &instance, &mut HashMap::new()),
            _ => true,
        };
        if args.is_empty() {
            let Some(first) = subject.as_ref().and_then(first_part).and_then(outer_head) else {
                return (impls.iter())
                    .map(|key| (tr, head, *key))
                    .filter(for_subject)
                    .collect();
            };
            // (Of the impls for some instantiations of the type, only
            // those whose first part has the outer type of the subject's,
            // or is a variable, are unified with the subject.)
            let index = self.impl_index(tr, head);
            let mut at: Vec<usize> = (index.by_instance.get(&Some(first)).into_iter().flatten())
                .chain(index.by_instance.get(&None).into_iter().flatten())
                .chain(&index.for_every_instance)
                .copied()
                .collect();
            at.sort_unstable();
            return (at.into_iter())
                .map(|i| index.impls[i].0)
                .filter(for_subject)
                .collect();
        }
        let args: Vec<Type> = (args.iter())
            .map(|arg| {
                crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(arg))
            })
            .collect();
        let index = self.impl_index(tr, head);
        // (Only the impls whose first trait argument has the use's outer
        // type, or is a variable, are unified with the use's.)
        let heads: Vec<Option<OuterHead>> = args.iter().map(outer_head).collect();
        let mut at: Vec<usize> = match heads.first().copied().flatten() {
            Some(first) => (index.by_first.get(&Some(first)).into_iter().flatten())
                .chain(index.by_first.get(&None).into_iter().flatten())
                .copied()
                .collect(),
            None => (0..index.impls.len()).collect(),
        };
        at.sort_unstable();
        (at.into_iter())
            .map(|i| &index.impls[i])
            .filter(|(key, written)| {
                written.is_empty() || {
                    let apart = (written.iter().zip(&heads)).any(|(written, head)| {
                        head.is_some_and(|head| outer_head(written).is_some_and(|w| w != head))
                    });
                    let mut subst: HashMap<TyVar, Type> = HashMap::new();
                    !apart
                        && written.len() == args.len()
                        && (args.iter().zip(written.iter()))
                            .all(|(arg, written)| probe_unify(arg, written, &mut subst))
                        && self.subject_agrees(key, written, subject.as_ref(), &mut subst)
                }
            })
            .map(|(key, _)| *key)
            .filter(for_subject)
            .collect()
    }

    /// Whether the use's `subject` could be the self type of the impl
    /// `key` in the substitution `subst` its trait arguments `written`
    /// were matched in: an impl whose trait argument is built from a
    /// variable of its type (`trait Get(a) for Box(a)`) is no impl of
    /// `Get(String)` for `Box(Int)`. (An impl whose trait arguments name
    /// none of its type's variables says nothing more here.)
    fn subject_agrees(
        &self,
        key: &ImplKey,
        written: &[Type],
        subject: Option<&Type>,
        subst: &mut HashMap<TyVar, Type>,
    ) -> bool {
        let written_vars: Vec<TyVar> = written.iter().flat_map(free_vars_in).collect();
        if written_vars.is_empty() {
            return true;
        }
        let (Some(subject), Some(self_ty)) = (subject, self.tables.impl_self_types.get(key)) else {
            return true;
        };
        let self_ty =
            crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(self_ty));
        let shared = free_vars_in(&self_ty);
        if !written_vars.iter().any(|v| shared.contains(v)) {
            return true;
        }
        let (subject_args, self_args) = (self.type_args_of(subject), self.type_args_of(&self_ty));
        subject_args.len() != self_args.len()
            || (subject_args.iter().zip(&self_args)).all(|(s, i)| probe_unify(s, i, subst))
    }

    /// The impls of `tr` for the type `head`, as `impls_fitting` reads
    /// them (`ImplIndex`), kept for the module's other uses while no impl
    /// of them is added or forgotten (their stamp): not while an impl's
    /// trait arguments are not known yet.
    fn impl_index(&self, tr: TraitKey, head: TypeRef) -> std::rc::Rc<ImplIndex> {
        let impls = self.tables.impl_args_of(tr, head);
        let stamp = self.tables.impl_stamp(tr, head);
        if let Some(found) = self.impl_index.borrow().get(&(tr, head))
            && found.stamp == stamp
        {
            return found.clone();
        }
        let mut index = ImplIndex {
            stamp,
            ..ImplIndex::default()
        };
        let mut known = true;
        for (i, args) in impls.iter().enumerate() {
            let key = (tr, head, *args);
            let canon: std::rc::Rc<[Type]> = match self.tables.impl_trait_args.get(&key) {
                Some(written) => (written.iter())
                    .map(|arg| {
                        crate::types::canonical::canonicalize(
                            &self.tables.resolver,
                            &self.apply(arg),
                        )
                    })
                    .collect(),
                // (A trait without parameters has no trait arguments to
                // know.)
                None => {
                    known &= (self.tables.traits.get(&tr)).is_some_and(|t| t.params.is_empty());
                    std::rc::Rc::from([])
                }
            };
            let first = canon.first().and_then(outer_head);
            index.by_first.entry(first).or_default().push(i);
            match self.impl_instance(&key) {
                Some(instance) => (index.by_instance)
                    .entry(first_part(&instance).and_then(outer_head))
                    .or_default()
                    .push(i),
                None => index.for_every_instance.push(i),
            }
            index.impls.push((key, canon));
        }
        let index = std::rc::Rc::new(index);
        if known {
            self.impl_index
                .borrow_mut()
                .insert((tr, head), index.clone());
        }
        index
    }

    /// The impl of `tr` for the type `head` a use at the trait arguments
    /// `args`, of the subject `subject`, reaches: the one impl whose trait
    /// arguments, and type, could be the use's. None where none could, or
    /// several still could.
    pub(super) fn impl_reached(
        &self,
        tr: TraitKey,
        head: TypeRef,
        subject: Option<&Type>,
        args: &[Type],
    ) -> Option<ImplKey> {
        match self.impls_fitting(tr, head, subject, args).as_slice() {
            [key] => Some(*key),
            _ => None,
        }
    }

    /// The impl of `tr` for `head` that gives the type `ours` (with
    /// the trait arguments `ours_args`) the trait at `args`: the one a
    /// use reaches (`impl_reached`); of several that could be it, the
    /// one that is it at every type `ours` stands for (`Get(a) for
    /// Box(a)` for `Get(a)` of `Box(a)`, beside `Get(String) for
    /// Box(Int)`); else the type's one impl.
    pub(super) fn impl_for_use(
        &self,
        (tr, head): (TraitKey, TypeRef),
        ours: Option<&Type>,
        ours_args: &[Type],
        args: &[Type],
    ) -> Option<ImplKey> {
        (self.impl_reached(tr, head, ours, args))
            .or_else(|| {
                let ours = ours?;
                (self.tables.impl_args_of(tr, head).iter())
                    .map(|at| (tr, head, *at))
                    .find(|key| {
                        let written = (self.tables.impl_trait_args.get(key))
                            .cloned()
                            .unwrap_or_default();
                        written.len() == args.len()
                            && self.super_args_hold(*key, ours, ours_args, args, &written)
                    })
            })
            .or_else(|| self.tables.one_impl(tr, head))
    }

    /// The variables of the impl `key` as a use at the type `ty` and the
    /// trait arguments `args` gives them: its type matched with `ty`,
    /// then each trait argument it writes with the asked one (a variable
    /// only its trait arguments have, `r` of `Conv(r) for Box(a)`, is
    /// what the use asks).
    pub(super) fn impl_vars_at(
        &self,
        key: ImplKey,
        ty: &Type,
        args: &[Type],
    ) -> HashMap<TyVar, Type> {
        let mut mapping = HashMap::new();
        if let Some(impl_ty) = self.tables.impl_self_types.get(&key) {
            super::builtin_needs::match_type(impl_ty, ty, &free_vars_in(impl_ty), &mut mapping);
        }
        for (written, asked) in
            (self.tables.impl_trait_args.get(&key).into_iter().flatten()).zip(args)
        {
            super::builtin_needs::match_type(written, asked, &free_vars_in(written), &mut mapping);
        }
        mapping
    }

    /// Whether a trait argument of a use is a type variable nothing has
    /// decided yet.
    pub(super) fn trait_args_open(&self, args: &[Type]) -> bool {
        (args.iter()).any(|arg| matches!(self.apply(arg), Type::Var(_)))
    }

    /// Whether `subject: tr(args)` waits for its trait arguments: the
    /// impls of the trait for the subject's type that could be the use's
    /// are several, or one that would decide a part the use leaves open
    /// (`From(List(Int))` for a use at `From(List(_))`), or one while an
    /// argument is still a type variable nothing decided; so which impl
    /// the use reaches is not known yet. (Its trait arguments choose the
    /// impl, never its being the only one: a second impl never changes
    /// what a use that compiled means.)
    pub(super) fn waits_for_trait_args(&self, tr: TraitKey, subject: &Type, args: &[Type]) -> bool {
        if (args.iter()).any(|arg| matches!(self.apply(arg), Type::Error)) {
            return false;
        }
        let subject =
            crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(subject));
        let Some(head) = self.type_name_for_impl(&subject) else {
            return false;
        };
        let impls = self.tables.impl_args_of(tr, head);
        if impls.is_empty() {
            return false;
        }
        // (Of impls for some instantiations of the subject's type, the
        // subject's parts choose as trait arguments do: `Box(_)` waits
        // where there are impls for `Box(Int)` and `Box(String)`.)
        // (Not where parameters holding a type give the parts where the
        // code runs, to a decoder: each use's, `owe_held_decode`.)
        let by_subject = !free_vars_in(&subject).is_empty()
            && self.has_instances(tr, head)
            && !(Self::is_decode(tr) && self.held_instance_in(&subject));
        // (Trait arguments with no variable left fit one impl at most,
        // and leave it nothing to decide.)
        let open = self.trait_args_open(args);
        if !by_subject
            && (args.is_empty()
                || !open && (args.iter()).all(|arg| free_vars_in(&self.apply(arg)).is_empty()))
        {
            return false;
        }
        if open {
            return true;
        }
        match self
            .impls_fitting(tr, head, Some(&subject), args)
            .as_slice()
        {
            [] => false,
            [key] => {
                let written = (self.tables.impl_trait_args.get(key)).map_or(&[][..], Vec::as_slice);
                match self.impl_instance(key).filter(|_| by_subject) {
                    Some(instance) => {
                        let written: Vec<Type> =
                            written.iter().chain([&instance]).cloned().collect();
                        let asked: Vec<Type> = args.iter().chain([&subject]).cloned().collect();
                        !self.fixes_nothing(&written, &asked)
                    }
                    None => !self.fixes_nothing(written, args),
                }
            }
            _ => true,
        }
    }

    /// Whether the impl's trait arguments `written` are the use's `args`
    /// with nothing the use leaves open decided by them: a type variable
    /// of the use meets only one of the impl's, which stands for it.
    fn fixes_nothing(&self, written: &[Type], args: &[Type]) -> bool {
        let canon = |ty: &Type| {
            crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty))
        };
        let mut mapping: HashMap<TyVar, Type> = HashMap::new();
        written.len() == args.len()
            && (written.iter().zip(args))
                .all(|(written, arg)| match_one_way(&canon(written), &canon(arg), &mut mapping))
    }

    /// Whether `subject`, owed `tr` at `span`, is a generic type a
    /// decoder is given written alone (`json.parse(s, Box)`, `let t =
    /// Box`), whatever decides its arguments later: decoded as written.
    pub(super) fn written_alone(&self, tr: TraitKey, subject: &Type, span: Span) -> bool {
        Self::is_decode(tr)
            && (self.holds_open_vars(subject) || self.open_type_arguments.contains(&span))
    }

    pub(super) fn solve_wanted(&mut self, from: usize) {
        let mut i = from;
        while i < self.wanted.len() {
            // (What still waits is passed over as it is: a trait method's
            // call waits for its scope's end, a use for its trait
            // arguments.)
            let waits = match &self.wanted[i].goal {
                _ if self.wanted[i].solved => true,
                Goal::Pred(Pred::Via { .. }) => true,
                Goal::Pred(Pred::Trait {
                    tr, args, subject, ..
                }) => {
                    // (A generic type written alone, `json.parse(s, Box)`,
                    // is decoded as written, whatever decides its
                    // arguments later: refused, not waited for.)
                    let span = self.wanted[i].origin.span;
                    let open = self.written_alone(*tr, subject, span);
                    if open {
                        self.open_type_arguments.insert(span);
                    }
                    // (A type constructor variable applied waits for the
                    // variable, as a variable does.)
                    let subject = self.apply(subject);
                    matches!(&subject, Type::Var(_))
                        || matches!(&subject, Type::App(head, _)
                            if matches!(self.apply(head), Type::Var(_)))
                        || (!open && self.waits_for_trait_args(*tr, &subject, args))
                }
                _ => false,
            };
            if !waits {
                let origin = self.wanted[i].origin;
                match self.wanted[i].goal.clone() {
                    Goal::Pred(Pred::Trait {
                        tr,
                        args,
                        subject,
                        asker,
                    }) => {
                        // (Decided: it waited for its subject and trait
                        // arguments above.)
                        let subject = self.apply(&subject);
                        self.wanted[i].solved = true;
                        // One error for one type at one place: a use that
                        // owes two traits its type has neither of
                        // (`test.assert_eq(f, f)`) says the first. (Said
                        // first by a goal before this one, not by one asked
                        // inside it through an impl's header: `[r]` of `Rec
                        // { f: Slot(List(Rec)), g: Slot(Bad) }` asks
                        // `List(Rec)` again, and its error is this one's.)
                        let reported = self.errors.len();
                        let before = (origin.span, Refused::Trait(self.show_type(&subject)));
                        let said = self.refused.contains(&before);
                        let ev = Some(self.wanted[i].ev);
                        self.verify_trait_obligation(tr, &args, &subject, origin, asker, ev);
                        if self.errors.len() > reported {
                            let key = (origin.span, Refused::Trait(self.show_type(&subject)));
                            if said || (!self.refused.insert(key.clone()) && key != before) {
                                self.errors.truncate(reported);
                            }
                        }
                        self.note_trait_outcome(tr, &subject, reported);
                    }
                    Goal::Select {
                        recv,
                        name,
                        args,
                        result,
                        at,
                    } => {
                        if !matches!(self.apply(&recv), Type::Var(_)) {
                            self.wanted[i].solved = true;
                            self.select_call(&recv, name, args, result, &at, origin.span);
                        }
                    }
                    Goal::Try { operand, ok, ret } => {
                        let operand = self.apply(&operand);
                        if !matches!(operand, Type::Var(_)) {
                            self.wanted[i].solved = true;
                            self.try_operand(&operand, &ok, ret, origin.span);
                        }
                    }
                    Goal::Pred(Pred::Builtin {
                        check,
                        subject,
                        passer,
                    }) => {
                        let subject = self.apply(&subject);
                        if !matches!(subject, Type::Var(_)) {
                            self.wanted[i].solved = true;
                            let owners = self.owners_at(Some(self.wanted[i].ev));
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
                    }
                    // A trait method's call waits for its scope's end: a
                    // closure the call is in may be general in the types
                    // it gives (`generalize`); `settle_bounds` decides the
                    // rest.
                    Goal::Pred(Pred::Via { .. }) => {}
                    // (Never wanted: `given_waiting`.)
                    Goal::Pred(Pred::Given { .. }) => self.wanted[i].solved = true,
                    Goal::Update { base, field, value } => {
                        let base = self.apply(&base);
                        if !matches!(base, Type::Var(_)) {
                            self.wanted[i].solved = true;
                            self.update_field(&base, field, &value, origin.span);
                        }
                    }
                }
            }
            i += 1;
        }
    }

    /// Read the field of `recv.field`, or decide what `recv.field(args)`
    /// calls, now that the receiver's type is known: a field of the
    /// record, or the function it holds.
    fn select_call(
        &mut self,
        recv: &Type,
        field: Symbol,
        args: Option<Vec<Type>>,
        result: Type,
        at: &ReadAt,
        span: Span,
    ) {
        let result_ty = match args {
            Some(args) => Type::Fun(args, Box::new(result)),
            None => result,
        };
        let resolved =
            crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(recv));
        match &resolved {
            Type::Error | Type::Never => {}
            Type::Var(_) => unreachable!("a selection waits while its receiver is unknown"),
            // A type given where a value with fields is read: said in
            // those words, not as `type Rec`; a call read as a field
            // because traits have a method of the name says how to call
            // the method (`{ m -> m.pure(3) }` given `Option`).
            Type::Generic(name, args) if name.is_builtin(crate::defs::TYPE_OF) => {
                let shown = self.show_type(&self.apply(&args[0]));
                let message = format!(
                    "type mismatch: expected a value with a field `{field}`, got the type \
                     `{shown}`"
                );
                let help = self.type_parameter_help(at);
                self.error_help(Code::TypeMismatch, (message, help), span);
            }
            Type::Generic(type_name, _)
                if let Some(module) = self.opaque_outside(*type_name)
                    && (self.tables.records.get(type_name))
                        .is_some_and(|rec| rec.fields.iter().any(|(n, _)| *n == field)) =>
            {
                let message = format!(
                    "cannot read field '{field}' of a '{}' outside module '{module}': the type \
                     is opaque",
                    super::opaque::opaque_name(*type_name, module)
                );
                self.opaque_error(message, module, span);
            }
            Type::Generic(type_name, type_args) => {
                // User-declared records with or without type parameters
                // are represented as Type::Generic(name, args). Look up
                // the record definition and validate the field.
                let type_name = *type_name;
                if self.tables.records.contains_key(&type_name)
                    && let Some((_, ft)) = self
                        .instantiate_record_fields_with_args(type_name, type_args)
                        .into_iter()
                        .find(|(n, _)| *n == field)
                {
                    let field_ty = self.apply(&ft);
                    self.unify(&result_ty, &field_ty, span);
                    return;
                }
                let fields = (self.tables.records.get(&type_name))
                    .map(|rec| rec.fields.clone())
                    .unwrap_or_default();
                self.no_field(&resolved, field, None, &fields, span);
            }
            // Any other type has no fields.
            _ => self.no_field(&resolved, field, None, &[], span),
        }
    }

    /// Refuse `operand?` on a value of type `got`, neither the builtin
    /// Result nor Option. A type of the program with one of those names
    /// is told apart from the builtin one: the message would read as
    /// its own contradiction otherwise.
    pub(super) fn question_misfit(&mut self, got: &Type, span: Span) {
        let mut message = format!(
            "'?' operator requires Result or Option type, got '{}'",
            self.show_type(got)
        );
        // (In the words of an entry point that returns such a type.)
        let named = (got.type_ref())
            .map(|r| resolve(r.name))
            .filter(|name| name == "Result" || name == "Option");
        if let Some(name) = &named {
            message.push_str(&format!(
                ", a type of this program that is not the builtin {name}"
            ));
        }
        // (Renaming the type would not do: `?` takes the builtin ones.)
        let help = named.map(|_| {
            "`?` takes only the builtin Result and Option: return one of those, or take a value \
             of this type apart with `match`"
                .to_string()
        });
        self.error_help(Code::InvalidQuestion, (message, help), span);
    }

    /// Check `operand?` now that the operand's type is known: it is a
    /// Result or an Option, whose payload is `result_ty`, and the
    /// function it is in returns the same wrapper.
    pub(super) fn try_operand(
        &mut self,
        resolved: &Type,
        result_ty: &Type,
        expected_ret: Option<Type>,
        span: Span,
    ) {
        let (head, args) = match &resolved {
            Type::Error | Type::Never => return,
            Type::Generic(name, args) if name.is_builtin("Result") && args.len() == 2 => {
                ("Result", args.clone())
            }
            Type::Generic(name, args) if name.is_builtin("Option") && args.len() == 1 => {
                ("Option", args.clone())
            }
            other => {
                self.question_misfit(other, span);
                return;
            }
        };
        // The unwrapped Ok/Some payload is what flowed into the
        // surrounding expression (t1 = got, t2 = expected).
        self.unify(&args[0], result_ty, span);
        let Some(ret) = expected_ret else {
            self.error(
                Code::InvalidQuestion,
                "? operator can only be used inside a function that returns Result or Option"
                    .to_string(),
                span,
            );
            return;
        };
        let ret_resolved = self.apply(&ret);
        let expected_wrapper = if head == "Result" {
            let fresh_ok = self.fresh_var();
            Type::builtin("Result", vec![fresh_ok, args[1].clone()])
        } else {
            let fresh_inner = self.fresh_var();
            Type::option(fresh_inner)
        };
        match &ret_resolved {
            Type::Error | Type::Never => {}
            // Return type still open (or already the right wrapper):
            // constrain it, exactly like the inline concrete path.
            Type::Var(_) => {
                self.unify(&ret_resolved, &expected_wrapper, span);
                self.qmark_decided.insert(span, resolved.clone());
            }
            // A Result or an Option, of either wrapper: a `?` of the
            // other one is the mismatch the inline path reports.
            Type::Generic(n, _) if n.is_builtin("Result") || n.is_builtin("Option") => {
                let before = self.errors.len();
                self.unify(&ret_resolved, &expected_wrapper, span);
                // A `Result`'s `?` in a function that returns a `Result`
                // of another error: the one text, which says what `?`
                // returns and how to convert it.
                if head == "Result" && n.is_builtin("Result") && self.errors.len() > before {
                    self.errors.truncate(before);
                    let diagnostic = self.other_error_of_try(&args[1], &ret_resolved, span);
                    self.errors.push(diagnostic);
                    return;
                }
                // An Option's `?` in a function that returns a Result:
                // the None has no error to return.
                if head == "Option" && n.is_builtin("Result") {
                    let help = format!(
                        "turn the Option into a Result first: `|> {}(error)?`",
                        self.written_builtin("option.to_result")
                    );
                    for d in &mut self.errors[before..] {
                        d.help.push(help.clone());
                    }
                }
            }
            // Concrete non-matching return type: this is the unsound
            // lambda repro (`{ x -> x? + 1 }` whose return type
            // resolved to Int). Curated message, same class as the
            // inline no-context error.
            other => {
                self.errors.push(
                    Diagnostic::error(
                        Code::InvalidQuestion,
                        span,
                        "? operator can only be used inside a function that returns Result or Option",
                    )
                    .with_note(format!(
                        "the ?-ed expression is {}, but the enclosing function returns {}",
                        self.show_type(resolved),
                        self.show_type(other)
                    )),
                );
            }
        }
    }

    /// The error of a `?` of a `Result` whose error is `error` in a
    /// function that returns `ret`, a `Result` of another error: `?`
    /// converts nothing, so the help converts it, with the variant of
    /// the function's error enum that holds this error where there is
    /// one (`result.map_err(Io)`).
    fn other_error_of_try(&self, error: &Type, ret: &Type, span: Span) -> Diagnostic {
        let error = self.apply(error);
        let wanted = match ret {
            Type::Generic(_, args) if args.len() == 2 => self.apply(&args[1]),
            _ => Type::Error,
        };
        let message = format!(
            "`?` returns this `{}` from the function, which returns `{}`",
            self.show_type(&error),
            self.show_type(ret)
        );
        let holder = match &wanted {
            Type::Generic(name, _) => (self.tables.enums.get(name).into_iter())
                .flat_map(|info| info.variants.iter())
                .filter(|v| matches!(v.field_types.as_slice(), [field] if *field == error))
                // (As the program can write it: `errs.Io`, `e.Io` of an
                // alias, `Io` imported by name; none where no import puts
                // it in reach, and then the help converts by a closure.)
                .filter_map(|v| self.variant_in_reach(*name, v.name))
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        let map_err = self.written_builtin("result.map_err");
        let help = match holder.as_slice() {
            [variant] => {
                format!("`?` converts nothing: add `|> {map_err}({variant})` before the `?`")
            }
            // (A function generic in its error takes no other one.)
            _ if matches!(wanted, Type::Var(_) | Type::Rigid(_)) => format!(
                "`?` converts nothing: give the function this `{}` as its error type",
                self.show_type(&error)
            ),
            _ => format!(
                "`?` converts nothing: turn the `{}` into the function's `{}` before the `?`, \
                 `|> {map_err} {{ e -> ... }}`",
                self.show_type(&error),
                self.show_type(&wanted)
            ),
        };
        Diagnostic::error(Code::TypeMismatch, span, message).with_help(help)
    }

    /// Check `base.{ field: value }` now that the type of `base` is
    /// known.
    fn update_field(&mut self, base: &Type, field: Symbol, value: &Type, span: Span) {
        let declared: Vec<(Symbol, Type)> = match base {
            Type::Error | Type::Never => return,
            Type::Generic(name, args) if self.tables.records.contains_key(name) => {
                self.instantiate_record_fields_with_args(*name, args)
            }
            other => {
                let message = self.not_a_record_base(other);
                self.error(Code::TypeMismatch, message, span);
                return;
            }
        };
        match declared.iter().find(|(n, _)| *n == field) {
            Some((_, declared_ty)) => self.unify(value, declared_ty, span),
            None => {
                let base = format!("unknown field '{field}' in {}", self.show_type(base));
                self.error_help(
                    Code::UnknownField,
                    format_record_field_suggestion(base, field, &declared),
                    span,
                );
            }
        }
    }

    /// Decide each `e?` of the scope just left whose operand is still
    /// unknown and is the scope's to generalise, where the return type
    /// of the function it is in is known by now: `?` unwraps a Result
    /// with the function's error type, or an Option.
    pub(super) fn decide_tries(&mut self) {
        let mine: Vec<usize> = (self.closed_mark..self.wanted.len())
            .filter(|&i| {
                !self.wanted[i].solved
                    && matches!(self.wanted[i].goal, Goal::Try { .. })
                    && matches!(
                        self.apply(self.wanted[i].goal.waits_on()),
                        Type::Var(var) if self.tables.vars.is_generalizable(var)
                    )
            })
            .collect();
        self.reopen_level();
        for i in mine {
            let Goal::Try {
                operand,
                ret: Some(ret),
                ..
            } = self.wanted[i].goal.clone()
            else {
                continue;
            };
            let wrapper = match self.apply(&ret) {
                Type::Generic(name, args) if name.is_builtin("Result") && args.len() == 2 => {
                    Type::builtin("Result", vec![self.fresh_var(), args[1].clone()])
                }
                Type::Generic(name, args) if name.is_builtin("Option") && args.len() == 1 => {
                    Type::option(self.fresh_var())
                }
                _ => continue,
            };
            let _ = self.unify_types(&operand, &wrapper);
        }
        self.solve_wanted(self.closed_mark);
        self.close_level();
    }

    /// Report that `method`, called on `on` (`type 'Int'`, `a value
    /// whose type is not known`), is a method of each of `traits`: the
    /// one wording, the traits by their names in order, each as a
    /// program writes it (`json.Encode`, `Display`).
    pub(super) fn ambiguous_method(
        &mut self,
        method: Symbol,
        on: &str,
        traits: &[TraitKey],
        span: Span,
    ) {
        let mut shown: Vec<String> = traits.iter().map(|t| self.show_trait(*t)).collect();
        shown.sort();
        self.errors.push(
            Diagnostic::error(
                Code::AmbiguousMethod,
                span,
                format!(
                    "ambiguous method '{method}' on {on}: provided by traits {}",
                    shown.join(", ")
                ),
            )
            .with_help(
                "say which is meant: annotate the receiver's type, or bound it with a `where` clause",
            ),
        );
    }

    /// Report that `method`, called on `on` (a value of type `a`, the
    /// type `a` of a `type a` parameter), whose type is the annotation
    /// variable `r`, is a method of each of `traits`, which bound it:
    /// being bounded already, the call says which it means by being in a
    /// function bounded by only one of them. The help names the bounds
    /// that give the method as the program wrote them: a bound whose
    /// supertrait gives it (`where a: S` with `trait S: Ar`), not the
    /// supertrait, unless one bound gives it all.
    pub(super) fn ambiguous_bound_method(
        &mut self,
        method: Symbol,
        on: &str,
        r: RigidId,
        traits: &[TraitKey],
        span: Span,
    ) {
        let in_scope = self.bounds.get(&r.var).cloned().unwrap_or_default();
        let above = |t: TraitKey| self.supertraits_of(t);
        // The bounds no other one has as a supertrait at its arguments:
        // what the `where` clause says, the supertraits aside
        // (`where a: Sub(Int) + Conv(String)` with `trait Sub(b):
        // Conv(b)` says `Conv(String)`, and `Conv(Int)` comes of `Sub`).
        let said: Vec<&(TraitKey, Vec<Type>)> = (in_scope.iter())
            .filter(|bound| {
                !(in_scope.iter())
                    .any(|other| other != *bound && self.supers_at(other).contains(bound))
            })
            .collect();
        let giving: Vec<&(TraitKey, Vec<Type>)> = (said.iter().copied())
            .filter(|(t, _)| traits.iter().any(|g| g == t || above(*t).contains(g)))
            .collect();
        let named: Vec<&(TraitKey, Vec<Type>)> = match giving.len() {
            0 | 1 => (in_scope.iter())
                .filter(|(t, _)| traits.contains(t))
                .collect(),
            _ => giving,
        };
        let shown_args = |this: &Self, args: &[Type]| -> Vec<String> {
            (args.iter())
                .map(|a| this.show_type(&this.apply(&substitute_vars(a, &this.rigid_of))))
                .collect()
        };
        // Two bounds of one trait at different arguments
        // (`where a: Conv(Int) + Conv(String)`): the bounds give the
        // method, by their arguments.
        let mut of_one_trait = traits.to_vec();
        super::inference::distinct(&mut of_one_trait);
        match of_one_trait.len() < traits.len() {
            true => {
                let mut given: Vec<String> = (in_scope.iter())
                    .filter(|(t, _)| traits.contains(t))
                    .map(|(t, args)| match shown_args(self, args) {
                        args if args.is_empty() => self.show_trait(*t),
                        args => format!("{}({})", self.show_trait(*t), args.join(", ")),
                    })
                    .collect();
                dedup_in_order(&mut given);
                self.errors.push(
                    Diagnostic::error(
                        Code::AmbiguousMethod,
                        span,
                        format!(
                            "ambiguous method '{method}' on {on}: provided by bounds {}",
                            given.join(", ")
                        ),
                    )
                    .with_help(
                        "say which is meant: annotate the receiver's type, or bound it with a `where` clause",
                    ),
                );
            }
            // (The traits in the order the bounds are written.)
            false => {
                let mut written: Vec<String> = (in_scope.iter())
                    .filter(|(t, _)| traits.contains(t))
                    .map(|(t, _)| self.show_trait(*t))
                    .collect();
                dedup_in_order(&mut written);
                self.errors.push(
                    Diagnostic::error(
                        Code::AmbiguousMethod,
                        span,
                        format!(
                            "ambiguous method '{method}' on {on}: provided by traits {}",
                            written.join(", ")
                        ),
                    )
                    .with_help(
                        "say which is meant: annotate the receiver's type, or bound it with a \
                         `where` clause",
                    ),
                );
            }
        }
        let mut bounds: Vec<String> = (named.into_iter())
            .map(|(t, args)| {
                let args = shown_args(self, args);
                match args.is_empty() {
                    true => format!("`{}`", self.written_trait(*t)),
                    false => format!("`{}({})`", self.written_trait(*t), args.join(", ")),
                }
            })
            .collect();
        dedup_in_order(&mut bounds);
        let (all, both) = match bounds.split_last() {
            Some((last, [one])) => (format!("{one} and {last}"), "both"),
            Some((last, rest)) if !rest.is_empty() => {
                (format!("{} and {last}", rest.join(", ")), "all")
            }
            _ => return,
        };
        if let Some(last) = self.errors.last_mut() {
            last.help = vec![format!(
                "the bounds {all} {both} give `{method}`: call it from a function bounded by \
                 only one of them"
            )];
        }
    }

    /// The supertraits the bound `bound` brings into scope, at the
    /// arguments it gives them, theirs too: what `declare_bound` adds
    /// with it.
    fn supers_at(&self, bound: &(TraitKey, Vec<Type>)) -> Vec<(TraitKey, Vec<Type>)> {
        let mut found: Vec<(TraitKey, Vec<Type>)> = Vec::new();
        let mut next = vec![bound.clone()];
        while let Some((t, args)) = next.pop() {
            let Some(info) = self.tables.traits.get(&t) else {
                continue;
            };
            for (i, super_name) in info.supertraits.iter().enumerate() {
                let super_args: Vec<Type> = info.supertrait_args_at(i, &args);
                let reached = (*super_name, super_args);
                if !found.contains(&reached) {
                    found.push(reached.clone());
                    next.push(reached);
                }
            }
        }
        found
    }

    /// The supertraits of the trait `t`, theirs too.
    pub(super) fn supertraits_of(&self, t: TraitKey) -> Vec<TraitKey> {
        let mut found: Vec<TraitKey> = Vec::new();
        let mut next = vec![t];
        while let Some(t) = next.pop() {
            for s in (self.tables.traits.get(&t)).map_or(&[][..], |info| &info.supertraits) {
                if !found.contains(s) {
                    found.push(*s);
                    next.push(*s);
                }
            }
        }
        found
    }

    /// The bound `tr(args)` as a message shows it: `Greet`, `Conv(Int)`.
    pub(super) fn show_bound(&self, tr: TraitKey, args: &[Type]) -> String {
        let name = self.show_trait(tr);
        if args.is_empty() {
            return name;
        }
        let args: Vec<String> = args
            .iter()
            .map(|t| self.show_type(&self.apply(t)))
            .collect();
        format!("{name}({})", args.join(", "))
    }

    /// Where the scheme being instantiated is used: the use that named
    /// itself (`named_use`: a call, a name), else the expression being
    /// checked.
    pub(super) fn use_origin(&self) -> Origin {
        self.named_use.unwrap_or(Origin {
            span: self.at,
            callee: None,
            op: None,
            header: None,
        })
    }

    // ── Type name for trait impl matching ────────────────────────────

    /// The type a resolved Type's impls are keyed by. Returns `None` if
    /// the type is unresolved (still a type variable) or has no head.
    ///
    /// Routes through `crate::types::canonical::canonicalize` so that an
    /// alias collapses to the type it stands for before name lookup.
    /// This is the single source of truth for the dispatch-name oracle
    /// on the typechecker side.
    pub(super) fn type_name_for_impl(&self, ty: &Type) -> Option<TypeRef> {
        // Function values resolve to `Fn`, and `Unit` is `Unit`, so
        // `where a: Trait` constraints route into the same impl table the
        // compiler keys impl methods by and `dispatch_type_for_value`
        // returns at runtime.
        head_of(&crate::types::canonical::canonicalize(
            &self.tables.resolver,
            ty,
        ))
    }

    /// Return the positional type arguments of a (concrete) type. Mirrors
    /// the inverse of `register_trait_impl`'s self_type construction:
    /// `Type::Generic(_, args)` yields `args`; the parameterized builtin
    /// containers (List, Set, Channel, Map) yield their element types in
    /// declaration order; tuples yield their elements and functions their
    /// params-then-return. Anything else (Int, String, Record without type
    /// params, etc.) has no positional args. Used by `verify_trait_obligation`
    /// to walk into an impl's where-clause obligations.
    pub(super) fn type_args_of(&self, ty: &Type) -> Vec<Type> {
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, ty);
        match &ty {
            // (Not an application's.)
            Type::App(..) => Vec::new(),
            // A named type's are its arguments; a container's are its
            // parts: the element, the key and the value, a tuple's
            // elements; a type constructor's those after the first,
            // which it fixes (`String` of `Result(_, String)`).
            // Tuple-/Fn-shaped alias impls (`type P2 = (Int, Int)`;
            // `type IntOp = Fn(Int) -> Int`) register under the synthetic
            // heads `"Tuple"`/`"Fn"` with the expanded structural self
            // type. Their positional args are the element types (params
            // plus return for `Fn`) so `verify_trait_obligation`'s
            // self-type-args comparison sees them. Falling through to
            // `Vec::new()`, obligated-vs-impl args would compare as
            // empty-vs-empty and ANY tuple/function would satisfy
            // a bound whose only impl targeted a concrete alias shape.
            // A subject of another length than such an impl's
            // self type is refused by the caller; the impl for every
            // tuple (`trait T for Tuple`) has a variable for its self
            // type and no positional args at all.
            ty => ty.parts().cloned().collect(),
        }
    }

    /// Report `refusal`, an opaque type's encoding or decoding at
    /// `span`, once.
    pub(super) fn refuse_opaque(&mut self, span: Span, refusal: Diagnostic) {
        if (self.refused).insert((span, Refused::Opaque(refusal.message.clone()))) {
            self.errors.push(refusal);
        }
    }

    /// Report that `ty`, a type constructor variable applied (`m(Int)`),
    /// is known to implement no trait: a bound is on the variable, never
    /// on what it is applied to. An annotation's variable is refused at
    /// the use, an inferred one when its definition is generalised.
    pub(super) fn applied_constructor_var(
        &mut self,
        trait_name: TraitKey,
        bound_trait_args: &[Type],
        ty: &Type,
        origin: Origin,
    ) {
        // (What asks it, as of a type variable.)
        let needs = match (origin.callee, origin.op) {
            (Some(pinned), Some(PIN)) => format!(", which the pin '^{pinned}' needs"),
            (Some(callee), _) => format!(", which '{callee}' needs"),
            (None, Some(op)) => format!(", which {op} needs"),
            (None, None) => String::new(),
        };
        let message = format!(
            "type `{}` is not known to implement trait '{}'{needs}",
            self.show_type(ty),
            self.show_bound(trait_name, bound_trait_args)
        );
        self.error(Code::MissingTraitImpl, message, origin.span);
    }

    /// Check that `ty`, whose head is known, implements `trait_name` at
    /// `bound_trait_args`, for the use `origin`: the one answer to "does
    /// this type implement this trait". Reports
    /// `type 'X' does not implement trait 'Y'` if not.
    ///
    /// A trait has at most one impl for a type's head, so the impl that
    /// answers is known from the head alone, and what it says decides
    /// what is still unknown of the subject and of the bound: the impl's
    /// self type and trait arguments, with new variables for the impl's
    /// own, are unified with the subject's and the bound's (`s(3, y)`
    /// for `where a: Conv(b)` and `trait Conv(String) for Int` makes `y`
    /// a `String`). What the impl's header asks of its variables is owed
    /// by the same use (`want`): a part of the subject still unknown
    /// waits, and is generalised with the definition or decided later.
    /// What an impl's header asks, an error of a type that lacks it says
    /// in a note.
    pub(super) fn verify_trait_obligation(
        &mut self,
        trait_name: TraitKey,
        bound_trait_args: &[Type],
        ty: &Type,
        origin: Origin,
        asker: Option<Asker>,
        ev: Option<super::evidence::EvRef>,
    ) {
        let before = self.errors.len();
        self.check_trait_obligation(trait_name, bound_trait_args, ty, origin, asker, ev);
        if let Some(header) = origin.header
            && self.errors.len() > before
            && let Some(note) = self.header_note(header)
        {
            // (A bound on variables only the impl's trait arguments write
            // is owed by the argument of the call through the trait that
            // gives that trait argument, not by the receiver.)
            let at = (self.tables.impl_preds.get(&header.0))
                .and_then(|preds| preds.get(header.1))
                .and_then(|pred| self.trait_argument_of(header.0, pred))
                .and_then(|j| self.trait_arg_spans.get(&(origin.span, j)).copied());
            for error in &mut self.errors[before..] {
                // (Said once: a type that grows meets the one bound at
                // every step of its header.)
                if error.code == Code::MissingTraitImpl && !error.notes.contains(&note) {
                    error.notes.push(note.clone());
                }
                // (So is the bound a generic caller does not declare:
                // `n` of `Conv.conv(w, [v])` with `v: n`.)
                if matches!(error.code, Code::MissingTraitImpl | Code::MissingConstraint)
                    && let Some(at) = at
                    && error.span == origin.span
                {
                    error.span = at;
                }
            }
        }
    }

    /// Of a bound `pred` of the header of the impl `key` on variables
    /// that only the impl's trait arguments write (`a: Number` of
    /// `trait Conv(List(a)) for W`), the place of the trait argument
    /// that writes them.
    fn trait_argument_of(&self, key: ImplKey, pred: &Pred) -> Option<usize> {
        let Pred::Trait { subject, .. } = pred else {
            return None;
        };
        let vars = free_vars_in(subject);
        let of_self = free_vars_in(self.tables.impl_self_types.get(&key)?);
        if vars.is_empty() || vars.iter().any(|v| of_self.contains(v)) {
            return None;
        }
        (self.tables.impl_trait_args.get(&key)?.iter())
            .position(|arg| vars.iter().all(|v| free_vars_in(arg).contains(v)))
    }

    /// The names the header of the impl `key` gives its type variables;
    /// of an impl of an earlier module or REPL entry, the session's.
    pub(super) fn impl_names(&self, key: &ImplKey) -> &[(TyVar, Symbol)] {
        (self.impl_var_names.get(key))
            .or_else(|| self.tables.impl_var_names.get(key))
            .map_or(&[], Vec::as_slice)
    }

    /// The note of the bound `index` of the header of the impl `key`:
    /// `the impl of 'Functor' for 'Tagged(_, t)' asks `t: Display``.
    pub(super) fn header_note(&self, (key, index): (ImplKey, usize)) -> Option<String> {
        let Pred::Trait {
            tr, args, subject, ..
        } = self.tables.impl_preds.get(&key)?.get(index)?
        else {
            return None;
        };
        let self_ty = self.tables.impl_self_types.get(&key)?;
        let rigid: Vec<RigidId> = (self.impl_names(&key).iter())
            .map(|&(var, name)| RigidId { var, name })
            .collect();
        let args: Vec<Type> = args.iter().map(|arg| rigidify(arg, &rigid)).collect();
        // (The trait with the impl's trait arguments: `Conv(List(a))`.)
        let trait_args: Vec<Type> = (self.tables.impl_trait_args.get(&key).into_iter().flatten())
            .map(|arg| rigidify(arg, &rigid))
            .collect();
        Some(format!(
            "the impl of '{}' for '{}' asks `{}: {}`",
            self.show_bound(key.0, &trait_args),
            self.show_type(&rigidify(self_ty, &rigid)),
            self.show_type(&rigidify(subject, &rigid)),
            self.show_bound(*tr, &args)
        ))
    }

    fn check_trait_obligation(
        &mut self,
        trait_name: TraitKey,
        bound_trait_args: &[Type],
        ty: &Type,
        origin: Origin,
        asker: Option<Asker>,
        ev: Option<super::evidence::EvRef>,
    ) {
        let span = origin.span;
        let resolved = self.apply(ty);
        if matches!(resolved, Type::Error | Type::Never) {
            return;
        }
        // (What a decoder, or a bound that passes it on, is given, at the
        // place that gives it.)
        if Self::is_decode(trait_name) && asker.is_some() {
            (self.decoded_at.entry(span)).or_insert_with(|| resolved.clone());
            // (And the module of the definition that decodes it, whose
            // parts are owed by the same place.)
            let owners = self.owners_at(ev);
            (self.decoded_owner.entry(span)).or_insert(owners);
        }
        // (What is encoded, at the place that gives it, by whose
        // definition.)
        let encodes = trait_name.is_builtin("Encode");
        if encodes {
            let owners = self.owners_at(ev);
            (self.encoded_owner.entry(span)).or_insert(owners);
            if let Some(asked) = self.encode_asked_of(ev) {
                (self.encoded_asked.entry(span)).or_insert(asked);
            }
        }
        // An annotation variable implements what its bounds say.
        if let Type::Rigid(r) = resolved {
            if encodes {
                let mut owner = self.owners_at(ev);
                if owner.is_empty() {
                    owner = self.encoded_owner.get(&span).cloned().unwrap_or_default();
                }
                let passing = (self.encode_passing)
                    .or_else(|| ev.and_then(|ev| self.encode_passed.get(&ev).copied()));
                // (What the route hands the type to, as the call writes
                // it: a bound of the module, another module's definition,
                // or the encoder.)
                let asked = match passing {
                    Some(var) => Some(Asked::Bound(var)),
                    None => (self.encode_asked_of(ev))
                        .or_else(|| self.encoded_asked.get(&span).copied())
                        .or_else(|| {
                            (owner.iter().all(|module| module.builtin_name().is_some()))
                                .then_some(origin.callee.map(Asked::Builtin))
                                .flatten()
                        }),
                };
                let asker = asked.map(|by| Asker {
                    by,
                    passer: origin.callee,
                });
                self.note_owner_route(r, true, (owner, passing), asker);
            }
            if Self::is_decode(trait_name) {
                // (A note names the function the body passes it to as the
                // call writes it: `helper.load`.)
                let asker = asker.map(|asker| Asker {
                    passer: asker.passer.map(|passer| self.passer_at(passer, &origin)),
                    ..asker
                });
                self.note_bound_asker(r, asker);
                self.note_bound_within(r, asker, span);
                let mut owner = self.owners_at(ev);
                if owner.is_empty() {
                    owner = self.decoded_owner.get(&span).cloned().unwrap_or_default();
                }
                let passed = match asker.map(|asker| asker.by) {
                    Some(Asked::Bound(passed)) => Some(passed),
                    _ => None,
                };
                self.note_owner_route(r, false, (owner, passed), asker);
            }
            self.ev_set(
                ev,
                super::evidence::EvNode::Bound {
                    var: r.var,
                    tr: trait_name,
                    args: bound_trait_args.to_vec(),
                },
            );
            self.require_declared_bound(r, trait_name, bound_trait_args, origin);
            return;
        }
        // An annotation's type constructor variable applied (`m(Int)`):
        // a bound is on the variable, never on what it is applied to, so
        // the type is known to implement no trait.
        if let Type::App(head, _) = &resolved
            && matches!(self.apply(head), Type::Rigid(_))
        {
            self.applied_constructor_var(trait_name, bound_trait_args, &resolved, origin);
            return;
        }
        let Some(type_name) = self.type_name_for_impl(&resolved) else {
            // Still unknown: the caller lets it wait (`want`).
            return;
        };
        // A bound of a trait that has `json.Encode` among its supertraits
        // encodes what a bound of `json.Encode` does: an opaque type of
        // another module by its module's impl alone, unless a definition
        // of that module asks it.
        if self.implies_encode(trait_name)
            && let Some(refusal) =
                self.opaque_encode_refusal(&resolved, origin.span, &self.owners_at(ev))
        {
            self.refuse_opaque(origin.span, refusal);
            return;
        }
        // (And one that has `json.Decode` among them decodes it as a
        // bound of `json.Decode` does: whether the type is decoded is its
        // impl's to say, whether it may be here the use's.)
        if self.implies_decode(trait_name)
            && let Some(refusal) =
                self.opaque_decode_refusal(&resolved, origin.span, &self.owners_at(ev))
        {
            self.refuse_opaque(origin.span, refusal);
            return;
        }
        // A generic type whose arguments stay unknown (`Box`) is decoded
        // by neither its structure nor its written impl: the decoder's
        // refusal, once the module's bodies are checked. (So is one
        // written alone, `json.parse(s, Box)`, whose arguments a later
        // use decides: the decoder is given the type as written. And one
        // whose impl the run time's fit cannot find, `K(Map(Int, Bool),
        // Int)` of an impl for `K(Map(Int, a), b)`: the decoder's.)
        if Self::is_decode(trait_name)
            && self.tables.is_generic(type_name)
            && !self.by_structure(trait_name, type_name)
            && (!free_vars_in(&resolved).is_empty()
                || self.open_type_arguments.contains(&origin.span)
                || (super::inference::rigid_vars(&resolved).is_empty() && {
                    let arena = &mut super::arena::Arena::default();
                    let args: Vec<_> = (self.type_args_of(&resolved).iter())
                        .map(|arg| arena.intern(arg))
                        .collect();
                    let id = arena.generic(type_name, &args);
                    self.fitting_by_id(arena, id).1.is_none()
                }))
        {
            let owners = self.owners_at(ev);
            self.want_decode(&resolved, origin, asker, owners);
            // (Of impls for some instantiations, none for this one, known
            // in full and given to a decoder: the decoder's refusal, as of
            // such a part, is the one error, `Bx(String)` beside an impl
            // for `Bx(Int)`.)
            let decoder = (self.asking_decoder(asker)).and_then(|decoder| {
                crate::builtins::registry::registry()
                    .named(&resolve(decoder))?
                    .decoding
            });
            if self.open_type_arguments.contains(&origin.span)
                || (decoder.is_some()
                    && free_vars_in(&resolved).is_empty()
                    && super::inference::rigid_vars(&resolved).is_empty()
                    && (self.impls_fitting(trait_name, type_name, Some(&resolved), &[])).is_empty())
            {
                return;
            }
        }
        // (So is a generic type, at its arguments, by the impl of a trait
        // that has `json.Decode` among its supertraits: `Dec for Box(a)`
        // is a way to decode `Box(Int)`, which the decoder must build.)
        if self.implies_decode(trait_name)
            && self.generic_for_decode(type_name)
            && !self.type_args_of(&resolved).is_empty()
        {
            let owners = self.owners_at(ev);
            self.want_decode(&resolved, origin, asker, owners);
        }
        // Equal, Compare and Hash, and Display where no impl is written,
        // are what the type's structure says.
        if self.by_structure(trait_name, type_name) {
            // `json.Decode` is what the json decoder decodes: its own
            // judgement, which names the decoder.
            self.ev_set(ev, super::evidence::EvNode::Structural(trait_name));
            let owners = self.owners_at(ev);
            if Self::is_decode(trait_name) {
                // (A type in it with impls for some instantiations, at
                // arguments a parameter holding a type gives: each use's.)
                if self.held_instance_in(&resolved) {
                    self.owe_held_decode(&resolved, origin);
                }
                // (An Option directly around an annotation variable,
                // `Option(t)`: each use judges the whole at the type it
                // gives `t`, which is no Option there.)
                // (Named by the decoder the bound's way leads to where a
                // function's or a trait method's bound asks it, with the
                // functions on that way: `f0(s, Option(t))` is no
                // decoder, `f0` passes it to `json.parse`.)
                let registry = crate::builtins::registry::registry();
                let (decoder_origin, passer) = match origin.callee {
                    // (A function that hands it to itself says so, `rot`.)
                    Some(callee)
                        if registry.named(&resolve(callee)).is_none()
                            && self.current_fn != Some(callee) =>
                    {
                        let decoder = (self.asking_decoder(asker))
                            .filter(|decoder| registry.named(&resolve(*decoder)).is_some());
                        let passer = (asker.and_then(|asker| asker.passer))
                            .filter(|_| decoder.is_some())
                            .map(|head| {
                                let links = self.passed_through_refused(asker, None);
                                let head = self.passer_at(head, &origin);
                                super::builtin_checks::join_passer_path(head, &links)
                            });
                        let callee = decoder.or(origin.callee);
                        (Origin { callee, ..origin }, passer)
                    }
                    _ => (origin, None),
                };
                self.owe_option_around_variables(&resolved, decoder_origin, passer, &owners);
                // What a type variable in a decoded list, option, map or
                // tuple stands for is decoded too. (Not of a type written
                // alone, `Map`: refused as one.)
                let open = self.holds_open_vars(&resolved);
                for part in (self.read_variables(&resolved).into_iter()).filter(|_| !open) {
                    let pred = Pred::Trait {
                        tr: trait_name,
                        args: Vec::new(),
                        subject: part,
                        asker,
                    };
                    self.want(pred, origin);
                }
                // (A type of the body's annotation variables a written
                // impl decodes in it, `Box(a)` of a field: the impl's
                // `where` clause and what its method asks are asked of
                // it here, as of `Box(a)` given to the decoder itself.)
                if free_vars_in(&resolved).is_empty()
                    && !super::inference::rigid_vars(&resolved).is_empty()
                    && !self.settling
                    && self.decode_impls_ask()
                {
                    self.met_by_impls.borrow_mut().clear();
                    // (The decoder's key in the registry: not a text)
                    let named = resolve(origin.callee.unwrap_or_else(|| intern("json.decode")));
                    let at = (owners.as_slice(), origin.span, false);
                    let _ = self.json_decode_refusal(&named, None, &resolved, at);
                    let met = self.met_by_impls.take();
                    self.owe_decode_bodies(met, origin, None);
                }
                self.want_decode(&resolved, origin, asker, owners);
                return;
            }
            // An opaque type of another module is encoded by its module's
            // impl alone, unless a definition of that module asks it.
            if trait_name.is_builtin("Encode")
                && let Some(refusal) = self.opaque_encode_refusal(&resolved, origin.span, &owners)
            {
                // (Handed to a bound of a definition of the module: its
                // owner, known once the module's bodies are, decides.)
                let passing = (self.encode_passing)
                    .or_else(|| ev.and_then(|ev| self.encode_passed.get(&ev).copied()));
                match passing {
                    Some(var) if owners.is_empty() => {
                        let at = (resolved.clone(), origin.span, var, origin.callee);
                        self.encode_deferred.push(at);
                    }
                    // (Through another module's definition: the way its
                    // bound takes, in a note.)
                    _ => {
                        let note = (self.encode_asked_of(ev).zip(origin.callee))
                            .and_then(|(asked, passer)| self.encode_note(passer, asked, &resolved));
                        let refusal = match note {
                            Some(note) => refusal.with_note(note),
                            None => refusal,
                        };
                        self.refuse_opaque(origin.span, refusal);
                    }
                }
                return;
            }
            let mut walk = Walk::default();
            match self.structure_gap(trait_name, &resolved, &mut walk, 0) {
                Some(gap) => {
                    // An operator's own operand, of a type the operator
                    // is not for: the operator's message.
                    if let Some(op) = origin.op
                        && gap.is_whole()
                    {
                        let shown = self.show_type(&resolved);
                        let message = match (op, origin.callee) {
                            // (A pin compares as `==` does.)
                            (PIN, Some(pinned)) => format!(
                                "the pin '^{pinned}' requires a comparable type, got '{shown}'"
                            ),
                            _ => operator_message(&resolve(trait_name.name), op, &resolved, &shown),
                        };
                        self.error(Code::UnsupportedOperation, message, span);
                        return;
                    }
                    let message = match gap.is_whole() {
                        true => self.type_value_message(trait_name, &[], &resolved),
                        false => None,
                    };
                    let message =
                        message.unwrap_or_else(|| self.gap_message(trait_name, &resolved, &gap));
                    self.error(Code::MissingTraitImpl, message, span);
                }
                None => {
                    // A part still unknown, or an annotation variable,
                    // owes the trait in turn; a part with a written
                    // `Display` impl is that impl's to answer.
                    for part in walk.open {
                        self.want(
                            Pred::Trait {
                                tr: trait_name,
                                args: Vec::new(),
                                subject: part,
                                asker: None,
                            },
                            origin,
                        );
                    }
                    for part in walk.written {
                        self.verify_impl(trait_name, &[], &part, origin, (None, None));
                    }
                }
            }
            return;
        }
        // A type with impls for some instantiations, at arguments a
        // parameter holding a type gives where the code runs (`Box(t)`):
        // the decoder finds the impl of the type it is given, as of a
        // part of a list (`List(Box(t))`), and each use judges the type
        // it gives.
        if Self::is_decode(trait_name)
            && self.has_instances(trait_name, type_name)
            && self.held_instance_in(&resolved)
        {
            self.ev_set(ev, super::evidence::EvNode::Structural(trait_name));
            self.owe_held_decode(&resolved, origin);
            return;
        }
        self.verify_impl(trait_name, bound_trait_args, &resolved, origin, (asker, ev));
    }

    /// Whether `trait_name` holds of a type with the head `head` by the
    /// type's structure: the sealed `Equal`, `Compare` and `Hash`
    /// always; `Display` and `json.Encode` unless an impl of it is
    /// written for the head.
    pub(super) fn by_structure(&self, trait_name: TraitKey, head: TypeRef) -> bool {
        let Some(name) =
            (crate::defs::STRUCTURAL_TRAITS.iter()).find(|name| trait_name.is_builtin(name))
        else {
            return false;
        };
        if crate::defs::SEALED_TRAITS.contains(name) {
            return true;
        }
        // An impl is written for the head: in this module (`written`,
        // known before its impls are entered), in another one or in an
        // earlier REPL cell, or by silt itself (a builtin error enum's
        // `Display`): its method is a row of the impls' methods. A
        // method `display` of another trait is no `Display` impl.
        let method = intern(&name.to_ascii_lowercase());
        // (Of impls for some instantiations, `json.Decode for Box(Int)`,
        // each has a row of its own.)
        !self.written.contains(&(trait_name, head))
            && (self.tables.impl_methods)
                .get(head, method, trait_name)
                .is_none()
            && (self.tables.impl_methods)
                .args_of(head, method, trait_name)
                .is_empty()
    }

    /// What a message says of `ty` that lacks the trait `tr` (at
    /// `args`) if it is the type of a type given as a value
    /// (`println(json.Value)`), which has no trait: the type as the
    /// program writes it, and what cannot be done with it. `None` for
    /// any other type.
    pub(super) fn type_value_message(
        &self,
        tr: TraitKey,
        args: &[Type],
        ty: &Type,
    ) -> Option<String> {
        let Type::Generic(head, given) = ty else {
            return None;
        };
        let [given] = given.as_slice() else {
            return None;
        };
        if !head.is_builtin(crate::defs::TYPE_OF) {
            return None;
        }
        // A type whose arguments the value leaves open (`List`) by its
        // name alone.
        let given = self.apply(given);
        let shown = match &given {
            _ if free_vars_in(&given).is_empty() => self.show_type(&given),
            _ if let Some(head) = given.container_head() => {
                head.container_name().unwrap_or_default().to_string()
            }
            Type::Generic(r, _) => self.show_type(&Type::Generic(*r, Vec::new())),
            other => self.show_type(other),
        };
        let what = match () {
            _ if tr.is_builtin("Display") => "cannot be shown".to_string(),
            _ if tr.is_builtin("Equal") => "cannot be compared with `==`".to_string(),
            _ if tr.is_builtin("Compare") => "cannot be ordered".to_string(),
            _ if tr.is_builtin("Hash") => "cannot be hashed".to_string(),
            _ if tr.is_builtin("Encode") => "cannot be encoded as json".to_string(),
            _ => format!("does not implement trait '{}'", self.show_bound(tr, args)),
        };
        Some(format!(
            "`{shown}` is a type, and a type given as a value {what}"
        ))
    }

    /// What a message says of a type that lacks the structural trait
    /// `tr`: the type, and the way down to the part that lacks it
    /// (`type 'Box(H)' does not implement trait 'Display': variant 'Box'
    /// payload #1 > field 'f' is of type 'Fn(Int) -> Int', which does
    /// not implement trait 'Display'`).
    pub(super) fn gap_message(&self, tr: TraitKey, ty: &Type, gap: &Gap) -> String {
        let tr = self.show_trait(tr);
        if gap.why == Some(TOO_DEEP) {
            return format!(
                "type '{}' cannot be shown to implement trait '{tr}': {TOO_DEEP}",
                shown_short(self, &self.apply(ty))
            );
        }
        if gap.why == Some(TOO_MANY) {
            return format!(
                "type '{}' cannot be shown to implement trait '{tr}': it holds more than {} types \
                 at their arguments, more than the structural traits look into",
                shown_short(self, &self.apply(ty)),
                super::shape::thousands(super::decodable::INSTANCE_LIMIT)
            );
        }
        match (gap.path.is_empty(), gap.why) {
            (true, None) => not_implemented(&gap.full, &tr, &[]),
            (true, Some(why)) => {
                format!("type '{}' does not implement trait '{tr}': {why}", gap.full)
            }
            (false, why) => format!(
                "type '{}' does not implement trait '{tr}': {} is of type '{}', {}",
                self.show_type(&self.apply(ty)),
                gap.path.join(" > "),
                gap.full,
                why.map_or_else(
                    || format!("which does not implement trait '{tr}'"),
                    str::to_string
                )
            ),
        }
    }

    /// Why `ty` does not have the structural trait `tr`, if it does not:
    /// a function has none of them, a channel only `Equal`; a container,
    /// a tuple, a record or an enum has one when each of its parts does
    /// (and its head has it at all: a map has no `Compare`). The parts
    /// whose type is still unknown, or an annotation variable, are added
    /// to `walk.open`: the trait holds if it holds of them. A type being
    /// looked at is taken to hold where it comes up again inside itself
    /// (`walk.seen`), so a recursive type holds if its other parts do. A
    /// type that recurs at ever larger arguments
    /// (`type N(a) { Z, S(N(List(a))) }`) cannot be decided this way:
    /// past `STRUCTURE_DEPTH` levels it is reported as not verified.
    pub(super) fn structure_gap(
        &self,
        tr: TraitKey,
        ty: &Type,
        walk: &mut Walk,
        depth: usize,
    ) -> Option<Gap> {
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
        let id = walk.arena.intern(&ty);
        self.structure_gap_at(tr, id, walk, depth)
    }

    /// [`Self::structure_gap`] of the type `id` of the walk's arena, as
    /// far as it is known and with its aliases the types they stand for.
    /// (A type of containers and primitive types alone that held the
    /// trait at a depth holds it at any smaller one: `walk.plain`.)
    fn structure_gap_at(
        &self,
        tr: TraitKey,
        id: super::arena::Id,
        walk: &mut Walk,
        depth: usize,
    ) -> Option<Gap> {
        use super::arena::Shape;
        let leaf = |this: &Self, walk: &Walk, why: Option<&'static str>| {
            Some(Gap {
                path: Vec::new(),
                full: this.show_type(&walk.arena.to_type(id)),
                why,
            })
        };
        if depth > STRUCTURE_DEPTH {
            return leaf(self, walk, Some(TOO_DEEP));
        }
        let plain = walk.arena.plain(id);
        if plain && walk.plain.get(&(id, tr)).is_some_and(|fine| depth <= *fine) {
            return None;
        }
        let stamped = |this: &Self, head: TypeRef| {
            let canon = canonical_head(&this.tables.resolver, head);
            this.tables.trait_impl_set.contains(&(tr, canon))
        };
        // The first part that lacks the trait, with the way to it.
        let first = |this: &Self, walk: &mut Walk, parts: Vec<(String, super::arena::Id)>| {
            parts.into_iter().find_map(|(what, part)| {
                this.structure_gap_at(tr, part, walk, depth + 1)
                    .map(|mut gap| {
                        if gap.why != Some(TOO_DEEP) && gap.why != Some(TOO_MANY) {
                            gap.path.insert(0, what);
                        }
                        gap
                    })
            })
        };
        let unit = || Box::new(Type::Unit);
        // (The type with its head alone, which names the head.)
        let (head_only, parts): (Type, Vec<(String, super::arena::Id)>) = match walk.arena.shape(id)
        {
            Shape::Quiet => return None,
            // (A constructor variable applied is some type, as a variable.)
            Shape::Open => {
                let ty = walk.arena.to_type(id);
                if !walk.open.contains(&ty) {
                    walk.open.push(ty);
                }
                return None;
            }
            Shape::Fun => return leaf(self, walk, None),
            Shape::Channel if tr.is_builtin("Equal") => return None,
            Shape::Channel => (Type::Container(Container::Channel(unit())), Vec::new()),
            Shape::Primitive(ty) => (ty, Vec::new()),
            Shape::List(t) => (
                Type::Container(Container::List(unit())),
                vec![("element".to_string(), t)],
            ),
            Shape::Set(t) => (
                Type::Container(Container::Set(unit())),
                vec![("element".to_string(), t)],
            ),
            // The writer writes a key as its text: of a map,
            // `json.Encode` asks its values only.
            Shape::Map(_, v) if tr.is_builtin("Encode") => (
                Type::Container(Container::Map(unit(), unit())),
                vec![("value".to_string(), v)],
            ),
            Shape::Map(k, v) => (
                Type::Container(Container::Map(unit(), unit())),
                vec![("key".to_string(), k), ("value".to_string(), v)],
            ),
            Shape::Tuple(ts) => (
                Type::Container(Container::Tuple(vec![Type::Unit; ts.len()])),
                (ts.iter().enumerate())
                    .map(|(i, t)| (format!("part #{}", i + 1), *t))
                    .collect(),
            ),
            Shape::Generic(name, args) => {
                return self.generic_gap(tr, (id, name, &args), walk, depth);
            }
        };
        let head = self
            .type_name_for_impl(&head_only)
            .expect("the type has a head");
        if !stamped(self, head) {
            return leaf(self, walk, None);
        }
        let gap = first(self, walk, parts);
        if plain && gap.is_none() {
            let fine = walk.plain.entry((id, tr)).or_insert(depth);
            *fine = (*fine).max(depth);
        }
        gap
    }

    /// [`Self::structure_gap_at`] of `id`, the named type `name` at its
    /// arguments `args`.
    fn generic_gap(
        &self,
        tr: TraitKey,
        (id, name, args): (super::arena::Id, TypeRef, &[super::arena::Id]),
        walk: &mut Walk,
        depth: usize,
    ) -> Option<Gap> {
        let leaf = |this: &Self, walk: &Walk, why: Option<&'static str>| {
            Some(Gap {
                path: Vec::new(),
                full: this.show_type(&walk.arena.to_type(id)),
                why,
            })
        };
        let stamped = |this: &Self, head: TypeRef| {
            let canon = canonical_head(&this.tables.resolver, head);
            this.tables.trait_impl_set.contains(&(tr, canon))
        };
        let head = canonical_head(&self.tables.resolver, name);
        // A written `Display` or `json.Encode` impl answers for
        // its type.
        if !self.by_structure(tr, head) {
            walk.written.push(walk.arena.to_type(id));
            return None;
        }
        // A type with no fields or variants to look at (a
        // handle, `Bytes`) has what the builtins say it has.
        let opaque =
            !self.tables.records.contains_key(&name) && !self.tables.enums.contains_key(&name);
        if opaque {
            return match stamped(self, head) {
                true => None,
                false => leaf(self, walk, None),
            };
        }
        // (Found by its id: a type may hold thousands. Past the types a
        // decoder looks into, as one nested too deeply.)
        let at = walk.arena.generic(head, args);
        match walk.state.note(at, super::decodable::INSTANCE_LIMIT) {
            Step::Seen => return None,
            Step::Many => return leaf(self, walk, Some(TOO_MANY)),
            _ => {}
        }
        // (Arguments that grew past a size no type the program
        // writes has, `T(Pair(a, a))` round after round: as one
        // past the depth.)
        if (walk.state).past_limits(self, &walk.arena, (head, args), (true, false)) {
            return leaf(self, walk, Some(TOO_DEEP));
        }
        let size = walk.arena.size_of(args);
        // The type's parts at its arguments (none given to its parameters
        // of a type given other than as many arguments as it has), each
        // with its label; which are constant: of a type of the program,
        // those whose declared type names none of its parameters, of a
        // builtin one, `Option(T(W(Int)))`'s, as the field is.
        let declared = self.declared_fields(&mut walk.arena, name);
        let args = match declared.params.len() == args.len() {
            true => args,
            false => &[][..],
        };
        let parts = self.fields_at(&mut walk.arena, &declared, args);
        let builtin = crate::defs::builtin_types()
            .get(head.id.0.0 as usize)
            .is_some();
        walk.state.way.push((head.id, size));
        let around = walk.state.constant;
        let mut payload: Option<(Symbol, usize)> = None;
        let gap = (declared.fields.iter().zip(parts)).find_map(|(&(field, _, constant), part)| {
            let what = match declared.in_variant {
                true => {
                    let n = match payload {
                        Some((variant, n)) if variant == field => n + 1,
                        _ => 1,
                    };
                    payload = Some((field, n));
                    format!("variant '{field}' payload #{n}")
                }
                false => format!("field '{field}'"),
            };
            walk.state.constant = if builtin { around } else { constant };
            self.structure_gap_at(tr, part, walk, depth + 1)
                .map(|mut gap| {
                    if gap.why != Some(TOO_DEEP) && gap.why != Some(TOO_MANY) {
                        gap.path.insert(0, what);
                    }
                    gap
                })
        });
        walk.state.constant = around;
        walk.state.way.pop();
        gap
    }

    /// Check that `ty` implements `trait_name` by an impl: the one the
    /// type's head has.
    /// The type `ty`, of the head `head`, that lacks an impl, as a
    /// message names it: a type by its head (`Box`), a type constructor
    /// as an impl's header writes it (`Result(_, String)`), and a type of
    /// which `tr` has impls for some instantiations whole (`Box(Bool)`).
    fn show_subject(&self, ty: &Type, head: TypeRef, tr: TraitKey) -> String {
        match ty {
            // (A fixed argument still unknown by the name an impl's
            // header would give it, `Result(_, e)`: the type's own
            // parameter's, else a letter.)
            Type::Con(con, rest) => {
                let declared: Vec<Symbol> = match con {
                    Head::Named(r) => (self.tables.enums.get(r))
                        .map(|e| e.params.iter().skip(1).copied().collect())
                        .unwrap_or_default(),
                    Head::Map => vec![intern("v")],
                    _ => Vec::new(),
                };
                let mut letters = ('b'..='z').map(|c| intern(&c.to_string()));
                let rest: Vec<Type> = (rest.iter().enumerate())
                    .map(|(i, arg)| match self.apply(arg) {
                        Type::Var(var) => {
                            let name = (declared.get(i).copied())
                                .or_else(|| letters.next())
                                .unwrap_or_else(|| intern("_"));
                            Type::Rigid(RigidId { var, name })
                        }
                        arg => arg,
                    })
                    .collect();
                self.show_type(&Type::Con(*con, rest))
            }
            // (Of impls for some instantiations of the type, the whole
            // type: `Box(Bool)`, where there are impls for `Box(Int)`.)
            _ if self.has_instances(tr, head) => self.show_type(&self.apply(ty)),
            _ => self.show_type(&Type::Generic(head, vec![])),
        }
    }

    /// The trait and the type of each impl of the module refused at its
    /// header (`refused_written`), as the module's names resolve: what a
    /// use of the trait for that type finds no impl for is no error of its
    /// own (`refused_covers`). Made once the module's types and traits are
    /// declared.
    pub(super) fn refuse_impls(&mut self) {
        let written = std::mem::take(&mut self.refused_written);
        for refused in &written {
            if let Some(tr) = self.named_trait(refused.trait_res, refused.trait_name) {
                self.refuse_header(tr, &refused.trait_args, &refused.target, None);
            }
        }
        self.refused_written = written;
    }

    /// The header of an impl of `tr` refused (by the parser or the
    /// checker), its trait arguments and type as the module's names
    /// resolve, kept by the trait and the type's head (`head` where the
    /// checker knows it): a use the impl would be for owes no error of
    /// its own (`refused_covers`). What does not resolve (`_`) is any
    /// type; of another number of trait arguments than the trait's
    /// parameters, the header's go as far as the parameters, the rest any
    /// type.
    pub(super) fn refuse_header(
        &mut self,
        tr: TraitKey,
        trait_args: &[TypeExpr],
        target: &TypeExpr,
        head: Option<TypeRef>,
    ) {
        let reported = self.errors.len();
        // (The header's variables are one in its trait arguments and its
        // type.)
        let mut vars = HashMap::new();
        let mut args: Vec<Type> = (trait_args.iter())
            .map(|arg| self.resolve_type_expr(arg, &mut vars))
            .collect();
        if let Some(info) = self.tables.traits.get(&tr) {
            let params = info.params.len();
            args.resize_with(params, || self.fresh_var());
        }
        let ty = self.resolve_type_expr(target, &mut vars);
        self.errors.truncate(reported);
        let Some(head) = head.or_else(|| self.type_name_for_impl(&ty)) else {
            return;
        };
        // (A use of a trait of type constructors asks it of the
        // constructor: the header says nothing of it but its head.)
        let ty = match self.is_constructor_trait(tr) {
            true => self.fresh_var(),
            false => ty,
        };
        self.refused_impls
            .entry((tr, head))
            .or_default()
            .push((args, ty));
    }

    /// Whether an impl of `tr` refused at its header would be for
    /// `resolved`, the type a use asks the trait of, at the trait
    /// arguments `args` the use asks: its type and its trait arguments are
    /// the use's where both say what they are, each variable of the
    /// header one type throughout. (A bound without arguments says
    /// nothing of them.)
    fn refused_covers(&self, tr: TraitKey, args: &[Type], resolved: &Type) -> bool {
        !self.refused_covering(tr, args, resolved).is_empty()
    }

    /// Report `message` of a use at `span` of `tr` at the trait
    /// arguments `args` for `resolved` that no impl gives: nothing where
    /// an impl refused at its header would be for it (`refused_covers`).
    fn refuse_use(
        &mut self,
        (tr, args): (TraitKey, &[Type]),
        resolved: &Type,
        span: Span,
        message: impl FnOnce(&Self) -> String,
    ) {
        if !self.refused_covers(tr, args, resolved) {
            let message = message(self);
            self.error(Code::MissingTraitImpl, message, span);
        }
    }

    /// The headers (trait arguments, type) of the refused impls of `tr`
    /// that `refused_covers` finds for the use.
    fn refused_covering(
        &self,
        tr: TraitKey,
        args: &[Type],
        resolved: &Type,
    ) -> Vec<(Vec<Type>, Type)> {
        let Some(head) = self.type_name_for_impl(resolved) else {
            return Vec::new();
        };
        (self.refused_impls.get(&(tr, head)).into_iter().flatten())
            .filter(|(written, ty)| {
                // (The type first: a use's trait arguments are often not
                // known yet where its type is.)
                let mut taken = HashMap::new();
                self.could_be(ty, resolved, &mut taken)
                    && (args.is_empty()
                        || (written.len() == args.len()
                            && (written.iter().zip(args))
                                .all(|(w, a)| self.could_be(w, a, &mut taken))))
            })
            .cloned()
            .collect()
    }

    /// Whether the type `written`, of a refused impl's header, could be
    /// `ty`: they are of one type where both say what it is. A variable
    /// of the header is the type it met first (`taken`) wherever it is
    /// written; a variable of `ty` is any type.
    fn could_be(&self, written: &Type, ty: &Type, taken: &mut HashMap<TyVar, Type>) -> bool {
        let canonical = |t: &Type| crate::types::canonical::canonicalize(&self.tables.resolver, t);
        let (written, ty) = (canonical(written), canonical(&self.apply(ty)));
        let var = match &written {
            Type::Var(v) => Some(*v),
            Type::Rigid(r) => Some(r.var),
            _ => None,
        };
        if let Some(var) = var {
            return match taken.get(&var).cloned() {
                // (What it took is a type of the use: its variables are
                // any type.)
                Some(took) => self.could_be(&took, &ty, &mut HashMap::new()),
                None => {
                    taken.insert(var, ty);
                    true
                }
            };
        }
        // (A variable written applied, `m(Int)`, refuses the header it
        // is in: it could be any type.)
        if matches!(written, Type::Error | Type::App(..))
            || matches!(ty, Type::Var(_) | Type::Error)
            || written == ty
        {
            return true;
        }
        match (head_of(&written), head_of(&ty)) {
            (Some(a), Some(b)) if a == b => {
                let (of_written, of_ty) = (self.type_args_of(&written), self.type_args_of(&ty));
                of_written.len() == of_ty.len()
                    && (of_written.iter().zip(&of_ty)).all(|(w, t)| self.could_be(w, t, taken))
            }
            _ => false,
        }
    }

    fn verify_impl(
        &mut self,
        trait_name: TraitKey,
        bound_trait_args: &[Type],
        resolved: &Type,
        origin: Origin,
        (asker, ev): (Option<Asker>, Option<super::evidence::EvRef>),
    ) {
        let span = origin.span;
        let resolved = resolved.clone();
        let Some(type_name) = self.type_name_for_impl(&resolved) else {
            return;
        };
        if !self
            .tables
            .trait_impl_set
            .contains(&(trait_name, type_name))
        {
            // The impl for every type was reported, and so was one
            // refused at its header.
            if self.blanket_traits.contains(&trait_name) {
                return;
            }
            // (Refused impls that would be the type's only ones, all at
            // the same trait arguments: what they say of the use's holds,
            // as an impl's would, so a use at others is an error where
            // they are decided.)
            let covering = self.refused_covering(trait_name, bound_trait_args, &resolved);
            if let Some((args, ty)) = covering.first()
                && covering.iter().all(|(other, _)| other == args)
            {
                let own: Vec<TyVar> = args.iter().chain([ty]).flat_map(free_vars_in).collect();
                let fresh: HashMap<TyVar, Type> =
                    own.into_iter().map(|v| (v, self.fresh_var())).collect();
                let _ = self.unify_types(&resolved, &substitute_vars(ty, &fresh));
                if args.len() == bound_trait_args.len() {
                    for (written, arg) in args.iter().zip(bound_trait_args) {
                        let _ = self.unify_types(arg, &substitute_vars(written, &fresh));
                    }
                }
            }
            if !covering.is_empty() {
                return;
            }
            // An operator's own operand: the operator's message.
            if let Some(op) = origin.op {
                self.error(
                    Code::UnsupportedOperation,
                    operator_message(
                        &resolve(trait_name.name),
                        op,
                        &resolved,
                        &self.show_type(&resolved),
                    ),
                    span,
                );
                return;
            }
            let message = match &resolved {
                // The `()` is no type the program wrote: it is what a
                // statement's call was given (`fix_statement_calls`).
                Type::Unit if self.in_fixed_statement(span) => format!(
                    "trait '{}' is asked of a type that nothing decides: the call is a \
                     statement, so the type is `()`, which does not implement the trait",
                    self.show_bound(trait_name, bound_trait_args)
                ),
                _ => (self.type_value_message(trait_name, bound_trait_args, &resolved))
                    .unwrap_or_else(|| {
                        not_implemented(
                            &self.show_subject(&resolved, type_name, trait_name),
                            &self.show_bound(trait_name, bound_trait_args),
                            &[],
                        )
                    }),
            };
            self.error(Code::MissingTraitImpl, message, span);
            return;
        }
        // Of an impl the module wrote twice, the duplicate's error is
        // the one: what the use gives the trait is nothing more to
        // decide (`Error`).
        if self.duplicated_impls.contains(&(trait_name, type_name)) {
            for arg in bound_trait_args {
                for v in free_vars_in(&self.apply(arg)) {
                    let _ = self.unify_types(&Type::Var(v), &Type::Error);
                }
            }
            return;
        }
        // The impl of the trait arguments: the one whose own could be the
        // use's. (A use waits where several could: `waits_for_trait_args`.)
        let fitting = self.impls_fitting(trait_name, type_name, Some(&resolved), bound_trait_args);
        // (A trait argument that is a type variable is some type: only an
        // impl for every argument at its place is for it.)
        let rigid = (bound_trait_args.iter()).any(|arg| matches!(self.apply(arg), Type::Rigid(_)));
        let key = match fitting.as_slice() {
            [key, ..] => Some(*key),
            // Of a trait argument that is a type variable, no impl.
            [] if rigid => None,
            // One impl, at other trait arguments: its own are reported
            // below, as the matched impl.
            [] => self.tables.one_impl(trait_name, type_name),
        };
        let used = (trait_name, bound_trait_args);
        if key.is_none() && !self.tables.impl_args_of(trait_name, type_name).is_empty() {
            self.refuse_use(used, &resolved, span, |checker| {
                let subject = checker.show_subject(&resolved, type_name, trait_name);
                not_implemented(
                    &subject,
                    &checker.show_bound(trait_name, bound_trait_args),
                    &checker.impls_shown(trait_name, type_name),
                )
            });
            return;
        }
        let impl_args = key.map_or_else(ImplArgs::none, |key| key.2);
        // The impl, with new variables for its own: its self type, its
        // trait arguments and what its header asks.
        let lookup = key.unwrap_or((trait_name, type_name, ImplArgs::none()));
        let impl_self = self.tables.impl_self_types.get(&lookup).cloned();
        let impl_trait_args = (self.tables.impl_trait_args.get(&lookup))
            .cloned()
            .unwrap_or_default();
        let header = (self.tables.impl_preds.get(&lookup))
            .cloned()
            .unwrap_or_default();
        let mut own: Vec<TyVar> = impl_self.iter().flat_map(free_vars_in).collect();
        own.extend(impl_trait_args.iter().flat_map(free_vars_in));
        for pred in &header {
            own.extend(
                pred.args()
                    .iter()
                    .chain([pred.subject()])
                    .flat_map(free_vars_in),
            );
        }
        let mut fresh: HashMap<TyVar, Type> = HashMap::new();
        for v in own {
            fresh.entry(v).or_insert_with(|| self.fresh_var());
        }
        // Head-key membership alone is not enough: an alias-expanded impl
        // can carry CONCRETE self-type args (`type Bytes2 = List(Int)`;
        // `trait Total for Bytes2` registers under head "List" with
        // self_type `List(Int)`). The subject's positional args are
        // compared with the impl self type's: a concrete mismatch is
        // reported; a repeated binder of a NON-LINEAR impl self type
        // (`type Pair(a) = (a, a)`) must see equal types
        // (`impl_self_args_consistent`). A length mismatch between two
        // tuples or two functions is a mismatch; otherwise the impl's
        // self type says nothing of the subject's parts (the impl for
        // every tuple or function, whose self type is a variable):
        // skipped. Impls without a stored self type (the stamps of the
        // structural traits) skip the check.
        let obligated_args = self.type_args_of(&resolved);
        // Whether the impl's variables are the subject's parts by now.
        let mut linked = false;
        if let Some(impl_self) = &impl_self {
            let impl_self = substitute_vars(impl_self, &fresh);
            let impl_args = self.type_args_of(&impl_self);
            let only_one = |checker: &Self| {
                let (obligated, only) = checker.show_apart(&resolved, &impl_self);
                let bound = checker.show_bound(trait_name, bound_trait_args);
                not_implemented(&obligated, &bound, &[only])
            };
            if obligated_args.len() == impl_args.len() {
                if !self.impl_self_args_consistent(&obligated_args, &impl_args) {
                    self.refuse_use(used, &resolved, span, only_one);
                    return;
                }
                // The only impl is this one: what it says of the
                // subject's parts holds. (A part the comparison above
                // left to later that cannot be the impl's is the same
                // error.)
                for (ob, im) in obligated_args.iter().zip(&impl_args) {
                    if self.unify_types(ob, im).is_err() {
                        self.refuse_use(used, &resolved, span, only_one);
                        return;
                    }
                }
                linked = true;
            } else if matches!(
                (&resolved, &impl_self),
                (
                    Type::Container(Container::Tuple(_)),
                    Type::Container(Container::Tuple(_))
                ) | (Type::Fun(..), Type::Fun(..))
            ) {
                // An impl for one tuple or function type (through an
                // alias: `type P2 = (Int, Int)`) is no impl for a tuple
                // of another length or a function of other parameters.
                // (The impl for every tuple has a variable for its self
                // type, and says nothing of the subject's parts.)
                self.refuse_use(used, &resolved, span, only_one);
                return;
            }
        }
        // The bound's trait arguments are the impl's
        // (`where a: TryInto(Int)` against `trait TryInto(Float) for
        // String` is a mismatch). A bare bound (supertrait chains) says
        // nothing of them.
        if !bound_trait_args.is_empty() && impl_trait_args.len() == bound_trait_args.len() {
            let impl_trait_args: Vec<Type> = impl_trait_args
                .iter()
                .map(|t| substitute_vars(t, &fresh))
                .collect();
            // (An impl that fits the use was found so.)
            let fitted = !fitting.is_empty();
            // (An argument built from a variable of the impl's type is
            // decided by the subject's parts: the message names them.)
            // (Shown only for an error: naming the subject reads the
            // type's impls.)
            let self_vars: Vec<TyVar> = impl_self.iter().flat_map(free_vars_in).collect();
            let whole = (impl_trait_args.iter().flat_map(free_vars_in)).any(|v| {
                self_vars
                    .iter()
                    .any(|w| fresh.get(w) == Some(&Type::Var(v)))
            });
            let matched = |checker: &Self| {
                let subject = match whole {
                    true => checker.show_type(&checker.apply(&resolved)),
                    false => checker.show_subject(&resolved, type_name, trait_name),
                };
                format!(
                    "type '{subject}' does not implement trait '{}': the matched impl is '{}'",
                    checker.show_bound(trait_name, bound_trait_args),
                    checker.show_bound(trait_name, &impl_trait_args),
                )
            };
            for (bound_arg, impl_arg) in bound_trait_args.iter().zip(&impl_trait_args) {
                let b = self.apply(bound_arg);
                let i = self.apply(impl_arg);
                if !fitted && !self.trait_arg_compatible(&b, &i) {
                    self.refuse_use(used, &resolved, span, matched);
                    return;
                }
            }
            // (The impl's variables are the subject's parts by now: an
            // argument built from one must be the use's.)
            for (bound_arg, impl_arg) in bound_trait_args.iter().zip(&impl_trait_args) {
                if self.unify_types(bound_arg, impl_arg).is_err() {
                    self.refuse_use(used, &resolved, span, matched);
                    return;
                }
            }
        }
        // What the impl's header asks of its variables, which are the
        // subject's parts now, is owed by the same use. (The impl for
        // every tuple or function says nothing of the parts.)
        // (Of a trait found by the value, an ask of the header going on at
        // this place at this type is not made again inside it, as the walks
        // of a type meet each type once: a type that holds itself through
        // the impl's variables, `Rec { f: Slot(List(Rec)) }` of `Slot(a)
        // where a: Display`, comes back to the same impl at the same type.
        // Nor at ever larger types, as the walks follow no type that grows:
        // `Rec(b) { f: Slot(Rec(List(b))) }`.)
        let at =
            crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(&resolved));
        let guarded = linked && !super::evidence::has_dictionary(trait_name);
        let asking: Vec<Type> = (self.headers_asking.iter())
            .filter(|(key, place, _)| guarded && *key == lookup && *place == span)
            .map(|(_, _, ty)| ty.clone())
            .collect();
        let size = |ty: &Type| crate::builtins::registry::decoding::size_of(&self.type_args_of(ty));
        let way: super::decodable::Way = asking.iter().map(|ty| (type_name.id, size(ty))).collect();
        let grows = grows_at(&way, type_name.id, size(&at));
        if grows {
            let gap = Gap {
                path: Vec::new(),
                full: String::new(),
                why: Some(TOO_DEEP),
            };
            let message = self.gap_message(trait_name, &asking[0], &gap);
            self.error(Code::MissingTraitImpl, message, span);
        }
        let linked = linked && !grows && !asking.contains(&at);
        if guarded && linked {
            self.headers_asking.push((lookup, span, at));
        }
        // (What the impl asks is asked on the route the type took.)
        if Self::is_decode(trait_name)
            && let Some(asker) = asker.filter(|asker| asker.passer.is_some())
        {
            self.header_routes.insert(span, asker);
        }
        let mut subs = Vec::with_capacity(header.len());
        for (index, pred) in header.into_iter().enumerate() {
            let dictionary = super::evidence::passes_dictionary(&pred);
            let origin = Origin {
                header: Some((lookup, index)),
                ..origin
            };
            let ev = match linked {
                true => self.want(pred.substitute(&fresh), origin),
                false => None,
            };
            if dictionary {
                subs.push(ev);
            }
        }
        if guarded && linked {
            self.headers_asking.pop();
        }
        // (A written impl decodes it: what the impl's method asks of the
        // types it is at is owed here, as a call of it here owes it.)
        if Self::is_decode(trait_name) && key.is_some() && linked {
            let at = self.apply(&resolved);
            self.owe_decode_body(&at, origin, None);
        }
        let subs = (subs.into_iter())
            .map(|sub| sub.unwrap_or_else(|| self.ev_new(super::evidence::EvNode::Pending)))
            .collect();
        // (A use of a definition with the bound: a method call is
        // refused as one, where the body is checked.)
        if !self.trait_call_self.contains_key(&origin.span)
            && !(self.full_type_uses.iter()).any(|(_, _, _, at)| *at == origin.span)
        {
            let key = (trait_name, type_name, impl_args);
            // (At the receiver of a call through the trait: the call's.)
            match self.full_type_receivers.get(&origin.span).copied() {
                Some((at, tr, field)) if tr == trait_name && origin.callee == Some(field) => {
                    self.refuse_type_without_value(key, &resolved, Some((tr, field)), None, at);
                }
                _ => {
                    let callee = origin.callee;
                    self.refuse_type_without_value(key, &resolved, None, callee, origin.span);
                    // (A variable of a body with no annotations is known
                    // once every body is: `refuse_unheld_full_types`.)
                    if !free_vars_in(&resolved).is_empty() && self.carries_full_type(key) {
                        let at = (resolved.clone(), key, callee, origin.span, self.passing_on);
                        self.unheld_full_calls.push(at);
                    }
                }
            }
        }
        self.ev_set(
            ev,
            super::evidence::EvNode::Impl {
                tr: trait_name,
                ty: type_name,
                args: impl_args,
                subs,
                full: (!obligated_args.is_empty()).then(|| resolved.clone()),
            },
        );
    }

    /// Check, where an impl is declared, that `ty` implements
    /// `trait_name` at `args`, as far as the declaration says what `ty`
    /// is: what would be owed for one of the impl's own variables is the
    /// impl's uses' to owe, not the declaration's.
    pub(super) fn verify_declared(
        &mut self,
        trait_name: TraitKey,
        args: &[Type],
        ty: &Type,
        span: Span,
    ) {
        let owed = self.wanted.len();
        self.verify_trait_obligation(
            trait_name,
            args,
            ty,
            Origin {
                span,
                callee: None,
                op: None,
                header: None,
            },
            None,
            None,
        );
        self.wanted.truncate(owed);
    }

    /// Consistency-tracking variant of the per-slot compatibility walk
    /// for `verify_trait_obligation`'s self-type-args check.
    /// A stateless per-pair `trait_arg_compatible` would lose the
    /// cross-slot linkage of NON-LINEAR impl self types — a repeated
    /// binder, reachable only via alias expansion (the parser rejects
    /// duplicate binders in direct impl targets): `Pair(a) = (a, a)` →
    /// `(Var a', Var a')`, ditto `Square(a) = Map(a, a)`. An obligated
    /// `(Int, Fn)` would defer each slot against `Var a'` alone, satisfy
    /// the bound, and die at runtime. Here a binding map is
    /// threaded across ALL slots: the first obligated type an impl-side
    /// `Var` meets binds it; every re-encounter must be compatible with
    /// that binding. Obligated-side `Var`s still defer (inference may
    /// resolve them later), and concrete/concrete pairs walk structurally
    /// exactly as before.
    ///
    /// Enforcing the linkage here also keeps the first-occurrence-only
    /// where-clause obligation index (the `.position(..)` over
    /// `expanded_self_args` in `register_trait_impl`) sound: once every
    /// slot sharing a binder is forced equal, checking the bound at the
    /// binder's first slot covers all of them.
    fn impl_self_args_consistent(&self, obligated: &[Type], impl_args: &[Type]) -> bool {
        let mut bindings: HashMap<TyVar, Type> = HashMap::new();
        obligated.iter().zip(impl_args.iter()).all(|(ob, im)| {
            let ob = crate::types::canonical::canonicalize(&self.tables.resolver, ob);
            let im = crate::types::canonical::canonicalize(&self.tables.resolver, im);
            Self::impl_arg_matches_canon(&ob, &im, &mut bindings)
        })
    }

    /// One-sided structural matcher threading `bindings` for
    /// `impl_self_args_consistent`. Mirrors `trait_arg_compatible_canon`'s
    /// recursive arms; both inputs are pre-canonicalised (deep), so the
    /// recursion never re-canonicalises. Leaf pairs with no impl-side
    /// binder to thread (scalars, nominal `Record`/`Generic` head-name
    /// comparisons without args, `Never`, mismatches) delegate to the
    /// existing stateless walk via the catch-all.
    fn impl_arg_matches_canon(ob: &Type, im: &Type, bindings: &mut HashMap<TyVar, Type>) -> bool {
        match (ob, im) {
            (Type::Error, _) | (_, Type::Error) => true,
            // Obligated side unresolved: defer, as before. (Deliberately
            // no binding — a caller-side tyvar may resolve after this
            // check; rejecting on it would be a false negative.)
            (Type::Var(_), _) => true,
            // Impl-side binder: bind on first encounter, require
            // compatibility with the binding on re-encounter.
            // `trait_arg_compatible_canon` is the right comparator —
            // a nested `Var` on either side keeps deferring
            // conservatively, while concrete mismatches reject.
            (_, Type::Var(tv)) => match bindings.get(tv) {
                Some(bound) => Self::trait_arg_compatible_canon(bound, ob),
                None => {
                    bindings.insert(*tv, ob.clone());
                    true
                }
            },
            _ => match ob.zip_parts(im) {
                Some(mut pairs) => pairs.all(|(x, y)| Self::impl_arg_matches_canon(x, y, bindings)),
                None => Self::trait_arg_compatible_canon(ob, im),
            },
        }
    }

    /// Side-effect-free compatibility check between a bound's trait-arg
    /// and an impl's trait-arg. Returns true when the pair could unify:
    /// either side is a type variable (defer), or both are concrete and
    /// structurally equal. Used by `verify_trait_obligation` to reject
    /// `where a: TryInto(Int)` when only `TryInto(Float) for ...` exists.
    ///
    /// Both sides are canonicalised at entry.
    pub(super) fn trait_arg_compatible(&self, a: &Type, b: &Type) -> bool {
        let a = crate::types::canonical::canonicalize(&self.tables.resolver, a);
        let b = crate::types::canonical::canonicalize(&self.tables.resolver, b);
        Self::trait_arg_compatible_canon(&a, &b)
    }

    fn trait_arg_compatible_canon(a: &Type, b: &Type) -> bool {
        match (a, b) {
            (Type::Error, _) | (_, Type::Error) => true,
            (Type::Var(_), _) | (_, Type::Var(_)) => true,
            (Type::Int, Type::Int)
            | (Type::Float, Type::Float)
            | (Type::Bool, Type::Bool)
            | (Type::String, Type::String)
            | (Type::Unit, Type::Unit) => true,
            (a, b) if let Some(mut pairs) = a.zip_parts(b) => {
                pairs.all(|(x, y)| Self::trait_arg_compatible_canon(x, y))
            }
            // `Never` is uninhabited; only equal to itself. Symmetry arm
            // for completeness — entry-point `canonicalize` doesn't
            // collapse `Never` to anything else.
            (Type::Never, Type::Never) => true,
            _ => false,
        }
    }

    /// The trait the definition `id` is, if it is one.
    pub(super) fn trait_key(&self, id: crate::defs::DefId) -> Option<TraitKey> {
        if let Some((name, _)) = crate::defs::builtin_trait_of_id(id) {
            return Some(TraitKey::builtin(name));
        }
        let def = self.def(id)?;
        match def.kind {
            crate::defs::DefKind::Trait(t) => Some(TraitKey {
                id: t,
                name: def.name,
            }),
            _ => None,
        }
    }

    /// The trait a method entry is of: its own, or for a builtin trait's
    /// method of a builtin type, which the table keeps without one, that
    /// builtin trait.
    pub(super) fn entry_trait(&self, entry: &MethodEntry, method: Symbol) -> Option<TraitKey> {
        entry.trait_name.or_else(|| {
            crate::defs::builtin_trait_of_method(&resolve(method)).and_then(|t| self.trait_key(t.0))
        })
    }

    /// Whether the module checked sees the trait `t`: a trait of the
    /// prelude, a trait it declares, names by an import or reaches
    /// through a module it imports; a trait of a builtin module
    /// (`json.Encode`) where it imports that module or names the trait.
    /// Another module's private trait it never sees.
    pub(super) fn sees_trait(&self, t: TraitKey) -> bool {
        // (A trait refused at its declaration, in this module or another,
        // takes no name: no help offers it.)
        if self.tables.refused_trait_keys.contains(&t) {
            return false;
        }
        let Some(defs) = &self.defs else {
            return true;
        };
        let def = defs.get(t.id.0);
        if def.module.builtin_name().is_some() {
            return self.imports_builtin_trait(t, def.module);
        }
        if def.module == self.module || def.module.is_builtin() {
            return true;
        }
        let private = self.tables.traits.get(&t).is_some_and(|info| {
            info.private_to
                .is_some_and(|(owner, _)| owner != self.module)
        });
        !private && (self.seen_traits.contains(&t.id.0) || self.seen_modules.contains(&def.module))
    }

    /// The module that declares the trait `t`, by name, when the module
    /// checked does not import it, nor a module that does, and so on: a
    /// method of the trait is not called here. (Its impls may or may not
    /// be known to the session by now; what a module means does not
    /// depend on that.)
    pub(super) fn unreached(&self, t: TraitKey) -> Option<Symbol> {
        let module = self.defs.as_ref()?.get(t.id.0).module;
        if let Some(name) = module.builtin_name() {
            return (!self.imports_builtin_trait(t, module)).then(|| intern(name));
        }
        let reach = self.reach.as_ref()?;
        if module == self.module || module.is_builtin() || reach.get().contains(&module) {
            return None;
        }
        Some(
            self.tables
                .module_names
                .get(&module)
                .copied()
                .unwrap_or_else(|| intern("?")),
        )
    }

    /// Whether the module checked imports `module`, the builtin module
    /// of the trait `t`, by any import (`import json.{ stringify }`
    /// too), or names the trait by an import.
    fn imports_builtin_trait(&self, t: TraitKey, module: crate::defs::ModuleId) -> bool {
        self.builtin_imports.contains(&module) || self.seen_traits.contains(&t.id.0)
    }

    /// The traits that give the type `ty` a method `method` for a call
    /// through the type (`T.method(..)`), in the order of their names:
    /// those of the session's impls, and the structural trait whose
    /// method it is when no impl of that trait is written for the type.
    pub(super) fn method_providers(&self, ty: TypeRef, method: Symbol) -> Vec<TraitKey> {
        let mut traits = self.tables.impl_methods.providers(ty, method).to_vec();
        if let Some(tr) = self.structural_provider(ty, method)
            && !traits.contains(&tr)
        {
            traits.push(tr);
        }
        traits.sort_by_key(|t| self.show_trait(*t));
        // Through the type, a method that makes a value: one that takes
        // a value of the type is called through its trait, so it is no
        // candidate where another trait gives the type a method of the
        // name that makes one.
        if traits.iter().any(|t| self.self_param(*t, method).is_none()) {
            traits.retain(|t| self.self_param(*t, method).is_none());
        }
        traits
    }

    /// The structural trait whose method `method` the type `ty` has by
    /// its structure: one of their names, of a type that has the name
    /// (`Tables::has_structural_name`) and no written impl of the trait.
    fn structural_provider(&self, ty: TypeRef, method: Symbol) -> Option<TraitKey> {
        let name = resolve(method);
        let tr_name =
            (crate::defs::STRUCTURAL_TRAITS.iter()).find(|t| t.to_ascii_lowercase() == name)?;
        let tr = TraitKey::builtin(tr_name);
        (self.tables.has_structural_name(tr, ty)
            && self.by_structure(tr, ty)
            && self.unreached(tr).is_none())
        .then_some(tr)
    }

    /// Of the traits that give a type a method (`method_providers`), the
    /// one a call in the module checked means: the only one; of several,
    /// the one the module sees (a trait it declares, names by an import
    /// or reaches through a module it imports, or a builtin trait).
    /// `Err` with the candidates when it sees none of several, or more
    /// than one: the call is ambiguous.
    fn meant_provider(&self, providers: &[TraitKey]) -> Result<Option<TraitKey>, Vec<TraitKey>> {
        match providers {
            [] => Ok(None),
            [t] => Ok(Some(*t)),
            _ => {
                let seen: Vec<TraitKey> = providers
                    .iter()
                    .copied()
                    .filter(|t| self.sees_trait(*t))
                    .collect();
                match seen.as_slice() {
                    [t] => Ok(Some(*t)),
                    [] => Err(providers.to_vec()),
                    _ => Err(seen),
                }
            }
        }
    }

    /// The method `method` of the type `ty`, if the module checked may
    /// call it: a method of a trait declared in a module it does not
    /// reach by its imports it has not. It is decided from the impls'
    /// rows each time. (For a call that is ambiguous the first
    /// candidate's: `ambiguous_method_call` reports it.)
    /// The trait whose method `method` a use on the type `ty` means,
    /// when it is a trait with parameters that has impls for the type, or
    /// one with impls for some instantiations of the type: the use's
    /// trait arguments, or its whole type, choose the impl (`From` for
    /// `AppError`, `Zero` for `Box(Int)`).
    pub(super) fn trait_of_impls_by_args(&self, ty: TypeRef, method: Symbol) -> Option<TraitKey> {
        let providers = self.method_providers(ty, method);
        let Ok(Some(tr)) = self.meant_provider(&providers) else {
            return None;
        };
        let params = (self.tables.traits.get(&tr)).is_some_and(|info| !info.params.is_empty());
        ((params || self.has_instances(tr, ty))
            && !self.tables.impl_methods.args_of(ty, method, tr).is_empty())
        .then_some(tr)
    }

    pub(super) fn method_entry(&self, ty: TypeRef, method: Symbol) -> Option<MethodEntry> {
        let providers = self.method_providers(ty, method);
        let tr = match self.meant_provider(&providers) {
            Ok(tr) => tr?,
            Err(candidates) => candidates[0],
        };
        if self.unreached(tr).is_some() {
            return None;
        }
        // (Of a trait with impls for the type at several trait arguments,
        // one of them: what the rows say of the method, its trait and its
        // `self`, is the same in each; which impl a use reaches its trait
        // arguments say, `trait_of_impls_by_args`.)
        let rows = self.tables.impl_methods.args_of(ty, method, tr);
        let row = match rows.first() {
            Some(args) => self.tables.impl_methods.get_at(ty, method, tr, *args),
            None => self.tables.impl_methods.get(ty, method, tr),
        };
        match row {
            Some(entry) => Some(entry.clone()),
            // The structural trait's: no row, and no type of its own
            // (`structural_method` gives it one for the receiver).
            None => Some(MethodEntry {
                method_type: Type::Error,
                structural: true,
                trait_name: None,
                preds: Vec::new(),
            }),
        }
    }

    /// Whether a call of `method` of `ty` is ambiguous here; if so, it is
    /// reported at `span`.
    pub(super) fn ambiguous_method_call(
        &mut self,
        ty: TypeRef,
        method: Symbol,
        span: Span,
    ) -> bool {
        let providers = self.method_providers(ty, method);
        let Err(traits) = self.meant_provider(&providers) else {
            return false;
        };
        let on = format!("type '{}'", self.show_type(&Type::Generic(ty, vec![])));
        self.ambiguous_method(method, &on, &traits, span);
        // Called through the type (`T.decode(v)`), there is no receiver
        // to annotate: a function bounded by the trait says which (a
        // program's trait where one is among them).
        let named = (traits.iter())
            .find(|t| crate::defs::builtin_trait_of_id(t.id.0).is_none())
            .or(traits.first())
            .map(|t| self.show_trait(*t))
            .unwrap_or_default();
        if let Some(last) = self.errors.last_mut() {
            last.help = vec![format!(
                "say which is meant: call it through a function bounded by the trait you mean, \
                 `where a: {named}`"
            )];
        }
        true
    }
}

/// The canonical text of the type `ty` in an impl's key: type
/// constructors by their definitions, each type variable by the place it
/// first appears, which `vars` keeps.
fn key_text(ty: &Type, vars: &mut HashMap<TyVar, usize>) -> String {
    let all = |tys: &[Type], vars: &mut HashMap<TyVar, usize>| -> String {
        let parts: Vec<String> = tys.iter().map(|ty| key_text(ty, vars)).collect();
        parts.join(",")
    };
    let var = |v: TyVar, vars: &mut HashMap<TyVar, usize>| -> String {
        let next = vars.len();
        let at = *vars.entry(v).or_insert(next);
        format!("_{at}")
    };
    match ty {
        Type::Var(v) => var(*v, vars),
        Type::Rigid(r) => var(r.var, vars),
        Type::Generic(name, args) => format!("{:?}({})", name.id, all(args, vars)),
        Type::Fun(params, ret) => format!("Fn({})->{}", all(params, vars), key_text(ret, vars)),
        Type::Container(Container::Tuple(parts)) => format!("({})", all(parts, vars)),
        Type::Container(Container::List(x)) => format!("List({})", key_text(x, vars)),
        Type::Container(Container::Set(x)) => format!("Set({})", key_text(x, vars)),
        Type::Container(Container::Channel(x)) => format!("Channel({})", key_text(x, vars)),
        Type::Container(Container::Map(k, v)) => {
            format!("Map({},{})", key_text(k, vars), key_text(v, vars))
        }
        other => format!("{other:?}"),
    }
}

/// Unify `a` and `b` in the substitution `subst` alone (`could_unify`).
fn probe_unify(a: &Type, b: &Type, subst: &mut HashMap<TyVar, Type>) -> bool {
    // (A variable the substitution binds, followed to what it stands for:
    // a copy only then.)
    let resolve = |ty: &Type, subst: &HashMap<TyVar, Type>| -> Option<Type> {
        let Type::Var(v) = ty else {
            return None;
        };
        let mut bound = subst.get(v)?;
        while let Type::Var(w) = bound
            && let Some(next) = subst.get(w)
        {
            bound = next;
        }
        Some(bound.clone())
    };
    let (ra, rb) = (resolve(a, subst), resolve(b, subst));
    let (a, b) = (ra.as_ref().unwrap_or(a), rb.as_ref().unwrap_or(b));
    match (a, b) {
        (Type::Error, _) | (_, Type::Error) => true,
        (Type::Var(x), Type::Var(y)) if x == y => true,
        (Type::Var(x), other) | (other, Type::Var(x)) => {
            if occurs(*x, other, subst) {
                return false;
            }
            subst.insert(*x, other.clone());
            true
        }
        (Type::Rigid(x), Type::Rigid(y)) => x.var == y.var,
        _ => match a.zip_parts(b) {
            Some(mut pairs) => pairs.all(|(x, y)| probe_unify(x, y, subst)),
            None => a == b,
        },
    }
}

/// Whether the variable `v` is in `ty`, read through `subst`: binding it
/// to `ty` would make a type of infinite size.
fn occurs(v: TyVar, ty: &Type, subst: &HashMap<TyVar, Type>) -> bool {
    free_vars_in(ty)
        .into_iter()
        .any(|w| w == v || subst.get(&w).is_some_and(|bound| occurs(v, bound, subst)))
}

/// Whether `pattern` (an impl's trait argument, its variables in
/// `mapping` as they are matched) stands for `ty` (a use's) as it is:
/// each variable of the pattern for one type, consistently; a variable of
/// the use only for a variable of the pattern.
pub(super) fn match_one_way(pattern: &Type, ty: &Type, mapping: &mut HashMap<TyVar, Type>) -> bool {
    match (pattern, ty) {
        (Type::Var(v), _) => match mapping.get(v) {
            Some(bound) => bound == ty,
            None => {
                mapping.insert(*v, ty.clone());
                true
            }
        },
        (_, Type::Var(_)) => false,
        (Type::Error, _) | (_, Type::Error) => true,
        _ => match pattern.zip_parts(ty) {
            Some(mut pairs) => pairs.all(|(x, y)| match_one_way(x, y, mapping)),
            None => pattern == ty,
        },
    }
}

/// `items` without repeats, each where it first is.
fn dedup_in_order(items: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    items.retain(|item| seen.insert(item.clone()));
}

/// The outer type of a trait argument, as `impls_fitting` tells impls
/// apart before unifying: none for a variable (or what meets anything).
#[derive(PartialEq, Eq, Hash, Clone, Copy)]
pub(crate) enum OuterHead {
    Named(TypeRef),
    Prim(u8),
    List,
    Set,
    Channel,
    Map,
    Tuple(usize),
    Fun(usize),
}

pub(super) fn outer_head(ty: &Type) -> Option<OuterHead> {
    Some(match ty {
        Type::Generic(name, _) => OuterHead::Named(*name),
        Type::Int => OuterHead::Prim(0),
        Type::Float => OuterHead::Prim(1),
        Type::Bool => OuterHead::Prim(2),
        Type::String => OuterHead::Prim(3),
        Type::Unit => OuterHead::Prim(4),
        Type::Container(Container::List(_)) => OuterHead::List,
        Type::Container(Container::Set(_)) => OuterHead::Set,
        Type::Container(Container::Channel(_)) => OuterHead::Channel,
        Type::Container(Container::Map(..)) => OuterHead::Map,
        Type::Container(Container::Tuple(parts)) => OuterHead::Tuple(parts.len()),
        Type::Fun(params, _) => OuterHead::Fun(params.len()),
        _ => return None,
    })
}

/// The impls of a trait for a type as `impls_fitting` reads them: each
/// with its trait arguments, canonical, and by the outer type of its
/// first trait argument (`None`: a variable, which every use meets). An
/// impl for some instantiations of the type (`Box(Int)`) is also there
/// by the outer type of the first part of its type (`by_instance`), and
/// one for every instantiation in `for_every_instance`.
#[derive(Default)]
pub(crate) struct ImplIndex {
    /// The stamp of the impls it was built of (`Tables::impl_stamp`).
    stamp: super::tables::ImplStamp,
    impls: Vec<(ImplKey, std::rc::Rc<[Type]>)>,
    by_first: HashMap<Option<OuterHead>, Vec<usize>>,
    by_instance: HashMap<Option<OuterHead>, Vec<usize>>,
    for_every_instance: Vec<usize>,
}

/// The first part of the type `ty` (`Int` of `Box(Int)`, of `List(Int)`,
/// of `(Int, String)`, the key of `Map(Int, String)`): what unifying it
/// with a type of the same outer type compares first.
pub(super) fn first_part(ty: &Type) -> Option<&Type> {
    match ty {
        Type::Generic(_, parts) => parts.first(),
        Type::Container(c) => c.parts().next(),
        _ => None,
    }
}
