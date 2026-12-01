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
    /// (a `PrimitiveDescriptor` or a `TypeDescriptor`): `List` and
    /// `Int`, `List(Int)`; the head of a tuple of types is `Tuple`.
    pub fn applied(head: &TypeInfo, args: &[Value]) -> Arc<TypeInfo> {
        let parts: Vec<(&str, FieldType)> = args.iter().map(type_value_parts).collect();
        let names: Vec<&str> = parts.iter().map(|(name, _)| *name).collect();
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
        let mut fields = parts.into_iter().map(|(_, field)| field);
        let field = match (builtin, args.len()) {
            ("List", 1) => FieldType::List(Box::new(fields.next().expect("an element type"))),
            ("Option", 1) => FieldType::Option(Box::new(fields.next().expect("a type"))),
            ("Map", 2) => match fields.next() {
                Some(FieldType::String) => {
                    FieldType::Map(Box::new(fields.next().expect("a value type")))
                }
                _ => FieldType::Unsupported(name.clone()),
            },
            ("Tuple", _) => FieldType::Tuple(fields.collect()),
            // A generic record or enum type of the program.
            ("", _) if matches!(head.shape, Shape::Record(_) | Shape::Enum(_)) => {
                FieldType::Applied(head.id, fields.collect())
            }
            _ => FieldType::Unsupported(name.clone()),
        };
        Arc::new(TypeInfo {
            id: head.id,
            name,
            shape: Shape::Applied(field),
        })
    }

    /// The record type `name` with the id `id` and the fields `fields`.
    pub fn new_record(id: TypeId, name: &str, fields: Vec<(String, FieldType)>) -> Arc<TypeInfo> {
        Arc::new(TypeInfo {
            id,
            name: name.to_string(),
            shape: Shape::Record(fields),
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
#[derive(Debug, Clone, PartialEq)]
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
    /// A type without a decoder; carries the type as written in the
    /// record declaration.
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
            // (A type parameter no type argument gave.)
            FieldType::Param(_) => "_".into(),
            FieldType::Unsupported(declared) => declared.clone(),
        }
    }

    /// Whether the type `actual` is one the impl written for the type
    /// `self` stands for, `self` being a type argument of its type
    /// (`Int` of `trait json.Decode for Box(Int)`): each type parameter
    /// of the impl (`Param`) stands for any type.
    pub fn fits(&self, actual: &FieldType) -> bool {
        match (self, actual) {
            (FieldType::Param(_), _) => true,
            (FieldType::List(p), FieldType::List(a))
            | (FieldType::Option(p), FieldType::Option(a))
            | (FieldType::Map(p), FieldType::Map(a)) => p.fits(a),
            (FieldType::Tuple(ps), FieldType::Tuple(as_)) => {
                ps.len() == as_.len() && ps.iter().zip(as_).all(|(p, a)| p.fits(a))
            }
            (FieldType::Applied(p, ps), FieldType::Applied(a, as_)) => {
                p == a && ps.len() == as_.len() && ps.iter().zip(as_).all(|(p, a)| p.fits(a))
            }
            (pattern, actual) => pattern == actual,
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
                _ => FieldType::Unsupported(String::new()),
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
            other => other.clone(),
        })
    }

    /// Whether a type parameter is in the type.
    pub(crate) fn has_param(&self) -> bool {
        match self {
            FieldType::Param(_) | FieldType::KeyedMap(..) => true,
            FieldType::List(t) | FieldType::Option(t) | FieldType::Map(t) => t.has_param(),
            FieldType::Tuple(ts) | FieldType::Applied(_, ts) => ts.iter().any(Self::has_param),
            _ => false,
        }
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
            FieldType::Tuple(ts) => ts.iter().for_each(|t| t.instances(out)),
            _ => {}
        }
    }
}

