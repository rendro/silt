//! What a value knows of its type at run time.
//!
//! A record or variant value carries its type as an [`Arc<TypeInfo>`]:
//! the type's id (the [`TypeId`] of its definition), the name it prints
//! with, and its variants or fields. Equality, ordering and hashing of
//! variants use the type's id and the variant's ordinal, the position of
//! its declaration, so two enums with variants of one name stay apart and
//! an enum's order is its declaration order whatever else the program
//! declares.
//!
//! A record value holds its fields in the order its type lists them,
//! which is the order of the declaration, so the compiler reads a field
//! of a record whose type it knows at its place there.
//!
//! The compiler builds a [`TypeInfo`] for each type of the program and
//! hands the VM a [`TypeTable`] of them; the builtin types have theirs in
//! a table of their own, with fixed ids ([`ty`]) and fixed variants
//! ([`bv`]), so a builtin builds `Some(x)` as `Value::variant(bv::SOME,
//! ..)`.

use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use crate::builtins::registry::decoding::read_as_record;
use crate::defs::{DefId, TypeId};
use crate::value::Value;

/// A type as values see it at run time.
#[derive(Debug)]
pub struct TypeInfo {
    pub id: TypeId,
    /// The name the type prints with: its name, or, when two types of
    /// the program have that name, its module's name and its name
    /// (`a.Pt`).
    pub name: String,
    pub shape: Shape,
    /// The names of a generic type's parameters (`a` of `type Box(a)`),
    /// which a message writes a field's declared type with.
    pub(crate) params: Vec<String>,
}

/// What a type's values are made of.
#[derive(Debug)]
pub enum Shape {
    /// An enum: its variants in declaration order.
    Enum(Vec<VariantInfo>),
    /// A record: its fields in declaration order, which is the order a
    /// record value holds them in,
    /// with the type of each as far as the decoders of `json.parse` and
    /// `toml.parse` are concerned (a generic type's over its type
    /// parameters, `FieldType::Param`). The fields of a builtin record
    /// have none (`FieldType::undecoded`): the decoders refuse such a
    /// type before they read a field.
    Record(Vec<(String, FieldType)>),
    /// A type whose values are not records or variants (`Int`, `List`).
    Opaque,
    /// A type applied to types, or a tuple of types (`List(Int)`,
    /// `(Int, String)`, `Box(Int)`), as the value a `type a` parameter
    /// is given ([`TypeInfo::applied`]), with the type as the decoders
    /// see it. Its id is its head's (`List`, `Tuple`, `Box`) and its
    /// name the type as silt writes it; no value has it as its type.
    Applied(FieldType),
}

/// One variant of an enum.
#[derive(Debug)]
pub struct VariantInfo {
    pub name: String,
    pub arity: u16,
    /// The type of each of its fields, as for a record's fields: what
    /// `json.parse` decodes them as. A builtin enum's variants have
    /// none a decoder reads (`FieldType::undecoded`): the decoders
    /// refuse such a type before they read a field.
    pub fields: Vec<FieldType>,
}

impl TypeInfo {
    /// The enum `name` with the id `id` and the variants `(name, arity)`,
    /// which prints under its name.
    pub fn new_enum(id: TypeId, name: &str, variants: &[(&str, u16)]) -> Arc<TypeInfo> {
        Arc::new(TypeInfo {
            id,
            name: name.to_string(),
            params: Vec::new(),
            shape: Shape::Enum(
                variants
                    .iter()
                    .map(|(name, arity)| VariantInfo {
                        name: (*name).to_string(),
                        arity: *arity,
                        fields: vec![FieldType::undecoded(); *arity as usize],
                    })
                    .collect(),
            ),
        })
    }

    /// The type `head` applied to the types `args`, each a type's value
    /// (a `TypeDescriptor`): `List` and
    /// `Int`, `List(Int)`; the head of a tuple of types is `Tuple`.
    pub fn applied(head: &TypeInfo, args: &[Value]) -> Arc<TypeInfo> {
        let (names, fields): (Vec<&str>, Vec<FieldType>) =
            args.iter().map(type_value_parts).unzip();
        // (The builtin heads the decoders read: any other is a generic
        // type of the program.)
        let builtin = match head.is_builtin() {
            true => head.name.as_str(),
            false => "",
        };
        let name = match builtin {
            "Tuple" => format!("({})", names.join(", ")),
            _ => format!("{}({})", head.name, names.join(", ")),
        };
        let field = match (builtin, &fields[..]) {
            ("List", [t]) => FieldType::List(Box::new(t.clone())),
            ("Option", [t]) => FieldType::Option(Box::new(t.clone())),
            ("Map", [FieldType::String, t]) => FieldType::Map(Box::new(t.clone())),
            ("Tuple", _) => FieldType::Tuple(fields),
            // A generic record or enum type of the program.
            ("", _) if matches!(head.shape, Shape::Record(_) | Shape::Enum(_)) => {
                FieldType::Applied(head.id, fields)
            }
            _ => FieldType::NoDecoder(head.id, fields),
        };
        Arc::new(TypeInfo {
            id: head.id,
            name,
            shape: Shape::Applied(field),
            params: Vec::new(),
        })
    }

    /// The record type `name` with the id `id` and the fields `fields`.
    pub fn new_record(id: TypeId, name: &str, fields: Vec<(String, FieldType)>) -> Arc<TypeInfo> {
        Arc::new(TypeInfo {
            id,
            name: name.to_string(),
            shape: Shape::Record(fields),
            params: Vec::new(),
        })
    }

    /// The variants of an enum; none for any other type.
    pub fn variants(&self) -> &[VariantInfo] {
        match &self.shape {
            Shape::Enum(variants) => variants,
            _ => &[],
        }
    }

    /// The fields of a record; none for any other type.
    pub fn fields(&self) -> &[(String, FieldType)] {
        match &self.shape {
            Shape::Record(fields) => fields,
            _ => &[],
        }
    }

