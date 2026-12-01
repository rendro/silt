//! Opaque types (`pub opaque type T { .. }`): another module sees the
//! type and none of what is in it. Outside the type's own module, a
//! value of it cannot be built, taken apart, updated or read; the
//! module's functions are the only way in or out. Each of those is one
//! error, with one help. "Outside" is the
//! module of the code at hand, the use, whatever module wrote the
//! function the value goes through.

use super::*;
use std::collections::HashSet;

impl TypeChecker {
    /// The module of the opaque type `ty` when the module being checked
    /// is another one: it sees the type, not what is in it.
    pub(super) fn opaque_outside(&self, ty: TypeRef) -> Option<Symbol> {
        self.opaque_outside_of(ty, &[self.module])
    }

    /// The module of the opaque type `ty` when it is none of `viewers`,
    /// as this file writes it (`money` for the library of the dependency
    /// `money`, which calls itself `lib`; `m` after `import money as m`);
    /// a library no import here can reach by the key the dependency that
    /// has it gives it (`beta`, which `alpha`'s signatures write).
    pub(super) fn opaque_outside_of(
        &self,
        ty: TypeRef,
        viewers: &[crate::defs::ModuleId],
    ) -> Option<Symbol> {
        let def = self.def(ty.id.0)?;
        if def.vis != crate::defs::Vis::Opaque || viewers.contains(&def.module) {
            return None;
        }
        (self.module_name_here(def.module))
            .or_else(|| self.farther_key(def.module))
            .or_else(|| self.tables.module_names.get(&def.module).copied())
    }

    /// The key a package the file's package depends on gives the library
    /// `module`, which no import here reaches: one this file gives nothing
    /// else, and of those first one reached through a dependency the file
    /// imports (`delta.make()` hands on a `bb.Tok` where delta has `bb`),
    /// then the nearest.
    fn farther_key(&self, module: crate::defs::ModuleId) -> Option<Symbol> {
        let usable = || {
            (self.farther_keys.iter())
                .filter(move |far| far.library == module && !self.binds_here(far.key))
        };
        let imported = |m: &crate::defs::ModuleId| {
            self.import_paths.contains_key(m) || self.module_spelled.contains_key(m)
        };
        (usable().find(|far| far.through.as_ref().is_some_and(imported)))
            .or_else(|| usable().next())
            .map(|far| far.key)
    }

    /// `ty`, as far as it is known, when it is an opaque type of another
    /// module: the type and its module.
    pub(super) fn opaque_value(&self, ty: &Type) -> Option<(TypeRef, Symbol)> {
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
        match ty {
            Type::Generic(r, _) => self.opaque_outside(r).map(|module| (r, module)),
            _ => None,
        }
    }

    /// `scheme`, the type of the definition `res`, instantiated for a
    /// use. The rows and type variables of a definition of another
    /// module are that module's: its opaque types pass into them.
    pub(super) fn instantiate_def(
        &mut self,
        scheme: &Scheme,
        res: Option<crate::defs::Res>,
    ) -> Type {
        let module = (self.res_def(res).map(|def| def.module)).filter(|m| *m != self.module);
        let around = std::mem::replace(&mut self.instantiating, module);
        // (Of another module's definition, or an earlier REPL input's: the
        // owners of its json bounds.)
        let owners = match (module, res) {
            (Some(_), Some(crate::defs::Res::Def(id))) => self.tables.def_owners.get(&id).cloned(),
            _ => None,
        };
        let owners_around = std::mem::replace(&mut self.def_owners_now, owners);
        let encoders = match (module, res) {
            (Some(_), Some(crate::defs::Res::Def(id))) => {
                self.tables.def_encoders.get(&id).cloned()
            }
            _ => None,
        };
        let encoders_around = std::mem::replace(&mut self.def_encoders_now, encoders);
        let ty = self.instantiate(scheme);
        self.def_encoders_now = encoders_around;
        self.def_owners_now = owners_around;
        self.instantiating = around;
        if let Some(def) = self.res_def(res)
            && def.module != self.module
        {
            let module = def.module;
            for var in free_vars_in(&ty) {
                self.use_owners.insert(var, module);
            }
        }
        ty
    }