/// The name of the type whose value `value` is, and the type as the
/// decoders see it.
fn type_value_parts(value: &Value) -> (&str, FieldType) {
    match value {
        Value::PrimitiveDescriptor(name) => {
            let field = match *name {
                "Int" => FieldType::Int,
                "Float" => FieldType::Float,
                "String" => FieldType::String,
                "Bool" => FieldType::Bool,
                other => FieldType::Unsupported(other.to_string()),
            };
            (name, field)
        }
        Value::TypeDescriptor(info) => {
            let field = match (&info.shape, info.id) {
                (Shape::Applied(field), _) => field.clone(),
                (_, id) if id == ty::DATE => FieldType::Date,
                (_, id) if id == ty::TIME => FieldType::Time,
                (_, id) if id == ty::DATE_TIME => FieldType::DateTime,
                (_, id) if id == ty::JSON_VALUE => FieldType::JsonValue,
                _ if info.name == "Bytes" && info.is_builtin() => FieldType::Bytes,
                _ if info.name == "Url" && info.is_builtin() => FieldType::Url,
                // A type of the program without its arguments: the
                // checker gives a decoder a generic one only at its
                // arguments (`Applied`, above).
                (Shape::Record(_), id) if !info.is_builtin() => FieldType::Record(id),
                // (The records of time a decoder reads back as records.)
                (Shape::Record(_), id) if id == ty::INSTANT || id == ty::DURATION => {
                    FieldType::Record(id)
                }
                (Shape::Enum(_), id) if !info.is_builtin() => FieldType::Enum(id),
                _ => FieldType::Unsupported(info.name.clone()),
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

/// The ids of the builtin types values are built of: the first
/// definitions of the builtins ([`crate::defs::builtin_types`] begins
/// with [`RUNTIME_BUILTIN_TYPES`]).
// Every builtin type has its id here, also those of features this
// build leaves out: an id is a place in the table.
#[cfg_attr(
    not(all(feature = "http", feature = "postgres", feature = "tcp")),
    allow(dead_code)
)]
pub(crate) mod ty {
    use crate::defs::{DefId, TypeId};

    pub(crate) const RESULT: TypeId = TypeId(DefId(0));
    pub(crate) const OPTION: TypeId = TypeId(DefId(1));
    pub(crate) const STEP: TypeId = TypeId(DefId(2));
    pub(crate) const CHANNEL_RESULT: TypeId = TypeId(DefId(3));
    pub(crate) const CHANNEL_OP: TypeId = TypeId(DefId(4));
    pub(crate) const WEEKDAY: TypeId = TypeId(DefId(5));
    pub(crate) const METHOD: TypeId = TypeId(DefId(6));
    pub(crate) const IO_ERROR: TypeId = TypeId(DefId(7));
    pub(crate) const JSON_ERROR: TypeId = TypeId(DefId(8));
    pub(crate) const TOML_ERROR: TypeId = TypeId(DefId(9));
    pub(crate) const INT_ERROR: TypeId = TypeId(DefId(10));
    pub(crate) const HTTP_ERROR: TypeId = TypeId(DefId(11));
    pub(crate) const REGEX_ERROR: TypeId = TypeId(DefId(12));
    pub(crate) const POSTGRES_ERROR: TypeId = TypeId(DefId(13));
    pub(crate) const TCP_ERROR: TypeId = TypeId(DefId(14));
    pub(crate) const TIME_ERROR: TypeId = TypeId(DefId(15));
    pub(crate) const BYTES_ERROR: TypeId = TypeId(DefId(16));
    pub(crate) const PG_POOL: TypeId = TypeId(DefId(17));
    pub(crate) const PG_TX: TypeId = TypeId(DefId(18));
    pub(crate) const PG_CURSOR: TypeId = TypeId(DefId(19));
    pub(crate) const DATE: TypeId = TypeId(DefId(20));
    pub(crate) const TIME: TypeId = TypeId(DefId(21));
    pub(crate) const DATE_TIME: TypeId = TypeId(DefId(22));
    pub(crate) const DURATION: TypeId = TypeId(DefId(23));
    pub(crate) const INSTANT: TypeId = TypeId(DefId(24));
    pub(crate) const FILE_STAT: TypeId = TypeId(DefId(25));
    pub(crate) const RESPONSE: TypeId = TypeId(DefId(26));
    pub(crate) const REQUEST: TypeId = TypeId(DefId(27));
    pub(crate) const NOTIFICATION: TypeId = TypeId(DefId(28));
    pub(crate) const FLOAT_ERROR: TypeId = TypeId(DefId(29));
    pub(crate) const CRYPTO_ERROR: TypeId = TypeId(DefId(30));
    pub(crate) const UUID_ERROR: TypeId = TypeId(DefId(31));
    pub(crate) const SELECTED: TypeId = TypeId(DefId(32));
    pub(crate) const JSON_VALUE: TypeId = TypeId(DefId(33));
    pub(crate) const CSV_ERROR: TypeId = TypeId(DefId(34));
    pub(crate) const URL_ERROR: TypeId = TypeId(DefId(35));
    pub(crate) const RUNTIME_ERROR: TypeId = TypeId(DefId(36));
    pub(crate) const SIGNAL: TypeId = TypeId(DefId(37));

    /// The type of the run time's own marker value, which no program
    /// can name: an id past any definition.
    pub(crate) const MAP_ERROR: TypeId = TypeId(DefId(u32::MAX - 1));
}

/// The variants of the builtin enums, and of the builtin handle types a
/// builtin builds as variants (`PgPool(id)`).
// Every variant of a builtin enum has its id here, also those of features this
// build leaves out: an id is a place in its enum.
#[cfg_attr(
    not(all(feature = "http", feature = "postgres", feature = "tcp")),
    allow(dead_code)
)]
pub mod bv {
    use super::{BuiltinVariant, ty};

