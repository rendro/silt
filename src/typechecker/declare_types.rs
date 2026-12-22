use super::*;

/// The type variables of a type declaration, for
/// [`TypeChecker::resolve_declared`].
pub(super) struct DeclVars {
    /// Its parameters, and the variables reported as not being one.
    known: std::collections::HashSet<Symbol>,
    /// Each lowercase name its body writes where a type stands, in the
    /// order of its first use, with the place of that use.
    written: Vec<(Symbol, Span)>,
    /// Each of them written with a type argument (`m(Int)`), with the
    /// place of its first such use.
    applied: Vec<(Symbol, Span)>,
}

impl DeclVars {
    fn of(td: &TypeDecl) -> Self {
        let (mut written, mut applied) = (Vec::new(), Vec::new());
        let mut write = |name: Symbol, span: Span, is_applied: bool| {
            let list: &mut Vec<(Symbol, Span)> = match is_applied {
                true => &mut applied,
                false => &mut written,
            };
            if !list.iter().any(|(seen, _)| *seen == name) {
                list.push((name, span));
            }
        };
        match &td.body {
            TypeBody::Enum(variants) => (variants.iter())
                .flat_map(|variant| &variant.fields)
                .for_each(|te| te.each_type_var(&mut write)),
            TypeBody::Record(fields) => fields.iter().for_each(|f| f.ty.each_type_var(&mut write)),
            TypeBody::Alias(target) => target.each_type_var(&mut write),
        }
        DeclVars {
            known: td.params.iter().copied().collect(),
            written,
            applied,
        }
    }

    /// Where `name` is reported: its first use with a type argument
    /// (`true`), else its first use.
    fn first_use(&self, name: Symbol) -> Option<(Span, bool)> {
        let find = |list: &[(Symbol, Span)]| {
            (list.iter()).find_map(|(written, at)| (*written == name).then_some(*at))
        };
        match find(&self.applied) {
            Some(at) => Some((at, true)),
            None => find(&self.written).map(|at| (at, false)),
        }
    }
}

impl TypeChecker {
    /// Refuse each name of `items` (fields, variants, methods) written
    /// again in its list, at the repeat, with `label` at the first:
    /// `text` names the repeat.
    pub(super) fn refuse_repeats(
        &mut self,
        items: impl IntoIterator<Item = (Symbol, Span)>,
        code: Code,
        label: &str,
        text: impl Fn(Symbol) -> String,
    ) {
        let mut firsts: HashMap<Symbol, Span> = HashMap::new();
        for (name, at) in items {
            match firsts.get(&name) {
                Some(&first) => self
                    .errors
                    .push(Diagnostic::error(code, at, text(name)).with_label(first, label)),
                None => {
                    firsts.insert(name, at);
                }
            }
        }
    }

    // ── Register type declarations ──────────────────────────────────

