use super::*;

/// How many characters a type a message writes short takes at most
/// (`TypeChecker::show_type_short`), as many as the run time's decoder
/// Errs give one (`decode::shown_short`).
const SHORT_TYPE: usize = 200;

impl TypeChecker {
    /// The signature of the function `f`, of the scheme `scheme`, as an
    /// editor's hover and the REPL's `:doc` write it (HK8): `fn ident(x:
    /// a) -> a`, `fn twice(xs: m(Int)) -> m(Int) where m: Functor`, a
    /// type variable by the name its annotation gives it (else a type
    /// constructor variable `m`, `n`, ..., a type variable a letter);
    /// and the function's type with its variables so named.
    pub(super) fn written_signature(&self, f: &FnDecl, scheme: &Scheme) -> Option<Signature> {
        let ty = self.apply(&scheme.ty);
        let Type::Fun(params, ret) = &ty else {
            return None;
        };
        // (Sets: a signature may have thousands of variables.)
        let quantified: Distinct<TyVar> = scheme.vars.iter().copied().collect();
        let free = free_vars_in(&ty);
        let generic = free.iter().any(|v| quantified.contains(v));
        if params.len() != f.params.len() {
            return None;
        }
        let heads: Distinct<TyVar> = (crate::types::constructor_heads(&ty).into_iter())
            .filter(|v| quantified.contains(v))
            .collect();
        // (A letter is no name of a parameter: `fn pair(a: c, b: d)`.)
        let mut taken: Vec<String> = (f.params.iter())
            .filter_map(|param| match (&param.kind, &param.pattern.kind) {
                (ParamKind::Data, PatternKind::Ident(name)) => Some(resolve(*name)),
                _ => None,
            })
            .collect();
        // The names the declaration's annotations give its variables
        // (`n` of `fn mx(a: n, b: n) -> n`): a variable is shown so.
        let mut declared: HashMap<TyVar, Symbol> = HashMap::new();
        for (param, ty) in f.params.iter().zip(params) {
            if let (ParamKind::Data, Some(written)) = (&param.kind, &param.ty) {
                self.declared_var_names(written, ty, &mut declared);
            }
        }
        if let Some(written) = &f.return_type {
            self.declared_var_names(written, ret, &mut declared);
        }
        // (Letters skip the declared names: `fn f(p, x: a) -> a` is
        // `fn f(p: b, x: a) -> a`.)
        taken.extend(declared.values().map(|name| resolve(*name)));
        let mut used: Vec<String> = Vec::new();
        let mut mapping: HashMap<TyVar, Type> = HashMap::new();
        let mut constructors = ["m", "n", "o", "p", "q", "r"].into_iter().map(String::from);
        let mut letters = ('a'..='z').map(|c| c.to_string());
        for v in free {
            if !quantified.contains(&v) {
                continue;
            }
            // (A name the declaration writes is the variable's, even where
            // it is a parameter's name too; no other variable takes it.)
            let written = (declared.get(&v).map(|name| resolve(*name)))
                .filter(|name| !used.contains(name))
                .or_else(|| {
                    (self.tables.constructor_names.get(&v))
                        .map(|name| resolve(*name))
                        .filter(|name| heads.contains(&v) && !taken.contains(name))
                });
            let name = match written {
                Some(name) => Some(name),
                None if heads.contains(&v) => constructors.find(|n| !taken.contains(n)),
                None => letters.find(|n| !taken.contains(n)),
            }
            .unwrap_or_else(|| "_".to_string());
            taken.push(name.clone());
            used.push(name.clone());
            let id = RigidId {
                var: v,
                name: intern(&name),
            };
            mapping.insert(v, Type::Rigid(id));
        }
        let named = |t: &Type| self.show_type(&substitute_vars(t, &mapping));
        let param_names: Vec<(String, bool)> = (f.params.iter())
            .map(|param| {
                let name = match &param.pattern.kind {
                    PatternKind::Ident(n) => resolve(*n),
                    _ => "_".to_string(),
                };
                (name, matches!(param.kind, ParamKind::Type))
            })
            .collect();
        let written_params: Vec<String> = (param_names.iter().zip(params))
            .map(|((name, is_type), ty)| match is_type {
                true => format!("type {name}"),
                false => format!("{name}: {}", named(ty)),
            })
            .collect();
        let mut text = format!("fn {}({})", f.name, written_params.join(", "));
        if !matches!(**ret, Type::Unit) {
            text.push_str(&format!(" -> {}", named(ret)));
        }
        // Each variable's bounds, by the variable's name, as `where`
        // writes them.
        let mut bounds: Vec<(String, Vec<String>)> = Vec::new();
        let mut parts: Vec<(String, Vec<(TraitKey, Vec<Type>)>)> = Vec::new();
        for pred in &scheme.preds {
            let Pred::Trait {
                tr, args, subject, ..
            } = pred
            else {
                continue;
            };
            let Type::Rigid(subject) = substitute_vars(&self.apply(subject), &mapping) else {
                continue;
            };
            let args: Vec<Type> = (args.iter())
                .map(|arg| substitute_vars(&self.apply(arg), &mapping))
                .collect();
            let bound = self.show_bound(*tr, &args);
            let subject = resolve(subject.name);
            let args: Vec<Type> = args.iter().map(|arg| self.apply(arg)).collect();
            match bounds.iter_mut().find(|(s, _)| *s == subject) {
                Some((_, traits)) if traits.contains(&bound) => {}
                Some((_, traits)) => {
                    traits.push(bound);
                    if let Some((_, written)) = parts.iter_mut().find(|(s, _)| *s == subject) {
                        written.push((*tr, args));
                    }
                }
                None => {
                    bounds.push((subject.clone(), vec![bound]));
                    parts.push((subject, vec![(*tr, args)]));
                }
            }
        }
        if !bounds.is_empty() {
            let bounds: Vec<String> = (bounds.iter())
                .map(|(subject, traits)| format!("{subject}: {}", traits.join(" + ")))
                .collect();
            text.push_str(&format!(" where {}", bounds.join(", ")));
        }
        Some(Signature {
            text,
            generic,
            ty: substitute_vars(&ty, &mapping),
            parts: Box::new(SignatureParts {
                name: f.name,
                params: param_names,
                bounds: parts,
            }),
        })
    }