    /// Report `message`, about a value of an opaque type of `module`.
    pub(super) fn opaque_error(
        &mut self,
        message: std::string::String,
        module: Symbol,
        span: Span,
    ) {
        self.errors.push(
            Diagnostic::error(Code::OpaqueType, span, message).with_help(opaque_help(module)),
        );
    }
}

impl TypeChecker {
    /// The opaque type of another module that decoding `head` at its
    /// type arguments `args` would build by its structure: `head`
    /// itself, or a record or enum type in its fields, at any depth. A
    /// type with a written `json.Decode` impl is the impl's to decode,
    /// and is not looked into; but for its arguments at the places the
    /// impl's type leaves open (`trait json.Decode for Box(a) where a:
    /// json.Decode`), which their own decoders build.
    /// However deep a type that does not grow is written, every instance
    /// of it is looked into. `walk`: the instances looked into, and
    /// those the walk is inside (`decodable::Way`).
    fn opaque_decoded(
        &self,
        head: TypeRef,
        args: &[Type],
        walk: &mut OpaqueWalk,
        viewer: &[crate::defs::ModuleId],
    ) -> Option<(TypeRef, Symbol)> {
        // (A type that grows with every level, or at arguments holding
        // more types than a decoder reads, which may double with every
        // level, is not looked into: refused so where the type is decoded,
        // by the checker or, on a route, the run time. The walk goes on
        // with the fields beside it: an opaque type there is still found.
        // However deep, an opaque type is still found.)
        // (After `PAST_LIMIT` such parts, a type whose fields grow every
        // way, the walk ends: it would take every way of taking them.)
        if walk.past >= super::decodable::PAST_LIMIT {
            return None;
        }
        // (A type with a written `json.Decode` impl at these arguments is
        // the impl's to decode: the run time looks neither into it nor at
        // its limits, so it is never past one. The arguments the impl
        // leaves to their own decoders are looked into, each on a walk of
        // its own.)
        if self.has_decode_impl_at(head, args) {
            if !walk.impls.insert(Type::Generic(head, args.to_vec())) {
                return None;
            }
            walk.way.push(super::decodable::step(head.id, args));
            let found = self.opaque_decoded_in(head, args, walk, viewer);
            walk.way.pop();
            return found;
        }
        if (!walk.way.is_empty() && super::decodable::too_large(args))
            || (!walk.constant
                && super::decodable::grows_on(&walk.way, head.id, args, self.type_grows(head)))
        {
            walk.past += 1;
            return None;
        }
        if !walk.seen.insert(Type::Generic(head, args.to_vec())) {
            return None;
        }
        // (Past the types a decoder looks into, refused where it is
        // decoded: a while past the count, a type met is not looked
        // into, but for being an opaque type itself.)
        if walk.seen.len() > super::decodable::WALK_LIMIT {
            walk.past += 1;
            return (self.opaque_outside_of(head, viewer)).map(|module| (head, module));
        }
        walk.way.push(super::decodable::step(head.id, args));
        let found = self.opaque_decoded_in(head, args, walk, viewer);
        walk.way.pop();
        found
    }

