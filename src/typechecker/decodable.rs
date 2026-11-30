//! The types of the fields of record and enum types as the decoders see
//! them (`json.parse(text, T)`, `toml.parse(text, T)`,
//! `postgres.query(db, sql, params, T)`), read from the checker's
//! tables: the one description that the compiler's descriptors of the
//! types (which the decoders decode by at run time) and the check of a
//! decoder's type argument are made from.

use super::*;
use crate::typeinfo::FieldType;
use crate::types::canonical::canonicalize;

// (The one set of limits every walk of a decoded type's fields uses,
// the checker's and the run-time decoder's.)
pub(crate) use crate::builtins::registry::decoding::{
    ARGUMENT_DEPTH_LIMIT, ARGUMENT_SIZE_LIMIT, GROWTH_LIMIT, INSTANCE_LIMIT,
};

/// The instances a walk through the fields of a type is inside, the
/// outermost first: each type with the size of its arguments.
pub(crate) type Way = Vec<(crate::defs::TypeId, usize)>;

/// The step of a [`Way`] into `head` at the type arguments `args`.
pub(crate) fn step(head: crate::defs::TypeId, args: &[Type]) -> (crate::defs::TypeId, usize) {
    (head, size_of(args))
}

/// The types a walk through the fields of decoded types looked into,
/// each found by its shape (`builtin_needs::shape_hash`): a wide type
/// has thousands.
/// (The first few are looked through in turn: most walks meet a handful.)
#[derive(Default)]
pub(crate) struct TypeSet {
    few: Vec<Type>,
    by_shape: HashMap<u64, Vec<Type>>,
    len: usize,
}

/// How many types a [`TypeSet`] looks through in turn.
const FEW_TYPES: usize = 32;

impl TypeSet {
    /// Add `ty`: whether it is new.
    pub(crate) fn insert(&mut self, ty: Type) -> bool {
        if self.few.contains(&ty) {
            return false;
        }
        if self.few.len() < FEW_TYPES {
            self.few.push(ty);
            self.len += 1;
            return true;
        }
        let bucket = (self.by_shape)
            .entry(super::builtin_needs::shape_hash(&[&ty]))
            .or_default();
        if bucket.contains(&ty) {
            return false;
        }
        bucket.push(ty);
        self.len += 1;
        true
    }

    /// How many types it holds.
    pub(crate) fn len(&self) -> usize {
        self.len
    }
}

/// How many types at their arguments a walk through the fields of a
/// decoded type other than `undecodable_field` looks into: past
/// [`INSTANCE_LIMIT`], which that one refuses the type at, by a margin
/// for what they count otherwise.
pub(crate) const WALK_LIMIT: usize = 2 * INSTANCE_LIMIT;

/// The instances a walk for the field a decoder has no decoder for
/// looked into (`undecodable_field`), each a type at its arguments for a
/// family, found by their shape: a type may hold thousands
/// ([`INSTANCE_LIMIT`]).
#[derive(Default)]
pub(crate) struct Instances {
    by_shape: HashMap<
        u64,
        Vec<(
            crate::defs::TypeId,
            Vec<Type>,
            crate::builtins::registry::decoding::Family,
        )>,
    >,
    len: usize,
    /// Of each type met, whether it has a written `json.Decode` impl.
    impls: HashMap<crate::defs::TypeId, bool>,
}

impl Instances {
    fn shape(
        id: crate::defs::TypeId,
        args: &[Type],
        family: crate::builtins::registry::decoding::Family,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        id.hash(&mut h);
        family.hash(&mut h);
        super::builtin_needs::shape_hash(&args.iter().collect::<Vec<_>>()).hash(&mut h);
        h.finish()
    }

    /// Whether `id` at `args` for `family` is in it.
    pub(crate) fn contains(
        &self,
        id: crate::defs::TypeId,
        args: &[Type],
        family: crate::builtins::registry::decoding::Family,
    ) -> bool {
        (self
            .by_shape
            .get(&Self::shape(id, args, family))
            .into_iter()
            .flatten())
        .any(|(i, a, f)| *i == id && a == args && *f == family)
    }

