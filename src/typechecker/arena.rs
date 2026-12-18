//! The types the walks through a decoded type's fields meet, interned
//! ([`Arena`]): each type once, its parts by their ids, so a walk that
//! gives a type's fields its arguments does not copy, compare, hash or
//! count those arguments again at every instance. A type at its
//! arguments holds thousands of types where each level doubles them
//! (`T(Pair(a, a))`), and a decoded type holds thousands of instances:
//! by ids each instance costs the size of its fields as declared.
//!
//! What a walk asks of a type (its size and depth by the decoders' rule,
//! the part of it no decoder has, the record and enum types it holds) is
//! asked of each type once, from the answers of its parts.

use super::decodable::PAST_LIMIT;
use super::*;
use crate::builtins::registry::decoding::{
    ARGUMENT_DEPTH_LIMIT, ARGUMENT_SIZE_LIMIT, ByImpl, Family, Kind, Lack, Leaf, Typed, Types,
    Unfilled, named_leaf, shown_short,
};
use crate::defs::TypeId;
use crate::typeinfo::{FieldType, Fitted, Shaped};

/// A type in an [`Arena`]: two equal types have one id.
pub(crate) type Id = u32;

/// A trait a `where` clause of an impl asks, at its trait arguments,
/// of the part of a type its variable stands for ([`TypeChecker::asked_of`]).
pub(super) type Asked = (TraitKey, Vec<Type>, Id);

/// A type with its parts by their ids.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Node {
    Int,
    Float,
    Bool,
    String,
    Unit,
    Error,
    Never,
    Var(TyVar),
    /// (By its variable, as two annotation variables are told apart.)
    Rigid(TyVar),
    List(Id),
    Map(Id, Id),
    Set(Id),
    Channel(Id),
    Tuple(Box<[Id]>),
    /// (By its type's id, as two named types are told apart.)
    Generic(TypeId, Box<[Id]>),
    /// A function type, a type constructor variable applied, a type
    /// constructor: kept whole (`Arena::others`), none of the walks looks
    /// into one.
    Other(u32),
}

/// What a walk counts of a type, from its parts.
#[derive(Clone, Copy)]
struct Counts {
    /// How many types it holds, itself too (`decodable::size_of`), up to
    /// one past [`ARGUMENT_SIZE_LIMIT`].
    size: usize,
    /// How deep it is (`decodable::depth_of`).
    depth: usize,
    /// Whether it holds `Type::Error` (`Type::holds_error`).
    error: bool,
    /// Whether it is made of containers and primitive types alone.
    plain: bool,
    /// Whether it holds a type variable (`free_vars_in`, `rigid_vars`).
    open: bool,
    /// Whether it holds a function type.
    function: bool,
}

/// What the structural traits' judgement tells apart of a type
/// (`TypeChecker::structure_gap`).
pub(crate) enum Shape {
    /// `Type::Error`, `Type::Never`, a type constructor.
    Quiet,
    /// A type variable, a type constructor variable applied.
    Open,
    Fun,
    /// `Int`, `Float`, `Bool`, `String`, `Unit`.
    Primitive(Type),
    List(Id),
    Set(Id),
    Channel,
    Map(Id, Id),
    Tuple(Box<[Id]>),
    Generic(TypeRef, Box<[Id]>),
}

/// A type of an [`Arena`] as an impl's pattern is fitted to it
/// (`FieldType::fits`): as an impl's pattern has a type argument
/// (`Tables::decoded_instance`), a part no decoder has kept as its type
/// and its parts (`FieldType::NoDecoder`).
#[derive(Clone, Copy)]
struct Fit<'a>(&'a Tables, &'a Arena, Id);

impl<'a> Fitted<'a> for Fit<'a> {
    fn shaped(self) -> Shaped<'a, Self> {
        use crate::typeinfo::ty as bt;
        let Fit(tables, arena, id) = self;
        let at = |t: &Id| Fit(tables, arena, *t);
        let whole = |field: FieldType| Shaped::Whole(std::borrow::Cow::Owned(field));
        let no_decoder = |name, parts: &[Id]| {
            Shaped::NoDecoder(TypeRef::builtin(name).id, parts.iter().map(at).collect())
        };
        let program = |head: &TypeId| {
            crate::defs::builtin_types()
                .get(head.0.0 as usize)
                .is_none()
        };
        match arena.node(id) {
            Node::Int => whole(FieldType::Int),
            Node::Float => whole(FieldType::Float),
            Node::String => whole(FieldType::String),
            Node::Bool => whole(FieldType::Bool),
            Node::List(t) => Shaped::List(at(t)),
            Node::Map(k, v) if matches!(arena.node(*k), Node::String) => Shaped::Map(at(v)),
            Node::Map(k, v) => no_decoder("Map", &[*k, *v]),
            Node::Set(t) => no_decoder("Set", &[*t]),
            Node::Channel(t) => no_decoder("Channel", &[*t]),
            Node::Unit => no_decoder("()", &[]),
            Node::Tuple(ts) if ts.is_empty() => no_decoder("()", &[]),
            Node::Tuple(ts) => Shaped::Tuple(ts.iter().map(at).collect()),
            Node::Generic(head, args) if *head == bt::OPTION && args.len() == 1 => {
                Shaped::Option(at(&args[0]))
            }
            Node::Generic(head, args) if args.is_empty() => match *head {
                id if let Some(leaf) = named_leaf(id) => whole(leaf),
                id if id == bt::INSTANT || id == bt::DURATION => whole(FieldType::Record(id)),
                id if program(&id) && tables.declares_non_generic(arena.refs[&id]) => {
                    match tables.is_enum(arena.refs[&id]) {
                        true => whole(FieldType::Enum(id)),
                        false => whole(FieldType::Record(id)),
                    }
                }
                _ => Shaped::NoDecoder(*head, Vec::new()),
            },
            Node::Generic(head, args) if program(head) && tables.is_generic(arena.refs[head]) => {
                Shaped::Applied(*head, args.iter().map(at).collect())
            }
            Node::Generic(head, args) => Shaped::NoDecoder(*head, args.iter().map(at).collect()),
            // (A function type, kept whole, is fitted as the checker keeps
            // it in a pattern.)
            Node::Other(_) => {
                whole(tables.decoded_argument(&arena.to_type(id), &[], &mut Vec::new()))
            }
            // (A type variable, an error: fits a type parameter alone.)
            _ => whole(FieldType::Unsupported(arena.to_type(id).to_string())),
        }
    }
}

