//! The evidence of the trait predicates the checker solves
//! (`crate::evidence`). While a module is checked, each predicate a use
//! owes (`Wanted`) has a node in the module's [`Ledger`], which says,
//! once the predicate is solved, what solved it. When the module's types
//! are final, `write_evidence` turns the nodes into the
//! [`crate::evidence::Site`] of each place that passes evidence on: the
//! uses of definitions with bounds and the calls of trait methods.

use super::names::DEFINITION_BOUNDS;
use super::*;
use crate::evidence::{Evidence, Site};

/// A node of the [`Ledger`].
pub(super) type EvId = u32;

/// What the checker knows of one predicate's proof.
#[derive(Debug, Clone)]
pub(super) enum EvNode {
    /// Not solved (yet): the predicate is still owed, or failed.
    Pending,
    /// The impl of `tr` for `ty`, and the nodes of what its header asks.
    Impl {
        tr: TraitKey,
        ty: TypeRef,
        args: ImplArgs,
        subs: Vec<EvId>,
        /// The subject, of an impl for a generic type (`Box(Int)`).
        full: Option<Type>,
    },
    /// A bound of the variable `var` of an enclosing definition, by a
    /// `where` clause or taken into its scheme: which bound (and through
    /// which supertraits) is found when the definitions are known.
    Bound {
        var: TyVar,
        tr: TraitKey,
        args: Vec<Type>,
    },
    /// The trait holds by the type's structure.
    Structural(TraitKey),
}

/// A bound of a definition: its subject variable, trait and trait
/// arguments.
pub(super) type BoundKey = (TyVar, TraitKey, Vec<Type>);

/// Whether a value of a type with the trait `tr` is passed with the
/// trait's dictionary (`crate::evidence`): a trait a program declares,
/// or a builtin trait of type constructors. The other builtin traits
/// are found by the value (`crate::defs::STRUCTURAL_TRAITS`).
pub(super) fn has_dictionary(tr: TraitKey) -> bool {
    crate::defs::has_dictionary(tr.id)
}

/// Whether the predicate `pred` passes a dictionary: a trait predicate
/// of a trait that has them.
pub(super) fn passes_dictionary(pred: &Pred) -> bool {
    matches!(pred, Pred::Trait { tr, .. } if has_dictionary(*tr))
}

/// The evidence of the module being checked.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ledger {
    pub(super) nodes: Vec<EvNode>,
    /// The uses of definitions with bounds, by the span of the use: the
    /// node of each bound the use owes.
    pub(super) refs: HashMap<Span, Vec<EvId>>,
    /// The calls through a trait (`Tr.m`), by the span of the access:
    /// the receiver's node and those of the method's own bounds.
    pub(super) calls: HashMap<Span, (EvId, Vec<EvId>)>,
    /// What the scheme instantiated last owes of traits, for the use
    /// that instantiated it (`instantiate`).
    pub(super) use_ev: Option<Vec<EvId>>,
    /// The bounds of each `let` inside a body that the checker
    /// generalises over a trait predicate, by the span of its value.
    pub(super) lets: HashMap<Span, Vec<BoundKey>>,
    /// Each name a `let` inside a body binds with a pattern of several
    /// names, generalised over a trait predicate, by the span of the
    /// name: the place of each of its bounds among the `let`'s
    /// (`Program::pattern_lets`).
    pub(super) pattern_lets: HashMap<Span, Vec<u16>>,
    /// The bounds of the body of each method of the module's impls, by
    /// the span of the body: the predicates of the impl's header, the
    /// method's, and for an impl for every function or tuple the trait
    /// of `self`.
    pub(super) methods: HashMap<Span, Vec<BoundKey>>,
    /// The definitions with more bounds than a `u16` numbers (by the
    /// span of the body, with the count), for `write_evidence` to refuse.
    pub(super) too_many_bounds: std::cell::RefCell<Vec<(Span, usize)>>,
    /// The predicates of earlier REPL inputs this one solved: each with
    /// the node of its evidence here.
    pub(super) late: Vec<(crate::evidence::Late, EvId)>,
    /// The bounds of the module's top-level definitions, by name, when
    /// the evidence is written.
    pub(super) tops: HashMap<Symbol, Vec<BoundKey>>,
    /// Each node a use owes for a `Number` bound of the definition it
    /// uses: the variable of the bound as the definition's scheme writes
    /// it (`raw_var`), to drop the node where that bound is silent
    /// (`Tables::silent_numbers`).
    pub(super) number_vars: HashMap<EvId, TyVar>,
    /// Of each top-level function and `let` of the module, and each
    /// `let` inside a body, by the span that names it: which of its
    /// bounds are silent (`write_evidence`).
    pub(super) silent: HashMap<Span, Vec<bool>>,
    /// Of each `let` inside a body that binds one name and is general in
    /// a bound (`lets`): the variable each of its bounds writes
    /// (`raw_var`), in the order of `lets`.
    pub(super) let_vars: HashMap<Span, Vec<Option<TyVar>>>,
    /// The `Number` bounds of the `let`s inside bodies that are silent,
    /// by the variable their schemes write: a use of the `let` (a local
    /// name, `Res::Local`) passes nothing for them.
    pub(super) silent_locals: std::collections::HashSet<TyVar>,
}

/// The variable a predicate's subject is, as a scheme writes it.
pub(super) fn raw_var(ty: &Type) -> Option<TyVar> {
    match ty {
        Type::Var(v) => Some(*v),
        Type::Rigid(r) => Some(r.var),
        _ => None,
    }
}

/// What a use of a bound's evidence asks of its dictionary
/// (`settle_silent_numbers`).
#[derive(Debug, Clone, Copy)]
enum Need {
    /// The use reads it.
    Always,
    /// The use hands it to the bound, written with this variable, of a
    /// top-level definition of the module: it reads it if that bound is
    /// read.
    If(crate::defs::DefId, TyVar),
    /// The use hands it to the bound, written with this variable, of a
    /// `let` inside a body: it reads it if that bound is read.
    IfLocal(TyVar),
    /// (Not a use: the `let` named by the span was walked, so its own
    /// bounds are decided with the rest.)
    Walked,
}

/// Each bound of a definition that the evidence `ev` names
/// (`Evidence::Param`), at any depth.
fn params_in(ev: &Evidence, out: &mut Vec<(Span, u16)>) {
    match ev {
        Evidence::Param { owner, k } => out.push((*owner, *k)),
        Evidence::Impl { subs, .. } => subs.iter().for_each(|sub| params_in(sub, out)),
        Evidence::Super { of, .. } => params_in(of, out),
        Evidence::Structural { .. }
        | Evidence::Native { .. }
        | Evidence::Missing
        | Evidence::Pending(_) => {}
    }
}

/// The evidence node of a predicate a use owes: of the module that owes
/// it, which for a REPL input may be an earlier input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct EvRef {
    pub(super) module: crate::defs::ModuleId,
    pub(super) id: EvId,
}

/// A definition whose body is being walked: the span that names it
/// (`Evidence::Param`), with its bounds.
struct Owner {
    tag: Span,
    bounds: Vec<BoundKey>,
}

/// What a trait asks of a type variable for a type to have it: the
/// variable, the trait and the trait arguments (none: any).
pub(super) type VarNeed = BoundKey;

/// How many supertraits a trait may have, each counted at each of its
/// arguments (`refuse_wide_traits`).
const SUPERS_LIMIT: usize = 1_000;

/// The header of an impl as the evidence that rests on its bounds is
/// looked for (`TypeChecker::evidence_of`), and what there is none for.
pub(super) struct Header {
    /// Its bounds that pass a dictionary.
    owner: Owner,
    /// Its other bounds: of traits found by the value.
    by_value: Vec<(TyVar, TraitKey)>,
    way: Way,
    /// What the types need of the header's variables that it does not
    /// give them: each once, in order.
    pub(super) unmet: Vec<VarNeed>,
    /// A part that is no variable lacks its trait; the impl that asks for
    /// itself, if that is why.
    pub(super) lacks: Option<Option<Endless>>,
}

impl Default for Header {
    fn default() -> Header {
        Header {
            owner: Owner {
                tag: crate::evidence::IMPL_HEADER,
                bounds: Vec::new(),
            },
            by_value: Vec::new(),
            way: Way::default(),
            unmet: Vec::new(),
            lacks: None,
        }
    }
}

impl Header {
    /// A part lacks its trait.
    fn lacking(&mut self, why: Option<Endless>) -> Evidence {
        self.lacks = Some(why);
        Evidence::Missing
    }
}