    pub(super) fn register_type_decl(&mut self, td: &TypeDecl, env: &mut TypeEnv) {
        // Reject redefinition of reserved type-system sentinel
        // names. `TypeOf` is used internally as the head of
        // `Type::builtin("TypeOf", [..])` to represent a type
        // descriptor (e.g. the runtime value produced by `Employee` when
        // used as a first-class type argument to `json.parse`). A user
        // declaring `type TypeOf(a) { Foo(a) }` would bind `Foo` as a
        // constructor returning a value structurally indistinguishable
        // from that internal descriptor, which silently typechecks and
        // then fails at runtime with "type argument must be a record
        // type". Reject at declaration time for a clear diagnostic. See
        // the sibling guard for builtin trait names in
        // `register_trait_decl` below.
        let td_name_str = resolve(td.name);
        if td_name_str == "TypeOf" {
            self.error(
                Code::InvalidTypeDeclaration,
                format!("'{td_name_str}' is a reserved type name used by the type system"),
                td.name_span,
            );
            return;
        }
        // A type-decl whose name shadows a builtin scalar/container
        // type of the prelude (Int, Float, Bool, String, List, Map,
        // Set, Channel, Tuple, Fn, Bytes — the authoritative list is
        // `BUILTIN_TYPES` in `src/types/builtins.rs`, less the types of
        // builtin modules such as `regex.Regex`, which reserve no name,
        // as `time.Weekday` does not) is rejected at
        // the declaration with one diagnostic: it would overwrite the
        // builtin binding, and what is said of the type's structural
        // traits would go by fields the *builtin* type does not have
        // (a cascade of "unknown method 'x' on type Int" errors with no
        // place). Mirrors the variant-shadow error shape below.
        if crate::types::builtins::is_prelude_name(td_name_str.as_str()) {
            self.errors.push(
                Diagnostic::error(
                    Code::InvalidTypeDeclaration,
                    td.name_span,
                    format!("type '{td_name_str}' shadows builtin type '{td_name_str}'"),
                )
                .with_help("choose a different name"),
            );
            return;
        }
        let ty = self.own_type(td.name);
        // B2: populate the span hint used by `resolve_type_expr` for any
        // arity error on field / variant type annotations.
        let prev_type_span = self.current_type_anno_span.replace(td.span);
        // Create a mapping from type param names to placeholder type vars
        let mut param_vars: HashMap<Symbol, Type> = HashMap::new();
        for p in &td.params {
            let tv = self.fresh_var();
            param_vars.insert(*p, tv);
        }
        let mut known = DeclVars::of(td);

        // Phase D: type aliases follow a parallel registration path
        // — resolve the target with each param bound to a fresh
        // TyVar, then register into the canonical
        // alias registry. Aliases never appear in `enums` /
        // `records`, have no structural traits of their own (they
        // are the target's), and emit no constructor bindings.
        // Early-return before the stamps at the end of the function.
        if let TypeBody::Alias(target_te) = &td.body {
            self.register_type_alias(td, target_te, &mut param_vars, &mut known);
            self.current_type_anno_span = prev_type_span;
            return;
        }

        match &td.body {
            TypeBody::Enum(variants) => {
                let mut variant_infos = Vec::new();
                let variant_defs = self.variant_resolutions(ty);

                // Compute the TyVar ids for each type parameter once,
                // before the variant loop (they are the same for every variant).
                let var_ids: Vec<TyVar> = td
                    .params
                    .iter()
                    .map(|p| match &param_vars[p] {
                        Type::Var(v) => *v,
                        _ => unreachable!(),
                    })
                    .collect();

                // A variant written twice (the second would take the
                // first's constructor).
                self.refuse_repeats(
                    variants.iter().map(|v| (v.name, v.name_span)),
                    Code::DuplicateDeclaration,
                    "first declared here",
                    |name| format!("duplicate variant '{name}' in enum '{}'", td.name),
                );

                for variant in variants {
                    let field_types: Vec<Type> = variant
                        .fields
                        .iter()
                        .map(|te| self.resolve_declared(td, te, &mut known, &mut param_vars, true))
                        .collect();

                    variant_infos.push(VariantInfo {
                        name: variant.name,
                        field_types: field_types.clone(),
                    });

                    // Register the constructor in the type environment
                    let type_params: Vec<Type> =
                        td.params.iter().map(|p| param_vars[p].clone()).collect();

                    let result_type = if type_params.is_empty() {
                        Type::Generic(ty, vec![])
                    } else {
                        Type::Generic(ty, type_params)
                    };

                    let scheme = Scheme {
                        vars: var_ids.clone(),
                        ty: if field_types.is_empty() {
                            // No-arg constructor is just a value
                            result_type
                        } else {
                            Type::Fun(field_types, Box::new(result_type))
                        },
                        preds: vec![],
                    };
                    // The variant's definition's scheme, which a use of it
                    // reads: two enums may have variants of one name.
                    if let Some(crate::defs::Res::Def(id)) = variant_defs.get(&variant.name) {
                        self.tables.schemes.insert(*id, scheme);
                    }
                }

                // Register the enum type name as a value so it can be
                // passed to `type a` parameters (`json.parse(body, Color)`,
                // user-defined decoders, etc.). Mirrors the record path.
                // Skipped when a variant shares the enum's name
                // (e.g. `type Box(a) { Box(a) }`) because the variant
                // constructor is already bound under the same symbol.
                let variant_shares_name = variant_infos.iter().any(|v| v.name == td.name);
                if !variant_shares_name {
                    let enum_ty = if td.params.is_empty() {
                        Type::Generic(ty, vec![])
                    } else {
                        let args: Vec<Type> =
                            td.params.iter().map(|p| param_vars[p].clone()).collect();
                        Type::Generic(ty, args)
                    };
                    let scheme = Scheme {
                        vars: var_ids.clone(),
                        ty: Type::type_of(enum_ty),
                        preds: vec![],
                    };
                    env.define(td.name, scheme);
                }

                self.tables.enums.insert(
                    ty,
                    EnumInfo {
                        params: td.params.clone(),
                        param_var_ids: var_ids,
                        variants: variant_infos,
                    },
                );
            }
            TypeBody::Record(fields) => {
                // A field written twice (the second would take the
                // first's place in the record's layout).
                self.refuse_repeats(
                    fields.iter().map(|f| (f.name, f.name_span)),
                    Code::DuplicateRecordField,
                    "first declared here",
                    |name| format!("duplicate field '{name}' in record type '{}'", td.name),
                );
                let field_types: Vec<(Symbol, Type)> = fields
                    .iter()
                    .map(|f| {
                        let ty =
                            self.resolve_declared(td, &f.ty, &mut known, &mut param_vars, true);
                        (f.name, ty)
                    })
                    .collect();

                // Store param_var_ids for parameterized record types
                if !td.params.is_empty() {
                    let var_ids: Vec<TyVar> = td
                        .params
                        .iter()
                        .map(|p| match &param_vars[p] {
                            Type::Var(v) => *v,
                            _ => unreachable!(),
                        })
                        .collect();
                    self.tables.record_param_var_ids.insert(ty, var_ids);
                }

                self.tables.records.insert(
                    ty,
                    RecordInfo {
                        fields: field_types.clone(),
                        params: td.params.clone(),
                    },
                );

                // Register the record type name as a value so it can be
                // passed to a `type a` parameter, e.g. `json.parse(body, Employee)`.
                // The value is a TYPE DESCRIPTOR at runtime (represented
                // as `Value::TypeDescriptor(name)`), so its type must
                // be `TypeOf(Employee)` rather than `Employee` itself —
                // otherwise the typechecker would let users write things
                // like `Employee.field` or use the descriptor as an
                // instance (as primitive descriptors are).
                //
                // For parameterized records (`type Box(a) { ... }`),
                // fresh type vars are generated for each param so
                // `json.parse(Box, ...)` can unify with a monomorphic
                // instance at the call site.
                let record_ty = Type::Generic(ty, Vec::new());
                let scheme = if td.params.is_empty() {
                    Scheme {
                        vars: vec![],
                        ty: Type::type_of(record_ty),
                        preds: vec![],
                    }
                } else {
                    // Re-use the param TyVars that parameterize the
                    // record's fields so the descriptor type is
                    // `forall a. TypeOf(Box(a))` — generalizing makes
                    // each call instantiate its own fresh vars.
                    let var_ids: Vec<TyVar> = td
                        .params
                        .iter()
                        .map(|p| match &param_vars[p] {
                            Type::Var(v) => *v,
                            _ => unreachable!(),
                        })
                        .collect();
                    let args: Vec<Type> = td.params.iter().map(|p| param_vars[p].clone()).collect();
                    let generic_record = Type::Generic(ty, args);
                    Scheme {
                        vars: var_ids,
                        ty: Type::type_of(generic_record),
                        preds: vec![],
                    }
                };
                env.define(td.name, scheme);
            }
            TypeBody::Alias(_) => {
                // Phase D: handled by the early-return path above.
                // This arm is unreachable but kept for exhaustiveness.
                unreachable!("alias decls handled before this match");
            }
        }

        self.current_type_anno_span = prev_type_span;
    }