    /// Add `id` at `args` for `family`: whether it is new.
    pub(crate) fn insert(
        &mut self,
        id: crate::defs::TypeId,
        args: &[Type],
        family: crate::builtins::registry::decoding::Family,
    ) -> bool {
        if self.contains(id, args, family) {
            return false;
        }
        let bucket = self
            .by_shape
            .entry(Self::shape(id, args, family))
            .or_default();
        bucket.push((id, args.to_vec(), family));
        self.len += 1;
        true
    }

    /// How many it holds.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Whether the type `id` has a written `json.Decode` impl, `ask`ed
    /// once.
    pub(crate) fn has_impl(&mut self, id: crate::defs::TypeId, ask: impl FnOnce() -> bool) -> bool {
        *self.impls.entry(id).or_insert_with(ask)
    }
}

/// How many types `args` hold, up to one past [`ARGUMENT_SIZE_LIMIT`].
pub(crate) fn size_of(args: &[Type]) -> usize {
    ARGUMENT_SIZE_LIMIT + 1 - left_of(args)
}

/// Whether `head` at `args`, met on the way `way`, is inside
/// [`GROWTH_LIMIT`] instances of itself at smaller arguments, `head`
/// being a type whose definition gives itself ever larger arguments
/// (`grows`, `TypeChecker::type_grows`): `T(List(List(a)))` inside
/// `T(List(a))` inside `T(a)`. Instances of a type that does not, at
/// other arguments each given by another type (`W(R1)`, `W(R2)`, ...
/// and `W(W(Int))`), are no growth, however many.
pub(crate) fn grows_on(way: &Way, head: crate::defs::TypeId, args: &[Type], grows: bool) -> bool {
    if !grows {
        return false;
    }
    let size = size_of(args);
    (way.iter())
        .filter(|(id, at)| *id == head && *at < size)
        .count()
        >= GROWTH_LIMIT
}

impl TypeChecker {
    /// Whether the definition of the record or enum type `head` gives
    /// it ever larger type arguments: a parameter of it is, through the
    /// fields of the types it names, at last put back in its own place
    /// inside another type (`kids: List(T(List(a)))`; `f: Option(T2(List(a),
    /// Option(a)))`, `a` back at its place in `List(a)`). Asked once.
    pub(super) fn type_grows(&self, head: TypeRef) -> bool {
        if let Some(&known) = self.growing_types.borrow().get(&head.id) {
            return known;
        }
        // (Of the type `at`'s parameter `i`, each place `(type, j)` a
        // field puts it in, and whether inside another type there.)
        let edges = |at: TypeRef| -> Vec<(usize, (TypeRef, usize), bool)> {
            fn walk(ty: &Type, params: &[TyVar], out: &mut Vec<(usize, (TypeRef, usize), bool)>) {
                match ty {
                    Type::Generic(u, args) => {
                        let program = crate::defs::builtin_types()
                            .get(u.id.0.0 as usize)
                            .is_none();
                        for (j, arg) in args.iter().enumerate() {
                            if program {
                                for var in crate::types::free_vars_in(arg) {
                                    if let Some(i) = params.iter().position(|p| *p == var) {
                                        out.push((i, (*u, j), *arg != Type::Var(var)));
                                    }
                                }
                            }
                            walk(arg, params, out);
                        }
                    }
                    Type::Container(c) => c.parts().for_each(|part| walk(part, params, out)),
                    _ => {}
                }
            }
            let params = self.tables.type_params(at);
            let mut out = Vec::new();
            for (field, _) in self.tables.decoded_fields(at, &[]) {
                walk(&field, &params, &mut out);
            }
            out
        };
        let params = self.tables.type_params(head).len();
        let mut grows = false;
        'each: for start in 0..params {
            let mut seen: Vec<((crate::defs::TypeId, usize), bool)> = Vec::new();
            let mut todo = vec![((head, start), false)];
            while let Some(((at, i), grew)) = todo.pop() {
                for (from, (to, j), wraps) in edges(at) {
                    if from != i {
                        continue;
                    }
                    let grew = grew || wraps;
                    if to.id == head.id && j == start && grew {
                        grows = true;
                        break 'each;
                    }
                    if !seen.contains(&((to.id, j), grew)) {
                        seen.push(((to.id, j), grew));
                        todo.push(((to, j), grew));
                    }
                }
            }
        }
        self.growing_types.borrow_mut().insert(head.id, grows);
        grows
    }
}