    /// The names the annotation `written` gives the type variables of
    /// `ty`, the type it stands for, into `out` (the first name of each).
    fn declared_var_names(&self, written: &TypeExpr, ty: &Type, out: &mut HashMap<TyVar, Symbol>) {
        let ty = self.apply(ty);
        match (&written.kind, &ty) {
            (TypeExprKind::Named { name, .. }, Type::Var(v))
                if written.res == Some(crate::defs::Res::Local) =>
            {
                out.entry(*v).or_insert(*name);
            }
            (TypeExprKind::Generic { name, args, .. }, _) => {
                let parts: Vec<&Type> = match &ty {
                    Type::Generic(_, parts) => parts.iter().collect(),
                    Type::Container(container) => container.parts().collect(),
                    // `m(a)` of a constructor variable `m`.
                    Type::App(head, part) => {
                        if let Type::Var(v) = **head
                            && written.res == Some(crate::defs::Res::Local)
                        {
                            out.entry(v).or_insert(*name);
                        }
                        vec![&**part]
                    }
                    _ => return,
                };
                if parts.len() == args.len() {
                    for (arg, part) in args.iter().zip(parts) {
                        self.declared_var_names(arg, part, out);
                    }
                }
            }
            (TypeExprKind::Tuple(elems), Type::Container(Container::Tuple(parts)))
                if elems.len() == parts.len() =>
            {
                for (elem, part) in elems.iter().zip(parts) {
                    self.declared_var_names(elem, part, out);
                }
            }
            (TypeExprKind::Function(params, ret), Type::Fun(parts, ret_ty))
                if params.len() == parts.len() =>
            {
                for (param, part) in params.iter().zip(parts) {
                    self.declared_var_names(param, part, out);
                }
                self.declared_var_names(ret, ret_ty, out);
            }
            _ => {}
        }
    }

    // ── Error reporting ─────────────────────────────────────────────

    /// The two types of a message, rendered: two types of one name are
    /// told apart by their modules (`a.Pt` and `b.Pt`); the module's own
    /// type keeps its bare name.
    pub(super) fn show_apart(&self, a: &Type, b: &Type) -> (String, String) {
        let mut shown = self.show_types(&[a, b], false).into_iter();
        let a = shown.next().unwrap_or_default();
        (a, shown.next().unwrap_or_default())
    }

    /// The type of a message that names one type: a named type is
    /// qualified by its module when another type the session knows has
    /// its name (`other.Shape`, with `shapes.Shape` imported too).
    pub(super) fn show_type(&self, ty: &Type) -> String {
        self.show_types(&[ty], true).pop().unwrap_or_default()
    }

    /// `ty` as a message names it ([`Self::show_type`]); but where that
    /// is longer than [`SHORT_TYPE`] characters, written short, as the
    /// run time's decoder Errs write a type (`decode::shown_short`): a run
    /// of three or more of one wrapper (a list, a type at one argument) by
    /// its count, `W^33(Int)`, and the text cut at [`SHORT_TYPE`]
    /// characters with `…`.
    pub(super) fn show_type_short(&self, ty: &Type) -> String {
        /// The wrapper `ty` is with the one type it holds: a list, or a
        /// named type at one argument (`None` for a list).
        fn wrapper(ty: &Type) -> Option<(Option<TypeRef>, &Type)> {
            match ty {
                Type::Container(Container::List(t)) => Some((None, t)),
                Type::Generic(head, args) if args.len() == 1 => Some((Some(*head), &args[0])),
                _ => None,
            }
        }
        fn write(this: &TypeChecker, ty: &Type, out: &mut String) {
            if out.len() > SHORT_TYPE {
                return;
            }
            let name = |head: Option<TypeRef>| match head {
                Some(head) => this.show_type(&Type::Generic(head, Vec::new())),
                None => "List".to_string(),
            };
            if let Some((head, mut inner)) = wrapper(ty) {
                let mut run = 1;
                while let Some((next_head, next)) = wrapper(inner)
                    && next_head.map(|h| h.id) == head.map(|h| h.id)
                {
                    run += 1;
                    inner = next;
                }
                out.push_str(&name(head));
                match run {
                    // (Too short a run to count: each written.)
                    1 | 2 => {
                        out.push('(');
                        if let Some((_, t)) = wrapper(ty) {
                            write(this, t, out);
                        }
                        out.push(')');
                    }
                    run => {
                        out.push_str(&format!("^{run}("));
                        write(this, inner, out);
                        out.push(')');
                    }
                }
                return;
            }
            let parts = |open: &str, ts: &[&Type], out: &mut String| {
                out.push_str(open);
                for (at, t) in ts.iter().enumerate() {
                    if at > 0 {
                        out.push_str(", ");
                    }
                    write(this, t, out);
                    if out.len() > SHORT_TYPE {
                        return;
                    }
                }
                out.push(')');
            };
            match ty {
                Type::Container(Container::Tuple(ts)) if ts.len() > 1 => {
                    parts("(", &ts.iter().collect::<Vec<_>>(), out)
                }
                Type::Container(
                    c @ (Container::Map(..) | Container::Set(_) | Container::Channel(_)),
                ) => {
                    let open = match c {
                        Container::Map(..) => "Map(",
                        Container::Set(_) => "Set(",
                        _ => "Channel(",
                    };
                    parts(open, &c.parts().collect::<Vec<_>>(), out)
                }
                Type::Generic(head, args) if !args.is_empty() => parts(
                    &format!("{}(", name(Some(*head))),
                    &args.iter().collect::<Vec<_>>(),
                    out,
                ),
                other => out.push_str(&this.show_type(other)),
            }
        }
        let full = self.show_type(ty);
        if full.len() <= SHORT_TYPE {
            return full;
        }
        let mut out = String::new();
        write(self, ty, &mut out);
        if out.len() > SHORT_TYPE {
            let mut end = SHORT_TYPE;
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
            out.push('\u{2026}');
        }
        out
    }

    /// The types of one message (see `show_apart`, `show_type`): a type
    /// of another module is written as a program writes it, with its
    /// module (`json.Value`, `time.Date`, `shapes.Shape`); a prelude
    /// type and the module's own keep their bare names, unless another
    /// type of the message, or with `session` another type the session
    /// knows, has the name (`prelude.Option`, `a.Pt` and `b.Pt`). In a
    /// REPL cell a type of an earlier cell declared again since, which
    /// the cell cannot name, is written with its cell (`<repl:1>.H`).
    fn show_types(&self, types: &[&Type], session: bool) -> Vec<String> {
        // (A type constructor variable not decided yet is written by its
        // name, `m(Int)`.)
        let named: Vec<Type> = types.iter().map(|ty| self.name_constructors(ty)).collect();
        let types: Vec<&Type> = named.iter().collect();
        let types = types.as_slice();
        Type::show_all(types, |r, clash| {
            (clash
                || (session && self.type_name_clashes(r))
                || self.is_other_module(r)
                || self.described_type(r).is_some()
                || self.shadowed_cell_type(r))
            .then(|| self.qualified_type(r))
        })
    }