    /// Whether this is a builtin type: one of the first definitions,
    /// which a program's types come after.
    pub fn is_builtin(&self) -> bool {
        (self.id.0.0 as usize) < crate::defs::builtin_types().len()
    }

    /// Where a record of the type holds its field `name`.
    pub fn field_index(&self, name: &str) -> Option<usize> {
        self.fields().iter().position(|(field, _)| field == name)
    }
}

/// The declared type of a record field, as far as the decoders of
/// `json.parse`, `toml.parse` and `postgres.query` are concerned.
///
/// Both decoders must produce, for every variant, a value of exactly the
/// described type or an error. `Unsupported` is a type no decoder exists
/// for: decoding such a field is an error.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FieldType {
    Int,
    Float,
    String,
    Bool,
    List(Box<FieldType>),
    Option(Box<FieldType>),
    /// `Map(String, T)`.
    Map(Box<FieldType>),
    /// `Map(k, T)` of a generic type whose `i`th type parameter is `k`:
    /// at its arguments, `Map(String, T)` if `k` is `String`, else a
    /// type without a decoder.
    KeyedMap(u16, Box<FieldType>),
    Tuple(Vec<FieldType>),
    /// A record type of the program without type parameters.
    Record(TypeId),
    /// An enum type of the program without type parameters. Only the
    /// json decoders have it; to the toml decoders it is a type without
    /// a decoder.
    Enum(TypeId),
    /// A generic record or enum type of the program at its type
    /// arguments (`Box(Int)`): its fields are decoded as the type
    /// declares them, each type parameter the argument at its place.
    Applied(TypeId, Vec<FieldType>),
    /// The `i`th type parameter of the generic type whose field this
    /// is (`v: a` of `type Box(a)`), which an `Applied` type gives. Left
    /// alone it is a type without a decoder.
    Param(u16),
    Date,
    Time,
    DateTime,
    /// `url.Url`: a string read by `url.parse`. The json, toml and
    /// postgres decoders have it.
    Url,
    /// `Bytes`. Only the postgres decoder has it (from a `bytea`
    /// column); to the json and toml decoders it is a type without a
    /// decoder.
    Bytes,
    /// `json.Value`: the document as it is. Only the json decoders
    /// have it; to the toml decoders it is a type without a decoder.
    JsonValue,
    /// A type no decoder has, by its type and the types it holds
    /// (`Set(T)`, `Fn(A) -> B`, `Map(Int, T)`, `()`, a builtin enum): an
    /// impl's pattern is fitted to it part by part, as the checker unifies
    /// them, so two such types differ where their types do.
    NoDecoder(TypeId, Vec<FieldType>),
    /// A field type without a decoder; carries the type as written in
    /// the record declaration.
    Unsupported(String),
}

impl FieldType {
    /// The type of a field no decoder is ever asked for: a builtin
    /// record's.
    fn undecoded() -> FieldType {
        FieldType::Unsupported(String::new())
    }

    /// The type as silt writes it, a record or an enum type by the name
    /// `record_name` gives its id.
    pub fn shown(&self, record_name: &dyn Fn(TypeId) -> String) -> String {
        let shown = |t: &FieldType| t.shown(record_name);
        match self {
            FieldType::Int => "Int".into(),
            FieldType::Float => "Float".into(),
            FieldType::String => "String".into(),
            FieldType::Bool => "Bool".into(),
            FieldType::Bytes => "Bytes".into(),
            FieldType::Date => "time.Date".into(),
            FieldType::Time => "time.Time".into(),
            FieldType::DateTime => "time.DateTime".into(),
            FieldType::Url => "url.Url".into(),
            FieldType::JsonValue => "json.Value".into(),
            FieldType::List(t) => format!("List({})", shown(t)),
            FieldType::Option(t) => format!("Option({})", shown(t)),
            FieldType::Map(t) => format!("Map(String, {})", shown(t)),
            FieldType::KeyedMap(_, t) => format!("Map(_, {})", shown(t)),
            FieldType::Tuple(ts) => {
                let parts: Vec<String> = ts.iter().map(shown).collect();
                format!("({})", parts.join(", "))
            }
            FieldType::Record(id) | FieldType::Enum(id) => record_name(*id),
            FieldType::Applied(id, args) => {
                let parts: Vec<String> = args.iter().map(shown).collect();
                format!("{}({})", record_name(*id), parts.join(", "))
            }
            FieldType::NoDecoder(id, ts) => {
                let parts: Vec<String> = ts.iter().map(shown).collect();
                match (record_name(*id), parts.split_last()) {
                    (name, Some((result, params))) if name == "Fn" => {
                        format!("Fn({}) -> {result}", params.join(", "))
                    }
                    (name, None) => name,
                    (name, Some(_)) => format!("{name}({})", parts.join(", ")),
                }
            }
            // (A type parameter no type argument gave.)
            FieldType::Param(_) => "_".into(),
            FieldType::Unsupported(declared) => declared.clone(),
        }
    }