/// What of [`ARGUMENT_SIZE_LIMIT`] `args` leave: none past it.
fn left_of(args: &[Type]) -> usize {
    // (Counted up to the limit: the count ends there.)
    fn count(ty: &Type, left: &mut usize) {
        if *left == 0 {
            return;
        }
        *left -= 1;
        match ty {
            Type::Generic(_, ts) => ts.iter().for_each(|t| count(t, left)),
            Type::Container(c) => c.parts().for_each(|t| count(t, left)),
            _ => {}
        }
    }
    let mut left = ARGUMENT_SIZE_LIMIT + 1;
    args.iter().for_each(|arg| count(arg, &mut left));
    left
}

/// Whether the type arguments `args` are deeper than
/// [`ARGUMENT_DEPTH_LIMIT`] or hold more types than
/// [`ARGUMENT_SIZE_LIMIT`].
pub(crate) fn too_deep(args: &[Type]) -> bool {
    fn depth(ty: &Type) -> usize {
        1 + match ty {
            Type::Generic(_, ts) => ts.iter().map(depth).max().unwrap_or(0),
            Type::Container(c) => c.parts().map(depth).max().unwrap_or(0),
            _ => 0,
        }
    }
    too_large(args) || args.iter().any(|arg| depth(arg) > ARGUMENT_DEPTH_LIMIT)
}