    /// `ty` with each type constructor variable that is still a
    /// unification variable written by the name of the annotation's
    /// variable it is a use of, for a message.
    fn name_constructors(&self, ty: &Type) -> Type {
        let mut mapping: HashMap<TyVar, Type> = HashMap::new();
        collect_app_heads(ty, &mut |v| {
            if let Some(name) = self.tables.constructor_names.get(&v) {
                mapping.insert(
                    v,
                    Type::Rigid(RigidId {
                        var: v,
                        name: *name,
                    }),
                );
            }
        });
        match mapping.is_empty() {
            true => ty.clone(),
            false => substitute_vars(ty, &mapping),
        }
    }

    /// Whether `r` is, in a REPL cell, a type of an earlier cell that the
    /// cell does not name by its name: a later cell declared it again.
    fn shadowed_cell_type(&self, r: TypeRef) -> bool {
        self.is_cell
            && !self.named_types.contains(&r.id.0)
            && self
                .def(r.id.0)
                .is_some_and(|def| self.cells.contains(&def.module))
    }

    /// Whether `r` is a type of another module than the one being
    /// checked that a message writes with its module (by
    /// `written_member`, the one naming rule): a builtin module's
    /// (`json`, `time`) or a program module's. Not a prelude type, not
    /// one of the module's own, not, in a REPL cell, one of an earlier
    /// cell, which the cell writes by its name. (Only a test: the name
    /// written is `written_member`'s.)
    pub(super) fn is_other_module(&self, r: TypeRef) -> bool {
        match crate::defs::builtin_types().get(r.id.0.0 as usize) {
            Some((_, module)) => module.is_some(),
            None => self
                .def(r.id.0)
                .filter(|def| def.module != self.module)
                .and_then(|def| self.module_name_here(def.module))
                .is_some_and(|module| !resolve(module).starts_with('<')),
        }
    }

    /// The name this module knows the module `module` by in a message
    /// and in the editor: the name the file gives it where it imports it
    /// (`errs` for `import da as errs`; a module imported twice by the
    /// first import's name); else its own name, but a module of another
    /// package by the path an import here writes for it (`da`, the key of
    /// a dependency whose library it is, imported here or not), never by
    /// the name the module calls itself (`lib`); None for another
    /// package's module no import here can reach (its names are written
    /// bare, its types described: `described_type`).
    pub(super) fn module_name_here(&self, module: crate::defs::ModuleId) -> Option<Symbol> {
        module_name_in(self, module)
    }

    /// Whether the file binds `name` at its top level: to a module or
    /// an item it imports, or to a definition of its own.
    pub(super) fn binds_here(&self, name: Symbol) -> bool {
        NamingContext::binds(self, name)
    }

    /// The name `name` of the module `module` (a type, a trait, a
    /// function, a variant) as this file writes it, in every message,
    /// help and answer of the editor: bare where the file imports the
    /// name (`import da.{ Sq }`: `Sq`), with the file's name for the
    /// module where it has one (`errs.Sq`, `t.parse_map`), else with the
    /// module's own name (`da.Sq`), or described where that name is one
    /// the file gives something else (`Sq of module other`). A name of
    /// this module, or of the prelude, is bare. The one rule (NAM-1).
    pub(super) fn written_member(&self, module: crate::defs::ModuleId, name: &str) -> String {
        if module == self.module {
            return name.to_string();
        }
        if let Some(builtin) = module.builtin_name() {
            let by_item = self.imported_by_item(module, name).is_some();
            return written_builtin_member(
                builtin,
                name,
                by_item,
                self.module_spelled.get(&module).copied(),
            );
        }
        if let Some(spelled) = self.spelling_in_reach(module, name) {
            return spelled;
        }
        match self.module_written(module) {
            // (An earlier REPL cell's "module" has no name a program
            // writes: its names are in scope by name.)
            Some(ModuleWritten::Named(m)) if resolve(m).starts_with('<') => name.to_string(),
            Some(ModuleWritten::Named(m)) => format!("{m}.{name}"),
            Some(written @ ModuleWritten::Described { .. }) => written
                .type_name(intern(name))
                .replace(crate::types::AFTER_ARGUMENTS, ""),
            None => name.to_string(),
        }
    }

    /// The definition `id` as this file writes it ([`Self::written_member`]):
    /// a function of another module (`t.parse_map`, `parse_map`), or of
    /// this module by its name.
    pub(super) fn written_def(&self, id: crate::defs::DefId) -> Option<String> {
        let def = self.def(id)?;
        Some(self.written_member(def.module, &resolve(def.name)))
    }

    /// The builtin function `qualified` (`toml.parse_map`, as the registry
    /// names it) as this file writes it ([`Self::written_member`]).
    pub(super) fn written_builtin(&self, qualified: &str) -> String {
        match qualified.split_once('.') {
            Some((module, name)) => match crate::defs::ModuleId::builtin(module) {
                Some(id) => self.written_member(id, name),
                None => qualified.to_string(),
            },
            None => qualified.to_string(),
        }
    }

    /// The builtin function that `written` names as this file writes it
    /// ([`Self::written_builtin`] the other way): `csv.stringify` for
    /// `c.stringify` under `import csv as c`, for `stringify` after `import
    /// csv.{ stringify }`, and for `csv.stringify`.
    pub(super) fn builtin_of_written(&self, written: &str) -> Option<String> {
        let found = (crate::module::builtin_modules().iter()).find_map(|module| {
            let id = crate::defs::ModuleId::builtin(module)?;
            let name = match written.rsplit_once('.') {
                Some((_, name)) => name,
                None => written,
            };
            (self.written_member(id, name) == written).then(|| format!("{module}.{name}"))
        });
        found.or_else(|| Some(written.to_string()))
    }

    /// How this module writes the module `module` of the program where a
    /// message, or the editor, names one of its types (see
    /// [`ModuleWritten`]): by the name `module_name_here` gives, or
    /// described where no import written here can reach it; a builtin
    /// module by `builtin_module_name_in`. None for this module itself
    /// and for the prelude.
    pub(super) fn module_written(&self, module: crate::defs::ModuleId) -> Option<ModuleWritten> {
        module_written_in(self, module)
    }