    /// [`Self::opaque_decoded`] of an instance not looked into before,
    /// the walk's way ending with it.
    fn opaque_decoded_in(
        &self,
        head: TypeRef,
        args: &[Type],
        walk: &mut OpaqueWalk,
        viewer: &[crate::defs::ModuleId],
    ) -> Option<(TypeRef, Symbol)> {
        // (The arguments an impl leaves to their own decoders are each
        // looked into on a walk of their own: a growth in one, which its
        // own decoder refuses, or none reads, ends no other.)
        if self.has_decode_impl_at(head, args) {
            return (self.decode_impl_open_args(head, args).iter()).find_map(|part| {
                let mut outer = Vec::new();
                self.outer_decoded(part, &mut outer);
                let walk = &mut OpaqueWalk {
                    way: walk.way.clone(),
                    ..OpaqueWalk::default()
                };
                (outer.into_iter())
                    .find_map(|(nested, args)| self.opaque_decoded(nested, &args, walk, viewer))
            });
        }
        if let Some(module) = self.opaque_outside_of(head, viewer) {
            return Some((head, module));
        }
        let around = walk.constant;
        let found =
            (self.tables.decoded_fields(head, args).into_iter()).find_map(|(ty, constant)| {
                let mut outer = Vec::new();
                self.outer_decoded(&ty, &mut outer);
                walk.constant = constant;
                (outer.into_iter())
                    .find_map(|(nested, args)| self.opaque_decoded(nested, &args, walk, viewer))
            });
        walk.constant = around;
        found
    }

    /// The type arguments `args` of `head` that the `json.Decode` impl
    /// that decodes it leaves to their own decoders: those at the places
    /// its type leaves open, all of them for an impl for every
    /// instantiation (none at `Box(Email)` of `trait json.Decode for
    /// Box(Email)`).
    fn decode_impl_open_args(&self, head: TypeRef, args: &[Type]) -> Vec<Type> {
        let tr = TraitKey::builtin("Decode");
        if !self.has_instances(tr, head) {
            return args.to_vec();
        }
        let ty = Type::Generic(head, args.to_vec());
        let written = (self.impls_fitting(tr, head, Some(&ty), &[]).first())
            .and_then(|key| self.impl_instance(key));
        let Some(Type::Generic(_, written)) = written else {
            return args.to_vec();
        };
        (written.iter().zip(args))
            .filter(|(written, _)| !free_vars_in(written).is_empty())
            .map(|(_, arg)| arg.clone())
            .collect()
    }

    /// The record and enum types of the program that decoding `ty` (a
    /// field's type) builds first, each with its type arguments: through
    /// a list, an option, a map's values and a tuple's parts, but not
    /// into one of them (`Box(Email)` of `List(Box(Email))`, not the
    /// `Email` that is `Box`'s to build, by an impl or by its fields).
    fn outer_decoded(&self, ty: &Type, out: &mut Vec<(TypeRef, Vec<Type>)>) {
        use crate::typeinfo::ty as bt;
        match ty {
            Type::Container(Container::List(elem)) => self.outer_decoded(elem, out),
            Type::Container(Container::Map(key, value)) if matches!(**key, Type::String) => {
                self.outer_decoded(value, out)
            }
            Type::Container(Container::Tuple(parts)) => {
                parts.iter().for_each(|part| self.outer_decoded(part, out))
            }
            Type::Generic(t, args) if t.id == bt::OPTION && args.len() == 1 => {
                self.outer_decoded(&args[0], out)
            }
            Type::Generic(t, args)
                if crate::defs::builtin_types()
                    .get(t.id.0.0 as usize)
                    .is_none()
                    && (self.tables.records.contains_key(t)
                        || self.tables.enums.contains_key(t)) =>
            {
                out.push((*t, args.clone()))
            }
            _ => {}
        }
    }

    /// The opaque type of a module other than `viewer`, without a
    /// `json.Encode` impl of it, that encoding `ty` would read by its
    /// structure: `ty` itself, or a type in its parts at any depth.
    fn opaque_encoded(
        &self,
        ty: &Type,
        seen: &mut HashSet<crate::defs::TypeId>,
        viewer: &[crate::defs::ModuleId],
    ) -> Option<(TypeRef, Symbol)> {
        let encode = TraitKey::builtin("Encode");
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
        match &ty {
            Type::Generic(name, args) => {
                let head = canonical_head(&self.tables.resolver, *name);
                if !self.by_structure(encode, head) {
                    return None;
                }
                if let Some(module) = self.opaque_outside_of(head, viewer) {
                    return Some((head, module));
                }
                // (Its arguments each time: `W(W(Email))` holds an `Email`
                // its `W` met first does not; its fields, over its
                // parameters, once.)
                let mut parts: Vec<Type> = args.clone();
                if !seen.insert(head.id) {
                    return parts
                        .iter()
                        .find_map(|part| self.opaque_encoded(part, seen, viewer));
                }
                if let Some(info) = self.tables.records.get(&head) {
                    parts.extend(info.fields.iter().map(|(_, t)| t.clone()));
                } else if let Some(info) = self.tables.enums.get(&head) {
                    for variant in &info.variants {
                        parts.extend(variant.field_types.iter().cloned());
                    }
                }
                parts
                    .iter()
                    .find_map(|part| self.opaque_encoded(part, seen, viewer))
            }
            Type::Container(c) => c
                .parts()
                .find_map(|part| self.opaque_encoded(part, seen, viewer)),
            _ => None,
        }
    }

