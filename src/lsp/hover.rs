//! `textDocument/hover` handler.

use lsp_types::{Hover, HoverContents};

use super::Server;
use crate::intern::resolve;

use super::ast_walk::{find_type_at_offset, has_unresolved_vars, rejected_type_value_at};
use super::conversions::char_offset_at;
use super::local_bindings::find_local_binding_at_offset;
use super::modules::{module_qualifier_at, qualified_access_at};
use super::workspace::{Named, def_key, def_of_key};

impl Server {
    // ── Hover ──────────────────────────────────────────────────────

    /// The type variables of the signature of the function around byte
    /// `cursor`, in the order its hover names them `a`, `b`, ...: a
    /// local's variables are named with the same letters.
    fn letters_around(
        &self,
        doc: &super::state::Document,
        program: &crate::ast::Program,
        cursor: usize,
    ) -> Vec<crate::types::TyVar> {
        let around = |f: &&crate::ast::FnDecl| {
            (f.span.start as usize..=f.body.span.end as usize).contains(&cursor)
        };
        let top_level = self.checked_module(doc).map(|m| &m.top_level);
        (program.decls.iter())
            .find_map(|decl| match decl {
                crate::ast::Decl::Fn(f) => Some(f).filter(around),
                _ => None,
            })
            .and_then(|f| top_level?.get(&f.name))
            .map(crate::types::free_vars_in)
            .unwrap_or_default()
    }

    pub(super) fn hover(&mut self, params: lsp_types::HoverParams) -> Option<Hover> {
        // (A type's impls are written in its module and in the modules
        // of its traits: before the hover of a type, the workspace files
        // that write an impl are checked, as for implementation.)
        let at = &params.text_document_position_params;
        let doc = self.documents.get(&at.text_document.uri)?;
        if let Some(cursor) = char_offset_at(&doc.source, &at.position)
            && self.type_named_at(&at.text_document.uri, cursor).is_some()
        {
            self.check_unopened(super::workspace::writes_an_impl);
        }
        self.hover_text(params)
    }

    fn hover_text(&self, params: lsp_types::HoverParams) -> Option<Hover> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        let doc = self.documents.get(uri)?;
        let program = doc.program.as_ref()?;
        // A file that is not checked (its note says so) has no types:
        // nothing to describe.
        if self.unchecked(doc) {
            return None;
        }

        // A position directly behind a name is on the name; one after
        // the end of its line, or past the last line, is on no
        // character, so there is nothing to describe.
        let cursor = char_offset_at(&doc.source, &pos)?;

        // A comment, the space between tokens and the text of a string
        // are no code: nothing to describe (an interpolation's code, `{x}`
        // in a string, is).
        if !on_code(doc.tokens(), cursor) {
            return None;
        }

        // A field's name in a field access (`response` of
        // `data.response`): the field, at the type the checker gave the
        // access.
        if let Some((access, receiver, field, span)) =
            super::ast_walk::find_field_access_at(program, cursor)
            && cursor < span.end as usize
            && let Some(ty) = access
                .ty
                .as_ref()
                .filter(|ty| !matches!(ty, crate::types::Type::Var(_) | crate::types::Type::Error))
        {
            return Some(markdown(super::conversions::code_block(&format!(
                "{}{}: {}",
                record_of(receiver),
                resolve(field),
                self.written_here(doc, ty)
            ))));
        }

        // A field's name in a record literal, an update or a record
        // pattern (`val` of `Rec { val: 1 }`): the field, at the type of
        // the record there, as in a field access.
        if let Some((field, span)) = self.field_label_at(uri, cursor)
            && let Some((record, ty)) = self.field_label_type(doc, program, field, span)
        {
            return Some(markdown(super::conversions::code_block(&format!(
                "{}{}: {}",
                record.as_ref().map_or(String::new(), record_of),
                resolve(field),
                self.written_here(doc, &ty)
            ))));
        }

        // A variant's name where its type declares it: as an expression
        // that names it has it, `Fn(ConfigError) -> AppError`.
        if let Some(value) = self.declared_variant_hover(doc, program, cursor) {
            return Some(markdown(value));
        }