    /// What the editor needs to write another module's types as this
    /// module's messages do ([`ModuleNames`]): the file's names for the
    /// modules and its bindings. Each module is then named when the editor
    /// asks for it (`ModuleNames::written`). (Naming every module this
    /// one reaches when it was checked made an editor's session of a
    /// chain of n modules take time n squared.)
    pub(super) fn module_names(&self) -> ModuleNames {
        ModuleNames {
            module: self.module,
            module_spelled: self.module_spelled.clone(),
            bound: (self.module_spelled.values().chain(self.spelled.values()))
                .copied()
                .collect(),
            import_paths: self.import_paths.clone(),
            dependency_keys: self.dependency_keys.clone(),
            cells: self.cells.clone(),
        }
    }

    /// The variant `name` of the enum `enum_ty` as a program writes it:
    /// with its module where the enum is another module's (`json.Bool`,
    /// `shapes.Circle`), bare otherwise (`Some`, a variant of the
    /// module's own).
    /// Where the module's imports put a name of another module in
    /// reach, as they spell it (`spelling_in_reach`); the module's own
    /// name where none does.
    pub(super) fn written_variant(&self, enum_ty: TypeRef, name: Symbol) -> String {
        match self.is_other_module(enum_ty) {
            // (Of a module no import here reaches, by its own name: the
            // module's name is none the program can write.)
            true if self.variant_out_of_reach(enum_ty, name) => name.to_string(),
            true => match self.module_of_type(enum_ty) {
                Some(id) => self.written_member(id, &resolve(name)),
                None => name.to_string(),
            },
            false => name.to_string(),
        }
    }

    /// Whether the variant `name` of `enum_ty`, a type of another module,
    /// is one this module cannot write in any form: no import here puts
    /// it in reach, and none written here can (a module of a dependency's
    /// dependency, a dependency's module other than its library).
    pub(super) fn variant_out_of_reach(&self, enum_ty: TypeRef, name: Symbol) -> bool {
        let package = |m| self.tables.module_packages.get(&m);
        self.def(enum_ty.id.0).is_some_and(|def| {
            !def.module.is_builtin()
                && package(def.module) != package(self.module)
                && self.spelling_in_reach(def.module, &resolve(name)).is_none()
                && self.import_path(def.module).is_none()
        })
    }

    /// The variant `name` of `enum_ty` as this module can write it, or
    /// None where its imports put it in no reach (`import errs.{
    /// AppError }` names no `Io`): for a help that offers code to write.
    pub(super) fn variant_in_reach(&self, enum_ty: TypeRef, name: Symbol) -> Option<String> {
        match self.is_other_module(enum_ty) {
            true => self.spelling_in_reach(self.module_of_type(enum_ty)?, &resolve(name)),
            false => Some(name.to_string()),
        }
    }

    /// The module that declares the type `r`: a builtin module's
    /// pseudo-module, or a module of the graph. None for the prelude.
    pub(super) fn module_of_type(&self, r: TypeRef) -> Option<crate::defs::ModuleId> {
        match crate::defs::builtin_types().get(r.id.0.0 as usize) {
            Some((_, module)) => crate::defs::ModuleId::builtin(module.as_ref()?),
            None => self.def(r.id.0).map(|def| def.module),
        }
    }

    /// How this module writes the name `name` of the module `module`:
    /// bare where an import item brings it in (`import m.{ name }`), by
    /// the name the module is bound to where it is imported (its alias,
    /// `e.Io`; `dep.Shown` for a dependency's root module, whatever that
    /// module calls itself); None where no import puts it in reach. The
    /// one rule for every help that writes a name of another module.
    pub(super) fn spelling_in_reach(
        &self,
        module: crate::defs::ModuleId,
        name: &str,
    ) -> Option<String> {
        if let Some(binding) = self.imported_by_item(module, name) {
            return Some(binding.to_string());
        }
        (self.module_spelled.get(&module)).map(|binding| format!("{binding}.{name}"))
    }

    /// The name the file binds the name `name` of the module `module` to,
    /// where it imports it by item (`import m.{ name }`).
    pub(super) fn imported_by_item(
        &self,
        module: crate::defs::ModuleId,
        name: &str,
    ) -> Option<Symbol> {
        (self.spelled.iter())
            .find(|(id, _)| {
                self.def(**id)
                    .is_some_and(|def| def.module == module && resolve(def.name) == name)
            })
            .map(|(_, binding)| *binding)
    }

    /// The names the module binds the builtin modules it imports to
    /// (`j` for `import json as j`; a module imported twice by its first
    /// import's name): what the session's own helps write a builtin's name
    /// with (`Session::written_builtin`).
    pub(super) fn builtin_bindings(&self) -> HashMap<crate::defs::ModuleId, Symbol> {
        (self.module_spelled.iter())
            .filter(|(module, _)| module.builtin_name().is_some())
            .map(|(module, binding)| (*module, *binding))
            .collect()
    }

    /// The path an import of `module` would write here, for a help that
    /// names the import to add: the path an import of the module uses
    /// already (`import dep.{ T }`), the key of a dependency of the
    /// package whose library it is, a builtin module's name, or the name
    /// of a module of the same package. None for any other module (a
    /// module of a dependency's dependency, a dependency's module other
    /// than its library: no import written here reaches it), and for a
    /// path the file binds already (`NamingContext::binds`): that import would
    /// bind it twice. The one rule of every "after `import X`" a help
    /// offers.
    pub(super) fn import_path(&self, module: crate::defs::ModuleId) -> Option<Symbol> {
        import_path_in(self, module)
    }

    /// Whether another type the session knows has the name of `r`.
    fn type_name_clashes(&self, r: TypeRef) -> bool {
        let other = |o: &TypeRef| o.name == r.name && o.id != r.id;
        self.tables.enums.keys().any(other)
            || self.tables.records.keys().any(other)
            || crate::defs::builtin_type_id(&resolve(r.name)).is_some_and(|id| id != r.id)
    }