/// An ask of an impl's header that has no end: how, and the trait (at its
/// arguments) and the type it is of (of one that grows, where it began).
pub(super) type Endless = (Again, (TraitKey, Vec<Type>), Type);

/// Why an impl is not asked again on the way it is met on ([`Way::enter`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Again {
    /// It is being asked at the same type and trait arguments.
    Same,
    /// It is being asked at larger ones, and the asks are past a limit
    /// ([`ASK_GROWTH`], [`ASK_LEVELS`]).
    Grows,
    /// The way is [`ASK_LEVELS`] long.
    Deep,
    /// The asks of one use, or of one header, are at more types than
    /// [`ASKED_TYPES`] (the first of them is named).
    Many,
}

/// How much larger than where it was first asked an impl may be asked
/// inside itself: its type and its trait arguments, by the types they are
/// made of. (Asks that grow may end, as a part of what grows shrinks:
/// `P((S(a), b)) for Int where Int: P((a, List(b)))`.)
const ASK_GROWTH: usize = 1_000;

/// How many impls deep the asks of a header go: a type nested as deep.
const ASK_LEVELS: usize = 500;

/// How many types the impls one use, or one header, asks in all are asked
/// at: where two traits each ask both of a part, each level of a type
/// doubles them, and each asks at types as large as the part.
pub(super) const ASKED_TYPES: usize = 1_000_000;

/// The impls whose headers are being asked, each inside the one before:
/// the one rule for when the asks have no end, of a use (`verify_impl`)
/// and of an impl's header (`evidence_of`).
#[derive(Debug, Clone, Default)]
pub(crate) struct Way {
    asked: Vec<Asked>,
    /// How many types the impls asked since the way was empty were asked
    /// at.
    types: usize,
    /// One of those asks had no end, and no more are asked.
    ended: bool,
}

/// One impl of a [`Way`]: the place of the use, the trait arguments and
/// the type it is asked at, and how many types those are made of.
#[derive(Debug, Clone)]
struct Asked {
    key: ImplKey,
    place: Span,
    args: Vec<Type>,
    ty: Type,
    size: usize,
}

impl Way {
    /// Ask the header of the impl `key` for the use at `place`, at the
    /// trait arguments `args` and the type `ty` (both canonical); not
    /// where the asks would have no end (none: as an ask before it said).
    pub(super) fn enter(
        &mut self,
        key: ImplKey,
        place: Span,
        args: Vec<Type>,
        ty: Type,
    ) -> Result<(), Option<Endless>> {
        if self.asked.is_empty() {
            (self.types, self.ended) = (0, false);
        }
        if self.ended {
            return Err(None);
        }
        let size = (std::iter::once(&ty).chain(&args))
            .map(super::builtin_needs::type_size)
            .sum();
        self.types += size;
        let mut before = (self.asked.iter()).filter(|on| on.key == key && on.place == place);
        let first = before.clone().next();
        if before.any(|on| on.size == size && on.ty == ty && on.args == args) {
            return Err(Some((Again::Same, (key.0, args), ty)));
        }
        let deep = self.asked.len() >= ASK_LEVELS;
        let most = if deep { 0 } else { ASK_GROWTH };
        let grown = first.filter(|first| size > first.size + most);
        if grown.is_some() || deep || self.types > ASKED_TYPES {
            let end = match grown {
                Some(first) => (Again::Grows, (key.0, first.args.clone()), first.ty.clone()),
                None if deep => (Again::Deep, (key.0, args), ty),
                None => match self.asked.first() {
                    Some(first) => (
                        Again::Many,
                        (first.key.0, first.args.clone()),
                        first.ty.clone(),
                    ),
                    None => (Again::Many, (key.0, args), ty),
                },
            };
            self.ended = true;
            return Err(Some(end));
        }
        self.asked.push(Asked {
            key,
            place,
            args,
            ty,
            size,
        });
        Ok(())
    }

    /// The impl entered last was asked.
    pub(super) fn leave(&mut self) {
        self.asked.pop();
    }
}

/// A supertrait of a bound (`TypeChecker::supers_at`): the trait, its
/// arguments, and the way to it, each step a supertrait with its place
/// among those of the trait before it.
pub(super) struct Reached {
    pub(super) tr: TraitKey,
    pub(super) args: Vec<Type>,
    path: Vec<(TraitKey, u16)>,
}

impl TypeChecker {
    /// The supertraits the bound `tr(args)` brings into scope, at the
    /// arguments it gives them, theirs too: each once, the nearest first.
    /// (Up to one past [`SUPERS_LIMIT`]: such a trait is refused,
    /// `refuse_wide_traits`.)
    pub(super) fn supers_at(&self, tr: TraitKey, args: &[Type]) -> Vec<Reached> {
        let mut found: Vec<Reached> = Vec::new();
        let mut next = 0;
        let (mut at, mut at_args, mut path) = (tr, args.to_vec(), Vec::new());
        loop {
            let supertraits =
                (self.tables.traits.get(&at)).map_or(&[][..], |info| &info.supertraits);
            for (i, sup) in supertraits.iter().enumerate() {
                let args: Vec<Type> = self.tables.traits[&at].supertrait_args_at(i, &at_args);
                // (One on the way to itself is refused: `refuse_supertrait_cycles`.)
                let on_way = *sup == tr || path.iter().any(|(on_way, _)| on_way == sup);
                if on_way || found.iter().any(|f| f.tr == *sup && f.args == args) {
                    continue;
                }
                let mut path: Vec<(TraitKey, u16)> = path.clone();
                path.push((*sup, u16::try_from(i).unwrap_or(u16::MAX)));
                found.push(Reached {
                    tr: *sup,
                    args,
                    path,
                });
                if found.len() > SUPERS_LIMIT {
                    return found;
                }
            }
            let Some(sup) = found.get(next) else {
                return found;
            };
            (at, at_args, path) = (sup.tr, sup.args.clone(), sup.path.clone());
            next += 1;
        }
    }

    /// Refuse each trait of `decls` with more supertraits, counted at
    /// their arguments, than [`SUPERS_LIMIT`]: one that asks a trait at
    /// two arguments doubles them with each level. (Said once, of the
    /// first: not of a trait that has a refused one among its own.)
    pub(super) fn refuse_wide_traits(&mut self, decls: &[Decl]) {
        let wide = |checker: &Self, tr: TraitKey| {
            let own: Vec<Type> = (checker.tables.traits.get(&tr))
                .map(|info| info.param_var_ids.iter().map(|v| Type::Var(*v)).collect())
                .unwrap_or_default();
            checker.supers_at(tr, &own).len() > SUPERS_LIMIT
        };
        for decl in decls {
            let Decl::Trait(t) = decl else {
                continue;
            };
            let tr = self.own_trait(t.name);
            let above = self.supertraits_of(tr);
            if !wide(self, tr) || above.iter().any(|sup| *sup != tr && wide(self, *sup)) {
                continue;
            }
            let message = format!(
                "trait '{}' has more than {} supertraits, counted at each of their arguments",
                t.name,
                super::shape::thousands(SUPERS_LIMIT)
            );
            self.error(Code::InvalidTraitDeclaration, message, t.name_span);
        }
    }

    /// Why the asks of an impl's header do not end, as a message says it.
    pub(super) fn endless_message(&self, (again, (tr, args), ty): &Endless) -> String {
        let shown = |ty: &Type| crate::builtins::registry::decoding::shown_short(self, ty);
        let args: Vec<String> = args.iter().map(shown).collect();
        let bound = match args.is_empty() {
            true => self.show_trait(*tr),
            false => format!("{}({})", self.show_trait(*tr), args.join(", ")),
        };
        let ty = shown(ty);
        let limit = |n: usize| super::shape::thousands(n);
        match again {
            Again::Same => format!("the impl of '{bound}' for '{ty}' asks for itself"),
            Again::Grows => {
                format!("the impl of '{bound}' for '{ty}' asks for itself at ever larger types")
            }
            Again::Deep => format!(
                "the impls asked for one another are more than {} deep at '{bound}' for '{ty}'",
                limit(ASK_LEVELS)
            ),
            Again::Many => format!(
                "type '{ty}' cannot be shown to implement trait '{bound}': {}",
                super::solve::TOO_DEEP
            ),
        }
    }

    /// A new node of the ledger.
    pub(super) fn ev_new(&mut self, node: EvNode) -> EvId {
        let id = EvId::try_from(self.ev.nodes.len()).unwrap_or(EvId::MAX);
        self.ev.nodes.push(node);
        id
    }