        // The name of a `type a` parameter where its function declares
        // it: a type a call gives as an argument.
        if let Some(name) = type_parameter_at(program, cursor) {
            return Some(markdown(
                super::conversions::code_block(&format!("type {}", resolve(name)))
                    + "\n\nA type parameter: a call gives a type as this argument.",
            ));
        }

        // A keyword (`let`, `match`) is no name and has no type; one that
        // names a field (`r.type`, `type: 1`) is the field's name.
        if on_keyword(doc.tokens(), cursor) {
            return None;
        }

        // If the cursor is sitting on the BINDING (LHS) identifier of a local
        // let / param / match binding, prefer that binding's type over the
        // enclosing expression's type. Otherwise `hover` on `x` in `let x = 42`
        // returns the enclosing block's Unit type. See B9 in codebase audit.
        if let Some(binding) = find_local_binding_at_offset(&doc.locals, cursor) {
            // (One the check gave no type, an error left it open, has
            // nothing to describe: not the type of the expression
            // around it.)
            let ty = binding.ty.as_ref()?;
            // A local has no documentation of its own. (A local bound to
            // a generic value, `let f = id`, is general in what nothing
            // decides: written with letters, `Fn(a) -> a`, as a generic
            // function's hover is.)
            let ty = super::ast_walk::written_with_letters_after(
                &self.written_here(doc, ty),
                &self.letters_around(doc, program, cursor),
            );
            let mut value = super::conversions::code_block(&ty.to_string());
            push_verdict(&mut value, program, cursor);
            return Some(Hover {
                contents: HoverContents::Markup(super::conversions::markdown(value)),
                range: None,
            });
        }

        // The name of an imported module before a dot (`geo` in
        // `geo.mk`, `json` in `json.Encode`): the module, not the
        // member's type.
        if let Some(module) = module_qualifier_at(doc, cursor) {
            if let Some(view) = self.imported_module(doc, module) {
                return Some(markdown(self.module_hover(doc, &view)));
            }
            if let Some(value) = self.imported_builtin_module_hover(doc, module) {
                return Some(markdown(value));
            }
        }

        // The module an import names (`list` in `import list`).
        if let Some(value) = self.imported_module_hover(doc, cursor) {
            return Some(markdown(value));
        }

        // A type named (`P` in `p: P`): one the program declares (or an
        // alias) with its declaration as it is written and its doc
        // comment; one of silt's own with its docs, if it has any (not
        // the type of the expression around the annotation).
        let named_type = self.type_named_at(uri, cursor);
        if let Some(ty) = named_type
            && let Some(module) = doc.module.as_ref()
            && let Some(project) = self.projects.get(&module.project)
            && let Some(text) = (project.session)
                .declared_text(ty.0, project.session.defs().get(ty.0).module != module.id)
        {
            let mut value = super::conversions::code_block(&text);
            if let Some(impls) = self.impls_line(doc, ty) {
                value.push_str(&format!("\n\n{impls}"));
            }
            if let Named::Definition(info) = self.named_at(uri, cursor)
                && let Some(doc) = info.doc
            {
                value.push_str(&format!("\n\n---\n\n{doc}"));
            }
            return Some(markdown(value));
        }
        if let Some(ty) = named_type {
            // (A type of the prelude named as a value the checker
            // rejects, `Option` in `(Option, 1)`, has none.)
            let prelude = crate::typechecker::names::builtin_def(ty.0)
                .is_some_and(|def| def.module == crate::defs::ModuleId::PRELUDE);
            if prelude && rejected_type_value_at(program, cursor) {
                return None;
            }
            return self.builtin_type_hover_text(doc, ty).map(markdown);
        }

        // A method named through its trait (`size` in `Sized.size(b)`):
        // the method as its trait declares it, and its doc comment.
        if let Some((tr, method)) = super::ast_walk::find_trait_method_at(program, cursor)
            && let Some(m) =
                (self.trait_call_methods(doc, tr).into_iter()).find(|m| m.name == method)
        {
            let mut value = super::conversions::code_block(&m.label);
            if let Some(text) = m.doc.filter(|text| !text.is_empty()) {
                value.push_str(&format!("\n\n---\n\n{text}"));
            }
            return Some(markdown(value));
        }