    /// The type `te` written in the declaration `td` (`canonical`: with
    /// aliases expanded), with the type variables `known` holds, which
    /// are the declaration's parameters and the variables reported
    /// already.
    ///
    /// Resolving a type adds every lowercase name it meets to
    /// `param_vars`, so a variable the declaration does not declare
    /// after its name (`type Maybe { Some(a) }`) would be one variable
    /// for every use of the type, fixed by the first. Such a variable
    /// is reported, and stands for an error type from then on, so that
    /// the uses of the type say nothing more of it.
    fn resolve_declared(
        &mut self,
        td: &TypeDecl,
        te: &TypeExpr,
        vars: &mut DeclVars,
        param_vars: &mut HashMap<Symbol, Type>,
        canonical: bool,
    ) -> Type {
        let resolve_in =
            |checker: &mut Self, param_vars: &mut HashMap<Symbol, Type>| match canonical {
                true => checker.resolve_type_expr(te, param_vars),
                false => checker.resolve_type_expr_inner(te, param_vars),
            };
        let outer = self.declaring_type.replace((td.name, td.params.clone()));
        let ty = resolve_in(self, param_vars);
        self.declaring_type = outer;
        let mut undeclared: Vec<Symbol> = (param_vars.keys())
            .copied()
            .filter(|name| !vars.known.contains(name))
            .collect();
        if undeclared.is_empty() {
            return ty;
        }
        undeclared.sort_by_key(|name| {
            (
                vars.first_use(*name).map(|(at, _)| at.start),
                resolve(*name),
            )
        });
        // The parameters the declaration needs, for the help: the
        // declared ones, then each variable of the body in the order of
        // its first use, but one written with a type argument: a type's
        // parameters are types.
        let declared = (td.params.iter().copied())
            .chain(vars.written.iter().map(|(name, _)| *name))
            .filter(|name| !vars.applied.iter().any(|(applied, _)| applied == name))
            .filter(|name| !self.case_mismatched_type_name(&resolve(*name), false))
            .fold(Vec::new(), |mut names, name| {
                if !names.contains(&name) {
                    names.push(name);
                }
                names
            })
            .iter()
            .map(|name| resolve(*name))
            .collect::<Vec<_>>()
            .join(", ");
        for name in undeclared {
            vars.known.insert(name);
            param_vars.insert(name, Type::Error);
            let text = resolve(name);
            let diagnostic = match vars.first_use(name).unwrap_or((te.span, false)) {
                (at, true) => Diagnostic::error(
                    Code::KindMismatch,
                    at,
                    format!(
                        "type variable '{text}' of '{}' is written with a type argument: the \
                         parameters of a type are types",
                        td.name
                    ),
                ),
                (at, false) => Diagnostic::error(
                    Code::InvalidTypeDeclaration,
                    at,
                    format!("type variable '{text}' is not a parameter of '{}'", td.name),
                )
                .with_help(format!(
                    "declare it after the type's name: `type {}({declared})`",
                    td.name
                )),
            };
            self.errors.push(diagnostic);
        }
        resolve_in(self, param_vars)
    }