    /// Whether the type `actual` is one the impl written for the type
    /// `self` stands for, `self` being a type argument of its type
    /// (`Int` of `trait json.Decode for Box(Int)`): each type parameter
    /// of the impl (`Param`) stands for any type. `actual` is a type,
    /// or one a decoder's walk keeps by id ([`Fitted`]).
    pub(crate) fn fits<'t, A: Fitted<'t>>(&self, actual: A) -> bool {
        let all = |patterns: &[FieldType], actuals: Vec<A>| {
            patterns.len() == actuals.len()
                && (patterns.iter().zip(actuals)).all(|(pattern, actual)| pattern.fits(actual))
        };
        match (self, actual.shaped()) {
            (FieldType::Param(_), _) => true,
            (FieldType::List(p), Shaped::List(a))
            | (FieldType::Option(p), Shaped::Option(a))
            | (FieldType::Map(p) | FieldType::KeyedMap(_, p), Shaped::Map(a)) => p.fits(a),
            // (Its key a type parameter, a map fits whatever its keys.)
            (FieldType::KeyedMap(_, p), Shaped::NoDecoder(head, actuals))
                if head == FieldType::map_head() && actuals.len() == 2 =>
            {
                actuals.into_iter().last().is_some_and(|a| p.fits(a))
            }
            (FieldType::Tuple(ps), Shaped::Tuple(actuals)) => all(ps, actuals),
            (FieldType::Applied(p, ps), Shaped::Applied(a, actuals))
            | (FieldType::NoDecoder(p, ps), Shaped::NoDecoder(a, actuals)) => {
                *p == a && all(ps, actuals)
            }
            // (A walk keeps a type no decoder has whole.)
            (pattern, Shaped::Whole(actual)) if matches!(*actual, FieldType::NoDecoder(..)) => {
                pattern.fits(&*actual)
            }
            // (A type known by no more than its text fits a type
            // parameter only.)
            (FieldType::Unsupported(_), _) => false,
            (pattern, Shaped::Whole(actual)) => *pattern == *actual,
            _ => false,
        }
    }

    /// The type with each type parameter in it the type argument at its
    /// place in `args`: a field of a generic type at those arguments.
    /// (A type without parameters is itself.)
    pub fn instantiated<'t>(&'t self, args: &[FieldType]) -> std::borrow::Cow<'t, FieldType> {
        use std::borrow::Cow;
        if args.is_empty() || !self.has_param() {
            return Cow::Borrowed(self);
        }
        let at = |t: &FieldType| Box::new(t.instantiated(args).into_owned());
        Cow::Owned(match self {
            FieldType::Param(i) => match args.get(*i as usize) {
                Some(arg) => arg.clone(),
                None => self.clone(),
            },
            FieldType::List(t) => FieldType::List(at(t)),
            FieldType::Option(t) => FieldType::Option(at(t)),
            FieldType::Map(t) => FieldType::Map(at(t)),
            FieldType::KeyedMap(i, t) => match args.get(*i as usize) {
                Some(FieldType::String) => FieldType::Map(at(t)),
                Some(key) => FieldType::NoDecoder(FieldType::map_head(), vec![key.clone(), *at(t)]),
                None => FieldType::Unsupported(String::new()),
            },
            FieldType::Tuple(ts) => FieldType::Tuple(
                ts.iter()
                    .map(|t| t.instantiated(args).into_owned())
                    .collect(),
            ),
            FieldType::Applied(id, ts) => FieldType::Applied(
                *id,
                ts.iter()
                    .map(|t| t.instantiated(args).into_owned())
                    .collect(),
            ),
            FieldType::NoDecoder(id, ts) => FieldType::NoDecoder(
                *id,
                ts.iter()
                    .map(|t| t.instantiated(args).into_owned())
                    .collect(),
            ),
            other => other.clone(),
        })
    }

    /// Whether a type parameter is in the type.
    pub(crate) fn has_param(&self) -> bool {
        match self {
            FieldType::Param(_) | FieldType::KeyedMap(..) => true,
            FieldType::List(t) | FieldType::Option(t) | FieldType::Map(t) => t.has_param(),
            FieldType::Tuple(ts) | FieldType::Applied(_, ts) | FieldType::NoDecoder(_, ts) => {
                ts.iter().any(Self::has_param)
            }
            _ => false,
        }
    }

    /// The id of `Map`, the head of a map type no decoder has.
    pub(crate) fn map_head() -> TypeId {
        crate::types::TypeRef::builtin("Map").id
    }

    /// The record and enum types the type names, a generic type's type
    /// arguments too (not those named by the fields of those types),
    /// added to `out`.
    pub fn records(&self, out: &mut Vec<TypeId>) {
        let mut instances = Vec::new();
        self.instances(&mut instances);
        for (id, args) in instances {
            out.push(id);
            args.iter().for_each(|t| t.records(out));
        }
    }

    /// The record and enum types the type names, each with the type
    /// arguments it is given (none for a type without parameters), added
    /// to `out`: not those named by the fields of those types, nor those
    /// a generic type is given (which its fields name, if they decode
    /// them).
    pub fn instances<'t>(&'t self, out: &mut Vec<(TypeId, &'t [FieldType])>) {
        match self {
            FieldType::Record(id) | FieldType::Enum(id) => out.push((*id, &[])),
            FieldType::Applied(id, args) => out.push((*id, args)),
            FieldType::List(t)
            | FieldType::Option(t)
            | FieldType::Map(t)
            | FieldType::KeyedMap(_, t) => t.instances(out),
            FieldType::Tuple(ts) | FieldType::NoDecoder(_, ts) => {
                ts.iter().for_each(|t| t.instances(out))
            }
            _ => {}
        }
    }
}

/// The type arguments an impl written for some instantiations of a type
/// is fitted to (`FieldType::fits`): types, or the types a decoder's
/// walk keeps by id.
pub(crate) trait Arguments {
    fn count(&self) -> usize;

    /// Whether the argument at `i` is one `pattern` stands for.
    fn fit(&self, i: usize, pattern: &FieldType) -> bool;
}

impl Arguments for &[FieldType] {
    fn count(&self) -> usize {
        self.len()
    }

    fn fit(&self, i: usize, pattern: &FieldType) -> bool {
        pattern.fits(&self[i])
    }
}

/// A type as an impl's pattern is fitted to it (`FieldType::fits`): its
/// outermost part, with the types in it.
pub(crate) enum Shaped<'t, A> {
    List(A),
    Option(A),
    Map(A),
    Tuple(Vec<A>),
    Applied(TypeId, Vec<A>),
    NoDecoder(TypeId, Vec<A>),
    /// Any other type, compared whole.
    Whole(std::borrow::Cow<'t, FieldType>),
}