        // A trait named (`Display` in `where a: Display`, in an impl's
        // header, in its own declaration): its signature and its doc.
        if let Some(tr) = self.trait_named_at(uri, cursor)
            && let Some(value) = self.trait_hover_text(doc, tr)
        {
            return Some(markdown(value));
        }

        // A name in a pattern is no expression: a constructor (`Syntax` in
        // `Err(json.Syntax(m, at, line, column)) ->`) has the type an expression that
        // names it has, a field's name its field's type, `_` the type of
        // what it matches; not the one of the expression around the
        // pattern. Nor is an item of an import (`map` in `import list.{
        // map }`): it has its definition's type, general.
        let ty = match doc.pattern_name_at(cursor) {
            Some(name) => name.ty.clone(),
            None => find_type_at_offset(program, cursor)
                .or_else(|| self.import_item_type_at(uri, cursor)),
        };

        // If the cursor is on a binding-site (e.g. `fn foo` declaration name)
        // and we have a definition for that symbol, prefer the definition's
        // type so hover on `fn foo` shows `foo`'s signature. Otherwise use
        // the expression-walk result, falling back to the definition type
        // when the expression type still has unresolved variables.
        // What the name means decides whose type and documentation it
        // has: a definition's (of this file or of the module that
        // declares it), none for a local, the builtin docs for one of
        // silt's own names. A local that is spelled like a function is
        // not that function.
        let named = self.named_at(uri, cursor);
        let def_entry = match &named {
            Named::Definition(info) => Some(info),
            Named::Local | Named::Other => None,
        };

        let ty = {
            let def_ty = def_entry
                .and_then(|def| def.ty.clone())
                .filter(|t| !has_unresolved_vars(t));
            match ty {
                Some(ref t) if !has_unresolved_vars(t) => ty,
                _ => def_ty.or(ty), // last resort: show raw type even with vars
            }
        };

        // The doc comment of what the cursor names, rendered below the
        // signature with the LSP `\n---\n` separator: the definition's,
        // from the module that declares it (this file, or the one `m.f`
        // or an item of `import m.{ f }` comes from); the builtin docs,
        // for one of silt's own names (`println`, `list.map`).
        let qualified = qualified_access_at(program, cursor);
        let doc_text = def_entry.and_then(|def| def.doc.clone()).or_else(|| {
            if !matches!(named, Named::Other) {
                return None;
            }
            // One of silt's own definitions is documented as it is
            // reached: `println`, `list.map`, `io.NotFound`. A variant
            // that an import binds bare is its module's all the same.
            if let Some(d) = self
                .builtin_at(uri, cursor)
                .and_then(|key| self.builtin_docs.get(&key))
            {
                return Some(d.clone());
            }
            let (module, member) = qualified?;
            let (module, member) = (resolve(module), resolve(member));
            if let Some(d) = self.builtin_docs.get(&format!("{module}.{member}")) {
                return Some(d.clone());
            }
            // A builtin module's type (`time.Weekday`) is documented
            // under its bare name.
            if crate::module::builtin_type_module(&member) == Some(module.as_str()) {
                return self.builtin_docs.get(&member).cloned();
            }
            None
        });

        // A generic function, not at a type a use gives it: its
        // signature, the bounds with it (HK8).
        // (Its declaration's name too.)
        let declared = program.decls.iter().find_map(|decl| match decl {
            crate::ast::Decl::Fn(f)
                if (f.name_span.start as usize..f.name_span.end as usize).contains(&cursor) =>
            {
                doc.definitions.get(&f.name)
            }
            _ => None,
        });
        let signature = (def_entry.or(declared))
            .and_then(|def| (def.signature.as_ref()).map(|s| self.written_signature(doc, s)))
            .filter(|_| ty.as_ref().is_none_or(has_unresolved_vars));
        // A function, named or where it is declared: as signature help
        // writes it, `fn m.f(a: Int) -> Int` with its bounds.
        let fn_label = (def_entry.or(declared))
            .filter(|def| is_function(def))
            .and_then(|def| {
                let name = match qualified {
                    Some((module, member)) => format!("{}.{}", resolve(module), resolve(member)),
                    None => name_at(doc.tokens(), cursor)?,
                };
                let def = self.written_def(doc, def);
                Some(super::signature_help::build_signature_from_def(&name, &def).0)
            });
        // If neither a type nor a doc is available, no hover.
        if ty.is_none() && doc_text.is_none() && signature.is_none() && fn_label.is_none() {
            let mut value = String::new();
            push_verdict(&mut value, program, cursor);
            return (!value.is_empty()).then(|| markdown(value));
        }