    /// Owe, for each type variable inside `ty` (at any depth, the whole
    /// excepted), `check` of what it stands for (the encoder's
    /// `BuiltinCheck::Encodes`, or the decoder's check of a type its
    /// list, option, map or tuple holds): an annotation variable as a
    /// need of its function's uses, any other one once it is decided or
    /// generalised. A definition of `owner` asks it, if one does.
    pub(super) fn owe_for_variables_inside(
        &mut self,
        check: crate::types::BuiltinCheck,
        ty: &Type,
        passer: Option<Symbol>,
        owner: &[crate::defs::ModuleId],
        origin: super::solve::Origin,
    ) {
        fn walk(ty: &Type, top: bool, out: &mut Vec<Type>) {
            match ty {
                Type::Var(_) | Type::Rigid(_) if !top => out.push(ty.clone()),
                Type::Generic(_, args) => args.iter().for_each(|t| walk(t, false, out)),
                Type::Container(c) => c.parts().for_each(|t| walk(t, false, out)),
                _ => {}
            }
        }
        let mut inside = Vec::new();
        walk(ty, true, &mut inside);
        for var in inside {
            self.owe_for_variable(check, var, ty, passer, owner, origin);
        }
    }

    /// Owe `check` of `var`, a type variable in `ty` (the type given to
    /// the builtin), as [`Self::owe_for_variables_inside`] does.
    pub(super) fn owe_for_variable(
        &mut self,
        check: crate::types::BuiltinCheck,
        var: Type,
        ty: &Type,
        passer: Option<Symbol>,
        owner: &[crate::defs::ModuleId],
        origin: super::solve::Origin,
    ) {
        match var {
            Type::Rigid(_) => {
                // (A use judges the decoded type whole: `Box(Set(Int))`.)
                let within = matches!(check, crate::types::BuiltinCheck::Decodes { .. })
                    .then(|| self.apply(ty));
                let around = std::mem::replace(&mut self.owing_within, within);
                self.check_builtin_argument(check, &var, (passer, &[]), owner, origin);
                self.owing_within = around;
            }
            _ => {
                let pred = Pred::Builtin {
                    check,
                    subject: var,
                    passer,
                };
                let around = std::mem::replace(&mut self.instantiating, owner.first().copied());
                let also = owner.get(1..).unwrap_or_default().to_vec();
                let also_around = std::mem::replace(&mut self.instantiating_also, also);
                let _ = self.want(pred, origin);
                self.instantiating = around;
                self.instantiating_also = also_around;
            }
        }
    }