/// A type an impl's pattern is fitted to: a `FieldType`, or a type of a
/// decoder's walk by its id.
pub(crate) trait Fitted<'t>: Sized {
    fn shaped(self) -> Shaped<'t, Self>;
}

impl<'t> Fitted<'t> for &'t FieldType {
    fn shaped(self) -> Shaped<'t, Self> {
        match self {
            FieldType::List(t) => Shaped::List(t),
            FieldType::Option(t) => Shaped::Option(t),
            FieldType::Map(t) => Shaped::Map(t),
            FieldType::Tuple(ts) => Shaped::Tuple(ts.iter().collect()),
            FieldType::Applied(id, ts) => Shaped::Applied(*id, ts.iter().collect()),
            FieldType::NoDecoder(id, ts) => Shaped::NoDecoder(*id, ts.iter().collect()),
            other => Shaped::Whole(std::borrow::Cow::Borrowed(other)),
        }
    }
}

/// The primitive type `id` (`Int`, `Float`, `String`, `Bool`), if it is
/// one.
pub(crate) fn primitive(id: TypeId) -> Option<FieldType> {
    let kinds = crate::types::canonical::kind_types();
    Some(match id {
        id if id == kinds.int => FieldType::Int,
        id if id == kinds.float => FieldType::Float,
        id if id == kinds.string => FieldType::String,
        id if id == kinds.bool => FieldType::Bool,
        _ => return None,
    })
}

/// The name of the type whose value `value` is, and the type as the
/// decoders see it.
fn type_value_parts(value: &Value) -> (&str, FieldType) {
    match value {
        Value::TypeDescriptor(info) => {
            let field = match (&info.shape, info.id) {
                (Shape::Applied(field), _) => field.clone(),
                (_, id) if let Some(primitive) = primitive(id) => primitive,
                (_, id) if let Some(leaf) = crate::builtins::registry::decoding::named_leaf(id) => {
                    leaf
                }
                // A type of the program without its arguments: the
                // checker gives a decoder a generic one only at its
                // arguments (`Applied`, above).
                (Shape::Record(_), id) if !info.is_builtin() => FieldType::Record(id),
                // (The records of time a decoder reads back as records.)
                (Shape::Record(_), id) if read_as_record(id) => FieldType::Record(id),
                (Shape::Enum(_), id) if !info.is_builtin() => FieldType::Enum(id),
                (_, id) => FieldType::NoDecoder(id, Vec::new()),
            };
            (&info.name, field)
        }
        other => unreachable!("a type's value, not {other:?}"),
    }
}

/// The variant of a variant value: its type and the position of its
/// declaration in the type.
#[derive(Clone)]
pub struct Tag {
    ty: Arc<TypeInfo>,
    ordinal: u16,
}

impl Tag {
    /// The `ordinal`th variant of the enum `ty`, which has one there, or
    /// this panics, in every build: a host function builds values with
    /// it, and a variant at a place its enum has none has no name to show.
    pub fn new(ty: Arc<TypeInfo>, ordinal: u16) -> Tag {
        assert!(
            (ordinal as usize) < ty.variants().len(),
            "Tag::new: `{}` has {} variants, none at place {ordinal}",
            ty.name,
            ty.variants().len()
        );
        Tag { ty, ordinal }
    }

    /// The variant of the enum `ty` named `name`.
    pub(crate) fn named(ty: &Arc<TypeInfo>, name: &str) -> Option<Tag> {
        let ordinal = ty.variants().iter().position(|v| v.name == name)?;
        Some(Tag::new(
            ty.clone(),
            u16::try_from(ordinal).expect("the checker refuses more than 65,536 variants"),
        ))
    }

    pub(crate) fn ty(&self) -> &Arc<TypeInfo> {
        &self.ty
    }

    /// The type alone.
    pub(crate) fn into_ty(self) -> Arc<TypeInfo> {
        self.ty
    }

    pub(crate) fn type_id(&self) -> TypeId {
        self.ty.id
    }

    pub(crate) fn ordinal(&self) -> u16 {
        self.ordinal
    }

    pub fn name(&self) -> &str {
        &self.ty.variants()[self.ordinal as usize].name
    }

    pub(crate) fn arity(&self) -> usize {
        self.ty.variants()[self.ordinal as usize].arity as usize
    }

    /// Whether this is the builtin variant `variant`.
    pub fn is(&self, variant: BuiltinVariant) -> bool {
        self.ty.id == variant.ty && self.ordinal == variant.ordinal
    }
}

impl PartialEq for Tag {
    fn eq(&self, other: &Tag) -> bool {
        self.ty.id == other.ty.id && self.ordinal == other.ordinal
    }
}

impl Eq for Tag {}

impl PartialOrd for Tag {
    fn partial_cmp(&self, other: &Tag) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Variants of one type order by declaration; variants of two types
/// (which a program cannot compare) by their types' ids.
impl Ord for Tag {
    fn cmp(&self, other: &Tag) -> std::cmp::Ordering {
        (self.ty.id, self.ordinal).cmp(&(other.ty.id, other.ordinal))
    }
}

impl Hash for Tag {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.ty.id.hash(state);
        self.ordinal.hash(state);
    }
}

impl fmt::Display for Tag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl fmt::Debug for Tag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl From<BuiltinVariant> for Tag {
    fn from(variant: BuiltinVariant) -> Tag {
        variant.tag()
    }
}

/// A variant of a builtin enum, by its type's fixed id and its ordinal.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct BuiltinVariant {
    pub ty: TypeId,
    pub ordinal: u16,
}

impl BuiltinVariant {
    pub const fn new(ty: TypeId, ordinal: u16) -> BuiltinVariant {
        BuiltinVariant { ty, ordinal }
    }

    pub fn tag(self) -> Tag {
        Tag::new(builtin_type(self.ty).clone(), self.ordinal)
    }
}