    /// Declare the module's type aliases, each after the aliases its
    /// target names, wherever they are written: so an alias is declared
    /// with the size of its whole expansion known (`Resolver::sizes`),
    /// and once all are, every other declaration is written out at once.
    ///
    /// Aliases that name each other in a ring (`type A = B`, `type B =
    /// A`) stand for no type: that is one error, at the last of them, and
    /// each stands for `Type::Error`, of which nothing more is said.
    pub(super) fn declare_aliases(&mut self, decls: &[Decl], env: &mut TypeEnv) {
        let aliases: Vec<(&TypeDecl, &TypeExpr)> = (decls.iter())
            .filter_map(|decl| match decl {
                Decl::Type(td) => match &td.body {
                    TypeBody::Alias(target) => Some((td, target)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let mut at: HashMap<TypeRef, Vec<usize>> = HashMap::new();
        for (i, (td, _)) in aliases.iter().enumerate() {
            at.entry(self.own_type(td.name)).or_default().push(i);
        }
        let next: Vec<Vec<usize>> = (aliases.iter())
            .map(|(_, target)| {
                let mut named = Vec::new();
                target.each(&mut |te| {
                    if let TypeExprKind::Named { name, .. } | TypeExprKind::Generic { name, .. } =
                        &te.kind
                        && let Some(of) = self.named_type(te.res, *name).and_then(|ty| at.get(&ty))
                    {
                        named.extend(of);
                    }
                });
                named
            })
            .collect();
        let nodes: Vec<usize> = (0..aliases.len()).collect();
        for mut part in super::order::strong_parts(&nodes, &next) {
            let ring = super::order::is_ring(&part, &next);
            part.sort_unstable();
            for &i in &part {
                self.register_type_decl(aliases[i].0, env);
            }
            let last = part[part.len() - 1];
            let (td, target) = aliases[last];
            if !ring {
                self.judge_alias_size(self.own_type(td.name), target.span);
                continue;
            }
            // (A name no type may have was refused for that.)
            if self.rejected_types.contains(&self.own_type(td.name)) {
                continue;
            }
            let way = super::order::way_to(|i| next[i].iter().map(|&to| (to, ())), last, last);
            let chain: Vec<String> = (std::iter::once(last).chain(way.iter().map(|step| step.0)))
                .map(|i| resolve(aliases[i].0.name))
                .collect();
            self.error(
                Code::InvalidTypeDeclaration,
                format!(
                    "type alias '{}' forms a cycle: {}",
                    td.name,
                    chain.join(" -> ")
                ),
                target.span,
            );
            for &i in &part {
                self.refuse_alias(self.own_type(aliases[i].0.name));
            }
        }
    }

    /// Register a `type Foo(...) = <target>` alias in the session's
    /// [`crate::types::canonical::Resolver`], its parameters bound to the
    /// fresh `TyVar`s in `param_vars`.
    ///
    /// The target is kept as it is written, an alias it names as
    /// `Type::Generic(alias, args)` in its parts too
    /// (`alias_parts_as_written`): it is written out at each use.
    fn register_type_alias(
        &mut self,
        td: &TypeDecl,
        target_te: &TypeExpr,
        param_vars: &mut HashMap<Symbol, Type>,
        known: &mut DeclVars,
    ) {
        let outer = std::mem::replace(&mut self.alias_parts_as_written, true);
        let target = self.resolve_declared(td, target_te, known, param_vars, false);
        self.alias_parts_as_written = outer;
        // The alias-param TyVar ids in source order.
        let param_var_ids: Vec<TyVar> = (td.params.iter())
            .map(|p| match param_vars.get(p) {
                Some(Type::Var(v)) => *v,
                // (register_type_decl made a variable of each.)
                _ => unreachable!("alias param missing from param_vars"),
            })
            .collect();
        self.tables.resolver.register_alias(
            self.own_type(td.name),
            crate::types::canonical::AliasInfo {
                params: td.params.clone(),
                param_var_ids,
                target,
            },
        );
    }

    /// An alias whose target, written at `span`, would expand past the
    /// limit of a type: the error, and the alias stands for
    /// `Type::Error`, so its uses are not told again.
    fn judge_alias_size(&mut self, alias: TypeRef, span: Span) {
        if let Some(by) = self.tables.resolver.past_limit(alias) {
            self.refuse_too_large(by, span);
            self.refuse_alias(alias);
        }
    }

    /// The alias `alias`, refused where it is declared, stands for
    /// `Type::Error`.
    fn refuse_alias(&mut self, alias: TypeRef) {
        if let Some(mut info) = self.tables.resolver.lookup_alias(alias) {
            info.target = Type::Error;
            self.tables.resolver.register_alias(alias, info);
        }
    }
}
