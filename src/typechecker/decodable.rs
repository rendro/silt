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
pub(crate) use crate::builtins::registry::decoding::{INSTANCE_LIMIT, size_of, too_deep};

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

/// How many parts past a decoder's limits (a type that grows on the way,
/// arguments too large or deep, a type past `WALK_LIMIT`) a walk for an
/// opaque type or an Option in an Option passes over and goes on with the
/// fields beside them: a type whose fields each grow would otherwise be
/// walked every way of taking them, up to `WALK_LIMIT` types. Only a part
/// the run time's check refuses before it reads a document counts: one
/// with a written `json.Decode` impl is the impl's to decode, and is
/// neither looked into nor past a limit. So a walk that reaches the bound
/// has met a type the decoder refuses whole, and an opaque type it then
/// leaves unseen is never decoded.
pub(crate) const PAST_LIMIT: usize = 1024;

/// The instances a walk for the field a decoder has no decoder for
/// looked into (`undecodable_field`), each a type at its arguments for a
/// family, by its id in the walk's `arena::Arena`: a type may hold
/// thousands ([`INSTANCE_LIMIT`]).
#[derive(Default)]
pub(crate) struct Instances {
    seen: std::collections::HashSet<(
        super::arena::Id,
        crate::builtins::registry::decoding::Family,
    )>,
    /// Of each type met, whether it has a written `json.Decode` impl.
    impls: HashMap<crate::defs::TypeId, bool>,
    /// The instances a walk aside looked into: those in a type argument
    /// of a type a field holds (`G(Int)` of `Q(G(Int))`), looked into
    /// for what no decoder has, not counted with these (`aside`).
    aside: Option<Box<Instances>>,
    /// These are the instances of a walk aside.
    is_aside: bool,
}

impl Instances {
    /// Whether the instance `id` for `family` is in it.
    pub(crate) fn contains(
        &self,
        id: super::arena::Id,
        family: crate::builtins::registry::decoding::Family,
    ) -> bool {
        self.seen.contains(&(id, family))
    }

    /// Add the instance `id` for `family`: whether it is new.
    pub(crate) fn insert(
        &mut self,
        id: super::arena::Id,
        family: crate::builtins::registry::decoding::Family,
    ) -> bool {
        self.seen.insert((id, family))
    }

    /// How many it holds.
    pub(crate) fn len(&self) -> usize {
        self.seen.len()
    }

    /// The instances of the walk aside (these, on a walk aside): one for
    /// the whole decoded type.
    pub(crate) fn aside(&mut self) -> &mut Instances {
        if self.is_aside {
            return self;
        }
        self.aside.get_or_insert_with(|| {
            Box::new(Instances {
                is_aside: true,
                ..Instances::default()
            })
        })
    }

    /// Whether the type `id` has a written `json.Decode` impl, `ask`ed
    /// once.
    pub(crate) fn has_impl(&mut self, id: crate::defs::TypeId, ask: impl FnOnce() -> bool) -> bool {
        *self.impls.entry(id).or_insert_with(ask)
    }
}