    /// The name of `r` written with its module: `a.Pt`, `time.Weekday`,
    /// `prelude.Option` for a prelude type; a module's own type keeps its
    /// bare name, and so in a REPL cell does a type of an earlier cell
    /// that the cell names by its name (`<repl:1>.H` is the `H` an
    /// earlier cell declared again).
    fn qualified_type(&self, r: TypeRef) -> String {
        match crate::defs::builtin_types().get(r.id.0.0 as usize) {
            Some((_, Some(module))) => match crate::defs::ModuleId::builtin(module) {
                Some(id) => self.written_member(id, &resolve(r.name)),
                None => format!("{module}.{}", r.name),
            },
            Some((_, None)) => format!("prelude.{}", r.name),
            None => match self.def(r.id.0) {
                Some(def)
                    if def.module != self.module
                        && !(self.is_cell
                            && self.cells.contains(&def.module)
                            && self.named_types.contains(&r.id.0)) =>
                {
                    match self.spelling_in_reach(def.module, &resolve(r.name)) {
                        Some(spelled) => spelled,
                        None => match self.module_written(def.module) {
                            Some(ModuleWritten::Named(module)) => format!("{module}.{}", r.name),
                            Some(written @ ModuleWritten::Described { .. }) => {
                                written.type_name(r.name)
                            }
                            None => r.name.to_string(),
                        },
                    }
                }
                _ => r.name.to_string(),
            },
        }
    }

    /// The type `r` of a module of another package that no import
    /// written here can reach (a dependency's dependency, a dependency's
    /// module other than its library), in the one form a message writes
    /// such a type in, which is no code: `InErr of package inner`, `UErr
    /// of module util of package da` (the arguments of a generic one
    /// before the description, see [`crate::types::AFTER_ARGUMENTS`]).
    /// None for any other type.
    fn described_type(&self, r: TypeRef) -> Option<String> {
        let def = self.def(r.id.0)?;
        match self.module_written(def.module)? {
            written @ ModuleWritten::Described { .. } => Some(written.type_name(r.name)),
            ModuleWritten::Named(_) => None,
        }
    }

    /// The name of `r` as the module being checked writes it, for a
    /// hint that spells code: a type of another module with the module
    /// (`time.Date`), by the name an import here binds it to (`Sq`,
    /// `sh.Sq`); a prelude type bare unless another type has its name;
    /// in a REPL cell the types of the earlier cells are in scope by name.
    pub(super) fn written_type(&self, r: TypeRef) -> String {
        if let Some((_, None)) = crate::defs::builtin_types().get(r.id.0.0 as usize)
            && !self.type_name_clashes(r)
        {
            return r.name.to_string();
        }
        let qualified = self
            .qualified_type(r)
            .replace(crate::types::AFTER_ARGUMENTS, "");
        // (An earlier cell's "module" has no name a program writes.)
        match self.is_cell && qualified.starts_with('<') {
            true => r.name.to_string(),
            false => qualified,
        }
    }

    /// The name of the trait `t` in a message, as a program writes it:
    /// a trait of another module with its module (`json.Encode`,
    /// `a.Show`); a prelude trait and the module's own bare (`Display`),
    /// unless another trait the session knows has its name
    /// (`prelude.Display` beside a program's `Display`), or in a REPL
    /// cell, of an earlier cell's, unless the cell names it by its name
    /// (`<repl:1>.Greet` is the `Greet` a later cell declared again).
    pub(super) fn show_trait(&self, t: TraitKey) -> String {
        let of_another_module = match crate::defs::builtin_trait_of_id(t.id.0) {
            Some((_, module)) => module.is_some(),
            None => self
                .def(t.id.0)
                .filter(|def| def.module != self.module)
                .and_then(|def| self.tables.module_names.get(&def.module))
                .is_some_and(|module| !resolve(*module).starts_with('<')),
        };
        let clashes = self
            .tables
            .traits
            .keys()
            .any(|o| o.name == t.name && o.id != t.id);
        let named_by_cell = self.is_cell
            && self.named_types.contains(&t.id.0)
            && (self.def(t.id.0)).is_some_and(|def| self.cells.contains(&def.module));
        match of_another_module || (clashes && !named_by_cell) {
            true => self.show_trait_in_module(t),
            false => t.name.to_string(),
        }
    }

    /// The name of the trait `t` as the module being checked writes it:
    /// by the name an import here binds it to (`Show`, `sh.Show`), else
    /// with its module where another module declares it (`m.Show`,
    /// `json.Encode`), a prelude trait by its name (`Display`); in a
    /// REPL cell the traits of the earlier cells are in scope by name.
    pub(super) fn written_trait(&self, t: TraitKey) -> String {
        if let Some((name, None)) = crate::defs::builtin_trait_of_id(t.id.0) {
            return name.to_string();
        }
        let qualified = self.show_trait_in_module(t);
        // (An earlier cell's "module" has no name a program writes.)
        match self.is_cell && qualified.starts_with('<') {
            true => t.name.to_string(),
            false => qualified,
        }
    }

    /// The trait with the module that declares it, where that is not
    /// the module being checked: `a.Show`, `prelude.Display`.
    pub(super) fn show_trait_in_module(&self, t: TraitKey) -> String {
        if let Some((_, module)) = crate::defs::builtin_trait_of_id(t.id.0) {
            return match module.and_then(crate::defs::ModuleId::builtin) {
                Some(id) => self.written_member(id, &resolve(t.name)),
                None => format!("prelude.{}", t.name),
            };
        }
        match self.def(t.id.0) {
            Some(def) if def.module != self.module => {
                self.written_member(def.module, &resolve(t.name))
            }
            _ => t.name.to_string(),
        }
    }

    /// The quick fix for a value where a `Result` is expected: wrap the
    /// expression in `Ok(...)`.
    pub(super) fn add_ok_wrap_fix(d: &mut Diagnostic, got: &Type, expected: &Type) {
        let is_result = |t: &Type| matches!(t, Type::Generic(n, _) if n.is_builtin("Result"));
        if is_result(expected) && !is_result(got) && d.span.is_in_source() {
            let (start, end) = (
                Span::point(d.span.file, d.span.start),
                Span::point(d.span.file, d.span.end),
            );
            d.fixes.push(crate::diagnostic::Fix {
                title: "Wrap expression in `Ok(...)`".to_string(),
                edits: vec![(start, "Ok(".to_string()), (end, ")".to_string())],
            });
        }
    }