        // Suppress the top-of-hover signature block when
        // it would carry unresolved TyVars AND the markdown signature
        // below the `---` separator is authoritative (i.e. `doc_text`
        // is present). The audit example: hovering `string.length` in
        // a file that forgot `import string` produced
        // `Fn(String) -> _` because the FieldAccess arm stashed a
        // fresh `Type::Var` on the AST, and the Call arm later unified
        // the parameter side but not the return slot. The markdown
        // signature already shows the correct `Fn(String) -> Int`, so
        // dropping the broken top block is strictly an improvement.
        let mut value = String::new();
        if let Some(label) = fn_label {
            value.push_str(&super::conversions::code_block(&label));
        } else if let Some(signature) = signature {
            value.push_str(&super::conversions::code_block(&signature));
        } else if let Some(t) = ty {
            // A name the checker could not type at all, and that has no
            // docs, has nothing to describe (not `_`). One whose type is
            // a type variable shows it as its binding does, by a letter.
            if doc_text.is_none() && matches!(t, crate::types::Type::Error) {
                return None;
            }
            // (So does a local's use, as its binding does: `Option(a)`.)
            let lettered = matches!(t, crate::types::Type::Var(_)) || matches!(named, Named::Local);
            let t = match t {
                t if lettered && doc_text.is_none() => {
                    let around = self.letters_around(doc, program, cursor);
                    super::ast_walk::written_with_letters_after(&t, &around)
                }
                t => t,
            };
            // (So does a name the checker has no type for, a function
            // of a feature that is not built: its docs say what it is.)
            let untyped = has_unresolved_vars(&t) || matches!(t, crate::types::Type::Error);
            let render_top_signature = !(untyped && doc_text.is_some());
            if render_top_signature {
                let t = self.written_here(doc, &t);
                value.push_str(&super::conversions::code_block(&t.to_string()));
            }
        }
        push_verdict(&mut value, program, cursor);
        if let Some(d) = doc_text {
            if !value.is_empty() {
                value.push_str("\n\n---\n\n");
            }
            value.push_str(&d);
        }

        Some(Hover {
            contents: HoverContents::Markup(super::conversions::markdown(value)),
            range: None,
        })
    }
}

impl Server {
    /// The type of the field `field` whose name is written at `span` in
    /// a record literal, an update or a record pattern of `doc`: the
    /// field's at the type of the record built, updated or matched
    /// there.
    fn field_label_type(
        &self,
        doc: &super::state::Document,
        program: &crate::ast::Program,
        field: crate::intern::Symbol,
        span: crate::source::Span,
    ) -> Option<(Option<crate::types::Type>, crate::types::Type)> {
        use crate::ast::ExprKind;
        use crate::types::Type;
        let known = |ty: &Type| !matches!(ty, Type::Var(_) | Type::Error);
        // (A pattern's field name has its field's type, as the walk of
        // the bindings found it; the record is the type of the value the
        // pattern around it matches.)
        if let Some(name) = doc.pattern_name_at(span.start as usize) {
            let record = (doc.pattern_names.iter())
                .filter(|outer| outer.span.start < span.start)
                .filter_map(|outer| outer.matched.clone())
                .rfind(|ty| matches!(ty, Type::Generic(..)));
            return name.ty.clone().filter(known).map(|ty| (record, ty));
        }
        let at = span.start as usize;
        let record = (super::ast_walk::exprs_at(program, at).into_iter().rev()).find(|expr| {
            matches!(&expr.kind,
                ExprKind::RecordCreate { fields, .. } | ExprKind::RecordUpdate { fields, .. }
                    if fields.iter().any(|(name, _)| *name == field))
        })?;
        let Some(Type::Generic(ty, args)) = &record.ty else {
            return None;
        };
        let fields = self.checked_tables(doc)?.record_fields_at(*ty, args)?;
        let (_, found) = fields.into_iter().find(|(name, _)| *name == field)?;
        Some(found)
            .filter(known)
            .map(|found| (record.ty.clone(), found))
    }

