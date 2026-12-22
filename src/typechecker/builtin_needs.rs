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
use crate::builtins::registry::decoding::Decoding;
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
    /// it is, if one is (not for a method the method calls in turn); with
    /// the methods the method passes the type through to the builtin, the
    /// first first (`B.hop` of a `B.rot` that calls it), which a note
    /// names.
    Check(BuiltinCheck, Type, Option<usize>, Option<Rc<Path>>),
    Via(ViaNeed),
}

/// The methods a check of a [`Leaf`] is passed through, the first first.
#[derive(Debug)]
pub(crate) struct Path {
    link: Symbol,
    len: usize,
    rest: Option<Rc<Path>>,
}

impl Path {
    /// `link`, then `rest`.
    fn before(link: Symbol, rest: Option<Rc<Path>>) -> Rc<Path> {
        let len = 1 + rest.as_ref().map_or(0, |rest| rest.len);
        Rc::new(Path { link, len, rest })
    }

    /// The methods of `path` in turn.
    fn links(mut path: Option<&Rc<Path>>) -> Vec<Symbol> {
        let mut out = Vec::new();
        while let Some(step) = path {
            out.push(step.link);
            path = step.rest.as_ref();
        }
        out
    }
}

/// How many methods `path` holds.
fn path_len(path: &Option<Rc<Path>>) -> usize {
    path.as_ref().map_or(0, |path| path.len)
}

/// Where a use's checks go: the types it gives, at their places, and the
/// function its caller called.
struct Placing {
    passer: Option<Symbol>,
    origin: Origin,
    places: Places,
    arguments: Arguments,
    /// Whether `origin` is the call of a method (the place of the type
    /// it gives `Self`), not an argument of a function's call.
    at_call: bool,
}

/// How many rounds of a method calling itself at other types one call of
/// it looks into: past them the call is refused (`gave_up_at`), as what
/// the rounds past them ask is not known.
const MAX_ROUNDS: usize = 1_500;

/// The limit `TypeChecker::leaves` gave up at.
#[derive(Clone, Copy, Debug)]
pub(crate) enum GaveUp {
    /// The rounds of a method calling itself (`MAX_ROUNDS`).
    Rounds,
    /// The types of all the calls one call makes
    /// ([`super::evidence::ASKED_TYPES`]): of a method that calls itself
    /// twice on a part of its type, at two types, each level doubles them.
    Types,
}

/// How many rounds of a method calling itself on ever larger receivers are
/// looked into past those that take each type through its parameters
/// (`receiver_grows`).
const RECEIVER_ROUNDS: usize = 4;

/// The keys `TypeChecker::leaves` keeps what it found by.
pub(crate) type LeafMemo = HashMap<(Symbol, u64), Vec<(TraitKey, Type, Type, Rc<Vec<Leaf>>)>>;

/// The rounds of a method calling itself at other types, its outer round
/// at `outer` in `TypeChecker::leaf_busy`. `parts` numbers the types the
/// rounds gave (`index`: by shape). `way`: for each round on the way to
/// the innermost, its `growth` and the types of the parts of the method's
/// type (its parameters and its result) the rounds up to it gave.
/// `sites` and `tuples`: what the need sites read, below. `looked`: each call of another
/// method looked into while the rounds go, by the method and the shape
/// of its types, with the growth at it. What either asks is in what the
/// outer round gathers: the rounds look into each once.
#[derive(Clone, Debug, Default)]
pub(crate) struct LeafRounds {
    pub(super) outer: usize,
    parts: Vec<Type>,
    index: HashMap<u64, Vec<usize>>,
    way: Vec<(usize, std::collections::HashSet<usize>)>,
    /// Each impl method (or default) the rounds reach, by its type: the
    /// sets of its type variables its need sites read together and its
    /// calls of itself that build a part of two others
    /// (`TypeChecker::sites_of`).
    entries: Vec<(Type, Sites)>,
    /// Each site's types as rounds gave them (by method, site, and the
    /// numbers of the types), with the least growth of the rounds there.
    tuples: HashMap<(usize, usize, Vec<usize>), usize>,
    /// Each round looked into (gathered, or its builds expanded), by the
    /// shape of its method type, with the least growth there: a round
    /// at one of them with as much growth or more asks nothing new.
    reached: HashMap<u64, Vec<(Type, usize)>>,
    /// How many rounds were looked into (`MAX_ROUNDS`).
    work: usize,
    looked: HashMap<(Symbol, u64), Vec<(TraitKey, Type, Type, usize)>>,
}

/// What `TypeChecker::sites_of` finds of a method calling itself.
#[derive(Clone, Debug, Default)]
pub(crate) struct Sites {
    /// The sets of type variables need sites read together, closed under
    /// the method's calls of itself that hand each type on to one part.
    sites: Vec<Vec<TyVar>>,
    /// The calls of itself that build a part of two or more others
    /// (`Pair(b, c)`): looked into from every round, also one that gives
    /// its sites nothing new, so no closed set needs to be wider than a
    /// site the program wrote.
    builds: Vec<(TraitKey, Symbol, Type, Type)>,
}

impl LeafRounds {
    /// The rounds of the method whose outer round, at the method type
    /// `first`, is `leaf_busy[outer]`.
    fn new(outer: usize, first: &Type) -> LeafRounds {
        let mut rounds = LeafRounds {
            outer,
            ..LeafRounds::default()
        };
        let ids = rounds.ids(first);
        rounds.way.push((0, ids.into_iter().collect()));
        (rounds.reached.entry(shape_hash(&[first])).or_default()).push((first.clone(), 0));
        rounds
    }

    /// The number of the type `ty`.
    fn id(&mut self, ty: &Type) -> usize {
        let hash = shape_hash(&[ty]);
        let known = (self.index.get(&hash).into_iter().flatten())
            .find(|id| same_shape(&[&self.parts[**id]], &[ty]))
            .copied();
        known.unwrap_or_else(|| {
            self.parts.push(ty.clone());
            let id = self.parts.len() - 1;
            self.index.entry(hash).or_default().push(id);
            id
        })
    }

    /// Whether a round of the method `entries[entry]`, its type variables
    /// at the types `mapping`, `growth` rounds grown, gives some need
    /// site the types it reads in a way no round gave it with as little
    /// growth; kept.
    fn new_tuples(&mut self, entry: usize, mapping: &HashMap<TyVar, Type>, growth: usize) -> bool {
        let sites = std::mem::take(&mut self.entries[entry].1.sites);
        let mut new = false;
        for (k, site) in sites.iter().enumerate() {
            let ids: Vec<usize> = (site.iter())
                .map(|v| {
                    let ty = mapping.get(v).cloned().unwrap_or(Type::Var(*v));
                    self.id(&ty)
                })
                .collect();
            let least = self.tuples.entry((entry, k, ids)).or_insert(usize::MAX);
            if growth < *least {
                *least = growth;
                new = true;
            }
        }
        self.entries[entry].1.sites = sites;
        new
    }