/// Of a type with written `json.Decode` impls: each impl's pattern
/// (`Tables::decoded_instance`; `None`: an impl for every
/// instantiation), and whether all of them are exact: fitted to a type
/// without a type variable, each fits it where unifying the impl's type
/// with it does (none holds a part the checker could not know, as of an
/// error in the impl's header).
pub(super) type Patterns = (Vec<Option<Vec<FieldType>>>, bool);

#[cfg(test)]
thread_local! {
    /// The calls of `TypeChecker::in_decoded` on a type with a variable
    /// in it: what a test reads to lock that the walk is not exponential.
    pub(super) static IN_DECODED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Where a test sets it: each type `decode_impl_at` fitted by ids,
    /// with whether the fit found an impl and whether unification does.
    pub(super) static FITS_COMPARED: std::cell::RefCell<Option<Vec<(String, bool, bool)>>> =
        const { std::cell::RefCell::new(None) };
}

/// The fields of a record type, or of each variant of an enum type, as
/// the type declares them (`Tables::decoded_fields`).
pub(crate) struct Declared {
    /// Whether the type is an enum type, whose fields are its variants'.
    pub(crate) in_variant: bool,
    /// Each field: its name (an enum's: its variant's), its type as
    /// declared (an alias is the type it stands for), and whether that
    /// type names no parameter of the type (`Tables::names_no_param`).
    pub(crate) fields: Vec<(Symbol, Type, bool)>,
    /// The type's parameters.
    pub(crate) params: Vec<TyVar>,
}

/// What a walk through the fields of decoded types that is not the
/// decoders' judgement keeps (`TypeChecker::in_decoded`, the walk for an
/// opaque type, the structural traits' `generic_gap`): the instances it
/// looked into, those it is inside on its way down (`decodable::Way`),
/// how many parts past a decoder's limits it passed over, and whether it
/// is in a field whose declared type names no parameter of its type
/// (`f: Option(T(W(Int)))`), whose instances do not grow.
#[derive(Default)]
pub(super) struct WalkState {
    seen: std::collections::HashSet<Id>,
    pub(super) way: super::decodable::Way,
    past: usize,
    pub(super) constant: bool,
    /// Of `TypeChecker::in_decoded`: at each place of the walk on its
    /// way (the top, then a field of each instance it entered), each
    /// instance met there with `constant`, and how many parts past a
    /// decoder's limits its arguments and it passed over (up to
    /// [`PAST_LIMIT`](super::decodable::PAST_LIMIT)). A place the walk
    /// left is cleared: it is not met again.
    met: Vec<std::collections::HashMap<(Id, bool), usize>>,
    /// Of `TypeChecker::in_decoded` too: the arguments of a type at the
    /// top whose walks of their own found nothing, shared by those walks.
    clear: std::collections::HashSet<Id>,
}

/// What the enter step of a [`WalkState`] finds of an instance.
#[derive(PartialEq, Eq)]
pub(super) enum Step {
    /// Not looked into before: entered.
    New,
    /// Looked into before.
    Seen,
    /// Past a decoder's limits (`WalkState::past_limits`).
    Past,
    /// Past the count of instances the walk looks into.
    Many,
}

impl WalkState {
    /// Whether the walk passed over [`PAST_LIMIT`](super::decodable::PAST_LIMIT)
    /// parts past a decoder's limits: a type whose fields grow every way,
    /// which it would take every way of taking them. It ends.
    pub(super) fn ended(&self) -> bool {
        self.past >= super::decodable::PAST_LIMIT
    }

    /// Whether the instance `head` at `args` is past a decoder's limits
    /// on the walk's way: its arguments hold more types than a decoder
    /// reads (`deep`: or are nested deeper), below the top of the walk
    /// (`top`: at it too), or it grows on the way
    /// (`decoding::grows_at`) outside a field whose instances do not.
    pub(super) fn past_limits(
        &self,
        checker: &TypeChecker,
        arena: &Arena,
        (head, args): (TypeRef, &[Id]),
        (top, deep): (bool, bool),
    ) -> bool {
        let large = match deep {
            true => arena.too_deep(args),
            false => arena.too_large(args),
        };
        ((top || !self.way.is_empty()) && large)
            || (!self.constant
                && checker.type_grows(head)
                && crate::builtins::registry::decoding::grows_at(
                    &self.way,
                    head.id,
                    arena.size_of(args),
                ))
    }

    /// Note the instance `at` looked into: `Seen` if it was, `Many` once
    /// the walk holds more than `limit`, else `New`.
    pub(super) fn note(&mut self, at: Id, limit: usize) -> Step {
        match self.seen.insert(at) {
            false => Step::Seen,
            true if self.seen.len() > limit => Step::Many,
            true => Step::New,
        }
    }

    /// The one enter step of a walk that passes over what is past a
    /// decoder's limits, which is refused where the type is decoded, and
    /// goes on with the fields beside it: the instance `at`, past the
    /// limits (`past`, of `past_limits`), looked into before, past
    /// [`WALK_LIMIT`](super::decodable::WALK_LIMIT) instances, or new.
    /// Past the limits or the count, it passed over one more part.
    pub(super) fn enter(&mut self, past: bool, at: Id) -> Step {
        let step = match past {
            true => Step::Past,
            false => self.note(at, super::decodable::WALK_LIMIT),
        };
        if matches!(step, Step::Past | Step::Many) {
            self.past += 1;
        }
        step
    }

    /// How many parts past a decoder's limits `TypeChecker::in_decoded`
    /// passed over at `id` met where the walk is, if it met it there.
    fn passed_at(&self, id: Id) -> Option<usize> {
        self.met
            .get(self.way.len())?
            .get(&(id, self.constant))
            .copied()
    }

    /// How many parts past a decoder's limits `TypeChecker::in_decoded`
    /// passed over in `ids` met where the walk is, each walked again.
    fn passed(&self, ids: &[Id]) -> usize {
        (ids.iter())
            .filter_map(|id| self.passed_at(*id))
            .fold(0, |all, passed| (all + passed).min(PAST_LIMIT))
    }

    /// Note `id` met where the walk is, having passed over `passed`.
    fn meet(&mut self, id: Id, passed: usize) {
        let at = self.way.len();
        if self.met.len() <= at {
            self.met.resize_with(at + 1, Default::default);
        }
        self.met[at].insert((id, self.constant), passed.min(PAST_LIMIT));
    }

    /// A walk of its own on the way of this one.
    pub(super) fn on_way(&self) -> WalkState {
        WalkState {
            way: self.way.clone(),
            ..WalkState::default()
        }
    }
}