/// How deep `ty` is: 1 for a type of no parts, one more than its
/// deepest part for another (as [`too_deep`] counts).
pub(crate) fn depth(ty: &Type) -> usize {
    1 + match ty {
        Type::Generic(_, ts) => ts.iter().map(depth).max().unwrap_or(0),
        Type::Container(c) => c.parts().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// Whether `ty` names a type variable (one the checker may know more of
/// too): a type that names none has no part a use gives.
pub(crate) fn holds_variable(ty: &Type) -> bool {
    match ty {
        Type::Var(_) | Type::Rigid(_) | Type::App(..) => true,
        Type::Generic(_, ts) => ts.iter().any(holds_variable),
        Type::Container(c) => c.parts().any(holds_variable),
        Type::Fun(..) => true,
        _ => false,
    }
}

/// Each type variable in `ty` with the level it is at, `level` being
/// `ty`'s own: one more inside each type's arguments, into `out`.
pub(crate) fn var_levels(ty: &Type, level: usize, out: &mut Vec<(Type, usize)>) {
    match ty {
        Type::Var(_) | Type::Rigid(_) => out.push((ty.clone(), level)),
        Type::Generic(_, ts) => ts.iter().for_each(|t| var_levels(t, level + 1, out)),
        Type::Container(c) => c.parts().for_each(|t| var_levels(t, level + 1, out)),
        _ => {}
    }
}

/// Whether `t` is a builtin type (`Option`, `List`, ...), no record or
/// enum type of the program.
fn builtin_head(t: crate::types::TypeRef) -> bool {
    crate::defs::builtin_types()
        .get(t.id.0.0 as usize)
        .is_some()
}

/// Each type variable in `ty`, a field's type, with where the field
/// puts it (`Decoding::with_place`): 0 where only builtin types hold it
/// (`c` of `x: c`, `x: List(c)`, `x: (c, Int)`), else how many levels
/// into the type arguments of the outermost record or enum type it is
/// in (`1` of `N(c)`, `2` of `N(List(c))`), into `out`.
pub(crate) fn var_places(ty: &Type, out: &mut Vec<(Type, usize)>) {
    match ty {
        Type::Var(_) | Type::Rigid(_) => out.push((ty.clone(), 0)),
        Type::Generic(t, ts) if !builtin_head(*t) => {
            ts.iter().for_each(|arg| var_levels(arg, 1, out))
        }
        Type::Generic(_, ts) => ts.iter().for_each(|t| var_places(t, out)),
        Type::Container(c) => c.parts().for_each(|t| var_places(t, out)),
        _ => {}
    }
}

/// Whether a record or enum type that `ty` holds through builtin types
/// only (`ty` itself, `List(W(...))`) has type arguments past the limits
/// (`too_deep`): what a type given for a variable that a field holds so
/// makes (`Decoding::own_args_limited`).
pub(crate) fn holds_too_deep(ty: &Type) -> bool {
    match ty {
        Type::Generic(t, ts) if !builtin_head(*t) => too_deep(ts),
        Type::Generic(_, ts) => ts.iter().any(holds_too_deep),
        Type::Container(c) => c.parts().any(holds_too_deep),
        _ => false,
    }
}

/// The deepest level `var` is at in `ty` (0 for `ty` itself).
pub(crate) fn level_of(ty: &Type, var: &Type) -> usize {
    let mut out = Vec::new();
    var_levels(ty, 0, &mut out);
    (out.into_iter())
        .filter(|(v, _)| v == var)
        .map(|(_, level)| level)
        .max()
        .unwrap_or(0)
}

/// Whether the type arguments `args` hold more types than
/// [`ARGUMENT_SIZE_LIMIT`].
pub(crate) fn too_large(args: &[Type]) -> bool {
    left_of(args) == 0
}

/// A type as messages write it, a record type by its name.
pub(crate) fn shown(ty: &Type) -> String {
    Type::show_all(&[ty], |_, _| None).remove(0)
}

impl Tables {
    /// The type parameters of the record or enum type `t`, as the
    /// variables the types of its fields name; none for a type without.
    pub(crate) fn type_params(&self, t: TypeRef) -> Vec<TyVar> {
        match self.enums.get(&t) {
            Some(info) => info.param_var_ids.clone(),
            None => (self.record_param_var_ids.get(&t).cloned()).unwrap_or_default(),
        }
    }

    /// The type parameters of the record or enum type `t`, each with its
    /// name.
    pub(crate) fn named_type_params(&self, t: TypeRef) -> Vec<(TyVar, Symbol)> {
        let names = match self.enums.get(&t) {
            Some(info) => info.params.clone(),
            None => self
                .records
                .get(&t)
                .map_or_else(Vec::new, |info| info.params.clone()),
        };
        self.type_params(t).into_iter().zip(names).collect()
    }

    /// The type `ty`, a field's as its type declares it, with each of
    /// the type's parameters the argument at its place in `args` (none:
    /// as declared).
    fn at_args(&self, t: TypeRef, args: &[Type], ty: &Type) -> Type {
        let ty = canonicalize(self.resolver(), ty);
        if args.is_empty() {
            return ty;
        }
        let mapping = (self.type_params(t).into_iter()).zip(args.iter().cloned());
        crate::types::substitute_vars(&ty, &mapping.collect())
    }

    /// The fields of the record type `ty` at its type arguments `args`
    /// (none: as it declares them), with their types as the checker
    /// inferred them (an alias is the type it stands for).
    pub(crate) fn decoded_record_fields(&self, ty: TypeRef, args: &[Type]) -> Vec<(Symbol, Type)> {
        (self.record_fields_of(ty).iter())
            .map(|(name, field)| (*name, self.at_args(ty, args, field)))
            .collect()
    }

    /// The types of the fields of the record type `ty`, or of the fields
    /// of each variant of the enum type `ty`, at its type arguments
    /// `args`, each with whether it is constant: its declared type names
    /// no parameter of `ty` (`f: Option(T(W(Int)))`), so the instances in
    /// it are the same at every argument, and do not grow.
    pub(crate) fn decoded_fields(&self, ty: TypeRef, args: &[Type]) -> Vec<(Type, bool)> {
        let at_args: Vec<Type> = match self.is_enum(ty) {
            true => (self.decoded_variant_fields(ty, args).into_iter())
                .flat_map(|(_, types)| types)
                .collect(),
            false => (self.decoded_record_fields(ty, args).into_iter())
                .map(|(_, ty)| ty)
                .collect(),
        };
        let declared: Vec<Type> = match self.is_enum(ty) {
            true => (self.decoded_variant_fields(ty, &[]).into_iter())
                .flat_map(|(_, types)| types)
                .collect(),
            false => (self.decoded_record_fields(ty, &[]).into_iter())
                .map(|(_, ty)| ty)
                .collect(),
        };
        let params = self.type_params(ty);
        (at_args.into_iter().zip(declared))
            .map(|(field, declared)| (field, self.names_no_param(&declared, &params)))
            .collect()
    }

    /// Whether `declared`, the declared type of a field, names none of
    /// the type parameters `params` of its type.
    pub(crate) fn names_no_param(&self, declared: &Type, params: &[TyVar]) -> bool {
        !crate::types::free_vars_in(declared)
            .iter()
            .any(|var| params.contains(var))
    }

    /// The variants of the enum type `ty` at its type arguments `args`
    /// (none: as it declares them), each with the types of its fields as
    /// the checker inferred them (an alias is the type it stands for).
    pub(crate) fn decoded_variant_fields(
        &self,
        ty: TypeRef,
        args: &[Type],
    ) -> Vec<(Symbol, Vec<Type>)> {
        (self.variant_fields_of(ty).into_iter())
            .map(|(name, types)| {
                let at_args = |field| self.at_args(ty, args, field);
                (name, types.iter().map(at_args).collect())
            })
            .collect()
    }

    /// The type arguments of the instantiation of `ty` the `json.Decode`
    /// impl at `args` is written for (`[Int]` of `trait json.Decode for
    /// Box(Int)`) as the decoders see them, each type parameter of the
    /// impl a `Param` (any type); `None` for an impl for every
    /// instantiation.
    pub(crate) fn decoded_instance(
        &self,
        ty: crate::defs::TypeId,
        args: crate::defs::ImplArgs,
    ) -> Option<Vec<FieldType>> {
        if args == crate::defs::ImplArgs::none() {
            return None;
        }
        let (_, self_ty) = (self.impl_self_types.iter())
            .find(|((tr, head, at), _)| tr.is_builtin("Decode") && head.id == ty && *at == args)?;
        let Type::Generic(_, type_args) = self_ty else {
            return None;
        };
        let mut params: Vec<Type> = Vec::new();
        for var in type_args.iter().flat_map(crate::types::free_vars_in) {
            if !params.contains(&Type::Var(var)) {
                params.push(Type::Var(var));
            }
        }
        let pattern = (type_args.iter())
            .map(|arg| {
                (self.decoded_field_type(arg, &params, &mut Vec::new()))
                    .unwrap_or_else(|part| FieldType::Unsupported(part.to_string()))
            })
            .collect();
        Some(pattern)
    }

    /// The type `ty` of a record field as the decoders see it, each type
    /// variable among `params` the parameter at its place (a generic
    /// type's field, `v: a` of `type Box(a)`).
    ///
    /// `Err` carries the part of `ty` no decoder exists for. The record
    /// and enum types the field type refers to are added to `records`,
    /// each with the type arguments it is given (`Box(Int)`: `[Int]`).
    pub(crate) fn decoded_field_type(
        &self,
        ty: &Type,
        params: &[Type],
        records: &mut Vec<(TypeRef, Vec<Type>)>,
    ) -> Result<FieldType, Type> {
        use crate::typeinfo::ty as bt;
        let mut part = |ty: &Type| self.decoded_field_type(ty, params, records);
        match ty {
            Type::Int => Ok(FieldType::Int),
            Type::Float => Ok(FieldType::Float),
            Type::String => Ok(FieldType::String),
            Type::Bool => Ok(FieldType::Bool),
            Type::Var(_) | Type::Rigid(_) => match params.iter().position(|p| p == ty) {
                // (More than a `u16` numbers are refused: of a type's
                // parameters, of an impl header's type variables.)
                Some(at) => u16::try_from(at)
                    .map(FieldType::Param)
                    .map_err(|_| ty.clone()),
                None => Err(ty.clone()),
            },
            Type::Container(Container::List(elem)) => Ok(FieldType::List(Box::new(part(elem)?))),
            // The keys of a JSON object or a TOML table are strings.
            Type::Container(Container::Map(key, value)) if matches!(**key, Type::String) => {
                Ok(FieldType::Map(Box::new(part(value)?)))
            }
            // (A key of a type parameter is one at the type's arguments.)
            Type::Container(Container::Map(key, value))
                if let Some(at) = params.iter().position(|p| p == &**key)
                    && let Ok(at) = u16::try_from(at) =>
            {
                Ok(FieldType::KeyedMap(at, Box::new(part(value)?)))
            }
            Type::Container(Container::Tuple(elems)) if !elems.is_empty() => {
                let parts: Result<Vec<_>, _> = elems.iter().map(part).collect();
                Ok(FieldType::Tuple(parts?))
            }
            Type::Generic(t, args) if t.id == bt::OPTION && args.len() == 1 => {
                Ok(FieldType::Option(Box::new(part(&args[0])?)))
            }
            Type::Generic(t, args) if args.is_empty() => self.decoded_named_type(*t, ty, records),
            // A generic record or enum type of the program at its type
            // arguments.
            Type::Generic(t, args)
                if crate::defs::builtin_types()
                    .get(t.id.0.0 as usize)
                    .is_none()
                    && self.is_generic(*t) =>
            {
                let parts: Result<Vec<_>, _> = args.iter().map(part).collect();
                let parts = parts?;
                records.push((*t, args.clone()));
                Ok(FieldType::Applied(t.id, parts))
            }
            // Set, Channel, functions, ...
            _ => Err(ty.clone()),
        }
    }

    /// A named type with no arguments as the decoders see it: Date, Time,
    /// DateTime, json.Value, Bytes, or a non-generic record or enum type
    /// of the program.
    fn decoded_named_type(
        &self,
        t: TypeRef,
        ty: &Type,
        records: &mut Vec<(TypeRef, Vec<Type>)>,
    ) -> Result<FieldType, Type> {
        use crate::typeinfo::ty as bt;
        match t.id {
            id if id == bt::DATE => Ok(FieldType::Date),
            id if id == bt::TIME => Ok(FieldType::Time),
            id if id == bt::DATE_TIME => Ok(FieldType::DateTime),
            id if id == bt::JSON_VALUE => Ok(FieldType::JsonValue),
            id if id == TypeRef::builtin("Bytes").id => Ok(FieldType::Bytes),
            id if id == TypeRef::builtin("Url").id => Ok(FieldType::Url),
            // The records of time that json.stringify writes as records
            // (`{"epoch_ns": n}`, `{"ns": n}`) are read back as records.
            id if id == bt::INSTANT || id == bt::DURATION => {
                records.push((t, Vec::new()));
                Ok(FieldType::Record(id))
            }
            // A non-generic record or enum type of the program.
            id if crate::defs::builtin_types().get(id.0.0 as usize).is_none()
                && self.declares_non_generic(t) =>
            {
                records.push((t, Vec::new()));
                match self.is_enum(t) {
                    true => Ok(FieldType::Enum(id)),
                    false => Ok(FieldType::Record(id)),
                }
            }
            // Builtin enums, the other builtin types.
            _ => Err(ty.clone()),
        }
    }

    /// Whether the program declares the type `t` (a record or an enum
    /// type) without type parameters.
    fn declares_non_generic(&self, t: TypeRef) -> bool {
        (self.records.get(&t).is_some() || self.enums.get(&t).is_some()) && !self.is_generic(t)
    }

    /// Whether the program declares the record or enum type `t` with
    /// type parameters.
    pub(super) fn is_generic(&self, t: TypeRef) -> bool {
        self.record_param_var_ids.contains_key(&t)
            || self
                .enums
                .get(&t)
                .is_some_and(|info| !info.params.is_empty())
    }

    /// Whether `t` is an enum type: one with variants.
    pub(super) fn is_enum(&self, t: TypeRef) -> bool {
        self.enums
            .get(&t)
            .is_some_and(|info| !info.variants.is_empty())
    }
}