    /// The error of encoding `ty` at `span` outside the module of an
    /// opaque type it would read by its structure, if it would read one:
    /// encoding reads what is in it. A definition of the type's own
    /// module (`owner`, the module of the definition that asks it)
    /// encodes it wherever it is used: what is in the type is judged as
    /// that module sees it.
    pub(super) fn opaque_encode_refusal(
        &self,
        ty: &Type,
        span: Span,
        owner: &[crate::defs::ModuleId],
    ) -> Option<Diagnostic> {
        let mut found = self.opaque_encoded(ty, &mut HashSet::new(), &[self.module])?;
        if (self.def(found.0.id.0)).is_some_and(|def| owner.contains(&def.module)) {
            found = self.opaque_encoded(ty, &mut HashSet::new(), owner)?;
        }
        let (found, module) = found;
        Some(
            Diagnostic::error(
                Code::Undecodable,
                span,
                format!(
                    "type '{}' cannot be encoded outside module '{module}': it is opaque, and \
                     '{module}' writes no '{}' impl for it",
                    opaque_name(found, module),
                    self.written_builtin("json.Encode")
                ),
            )
            .with_help(format!(
                // (Code for the module `module`, not this file: the trait by
                // its own name. own name)
                "encode it inside module '{module}', or write `trait json.Encode for {}` there",
                found.name
            )),
        )
    }

    /// The refusal of a call at `span` through `tr`, a trait that has
    /// `json.Encode` or `json.Decode` among its supertraits, for `ty`, if
    /// it would encode or decode an opaque type of
    /// another module: the trait's methods are a definition of the
    /// trait's module.
    pub(super) fn opaque_through_trait(
        &self,
        tr: TraitKey,
        ty: &Type,
        span: Span,
    ) -> Option<Diagnostic> {
        let owner = self.def(tr.id.0).map(|def| def.module);
        if self.implies_encode(tr)
            && let Some(refusal) = self.opaque_encode_refusal(ty, span, owner.as_slice())
        {
            return Some(refusal);
        }
        match self.implies_decode(tr) {
            true => self.opaque_decode_refusal(ty, span, owner.as_slice()),
            false => None,
        }
    }

    /// The refusal of decoding `ty` (a record or enum type, at its type
    /// arguments) at `span` outside the module of an opaque type it
    /// would build by its structure, if it would build one: a decoder
    /// builds what a constructor does. A definition of the type's own
    /// module (`owner`) decodes it wherever it is used, as
    /// `opaque_encode_refusal` encodes.
    pub(super) fn opaque_decode_refusal(
        &self,
        ty: &Type,
        span: Span,
        owner: &[crate::defs::ModuleId],
    ) -> Option<Diagnostic> {
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
        let Type::Generic(head, args) = &ty else {
            return None;
        };
        let mut found =
            self.opaque_decoded(*head, args, &mut OpaqueWalk::default(), &[self.module])?;
        if (self.def(found.0.id.0)).is_some_and(|def| owner.contains(&def.module)) {
            found = self.opaque_decoded(*head, args, &mut OpaqueWalk::default(), owner)?;
        }
        let (ty, module) = found;
        Some(
            Diagnostic::error(
                Code::Undecodable,
                span,
                format!(
                    "type '{}' cannot be decoded outside module '{module}': it is opaque, and \
                     '{module}' writes no '{}' impl for it",
                    opaque_name(ty, module),
                    self.written_builtin("json.Decode")
                ),
            )
            .with_help(format!(
                // (Code for the module `module`, not this file: the trait by
                // its own name. own name)
                "decode it inside module '{module}', or write `trait json.Decode for {}` there",
                ty.name
            )),
        )
    }
}

/// A walk of `TypeChecker::opaque_decoded`: the instances it looked
/// into, those it is inside on its way down (`decodable::Way`), and how
/// many parts past a decoder's limits it passed over.
/// `constant`: the walk is in a field whose declared type names no
/// parameter of its type (`f: Option(T(W(Int)))`), whose instances do
/// not grow.
#[derive(Default)]
struct OpaqueWalk {
    seen: super::decodable::TypeSet,
    /// The instances with a written `json.Decode` impl it met.
    impls: super::decodable::TypeSet,
    way: super::decodable::Way,
    past: usize,
    constant: bool,
}

/// `ty` of `module`, as the opaque errors name it: `mail.User`.
pub(super) fn opaque_name(ty: TypeRef, module: Symbol) -> std::string::String {
    format!("{module}.{}", ty.name)
}

/// The help of every opaque error.
pub(super) fn opaque_help(module: Symbol) -> std::string::String {
    format!("use the functions of module '{module}'")
}
