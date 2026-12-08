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

use super::*;
use crate::builtins::registry::decoding::{
    ARGUMENT_DEPTH_LIMIT, ARGUMENT_SIZE_LIMIT, Decoded, Family, Kind, Leaf, named_leaf,
};
use crate::defs::TypeId;
use crate::typeinfo::{FieldType, Fitted, Shaped};

/// A type in an [`Arena`]: two equal types have one id.
pub(crate) type Id = u32;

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

/// A type of an [`Arena`] as [`Family::lacks`] reads it.
#[derive(Clone, Copy)]
struct Field<'a>(&'a TypeChecker, &'a Arena, Id);

impl Decoded for Field<'_> {
    fn kind(self) -> Kind {
        self.0.field_kind(self.1, self.2)
    }

    fn parts(self) -> Vec<Self> {
        (self.0.parts_of(self.1, self.2).iter())
            .map(|part| Field(self.0, self.1, *part))
            .collect()
    }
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
    no_decoder_given: HashMap<Id, Option<Id>>,
    nested: HashMap<Id, Rc<[Id]>>,
    read: HashMap<Id, Rc<[Id]>>,
    read_params: HashMap<TypeId, Rc<[bool]>>,
    outer: HashMap<Id, Rc<[Id]>>,
    impl_at: HashMap<Id, bool>,
    patterns: HashMap<TypeId, Rc<Patterns>>,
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
    /// (`Tables::decoded_field_type`).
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
    /// (`Tables::decoded_field_type`'s `Err`).
    pub(super) fn no_decoder_in(&self, arena: &mut Arena, id: Id) -> Option<Id> {
        if let Some(known) = arena.no_decoder.get(&id) {
            return *known;
        }
        let found = match self.field_kind(arena, id) {
            Kind::Lacking => Some(id),
            // (A type a written impl decodes is the impl's, its parts not
            // looked into, as at the top: `D(Map(Int, String))`; but for
            // a function type, which no decoded type holds, as no type
            // value does, and those its header asks `json.Decode` of,
            // whose decoders the impl is given: `Map(Int, Int)` of
            // `Pair(Map(Int, Int))` by `Pair(a) where a: json.Decode`.)
            Kind::Applied if self.impl_decodes(arena, id) => {
                self.function_in(arena, id).or_else(|| {
                    (self.asked_to_decode(arena, id).iter())
                        .find_map(|part| self.no_decoder_given(arena, *part))
                })
            }
            _ => {
                let parts = self.parts_of(arena, id);
                (parts.iter()).find_map(|part| self.no_decoder_in(arena, *part))
            }
        };
        arena.no_decoder.insert(id, found);
        found
    }

    /// The part of `id`, a type an impl is given the decoder of, that no
    /// decoder has, if one: as in a field (`no_decoder_in`), but a record
    /// or an enum type of the program that no written impl decodes is
    /// looked into by its fields, on the walk into the types decoding
    /// builds (`decoded_nested`), as at the top: field `v` of
    /// `B(Set(Int))` in `Pair(B(Set(Int)))`.
    fn no_decoder_given(&self, arena: &mut Arena, id: Id) -> Option<Id> {
        if let Some(known) = arena.no_decoder_given.get(&id) {
            return *known;
        }
        let found = match self.field_kind(arena, id) {
            Kind::Applied if self.decode_impl_at(arena, id) => self.no_decoder_in(arena, id),
            Kind::Lacking => Some(id),
            Kind::Applied | Kind::Record | Kind::Enum | Kind::Leaf(_) | Kind::Param => None,
            _ => {
                let parts = self.parts_of(arena, id);
                (parts.iter()).find_map(|part| self.no_decoder_given(arena, *part))
            }
        };
        arena.no_decoder_given.insert(id, found);
        found
    }

    /// The parts of `id`, a type a written impl decodes, that the header
    /// of an impl fitting it asks `json.Decode` of (`where a:
    /// json.Decode`), each where its variable stands.
    fn asked_to_decode(&self, arena: &mut Arena, id: Id) -> Vec<Id> {
        let tr = TraitKey::builtin("Decode");
        let (head, _) = arena.generic_parts(id);
        if !self.asks_parts(tr, head) {
            return Vec::new();
        }
        let ty = arena.to_type(id);
        let mut asked = Vec::new();
        for key in self.impls_fitting(tr, head, Some(&ty), &[]) {
            let mapping = self.impl_vars_at(key, &ty, &[]);
            for pred in self.tables.impl_preds.get(&key).into_iter().flatten() {
                if let Pred::Trait {
                    tr: bound,
                    subject: Type::Var(v),
                    ..
                } = pred
                    && Self::is_decode(*bound)
                    && let Some(part) = mapping.get(v)
                {
                    asked.push(arena.intern(part));
                }
            }
        }
        asked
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
    /// decoder has, builds (`Tables::decoded_field_type`'s `records`),
    /// each once, in the order that gives them.
    fn decoded_nested(&self, arena: &mut Arena, id: Id) -> Rc<[Id]> {
        if let Some(known) = arena.nested.get(&id) {
            return known.clone();
        }
        let found: Rc<[Id]> = match self.field_kind(arena, id) {
            Kind::Record | Kind::Enum => Rc::new([id]),
            Kind::Leaf(_) | Kind::Param | Kind::Lacking => Rc::new([]),
            // (A type a written impl decodes is the impl's: its parts are
            // built by the impl, looked into only where an impl's header
            // asks something of them, `where a: json.Decode`, as at the
            // top: `B(..)` of `D(List(B(Map(Int, String))))`.)
            Kind::Applied
                if self.impl_decodes(arena, id)
                    && !self.asks_parts(TraitKey::builtin("Decode"), arena.generic_parts(id).0) =>
            {
                Rc::new([id])
            }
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

    /// The named types `id`, a field's type, holds where a decoder reads
    /// them first: itself, or through a list, an option, a map's values and
    /// a tuple's parts, and in a type argument of a type with a written
    /// `json.Decode` impl that the impl reads (`read_params`); not in one of
    /// another type, `G(Int)` of `Q(G(Int))`: a field of `Q` reads it, if
    /// one does, as the walk into `Q` finds. Each once.
    pub(super) fn read_in(&self, arena: &mut Arena, id: Id) -> Rc<[Id]> {
        if let Some(known) = arena.read.get(&id) {
            return known.clone();
        }
        let found = match arena.node(id).clone() {
            Node::Generic(head, args) if head == crate::typeinfo::ty::OPTION && args.len() == 1 => {
                self.read_in(arena, args[0])
            }
            Node::Generic(head, args)
                if !args.is_empty() && self.has_decode_impl(arena.refs[&head]) =>
            {
                let read = match arena.read_params.get(&head) {
                    Some(read) => read.clone(),
                    None => {
                        let read: Rc<[bool]> = (self.read_params_of(arena.refs[&head])).into();
                        arena.read_params.insert(head, read.clone());
                        read
                    }
                };
                let mut parts = vec![Rc::from([id])];
                for (at, arg) in args.iter().enumerate() {
                    if read.get(at).copied().unwrap_or(true) {
                        parts.push(self.read_in(arena, *arg));
                    }
                }
                joined(parts, None)
            }
            Node::Generic(..) => Rc::new([id]),
            Node::List(_) | Node::Set(_) | Node::Channel(_) | Node::Map(..) | Node::Tuple(_) => {
                let parts = self.parts_of(arena, id);
                let parts = (parts.iter())
                    .map(|part| self.read_in(arena, *part))
                    .collect();
                joined(parts, None)
            }
            _ => Rc::new([]),
        };
        arena.read.insert(id, found.clone());
        found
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

    /// What a decoder of `family` lacks of `id`, the type of a field: the
    /// part no decoder has (shown, and whether it is a map with other
    /// keys than strings), or a leaf or an enum type the family has none
    /// for; and the record and enum types decoding it builds, each once.
    /// `seen`: the walk's, which knows the types with written impls.
    pub(super) fn judged_field(
        &self,
        arena: &mut Arena,
        id: Id,
        family: Family,
        seen: &mut super::decodable::Instances,
    ) -> (Option<String>, bool, Rc<[Id]>) {
        if let Some(part) = self.no_decoder_in(arena, id) {
            let part = arena.to_type(part);
            let map_key = super::builtin_checks::map_with_other_keys(&part);
            let part = crate::builtins::registry::decoding::shown_short(self, &part);
            return (Some(part), map_key, Rc::new([]));
        }
        let nested = self.decoded_nested(arena, id);
        let lacking = (family.lacks(Field(self, arena, id)))
            .map(|leaf| self.written_builtin(leaf))
            .or_else(|| self.lacking_enum(arena, &nested, family, seen));
        (lacking, false, nested)
    }

    /// The first enum type of `nested` that no written impl decodes, as
    /// a family that decodes no enum names it.
    fn lacking_enum(
        &self,
        arena: &mut Arena,
        nested: &[Id],
        family: Family,
        seen: &mut super::decodable::Instances,
    ) -> Option<String> {
        for at in nested {
            let (head, _) = arena.generic_parts(*at);
            if self.tables.is_enum(head)
                && !(seen.has_impl(head.id, || self.has_decode_impl(head))
                    && self.decode_impl_at(arena, *at))
            {
                return (!family.decodes_enums()).then(|| self.written_type(head));
            }
        }
        None
    }
}