/// The types the walks of one decoded type met, each with what they
/// asked of it.
#[derive(Default)]
pub(crate) struct Arena {
    nodes: Vec<Node>,
    counts: Vec<Counts>,
    index: HashMap<Node, Id>,
    /// Of each named type, the ref it was met by (its name).
    refs: HashMap<TypeId, TypeRef>,
    /// Of each annotation variable, as it was met (its name).
    rigids: HashMap<TyVar, RigidId>,
    others: Vec<Type>,
    /// The types kept whole, by their shape.
    other_index: HashMap<u64, Vec<u32>>,
    declared: HashMap<TypeId, Rc<Declared>>,
    no_decoder: HashMap<Id, Option<Id>>,
    nested: HashMap<Id, Rc<[Id]>>,
    read_params: HashMap<TypeId, Rc<[bool]>>,
    outer: HashMap<Id, Rc<[Id]>>,
    impl_at: HashMap<Id, bool>,
    patterns: HashMap<TypeId, Rc<Patterns>>,
    /// Of each named type, whether the program wrote a `json.Decode`
    /// impl for it (`TypeChecker::has_decode_impl`), asked once.
    has_impl: HashMap<TypeId, bool>,
}

impl Arena {
    /// The id of `ty`.
    pub(crate) fn intern(&mut self, ty: &Type) -> Id {
        let node = match ty {
            Type::Int => Node::Int,
            Type::Float => Node::Float,
            Type::Bool => Node::Bool,
            Type::String => Node::String,
            Type::Unit => Node::Unit,
            Type::Error => Node::Error,
            Type::Never => Node::Never,
            Type::Var(v) => Node::Var(*v),
            Type::Rigid(r) => {
                self.rigids.entry(r.var).or_insert(*r);
                Node::Rigid(r.var)
            }
            Type::Container(Container::List(t)) => Node::List(self.intern(t)),
            Type::Container(Container::Set(t)) => Node::Set(self.intern(t)),
            Type::Container(Container::Channel(t)) => Node::Channel(self.intern(t)),
            Type::Container(Container::Map(k, v)) => {
                let k = self.intern(k);
                Node::Map(k, self.intern(v))
            }
            Type::Container(Container::Tuple(ts)) => {
                Node::Tuple(ts.iter().map(|t| self.intern(t)).collect())
            }
            Type::Generic(r, args) => {
                let args: Box<[Id]> = args.iter().map(|t| self.intern(t)).collect();
                self.refs.entry(r.id).or_insert(*r);
                Node::Generic(r.id, args)
            }
            Type::Fun(..) | Type::App(..) | Type::Con(..) => Node::Other(self.other(ty)),
        };
        self.add(node)
    }

    /// The id of `head` at the type arguments `args`.
    pub(crate) fn generic(&mut self, head: TypeRef, args: &[Id]) -> Id {
        self.refs.entry(head.id).or_insert(head);
        self.add(Node::Generic(head.id, args.into()))
    }

    /// The index of `ty`, a type kept whole, in `others`.
    fn other(&mut self, ty: &Type) -> u32 {
        let shape = super::builtin_needs::shape_hash(&[ty]);
        let bucket = self.other_index.entry(shape).or_default();
        if let Some(&at) = bucket.iter().find(|&&at| self.others[at as usize] == *ty) {
            return at;
        }
        let at = self.others.len() as u32;
        self.others.push(ty.clone());
        bucket.push(at);
        at
    }

    fn add(&mut self, node: Node) -> Id {
        if let Some(&id) = self.index.get(&node) {
            return id;
        }
        let leaf = Counts {
            size: 1,
            depth: 1,
            error: false,
            plain: false,
            open: false,
            function: false,
        };
        let counts = match &node {
            Node::Error => Counts {
                error: true,
                ..leaf
            },
            Node::Other(at) => Counts {
                error: self.others[*at as usize].holds_error(),
                open: !free_vars_in(&self.others[*at as usize]).is_empty()
                    || !super::inference::rigid_vars(&self.others[*at as usize]).is_empty(),
                function: matches!(self.others[*at as usize], Type::Fun(..)),
                ..leaf
            },
            Node::Var(_) | Node::Rigid(_) => Counts { open: true, ..leaf },
            Node::List(t) | Node::Set(t) | Node::Channel(t) => self.of_parts(&[*t]),
            Node::Map(k, v) => self.of_parts(&[*k, *v]),
            Node::Tuple(ts) => self.of_parts(ts),
            Node::Generic(_, ts) => Counts {
                plain: false,
                ..self.of_parts(ts)
            },
            Node::Int | Node::Float | Node::Bool | Node::String | Node::Unit => Counts {
                plain: true,
                ..leaf
            },
            _ => leaf,
        };
        let id = self.nodes.len() as Id;
        self.nodes.push(node.clone());
        self.counts.push(counts);
        self.index.insert(node, id);
        id
    }

    /// The counts of a type that holds `parts`.
    fn of_parts(&self, parts: &[Id]) -> Counts {
        let mut counts = Counts {
            size: 1,
            depth: 1,
            error: false,
            plain: true,
            open: false,
            function: false,
        };
        for part in parts {
            let of = self.counts[*part as usize];
            counts.size = (counts.size + of.size).min(ARGUMENT_SIZE_LIMIT + 1);
            counts.depth = counts.depth.max(1 + of.depth);
            counts.error |= of.error;
            counts.plain &= of.plain;
            counts.open |= of.open;
            counts.function |= of.function;
        }
        counts
    }

    fn node(&self, id: Id) -> &Node {
        &self.nodes[id as usize]
    }

    /// The type `id` is.
    pub(crate) fn to_type(&self, id: Id) -> Type {
        let all = |ts: &[Id]| ts.iter().map(|t| self.to_type(*t)).collect::<Vec<_>>();
        let one = |t: Id| Box::new(self.to_type(t));
        match self.node(id) {
            Node::Int => Type::Int,
            Node::Float => Type::Float,
            Node::Bool => Type::Bool,
            Node::String => Type::String,
            Node::Unit => Type::Unit,
            Node::Error => Type::Error,
            Node::Never => Type::Never,
            Node::Var(v) => Type::Var(*v),
            Node::Rigid(v) => Type::Rigid(self.rigids[v]),
            Node::List(t) => Type::Container(Container::List(one(*t))),
            Node::Set(t) => Type::Container(Container::Set(one(*t))),
            Node::Channel(t) => Type::Container(Container::Channel(one(*t))),
            Node::Map(k, v) => Type::Container(Container::Map(one(*k), one(*v))),
            Node::Tuple(ts) => Type::Container(Container::Tuple(all(ts))),
            Node::Generic(head, args) => Type::Generic(self.refs[head], all(args)),
            Node::Other(at) => self.others[*at as usize].clone(),
        }
    }