impl TypeChecker {
    /// Whether the definition of the record or enum type `head` gives
    /// it ever larger type arguments (`decoding::grows_from`). Asked once.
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
        let grows = crate::builtins::registry::decoding::grows_from(head, |at| at.id, edges);
        self.growing_types.borrow_mut().insert(head.id, grows);
        grows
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
            .map(|arg| self.decoded_argument(arg, &params, &mut Vec::new()))
            .collect();
        Some(pattern)
    }

    /// The type argument `arg` of a generic type with a written
    /// `json.Decode` impl as the decoders see it (`decoded_field_type`),
    /// kept down to a part no decoder exists for, which is kept as its
    /// type and its parts (`List(Map(Int, String))`: a list of the map
    /// type at `Int` and `String`, [`FieldType::NoDecoder`]): what an impl
    /// for that instantiation is fitted to, in an impl's pattern and in a
    /// field alike.
    fn decoded_argument(
        &self,
        arg: &Type,
        params: &[Type],
        records: &mut Vec<(TypeRef, Vec<Type>)>,
    ) -> FieldType {
        (self.decoded_type(arg, params, records, true))
            .unwrap_or_else(|part| self.no_decoder(&part, params))
    }

    /// The type `ty`, which no decoder has, as an impl's pattern is
    /// fitted to it: its type, with each type it holds as a type argument
    /// (`decoded_argument`); one with no type to know it by (a type
    /// variable no parameter is) fits a type parameter only.
    fn no_decoder(&self, ty: &Type, params: &[Type]) -> FieldType {
        let builtin = |name| TypeRef::builtin(name).id;
        let (head, parts): (_, Vec<&Type>) = match ty {
            Type::Unit => (builtin("()"), Vec::new()),
            Type::Container(Container::Tuple(ts)) if ts.is_empty() => (builtin("()"), Vec::new()),
            Type::Container(c) => (builtin(c.name()), c.parts().collect()),
            Type::Fun(ps, result) => (builtin("Fn"), ps.iter().chain([&**result]).collect()),
            Type::Generic(t, args) => (t.id, args.iter().collect()),
            _ => return FieldType::Unsupported(ty.to_string()),
        };
        let parts = parts
            .into_iter()
            .map(|part| self.decoded_argument(part, params, &mut Vec::new()));
        FieldType::NoDecoder(head, parts.collect())
    }

    /// Whether a `json.Decode` impl written for `head` fits it at the
    /// type arguments `args` (no type variable in them) as the run time
    /// fits it (`FieldType::fits`): a part no decoder exists for
    /// (`Map(Int, a)`) by its type and its parts, as unification does.
    pub(super) fn written_impl_fits(&self, head: TypeRef, args: &[Type]) -> bool {
        use crate::typeinfo::Arguments;
        let actual: Vec<FieldType> = (args.iter())
            .map(|arg| self.decoded_argument(arg, &[], &mut Vec::new()))
            .collect();
        let actual = actual.as_slice();
        (self.impl_args_of(TraitKey::builtin("Decode"), head).iter()).any(|at| {
            match self.decoded_instance(head.id, *at) {
                None => true,
                Some(pattern) => {
                    pattern.len() == actual.count()
                        && (pattern.iter().enumerate()).all(|(i, p)| actual.fit(i, p))
                }
            }
        })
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
        self.decoded_type(ty, params, records, false)
    }

    /// [`Self::decoded_field_type`]; `kept`: a part no decoder exists for
    /// is kept (`decoded_argument`), not an `Err`, as is each argument of
    /// a type with a written impl.
    fn decoded_type(
        &self,
        ty: &Type,
        params: &[Type],
        records: &mut Vec<(TypeRef, Vec<Type>)>,
        kept: bool,
    ) -> Result<FieldType, Type> {
        use crate::typeinfo::ty as bt;
        let lack = |ty: &Type| match kept {
            true => Ok(self.no_decoder(ty, params)),
            false => Err(ty.clone()),
        };
        let mut part = |ty: &Type| self.decoded_type(ty, params, records, kept);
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
                    .or_else(|_| lack(ty)),
                None => lack(ty),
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
            Type::Generic(t, args) if args.is_empty() => {
                (self.decoded_named_type(*t, ty, records)).or_else(|ty| lack(&ty))
            }
            // A generic record or enum type of the program at its type
            // arguments.
            Type::Generic(t, args)
                if crate::defs::builtin_types()
                    .get(t.id.0.0 as usize)
                    .is_none()
                    && self.is_generic(*t) =>
            {
                let kept = kept || !(self.impl_args_of(TraitKey::builtin("Decode"), *t)).is_empty();
                let parts: Result<Vec<_>, _> = (args.iter())
                    .map(|arg| self.decoded_type(arg, params, records, kept))
                    .collect();
                let parts = parts?;
                records.push((*t, args.clone()));
                Ok(FieldType::Applied(t.id, parts))
            }
            // Set, Channel, functions, ...
            _ => lack(ty),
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
            id if let Some(leaf) = crate::builtins::registry::decoding::named_leaf(id) => Ok(leaf),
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
    pub(super) fn declares_non_generic(&self, t: TypeRef) -> bool {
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