/// The types of a program, by id, as the compiler describes them to the
/// VM. A builtin type is not in it: [`TypeTable::get`] finds those in
/// the builtin table.
#[derive(Debug, Clone, Default)]
pub struct TypeTable {
    types: HashMap<TypeId, Arc<TypeInfo>>,
}

impl TypeTable {
    pub fn get(&self, id: TypeId) -> Option<&Arc<TypeInfo>> {
        self.types
            .get(&id)
            .or_else(|| builtin_types().get(id.0.0 as usize))
    }

    /// Enter the description of a program's type. `get` finds a builtin
    /// type by its id as an index of the builtin table, which is sound
    /// because a program's definitions have ids after every builtin
    /// definition (see the test `program_ids_follow_the_builtin_ids`).
    pub fn insert(&mut self, info: Arc<TypeInfo>) {
        debug_assert!(
            builtin_types().get(info.id.0.0 as usize).is_none(),
            "a program's type has the id of a builtin type"
        );
        self.types.insert(info.id, info);
    }

    /// Take in the types of `other`; a type of both keeps `other`'s
    /// description.
    pub fn extend(&mut self, other: &TypeTable) {
        for (id, info) in &other.types {
            self.types.insert(*id, info.clone());
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<TypeInfo>> {
        self.types.values()
    }
}

/// The builtin types values are built of, each with its variants:
/// [`ty`] numbers the types and [`bv`] the variants of each by their
/// place, and [`RUNTIME_BUILTIN_TYPES`] names the types.
macro_rules! builtin_types {
    ($($ty:ident $name:literal [$($variants:tt)*],)*) => {
        /// The ids of the builtin types values are built of: the first
        /// definitions of the builtins ([`crate::defs::builtin_types`]
        /// begins with [`RUNTIME_BUILTIN_TYPES`]).
        // Every builtin type has its id here, also those of features this
        // build leaves out: an id is a place in the table.
        #[cfg_attr(
            not(all(feature = "http", feature = "postgres", feature = "tcp")),
            allow(dead_code)
        )]
        pub(crate) mod ty {
            use crate::defs::{DefId, TypeId};

            builtin_types!(@ty 0; $($ty)*);

            /// The type of the run time's own marker value, which no program
            /// can name: an id past any definition.
            pub(crate) const MAP_ERROR: TypeId = TypeId(DefId(u32::MAX - 1));
        }

        /// The variants of the builtin enums, and of the builtin handle
        /// types a builtin builds as variants (`PgPool(id)`).
        // Every variant of a builtin enum has its id here, also those of
        // features this build leaves out: an id is a place in its enum.
        #[cfg_attr(
            not(all(feature = "http", feature = "postgres", feature = "tcp")),
            allow(dead_code)
        )]
        pub mod bv {
            use super::{BuiltinVariant, ty};

            $(builtin_types!(@bv $ty 0; $($variants)*);)*
        }

        /// The builtin types whose ids are the constants of [`ty`], in that
        /// order.
        pub(crate) const RUNTIME_BUILTIN_TYPES: &[&str] = &[$($name),*];
    };
    (@ty $n:expr;) => {};
    (@ty $n:expr; $ty:ident $($rest:ident)*) => {
        pub(crate) const $ty: TypeId = TypeId(DefId($n));
        builtin_types!(@ty $n + 1; $($rest)*);
    };
    (@bv $ty:ident $n:expr;) => {};
    (@bv $ty:ident $n:expr; pub $variant:ident $(, $($rest:tt)*)?) => {
        pub const $variant: BuiltinVariant = BuiltinVariant::new(ty::$ty, $n);
        builtin_types!(@bv $ty $n + 1; $($($rest)*)?);
    };
    (@bv $ty:ident $n:expr; $variant:ident $(, $($rest:tt)*)?) => {
        pub(crate) const $variant: BuiltinVariant = BuiltinVariant::new(ty::$ty, $n);
        builtin_types!(@bv $ty $n + 1; $($($rest)*)?);
    };
}