    /// The types `ids` are.
    pub(crate) fn to_types(&self, ids: &[Id]) -> Vec<Type> {
        ids.iter().map(|id| self.to_type(*id)).collect()
    }

    /// Whether `id` holds a function type.
    pub(crate) fn holds_function(&self, id: Id) -> bool {
        self.counts[id as usize].function
    }

    /// The type and the type arguments of `id`, a named type.
    pub(crate) fn generic_parts(&self, id: Id) -> (TypeRef, Box<[Id]>) {
        match self.node(id) {
            Node::Generic(head, args) => (self.refs[head], args.clone()),
            _ => unreachable!("not a named type"),
        }
    }

    /// How many types `args` hold, up to one past
    /// [`ARGUMENT_SIZE_LIMIT`] (`decodable::size_of`).
    pub(crate) fn size_of(&self, args: &[Id]) -> usize {
        (args.iter())
            .map(|arg| self.counts[*arg as usize].size)
            .fold(0, |all, size| (all + size).min(ARGUMENT_SIZE_LIMIT + 1))
    }

    /// Whether `args` hold more types than [`ARGUMENT_SIZE_LIMIT`]
    /// (`decodable::too_large`).
    pub(crate) fn too_large(&self, args: &[Id]) -> bool {
        self.size_of(args) > ARGUMENT_SIZE_LIMIT
    }

    /// Whether `args` are past the decoders' limits
    /// (`decodable::too_deep`).
    pub(crate) fn too_deep(&self, args: &[Id]) -> bool {
        self.too_large(args)
            || (args.iter()).any(|arg| self.counts[*arg as usize].depth > ARGUMENT_DEPTH_LIMIT)
    }

    /// Whether `id` is made of containers and primitive types alone.
    pub(crate) fn plain(&self, id: Id) -> bool {
        self.counts[id as usize].plain
    }

    /// What `id` is to the structural traits' judgement.
    pub(crate) fn shape(&self, id: Id) -> Shape {
        match self.node(id) {
            Node::Error | Node::Never => Shape::Quiet,
            Node::Var(_) | Node::Rigid(_) => Shape::Open,
            Node::Int => Shape::Primitive(Type::Int),
            Node::Float => Shape::Primitive(Type::Float),
            Node::Bool => Shape::Primitive(Type::Bool),
            Node::String => Shape::Primitive(Type::String),
            Node::Unit => Shape::Primitive(Type::Unit),
            Node::List(t) => Shape::List(*t),
            Node::Set(t) => Shape::Set(*t),
            Node::Channel(_) => Shape::Channel,
            Node::Map(k, v) => Shape::Map(*k, *v),
            Node::Tuple(ts) => Shape::Tuple(ts.clone()),
            Node::Generic(head, args) => Shape::Generic(self.refs[head], args.clone()),
            Node::Other(at) => match self.others[*at as usize] {
                Type::Fun(..) => Shape::Fun,
                Type::App(..) => Shape::Open,
                _ => Shape::Quiet,
            },
        }
    }

    /// Whether `id` holds `Type::Error`.
    pub(crate) fn holds_error(&self, id: Id) -> bool {
        self.counts[id as usize].error
    }

    /// The type of `id`, a named type at its arguments.
    pub(crate) fn head_of(&self, id: Id) -> Option<TypeRef> {
        match self.node(id) {
            Node::Generic(head, _) => Some(self.refs[head]),
            _ => None,
        }
    }