    /// The hover of the variant whose name a type of `program` declares
    /// at byte `cursor`: its type, as an expression that names it has.
    fn declared_variant_hover(
        &self,
        doc: &super::state::Document,
        program: &crate::ast::Program,
        cursor: usize,
    ) -> Option<String> {
        use crate::ast::{Decl, TypeBody};
        let span = program.decls.iter().find_map(|decl| match decl {
            Decl::Type(td) => match &td.body {
                TypeBody::Enum(variants) => (variants.iter())
                    .map(|v| v.name_span)
                    .find(|s| (s.start as usize..=s.end as usize).contains(&cursor)),
                _ => None,
            },
            _ => None,
        })?;
        let module = doc.module.as_ref()?;
        let session = &self.projects.get(&module.project)?.session;
        let defs = session.defs();
        let id =
            (defs.of_module(module.id).iter().copied()).find(|id| defs.get(*id).span == span)?;
        let ty = session.tables().scheme_of(id)?.lettered();
        Some(super::conversions::code_block(
            &self.written_here(doc, &ty).to_string(),
        ))
    }
}

/// Whether byte `cursor` is on a token of `tokens` that is code: not in a
/// comment or the space between tokens (on no token), not in the text of
/// a string (a string literal, or a part of one around its
/// interpolations).
fn on_code(tokens: &[crate::lexer::Tok], cursor: usize) -> bool {
    use crate::lexer::Token;
    let at = tokens
        .iter()
        .find(|tok| (tok.span.start as usize..tok.span.end as usize).contains(&cursor));
    match at.map(|tok| &tok.kind) {
        None => false,
        Some(
            Token::StringLit(_)
            | Token::StringStart(_)
            | Token::StringMiddle(_)
            | Token::StringEnd(_),
        ) => false,
        Some(_) => true,
    }
}

/// Whether byte `cursor` is on a keyword of `tokens` that is no field's
/// name: not after a dot, not before a colon.
fn on_keyword(tokens: &[crate::lexer::Tok], cursor: usize) -> bool {
    use crate::lexer::Token;
    let Some(at) = tokens
        .iter()
        .position(|tok| (tok.span.start as usize..tok.span.end as usize).contains(&cursor))
    else {
        return false;
    };
    let kind = |i: usize| tokens.get(i).map(|tok| &tok.kind);
    tokens[at].kind.keyword().is_some()
        && !(at > 0 && kind(at - 1) == Some(&Token::Dot))
        && kind(at + 1) != Some(&Token::Colon)
}

/// What the recursion check says of the function whose name (where it
/// is declared) is at byte `cursor`, on a line of its own below `value`:
/// `go: constant stack`, `walk: depth follows the data (descends on
/// tree)`, `parse: deep (not checked)`, `show: not checked: trait call`.
fn push_verdict(value: &mut String, program: &crate::ast::Program, cursor: usize) {
    let verdicts = crate::typechecker::shape::verdicts(program);
    let Some((_, name, verdict)) = verdicts
        .iter()
        .find(|(span, _, _)| (span.start as usize..span.end as usize).contains(&cursor))
    else {
        return;
    };
    if !value.is_empty() {
        value.push_str("\n\n");
    }
    value.push_str(&format!("{name}: {}", verdict.text()));
}

/// `Name.` of the record type `ty`, which a field belongs to; nothing
/// for a type that is no named record (not known yet).
fn record_of(ty: &crate::types::Type) -> String {
    match ty {
        crate::types::Type::Generic(record, _) => format!("{}.", resolve(record.name)),
        _ => String::new(),
    }
}