builtin_types! {
    RESULT "Result" [pub OK, pub ERR],
    OPTION "Option" [pub SOME, pub NONE],
    STEP "Step" [STOP, CONTINUE],
    CHANNEL_RESULT "ChannelResult" [MESSAGE, EMPTY, CLOSED],
    CHANNEL_OP "ChannelOp" [RECV, SEND],
    WEEKDAY "Weekday" [MONDAY, TUESDAY, WEDNESDAY, THURSDAY, FRIDAY, SATURDAY, SUNDAY],
    METHOD "Method" [GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS],
    IO_ERROR "IoError" [IO_NOT_FOUND, IO_FOLDER_NOT_FOUND, IO_PERMISSION_DENIED, IO_ALREADY_EXISTS,
        IO_INVALID_INPUT, IO_INTERRUPTED, IO_UNEXPECTED_EOF, IO_WRITE_ZERO, IO_OTHER],
    JSON_ERROR "JsonError" [JSON_SYNTAX, JSON_TYPE_MISMATCH, JSON_MISSING_FIELD, JSON_OTHER],
    TOML_ERROR "TomlError" [TOML_SYNTAX, TOML_TYPE_MISMATCH, TOML_MISSING_FIELD, TOML_OTHER,
        TOML_UNKNOWN_FIELD],
    INT_ERROR "IntError" [INT_EMPTY, INT_INVALID_DIGIT, INT_OVERFLOW, INT_UNDERFLOW],
    HTTP_ERROR "HttpError" [HTTP_CONNECT, HTTP_TLS, HTTP_TIMEOUT, HTTP_INVALID_URL,
        HTTP_INVALID_RESPONSE, HTTP_CLOSED_EARLY, HTTP_TOO_MANY_REDIRECTS, HTTP_OTHER],
    REGEX_ERROR "RegexError" [REGEX_INVALID_PATTERN, REGEX_TOO_BIG],
    POSTGRES_ERROR "PostgresError" [PG_CONNECT, PG_TLS, PG_AUTH_FAILED, PG_QUERY, PG_TYPE_MISMATCH,
        PG_NO_SUCH_COLUMN, PG_CLOSED, PG_TIMEOUT, PG_TXN_ABORTED, PG_COMMIT_UNKNOWN, PG_OTHER],
    TCP_ERROR "TcpError" [TCP_CONNECT, TCP_BIND, TCP_TLS, TCP_CLOSED, TCP_TIMEOUT, TCP_OTHER],
    TIME_ERROR "TimeError" [TIME_PARSE_FORMAT, TIME_OUT_OF_RANGE, TIME_INVALID_FORMAT],
    BYTES_ERROR "BytesError" [BYTES_INVALID_UTF8, BYTES_INVALID_HEX, BYTES_INVALID_BASE64,
        BYTES_BYTE_OUT_OF_RANGE],
    PG_POOL "PgPool" [PG_POOL],
    PG_TX "PgTx" [PG_TX],
    PG_CURSOR "PgCursor" [PG_CURSOR],
    DATE "Date" [],
    TIME "Time" [],
    DATE_TIME "DateTime" [],
    DURATION "Duration" [],
    INSTANT "Instant" [],
    FILE_STAT "FileStat" [],
    RESPONSE "Response" [],
    REQUEST "Request" [],
    NOTIFICATION "Notification" [],
    FLOAT_ERROR "FloatError" [FLOAT_EMPTY, FLOAT_INVALID_DIGIT, FLOAT_OVERFLOW, FLOAT_UNDERFLOW,
        FLOAT_NOT_FINITE],
    CRYPTO_ERROR "CryptoError" [CRYPTO_INVALID_LENGTH, CRYPTO_OTHER],
    UUID_ERROR "UuidError" [UUID_INVALID],
    SELECTED "Selected" [RECEIVED, SENT],
    JSON_VALUE "Value" [pub JSON_NULL, JSON_BOOL, JSON_INT, JSON_FLOAT, JSON_STRING, JSON_ARRAY,
        JSON_OBJECT],
    CSV_ERROR "CsvError" [CSV_SYNTAX, CSV_TYPE_MISMATCH, CSV_MISSING_FIELD, CSV_OTHER],
    URL_ERROR "UrlError" [URL_INVALID, URL_INVALID_PART],
    RUNTIME_ERROR "RuntimeError" [],
    SIGNAL "Signal" [SIGNAL_INTERRUPT, SIGNAL_TERMINATE],
}

/// The variants of the builtin handle types a builtin builds as variants;
/// the builtin enums' variants are those of
/// [`crate::module::builtin_prelude_enum_variants_with_arity`] and
/// [`crate::module::builtin_error_enum_variants_with_arity`].
const HANDLE_VARIANTS: &[(&str, &[(&str, usize)])] = &[
    ("PgPool", &[("PgPool", 1)]),
    ("PgTx", &[("PgTx", 1)]),
    ("PgCursor", &[("PgCursor", 1)]),
];

/// The description of every builtin type, indexed by id.
fn builtin_types() -> &'static [Arc<TypeInfo>] {
    static TYPES: OnceLock<Vec<Arc<TypeInfo>>> = OnceLock::new();
    TYPES.get_or_init(|| {
        let enums: HashMap<&str, &[(&str, usize)]> =
            crate::module::builtin_prelude_enum_variants_with_arity()
                .iter()
                .chain(crate::module::builtin_error_enum_variants_with_arity())
                .chain(HANDLE_VARIANTS)
                .map(|(name, variants)| (*name, *variants))
                .collect();
        let registry = crate::builtins::registry::registry();
        let records: HashMap<&str, &[&str]> = registry
            .types()
            .filter_map(|(_, ty)| match &ty.shape {
                crate::builtins::registry::TypeShape::Record(fields) => {
                    Some((ty.name, fields.as_slice()))
                }
                crate::builtins::registry::TypeShape::Enum(_) => None,
            })
            .collect();
        crate::defs::builtin_types()
            .iter()
            .enumerate()
            .map(|(k, (name, _))| {
                let shape = match enums.get(name) {
                    Some(variants) => Shape::Enum(
                        variants
                            .iter()
                            .map(|(name, arity)| VariantInfo {
                                name: (*name).to_string(),
                                arity: u16::try_from(*arity)
                                    .expect("a builtin variant's arity fits"),
                                fields: vec![FieldType::undecoded(); *arity],
                            })
                            .collect(),
                    ),
                    None => match records.get(name) {
                        // An Instant and a Duration are decoded as the
                        // records of one Int they are written as.
                        Some(fields) if read_as_record(TypeId(DefId(k as u32))) => Shape::Record(
                            (fields.iter())
                                .map(|field| ((*field).to_string(), FieldType::Int))
                                .collect(),
                        ),
                        Some(fields) => Shape::Record(
                            fields
                                .iter()
                                .map(|field| ((*field).to_string(), FieldType::undecoded()))
                                .collect(),
                        ),
                        None => Shape::Opaque,
                    },
                };
                Arc::new(TypeInfo {
                    id: TypeId(DefId(k as u32)),
                    name: (*name).to_string(),
                    shape,
                    params: Vec::new(),
                })
            })
            .collect()
    })
}

/// The run time's own marker type (see [`ty::MAP_ERROR`]).
fn marker_types() -> &'static [Arc<TypeInfo>] {
    static TYPES: OnceLock<Vec<Arc<TypeInfo>>> = OnceLock::new();
    TYPES.get_or_init(|| {
        let name = "__MapMapTypeError__";
        vec![Arc::new(TypeInfo {
            id: ty::MAP_ERROR,
            name: name.to_string(),
            params: Vec::new(),
            shape: Shape::Enum(vec![VariantInfo {
                name: name.to_string(),
                arity: 0,
                fields: Vec::new(),
            }]),
        })]
    })
}