    /// The type variables directly in `id`, an `Option`.
    pub(crate) fn variables_in_option(&self, id: Id) -> Vec<Type> {
        match self.node(id) {
            Node::Generic(head, args) if *head == crate::typeinfo::ty::OPTION => (args.iter())
                .filter(|arg| matches!(self.node(**arg), Node::Var(_) | Node::Rigid(_)))
                .map(|arg| self.to_type(*arg))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The id of `ty`, a field's type as declared, with each type
    /// variable of `mapping` the type it maps to (`substitute_vars`).
    pub(crate) fn substituted(&mut self, ty: &Type, mapping: &[(TyVar, Id)]) -> Id {
        let mapped = |v: &TyVar| {
            (mapping.iter().rev())
                .find(|(p, _)| p == v)
                .map(|(_, id)| *id)
        };
        match ty {
            Type::Var(v) => match mapped(v) {
                Some(id) => id,
                None => self.intern(ty),
            },
            Type::Container(Container::List(t)) => {
                let t = self.substituted(t, mapping);
                self.add(Node::List(t))
            }
            Type::Container(Container::Set(t)) => {
                let t = self.substituted(t, mapping);
                self.add(Node::Set(t))
            }
            Type::Container(Container::Channel(t)) => {
                let t = self.substituted(t, mapping);
                self.add(Node::Channel(t))
            }
            Type::Container(Container::Map(k, v)) => {
                let k = self.substituted(k, mapping);
                let v = self.substituted(v, mapping);
                self.add(Node::Map(k, v))
            }
            Type::Container(Container::Tuple(ts)) => {
                let ts = ts.iter().map(|t| self.substituted(t, mapping)).collect();
                self.add(Node::Tuple(ts))
            }
            Type::Generic(head, args) => {
                let args: Vec<Id> = args.iter().map(|t| self.substituted(t, mapping)).collect();
                self.generic(*head, &args)
            }
            // (One the walks do not look into, by `substitute_vars`: an
            // applied constructor variable given a constructor is the type.)
            Type::Fun(..) | Type::App(..) | Type::Con(..)
                if free_vars_in(ty).iter().any(|v| mapped(v).is_some()) =>
            {
                let mapping: HashMap<TyVar, Type> = (mapping.iter())
                    .map(|(v, id)| (*v, self.to_type(*id)))
                    .collect();
                self.intern(&substitute_vars(ty, &mapping))
            }
            _ => self.intern(ty),
        }
    }
}

/// `parts` one after another, each once, in the order first met.
fn joined(parts: Vec<Rc<[Id]>>, last: Option<Id>) -> Rc<[Id]> {
    let mut filled = parts.iter().filter(|part| !part.is_empty());
    if last.is_none()
        && let Some(only) = filled.next()
        && filled.next().is_none()
    {
        return only.clone();
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for id in parts
        .iter()
        .flat_map(|part| part.iter())
        .copied()
        .chain(last)
    {
        if seen.insert(id) {
            out.push(id);
        }
    }
    out.into()
}

/// `parts` one after another, as many times as each holds one.
fn chained(parts: Vec<Rc<[Id]>>) -> Rc<[Id]> {
    let mut filled = parts.iter().filter(|part| !part.is_empty());
    if let Some(only) = filled.next()
        && filled.next().is_none()
    {
        return only.clone();
    }
    (parts.iter().flat_map(|part| part.iter()).copied())
        .collect::<Vec<_>>()
        .into()
}

impl TypeChecker {
    /// The fields of the record or enum type `head` as it declares them.
    pub(super) fn declared_fields(&self, arena: &mut Arena, head: TypeRef) -> Rc<Declared> {
        if let Some(known) = arena.declared.get(&head.id) {
            return known.clone();
        }
        let tables = &self.tables;
        let in_variant = tables.is_enum(head);
        let fields: Vec<(Symbol, Type)> = match in_variant {
            true => (tables.decoded_variant_fields(head, &[]).into_iter())
                .flat_map(|(name, types)| types.into_iter().map(move |ty| (name, ty)))
                .collect(),
            false => tables.decoded_record_fields(head, &[]),
        };
        let params = tables.type_params(head);
        let fields = (fields.into_iter())
            .map(|(name, ty)| {
                let constant = tables.names_no_param(&ty, &params);
                (name, ty, constant)
            })
            .collect();
        let declared = Rc::new(Declared {
            in_variant,
            fields,
            params,
        });
        arena.declared.insert(head.id, declared.clone());
        declared
    }

    /// The types of the fields `declared` at the type arguments `args`
    /// (none: as declared), in their order (`Tables::decoded_fields`).
    pub(super) fn fields_at(&self, arena: &mut Arena, declared: &Declared, args: &[Id]) -> Vec<Id> {
        let mapping: Vec<(TyVar, Id)> = (declared.params.iter().copied())
            .zip(args.iter().copied())
            .collect();
        (declared.fields.iter())
            .map(|(_, ty, _)| arena.substituted(ty, &mapping))
            .collect()
    }

    /// What a decoder makes of `id` as a field's type
    /// (`Tables::decoded_type`).
    fn field_kind(&self, arena: &Arena, id: Id) -> Kind {
        use crate::typeinfo::ty as bt;
        let program = |head: TypeId| {
            crate::defs::builtin_types()
                .get(head.0.0 as usize)
                .is_none()
        };
        match arena.node(id) {
            Node::Int => Kind::Leaf(Leaf::Int),
            Node::Float => Kind::Leaf(Leaf::Float),
            Node::String => Kind::Leaf(Leaf::String),
            Node::Bool => Kind::Leaf(Leaf::Bool),
            Node::Var(_) | Node::Rigid(_) => Kind::Param,
            Node::List(_) => Kind::List,
            Node::Map(k, _) => match arena.node(*k) {
                Node::String => Kind::Map,
                Node::Var(_) | Node::Rigid(_) => Kind::KeyedMap,
                _ => Kind::Lacking,
            },
            Node::Tuple(ts) if !ts.is_empty() => Kind::Tuple,
            Node::Generic(head, args) if *head == bt::OPTION && args.len() == 1 => Kind::Option,
            Node::Generic(head, args) if args.is_empty() => match *head {
                id if let Some(leaf) = named_leaf(id).as_ref().and_then(Leaf::of) => {
                    Kind::Leaf(leaf)
                }
                id if id == bt::INSTANT || id == bt::DURATION => Kind::Record,
                id if program(id) && self.tables.declares_non_generic(arena.refs[&id]) => {
                    match self.tables.is_enum(arena.refs[&id]) {
                        true => Kind::Enum,
                        false => Kind::Record,
                    }
                }
                _ => Kind::Lacking,
            },
            Node::Generic(head, _)
                if program(*head) && self.tables.is_generic(arena.refs[head]) =>
            {
                Kind::Applied
            }
            _ => Kind::Lacking,
        }
    }

    /// The part of `id`, a field's type, that no decoder has, if one
    /// (`Tables::decoded_type`'s `Err`).
    pub(super) fn no_decoder_in(&self, arena: &mut Arena, id: Id) -> Option<Id> {
        if let Some(known) = arena.no_decoder.get(&id) {
            return *known;
        }
        let found = match self.field_kind(arena, id) {
            Kind::Lacking => Some(id),
            // (A generic type no written impl decodes: its arguments are
            // judged where its fields put them, `Set(Int)` of
            // `Ph(Set(Int))` nowhere; but for a function type, which no
            // decoded type holds (decision 4).)
            Kind::Applied if !self.has_decode_impl(arena.generic_parts(id).0) => {
                self.function_in(arena, id)
            }
            // (A type a written impl decodes is the impl's, its parts not
            // looked into, as at the top: `D(Map(Int, String))`; but for
            // a function type, which no decoded type holds, as no type
            // value does. What its header asks of its parts is judged
            // where the walk meets it, `asked_of`.)
            Kind::Applied if self.impl_decodes(arena, id) => self.function_in(arena, id),
            _ => {
                let parts = self.parts_of(arena, id);
                (parts.iter()).find_map(|part| self.no_decoder_in(arena, *part))
            }
        };
        arena.no_decoder.insert(id, found);
        found
    }

    /// What the header of the impl that decodes `id` (a named type at
    /// arguments a written `json.Decode` impl fits) asks of its parts:
    /// that impl, and each trait of its `where` clauses, at its trait
    /// arguments, with the part the clause's variable stands for there
    /// (`json.Decode` of `Set(Int)` in `Pair(Set(Int))` by `Pair(a)
    /// where a: json.Decode`). Of the impl that fits `id` (as the run
    /// time's fit finds it, else as unification does), not of another
    /// impl of the type.
    pub(super) fn asked_of(&self, arena: &mut Arena, id: Id) -> Option<(ImplKey, Vec<Asked>)> {
        let tr = TraitKey::builtin("Decode");
        let (head, _) = arena.generic_parts(id);
        // (Made a type only where the fit by ids leaves it open, or the
        // header asks something: an instance may hold thousands of types.)
        let key = match self.fitting_by_id(arena, id).1 {
            Some(at) => (tr, head, *self.tables.impl_args_of(tr, head).get(at)?),
            None => *(self.impls_fitting(tr, head, Some(&arena.to_type(id)), &[])).first()?,
        };
        let preds = (self.tables.impl_preds.get(&key)).filter(|preds| !preds.is_empty())?;
        let mapping = self.impl_vars_at(key, &arena.to_type(id), &[]);
        let mut asked = Vec::new();
        for pred in preds {
            if let Pred::Trait {
                tr: bound,
                subject: Type::Var(v),
                args,
                ..
            } = pred
                && let Some(part) = mapping.get(v)
            {
                let args = (args.iter())
                    .map(|arg| substitute_vars(arg, &mapping))
                    .collect();
                asked.push((*bound, args, arena.intern(part)));
            }
        }
        Some((key, asked))
    }

    /// The first function type `id` holds, if one: none is a part of a
    /// decoded type, a written impl's argument either (decision 4).
    fn function_in(&self, arena: &Arena, id: Id) -> Option<Id> {
        match arena.node(id) {
            _ if !arena.counts[id as usize].function => None,
            Node::Other(_) => Some(id),
            _ => (self.parts_of(arena, id).iter()).find_map(|part| self.function_in(arena, *part)),
        }
    }

    /// The parts of a tuple, the arguments of a named type.
    fn parts_of(&self, arena: &Arena, id: Id) -> Box<[Id]> {
        match arena.node(id) {
            Node::Tuple(ts) | Node::Generic(_, ts) => ts.clone(),
            Node::List(t) | Node::Set(t) | Node::Channel(t) => Box::new([*t]),
            Node::Map(k, v) => Box::new([*k, *v]),
            _ => Box::new([]),
        }
    }

    /// The record and enum types decoding `id`, a field's type that a
    /// decoder has, builds first, each once, in the order that gives
    /// them: not those in an argument of a type no written impl
    /// decodes, which its fields build where they read it.
    fn decoded_nested(&self, arena: &mut Arena, id: Id) -> Rc<[Id]> {
        if let Some(known) = arena.nested.get(&id) {
            return known.clone();
        }
        let found: Rc<[Id]> = match self.field_kind(arena, id) {
            Kind::Record | Kind::Enum => Rc::new([id]),
            Kind::Leaf(_) | Kind::Param | Kind::Lacking => Rc::new([]),
            // (A generic type no written impl decodes is built by its
            // fields, which build what they read of its arguments.)
            Kind::Applied if !self.has_decode_impl(arena.generic_parts(id).0) => Rc::new([id]),
            // (A type a written impl decodes is the impl's: its parts are
            // built by the impl, `B(..)` of `D(List(B(Map(Int, String))))`;
            // what its header asks of them is judged where the walk meets
            // it, `asked_of`.)
            Kind::Applied if self.impl_decodes(arena, id) => Rc::new([id]),
            kind => {
                let parts = self.parts_of(arena, id);
                let parts = (parts.iter())
                    .map(|part| self.decoded_nested(arena, *part))
                    .collect();
                joined(parts, (kind == Kind::Applied).then_some(id))
            }
        };
        arena.nested.insert(id, found.clone());
        found
    }

    /// Of the arguments `args` of the record or enum type `head`, those
    /// a decoder reaches: each a field puts where a decoder reads it
    /// (`read_params_of`), all of a type with a written `json.Decode`
    /// impl.
    pub(super) fn reached_args(&self, arena: &mut Arena, head: TypeRef, args: &[Id]) -> Vec<Id> {
        let read = match arena.read_params.get(&head.id) {
            Some(read) => read.clone(),
            None => {
                let read: Rc<[bool]> = (self.read_params_of(head)).into();
                arena.read_params.insert(head.id, read.clone());
                read
            }
        };
        (args.iter().enumerate())
            .filter(|(at, _)| read.get(*at).copied().unwrap_or(true))
            .map(|(_, arg)| *arg)
            .collect()
    }

    /// The record and enum types of the program that decoding `id` (a
    /// field's type) builds first, each with its type arguments, as many
    /// times as it holds each: through a list, an option, a map's values
    /// and a tuple's parts, but not into one of them (`Box(Email)` of
    /// `List(Box(Email))`, not the `Email` that is `Box`'s to build, by
    /// an impl or by its fields).
    pub(super) fn outer_in(&self, arena: &mut Arena, id: Id) -> Rc<[Id]> {
        if let Some(known) = arena.outer.get(&id) {
            return known.clone();
        }
        let program = |head: &TypeId| {
            crate::defs::builtin_types()
                .get(head.0.0 as usize)
                .is_none()
        };
        let found = match arena.node(id).clone() {
            Node::List(t) => self.outer_in(arena, t),
            Node::Map(k, v) if matches!(arena.node(k), Node::String) => self.outer_in(arena, v),
            Node::Tuple(ts) => {
                let parts = (ts.iter())
                    .map(|part| self.outer_in(arena, *part))
                    .collect();
                chained(parts)
            }
            Node::Generic(head, args) if head == crate::typeinfo::ty::OPTION && args.len() == 1 => {
                self.outer_in(arena, args[0])
            }
            Node::Generic(head, _)
                if program(&head)
                    && (self.tables.records.contains_key(&arena.refs[&head])
                        || self.tables.enums.contains_key(&arena.refs[&head])) =>
            {
                Rc::new([id])
            }
            _ => Rc::new([]),
        };
        arena.outer.insert(id, found.clone());
        found
    }

    /// Whether a written `json.Decode` impl decodes `id`, a generic type
    /// of the program at its arguments, as the run time's fit finds it
    /// (`FieldType::fits`) where they are known in full.
    pub(super) fn impl_decodes(&self, arena: &mut Arena, id: Id) -> bool {
        self.decode_impl_at(arena, id)
            && (arena.counts[id as usize].open || self.fitting_by_id(arena, id).1.is_some())
    }

    /// Of the `json.Decode` impls written for `id`'s type, a named type
    /// at arguments, the first whose pattern fits it as the run time's
    /// fit finds it (`FieldType::fits`), by the arena's ids: its
    /// arguments are not made into types. With the patterns of them all.
    pub(super) fn fitting_by_id(&self, arena: &mut Arena, id: Id) -> (Rc<Patterns>, Option<usize>) {
        let (head, args) = arena.generic_parts(id);
        let patterns = self.patterns(arena, head);
        let at = (patterns.0.iter()).position(|pattern| match pattern {
            None => true,
            Some(pattern) => {
                pattern.len() == args.len()
                    && (pattern.iter().zip(args.iter()))
                        .all(|(p, a)| p.fits(Fit(&self.tables, arena, *a)))
            }
        });
        (patterns, at)
    }

    /// Whether the impl that decodes `id` is known by the arena's ids
    /// (`fitting_by_id`) as unification knows it (`has_decode_impl_at`,
    /// `impls_fitting`): at arguments without a type variable or an
    /// error, of a type whose impls' patterns are exact.
    fn fits_as_unified(&self, arena: &mut Arena, id: Id) -> bool {
        let counts = arena.counts[id as usize];
        !counts.open && !counts.error && self.patterns(arena, arena.generic_parts(id).0).1
    }

    /// The arguments of `id` that the first `json.Decode` impl fitting
    /// it leaves to their own decoders (`opaque::decode_impl_open_args`),
    /// by the arena's ids; `None` where those do not know it
    /// (`fits_as_unified`).
    pub(super) fn open_args_by_id(&self, arena: &mut Arena, id: Id) -> Option<Vec<Id>> {
        if !self.fits_as_unified(arena, id) {
            return None;
        }
        let (patterns, at) = self.fitting_by_id(arena, id);
        let args = arena.generic_parts(id).1;
        Some(match &patterns.0[at?] {
            None => args.to_vec(),
            Some(pattern) => (pattern.iter().zip(args.iter()))
                .filter(|(p, _)| p.has_param())
                .map(|(_, a)| *a)
                .collect(),
        })
    }

    /// The patterns of the `json.Decode` impls written for `head`.
    fn patterns(&self, arena: &mut Arena, head: TypeRef) -> Rc<Patterns> {
        if let Some(known) = arena.patterns.get(&head.id) {
            return known.clone();
        }
        // (A part known by no more than its text fits nothing but a type
        // parameter; unification may fit it.)
        fn exact(ty: &FieldType) -> bool {
            match ty {
                FieldType::Unsupported(_) => false,
                FieldType::List(t)
                | FieldType::Option(t)
                | FieldType::Map(t)
                | FieldType::KeyedMap(_, t) => exact(t),
                FieldType::Tuple(ts) | FieldType::Applied(_, ts) | FieldType::NoDecoder(_, ts) => {
                    ts.iter().all(exact)
                }
                _ => true,
            }
        }
        let tr = TraitKey::builtin("Decode");
        let patterns: Vec<_> = (self.tables.impl_args_of(tr, head).iter())
            .map(|at| self.tables.decoded_instance(head.id, *at))
            .collect();
        let all_exact = (patterns.iter().flatten().flatten()).all(exact);
        let found = Rc::new((patterns, all_exact));
        arena.patterns.insert(head.id, found.clone());
        found
    }

    /// Whether a written `json.Decode` impl decodes `id`, a named type
    /// at its arguments (`has_decode_impl_at`).
    pub(super) fn decode_impl_at(&self, arena: &mut Arena, id: Id) -> bool {
        if let Some(known) = arena.impl_at.get(&id) {
            return *known;
        }
        let (head, args) = arena.generic_parts(id);
        let found = self.has_decode_impl(head)
            && (!self.has_instances(TraitKey::builtin("Decode"), head)
                || match self.fits_as_unified(arena, id) {
                    true => {
                        let fits = self.fitting_by_id(arena, id).1.is_some();
                        #[cfg(test)]
                        FITS_COMPARED.with_borrow_mut(|compared| {
                            if let Some(compared) = compared {
                                let unified = self.has_decode_impl_at(head, &arena.to_types(&args));
                                compared.push((arena.to_type(id).to_string(), fits, unified));
                            }
                        });
                        fits
                    }
                    false => self.has_decode_impl_at(head, &arena.to_types(&args)),
                });
        arena.impl_at.insert(id, found);
        found
    }

    /// Whether the program wrote a `json.Decode` impl for `head`
    /// (`has_decode_impl`), asked once of the walks over `arena`: a type
    /// may be met at thousands of arguments.
    pub(super) fn has_impl(&self, arena: &mut Arena, head: TypeRef) -> bool {
        *(arena.has_impl.entry(head.id)).or_insert_with(|| self.has_decode_impl(head))
    }

    /// The first of what `each` finds of `id`, a decoded type, or of a
    /// type in it, of those that hold a type variable: in a named type's
    /// arguments, in a list's, set's, map's or tuple's parts (a channel's
    /// where `channels`), and in the fields a decoder reads by its
    /// structure of a record or enum type of the program with no written
    /// `json.Decode` impl (the impl reads it), past the walk's enter step
    /// (`WalkState::enter`). The arguments of a type at the top of the
    /// walk are each looked into on a walk of their own, as no decoder may
    /// read them (`Page(G(Int), c)` of `type Page(a, c) { next: N(c) }`):
    /// a growth there ends nothing else. Each walk of its own of a type
    /// is walked once, and an instance met again at a place of the walk
    /// (`WalkState::met`) is not looked into again: `D(D(..(t)))` of
    /// `type D(x) = P(x, x)` holds its type twice at each level.
    pub(super) fn in_decoded<R>(
        &self,
        arena: &mut Arena,
        id: Id,
        walk: &mut WalkState,
        channels: bool,
        each: &mut dyn FnMut(&Self, &mut Arena, Id) -> Option<R>,
    ) -> Option<R> {
        if !arena.counts[id as usize].open {
            return None;
        }
        #[cfg(test)]
        IN_DECODED.with(|calls| calls.set(calls.get() + 1));
        // (Met at this place before: it found nothing then, and it passes
        // over again what it passed over then.)
        if let Some(passed) = walk.passed_at(id) {
            walk.past = (walk.past).max((walk.past + passed).min(PAST_LIMIT));
            return None;
        }
        if let Some(found) = each(self, arena, id) {
            return Some(found);
        }
        let (head, args) = match arena.node(id) {
            Node::Generic(head, args) => (arena.refs[head], args.clone()),
            Node::Channel(_) if !channels => return None,
            _ => {
                let parts = self.parts_of(arena, id);
                let found = (parts.iter())
                    .find_map(|part| self.in_decoded(arena, *part, walk, channels, each));
                walk.meet(id, walk.passed(&parts));
                return found;
            }
        };
        let top = walk.way.is_empty();
        for arg in args.iter() {
            let found = match top {
                true if walk.clear.contains(arg) => None,
                true => {
                    let own = &mut WalkState {
                        clear: std::mem::take(&mut walk.clear),
                        ..WalkState::default()
                    };
                    let found = self.in_decoded(arena, *arg, own, channels, each);
                    walk.clear = std::mem::take(&mut own.clear);
                    walk.clear.insert(*arg);
                    found
                }
                false => self.in_decoded(arena, *arg, walk, channels, each),
            };
            if found.is_some() {
                return found;
            }
        }
        let builtin = crate::defs::builtin_types()
            .get(head.id.0.0 as usize)
            .is_some();
        let read = !builtin && !self.has_impl(arena, head);
        let here = read && walk.past_limits(self, arena, (head, &args), (false, true));
        let below = match top {
            true => 0,
            false => walk.passed(&args),
        };
        walk.meet(id, below + usize::from(here));
        if !read || walk.ended() || walk.enter(here, id) != Step::New {
            return None;
        }
        let declared = self.declared_fields(arena, head);
        let fields = self.fields_at(arena, &declared, &args);
        walk.way.push((head.id, arena.size_of(&args)));
        let around = walk.constant;
        let found = (declared.fields.iter().zip(fields)).find_map(|((_, _, constant), field)| {
            walk.constant = *constant;
            self.in_decoded(arena, field, walk, channels, each)
        });
        walk.constant = around;
        walk.way.pop();
        if let Some(left) = walk.met.get_mut(walk.way.len() + 1) {
            left.clear();
        }
        found
    }
}

/// The checker's types as the one walk of a decoded type reads them
/// (`decoding::Types`), by their ids in `arena`.
pub(super) struct Walked<'a> {
    pub(super) checker: &'a TypeChecker,
    pub(super) arena: &'a mut Arena,
}

impl Types for Walked<'_> {
    type Id = Id;

    fn step(&self, at: Id) -> (TypeId, usize) {
        let (head, args) = self.arena.generic_parts(at);
        (head.id, self.arena.size_of(&args))
    }

    fn kind(&self, ty: Id) -> Kind {
        self.checker.field_kind(self.arena, ty)
    }

    fn parts(&self, ty: Id) -> Vec<Id> {
        self.checker.parts_of(self.arena, ty).to_vec()
    }

    fn fields(&mut self, at: Id) -> Vec<(Id, bool)> {
        let (head, args) = self.arena.generic_parts(at);
        let declared = self.checker.declared_fields(self.arena, head);
        let fields = self.checker.fields_at(self.arena, &declared, &args);
        (fields.into_iter().zip(declared.fields.iter()))
            .map(|(ty, (_, _, constant))| (ty, *constant))
            .collect()
    }

    fn unknown(&self, ty: Id) -> bool {
        self.arena.holds_error(ty)
    }

    fn judge(&mut self, ty: Id, family: Family) -> Result<Rc<[Id]>, Lack> {
        let checker = self.checker;
        if let Some(part) = checker.no_decoder_in(self.arena, ty) {
            let part = self.arena.to_type(part);
            let map_key = super::builtin_checks::map_with_other_keys(&part);
            return Err(Lack::Part(shown_short(checker, &part), map_key));
        }
        let nested = checker.decoded_nested(self.arena, ty);
        if let Some(leaf) = family.lacks(Typed(&*self, ty)) {
            return Err(Lack::Part(checker.written_builtin(leaf), false));
        }
        // (The first enum type no written impl decodes, where the family
        // decodes none.)
        for at in nested.iter() {
            let (head, _) = self.arena.generic_parts(*at);
            if checker.tables.is_enum(head) && self.by_impl(*at) != ByImpl::Fits {
                match family.decodes_enums() {
                    true => break,
                    false => return Err(Lack::Part(checker.written_type(head), false)),
                }
            }
        }
        Ok(nested)
    }

    fn by_impl(&mut self, at: Id) -> ByImpl {
        match (self.checker).has_impl(self.arena, self.arena.generic_parts(at).0) {
            false => ByImpl::None,
            true if self.checker.decode_impl_at(self.arena, at) => ByImpl::Fits,
            true => ByImpl::Unfit,
        }
    }

    fn shown(&self, ty: Id) -> String {
        shown_short(self.checker, &self.arena.to_type(ty))
    }

    fn unfit(&mut self, at: Id, _field: Id) -> Lack {
        let impls = self
            .checker
            .decode_impls_shown(self.arena.generic_parts(at).0);
        let part = shown_short(self.checker, &self.arena.to_type(at));
        Lack::NoImpl(part, super::solve::impls_named(&impls))
    }

    fn grows(&mut self, at: Id) -> bool {
        self.checker.type_grows(self.arena.generic_parts(at).0)
    }

    fn past(&mut self, at: Id) -> (bool, bool) {
        let (head, args) = self.arena.generic_parts(at);
        let reached = self.checker.reached_args(self.arena, head, &args);
        (
            self.arena.too_large(&reached),
            self.arena.too_deep(&reached),
        )
    }

    fn asked(&mut self, at: Id, family: Family) -> Result<Vec<Id>, Lack> {
        let checker = self.checker;
        let Some((key, asked)) = checker.asked_of(self.arena, at) else {
            return Ok(Vec::new());
        };
        // (What its impl's method asks of it is owed where it is decoded:
        // `owe_decode_bodies`. A method can ask nothing of the type's
        // arguments its impl's `where` clause does not.)
        if !asked.is_empty() {
            (checker.met_by_impls.borrow_mut()).push(self.arena.to_type(at));
        }
        let mut built = Vec::new();
        for (bound, bound_args, part) in asked {
            if TypeChecker::is_decode(bound) {
                built.extend(self.judge(part, family)?.iter().copied());
                continue;
            }
            let part = self.arena.to_type(part);
            if let Some(clause) = checker.unmet_clause(key, bound, &bound_args, &part) {
                return Err(Lack::Unmet(clause));
            }
        }
        Ok(built)
    }

    fn unfilled(&mut self, at: Id, field: usize, ty: Id, why: Lack) -> Unfilled {
        let checker = self.checker;
        let (head, args) = self.arena.generic_parts(at);
        let declared = checker.declared_fields(self.arena, head);
        let (field, declared_type, _) = &declared.fields[field];
        // (Of a type that grows: the type that declares the field, the
        // field as it declares it; but a field whose declared type is a
        // parameter, `v: a`, holds the growing type, named as it holds it.)
        let grows = matches!(why, Lack::Grows);
        let record = match grows || args.is_empty() {
            true => resolve(head.name),
            false => shown_short(checker, &Type::Generic(head, self.arena.to_types(&args))),
        };
        let field_type = match (grows, declared_type) {
            (true, Type::Var(_) | Type::Rigid(_)) | (false, _) => self.arena.to_type(ty),
            (true, _) => checker.with_names(declared_type, &checker.tables.named_type_params(head)),
        };
        Unfilled {
            record,
            field: resolve(*field),
            in_variant: declared.in_variant,
            field_type: shown_short(checker, &field_type),
            why,
            nested: false,
        }
    }
}