    /// Say what solved the predicate of the node `id`.
    /// (The predicate of an earlier REPL input gets a node here, which
    /// the input's evidence names: `Ledger::late`.)
    pub(super) fn ev_set(&mut self, at: Option<EvRef>, node: EvNode) {
        let Some(at) = at else {
            return;
        };
        if at.module != self.module {
            // (Only a program trait's evidence is code to an input.)
            let tr = match &node {
                EvNode::Impl { tr, .. } | EvNode::Bound { tr, .. } | EvNode::Structural(tr) => *tr,
                EvNode::Pending => return,
            };
            if !has_dictionary(tr) {
                return;
            }
            let id = self.ev_new(node);
            let late = crate::evidence::Late {
                cell: at.module,
                id: at.id,
            };
            self.ev.late.push((late, id));
            return;
        }
        if let Some(slot) = self.ev.nodes.get_mut(at.id as usize) {
            *slot = node;
        }
    }

    /// The node `id` of the module checked, as a predicate owes it.
    pub(super) fn ev_here(&self, id: EvId) -> EvRef {
        EvRef {
            module: self.module,
            id,
        }
    }

    /// How many predicates the header of the impl of `tr` for `head`
    /// asks, and how many bounds `tr` declares for its method `method`:
    /// the first parts of what a use of the impl's method owes.
    /// (With `dictionaries`, only those that pass a dictionary.)
    fn method_parts(&self, key: ImplKey, method: Symbol, dictionaries: bool) -> (usize, usize) {
        let tr = key.0;
        let count = |preds: &Vec<Pred>| match dictionaries {
            true => preds.iter().filter(|pred| passes_dictionary(pred)).count(),
            false => preds.len(),
        };
        let header = (self.tables.impl_preds.get(&key)).map_or(0, count);
        let declared = (self.tables.traits.get(&tr))
            .and_then(|info| info.method_bounds.get(&method))
            .map_or(0, count);
        (header, declared)
    }

    /// The bounds of the body of the impl's method `method` of the impl
    /// of `tr` for `head`, from what its body is checked with (`bounds`):
    /// the predicates of the header, then the bounds the trait declares
    /// for the method, then, for an impl for every function or tuple,
    /// the trait of `self`. A bound the method's `where` restates is one
    /// of these (or a supertrait of one), not a bound of its own: a call
    /// passes the evidence of these, in this order.
    pub(super) fn method_body_bounds(
        &self,
        key: ImplKey,
        method: Symbol,
        bounds: &[Pred],
    ) -> Vec<BoundKey> {
        let tr = key.0;
        let (header, declared) = self.method_parts(key, method, false);
        let own = header + declared;
        let mut kept: Vec<Pred> = bounds.iter().take(own).cloned().collect();
        // (The trait of `self`, which the body is checked with last.)
        if bounds.len() > own
            && let Some(last @ Pred::Trait { subject, tr: t, .. }) = bounds.last()
            && *t == tr
            && matches!(self.apply(subject), Type::Var(v) if self.shape_vars.contains_key(&v))
        {
            kept.push(last.clone());
        }
        self.trait_bounds(&kept)
    }

    /// The evidence a use of the impl's method `method` of the impl of
    /// `tr` for `head` passes on, from what the use owes (`owed`, the
    /// nodes of the trait predicates of the method's scheme): the
    /// receiver's (the impl, with the evidence of its header) and that of
    /// each bound the trait declares for the method. (What the method's
    /// own `where` restates is owed after those, and passes nothing on.)
    pub(super) fn method_site(
        &mut self,
        key: ImplKey,
        method: Symbol,
        mut owed: Vec<EvId>,
        full: Option<Type>,
    ) -> (EvId, Vec<EvId>) {
        let (header, declared) = self.method_parts(key, method, true);
        let mut own = owed.split_off(header.min(owed.len()));
        own.truncate(declared);
        let (tr, head, args) = key;
        let recv = self.ev_new(EvNode::Impl {
            tr,
            ty: head,
            args,
            subs: owed,
            full,
        });
        (recv, own)
    }

    /// The bounds of a scheme's predicates that pass a dictionary, in
    /// order.
    /// The bounds of `scheme`, the scheme of a name a `let` binds with a
    /// pattern of several names, each as the place it has among those of
    /// the `let`'s value, `all`, which get the ones they do not have yet.
    pub(super) fn pattern_places(&self, scheme: &Scheme, all: &mut Vec<BoundKey>) -> Vec<u16> {
        (self.trait_bounds(&scheme.preds).into_iter())
            .map(|bound| {
                let at = match all.iter().position(|b| *b == bound) {
                    Some(at) => at,
                    None => {
                        all.push(bound);
                        all.len() - 1
                    }
                };
                u16::try_from(at).unwrap_or(u16::MAX)
            })
            .collect()
    }

    pub(super) fn trait_bounds(&self, preds: &[Pred]) -> Vec<BoundKey> {
        (self.bound_preds(preds).into_iter())
            .map(|(bound, _)| bound)
            .collect()
    }

    /// The variable a bound is on, as the definitions name it.
    fn bound_var(&self, subject: &Type) -> Option<TyVar> {
        match self.apply(subject) {
            Type::Var(v) => Some(self.rigid_rep_var(v)),
            Type::Rigid(r) => Some(self.rigid_rep_var(r.var)),
            _ => None,
        }
    }

    /// A type as two bounds compare it: final, with every annotation
    /// variable written as its variable.
    fn bound_type(&self, ty: &Type) -> Type {
        let canon = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
        let ty = unrigidify(&canon).0;
        let reps: HashMap<TyVar, Type> = free_vars_in(&ty)
            .into_iter()
            .map(|v| (v, Type::Var(self.rigid_rep_var(v))))
            .collect();
        substitute_vars(&ty, &reps)
    }