    /// The numbers of the types of the parts of `method_ty`.
    fn ids(&mut self, method_ty: &Type) -> Vec<usize> {
        parts(method_ty).iter().map(|part| self.id(part)).collect()
    }

    /// The growth of the rounds on the way to the innermost.
    fn growth(&self) -> usize {
        self.way.last().map_or(0, |(growth, _)| *growth)
    }

    /// The growth of a round past the innermost that gives the parts the
    /// types `ids`: one more when it gives a type no round on the way gave.
    fn growth_of(&self, ids: &[usize]) -> usize {
        let Some((growth, seen)) = self.way.last() else {
            return 0;
        };
        growth + usize::from(ids.iter().any(|id| !seen.contains(id)))
    }
}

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

    /// The check of the need `index` of `var` of `body`, `check`, at a
    /// use that gives `var` the type `subject`, and the type it judges:
    /// the type the body gives the decoder, judged whole where it refuses
    /// it (the decoder's own refusal of it, which names the field); also
    /// where the type given alone has a decoder and the whole has none:
    /// `Option(t)` of `Option(Int)` is an Option in an Option. Else
    /// `check` of `subject`.
    fn judged_whole(
        &self,
        (var, body, index): (TyVar, Option<Symbol>, usize),
        check: BuiltinCheck,
        subject: Type,
        owners: &[crate::defs::ModuleId],
    ) -> (BuiltinCheck, Type) {
        match self.within_at(var, body, index, &subject) {
            Some(whole) if self.decodes_whole_refused(check, &whole, owners) => {
                (of_whole(check), whole)
            }
            // (An Option in an Option whatever else is open: `read(s,
            // Option(u))` where `read` decodes `Option(t)`.)
            _ => match self.within_given(var, body, index, &subject) {
                Some(whole) if super::builtin_checks::nests_option(&whole) => {
                    (of_whole(check), whole)
                }
                _ => (check, subject),
            },
        }
    }

    /// Whether the decoder of `check` refuses `ty`, given whole where a
    /// use gives a route its type (`Decoding::routed`).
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
        let ty = self.canonical(ty);
        let decoding = decoding.of_whole().routed();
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
            Type::Rigid(r) if self.hands_on_to_itself(r, &need, in_body, origin) => false,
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

    /// Whether the call `need`, in the body `in_body` on a value of the
    /// type of its annotation variable `r`, is a trait's default method
    /// calling itself on `self` (`Rot.rot(self, n - 1, b, a)`, a trait
    /// without parameters): it runs the same body at the same `Self`, so
    /// what it asks is what the body's own variables owe at the types it
    /// gives them, handed on as a function's call of itself hands them (a
    /// `Pred::Given` of each variable, `add_via_need`'s growth cut per
    /// part), once for the method, not in a round for each type each use
    /// gives (`leaves`). Owed so here.
    fn hands_on_to_itself(
        &mut self,
        r: RigidId,
        need: &ViaNeed,
        in_body: Option<Symbol>,
        origin: Origin,
    ) -> bool {
        let Some(info) = self.tables.traits.get(&need.tr) else {
            return false;
        };
        if !info.param_var_ids.is_empty()
            || in_body != Some(body_key(need.tr, "", need.method))
            || self.rigid_rep_var(r.var) != info.self_var
        {
            return false;
        }
        let Some((_, declared)) = info.methods.iter().find(|(name, _)| *name == need.method) else {
            return false;
        };
        let (declared, self_var) = (declared.clone(), info.self_var);
        let own = free_vars_in(&declared);
        let mut vars = own.clone();
        vars.push(self_var);
        let mut mapping: HashMap<TyVar, Type> = HashMap::new();
        match_type(&declared, &self.apply(&need.method_ty), &vars, &mut mapping);
        let itself = |checker: &Self, var: TyVar, ty: Option<&Type>| matches!(ty, Some(Type::Rigid(at)) if checker.rigid_rep_var(at.var) == var);
        // (On `self` itself, at a type for each of the method's variables.)
        if !itself(self, self_var, mapping.get(&self_var))
            || own.iter().any(|var| !mapping.contains_key(var))
        {
            return false;
        }
        // (One use: the types it gives the variables are read together.)
        self.uses += 1;
        let around = std::mem::replace(&mut self.use_id, self.uses);
        let body = std::mem::replace(&mut self.body_owner, in_body);
        for var in own {
            // (At itself too: what the body calls on it at the others is
            // handed on with them, `Dec.dec(d, b)` of `Dec.dec(d, a)`.)
            let subject = self.apply(&mapping[&var]);
            let given = Pred::Given {
                subject,
                given: var,
                written: None,
                passer: need.method,
                body: in_body,
                group: None,
            };
            let _ = self.want(given, origin);
        }
        self.body_owner = body;
        self.use_id = around;
        true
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
    /// grows when that type is larger, and not otherwise. The count only
    /// bounds the via needs; what their checks ask of the body's variables
    /// is gathered as those variables' own needs, at every depth
    /// (`owe_parts_quietly`). That ends: each part's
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
        // (The method of a `json.Decode` impl decoding its own variable,
        // `a.decode(value)`, asks what the impl's `where` clause asks of
        // it wherever the impl is used: nothing more to owe.)
        if Self::decode_impl_body(in_body)
            && Self::is_decode(need.tr)
            && need.method == intern("decode")
            && self.apply(&need.receiver) == Type::Rigid(r)
        {
            return false;
        }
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
        if within.is_none() && self.decoded_as_its_clause(in_body, &check) {
            return false;
        }
        let key = (self.rigid_rep_var(r.var), in_body);
        let need = super::builtin_checks::rerouted(check.unwritten(), Decoding::unrouted);
        let needs = self.builtin_needs.entry(key).or_default();
        if needs.contains(&need) {
            return false;
        }
        needs.push(need);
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
                if let Some(placing) = placing {
                    self.gave_up_at(placing.origin, link.unwrap_or(need.method));
                }
                let mut added = false;
                // (One refusal of a check at one place of types of one head,
                // `Refused::Via`: of a method calling itself at types that
                // grow, the shallowest.)
                let mut order: Vec<&Leaf> = leaves.iter().collect();
                order.sort_by_key(|leaf| match leaf {
                    Leaf::Check(_, ty, ..) => type_depth(&self.apply(ty)),
                    Leaf::Via(_) => 0,
                });
                for leaf in order {
                    match leaf {
                        Leaf::Check(check, ty, param, path) => match self.apply(ty) {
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
                                    let span = self.placed_at(&ty, *param, placing).0.span;
                                    let head = self.type_name_for_impl(&ty);
                                    let at = (span, Refused::Via(check.builtin(), head));
                                    if self.refused.contains(&at) {
                                        continue;
                                    }
                                    let errors = (self.errors.len(), self.refused.len());
                                    let path = Path::links(path.as_ref());
                                    self.check_placed(*check, &ty, *param, placing, (link, &path));
                                    // (Refused, also where the error of the place
                                    // said it already.)
                                    if (self.errors.len(), self.refused.len()) != errors {
                                        self.refused.insert(at);
                                    }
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
        let refused = self.refused.clone();
        let body = std::mem::replace(&mut self.body_owner, in_body);
        let placing = std::mem::replace(&mut self.placing_vias, true);
        self.check_builtin_argument(check, ty, (passer, &[]), owners, origin);
        self.placing_vias = placing;
        self.body_owner = body;
        self.errors.truncate(errors);
        self.refused = refused;
        if count(self) == before {
            return false;
        }
        self.grown_needs.extend(keys);
        true
    }

    /// Refuse the use at `origin` of the method `link` if `leaves` gave
    /// up since it was last asked: what is past its limit is not known.
    pub(super) fn gave_up_at(&mut self, origin: Origin, link: Symbol) {
        let Some(gave_up) = self.leaf_gave_up.take() else {
            return;
        };
        if self.gave_up_spans.contains(&origin.span) {
            return;
        }
        self.gave_up_spans.push(origin.span);
        let error = |message| Diagnostic::error(Code::Undecodable, origin.span, message);
        self.errors.push(match gave_up {
            GaveUp::Rounds => error(format!(
                "the check of what `{link}` gives builtins gave up after {} of the types it calls itself at",
                super::shape::thousands(MAX_ROUNDS)
            ))
            .with_help("call it at fewer types: each type it hands on to another parameter, or builds from its parameters' types, counts as one more"),
            GaveUp::Types => error(format!(
                "the check of what `{link}` gives builtins gave up on its type: {}",
                super::solve::TOO_DEEP
            )),
        });
    }

    /// Check `check` of the type `ty`, where the use `placing` gave it,
    /// naming the function the caller called, `link`, the method of the
    /// impl the call reaches, and `path`, the methods that one passes the
    /// type through.
    fn check_placed(
        &mut self,
        check: BuiltinCheck,
        ty: &Type,
        param: Option<usize>,
        placing: &Placing,
        (link, path): (Option<Symbol>, &[Symbol]),
    ) {
        let (origin, written) = self.placed_at(ty, param, placing);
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
        // (A round of methods that call each other, met again, is named
        // once: `B.hop`, `B.rot` of `B.hop`, `B.rot`, `B.hop`, `B.rot`.)
        let mut through: Vec<Symbol> = Vec::new();
        let steps = link.filter(|link| placing.passer != Some(*link));
        for step in steps.into_iter().chain(path.iter().copied()) {
            match through.iter().position(|seen| *seen == step) {
                Some(at) => through.truncate(at + 1),
                None => through.push(step),
            }
        }
        self.check_builtin_argument(check, ty, (placing.passer, &through), &[], origin);
    }

    /// Where the use `placing` gives the type `ty` of a check, with the
    /// alias it names it by: at the argument of the method's parameter
    /// `param` whose type it is, if the call is the method's own; else
    /// where a type argument gives it; else at the use.
    fn placed_at(
        &self,
        ty: &Type,
        param: Option<usize>,
        placing: &Placing,
    ) -> (Origin, Option<Symbol>) {
        // (At the argument of the method's parameter whose type it is,
        // if the call is the method's own; else where a type argument
        // gives it.)
        let argument = param.and_then(|param| placing.arguments.get(param).copied().flatten());
        // (A type made of one the call gives, `List(Meta)` of a function
        // that wraps the `Meta` it is given: where that one is given.)
        // (A type whose head no argument gives, a list the body makes of
        // what it is given: at the call of the method itself, where the
        // use is one, once.)
        let headed = matches!(ty, Type::Generic(..) | Type::Container(_));
        let given_head =
            (placing.places.iter()).any(|(given, ..)| same_head(&self.apply(given), ty));
        if argument.is_none() && headed && !given_head && placing.at_call {
            return (placing.origin, None);
        }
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
        argument.unwrap_or((placing.origin, None))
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
        // (A call whose rounds the check gave up on gives up again.)
        if let Some((gave_up, ..)) = (self.leaf_given_up.iter())
            .find(|(_, t, r, ty)| *t == tr && same_shape(&[r, ty], &[&receiver, &method_ty]))
        {
            self.leaf_gave_up = Some(*gave_up);
            return Rc::new(Vec::new());
        }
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
        if self.leaf_busy.is_empty() {
            self.leaf_types = 0;
        }
        self.leaf_types += type_size(&method_ty);
        if self.leaf_types > super::evidence::ASKED_TYPES {
            self.leaf_low = 0;
            self.leaf_gave_up = Some(GaveUp::Types);
            return Rc::new(Vec::new());
        }
        // A method that calls itself on the same types: what it asks is
        // what the outer call gathers. One that calls itself at other
        // types asks at new types each round: a default method's
        // `Nest.nest(self, [x], n - 1)` wraps its type in a list,
        // `Rot.rot(self, n - 1, b, c, a)` hands each type on to the
        // parameter before it. The rounds the outer one calls are each
        // looked into; a round past them is looked into while it gives
        // some need site of the method the types it reads in a way no
        // round gave them (`sites_of`, `LeafRounds::new_tuples`). A
        // type that only moves between parameters, or a type made of the
        // ones the rounds gave, is followed to the end, and at most two
        // rounds on the way may bring a type no round before them gave
        // (`growth`): past them, what it asks is what the rounds before
        // it gather. Another method the rounds call is looked into once
        // (`looked_into`).
        let outer = (self.leaf_busy.iter())
            .position(|(t, m, r, _)| *t == tr && *m == method && same_shape(&[r], &[&receiver]));
        // (Below the outer round, `reached` holds each round on the way.)
        let followed =
            outer.is_some_and(|outer| self.leaf_seen.iter().any(|rounds| rounds.outer == outer));
        if !followed
            && (self.leaf_busy.iter()).any(|(t, m, r, ty)| {
                *t == tr && *m == method && same_shape(&[r, ty], &[&receiver, &method_ty])
            })
        {
            return Rc::new(Vec::new());
        }
        // (A method that calls itself on receivers that grow each round
        // is never on the receiver of a round before.)
        if outer.is_none() && self.receiver_grows(tr, method, &receiver, &method_ty) {
            self.leaf_low = 0;
            return Rc::new(Vec::new());
        }
        let mut round_of = None;
        if let Some(outer) = outer {
            if !self.leaf_seen.iter().any(|rounds| rounds.outer == outer) {
                let rounds = self.leaf_rounds(outer);
                self.leaf_seen.push(rounds);
            }
            // (Each round the outer one calls is looked into, as each
            // was before the rounds were followed further.)
            let reached = self.reached_entry(outer, tr, &receiver, method, &method_ty);
            let rounds = (self.leaf_seen.iter_mut())
                .find(|rounds| rounds.outer == outer)
                .expect("made above");
            let first_round = rounds.way.len() == 1;
            let ids = rounds.ids(&method_ty);
            let growth = rounds.growth_of(&ids);
            let new = (reached.as_ref())
                .is_some_and(|(entry, mapping)| rounds.new_tuples(*entry, mapping, growth));
            let mut seen =
                (rounds.way.last()).map_or_else(Default::default, |(_, seen)| seen.clone());
            seen.extend(ids);
            if !first_round && growth > 2 {
                self.leaf_low = self.leaf_low.min(outer);
                return Rc::new(Vec::new());
            }
            // (A round at a type looked into already, with as much growth
            // or more: what it asks is in what the outer round gathers.)
            let reached_at = rounds.reached.entry(shape_hash(&[&method_ty])).or_default();
            match (reached_at.iter_mut()).find(|(ty, _)| same_shape(&[ty], &[&method_ty])) {
                Some((_, least)) if *least <= growth => {
                    self.leaf_low = self.leaf_low.min(outer);
                    return Rc::new(Vec::new());
                }
                Some((_, least)) => *least = growth,
                None => reached_at.push((method_ty.clone(), growth)),
            }
            rounds.work += 1;
            if rounds.work > MAX_ROUNDS {
                self.leaf_low = self.leaf_low.min(outer);
                self.leaf_gave_up = Some(GaveUp::Rounds);
                return Rc::new(Vec::new());
            }
            if !first_round && !new {
                // (What its sites read is gathered: its calls that build
                // a part of others are looked into still.)
                self.leaf_low = self.leaf_low.min(outer);
                let Some((entry, mapping)) = reached else {
                    return Rc::new(Vec::new());
                };
                let builds = rounds.entries[entry].1.builds.clone();
                if builds.is_empty() {
                    return Rc::new(Vec::new());
                }
                rounds.way.push((growth, seen));
                self.leaf_busy
                    .push((tr, method, receiver.clone(), method_ty.clone()));
                let mut out = Vec::new();
                for (via_tr, via_method, on, at) in builds {
                    let via = ViaNeed {
                        tr: via_tr,
                        method: via_method,
                        receiver: self.apply(&substitute_vars(&on, &mapping)),
                        method_ty: self.apply(&substitute_vars(&at, &mapping)),
                    };
                    self.expand(via, &mut out);
                }
                self.leaf_busy.pop();
                if let Some(rounds) = self
                    .leaf_seen
                    .iter_mut()
                    .find(|rounds| rounds.outer == outer)
                {
                    rounds.way.pop();
                }
                return Rc::new(out);
            }
            let rounds = (self.leaf_seen.iter_mut())
                .find(|rounds| rounds.outer == outer)
                .expect("made above");
            rounds.way.push((growth, seen));
            round_of = Some(outer);
        } else if let Some(at) = self.looked_into(tr, method, &receiver, &method_ty) {
            self.leaf_low = self.leaf_low.min(at);
            return Rc::new(Vec::new());
        }
        // (What a round past the outer one gathers leaves out what the
        // rounds beside it gathered: kept only when no round below it
        // was cut so.)
        let index = self.leaf_busy.len();
        let low = std::mem::replace(&mut self.leaf_low, usize::MAX);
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
                        out.push(Leaf::Check(*check, self.apply(subject), param, None));
                    }
                    Pred::Given {
                        subject,
                        given: var,
                        body,
                        ..
                    } => {
                        let param = param_of(written.subject());
                        for (index, check) in
                            self.builtin_needs_of(*var, *body).into_iter().enumerate()
                        {
                            let subject = self.apply(subject);
                            // (An Option in an Option the type makes in the
                            // decoded type, `Box(t)` of a field `List(Option(a))`:
                            // judged whole, which names the field.)
                            let in_option = matches!(check, BuiltinCheck::Decodes { decoding, .. } if decoding.in_option);
                            let (check, subject) = match subject {
                                Type::Rigid(_) | Type::Var(_) => (check, subject),
                                _ if !in_option => (check, subject),
                                _ => {
                                    let owners = self.need_owners_of(*var, *body, index);
                                    let need = (*var, *body, index);
                                    self.judged_whole(need, check, subject, &owners)
                                }
                            };
                            out.push(Leaf::Check(check, subject, param, None));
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
            let depth = self.leaf_busy.len();
            let rounds = |rounds: &LeafRounds| rounds.outer >= depth && rounds.work > MAX_ROUNDS;
            let gave_up = match depth == 0 && self.leaf_types > super::evidence::ASKED_TYPES {
                true => Some(GaveUp::Types),
                false => (self.leaf_seen.iter().any(rounds)).then_some(GaveUp::Rounds),
            };
            // (Said of the use already, of its impls' headers.)
            let said =
                |many: &(TraitKey, Type)| many.0 == tr && same_shape(&[&many.1], &[&receiver]);
            if let Some(GaveUp::Types) = gave_up
                && self.headers_asking.many.iter().any(said)
            {
                self.leaf_gave_up = None;
            } else if let Some(gave_up) = gave_up {
                self.leaf_given_up
                    .push((gave_up, tr, receiver.clone(), method_ty.clone()));
            }
            self.leaf_seen.retain(|rounds| rounds.outer < depth);
            if outer.is_none() {
                let at = (method, shape_hash(&[&receiver, &method_ty]));
                for k in 0..self.leaf_seen.len() {
                    let growth = self.leaf_seen[k].growth();
                    (self.leaf_seen[k].looked.entry(at).or_default()).push((
                        tr,
                        receiver.clone(),
                        method_ty.clone(),
                        growth,
                    ));
                }
            }
        }
        // (Each once: methods that call each other give the same checks
        // many times over.)
        // (Of a check met on two ways, the shorter is the one a note
        // names: the rounds of methods that call each other meet it again
        // further in.)
        let mut leaves: Vec<Leaf> = Vec::with_capacity(out.len());
        for leaf in out {
            let known = leaves.iter_mut().find(|seen| match (&**seen, &leaf) {
                (Leaf::Check(a, x, p, _), Leaf::Check(b, y, q, _)) => a == b && x == y && p == q,
                (Leaf::Via(a), Leaf::Via(b)) => a == b,
                _ => false,
            });
            match (known, leaf) {
                (Some(Leaf::Check(.., held)), Leaf::Check(.., path))
                    if path_len(&path) < path_len(held) =>
                {
                    *held = path
                }
                (Some(_), _) => {}
                (None, leaf) => leaves.push(leaf),
            }
        }
        if let Some(outer) = round_of
            && let Some(rounds) = self
                .leaf_seen
                .iter_mut()
                .find(|rounds| rounds.outer == outer)
        {
            rounds.way.pop();
        }
        let out = Rc::new(leaves);
        let cut_below = self.leaf_low;
        self.leaf_low = low.min(cut_below);
        if cut_below >= index {
            (self.leaf_memo.entry(key).or_default()).push((tr, receiver, method_ty, out.clone()));
        }
        out
    }

    /// The rounds of the method whose outer round is `leaf_busy[outer]`,
    /// with the need sites of its impl's method (or default) there.
    fn leaf_rounds(&mut self, outer: usize) -> LeafRounds {
        let (tr, method, receiver, method_ty) = self.leaf_busy[outer].clone();
        self.leaf_seen.push(LeafRounds::new(outer, &method_ty));
        if let Some((entry, mapping)) = self.reached_entry(outer, tr, &receiver, method, &method_ty)
        {
            let rounds = self.leaf_seen.last_mut().expect("pushed above");
            rounds.new_tuples(entry, &mapping, 0);
        }
        self.leaf_seen.pop().expect("pushed above")
    }

    /// The impl method (or default) a round of the method whose outer
    /// round is `leaf_busy[outer]` reaches at `method_ty`, as its number
    /// in the rounds' `entries` (its sites found the first time), with
    /// its type variables at the types of the round.
    fn reached_entry(
        &mut self,
        outer: usize,
        tr: TraitKey,
        receiver: &Type,
        method: Symbol,
        method_ty: &Type,
    ) -> Option<(usize, HashMap<TyVar, Type>)> {
        let entry = (self.reached_method(tr, receiver, method, method_ty))
            .filter(|entry| !entry.structural)?
            .clone();
        let scheme = self.method_scheme(&entry);
        let mut mapping: HashMap<TyVar, Type> = HashMap::new();
        match_type(&scheme.ty, method_ty, &scheme.vars, &mut mapping);
        let k = self
            .leaf_seen
            .iter()
            .position(|rounds| rounds.outer == outer)?;
        if let Some(at) = (self.leaf_seen[k].entries.iter()).position(|(ty, _)| *ty == scheme.ty) {
            return Some((at, mapping));
        }
        let sites = self.sites_of(tr, method, receiver, &scheme, &mapping);
        let entries = &mut self.leaf_seen[k].entries;
        entries.push((scheme.ty.clone(), sites));
        Some((entries.len() - 1, mapping))
    }

    /// The need sites of the method `scheme` of `tr` on `receiver`, its
    /// type variables at the outer round's types `mapping`: for each, the
    /// variables whose types it reads together. A site is a check of a
    /// type a builtin is given, a trait method called on a type, or a
    /// method of another impl the method calls (which reads what it is
    /// given). The method's calls of itself on `receiver` hand its types
    /// on: a set of variables a site reads, read one round later, is the
    /// set of the variables the call builds them of; each such set is a
    /// site too, so a round that gives every site what earlier rounds
    /// gave it leads only to rounds that do so too.
    fn sites_of(
        &self,
        tr: TraitKey,
        method: Symbol,
        receiver: &Type,
        scheme: &Scheme,
        mapping: &HashMap<TyVar, Type>,
    ) -> Sites {
        fn vars_of(types: &[&Type]) -> Vec<TyVar> {
            let mut vars: Vec<TyVar> = types.iter().flat_map(|ty| free_vars_in(ty)).collect();
            vars.sort();
            vars.dedup();
            vars
        }
        // (A body's variable at the type the method's use gives it.)
        let given: HashMap<TyVar, Type> = (scheme.preds.iter())
            .filter_map(|pred| match pred {
                Pred::Given { subject, given, .. } => {
                    Some((self.rigid_rep_var(*given), subject.clone()))
                }
                _ => None,
            })
            .collect();
        let mut sites: Vec<Vec<TyVar>> = Vec::new();
        let mut calls: Vec<HashMap<TyVar, Type>> = Vec::new();
        let mut vias: Vec<(TraitKey, Symbol, Type, Type)> = Vec::new();
        for pred in &scheme.preds {
            match pred {
                Pred::Builtin { subject, .. } => sites.push(vars_of(&[subject])),
                Pred::Given {
                    subject,
                    given: var,
                    body,
                    ..
                } => {
                    if !self.builtin_needs_of(*var, *body).is_empty() {
                        sites.push(vars_of(&[subject]));
                    }
                    for need in self.via_needs_of(*var, *body) {
                        let on = substitute_vars(&need.receiver, &given);
                        let at = substitute_vars(&need.method_ty, &given);
                        vias.push((need.tr, need.method, on, at));
                    }
                }
                Pred::Via {
                    tr,
                    method,
                    receiver,
                    method_ty,
                    ..
                } => vias.push((*tr, *method, receiver.clone(), method_ty.clone())),
                _ => {}
            }
        }
        // (A trait with parameters may reach another impl's method at
        // other trait arguments: such a call reads all it passes.)
        let plain = (self.tables.traits.get(&tr)).is_some_and(|info| info.param_var_ids.is_empty());
        let mut builds = Vec::new();
        for (via_tr, via_method, on, at) in &vias {
            let own = plain
                && *via_tr == tr
                && *via_method == method
                && same_shape(&[&self.apply(&substitute_vars(on, mapping))], &[receiver])
                && (self.reached_method(
                    tr,
                    receiver,
                    method,
                    &self.apply(&substitute_vars(at, mapping)),
                ))
                .is_some_and(|entry| self.method_scheme(entry).ty == scheme.ty);
            if !own {
                sites.push(vars_of(&[on, at]));
                continue;
            }
            let mut call: HashMap<TyVar, Type> = HashMap::new();
            match_type(&scheme.ty, at, &scheme.vars, &mut call);
            if call.values().any(|ty| free_vars_in(ty).len() > 1) {
                builds.push((*via_tr, *via_method, on.clone(), at.clone()));
            } else {
                calls.push(call);
            }
        }
        sites.retain(|site| !site.is_empty());
        sites.sort();
        sites.dedup();
        // (What each site reads one round later, to a fixed point; past
        // 256 sets, the whole type is the one site.)
        let mut k = 0;
        while k < sites.len() {
            for call in &calls {
                let earlier: Vec<Type> = (sites[k].iter())
                    .map(|v| call.get(v).cloned().unwrap_or(Type::Var(*v)))
                    .collect();
                let earlier = vars_of(&earlier.iter().collect::<Vec<_>>());
                if !earlier.is_empty() && !sites.contains(&earlier) {
                    sites.push(earlier);
                }
            }
            if sites.len() > 256 {
                return Sites {
                    sites: vec![free_vars_in(&scheme.ty)],
                    builds,
                };
            }
            k += 1;
        }
        Sites { sites, builds }
    }

    /// The outer round of a method calling itself, still going, in whose
    /// rounds the call of `method` of `tr` (not one of its rounds) on
    /// `receiver` at `method_ty` was looked into already, with as many
    /// rounds left to grow as it has now or more (the innermost such).
    fn looked_into(
        &self,
        tr: TraitKey,
        method: Symbol,
        receiver: &Type,
        method_ty: &Type,
    ) -> Option<usize> {
        let at = (method, shape_hash(&[receiver, method_ty]));
        (self.leaf_seen.iter().rev()).find_map(|rounds| {
            let looked = rounds.looked.get(&at)?;
            let now = rounds.growth();
            let found = looked.iter().any(|(t, r, ty, growth)| {
                *t == tr && *growth <= now && same_shape(&[r, ty], &[receiver, method_ty])
            });
            found.then_some(rounds.outer)
        })
    }

    /// Whether the calls being looked into have come to the impl of `tr`
    /// the call of `method` on `receiver` reaches at ever larger types,
    /// receiver and method both, for as many rounds as it takes a type
    /// that moves from one parameter to the next to have been at each, and
    /// [`RECEIVER_ROUNDS`] more: what it asks is what those rounds gather.
    /// (Of one impl: each impl on the way asks its own. Where the receiver
    /// shrinks the calls end.)
    fn receiver_grows(
        &self,
        tr: TraitKey,
        method: Symbol,
        receiver: &Type,
        method_ty: &Type,
    ) -> bool {
        let most = RECEIVER_ROUNDS + parts(method_ty).len();
        if (self.leaf_busy.iter())
            .filter(|(t, m, ..)| *t == tr && *m == method)
            .count()
            <= most
        {
            return false;
        }
        let reached = |receiver: &Type, method_ty: &Type| {
            (self.reached_method(tr, receiver, method, method_ty))
                .map(|entry| entry.method_type.clone())
        };
        let at = reached(receiver, method_ty);
        let mut rounds: Vec<([usize; 2], usize)> = Vec::new();
        let on_way = (self.leaf_busy.iter())
            .filter(|(t, m, r, ty)| *t == tr && *m == method && reached(r, ty) == at)
            .map(|(_, _, r, ty)| (r, ty));
        for (r, ty) in on_way.chain([(receiver, method_ty)]) {
            let sizes = [type_size(r), type_size(ty)];
            let rises = (rounds.iter())
                .filter(|(b, _)| *b != sizes && b[0] <= sizes[0] && b[1] <= sizes[1])
                .map(|(_, rises)| rises + 1)
                .max();
            rounds.push((sizes, rises.unwrap_or(0)));
        }
        rounds.last().is_some_and(|(_, rises)| *rises > most)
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
                // (The method of the type's impl, or its trait's default, a
                // note names on the way: `B.hop`.)
                let link = (self.type_name_for_impl(&receiver))
                    .map(|head| intern(&format!("{head}.{}", via.method)));
                out.extend(leaves.iter().map(|leaf| match leaf {
                    Leaf::Check(check, ty, _, path) => {
                        let path = match link {
                            Some(link) => Some(Path::before(link, path.clone())),
                            None => path.clone(),
                        };
                        Leaf::Check(*check, ty.clone(), None, path)
                    }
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
        match self.head(ty) {
            Type::Generic(name, args) if name.is_builtin(crate::defs::TYPE_OF) => {
                (args.first()).is_some_and(|arg| matches!(self.head(arg), Type::Var(_)))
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
        match self.head(ty) {
            Type::Var(_) => true,
            Type::Fun(params, ret) => {
                params.iter().any(|t| self.has_variable(t)) || self.has_variable(ret)
            }
            Type::Generic(_, ts) => ts.iter().any(|t| self.has_variable(t)),
            Type::Container(c) => c.parts().any(|t| self.has_variable(t)),
            _ => false,
        }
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
        self.settling = true;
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
                    let needs = self.builtin_needs_of(use_.given, use_.body);
                    for (index, check) in needs.into_iter().enumerate() {
                        // (With the way the callee's need takes on.)
                        let path = self.need_path(use_.given, use_.body, index);
                        let passer = super::builtin_checks::join_passer_path(use_.passer, &path);
                        let at = (use_.in_body, Some(passer), owners.as_slice());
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
                        self.gave_up_at(use_.origin, use_.passer);
                    }
                }
                // (What a method asks grew: what `leaves` kept is old.)
                if !self.grown_needs.is_empty() {
                    self.leaf_memo.clear();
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
                    let link = use_.passer.unwrap_or(use_.need.method);
                    self.gave_up_at(use_.origin, link);
                }
            }
            if !self.grown_needs.is_empty() {
                self.leaf_memo.clear();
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
                at_call: use_.body.is_some(),
            };
            for via in vias {
                self.apply_via(&via, use_.in_body, Some(&placing), Rc::from([]));
            }
        }
        self.place_vias();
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
                let (check, subject) = self.judged_whole(
                    (use_.given, use_.body, index),
                    check,
                    use_.subject.clone(),
                    &owners,
                );
                self.check_builtin_argument(check, &subject, passer, &owners, use_.origin);
            }
        }
    }

    /// Place the checks of the calls of trait methods on values of known
    /// types (`via_waiting`): what the method of each type's impl asks
    /// of the types the call gives it, each where the call gives it. An
    /// impl a check meets here owes nothing more (`placing_vias`).
    pub(super) fn place_vias(&mut self) {
        let placing = std::mem::replace(&mut self.placing_vias, true);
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
                if !asked {
                    continue;
                }
                let (tr, method) = (need.tr, need.method);
                if self
                    .leaves(tr, method, &receiver, &need.method_ty)
                    .is_empty()
                {
                    // (Empty because the check gave up: the call is refused.)
                    self.gave_up_at(use_.origin, use_.passer.unwrap_or(method));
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
                at_call: true,
            };
            self.apply_via(&use_.need, use_.in_body, Some(&placing), Rc::from([]));
        }
        self.placing_vias = placing;
    }

    /// The method `decode` of the written `json.Decode` impl that
    /// decodes `ty`, and the type a call `T.decode(value)` gives it
    /// there.
    fn decode_method_at(&self, ty: &Type) -> Option<(Type, &MethodEntry)> {
        let tr = TraitKey::builtin("Decode");
        let method = intern("decode");
        let info = self.tables.traits.get(&tr)?;
        let (_, declared) = info.methods.iter().find(|(name, _)| *name == method)?;
        let method_ty = substitute_vars(declared, &HashMap::from([(info.self_var, ty.clone())]));
        let entry =
            (self.reached_method(tr, ty, method, &method_ty)).filter(|entry| !entry.structural)?;
        Some((method_ty, entry))
    }

    /// What that method (`decode_method_at`) asks, those of its
    /// predicates `keep` keeps, at the types `ty` gives its variables.
    fn decode_method_preds(&self, ty: &Type, keep: impl Fn(&Pred) -> bool) -> Option<Vec<Pred>> {
        let (method_ty, entry) = self.decode_method_at(ty)?;
        let scheme = self.method_scheme(entry);
        let mut mapping: HashMap<TyVar, Type> = HashMap::new();
        match_type(&scheme.ty, &method_ty, &scheme.vars, &mut mapping);
        Some(
            (scheme.preds.iter())
                .filter(|pred| keep(pred))
                .map(|pred| pred.substitute(&mapping))
                .collect(),
        )
    }

    /// Owe, at `origin`, what the method `decode` of the written
    /// `json.Decode` impl that decodes `ty` asks of the types the impl
    /// is at, as a call `T.decode(value)` there owes it (`via_owed`):
    /// the checks of what its body gives decoders of its parameters
    /// (`toml.parse(s, a)`, `json.decode(value, Option(a))`). Each
    /// decoder that meets the type owes it, at every route, once there.
    pub(super) fn owe_decode_body(&mut self, ty: &Type, origin: Origin, passer: Option<Symbol>) {
        let owed = self.owed_decode_bodies.entry(origin.span).or_default();
        if self.placing_vias || owed.contains(ty) {
            return;
        }
        owed.push(ty.clone());
        // (What a method asks is known once the bodies are checked.)
        if self.settling && !self.decode_impl_asks_more(ty) {
            return;
        }
        // (While the bodies are checked: what a call `T.decode(value)`
        // here owes, what the impl's method asks beside its `where`
        // clause, which the walk judged, at the types `T` gives its
        // parameters: of an impl of this module its own `Pred::Given`s,
        // which a scope's end may make general, passed on to its uses; of
        // one of another module, the needs its module decided.)
        if !self.settling {
            let preds = self.decode_method_preds(ty, |pred| !matches!(pred, Pred::Trait { .. }));
            for pred in preds.into_iter().flatten() {
                self.want(pred, origin);
            }
            return;
        }
        // (Of a body's annotation variables: that body's, while it was
        // checked.)
        if !free_vars_in(ty).is_empty() || !super::inference::rigid_vars(ty).is_empty() {
            return;
        }
        let Some((method_ty, _)) = self.decode_method_at(ty) else {
            return;
        };
        let method = intern("decode");
        let need = ViaNeed {
            tr: TraitKey::builtin("Decode"),
            method,
            receiver: ty.clone(),
            method_ty,
        };
        // (The note names the impl's method, `W.decode`, after the
        // function that passes the type on, if one does.)
        let link = (self.type_name_for_impl(ty)).map(|head| intern(&format!("{head}.{method}")));
        let places = vec![(ty.clone(), origin, None)];
        let passer = passer.or(link);
        self.via_owed(need, passer, origin, (places, Vec::new()), self.body_owner);
    }

    /// Owe, at `origin`, of `ty`, a type of the body's annotation
    /// variables a written `json.Decode` impl decodes (`Box(a)` in a
    /// field), what the walk that met it does not judge of a type it does
    /// not know in full: the traits other than `json.Decode` its
    /// impl's `where` clause asks of its parts, and what its method asks
    /// (`owe_decode_body`).
    fn owe_decode_clause(&mut self, ty: &Type, origin: Origin, passer: Option<Symbol>) {
        let other_traits =
            |pred: &Pred| matches!(pred, Pred::Trait { tr, .. } if !Self::is_decode(*tr));
        let Some(preds) = self.decode_method_preds(ty, other_traits) else {
            return;
        };
        for pred in preds {
            self.want(pred, origin);
        }
        self.owe_decode_body(ty, origin, passer);
    }

    /// Whether `body` is the method of a written `json.Decode` impl.
    pub(super) fn decode_impl_body(body: Option<Symbol>) -> bool {
        let prefix = format!("{:?}/", TraitKey::builtin("Decode"));
        body.is_some_and(|body| {
            let body = resolve(body);
            body.starts_with(&prefix) && body.ends_with(".decode")
        })
    }

    /// Whether `check` is a json decoder's of a type as it is, not in an
    /// Option: what a `json.Decode` bound of the type asks too.
    fn decodes_as_json_bound(check: &BuiltinCheck) -> bool {
        matches!(check, BuiltinCheck::Decodes { decoding, .. }
            if decoding.family == crate::builtins::registry::decoding::Family::Json
                && !decoding.in_option)
    }

    /// Whether `check`, which the body `body` gives one of its variables
    /// as it is, asks only what the variable's `json.Decode` does: a json
    /// decoder's, not in an Option, in the method of a `json.Decode`
    /// impl, whose `where` clause asks that of the variable wherever the
    /// impl is used.
    pub(super) fn decoded_as_its_clause(&self, body: Option<Symbol>, check: &BuiltinCheck) -> bool {
        Self::decode_impl_body(body) && Self::decodes_as_json_bound(check)
    }
    /// Whether a written `json.Decode` impl has a `where` clause: only
    /// the method of one asks anything of the types its impl is at.
    pub(super) fn decode_impls_ask(&self) -> bool {
        let tr = TraitKey::builtin("Decode");
        (self.tables.impl_preds.iter()).any(|(key, preds)| key.0 == tr && !preds.is_empty())
    }

    /// Whether the written `json.Decode` impl that decodes `ty` asks of
    /// the types it is at more than a decoder's walk judges there (the
    /// walk judges a `where` clause's `json.Decode` at its part, the
    /// other traits of one only at a type known in full): another trait
    /// of its `where` clause, or, of its method, a decoder of another
    /// family, an Option it wraps a variable in, a type it builds of one
    /// (`G(a)`) or a method other than `decode` it calls on one. A
    /// method that only decodes its variables as json, `a.decode(value)`
    /// or `json.decode(value, List(a))`, asks what the clause does.
    fn decode_impl_asks_more(&self, ty: &Type) -> bool {
        let Some((_, entry)) = self.decode_method_at(ty) else {
            return false;
        };
        let method = intern("decode");
        (entry.preds.iter()).any(|pred| match pred {
            Pred::Trait { tr: bound, .. } => !Self::is_decode(*bound),
            Pred::Given { given, body, .. } => {
                let key = (self.rigid_rep_var(*given), *body);
                !(self.builtin_needs_of(*given, *body).iter()).all(Self::decodes_as_json_bound)
                    || self.tables.held_needs.contains_key(given)
                    || (self.via_needs.get(&key).into_iter().flatten())
                        .any(|need| !Self::is_decode(need.tr) || need.method != method)
            }
            _ => true,
        })
    }

    /// Owe, at `origin`, what the written `json.Decode` impls of the
    /// instances `met` (those a decoder's walk met, `met_by_impls`)
    /// ask: of an instance of the body's annotation variables, while the
    /// bodies are checked, the impl's `json.Decode` itself, which asks
    /// its `where` clause of them and what its method asks
    /// (`verify_trait_obligation`); of one known in full, what its
    /// method asks (`owe_decode_body`). (Neither of an instance a type
    /// variable is still open in, nor while checks are placed.)
    pub(super) fn owe_decode_bodies(
        &mut self,
        met: Vec<Type>,
        origin: Origin,
        passer: Option<Symbol>,
    ) {
        if self.placing_vias {
            return;
        }
        for ty in met {
            let ty = self.apply(&ty);
            if !free_vars_in(&ty).is_empty() || (self.settling && !self.decode_impl_asks_more(&ty))
            {
                continue;
            }
            match super::inference::rigid_vars(&ty).is_empty() {
                true => self.owe_decode_body(&ty, origin, passer),
                false if !self.settling => self.owe_decode_clause(&ty, origin, passer),
                false => {}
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
            let check = super::builtin_checks::rerouted(check, Decoding::routed);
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
        let message = self.not_decoding(&part, *head);
        let span = use_.origin.span;
        // (One error for one place: a bound the caller lacks there, `c` not
        // known to implement `json.Decode`, says it first.)
        if !self.refused.insert(self.refused_argument(span, &part))
            || (self.errors.iter()).any(|e| e.span == span && e.is_error())
        {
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
    /// annotation variable (`held_instance_in` of a caller's variable),
    /// also in a field: `Box(c)` of `Outer(c)` whose field is `b: Box(a)`.
    fn held_lacking(&self, ty: &Type) -> Option<Type> {
        let tr = TraitKey::builtin("Decode");
        let arena = &mut super::arena::Arena::default();
        let id = arena.intern(ty);
        let walk = &mut super::arena::WalkState::default();
        self.in_decoded(arena, id, walk, true, &mut |this, arena, id| {
            (arena.head_of(id)).filter(|head| this.has_instances(tr, *head))?;
            let ty = arena.to_type(id);
            (!super::inference::rigid_vars(&ty).is_empty() && !this.decode_impl_at(arena, id))
                .then_some(ty)
        })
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
/// `check`, a need of a type variable in a decoded type, as the decoder
/// judges the type whole (`Decoding::of_whole`), without the name a call
/// gives the type.
fn of_whole(check: BuiltinCheck) -> BuiltinCheck {
    match check {
        BuiltinCheck::Decodes {
            builtin, decoding, ..
        } => BuiltinCheck::Decodes {
            builtin,
            decoding: decoding.of_whole(),
            written: None,
        },
        other => other.unwritten(),
    }
}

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
pub(super) fn shape_hash(types: &[&Type]) -> u64 {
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
            Type::Rigid(r) => r.var.hash(h),
            // (With how many parts each has, and which container it is:
            // else `(List(Int), Int)` and `List((Int, Int))`, and all
            // such mixtures, have one hash.)
            Type::Generic(..) | Type::Fun(..) | Type::Container(_) => {
                match ty {
                    Type::Generic(name, _) => name.id.hash(h),
                    Type::Container(c) => c.head().hash(h),
                    _ => {}
                }
                ty.parts().count().hash(h);
                ty.parts().for_each(|t| walk(t, h, vars));
            }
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
pub(super) fn type_size(ty: &Type) -> usize {
    1 + ty.parts().map(type_size).sum::<usize>()
}

/// The parts of a method's type: its parameters and its result.
fn parts(ty: &Type) -> Vec<Type> {
    match ty {
        Type::Fun(params, ret) => params.iter().chain([&**ret]).cloned().collect(),
        ty => vec![ty.clone()],
    }
}

/// How deep a type is: 1 for a type of no parts, one more than its
/// deepest part for another.
fn type_depth(ty: &Type) -> usize {
    1 + match ty {
        // (A type constructor's arguments are not counted.)
        Type::Con(..) => 0,
        _ => ty.parts().map(type_depth).max().unwrap_or(0),
    }
}

/// Whether `a` and `b` are types of one head: `List(Int)` and
/// `List(Meta)`, `Box(a)` and `Box(Int)`.
fn same_head(a: &Type, b: &Type) -> bool {
    match (a, b) {
        (Type::Generic(x, _), Type::Generic(y, _)) => x == y,
        (Type::Container(x), Type::Container(y)) => {
            std::mem::discriminant(x) == std::mem::discriminant(y)
        }
        _ => false,
    }
}

/// Whether `part` is `ty` or a type `ty` is made of.
fn part_of(part: &Type, ty: &Type) -> bool {
    ty.any(&mut |t| t == part)
}

/// Whether `a` and `b` have one shape: equal, with their type variables
/// renamed one to one.
fn same_shape(a: &[&Type], b: &[&Type]) -> bool {
    fn walk(a: &Type, b: &Type, names: &mut Vec<(TyVar, TyVar)>) -> bool {
        match (a, b) {
            (Type::Var(x), Type::Var(y)) => match names.iter().find(|(p, q)| p == x || q == y) {
                Some((p, q)) => p == x && q == y,
                None => {
                    names.push((*x, *y));
                    true
                }
            },
            (x, y) => match x.zip_parts(y) {
                Some(mut pairs) => pairs.all(|(x, y)| walk(x, y, names)),
                None => x == y,
            },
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