    pub const OK: BuiltinVariant = BuiltinVariant::new(ty::RESULT, 0);
    pub const ERR: BuiltinVariant = BuiltinVariant::new(ty::RESULT, 1);
    pub const SOME: BuiltinVariant = BuiltinVariant::new(ty::OPTION, 0);
    pub const NONE: BuiltinVariant = BuiltinVariant::new(ty::OPTION, 1);
    pub(crate) const STOP: BuiltinVariant = BuiltinVariant::new(ty::STEP, 0);
    pub(crate) const CONTINUE: BuiltinVariant = BuiltinVariant::new(ty::STEP, 1);
    pub(crate) const MESSAGE: BuiltinVariant = BuiltinVariant::new(ty::CHANNEL_RESULT, 0);
    pub(crate) const EMPTY: BuiltinVariant = BuiltinVariant::new(ty::CHANNEL_RESULT, 1);
    pub(crate) const CLOSED: BuiltinVariant = BuiltinVariant::new(ty::CHANNEL_RESULT, 2);
    pub(crate) const RECV: BuiltinVariant = BuiltinVariant::new(ty::CHANNEL_OP, 0);
    pub(crate) const SEND: BuiltinVariant = BuiltinVariant::new(ty::CHANNEL_OP, 1);
    pub(crate) const RECEIVED: BuiltinVariant = BuiltinVariant::new(ty::SELECTED, 0);
    pub(crate) const SENT: BuiltinVariant = BuiltinVariant::new(ty::SELECTED, 1);
    pub(crate) const MONDAY: BuiltinVariant = BuiltinVariant::new(ty::WEEKDAY, 0);
    pub(crate) const TUESDAY: BuiltinVariant = BuiltinVariant::new(ty::WEEKDAY, 1);
    pub(crate) const WEDNESDAY: BuiltinVariant = BuiltinVariant::new(ty::WEEKDAY, 2);
    pub(crate) const THURSDAY: BuiltinVariant = BuiltinVariant::new(ty::WEEKDAY, 3);
    pub(crate) const FRIDAY: BuiltinVariant = BuiltinVariant::new(ty::WEEKDAY, 4);
    pub(crate) const SATURDAY: BuiltinVariant = BuiltinVariant::new(ty::WEEKDAY, 5);
    pub(crate) const SUNDAY: BuiltinVariant = BuiltinVariant::new(ty::WEEKDAY, 6);
    pub(crate) const GET: BuiltinVariant = BuiltinVariant::new(ty::METHOD, 0);
    pub(crate) const POST: BuiltinVariant = BuiltinVariant::new(ty::METHOD, 1);
    pub(crate) const PUT: BuiltinVariant = BuiltinVariant::new(ty::METHOD, 2);
    pub(crate) const PATCH: BuiltinVariant = BuiltinVariant::new(ty::METHOD, 3);
    pub(crate) const DELETE: BuiltinVariant = BuiltinVariant::new(ty::METHOD, 4);
    pub(crate) const HEAD: BuiltinVariant = BuiltinVariant::new(ty::METHOD, 5);
    pub(crate) const OPTIONS: BuiltinVariant = BuiltinVariant::new(ty::METHOD, 6);
    pub(crate) const IO_NOT_FOUND: BuiltinVariant = BuiltinVariant::new(ty::IO_ERROR, 0);
    pub(crate) const IO_FOLDER_NOT_FOUND: BuiltinVariant = BuiltinVariant::new(ty::IO_ERROR, 1);
    pub(crate) const IO_PERMISSION_DENIED: BuiltinVariant = BuiltinVariant::new(ty::IO_ERROR, 2);
    pub(crate) const IO_ALREADY_EXISTS: BuiltinVariant = BuiltinVariant::new(ty::IO_ERROR, 3);
    pub(crate) const IO_INVALID_INPUT: BuiltinVariant = BuiltinVariant::new(ty::IO_ERROR, 4);
    pub(crate) const IO_INTERRUPTED: BuiltinVariant = BuiltinVariant::new(ty::IO_ERROR, 5);
    pub(crate) const IO_UNEXPECTED_EOF: BuiltinVariant = BuiltinVariant::new(ty::IO_ERROR, 6);
    pub(crate) const IO_WRITE_ZERO: BuiltinVariant = BuiltinVariant::new(ty::IO_ERROR, 7);
    pub(crate) const IO_OTHER: BuiltinVariant = BuiltinVariant::new(ty::IO_ERROR, 8);
    pub(crate) const JSON_SYNTAX: BuiltinVariant = BuiltinVariant::new(ty::JSON_ERROR, 0);
    pub(crate) const JSON_TYPE_MISMATCH: BuiltinVariant = BuiltinVariant::new(ty::JSON_ERROR, 1);
    pub(crate) const JSON_MISSING_FIELD: BuiltinVariant = BuiltinVariant::new(ty::JSON_ERROR, 2);
    pub(crate) const JSON_OTHER: BuiltinVariant = BuiltinVariant::new(ty::JSON_ERROR, 3);
    pub(crate) const TOML_SYNTAX: BuiltinVariant = BuiltinVariant::new(ty::TOML_ERROR, 0);
    pub(crate) const TOML_TYPE_MISMATCH: BuiltinVariant = BuiltinVariant::new(ty::TOML_ERROR, 1);
    pub(crate) const TOML_MISSING_FIELD: BuiltinVariant = BuiltinVariant::new(ty::TOML_ERROR, 2);
    pub(crate) const TOML_OTHER: BuiltinVariant = BuiltinVariant::new(ty::TOML_ERROR, 3);
    pub(crate) const TOML_UNKNOWN_FIELD: BuiltinVariant = BuiltinVariant::new(ty::TOML_ERROR, 4);
    pub(crate) const INT_EMPTY: BuiltinVariant = BuiltinVariant::new(ty::INT_ERROR, 0);
    pub(crate) const INT_INVALID_DIGIT: BuiltinVariant = BuiltinVariant::new(ty::INT_ERROR, 1);
    pub(crate) const INT_OVERFLOW: BuiltinVariant = BuiltinVariant::new(ty::INT_ERROR, 2);
    pub(crate) const INT_UNDERFLOW: BuiltinVariant = BuiltinVariant::new(ty::INT_ERROR, 3);
    pub(crate) const FLOAT_EMPTY: BuiltinVariant = BuiltinVariant::new(ty::FLOAT_ERROR, 0);
    pub(crate) const FLOAT_INVALID_DIGIT: BuiltinVariant = BuiltinVariant::new(ty::FLOAT_ERROR, 1);
    pub(crate) const FLOAT_OVERFLOW: BuiltinVariant = BuiltinVariant::new(ty::FLOAT_ERROR, 2);
    pub(crate) const FLOAT_UNDERFLOW: BuiltinVariant = BuiltinVariant::new(ty::FLOAT_ERROR, 3);
    pub(crate) const FLOAT_NOT_FINITE: BuiltinVariant = BuiltinVariant::new(ty::FLOAT_ERROR, 4);
    pub(crate) const CRYPTO_INVALID_LENGTH: BuiltinVariant =
        BuiltinVariant::new(ty::CRYPTO_ERROR, 0);
    pub(crate) const CRYPTO_OTHER: BuiltinVariant = BuiltinVariant::new(ty::CRYPTO_ERROR, 1);
    pub(crate) const UUID_INVALID: BuiltinVariant = BuiltinVariant::new(ty::UUID_ERROR, 0);
    pub(crate) const URL_INVALID: BuiltinVariant = BuiltinVariant::new(ty::URL_ERROR, 0);
    pub(crate) const URL_INVALID_PART: BuiltinVariant = BuiltinVariant::new(ty::URL_ERROR, 1);
    pub(crate) const CSV_SYNTAX: BuiltinVariant = BuiltinVariant::new(ty::CSV_ERROR, 0);
    pub(crate) const CSV_TYPE_MISMATCH: BuiltinVariant = BuiltinVariant::new(ty::CSV_ERROR, 1);
    pub(crate) const CSV_MISSING_FIELD: BuiltinVariant = BuiltinVariant::new(ty::CSV_ERROR, 2);
    pub(crate) const CSV_OTHER: BuiltinVariant = BuiltinVariant::new(ty::CSV_ERROR, 3);
    pub(crate) const HTTP_CONNECT: BuiltinVariant = BuiltinVariant::new(ty::HTTP_ERROR, 0);
    pub(crate) const HTTP_TLS: BuiltinVariant = BuiltinVariant::new(ty::HTTP_ERROR, 1);
    pub(crate) const HTTP_TIMEOUT: BuiltinVariant = BuiltinVariant::new(ty::HTTP_ERROR, 2);
    pub(crate) const HTTP_INVALID_URL: BuiltinVariant = BuiltinVariant::new(ty::HTTP_ERROR, 3);
    pub(crate) const HTTP_INVALID_RESPONSE: BuiltinVariant = BuiltinVariant::new(ty::HTTP_ERROR, 4);
    pub(crate) const HTTP_CLOSED_EARLY: BuiltinVariant = BuiltinVariant::new(ty::HTTP_ERROR, 5);
    pub(crate) const HTTP_TOO_MANY_REDIRECTS: BuiltinVariant =
        BuiltinVariant::new(ty::HTTP_ERROR, 6);
    pub(crate) const HTTP_OTHER: BuiltinVariant = BuiltinVariant::new(ty::HTTP_ERROR, 7);
    pub(crate) const REGEX_INVALID_PATTERN: BuiltinVariant =
        BuiltinVariant::new(ty::REGEX_ERROR, 0);
    pub(crate) const REGEX_TOO_BIG: BuiltinVariant = BuiltinVariant::new(ty::REGEX_ERROR, 1);
    pub(crate) const PG_CONNECT: BuiltinVariant = BuiltinVariant::new(ty::POSTGRES_ERROR, 0);
    pub(crate) const PG_TLS: BuiltinVariant = BuiltinVariant::new(ty::POSTGRES_ERROR, 1);
    pub(crate) const PG_AUTH_FAILED: BuiltinVariant = BuiltinVariant::new(ty::POSTGRES_ERROR, 2);
    pub(crate) const PG_QUERY: BuiltinVariant = BuiltinVariant::new(ty::POSTGRES_ERROR, 3);
    pub(crate) const PG_TYPE_MISMATCH: BuiltinVariant = BuiltinVariant::new(ty::POSTGRES_ERROR, 4);
    pub(crate) const PG_NO_SUCH_COLUMN: BuiltinVariant = BuiltinVariant::new(ty::POSTGRES_ERROR, 5);
    pub(crate) const PG_CLOSED: BuiltinVariant = BuiltinVariant::new(ty::POSTGRES_ERROR, 6);
    pub(crate) const PG_TIMEOUT: BuiltinVariant = BuiltinVariant::new(ty::POSTGRES_ERROR, 7);
    pub(crate) const PG_TXN_ABORTED: BuiltinVariant = BuiltinVariant::new(ty::POSTGRES_ERROR, 8);
    pub(crate) const PG_OTHER: BuiltinVariant = BuiltinVariant::new(ty::POSTGRES_ERROR, 9);
    pub(crate) const TCP_CONNECT: BuiltinVariant = BuiltinVariant::new(ty::TCP_ERROR, 0);
    pub(crate) const TCP_BIND: BuiltinVariant = BuiltinVariant::new(ty::TCP_ERROR, 1);
    pub(crate) const TCP_TLS: BuiltinVariant = BuiltinVariant::new(ty::TCP_ERROR, 2);
    pub(crate) const TCP_CLOSED: BuiltinVariant = BuiltinVariant::new(ty::TCP_ERROR, 3);
    pub(crate) const TCP_TIMEOUT: BuiltinVariant = BuiltinVariant::new(ty::TCP_ERROR, 4);
    pub(crate) const TCP_OTHER: BuiltinVariant = BuiltinVariant::new(ty::TCP_ERROR, 5);
    pub(crate) const TIME_PARSE_FORMAT: BuiltinVariant = BuiltinVariant::new(ty::TIME_ERROR, 0);
    pub(crate) const TIME_OUT_OF_RANGE: BuiltinVariant = BuiltinVariant::new(ty::TIME_ERROR, 1);
    pub(crate) const TIME_INVALID_FORMAT: BuiltinVariant = BuiltinVariant::new(ty::TIME_ERROR, 2);
    pub(crate) const BYTES_INVALID_UTF8: BuiltinVariant = BuiltinVariant::new(ty::BYTES_ERROR, 0);
    pub(crate) const BYTES_INVALID_HEX: BuiltinVariant = BuiltinVariant::new(ty::BYTES_ERROR, 1);
    pub(crate) const BYTES_INVALID_BASE64: BuiltinVariant = BuiltinVariant::new(ty::BYTES_ERROR, 2);
    pub(crate) const BYTES_BYTE_OUT_OF_RANGE: BuiltinVariant =
        BuiltinVariant::new(ty::BYTES_ERROR, 3);
    pub(crate) const PG_POOL: BuiltinVariant = BuiltinVariant::new(ty::PG_POOL, 0);
    pub(crate) const PG_TX: BuiltinVariant = BuiltinVariant::new(ty::PG_TX, 0);
    pub(crate) const PG_CURSOR: BuiltinVariant = BuiltinVariant::new(ty::PG_CURSOR, 0);
    pub const JSON_NULL: BuiltinVariant = BuiltinVariant::new(ty::JSON_VALUE, 0);
    pub(crate) const JSON_BOOL: BuiltinVariant = BuiltinVariant::new(ty::JSON_VALUE, 1);
    pub(crate) const JSON_INT: BuiltinVariant = BuiltinVariant::new(ty::JSON_VALUE, 2);
    pub(crate) const JSON_FLOAT: BuiltinVariant = BuiltinVariant::new(ty::JSON_VALUE, 3);
    pub(crate) const JSON_STRING: BuiltinVariant = BuiltinVariant::new(ty::JSON_VALUE, 4);
    pub(crate) const JSON_ARRAY: BuiltinVariant = BuiltinVariant::new(ty::JSON_VALUE, 5);
    pub(crate) const JSON_OBJECT: BuiltinVariant = BuiltinVariant::new(ty::JSON_VALUE, 6);
    pub(crate) const SIGNAL_INTERRUPT: BuiltinVariant = BuiltinVariant::new(ty::SIGNAL, 0);
    pub(crate) const SIGNAL_TERMINATE: BuiltinVariant = BuiltinVariant::new(ty::SIGNAL, 1);
}

/// The builtin types whose ids are the constants of [`ty`], in that
/// order.
pub(crate) const RUNTIME_BUILTIN_TYPES: &[&str] = &[
    "Result",
    "Option",
    "Step",
    "ChannelResult",
    "ChannelOp",
    "Weekday",
    "Method",
    "IoError",
    "JsonError",
    "TomlError",
    "IntError",
    "HttpError",
    "RegexError",
    "PostgresError",
    "TcpError",
    "TimeError",
    "BytesError",
    "PgPool",
    "PgTx",
    "PgCursor",
    "Date",
    "Time",
    "DateTime",
    "Duration",
    "Instant",
    "FileStat",
    "Response",
    "Request",
    "Notification",
    "FloatError",
    "CryptoError",
    "UuidError",
    "Selected",
    "Value",
    "CsvError",
    "UrlError",
    "RuntimeError",
    "Signal",
];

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
                        Some(fields)
                            if [ty::INSTANT, ty::DURATION]
                                .iter()
                                .any(|id| id.0.0 as usize == k) =>
                        {
                            Shape::Record(
                                (fields.iter())
                                    .map(|field| ((*field).to_string(), FieldType::Int))
                                    .collect(),
                            )
                        }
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