    /// Whether the trait arguments `a` and `b` of two bounds of one
    /// trait agree (a bare bound says nothing of them).
    fn bound_args_agree(&self, a: &[Type], b: &[Type]) -> bool {
        a.is_empty()
            || b.is_empty()
            || (a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(a, b)| self.bound_type(a) == self.bound_type(b)))
    }

    /// Whether the impl of `tr` for `ty` is one the runtime provides: no
    /// program wrote it (it has no impl block).
    fn provided(&self, tr: TraitKey, ty: TypeRef) -> bool {
        self.tables.impl_args_of(tr, ty).is_empty()
    }

    /// The evidence of the node `id`, in a body inside `owners`
    /// (innermost last).
    fn ev_final(&self, id: EvId, owners: &[Owner]) -> Evidence {
        match self.ev.nodes.get(id as usize) {
            // (A REPL input's predicate a later input decides.)
            Some(EvNode::Pending) if self.is_cell => Evidence::Pending(crate::evidence::Late {
                cell: self.module,
                id,
            }),
            None | Some(EvNode::Pending) => Evidence::Missing,
            Some(EvNode::Structural(tr)) => Evidence::Structural { tr: tr.id },
            Some(EvNode::Impl { tr, ty, .. }) if self.provided(*tr, *ty) => Evidence::Native {
                tr: tr.id,
                ty: ty.id,
            },
            Some(EvNode::Impl {
                tr,
                ty,
                args,
                subs,
                full,
            }) => Evidence::Impl {
                tr: tr.id,
                ty: ty.id,
                args: *args,
                subs: subs.iter().map(|sub| self.ev_final(*sub, owners)).collect(),
                full: (full.as_ref())
                    .map(|full| self.full_type(full))
                    .filter(|full| !self.type_args_of(full).is_empty())
                    .map(Box::new),
            },
            Some(EvNode::Bound { var, tr, args }) => self.bound_evidence(*var, *tr, args, owners),
        }
    }

    /// The evidence of `var: tr(args)`, a bound of an enclosing
    /// definition: the bound itself, or one whose trait has `tr` among
    /// its supertraits, the innermost definition first.
    fn bound_evidence(
        &self,
        var: TyVar,
        tr: TraitKey,
        args: &[Type],
        owners: &[Owner],
    ) -> Evidence {
        let var = self.rigid_rep_var(var);
        for owner in owners.iter().rev() {
            let param = |k: usize| Evidence::Param {
                owner: owner.tag,
                k: u16::try_from(k).unwrap_or(u16::MAX),
            };
            let mine = || owner.bounds.iter().enumerate().filter(|(_, b)| b.0 == var);
            if let Some((k, _)) =
                mine().find(|(_, (_, t, a))| *t == tr && self.bound_args_agree(a, args))
            {
                return param(k);
            }
            for (k, (_, t, a)) in mine() {
                if let Some(path) = self.super_path(*t, a, tr, args) {
                    return (path.into_iter()).fold(param(k), |of, (to, index)| Evidence::Super {
                        of: Box::new(of),
                        to: to.id,
                        index,
                    });
                }
            }
        }
        Evidence::Missing
    }

    /// The supertraits from `from(from_args)` to `to(to_args)`, one step
    /// at a time, if `to` is one of `from`'s: each with its place among
    /// the supertraits of the trait before it.
    fn super_path(
        &self,
        from: TraitKey,
        from_args: &[Type],
        to: TraitKey,
        to_args: &[Type],
    ) -> Option<Vec<(TraitKey, u16)>> {
        (self.supers_at(from, from_args).into_iter())
            .find(|sup| sup.tr == to && self.bound_args_agree(&sup.args, to_args))
            .map(|sup| sup.path)
    }

    /// What the impl of `tr` for `head` proves from the predicates of its
    /// header: that its type has each supertrait of `tr`, and that its
    /// trait arguments meet the `where` clauses `tr` declares on its
    /// parameters.
    fn impl_evidence(&self, key: ImplKey) -> crate::evidence::ImplEvidence {
        let tr = key.0;
        let (Some(info), Some(self_ty)) = (
            self.tables.traits.get(&tr),
            self.tables.impl_self_types.get(&key),
        ) else {
            return Default::default();
        };
        let mut header = self.header_of(key);
        let impl_args = (self.tables.impl_trait_args.get(&key))
            .cloned()
            .unwrap_or_default();
        let supers = (info.supertraits.iter().enumerate())
            .map(|(i, sup)| {
                let args: Vec<Type> = info.supertrait_args_at(i, &impl_args);
                (
                    sup.id,
                    self.evidence_of((*sup, &args), self_ty, &mut header),
                )
            })
            .collect();
        // (The bound's own trait arguments are written with the trait's
        // parameters: the impl's trait arguments here.)
        let at_impl: HashMap<TyVar, Type> = (info.param_var_ids.iter().copied())
            .zip(impl_args.iter().cloned())
            .collect();
        let wheres = (self.param_wheres(tr).into_iter())
            .map(|(i, bound, args)| match impl_args.get(i) {
                Some(arg) => {
                    let args: Vec<Type> = (args.iter())
                        .map(|ty| substitute_vars(ty, &at_impl))
                        .collect();
                    self.evidence_of((bound, &args), arg, &mut header)
                }
                None => Evidence::Missing,
            })
            .collect();
        crate::evidence::ImplEvidence { supers, wheres }
    }

    /// The `where` clauses the trait `tr` declares on its parameters
    /// (`trait Pr(a) where a: Greet`), in order: the parameter's place,
    /// the trait and its trait arguments (written with the trait's
    /// parameters).
    fn param_wheres(&self, tr: TraitKey) -> Vec<(usize, TraitKey, Vec<Type>)> {
        let Some(info) = self.tables.traits.get(&tr) else {
            return Vec::new();
        };
        (info.param_where_clauses.iter())
            .filter(|(_, bound, _)| has_dictionary(*bound))
            .filter_map(|(param, bound, args)| {
                Some((
                    info.params.iter().position(|p| p == param)?,
                    *bound,
                    args.clone(),
                ))
            })
            .collect()
    }

    /// The header of the impl `key`, to look for evidence from its bounds.
    fn header_of(&self, key: ImplKey) -> Header {
        let preds = self.tables.impl_preds.get(&key);
        Header {
            owner: Owner {
                tag: crate::evidence::IMPL_HEADER,
                bounds: preds
                    .map(|preds| self.trait_bounds(preds))
                    .unwrap_or_default(),
            },
            by_value: (preds.into_iter().flatten())
                .filter(|pred| !passes_dictionary(pred))
                .filter_map(|pred| match pred {
                    Pred::Trait { tr, subject, .. } => Some((self.bound_var(subject)?, *tr)),
                    _ => None,
                })
                .flat_map(|(var, tr)| {
                    (std::iter::once(tr).chain(self.supertraits_of(tr))).map(move |tr| (var, tr))
                })
                .collect(),
            ..Header::default()
        }
    }

    /// Whether the header of the impl `key` (of no impl: one that gives
    /// nothing) gives `ty` the trait `tr` at `args`: what its variables
    /// need and it does not give them (`Header::unmet`), or that a part
    /// that is no variable lacks it (`Header::lacks`). It holds exactly
    /// when its evidence can be made: this makes it.
    pub(super) fn header_gives(
        &self,
        key: Option<ImplKey>,
        bound: (TraitKey, &[Type]),
        ty: &Type,
    ) -> Header {
        let mut header = key.map_or_else(Header::default, |key| self.header_of(key));
        self.evidence_of(bound, ty, &mut header);
        header
    }

    /// The evidence that `ty` implements the trait `tr` at the trait
    /// arguments `args` where the bounds of `header` are given: the bound
    /// of a variable; of a trait found by the value, that each part of the
    /// type has it; the impl written for the type's head (at those trait
    /// arguments), with the evidence of what its header asks at the type's
    /// arguments. What there is none for is in `header`: the needs of the
    /// variables that no bound gives, or that a part that is no variable
    /// lacks the trait, which ends the search.
    fn evidence_of(
        &self,
        (tr, args): (TraitKey, &[Type]),
        ty: &Type,
        header: &mut Header,
    ) -> Evidence {
        let by_value = Evidence::Structural { tr: tr.id };
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
        if let Some(var) = self.bound_var(&ty) {
            let mut found = self.bound_evidence(var, tr, args, std::slice::from_ref(&header.owner));
            if !has_dictionary(tr)
                && (found != Evidence::Missing || header.by_value.contains(&(var, tr)))
            {
                found = by_value;
            }
            if found == Evidence::Missing {
                let need = (raw_var(&ty).unwrap_or(var), tr, args.to_vec());
                if !header.unmet.contains(&need) {
                    header.unmet.push(need);
                }
            }
            return found;
        }
        let Some(head) = self.type_name_for_impl(&ty) else {
            return Evidence::Missing;
        };
        if self.by_structure(tr, head) {
            // (What json decodes is the decoder's to say.)
            if Self::is_decode(tr) {
                return by_value;
            }
            let mut walk = super::solve::Walk::default();
            if self.structure_gap(tr, &ty, &mut walk, 0).is_some() {
                return header.lacking(None);
            }
            for part in walk.open.iter().chain(&walk.written) {
                self.evidence_of((tr, &[]), part, header);
                if header.lacks.is_some() {
                    return Evidence::Missing;
                }
            }
            return by_value;
        }
        if !self.tables.trait_impl_set.contains(&(tr, head)) {
            return header.lacking(None);
        }
        if self.provided(tr, head) && args.is_empty() {
            return Evidence::Native {
                tr: tr.id,
                ty: head.id,
            };
        }
        let Some(key) = self.impl_at_every(tr, head, &ty, args) else {
            return header.lacking(None);
        };
        if !self.tables.impl_self_types.contains_key(&key) {
            return Evidence::Missing;
        }
        let at: Vec<Type> = args.iter().map(|arg| self.full_type(arg)).collect();
        match (header.way).enter(key, crate::evidence::IMPL_HEADER, at, ty.clone()) {
            Ok(()) => {}
            // (A trait found by the value holds of a type that holds
            // itself if its other parts have it.)
            Err(Some((Again::Same, ..))) if !has_dictionary(tr) => return by_value,
            Err(endless) => return header.lacking(endless),
        }
        let mapping = self.impl_vars_at(key, &ty, args);
        let mut subs = Vec::new();
        for pred in self.tables.impl_preds.get(&key).into_iter().flatten() {
            let Pred::Trait {
                tr, args, subject, ..
            } = pred
            else {
                continue;
            };
            let args: Vec<Type> = args.iter().map(|t| substitute_vars(t, &mapping)).collect();
            let subject = substitute_vars(subject, &mapping);
            let sub = self.evidence_of((*tr, &args), &subject, header);
            if header.lacks.is_some() {
                return Evidence::Missing;
            }
            if has_dictionary(*tr) {
                subs.push(sub);
            }
        }
        header.way.leave();
        Evidence::Impl {
            tr: tr.id,
            ty: head.id,
            args: key.2,
            subs,
            full: (!self.type_args_of(&ty).is_empty()).then(|| Box::new(ty)),
        }
    }

    /// The impl of `tr` for `head` that gives `ty` the trait at `args` at
    /// every type its variables stand for: an impl for `Box(Int)` is none
    /// for `Box(a)`, and `Conv(a) for Box(a)` is `Conv(Int)` of `Box(a)`
    /// only where `a` is Int. None where two might be it and neither is
    /// it for all.
    fn impl_at_every(
        &self,
        tr: TraitKey,
        head: TypeRef,
        ty: &Type,
        args: &[Type],
    ) -> Option<ImplKey> {
        let key = match self.has_instances(tr, head) {
            true => {
                let mut fitting = (self.impls_fitting(tr, head, Some(ty), args))
                    .into_iter()
                    .filter(|key| {
                        self.impl_instance(key).is_none_or(|instance| {
                            super::solve::match_one_way(&instance, ty, &mut HashMap::new())
                        })
                    });
                let key = fitting.next()?;
                if fitting.next().is_some() {
                    return None;
                }
                key
            }
            false => self.impl_for_use((tr, head), Some(ty), args, args)?,
        };
        let written = (self.tables.impl_trait_args.get(&key)).map_or(&[][..], |args| &args[..]);
        (args.is_empty()
            || (written.len() == args.len() && self.super_args_hold(key, ty, args, args, written)))
        .then_some(key)
    }

    /// The type `ty` as the evidence of an impl for it gives it in full:
    /// as the module's bodies leave it.
    fn full_type(&self, ty: &Type) -> Type {
        crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty))
    }

    /// Write the evidence of every place in `program` that passes some
    /// on (`Expr::ev`), the module's definitions being final in `env`.
    pub(super) fn write_evidence(&mut self, program: &mut Program, env: &TypeEnv) {
        // (A use of a definition of the module inside the group it is
        // checked in passes the evidence of its bounds from the user.)
        let tops: HashMap<Symbol, Vec<BoundKey>> = (program.decls.iter())
            .filter(|decl| matches!(decl, Decl::Fn(_) | Decl::Let { .. }))
            .flat_map(crate::parser::top_level_binders)
            .filter_map(|(name, _, _)| {
                let bounds = self.trait_bounds(&env.lookup(name)?.preds);
                (!bounds.is_empty()).then_some((name, bounds))
            })
            .collect();
        self.ev.tops = tops;
        self.settle_silent_numbers(program, env);
        if self.is_cell {
            self.refuse_cell_reads(program, env);
        }
        // (Without the bounds that are silent.)
        let tags: HashMap<Symbol, Span> = (program.decls.iter())
            .filter_map(|decl| match decl {
                Decl::Fn(f) => Some((f.name, f.body.span)),
                Decl::Let { pattern, value, .. } => match pattern.kind {
                    PatternKind::Ident(name) => Some((name, value.span)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let tops = std::mem::take(&mut self.ev.tops);
        self.ev.tops = (tops.into_iter())
            .map(|(name, bounds)| {
                let bounds = match tags.get(&name) {
                    Some(tag) => self.heard(*tag, bounds),
                    None => bounds,
                };
                (name, bounds)
            })
            .filter(|(_, bounds)| !bounds.is_empty())
            .collect();
        self.write_evidence_of(program, env);
        self.refuse_missing_evidence(program);
        // (Their places past the limit were clamped: the program does
        // not run. A definition refused for the 255 a function has is
        // not refused again.)
        for (tag, count) in self.ev.too_many_bounds.take() {
            if !self.refused_bodies.contains(&tag) {
                self.refuse_past_limit(count, DEFINITION_BOUNDS, tag);
            }
        }
    }

    /// Refuse an impl with no evidence of what its trait asks of it, in a
    /// module with no error: `validate_trait_impls` refused each it looked
    /// for and did not find, and none may reach the run time.
    fn refuse_missing_evidence(&mut self, program: &Program) {
        fn missing(ev: &Evidence) -> bool {
            match ev {
                Evidence::Missing => true,
                Evidence::Impl { subs, .. } => subs.iter().any(missing),
                Evidence::Super { of, .. } => missing(of),
                _ => false,
            }
        }
        if self.errors.iter().any(Diagnostic::is_error) {
            return;
        }
        for decl in &program.decls {
            let Decl::TraitImpl(ti) = decl else {
                continue;
            };
            let supers = (ti.evidence.supers.iter())
                .filter(|(sup, _)| crate::defs::has_dictionary(*sup))
                .map(|(_, ev)| ev);
            if supers.chain(&ti.evidence.wheres).any(missing) {
                let message = format!(
                    "the impl of '{}' does not have what the trait asks of its type and its \
                     trait arguments",
                    ti.trait_name
                );
                self.error(Code::MissingTraitImpl, message, ti.span);
            }
        }
    }

    /// `write_evidence`, the module's top-level bounds being known.
    fn write_evidence_of(&self, program: &mut Program, env: &TypeEnv) {
        use crate::evidence::{Layout, Shape};
        program.late_evidence = (self.ev.late.iter())
            .map(|(late, id)| (*late, self.ev_final(*id, &[])))
            .collect();
        let count = |n: usize| u16::try_from(n).unwrap_or(u16::MAX);
        let scheme = |n: usize| Shape {
            layout: Layout::Scheme,
            header: 0,
            own: count(n),
        };
        // (A `let` inside a body that the checker generalises over a
        // bound.)
        let mut owners: Vec<(Span, Shape)> = (self.ev.lets.iter())
            .map(|(tag, bounds)| (*tag, self.heard(*tag, bounds.clone()).len()))
            .filter(|(_, n)| *n > 0)
            .map(|(tag, n)| (tag, scheme(n)))
            .collect();
        let mut pattern_lets: Vec<(Span, Vec<u16>)> = Vec::new();
        for decl in &mut program.decls {
            match decl {
                Decl::Fn(f) => {
                    let tag = f.body.span;
                    let bounds = env
                        .lookup(f.name)
                        .map(|scheme| self.heard(tag, self.trait_bounds(&scheme.preds)))
                        .unwrap_or_default();
                    if !bounds.is_empty() {
                        owners.push((tag, scheme(bounds.len())));
                    }
                    self.evidence_in(&mut f.body, &mut Vec::new(), tag, bounds);
                }
                Decl::Let { pattern, value, .. } => {
                    let bounds = match &pattern.kind {
                        PatternKind::Ident(name) => env
                            .lookup(*name)
                            .map(|scheme| self.heard(value.span, self.trait_bounds(&scheme.preds)))
                            .unwrap_or_default(),
                        // (Each name of a pattern is general as its part
                        // is: the value's bounds are all the names'.)
                        _ => {
                            let mut bounds = Vec::new();
                            for (name, at) in pattern.binders() {
                                if let Some(scheme) = env.lookup(name) {
                                    let places = self.pattern_places(scheme, &mut bounds);
                                    if !places.is_empty() {
                                        pattern_lets.push((at, places));
                                    }
                                }
                            }
                            bounds
                        }
                    };
                    let tag = value.span;
                    if !bounds.is_empty() {
                        owners.push((tag, scheme(bounds.len())));
                    }
                    self.evidence_in(value, &mut Vec::new(), tag, bounds);
                }
                Decl::TraitImpl(ti) => {
                    if let (Some(target), Some(tr)) = (self.impl_target(ti), self.impl_trait(ti)) {
                        let args = (self.impl_args_keys.get(&ti.span).copied())
                            .unwrap_or_else(ImplArgs::none);
                        ti.args_key = args;
                        let key = (tr, target, args);
                        ti.shown_args = match self.tables.impl_trait_args.get(&key) {
                            Some(written) if !written.is_empty() => {
                                let shown: Vec<String> =
                                    written.iter().map(|arg| self.show_type(arg)).collect();
                                format!("({})", shown.join(", "))
                            }
                            _ => String::new(),
                        };
                        ti.instance = (self.tables.impl_self_types.get(&key))
                            .map(|ty| {
                                crate::types::canonical::canonicalize(
                                    &self.tables.resolver,
                                    &self.apply(ty),
                                )
                            })
                            .filter(|ty| match ty {
                                Type::Generic(_, args) => !args.is_empty(),
                                Type::Container(Container::List(_))
                                | Type::Container(Container::Map(..))
                                | Type::Container(Container::Tuple(_)) => true,
                                _ => false,
                            })
                            .filter(|ty| free_vars_in(ty).is_empty());
                        ti.evidence = self.impl_evidence(key);
                        // A method of a program trait's impl takes the
                        // impl's dictionary, then those of the bounds the
                        // trait declares for it.
                        if has_dictionary(tr) {
                            for method in &ti.methods {
                                let (header, own) = self.method_parts(key, method.name, true);
                                let shape = Shape {
                                    layout: Layout::ImplMethod,
                                    header: count(header),
                                    own: count(own),
                                };
                                owners.push((method.body.span, shape));
                            }
                        }
                    }
                    for method in &mut ti.methods {
                        let tag = method.body.span;
                        let bounds = self.ev.methods.get(&tag).cloned().unwrap_or_default();
                        self.evidence_in(&mut method.body, &mut Vec::new(), tag, bounds);
                    }
                }
                Decl::Trait(t) => {
                    let tr = self.own_trait(t.name);
                    let Some(info) = self.tables.traits.get(&tr) else {
                        continue;
                    };
                    let own_args: Vec<Type> =
                        info.param_var_ids.iter().map(|v| Type::Var(*v)).collect();
                    let wheres: Vec<BoundKey> = (self.param_wheres(tr).into_iter())
                        .map(|(i, bound, args)| (info.param_var_ids[i], bound, args))
                        .collect();
                    for method in t.methods.iter_mut().filter(|m| !m.is_signature_only) {
                        let mut bounds = vec![(info.self_var, tr, own_args.clone())];
                        let own = (info.method_bounds.get(&method.name))
                            .map(|preds| self.trait_bounds(preds))
                            .unwrap_or_default();
                        let shape = Shape {
                            layout: Layout::Default,
                            header: 0,
                            own: count(own.len()),
                        };
                        owners.push((method.body.span, shape));
                        bounds.extend(own);
                        bounds.extend(wheres.iter().cloned());
                        let tag = method.body.span;
                        self.evidence_in(&mut method.body, &mut Vec::new(), tag, bounds);
                    }
                }
                _ => {}
            }
        }
        program.dict_owners = owners;
        pattern_lets.extend(
            self.ev
                .pattern_lets
                .iter()
                .map(|(at, places)| (*at, places.clone())),
        );
        program.pattern_lets = pattern_lets;
    }

    /// The evidence of the use `expr` of the name `name`, a definition
    /// with bounds that owes none where it is used: a top-level
    /// definition of the module used in the group it is checked with (in
    /// its own body too), where it has one type. Each bound is the
    /// user's, as the definitions of a group share their variables (the
    /// bounds of the group are on each). (A `let`'s closure used inside
    /// itself is the closure, which has its dictionaries.)
    fn unowed_bounds(&self, expr: &Expr, name: Symbol, owners: &[Owner]) -> Option<Vec<Evidence>> {
        let Some(crate::defs::Res::Def(id)) = expr.res else {
            return None;
        };
        let def = self.def(id)?;
        if def.module != self.module
            || !matches!(
                def.kind,
                crate::defs::DefKind::Fn | crate::defs::DefKind::Let
            )
        {
            return None;
        }
        let bounds = self.ev.tops.get(&name)?;
        Some(
            (bounds.iter())
                .map(|(var, tr, args)| self.bound_evidence(*var, *tr, args, owners))
                .collect(),
        )
    }

    /// `write_evidence` for the body `expr` of a definition named `tag`
    /// with the bounds `bounds`, inside `owners`.
    fn evidence_in(
        &self,
        expr: &mut Expr,
        owners: &mut Vec<Owner>,
        tag: Span,
        bounds: Vec<BoundKey>,
    ) {
        if bounds.len() > DEFINITION_BOUNDS.1 {
            self.ev
                .too_many_bounds
                .borrow_mut()
                .push((tag, bounds.len()));
        }
        let owns = !bounds.is_empty();
        if owns {
            owners.push(Owner { tag, bounds });
        }
        self.evidence_walk(expr, owners);
        if owns {
            owners.pop();
        }
    }

    /// `bounds`, the bounds of the definition named `tag`, without
    /// those that are silent (`Ledger::silent`).
    fn heard(&self, tag: Span, bounds: Vec<BoundKey>) -> Vec<BoundKey> {
        match self.ev.silent.get(&tag) {
            Some(mask) => (bounds.into_iter().zip(mask))
                .filter(|(_, silent)| !**silent)
                .map(|(bound, _)| bound)
                .collect(),
            None => bounds,
        }
    }

    /// Whether the node `id` that a use of the definition `res` owes is
    /// for a bound of it that is silent: the use passes nothing for it.
    fn silent_at_use(&self, res: Option<crate::defs::Res>, id: EvId) -> bool {
        let Some(var) = self.ev.number_vars.get(&id) else {
            return false;
        };
        match res {
            Some(crate::defs::Res::Def(def)) => {
                (self.tables.silent_numbers.get(&def)).is_some_and(|silent| silent.contains(var))
            }
            // (A `let` inside the body: its variables are its own.)
            Some(crate::defs::Res::Local) => self.ev.silent_locals.contains(var),
            _ => false,
        }
    }

    /// The bounds of `preds` that pass a dictionary ([`trait_bounds`]),
    /// each with the variable the predicate writes (`raw_var`).
    pub(super) fn bound_preds(&self, preds: &[Pred]) -> Vec<(BoundKey, Option<TyVar>)> {
        preds
            .iter()
            .filter(|pred| passes_dictionary(pred))
            .filter_map(|pred| match pred {
                Pred::Trait {
                    tr, args, subject, ..
                } => {
                    let var = self.bound_var(subject)?;
                    Some(((var, *tr, args.clone()), raw_var(subject)))
                }
                _ => None,
            })
            .collect()
    }

    /// Decide which `Number` bounds of the module's top-level functions
    /// and `let`s are silent: those no code reads the dictionary of. The
    /// operators find their impl by the values, so a body that only
    /// does arithmetic at a variable needs no dictionary for it; one
    /// that calls `from_int` on it, or hands the bound on to a use that
    /// reads it (`list.sum`, a method, an impl's header, a definition
    /// whose bound is not silent), does. A use of another top-level
    /// definition of the module reads the bound if that definition's
    /// does: the least answer that holds for every group that refers to
    /// itself. A silent bound is in no definition's dictionaries and no
    /// use passes it: `Ledger::silent` for this module's code, and
    /// `Tables::silent_numbers` for every module and REPL input after.
    ///
    /// An impl of a trait found by the value (`Display`) is run with the
    /// value alone, so a `Number` bound of its header must be silent:
    /// one its methods read is refused here.
    fn settle_silent_numbers(&mut self, program: &mut Program, env: &TypeEnv) {
        let Some(defs) = self.defs.clone() else {
            return;
        };
        // The top-level functions and `let`s with a `Number` bound.
        struct Candidate {
            id: crate::defs::DefId,
            tag: Span,
            bounds: Vec<(BoundKey, Option<TyVar>)>,
        }
        let own: Vec<crate::defs::DefId> = defs.of_module(self.module).to_vec();
        let mut candidates: Vec<Candidate> = Vec::new();
        for decl in &program.decls {
            let (name, tag, kind) = match decl {
                Decl::Fn(f) => (f.name, f.body.span, crate::defs::DefKind::Fn),
                Decl::Let { pattern, value, .. } => match pattern.kind {
                    PatternKind::Ident(name) => (name, value.span, crate::defs::DefKind::Let),
                    _ => continue,
                },
                _ => continue,
            };
            let Some(scheme) = env.lookup(name) else {
                continue;
            };
            let bounds = self.bound_preds(&scheme.preds);
            if !bounds.iter().any(|((_, tr, _), _)| tr.is_builtin("Number")) {
                continue;
            }
            let Some(&id) = own.iter().find(|id| {
                let def = defs.get(**id);
                def.name == name && def.kind == kind
            }) else {
                continue;
            };
            candidates.push(Candidate { id, tag, bounds });
        }
        // The value-driven impls' methods with a `Number` bound.
        let mut value_methods: Vec<(Span, Span, Vec<BoundKey>, TraitKey)> = Vec::new();
        for decl in &program.decls {
            let Decl::TraitImpl(ti) = decl else {
                continue;
            };
            let Some(tr) = self.impl_trait(ti).filter(|tr| !has_dictionary(*tr)) else {
                continue;
            };
            for method in &ti.methods {
                let bounds = self.ev.methods.get(&method.body.span).cloned();
                if let Some(bounds) =
                    bounds.filter(|b| b.iter().any(|(_, tr, _)| tr.is_builtin("Number")))
                {
                    value_methods.push((ti.span, method.body.span, bounds, tr));
                }
            }
        }
        if candidates.is_empty() && value_methods.is_empty() && self.ev.let_vars.is_empty() {
            return;
        }
        let local: HashMap<crate::defs::DefId, Vec<Option<TyVar>>> = (candidates.iter())
            .map(|c| (c.id, c.bounds.iter().map(|(_, raw)| *raw).collect()))
            .collect();
        // What each use of a bound asks: by the definition's span and the
        // bound's place.
        let mut needs: Vec<(Span, u16, Need)> = Vec::new();
        for decl in &mut program.decls {
            let (tag, body) = match decl {
                Decl::Fn(f) => (f.body.span, &mut f.body),
                Decl::Let { value, .. } => (value.span, value),
                Decl::TraitImpl(ti) => {
                    for method in &mut ti.methods {
                        let tag = method.body.span;
                        let bounds = (value_methods.iter().find(|(_, at, _, _)| *at == tag))
                            .map(|(_, _, bounds, _)| bounds.clone())
                            .or_else(|| self.ev.methods.get(&tag).cloned())
                            .unwrap_or_default();
                        let mut owners: Vec<Owner> = (!bounds.is_empty())
                            .then_some(Owner { tag, bounds })
                            .into_iter()
                            .collect();
                        self.needs_walk(&mut method.body, &mut owners, &local, &mut needs);
                    }
                    continue;
                }
                _ => continue,
            };
            // (A definition with no Number bound is walked for the
            // `let`s inside it.)
            let mut owners: Vec<Owner> = (candidates.iter().find(|c| c.tag == tag))
                .map(|c| Owner {
                    tag,
                    bounds: c.bounds.iter().map(|(b, _)| b.clone()).collect(),
                })
                .into_iter()
                .collect();
            self.needs_walk(body, &mut owners, &local, &mut needs);
        }
        // The `let`s inside the bodies walked, with a Number bound: each
        // with its bounds and the variable each writes.
        let lets: Vec<(Span, Vec<(BoundKey, Option<TyVar>)>)> = (needs.iter())
            .filter(|(_, _, need)| matches!(need, Need::Walked))
            .filter_map(|(tag, _, _)| {
                let bounds = self.ev.lets.get(tag)?;
                let vars = self.ev.let_vars.get(tag)?;
                let both: Vec<(BoundKey, Option<TyVar>)> =
                    bounds.iter().cloned().zip(vars.iter().copied()).collect();
                (both.len() == bounds.len()
                    && both.iter().any(|((_, tr, _), _)| tr.is_builtin("Number")))
                .then_some((*tag, both))
            })
            .collect();
        let local_vars: std::collections::HashSet<TyVar> = (lets.iter())
            .flat_map(|(_, bounds)| bounds.iter().filter_map(|(_, raw)| *raw))
            .collect();
        // The bounds read, the least that holds.
        let mut read: std::collections::HashSet<(Option<crate::defs::DefId>, TyVar)> =
            std::collections::HashSet::new();
        let reads = |read: &std::collections::HashSet<(Option<crate::defs::DefId>, TyVar)>,
                     tag: Span,
                     k: usize| {
            (needs.iter())
                .filter(|(at, place, _)| *at == tag && usize::from(*place) == k)
                .any(|(_, _, need)| match need {
                    Need::Always => true,
                    Need::If(def, var) => read.contains(&(Some(*def), *var)),
                    // (A `let` that was not walked keeps its bounds.)
                    Need::IfLocal(var) => !local_vars.contains(var) || read.contains(&(None, *var)),
                    Need::Walked => false,
                })
        };
        let owners_all: Vec<(
            Option<crate::defs::DefId>,
            Span,
            Vec<(BoundKey, Option<TyVar>)>,
        )> = (candidates.iter())
            .map(|c| (Some(c.id), c.tag, c.bounds.clone()))
            .chain(
                lets.iter()
                    .map(|(tag, bounds)| (None, *tag, bounds.clone())),
            )
            .collect();
        loop {
            let mut changed = false;
            for (id, tag, bounds) in &owners_all {
                for (k, ((_, tr, _), raw)) in bounds.iter().enumerate() {
                    let Some(raw) = raw else {
                        continue;
                    };
                    if tr.is_builtin("Number")
                        && !read.contains(&(*id, *raw))
                        && reads(&read, *tag, k)
                    {
                        read.insert((*id, *raw));
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        for (tag, bounds) in &lets {
            let mask: Vec<bool> = (bounds.iter())
                .map(|((_, tr, _), raw)| {
                    tr.is_builtin("Number") && raw.is_some_and(|raw| !read.contains(&(None, raw)))
                })
                .collect();
            if mask.iter().any(|silent| *silent) {
                for ((_, raw), _) in bounds.iter().zip(&mask).filter(|(_, s)| **s) {
                    self.ev.silent_locals.extend(*raw);
                }
                self.ev.silent.insert(*tag, mask);
            }
        }
        for c in &candidates {
            let mask: Vec<bool> = (c.bounds.iter())
                .map(|((_, tr, _), raw)| {
                    tr.is_builtin("Number")
                        && raw.is_some_and(|raw| !read.contains(&(Some(c.id), raw)))
                })
                .collect();
            let silent: Vec<TyVar> = (c.bounds.iter().zip(&mask))
                .filter(|(_, silent)| **silent)
                .filter_map(|((_, raw), _)| *raw)
                .collect();
            if !silent.is_empty() {
                self.tables.silent_numbers.insert(c.id, silent);
                self.ev.silent.insert(c.tag, mask);
            }
        }
        // An impl found by the value whose methods read a `Number` bound.
        let mut refused: Vec<(Span, TraitKey)> = Vec::new();
        for (at, tag, bounds, tr) in &value_methods {
            let reads_number = (bounds.iter().enumerate())
                .any(|(k, (_, t, _))| t.is_builtin("Number") && reads(&read, *tag, k));
            if reads_number && !refused.iter().any(|(span, _)| span == at) {
                refused.push((*at, *tr));
            }
        }
        for (at, tr) in refused {
            let shown = self.show_trait(tr);
            self.error_help(
                Code::InvalidTraitImpl,
                (
                    format!(
                        "an impl of '{shown}' runs with the value alone, so it cannot make a \
                         number of its type's variable (`from_int`, or a call that uses it, such \
                         as `{}`)",
                        self.written_builtin("list.sum")
                    ),
                    Some(
                        "compute the number before, in a function bounded by Number, and keep \
                         it in the value"
                            .to_string(),
                    ),
                ),
                at,
            );
        }
    }

    /// Refuse each call in a REPL entry's statements that reads a
    /// dictionary of the bounds the entry's function is general in: the
    /// REPL runs the entry with none (`list.sum([])`, `s([])`, `f()` of
    /// an earlier `let f = { -> list.sum([]) }`), as `main` of a file
    /// would be refused. A function only named as a value (`greet2`,
    /// `Some(greet2)`) is shown as it is, and asks nothing.
    fn refuse_cell_reads(&mut self, program: &mut Program, env: &TypeEnv) {
        let mut found: Vec<(Span, String, TraitKey, Vec<Type>)> = Vec::new();
        for decl in &mut program.decls {
            let Decl::Fn(f) = decl else {
                continue;
            };
            if !crate::program::is_cell_name(&resolve(f.name)) {
                continue;
            }
            let tag = f.body.span;
            let bounds = env
                .lookup(f.name)
                .map(|scheme| self.heard(tag, self.trait_bounds(&scheme.preds)))
                .unwrap_or_default();
            if bounds.is_empty() {
                continue;
            }
            let mut owners = vec![Owner {
                tag,
                bounds: bounds.clone(),
            }];
            let mut reads = Vec::new();
            self.cell_walk(&mut f.body, &mut owners, false, tag, &mut reads);
            for (span, name, k) in reads {
                if let Some((_, tr, args)) = bounds.get(usize::from(k)) {
                    found.push((span, name, *tr, args.clone()));
                }
            }
        }
        found.sort_by_key(|(span, ..)| span.start);
        found.dedup_by_key(|(span, ..)| *span);
        for (span, name, tr, args) in found {
            let bound = self.show_bound(tr, &args);
            self.run_refusals.push(
                Diagnostic::error(
                    Code::AmbiguousType,
                    span,
                    format!("cannot infer the type this use of '{name}' needs to implement trait '{bound}'"),
                )
                .with_help("annotate the value it is given"),
            );
        }
    }

    /// The uses in `expr` that call something with a dictionary of a
    /// bound of the entry's function `cell` (`refuse_cell_reads`): each
    /// with its name and the bound's place. `called`: `expr` is called.
    fn cell_walk(
        &self,
        expr: &mut Expr,
        owners: &mut Vec<Owner>,
        called: bool,
        cell: Span,
        out: &mut Vec<(Span, String, u16)>,
    ) {
        let span = expr.span;
        let name = match &expr.kind {
            ExprKind::Ident(name) => Some(resolve(*name).to_string()),
            ExprKind::FieldAccess(on, field, _) => Some(match &on.kind {
                ExprKind::Ident(module) => format!("{}.{}", resolve(*module), resolve(*field)),
                _ => resolve(*field).to_string(),
            }),
            _ => None,
        };
        if called && let Some(name) = name {
            let mut evs: Vec<Evidence> = Vec::new();
            if matches!(expr.kind, ExprKind::FieldAccess(..))
                && let Some((recv, own)) = self.ev.calls.get(&span)
            {
                evs.push(self.ev_final(*recv, owners));
                evs.extend(own.iter().map(|k| self.ev_final(*k, owners)));
            } else if let Some(ids) = self.ev.refs.get(&span) {
                evs.extend(
                    (ids.iter())
                        .filter(|k| !self.silent_at_use(expr.res, **k))
                        .map(|k| self.ev_final(*k, owners)),
                );
            }
            let mut params = Vec::new();
            for ev in &evs {
                params_in(ev, &mut params);
            }
            out.extend(
                (params.into_iter())
                    .filter(|(owner, _)| *owner == cell)
                    .map(|(_, k)| (span, name.clone(), k)),
            );
        }
        match &mut expr.kind {
            ExprKind::Call(callee, args) => {
                self.cell_walk(callee, owners, true, cell, out);
                for arg in args {
                    self.cell_walk(arg, owners, false, cell, out);
                }
            }
            ExprKind::Pipe(value, then) => {
                self.cell_walk(value, owners, false, cell, out);
                let call = matches!(then.kind, ExprKind::Call(..));
                self.cell_walk(then, owners, !call, cell, out);
            }
            ExprKind::Block(stmts) => {
                for stmt in stmts {
                    match stmt {
                        Stmt::Let { value, .. } => {
                            let tag = value.span;
                            let bounds = self.ev.lets.get(&tag).cloned().unwrap_or_default();
                            let bounds = self.heard(tag, bounds);
                            let owns = !bounds.is_empty();
                            if owns {
                                owners.push(Owner { tag, bounds });
                            }
                            self.cell_walk(value, owners, false, cell, out);
                            if owns {
                                owners.pop();
                            }
                        }
                        Stmt::When {
                            expr, else_body, ..
                        } => {
                            self.cell_walk(expr, owners, false, cell, out);
                            self.cell_walk(else_body, owners, false, cell, out);
                        }
                        Stmt::WhenBool {
                            condition,
                            else_body,
                        } => {
                            self.cell_walk(condition, owners, false, cell, out);
                            self.cell_walk(else_body, owners, false, cell, out);
                        }
                        Stmt::Expr(e) => self.cell_walk(e, owners, false, cell, out),
                    }
                }
            }
            _ => expr.for_each_child_mut(|child| self.cell_walk(child, owners, false, cell, out)),
        }
    }

    /// What the body `expr` asks of the bounds of the definitions it is
    /// in (`owners`, innermost last), for `settle_silent_numbers`: each
    /// bound a use reads the dictionary of, at once or if a top-level
    /// definition of the module (`local`, with the variable of each of
    /// its bounds) reads its own.
    fn needs_walk(
        &self,
        expr: &mut Expr,
        owners: &mut Vec<Owner>,
        local: &HashMap<crate::defs::DefId, Vec<Option<TyVar>>>,
        out: &mut Vec<(Span, u16, Need)>,
    ) {
        let span = expr.span;
        let mut note = |ev: &Evidence, need: Need| {
            let mut params = Vec::new();
            params_in(ev, &mut params);
            out.extend(params.into_iter().map(|(owner, k)| (owner, k, need)));
        };
        let callee = match expr.res {
            Some(crate::defs::Res::Def(def)) => Some(def),
            _ => None,
        };
        let a_local = matches!(expr.res, Some(crate::defs::Res::Local));
        // What a use of the definition `callee` asks with the evidence
        // `ev` of its bound written `var` (if it is a `Number` bound).
        let need_of = |var: Option<TyVar>| -> Option<Need> {
            if a_local && let Some(var) = var {
                return Some(Need::IfLocal(var));
            }
            match (callee, var) {
                (Some(def), Some(var)) if local.contains_key(&def) => Some(Need::If(def, var)),
                (Some(def), Some(var)) => match self.tables.silent_numbers.get(&def) {
                    Some(silent) if silent.contains(&var) => None,
                    _ => Some(Need::Always),
                },
                _ => Some(Need::Always),
            }
        };
        if matches!(expr.kind, ExprKind::FieldAccess(..))
            && let Some((recv, own)) = self.ev.calls.get(&span)
        {
            note(&self.ev_final(*recv, owners), Need::Always);
            for k in own {
                note(&self.ev_final(*k, owners), Need::Always);
            }
        } else if matches!(expr.kind, ExprKind::Ident(_) | ExprKind::FieldAccess(..))
            && let Some(ids) = self.ev.refs.get(&span)
        {
            for id in ids {
                let var = self.ev.number_vars.get(id).copied();
                if let Some(need) = need_of(var) {
                    note(&self.ev_final(*id, owners), need);
                }
            }
        } else if let ExprKind::Ident(name) = expr.kind
            && let Some(bounds) = self.unowed_bounds(expr, name, owners)
        {
            // (A use inside its own group: the callee's bounds in order.)
            let vars = callee.and_then(|def| local.get(&def));
            for (k, ev) in bounds.iter().enumerate() {
                let var = vars.and_then(|vars| vars.get(k).copied().flatten());
                let number = (self.ev.tops.get(&name))
                    .and_then(|tops| tops.get(k))
                    .is_some_and(|(_, tr, _)| tr.is_builtin("Number"));
                if let Some(need) = need_of(var.filter(|_| number)) {
                    note(ev, need);
                }
            }
        }
        if let ExprKind::Block(stmts) = &mut expr.kind {
            for stmt in stmts {
                match stmt {
                    Stmt::Let { value, .. } => {
                        let tag = value.span;
                        let bounds = self.ev.lets.get(&tag).cloned().unwrap_or_default();
                        let owns = !bounds.is_empty();
                        if owns {
                            owners.push(Owner { tag, bounds });
                            // (Its own bounds are decided with the rest.)
                            out.push((tag, u16::MAX, Need::Walked));
                        }
                        self.needs_walk(value, owners, local, out);
                        if owns {
                            owners.pop();
                        }
                    }
                    Stmt::When {
                        expr, else_body, ..
                    } => {
                        self.needs_walk(expr, owners, local, out);
                        self.needs_walk(else_body, owners, local, out);
                    }
                    Stmt::WhenBool {
                        condition,
                        else_body,
                    } => {
                        self.needs_walk(condition, owners, local, out);
                        self.needs_walk(else_body, owners, local, out);
                    }
                    Stmt::Expr(e) => self.needs_walk(e, owners, local, out),
                }
            }
            return;
        }
        expr.for_each_child_mut(|child| self.needs_walk(child, owners, local, out));
    }

    fn evidence_walk(&self, expr: &mut Expr, owners: &mut Vec<Owner>) {
        let span = expr.span;
        if matches!(expr.kind, ExprKind::FieldAccess(..))
            && let Some((recv, own)) = self.ev.calls.get(&span)
        {
            expr.ev = Some(Box::new(Site::Method {
                recv: self.ev_final(*recv, owners),
                own: own.iter().map(|k| self.ev_final(*k, owners)).collect(),
            }));
        } else if matches!(expr.kind, ExprKind::Ident(_) | ExprKind::FieldAccess(..))
            && let Some(ids) = self.ev.refs.get(&span)
        {
            // (A use whose bounds are all silent passes nothing: it has
            // no site, as a use of a definition with no bounds.)
            let evs: Vec<Evidence> = (ids.iter())
                .filter(|k| !self.silent_at_use(expr.res, **k))
                .map(|k| self.ev_final(*k, owners))
                .collect();
            if !evs.is_empty() {
                expr.ev = Some(Box::new(Site::Ref(evs)));
            }
        } else if let ExprKind::Ident(name) = expr.kind
            && let Some(bounds) = self.unowed_bounds(expr, name, owners)
        {
            expr.ev = Some(Box::new(Site::Ref(bounds)));
        }
        if let ExprKind::Block(stmts) = &mut expr.kind {
            for stmt in stmts {
                match stmt {
                    Stmt::Let { value, .. } => {
                        let tag = value.span;
                        let bounds = self.ev.lets.get(&tag).cloned().unwrap_or_default();
                        let bounds = self.heard(tag, bounds);
                        self.evidence_in(value, owners, tag, bounds);
                    }
                    Stmt::When {
                        expr, else_body, ..
                    } => {
                        self.evidence_walk(expr, owners);
                        self.evidence_walk(else_body, owners);
                    }
                    Stmt::WhenBool {
                        condition,
                        else_body,
                    } => {
                        self.evidence_walk(condition, owners);
                        self.evidence_walk(else_body, owners);
                    }
                    Stmt::Expr(e) => self.evidence_walk(e, owners),
                }
            }
            return;
        }
        expr.for_each_child_mut(|child| self.evidence_walk(child, owners));
    }
}

#[cfg(test)]
mod tests;