    /// If `got` is a `Result(_, _)` or `Option(_)` but `expected` is
    /// not, the help line that explains how to thread the value
    /// through: the raw "expected String, got Result(String, _)" is
    /// correct but doesn't say how to fix it; the help points at `?` and
    /// `result.flat_map` / `option.flat_map`. A `String` where a
    /// `regex.Regex` is expected (a pattern given as text) is told to
    /// compile it, and one where a `url.Url` is expected to parse it.
    pub(super) fn chain_hint(&self, got: &Type, expected: &Type) -> Option<std::string::String> {
        let is_wrapper = |t: &Type, name: &str| -> bool { t.is_builtin(name) };
        // (A type constructor, `Option(_)`, holds no value to chain.)
        if matches!(got, Type::Con(..)) {
            return None;
        }
        // (A pattern written where a compiled one is taken.)
        if matches!(got, Type::String) && expected.is_builtin("Regex") {
            return Some(format!(
                "a regex function takes a compiled pattern: make one with `{}(pattern)`, once, \
                 and pass it on",
                self.written_builtin("regex.compile")
            ));
        }
        // (A URL written as text where a Url is taken.)
        if matches!(got, Type::String) && expected.is_builtin("Url") {
            // (With the import to add where the file has none.)
            let module = crate::defs::ModuleId::builtin("url");
            let after = module
                .filter(|module| self.spelled_module(*module).is_none())
                .and_then(|module| self.import_path(module))
                .map_or(String::new(), |path| format!(" (after `import {path}`)"));
            return Some(format!(
                "a URL is a `{}`: read one with `{}(text)`{after}, or build one with the \
                 url module, and pass it on",
                self.written_builtin("url.Url"),
                self.written_builtin("url.parse")
            ));
        }
        if is_wrapper(expected, "Result") || is_wrapper(expected, "Option") {
            return None;
        }
        if is_wrapper(got, "Result") {
            return Some(format!(
                "to chain through a `Result`, use `?` to propagate the \
                 error, or `|> {} {{ x -> ... }}` to continue the \
                 pipeline on the Ok value",
                self.written_builtin("result.flat_map")
            ));
        }
        if is_wrapper(got, "Option") {
            return Some(format!(
                "to chain through an `Option`, use `?` to propagate \
                 `None`, or `|> {} {{ x -> ... }}` to continue the \
                 pipeline on the Some value",
                self.written_builtin("option.flat_map")
            ));
        }
        None
    }

    pub(super) fn error(
        &mut self,
        code: Code,
        message: impl Into<std::string::String>,
        span: Span,
    ) {
        self.errors.push(Diagnostic::error(code, span, message));
    }

    /// An error with a message and, when there is one, a help line: what
    /// the `*_message` helpers that suggest a close name return.
    pub(super) fn error_help(
        &mut self,
        code: Code,
        (message, help): (std::string::String, Option<std::string::String>),
        span: Span,
    ) {
        let mut d = Diagnostic::error(code, span, message);
        d.help.extend(help);
        self.errors.push(d);
    }

    /// The known type that `name`, a name in a type annotation, spells
    /// in the wrong case: `int` → `Int`, `INT` → `Int`, `option` →
    /// `Option`. Type names are case-sensitive and declarations must be
    /// capitalised, so such a name can only be a typo for that type.
    /// Unless `name` is applied to arguments (`q(Int)`), one-letter
    /// names are left alone: `a`, `e`, `t` are the usual type variables,
    /// whatever types a program declares.
    pub(super) fn case_mismatched_type_name(&self, name: &str, applied: bool) -> Option<String> {
        if !applied && name.chars().count() < 2 {
            return None;
        }
        (self.type_names())
            .filter(|candidate| candidate != name && candidate.eq_ignore_ascii_case(name))
            .min()
    }

    /// The names of the types the session knows: the builtin ones, the
    /// records, enums and aliases.
    fn type_names(&self) -> impl Iterator<Item = String> + '_ {
        (crate::types::builtins::BUILTIN_TYPES.iter())
            .map(|t| t.name.to_string())
            .chain(self.tables.records.keys().map(|t| resolve(t.name)))
            .chain(self.tables.enums.keys().map(|t| resolve(t.name)))
            .chain(self.tables.type_aliases.iter().map(|t| resolve(t.name)))
    }

    /// The "unknown type" error for `name` (resolved to `res`): with
    /// the type it is closest to (`suggest_similar`), told why where
    /// that is the name but for case and `_`; else what the name is where
    /// the module sees it as something else (`what_the_name_is`). A
    /// one-letter name not applied gets no guess: `a`, `e`, `t` are the
    /// usual type variables.
    pub(super) fn unknown_type_message(
        &self,
        (module, name): (Option<Qualifier>, &str),
        applied: bool,
        res: Option<crate::defs::Res>,
    ) -> String {
        let same = |t: &str| crate::text::folded(t) == crate::text::folded(name);
        let meant = (module.is_none() && (applied || name.chars().count() > 1))
            .then(|| {
                let offered = self.types_offered();
                let meant = super::suggest::suggest_similar(name, offered.keys())?;
                Some((same(&meant), offered.get(&meant)?.clone()))
            })
            .flatten();
        let written = Qualifier::written(module, intern(name));
        match meant {
            Some((true, type_name)) => format!(
                "unknown type '{written}' — did you mean {type_name}? (type names are \
                 case-sensitive and start with a capital letter; a lowercase name in a \
                 type is a type variable)"
            ),
            _ if let Some(is) = self.what_the_name_is(res, (module, intern(name)), false) => {
                format!("unknown type '{written}': {is}")
            }
            Some((false, type_name)) => {
                format!("unknown type '{written}' — did you mean {type_name}?")
            }
            None => format!("unknown type '{written}'"),
        }
    }

    /// What the name `name`, resolved to `res`, is where a type is
    /// wanted (`want_trait` false) or a trait (true) and it is the other
    /// thing, or a variant the module names bare: "`Show` is a trait",
    /// "`Own` is a type", "`Mine` is a variant of `Own`" (the enum as the
    /// module writes it). None where it is none of them.
    pub(super) fn what_the_name_is(
        &self,
        res: Option<crate::defs::Res>,
        (module, name): (Option<Qualifier>, Symbol),
        want_trait: bool,
    ) -> Option<String> {
        use crate::defs::DefKind;
        // (The name as the file wrote it: `zz.V`, not `V`.)
        let written = Qualifier::written(module, name);
        if let Some(crate::defs::Res::Def(id)) = res
            && let Some(def) = self.def(id)
        {
            return match def.kind {
                DefKind::Trait(_) if !want_trait => Some(format!("`{written}` is a trait")),
                DefKind::Type(_) | DefKind::TypeAlias if want_trait => {
                    Some(format!("`{written}` is a type"))
                }
                _ => None,
            };
        }
        // (A variant through a module, `zz.Foo`, is said by the resolver,
        // where the module has no trait or type of the name: `type_or_trait`
        // in names.rs.)
        if module.is_some() {
            return None;
        }
        let id = *self.bare_variants.get(&name)?;
        let ty = TypeRef {
            id,
            name: self.def(id.0)?.name,
        };
        let enum_name = self.show_type(&Type::Generic(ty, Vec::new()));
        Some(format!("`{name}` is a variant of `{enum_name}`"))
    }

    /// The types a "did you mean" may offer, by name, each as this
    /// module can write it: bare for the module's own and the prelude's,
    /// as an import here puts it in reach (`regex.Regex` under `import
    /// regex`), else with the import to add (`regex.Regex` (a type of
    /// module `regex`, after `import regex`)); of several types of one
    /// name the first of those, in that order. Not a type no import
    /// written here reaches, a type another module keeps private, nor
    /// `Fn` and `Tuple`, which name a type only in an impl's header. One
    /// pass over the session's types: a guess made for each unknown type.
    fn types_offered(&self) -> HashMap<String, String> {
        let builtin = (crate::types::builtins::BUILTIN_TYPES.iter()).filter_map(|t| {
            let id = crate::defs::builtin_type_id(t.name)?;
            Some(TypeRef {
                id,
                name: intern(t.name),
            })
        });
        let declared = (self.tables.records.keys())
            .chain(self.tables.enums.keys())
            .chain(self.tables.type_aliases.iter())
            .copied();
        let private =
            |r: TypeRef| (self.def(r.id.0)).is_some_and(|def| def.vis == crate::defs::Vis::Private);
        let mut offered: HashMap<String, (u8, String)> = HashMap::new();
        for r in builtin.chain(declared) {
            if super::typeexpr::impl_only_type_message(r).is_some() {
                continue;
            }
            let name = resolve(r.name);
            let shown = match self.module_of_type(r) {
                None => Some((0, format!("`{name}`"))),
                Some(module) if module == self.module => Some((0, format!("`{name}`"))),
                Some(_) if private(r) => None,
                Some(module) => match self.spelling_in_reach(module, &name) {
                    Some(written) => Some((1, format!("`{written}`"))),
                    None => self.import_path(module).map(|path| {
                        (
                            2,
                            format!(
                                "`{path}.{name}` (a type of module `{path}`, after `import {path}`)"
                            ),
                        )
                    }),
                },
            };
            if let Some(shown) = shown
                && offered.get(&name).is_none_or(|known| shown < *known)
            {
                offered.insert(name, shown);
            }
        }
        (offered.into_iter())
            .map(|(name, (_, shown))| (name, shown))
            .collect()
    }
}