/// Whether `def` is a function: its type is a function's with one
/// parameter name for each of its parameters (a `let` has none).
fn is_function(def: &super::state::DefInfo) -> bool {
    let ty = def.signature.as_ref().map(|s| &s.ty).or(def.ty.as_ref());
    def.fields.is_none()
        && matches!(ty, Some(crate::types::Type::Fun(params, _)) if params.len() == def.params.len())
}

/// The name whose token holds byte `cursor`.
fn name_at(tokens: &[crate::lexer::Tok], cursor: usize) -> Option<String> {
    tokens.iter().find_map(|tok| match tok.kind {
        crate::lexer::Token::Ident(name)
            if (tok.span.start as usize..=tok.span.end as usize).contains(&cursor) =>
        {
            Some(resolve(name))
        }
        _ => None,
    })
}

/// The name of the `type a` parameter of a function of `program` that
/// holds byte `cursor`.
pub(super) fn type_parameter_at(
    program: &crate::ast::Program,
    cursor: usize,
) -> Option<crate::intern::Symbol> {
    use crate::ast::{Decl, FnDecl, ParamKind, PatternKind};
    let in_fn = |f: &FnDecl| {
        f.params
            .iter()
            .find_map(|p| match (&p.kind, &p.pattern.kind) {
                (ParamKind::Type, PatternKind::Ident(name))
                    if (p.pattern.span.start as usize..=p.pattern.span.end as usize)
                        .contains(&cursor) =>
                {
                    Some(*name)
                }
                _ => None,
            })
    };
    program.decls.iter().find_map(|decl| match decl {
        Decl::Fn(f) => in_fn(f),
        Decl::Trait(t) => t.methods.iter().find_map(in_fn),
        Decl::TraitImpl(ti) => ti.methods.iter().find_map(in_fn),
        _ => None,
    })
}

/// A hover of the markdown `value`.
fn markdown(value: String) -> Hover {
    Hover {
        contents: HoverContents::Markup(super::conversions::markdown(value)),
        range: None,
    }
}

impl Server {
    /// The line of the impls the workspace writes for the type `ty` of
    /// the session of the open document `doc`, in every session that
    /// has the type (see [`crate::session::Session::impls_for`]); their
    /// files named from the document's project.
    pub(super) fn impls_line(
        &self,
        doc: &super::state::Document,
        ty: crate::defs::TypeId,
    ) -> Option<String> {
        let module = doc.module.as_ref()?;
        let key = def_key(&self.projects.get(&module.project)?.session, ty.0);
        let mut impls = Vec::new();
        for project in self.projects.values() {
            let session = &project.session;
            let Some(id) = def_of_key(session, &key) else {
                continue;
            };
            let files = ProjectFiles {
                sources: session.sources(),
                dir: &module.project,
            };
            impls.extend(session.impls_for(id, &files));
        }
        impls.sort();
        impls.dedup();
        crate::session::impls_line(&impls)
    }
}

/// The files of a project as a hover names them: by their path from the
/// project's directory (`src/model.silt`), a file outside it by its
/// whole path.
struct ProjectFiles<'a> {
    sources: &'a crate::source::SourceMap,
    dir: &'a std::path::Path,
}

impl crate::diagnostic::SourceView for ProjectFiles<'_> {
    fn locate(&self, span: crate::source::Span) -> Option<crate::diagnostic::Located> {
        use crate::source::SourceName;
        let name = &self.sources.get(span.file)?.path;
        let file = match name {
            // (From the project's directory with `/` on every system, as
            // the file is named in the code.)
            SourceName::Path(p) | SourceName::Overlay(p) | SourceName::Manifest(p) => {
                match p.strip_prefix(self.dir) {
                    Ok(relative) => {
                        let parts: Vec<String> = (relative.components())
                            .map(|part| part.as_os_str().to_string_lossy().into_owned())
                            .collect();
                        crate::source::shown_path(parts.join("/"))
                    }
                    Err(_) => crate::source::shown_path(p),
                }
            }
            other => crate::diagnostic::source_name_for_display(other)?,
        };
        Some(crate::diagnostic::Located {
            file,
            position: self.sources.position(span),
            shown: None,
        })
    }
}