/// The description of the builtin type `id`. Panics on the id of a type
/// of a program.
pub(crate) fn builtin_type(id: TypeId) -> &'static Arc<TypeInfo> {
    let k = id.0.0 as usize;
    builtin_types().get(k).unwrap_or_else(|| {
        marker_types()
            .iter()
            .find(|info| info.id == id)
            .expect("a builtin type")
    })
}

/// The builtin type named `name`.
pub fn builtin_type_named(name: &str) -> Option<&'static Arc<TypeInfo>> {
    crate::defs::builtin_type_id(name).map(builtin_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first definition a program declares has an id after every
    /// builtin one, so `TypeTable::get` can find a builtin type by its id
    /// as an index.
    #[test]
    fn program_ids_follow_the_builtin_ids() {
        let mut defs = crate::typechecker::names::new_def_table();
        let id = defs.add(crate::defs::Def {
            module: crate::defs::ModuleId(0),
            name: crate::intern::intern("Pt"),
            span: crate::source::Span::BUILTIN,
            vis: crate::defs::Vis::Pub,
            kind: crate::defs::DefKind::Fn,
        });
        assert!(builtin_types().get(id.0 as usize).is_none());
        assert!(id.0 as usize >= crate::defs::builtin_types().len());
    }

    /// A builtin record type lists the fields its declaration in the
    /// builtin registry gives it, in that order: the order a builtin
    /// builds the record in, and the places the compiler reads its
    /// fields at.
    #[test]
    fn a_builtin_record_type_lists_its_declared_fields() {
        let fields = |id: TypeId| -> Vec<&str> {
            let fields = builtin_type(id).fields().iter();
            fields.map(|(name, _)| name.as_str()).collect()
        };
        assert_eq!(fields(ty::DATE), ["year", "month", "day"]);
        assert_eq!(fields(ty::TIME), ["hour", "minute", "second", "ns"]);
        assert_eq!(fields(ty::DATE_TIME), ["date", "time"]);
        assert_eq!(fields(ty::DURATION), ["ns"]);
        assert_eq!(fields(ty::INSTANT), ["epoch_ns"]);
        assert_eq!(fields(ty::RESPONSE), ["status", "body", "headers"]);
        assert_eq!(
            fields(ty::REQUEST),
            ["method", "url", "headers", "body", "peer"]
        );
        assert_eq!(fields(ty::NOTIFICATION), ["channel", "payload", "pid"]);
        assert_eq!(fields(ty::RUNTIME_ERROR), ["message", "location", "trace"]);
        assert_eq!(fields(ty::FILE_STAT).len(), 9);
        assert_eq!(fields(ty::FILE_STAT)[0], "size");
        // Every record type the registry declares, and no enum.
        for (_, decl) in crate::builtins::registry::registry().types() {
            let info = builtin_type_named(decl.name).expect("a builtin type");
            match &decl.shape {
                crate::builtins::registry::TypeShape::Record(declared) => {
                    assert_eq!(&fields(info.id), declared, "{}", decl.name);
                    assert!(info.is_builtin());
                }
                crate::builtins::registry::TypeShape::Enum(_) => {
                    assert!(info.fields().is_empty(), "{}", decl.name);
                }
            }
        }
    }

    /// Each `bv::` constant is the variant it is named after, with the
    /// ordinal and the arity the checker's builtin declarations give it.
    #[test]
    fn the_builtin_variant_constants_are_the_declared_variants() {
        let (defs, _) = crate::typechecker::names::builtins();
        let constants: &[(BuiltinVariant, &str)] = &[
            (bv::OK, "Ok"),
            (bv::ERR, "Err"),
            (bv::SOME, "Some"),
            (bv::NONE, "None"),
            (bv::STOP, "Stop"),
            (bv::CONTINUE, "Continue"),
            (bv::MESSAGE, "Message"),
            (bv::EMPTY, "Empty"),
            (bv::CLOSED, "Closed"),
            (bv::RECV, "Recv"),
            (bv::SEND, "Send"),
            (bv::RECEIVED, "Received"),
            (bv::SENT, "Sent"),
            (bv::MONDAY, "Monday"),
            (bv::TUESDAY, "Tuesday"),
            (bv::WEDNESDAY, "Wednesday"),
            (bv::THURSDAY, "Thursday"),
            (bv::FRIDAY, "Friday"),
            (bv::SATURDAY, "Saturday"),
            (bv::SUNDAY, "Sunday"),
            (bv::GET, "GET"),
            (bv::POST, "POST"),
            (bv::PUT, "PUT"),
            (bv::PATCH, "PATCH"),
            (bv::DELETE, "DELETE"),
            (bv::HEAD, "HEAD"),
            (bv::OPTIONS, "OPTIONS"),
            (bv::IO_NOT_FOUND, "NotFound"),
            (bv::IO_FOLDER_NOT_FOUND, "FolderNotFound"),
            (bv::IO_PERMISSION_DENIED, "PermissionDenied"),
            (bv::IO_ALREADY_EXISTS, "AlreadyExists"),
            (bv::IO_INVALID_INPUT, "InvalidInput"),
            (bv::IO_INTERRUPTED, "Interrupted"),
            (bv::IO_UNEXPECTED_EOF, "UnexpectedEof"),
            (bv::IO_WRITE_ZERO, "WriteZero"),
            (bv::IO_OTHER, "Other"),
            (bv::JSON_SYNTAX, "Syntax"),
            (bv::JSON_TYPE_MISMATCH, "TypeMismatch"),
            (bv::JSON_MISSING_FIELD, "MissingField"),
            (bv::JSON_OTHER, "Other"),
            (bv::TOML_SYNTAX, "Syntax"),
            (bv::TOML_TYPE_MISMATCH, "TypeMismatch"),
            (bv::TOML_MISSING_FIELD, "MissingField"),
            (bv::TOML_OTHER, "Other"),
            (bv::TOML_UNKNOWN_FIELD, "UnknownField"),
            (bv::INT_EMPTY, "Empty"),
            (bv::INT_INVALID_DIGIT, "InvalidDigit"),
            (bv::INT_OVERFLOW, "Overflow"),
            (bv::INT_UNDERFLOW, "Underflow"),
            (bv::FLOAT_EMPTY, "Empty"),
            (bv::FLOAT_INVALID_DIGIT, "InvalidDigit"),
            (bv::FLOAT_OVERFLOW, "Overflow"),
            (bv::FLOAT_UNDERFLOW, "Underflow"),
            (bv::FLOAT_NOT_FINITE, "NotFinite"),
            (bv::CRYPTO_INVALID_LENGTH, "InvalidLength"),
            (bv::CRYPTO_OTHER, "Other"),
            (bv::UUID_INVALID, "Invalid"),
            (bv::URL_INVALID, "Invalid"),
            (bv::URL_INVALID_PART, "InvalidPart"),
            (bv::CSV_SYNTAX, "Syntax"),
            (bv::CSV_TYPE_MISMATCH, "TypeMismatch"),
            (bv::CSV_MISSING_FIELD, "MissingField"),
            (bv::CSV_OTHER, "Other"),
            (bv::HTTP_CONNECT, "Connect"),
            (bv::HTTP_TLS, "Tls"),
            (bv::HTTP_TIMEOUT, "Timeout"),
            (bv::HTTP_INVALID_URL, "InvalidUrl"),
            (bv::HTTP_INVALID_RESPONSE, "InvalidResponse"),
            (bv::HTTP_CLOSED_EARLY, "ClosedEarly"),
            (bv::HTTP_TOO_MANY_REDIRECTS, "TooManyRedirects"),
            (bv::HTTP_OTHER, "Other"),
            (bv::REGEX_INVALID_PATTERN, "InvalidPattern"),
            (bv::REGEX_TOO_BIG, "TooBig"),
            (bv::PG_CONNECT, "Connect"),
            (bv::PG_TLS, "Tls"),
            (bv::PG_AUTH_FAILED, "AuthFailed"),
            (bv::PG_QUERY, "Query"),
            (bv::PG_TYPE_MISMATCH, "TypeMismatch"),
            (bv::PG_NO_SUCH_COLUMN, "NoSuchColumn"),
            (bv::PG_CLOSED, "Closed"),
            (bv::PG_TIMEOUT, "Timeout"),
            (bv::PG_TXN_ABORTED, "TxnAborted"),
            (bv::PG_COMMIT_UNKNOWN, "CommitUnknown"),
            (bv::PG_OTHER, "Other"),
            (bv::TCP_CONNECT, "Connect"),
            (bv::TCP_BIND, "Bind"),
            (bv::TCP_TLS, "Tls"),
            (bv::TCP_CLOSED, "Closed"),
            (bv::TCP_TIMEOUT, "Timeout"),
            (bv::TCP_OTHER, "Other"),
            (bv::TIME_PARSE_FORMAT, "ParseFormat"),
            (bv::TIME_OUT_OF_RANGE, "OutOfRange"),
            (bv::TIME_INVALID_FORMAT, "InvalidFormat"),
            (bv::BYTES_INVALID_UTF8, "InvalidUtf8"),
            (bv::BYTES_INVALID_HEX, "InvalidHex"),
            (bv::BYTES_INVALID_BASE64, "InvalidBase64"),
            (bv::BYTES_BYTE_OUT_OF_RANGE, "ByteOutOfRange"),
            (bv::PG_POOL, "PgPool"),
            (bv::PG_TX, "PgTx"),
            (bv::PG_CURSOR, "PgCursor"),
            (bv::SIGNAL_INTERRUPT, "Interrupt"),
            (bv::SIGNAL_TERMINATE, "Terminate"),
        ];
        for (variant, name) in constants {
            let tag = variant.tag();
            assert_eq!(tag.name(), *name);
            // The checker declares the error enums of the postgres and tcp
            // modules only when those features are built.
            if (variant.ty == ty::POSTGRES_ERROR && !cfg!(feature = "postgres"))
                || (variant.ty == ty::TCP_ERROR && !cfg!(feature = "tcp"))
            {
                continue;
            }
            // The variants of the builtin handle types (`PgPool`) are
            // the run time's own: the checker sees
            // the types as opaque.
            let Some(declared) = defs.variants.get(&variant.ty.0) else {
                assert!(
                    HANDLE_VARIANTS
                        .iter()
                        .any(|(_, vs)| vs.iter().any(|(v, _)| v == name)),
                    "{name} is declared by the checker"
                );
                continue;
            };
            let declared = declared[variant.ordinal as usize];
            let def = defs.defs[declared.0 as usize];
            assert_eq!(
                crate::intern::resolve(def.name),
                *name,
                "the declaration of {name}"
            );
            let crate::defs::DefKind::Variant { ordinal, arity, .. } = def.kind else {
                panic!("{name} is declared as a variant");
            };
            assert_eq!(ordinal, variant.ordinal, "the ordinal of {name}");
            assert_eq!(arity as usize, tag.arity(), "the arity of {name}");
        }
    }

    #[test]
    fn the_builtin_variants_have_the_ordinals_of_their_definitions() {
        let (defs, _) = crate::typechecker::names::builtins();
        for (ty, variants) in &defs.variants {
            let info = builtin_type(TypeId(*ty));
            let names: Vec<&str> = info.variants().iter().map(|v| v.name.as_str()).collect();
            let declared: Vec<String> = variants
                .iter()
                .map(|v| crate::intern::resolve(defs.defs[v.0 as usize].name))
                .collect();
            assert_eq!(names, declared, "the variants of {}", info.name);
        }
    }
}