/// Call `f` with each unification variable of `ty` (those of type
/// constructor variables have names).
fn collect_app_heads(ty: &Type, f: &mut impl FnMut(TyVar)) {
    match ty {
        Type::Var(v) => f(*v),
        Type::App(head, arg) => {
            collect_app_heads(head, f);
            collect_app_heads(arg, f);
        }
        Type::Fun(params, ret) => {
            params.iter().for_each(|t| collect_app_heads(t, f));
            collect_app_heads(ret, f);
        }
        Type::Container(c) => c.parts().for_each(|t| collect_app_heads(t, f)),
        Type::Generic(_, ts) | Type::Con(_, ts) => ts.iter().for_each(|t| collect_app_heads(t, f)),
        _ => {}
    }
}

/// The name `name` of the builtin module `module` as a file writes it: bare
/// where the file imports it by item, with the file's name for the module
/// where it binds one (`binding`: `j` for `import json as j`), else with
/// the module's own name. The rule of [`TypeChecker::written_member`] for a
/// builtin module, which the session's helps use too.
pub(crate) fn written_builtin_member(
    module: &str,
    name: &str,
    by_item: bool,
    binding: Option<Symbol>,
) -> String {
    match (by_item, binding) {
        (true, _) => name.to_string(),
        (false, Some(binding)) => format!("{binding}.{name}"),
        (false, None) => format!("{module}.{name}"),
    }
}

/// What the naming of the other modules (`module_written_in`) reads of a
/// module: the module checked, the session's tables, and the file's names
/// for modules and its bindings. The checker while it checks the module,
/// and [`ModuleNames`] for the editor afterwards: one rule for both.
pub(crate) trait NamingContext {
    /// The module whose code names the others.
    fn naming_module(&self) -> crate::defs::ModuleId;
    /// The session's tables (the modules' names, packages).
    fn naming_tables(&self) -> &Tables;
    /// The name the file binds `module` to (`import da as errs`).
    fn spelled_module(&self, module: crate::defs::ModuleId) -> Option<Symbol>;
    /// The path an import of `module` here writes already.
    fn written_import_path(&self, module: crate::defs::ModuleId) -> Option<Symbol>;
    /// The key of a dependency whose library `module` is.
    fn dependency_key(&self, module: crate::defs::ModuleId) -> Option<Symbol>;
    /// Whether the file binds `name` at its top level: to a module it
    /// imports, to an item it imports, or to a definition of its own.
    fn binds(&self, name: Symbol) -> bool;
}

impl NamingContext for TypeChecker {
    fn naming_module(&self) -> crate::defs::ModuleId {
        self.module
    }
    fn naming_tables(&self) -> &Tables {
        &self.tables
    }
    fn spelled_module(&self, module: crate::defs::ModuleId) -> Option<Symbol> {
        self.module_spelled.get(&module).copied()
    }
    fn written_import_path(&self, module: crate::defs::ModuleId) -> Option<Symbol> {
        self.import_paths.get(&module).copied()
    }
    fn dependency_key(&self, module: crate::defs::ModuleId) -> Option<Symbol> {
        self.dependency_keys.get(&module).copied()
    }
    fn binds(&self, name: Symbol) -> bool {
        (self.module_spelled.values().chain(self.spelled.values())).any(|b| *b == name)
            || (self.defs.as_ref()).is_some_and(|defs| !defs.named(self.module, name).is_empty())
    }
}

/// What a module's analysis keeps for the editor to name the other
/// modules as the module's messages do ([`TypeChecker::module_names`]).
#[derive(Clone, Debug)]
pub(crate) struct ModuleNames {
    module: crate::defs::ModuleId,
    module_spelled: HashMap<crate::defs::ModuleId, Symbol>,
    /// The names the file's imports bind (modules and items).
    bound: std::collections::HashSet<Symbol>,
    import_paths: HashMap<crate::defs::ModuleId, Symbol>,
    dependency_keys: HashMap<crate::defs::ModuleId, Symbol>,
    cells: std::sync::Arc<std::collections::HashSet<crate::defs::ModuleId>>,
}

impl ModuleNames {
    /// How the module writes `module` where it names one of its types
    /// (`TypeChecker::module_written`, from the session's `tables` and
    /// `defs` as they are): None for the module itself, the prelude and a
    /// REPL cell (whose types the editor writes by their names, as it did
    /// when the names were made for the modules a module reaches).
    #[cfg_attr(not(any(feature = "lsp", feature = "repl")), allow(dead_code))]
    pub(crate) fn written(
        &self,
        module: crate::defs::ModuleId,
        tables: &Tables,
        defs: &crate::defs::DefTable,
    ) -> Option<ModuleWritten> {
        if self.cells.contains(&module) {
            return None;
        }
        module_written_in(
            &StoredNames {
                names: self,
                tables,
                defs,
            },
            module,
        )
    }
}

/// [`ModuleNames`] with the session's tables, as a [`NamingContext`].
struct StoredNames<'a> {
    names: &'a ModuleNames,
    tables: &'a Tables,
    defs: &'a crate::defs::DefTable,
}

impl NamingContext for StoredNames<'_> {
    fn naming_module(&self) -> crate::defs::ModuleId {
        self.names.module
    }
    fn naming_tables(&self) -> &Tables {
        self.tables
    }
    fn spelled_module(&self, module: crate::defs::ModuleId) -> Option<Symbol> {
        self.names.module_spelled.get(&module).copied()
    }
    fn written_import_path(&self, module: crate::defs::ModuleId) -> Option<Symbol> {
        self.names.import_paths.get(&module).copied()
    }
    fn dependency_key(&self, module: crate::defs::ModuleId) -> Option<Symbol> {
        self.names.dependency_keys.get(&module).copied()
    }
    fn binds(&self, name: Symbol) -> bool {
        self.names.bound.contains(&name) || !self.defs.named(self.names.module, name).is_empty()
    }
}

/// The name `cx`'s module knows the module `module` by
/// (`TypeChecker::module_name_here`).
fn module_name_in(cx: &impl NamingContext, module: crate::defs::ModuleId) -> Option<Symbol> {
    if let Some(binding) = cx.spelled_module(module) {
        return Some(binding);
    }
    let tables = cx.naming_tables();
    let package = |m| tables.module_packages.get(&m);
    if package(module) != package(cx.naming_module()) {
        return import_path_in(cx, module);
    }
    tables.module_names.get(&module).copied()
}

/// The name the file gives the builtin module `module` (`json`) where it
/// imports it (`j` for `import json as j`), else its own.
fn builtin_module_name_in(cx: &impl NamingContext, module: &str) -> Symbol {
    (crate::defs::ModuleId::builtin(module))
        .and_then(|id| cx.spelled_module(id))
        .unwrap_or_else(|| intern(module))
}

/// How `cx`'s module writes the module `module` (`TypeChecker::module_written`):
/// by the name `module_name_in` gives, or described where no import
/// written here can reach it; a builtin module by `builtin_module_name_in`.
/// None for the module itself and the prelude.
fn module_written_in(
    cx: &impl NamingContext,
    module: crate::defs::ModuleId,
) -> Option<ModuleWritten> {
    if module.is_builtin() {
        let name = module.builtin_name()?;
        return Some(ModuleWritten::Named(builtin_module_name_in(cx, name)));
    }
    if module == cx.naming_module() {
        return None;
    }
    let tables = cx.naming_tables();
    let package = |m| tables.module_packages.get(&m);
    let described = |package: Option<Symbol>| {
        Some(ModuleWritten::Described {
            package,
            // (A package's library is named by its package: `InErr of
            // package inner`; the file's own package's `lib` by its
            // module, `T of module lib`.)
            module: (tables.module_names.get(&module).copied())
                .filter(|name| package.is_none() || resolve(*name) != "lib"),
        })
    };
    if package(module) != package(cx.naming_module()) && import_path_in(cx, module).is_none() {
        return described(Some(*tables.package_names.get(package(module)?)?));
    }
    let name = module_name_in(cx, module)?;
    // A module the file does not import, whose name the file gives
    // another module (`import da as other` beside a module `other`):
    // its types are described, so that two types are never written
    // alike (`other.T` is da's here).
    let renamed_away = cx.spelled_module(module).is_none() && cx.binds(name);
    match renamed_away {
        true => described(None),
        false => Some(ModuleWritten::Named(name)),
    }
}

/// `TypeChecker::import_path`.
fn import_path_in(cx: &impl NamingContext, module: crate::defs::ModuleId) -> Option<Symbol> {
    if let Some(path) = cx.written_import_path(module) {
        return Some(path);
    }
    path_to_import_in(cx, module).filter(|path| !cx.binds(*path))
}

/// The path of `import_path_in` before the file's own names are looked at.
fn path_to_import_in(cx: &impl NamingContext, module: crate::defs::ModuleId) -> Option<Symbol> {
    // (A dependency's library that another module of the package
    // imports: by its key.)
    if let Some(key) = cx.dependency_key(module) {
        return Some(key);
    }
    if let Some(name) = module.builtin_name() {
        return Some(intern(name));
    }
    let tables = cx.naming_tables();
    let package = |m| tables.module_packages.get(&m);
    (package(module).is_some() && package(module) == package(cx.naming_module()))
        .then(|| tables.module_names.get(&module).copied())
        .flatten()
        .filter(|name| !resolve(*name).starts_with('<'))
}

/// How a module writes another module of the program where it names one
/// of its types: the one rule of the checker's messages and of the
/// editor's hover, signature help, completion details and inlay hints
/// (`TypeChecker::module_written`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModuleWritten {
    /// By a name a program writes: its own (`shapes`), a dependency's
    /// key for the dependency's library (`da`, imported here or not).
    Named(Symbol),
    /// Out of every import's reach (a dependency's dependency, a
    /// dependency's module other than its library), or a module of the
    /// package whose name the file gives another module: described.
    Described {
        /// The module's package; None for the file's own.
        package: Option<Symbol>,
        /// The module's name; None for a package's library.
        module: Option<Symbol>,
    },
}

impl ModuleWritten {
    /// The type `name` of such a module: `da.AppError`; `InErr of
    /// package inner`, `UErr of module util of package da`, `T of module
    /// other` (the arguments of a generic one stand before the
    /// description, at [`crate::types::AFTER_ARGUMENTS`]).
    pub(crate) fn type_name(&self, name: Symbol) -> String {
        let after = crate::types::AFTER_ARGUMENTS;
        match self {
            ModuleWritten::Named(module) => format!("{module}.{name}"),
            ModuleWritten::Described { package, module } => {
                let module = module.map(|m| format!(" of module {m}"));
                let package = package.map(|p| format!(" of package {p}"));
                format!(
                    "{name}{after}{}{}",
                    module.unwrap_or_default(),
                    package.unwrap_or_default()
                )
            }
        }
    }
}
