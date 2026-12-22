//! `textDocument/completion` handler and its dot-completion helpers.

use std::collections::HashSet;
use std::sync::Arc;

use lsp_types::{
    CompletionItem, CompletionItemKind, CompletionResponse, Documentation, Position, Uri,
};

use crate::ast::{Decl, Expr, ExprKind, FnDecl, ParamKind, PatternKind, Program, WhereClause};
use crate::defs::{DefKind, ModuleId};
use crate::intern::{Symbol, intern, resolve};
use crate::lexer::{KEYWORD_LITERALS, Tok, Token, is_word};
use crate::module;
use crate::session::Session;
use crate::typechecker::names::Binding;
use crate::types::Type;

use super::Server;
use super::ast_walk::{Body, bodies, exprs_at};
use super::conversions::position_to_offset;
use super::local_bindings::{nearest_local_binding_for, visible_at};
use super::state::{DefInfo, Document};
use super::trait_hover::TraitMethod;

impl Server {
    // ── Completion ─────────────────────────────────────────────────

    pub(super) fn completion(
        &mut self,
        params: lsp_types::CompletionParams,
    ) -> Option<CompletionResponse> {
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        if let Some(items) = self.dot_completions(uri, &pos) {
            return Some(CompletionResponse::Array(items));
        }
        let doc = self.documents.get(uri);

        // After `import `: the modules there are to import.
        if let Some(doc) = doc
            && at_import_name(doc, position_to_offset(&doc.source, &pos))
        {
            return Some(CompletionResponse::Array(import_completions(uri)));
        }

        // In the braces of `import m.{ }`: what `m` exports, as after
        // `m.`, but the items written there already.
        if let Some(doc) = doc {
            let cursor = position_to_offset(&doc.source, &pos);
            if let Some((module, listed)) = import_items_at(doc, cursor) {
                let builtin = module::builtin_modules()
                    .iter()
                    .copied()
                    .find(|m| *m == module);
                let mut items = match builtin {
                    Some(builtin) => self.builtin_module_completions(builtin),
                    None => self
                        .module_member_completions(doc, &module, cursor)
                        .unwrap_or_default(),
                };
                items.retain(|item| !listed.contains(&item.label));
                return Some(CompletionResponse::Array(items));
            }
        }

        // In the braces of a record literal, update or pattern, at a
        // field's name: the fields not written yet.
        if let Some(items) = self.record_field_completions(uri, &pos) {
            return Some(CompletionResponse::Array(items));
        }
        let doc = self.documents.get(uri);

        // The keywords the place at the cursor can hold, and the name a
        // top-level `let` being written binds, which its value cannot
        // name (a local's scope leaves out its own value).
        let (keywords, literals, bound) = match doc {
            Some(doc) => {
                let (before, start) = before_word(doc, position_to_offset(&doc.source, &pos));
                let (keywords, literals) = keywords_at(doc, before, start);
                let bound = (!in_body(before))
                    .then(|| name_being_bound(doc, before, start))
                    .flatten();
                (keywords, literals, bound)
            }
            None => (Vec::new(), false, None),
        };
        let literals = KEYWORD_LITERALS.iter().filter(|_| literals);
        let mut items: Vec<CompletionItem> = (keywords.into_iter())
            .map(|kw| (kw, CompletionItemKind::KEYWORD))
            .chain(literals.map(|kw| (*kw, CompletionItemKind::CONSTANT)))
            .map(|(kw, kind)| CompletionItem {
                label: kw.to_string(),
                kind: Some(kind),
                ..CompletionItem::default()
            })
            .collect();
        let keywords_end = items.len();

        // The names in scope at the top level: the names the module sees,
        // as the REPL and the playground offer them
        // (`ModuleScope::completion_names`): what its declarations and
        // imports bind, an imported module's members (`geo.mk`) and an
        // enum's variants (`Shape.Circle`); and the prelude. Each has the
        // kind of what it names; the module's own definitions and the
        // items of its `import m.{ ... }` have their types, and come
        // before the rest.
        let session = doc
            .and_then(|doc| doc.module.as_ref())
            .and_then(|m| self.projects.get(&m.project))
            .map(|p| &p.session);
        let mut names: Vec<(String, CompletionItemKind)> = Vec::new();
        if let Some(doc) = doc
            && let Some(checked) = self.checked_module(doc)
            && let Some(session) = session
        {
            let defs = session.defs();
            let seen = (checked.scope).completion_names(defs, |id| {
                session.module_analysis(id).map(|a| &a.scope.exports)
            });
            for (name, def) in seen {
                let kind = match def {
                    Some(id) => Self::binding_kind(Some(defs), &Binding::Def(id)),
                    None => Some(CompletionItemKind::MODULE),
                };
                names.extend(kind.map(|kind| (name, kind)));
            }
        }
        for (name, id) in crate::typechecker::names::prelude_names() {
            let kind = Self::binding_kind(session.map(|s| s.defs()), &Binding::Def(id));
            names.extend(kind.map(|kind| (resolve(name), kind)));
        }
        names.sort_by(|a, b| a.0.cmp(&b.0));
        names.dedup_by(|a, b| a.0 == b.0);
        let mut groups = vec![3; keywords_end];
        for (label, kind) in names {
            let name = intern(&label);
            let written = |doc, t: &Type| self.written_here(doc, t);
            let (group, item) = if let Some(doc) = doc
                && let Some(def) = doc.definitions.get(&name)
            {
                let item = def_item(label, kind, Some(def), &|t| written(doc, t), &|s| {
                    s.text.clone()
                });
                (1, item)
            } else if let Some(doc) = doc
                && let Some(view) = self.item_module(doc, name)
            {
                let def = view.definitions.get(&name);
                let signature = |s: &_| self.written_signature(doc, s);
                (
                    1,
                    def_item(label, kind, def, &|t| written(doc, t), &signature),
                )
            } else {
                let documentation = (self.builtin_docs.get(&label))
                    .map(|d| Documentation::MarkupContent(super::conversions::markdown(d.clone())));
                let item = CompletionItem {
                    detail: crate::typechecker::builtin_member_type(&label),
                    documentation,
                    label,
                    kind: Some(kind),
                    ..CompletionItem::default()
                };
                (2, item)
            };
            groups.push(group);
            items.push(item);
        }

        // The local bindings visible at the cursor, each with its type.
        if let Some(doc) = doc {
            let cursor = position_to_offset(&doc.source, &pos);
            for local in visible_at(&doc.locals, cursor) {
                let detail = (local.ty.as_ref()).map(|t| format!("{}", self.written_here(doc, t)));
                groups.push(0);
                items.push(CompletionItem {
                    label: resolve(local.name),
                    kind: Some(CompletionItemKind::VARIABLE),
                    detail,
                    ..CompletionItem::default()
                });
            }
        }

        // The locals first, then the document's own names and what it
        // imports by name, the names in scope, the keywords.
        for (item, group) in items.iter_mut().zip(groups) {
            item.sort_text = Some(format!("{group}{}", item.label));
        }
        if let Some(bound) = bound {
            items.retain(|item| item.label != resolve(bound));
        }
        Some(CompletionResponse::Array(items))
    }

    /// What completion offers behind the dot before the position `pos` (a
    /// word begun there aside): the members of a module, the methods
    /// called through a trait or on a type, an enum's variants; the
    /// fields of any other value, of the type the checker gave the
    /// expression that ends at the dot. (A dot after a value is a field:
    /// no trait's method is offered there, they are offered after the
    /// trait's name.) `None` where no dot is; nothing at one that is not
    /// code (in a comment, a string's text, `..`).
    fn dot_completions(&mut self, uri: &Uri, pos: &Position) -> Option<Vec<CompletionItem>> {
        let doc = self.documents.get(uri)?;
        let cursor = position_to_offset(&doc.source, pos);
        let Some((dot, prefix)) = dot_receiver(doc, cursor) else {
            return (doc.source.text[..cursor].ends_with('.')).then(Vec::new);
        };
        let named = (self.module_member_completions(doc, &prefix, cursor))
            .or_else(|| self.trait_method_completions(doc, &prefix, cursor))
            .or_else(|| self.type_member_completions(doc, &prefix, cursor))
            .or_else(|| self.type_variable_completions(doc, &prefix, cursor))
            .or_else(|| {
                let module = self.bound_builtin_module(doc, &prefix, cursor)?;
                Some(self.builtin_module_completions(module))
            });
        if named.is_some() {
            return named;
        }
        // (The name behind the dot, begun or put there, starts at it.)
        let receiver = |program: &Program| {
            let access = |expr: &&Expr| match &expr.kind {
                ExprKind::FieldAccess(on, _, name) if name.start as usize == dot => on.ty.clone(),
                _ => None,
            };
            (exprs_at(program, dot).iter().rev()).find_map(access)
        };
        let record = self.record_at(uri, cursor, dot == cursor, &receiver);
        let mut fields = record.map_or(Vec::new(), |(_, fields)| fields);
        fields.sort_by_key(|(name, _)| resolve(*name));
        let doc = self.documents.get(uri)?;
        Some(
            (fields.into_iter())
                .map(|(name, ty)| CompletionItem {
                    label: resolve(name),
                    kind: Some(CompletionItemKind::FIELD),
                    detail: Some(format!("{}", self.written_here(doc, &ty))),
                    ..CompletionItem::default()
                })
                .collect(),
        )
    }

    /// The members of the builtin module `prefix`, by name.
    fn builtin_module_completions(&self, prefix: &str) -> Vec<CompletionItem> {
        let mut items = Vec::new();
        // Its functions and constants with type signatures.
        // Module constants (e.g. `math.pi`, `float.max_value`) are distinct from
        // functions and must be surfaced here so editor autocompletion after
        // `math.` / `float.` offers them alongside `sin`, `cos`, `parse`, etc.
        for func in module::builtin_module_functions(prefix) {
            let qualified = format!("{prefix}.{func}");
            let detail = crate::typechecker::builtin_member_type(&qualified);
            let documentation = self
                .builtin_docs
                .get(&qualified)
                .map(|d| Documentation::MarkupContent(super::conversions::markdown(d.clone())));
            items.push(CompletionItem {
                label: func.to_string(),
                kind: Some(CompletionItemKind::FUNCTION),
                detail,
                documentation,
                ..CompletionItem::default()
            });
        }
        for constant in module::builtin_module_constants(prefix) {
            let qualified = format!("{prefix}.{constant}");
            let detail = crate::typechecker::builtin_member_type(&qualified);
            let documentation = self
                .builtin_docs
                .get(&qualified)
                .map(|d| Documentation::MarkupContent(super::conversions::markdown(d.clone())));
            items.push(CompletionItem {
                label: constant.to_string(),
                kind: Some(CompletionItemKind::CONSTANT),
                detail,
                documentation,
                ..CompletionItem::default()
            });
        }
        // The variants of the module's enums (e.g. `io.NotFound`,
        // `http.GET`, `channel.Recv`, `time.Monday`,
        // `postgres.Connect`), reached as `module.Variant`. Emitted
        // as CONSTRUCTOR entries so editors distinguish them from
        // module functions / constants.
        for variant in module::builtin_module_variants(prefix) {
            items.push(CompletionItem {
                label: variant.to_string(),
                kind: Some(CompletionItemKind::CONSTRUCTOR),
                ..CompletionItem::default()
            });
        }
        // The module's types (`time.Weekday`, `regex.Regex`).
        let (_, scopes) = crate::typechecker::names::builtins();
        if let Some(exports) =
            crate::defs::ModuleId::builtin(prefix).and_then(|id| scopes.modules.get(&id))
        {
            for ty in exports.types.keys() {
                items.push(CompletionItem {
                    label: resolve(*ty),
                    kind: Some(CompletionItemKind::CLASS),
                    ..CompletionItem::default()
                });
            }
        }
        // Deterministic ordering so clients/tests see a stable list, and
        // dedupe in case a name was declared as both function and constant.
        items.sort_by(|a, b| a.label.cmp(&b.label));
        items.dedup_by(|a, b| a.label == b.label);
        items
    }

    /// The methods of the trait `prefix` names in the open document
    /// `doc` that a call through it calls, each with its signature,
    /// unless a local binding of that name shadows it.
    fn trait_method_completions(
        &self,
        doc: &Document,
        prefix: &str,
        cursor: usize,
    ) -> Option<Vec<CompletionItem>> {
        if local_named(doc, prefix, cursor) {
            return None;
        }
        let id = self.trait_written(doc, prefix)?;
        Some(method_items(self.trait_call_methods(doc, id)))
    }

    /// The methods called on the type variable `prefix` of the signature
    /// around byte `cursor` of `doc` (`a.empty()`): those that make a
    /// value of it, of its bounds' traits. `None` for any other name, and
    /// where a value of that name hides it.
    fn type_variable_completions(
        &self,
        doc: &Document,
        prefix: &str,
        cursor: usize,
    ) -> Option<Vec<CompletionItem>> {
        let name = intern(prefix);
        let (f, bounds) = function_at(doc.program.as_ref()?, cursor)?;
        let given = (f.params.iter()).any(|p| {
            p.kind == ParamKind::Type
                && matches!(p.pattern.kind, PatternKind::Ident(n) if n == name)
        });
        if !given
            && (local_named(doc, prefix, cursor)
                || self.checked_module(doc)?.scope.values.contains_key(&name))
        {
            return None;
        }
        let mut traits: Vec<_> = (bounds.into_iter())
            .filter(|bound| bound.type_param == name)
            .map(|bound| bound.trait_res)
            .collect();
        if traits.is_empty() {
            return None;
        }
        // (A bound gives its supertraits' methods too.)
        let mut methods: Vec<TraitMethod> = Vec::new();
        let mut seen = HashSet::new();
        while let Some(res) = traits.pop() {
            if let Some((tr, made, above)) = self.trait_maker_methods(doc, res)
                && seen.insert(tr)
            {
                methods.extend(made);
                traits.extend(above);
            }
        }
        Some(method_items(methods))
    }

    /// The variants of the enum `prefix` names in the open document `doc`
    /// (declared there or imported by name, or a type of the prelude),
    /// and the methods of its traits that make a value of it
    /// (`Int.empty`), unless a local binding of that name shadows it.
    fn type_member_completions(
        &self,
        doc: &Document,
        prefix: &str,
        cursor: usize,
    ) -> Option<Vec<CompletionItem>> {
        if local_named(doc, prefix, cursor) {
            return None;
        }
        let ty = self.type_written(doc, prefix)?;
        let (session, _) = self.session_of(doc)?;
        let defs = session.defs();
        let mut items: Vec<CompletionItem> = (defs.variants(ty.0).iter())
            .map(|v| CompletionItem {
                label: resolve(defs.get(*v).name),
                kind: Some(CompletionItemKind::CONSTRUCTOR),
                ..CompletionItem::default()
            })
            .collect();
        items.extend(method_items(self.type_maker_methods(doc, ty)));
        (!items.is_empty()).then_some(items)
    }

    /// The type `prefix` names in the open document `doc` (`T`, declared
    /// there or imported by name, or a type of the prelude; `m.T`, a
    /// type of an imported module), an alias as the type it stands for.
    fn type_written(&self, doc: &Document, prefix: &str) -> Option<crate::defs::TypeId> {
        let scope = &self.checked_module(doc)?.scope;
        let (session, _) = self.session_of(doc)?;
        let (_, builtin) = crate::typechecker::names::builtins();
        let binding = match prefix.split_once('.') {
            None => (scope.types.get(&intern(prefix)))
                .or_else(|| builtin.prelude.types.get(&intern(prefix))),
            Some((m, t)) => {
                let Some(Binding::Module(id)) = scope.values.get(&intern(m)) else {
                    return None;
                };
                let exports = if id.is_builtin() {
                    builtin.modules.get(id)
                } else {
                    session.module_analysis(*id).map(|a| &a.scope.exports)
                };
                exports?.types.get(&intern(t))
            }
        };
        let Some(Binding::Def(ty)) = binding else {
            return None;
        };
        match (session.defs()).get(session.defs().through_alias(*ty)).kind {
            DefKind::Type(type_id) => Some(type_id),
            _ => None,
        }
    }

    /// Where a field's name is written in the braces of a record literal
    /// or a record pattern, `T { a: 1, no| }`, or of a record update,
    /// `e.{ no| }` (right after the `{` or a comma): the fields of `T`,
    /// or of the type of `e`, not written there yet, each with its type,
    /// and nothing else. `None` anywhere else.
    fn record_field_completions(
        &mut self,
        uri: &Uri,
        pos: &Position,
    ) -> Option<Vec<CompletionItem>> {
        let doc = self.documents.get(uri)?;
        let cursor = position_to_offset(&doc.source, pos);
        let (before, word) = before_word(doc, cursor);
        let (open, name) = record_braces(before)?;
        let written: HashSet<String> = written_fields(&before[open + 1..]);
        let brace = before[open].span.start;
        let (owner, fields) = match name {
            Some(name) => {
                let id = self.type_written(doc, &name)?;
                let (session, _) = self.session_of(doc)?;
                let name = session.defs().get(id.0).name;
                let fields =
                    (session.tables()).record_fields_at(crate::types::TypeRef { id, name }, &[])?;
                (name, fields)
            }
            None => {
                let base = |program: &Program| {
                    let update = |expr: &&Expr| match &expr.kind {
                        ExprKind::RecordUpdate { expr: base, .. } if base.span.end <= brace => {
                            base.ty.clone()
                        }
                        _ => None,
                    };
                    (exprs_at(program, word).iter().rev()).find_map(update)
                };
                match self.record_at(uri, cursor, word == cursor, &base)? {
                    (Type::Generic(ty, _), fields) if !fields.is_empty() => (ty.name, fields),
                    _ => return None,
                }
            }
        };
        let doc = self.documents.get(uri)?;
        Some(
            (fields.into_iter())
                .filter(|(field, _)| !written.contains(&resolve(*field)))
                .enumerate()
                .map(|(i, (field, field_ty))| CompletionItem {
                    label: resolve(field),
                    kind: Some(CompletionItemKind::FIELD),
                    detail: Some(format!(
                        "{owner}.{field}: {}",
                        self.written_here(doc, &field_ty)
                    )),
                    // (In the order the type declares them.)
                    sort_text: Some(format!("{i:04}")),
                    ..CompletionItem::default()
                })
                .collect(),
        )
    }

    /// The builtin module `prefix` is bound to in the open document `doc`
    /// (by `import m` or `import m as prefix`), unless a local binding
    /// shadows it. A document with no analysis yet takes a builtin
    /// module's name for the module.
    fn bound_builtin_module(
        &self,
        doc: &Document,
        prefix: &str,
        cursor: usize,
    ) -> Option<&'static str> {
        if local_named(doc, prefix, cursor) {
            return None;
        }
        match self.checked_module(doc) {
            Some(checked) => match checked.scope.values.get(&intern(prefix)) {
                Some(Binding::Module(id)) => id.builtin_name(),
                _ => None,
            },
            None => module::builtin_modules()
                .iter()
                .copied()
                .find(|m| *m == prefix),
        }
    }

    /// The completion kind of a name bound at the top level: `None` for a
    /// name a bare use of which is an error (an ambiguous variant, a name
    /// of a module that failed to load).
    pub(super) fn binding_kind(
        defs: Option<&crate::defs::DefTable>,
        binding: &Binding,
    ) -> Option<CompletionItemKind> {
        let id = match binding {
            Binding::Module(_) => return Some(CompletionItemKind::MODULE),
            Binding::Def(id) => *id,
            Binding::Ambiguous(_) | Binding::Poisoned => return None,
        };
        let def = match defs {
            Some(defs) => *defs.get(id),
            None => crate::typechecker::names::builtin_def(id)?,
        };
        Some(match def.kind {
            DefKind::Fn | DefKind::Host => CompletionItemKind::FUNCTION,
            DefKind::Let => CompletionItemKind::VARIABLE,
            DefKind::Variant { .. } => CompletionItemKind::CONSTRUCTOR,
            DefKind::Trait(_) => CompletionItemKind::INTERFACE,
            DefKind::Type(_) | DefKind::TypeAlias => CompletionItemKind::CLASS,
        })
    }

    /// The members of the imported module `prefix` names (`geo.`, or
    /// `g.` for `import geo as g`), unless a local binding of that name
    /// shadows it.
    fn module_member_completions(
        &self,
        doc: &Document,
        prefix: &str,
        cursor: usize,
    ) -> Option<Vec<CompletionItem>> {
        let name = intern(prefix);
        if local_named(doc, prefix, cursor) {
            return None;
        }
        let view = self.imported_module(doc, name)?;
        let mut items: Vec<CompletionItem> = view
            .members
            .iter()
            .map(|(member, kind)| {
                def_item(
                    resolve(*member),
                    *kind,
                    view.definitions.get(member),
                    &|t| self.written_here(doc, t),
                    &|s| self.written_signature(doc, s),
                )
            })
            .collect();
        items.sort_by(|a, b| a.label.cmp(&b.label));
        items.dedup_by(|a, b| a.label == b.label);
        Some(items)
    }

    /// The type of the value that `of` picks in the checked declarations of
    /// the open document `uri`, and its fields when it is a record whose
    /// fields the document sees.
    ///
    /// A dot with nothing behind it (`xs.|`) is a parse error, and the
    /// function around it is only a stub then, without the receiver. So
    /// where `of` finds nothing and no word is begun at byte `cursor`
    /// (`unnamed`), the project's session is given, for a moment, a copy
    /// of the text with a name put there, and `of` is asked again. The
    /// other modules are the session's, unsaved texts included. The
    /// document's text is given back and the open documents are analysed
    /// again (only the document's module and its importers are checked
    /// again).
    fn record_at(
        &mut self,
        uri: &Uri,
        cursor: usize,
        unnamed: bool,
        of: &dyn Fn(&Program) -> Option<Type>,
    ) -> Option<(Type, Vec<(Symbol, Type)>)> {
        let found = |session: &Session, id: ModuleId| {
            let ty = of(&session.module_analysis(id)?.ast)?;
            let fields = match &ty {
                Type::Generic(name, args) => {
                    let def = session.defs().get(name.id.0);
                    (def.vis != crate::defs::Vis::Opaque || def.module == id)
                        .then(|| session.tables().record_fields_at(*name, args))
                        .flatten()
                }
                _ => None,
            };
            Some((ty, fields.unwrap_or_default()))
        };
        let doc = self.documents.get(uri)?;
        let module = doc.module.clone()?;
        let project = self.projects.get_mut(&module.project)?;
        let known = found(&project.session, module.id);
        if known.is_some() || !unnamed {
            return known;
        }
        // The placeholder is intentionally long-and-prefixed so it can't
        // accidentally collide with a real user method name.
        const PLACEHOLDER: &str = "silt_lsp_completion_placeholder";
        let (before, after) = doc.source.text.split_at(cursor);
        // (A field written behind it goes on after a comma.)
        let comma = match after.trim_start().starts_with(|c: char| c.is_alphabetic()) {
            true if !before.ends_with('.') => ", ",
            _ => "",
        };
        let fixed = format!("{before}{PLACEHOLDER}{comma}{after}");
        let original = doc.source.text.clone();
        let path = doc.path.clone();
        let open: Vec<_> = self
            .documents
            .values()
            .filter_map(|d| d.module.as_ref().filter(|m| m.project == module.project))
            .map(|m| m.id)
            .collect();

        let id = project.set_text(&path, &Arc::from(fixed))?;
        let file = project.file(id);
        project.session.analyze(file);
        let known = found(&project.session, id);
        project.set_text(&path, &original);
        for id in open {
            let file = project.file(id);
            project.session.analyze(file);
        }
        known
    }
}

/// The function or method of `program` around byte `cursor` (the last that
/// starts before it), with the bounds of its signature and its impl's.
fn function_at(program: &Program, cursor: usize) -> Option<(&FnDecl, Vec<&WhereClause>)> {
    let (decl, f) = (program.decls.iter())
        .flat_map(|decl| bodies(decl).map(move |body| (decl, body)))
        .filter_map(|(decl, body)| match body {
            Body::Fn { f, .. } => Some((decl, f)),
            Body::Let { .. } => None,
        })
        .take_while(|(_, f)| f.span.start as usize <= cursor)
        .last()?;
    let outer = match decl {
        Decl::TraitImpl(ti) => &ti.where_clauses[..],
        _ => &[],
    };
    Some((f, f.where_clauses.iter().chain(outer).collect()))
}

/// The completion items of `methods`, by name.
fn method_items(methods: Vec<TraitMethod>) -> Vec<CompletionItem> {
    let mut items: Vec<CompletionItem> = (methods.into_iter())
        .map(|m| CompletionItem {
            label: resolve(m.name),
            kind: Some(CompletionItemKind::METHOD),
            detail: Some(m.label),
            documentation: m
                .doc
                .map(|d| Documentation::MarkupContent(super::conversions::markdown(d))),
            ..CompletionItem::default()
        })
        .collect();
    items.sort_by(|a, b| a.label.cmp(&b.label));
    items
}

/// The completion item of `label`, of the kind `kind`, defined by
/// `def`: with its signature or type as `signature` and `written` write
/// them, and its doc.
fn def_item(
    label: String,
    kind: CompletionItemKind,
    def: Option<&DefInfo>,
    written: &dyn Fn(&Type) -> Type,
    signature: &dyn Fn(&crate::typechecker::Signature) -> String,
) -> CompletionItem {
    CompletionItem {
        label,
        kind: Some(kind),
        detail: def.and_then(|d| match &d.signature {
            Some(s) => Some(signature(s)),
            None => d.ty.as_ref().map(|t| format!("{}", written(t))),
        }),
        documentation: def
            .and_then(|d| d.doc.clone())
            .map(|d| Documentation::MarkupContent(super::conversions::markdown(d))),
        ..CompletionItem::default()
    }
}

/// Whether a local binding of the first name of `prefix` is visible at byte `cursor`
/// of `doc` (and hides a module, a trait or a type of that name).
fn local_named(doc: &Document, prefix: &str, cursor: usize) -> bool {
    let first = prefix.split('.').next().unwrap_or(prefix);
    nearest_local_binding_for(&doc.locals, intern(first), cursor).is_some()
}

// ── Dot-completion helpers ─────────────────────────────────────────

/// The modules the file `uri` may import, in the order of their names:
/// silt's own that this build has, the other `.silt` files beside it but
/// a program's entry file, `main.silt`, which is no module, and the
/// dependencies of its package.
fn import_completions(uri: &Uri) -> Vec<CompletionItem> {
    let item = |label: String| CompletionItem {
        label,
        kind: Some(CompletionItemKind::MODULE),
        ..CompletionItem::default()
    };
    let mut items: Vec<CompletionItem> = module::builtin_modules()
        .iter()
        .filter(|name| module::missing_feature(name).is_none())
        .map(|name| item(name.to_string()))
        .collect();
    let path = super::diagnostics::uri_to_path(uri);
    let siblings = path
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|sibling| *sibling != path && sibling.extension().is_some_and(|e| e == "silt"))
        .filter_map(|sibling| Some(sibling.file_stem()?.to_str()?.to_string()))
        .filter(|stem| stem != "main")
        .filter(|stem| {
            stem.chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        });
    items.extend(siblings.map(item));
    // The dependencies of the file's package, by the name its
    // `silt.toml` gives each.
    let manifest = path
        .parent()
        .and_then(crate::manifest::Manifest::find)
        .and_then(|dir| {
            let mut sources = crate::source::SourceMap::new();
            crate::manifest::Manifest::load(&dir.join("silt.toml"), &mut sources).ok()
        });
    if let Some(manifest) = manifest {
        items.extend(manifest.dependencies.keys().map(|key| item(resolve(*key))));
    }
    items.sort_by(|a, b| a.label.cmp(&b.label));
    items.dedup_by(|a, b| a.label == b.label);
    items
}

/// The tokens of `doc` before byte `cursor`, but a word being written
/// there (`T` of `time.Weekday.T`, the client's to filter by), and the
/// byte that word starts at (`cursor` when there is none).
fn before_word(doc: &Document, cursor: usize) -> (&[Tok], usize) {
    crate::lexer::before_word(doc.tokens(), cursor)
}

/// The dot of code right before byte `cursor` of `doc` (a word being
/// written after it aside), as the lexer reads it: the byte behind it, and
/// the run of names and dots before it, each token right behind the next
/// (`xs`, `m.T`; empty where a longer expression ends at the dot). `None`
/// where there is none: in a comment or a string's text.
fn dot_receiver(doc: &Document, cursor: usize) -> Option<(usize, String)> {
    let (before, end) = before_word(doc, cursor);
    let (dot, before) = before.split_last()?;
    if dot.kind != Token::Dot || dot.span.end as usize != end {
        return None;
    }
    let mut start = dot.span.start;
    for tok in before.iter().rev() {
        if tok.span.end != start || !(is_word(tok) || tok.kind == Token::Dot) {
            break;
        }
        start = tok.span.start;
    }
    let receiver = &doc.source.text[start as usize..dot.span.start as usize];
    // (`f(x).y.`: `y` is no name of its own.)
    let named = !receiver.starts_with('.');
    let receiver = if named { receiver } else { "" };
    Some((end, receiver.to_string()))
}

/// The module of the `import m.{ ... }` whose braces hold byte `cursor`
/// of `doc` (`m`, `a.b` of `import a.b.{ }`), and the items written in
/// them but a word being written at `cursor`, as the lexer reads them.
fn import_items_at(doc: &Document, cursor: usize) -> Option<(String, Vec<String>)> {
    let tokens = doc.tokens();
    let (before, _) = before_word(doc, cursor);
    let item = |tok: &Tok| match tok.kind {
        Token::Ident(name) => Some(resolve(name)),
        _ => None,
    };
    let in_list = |tok: &&Tok| matches!(tok.kind, Token::Ident(_) | Token::Comma);
    // Back over the items before the cursor to the brace, then over the
    // module's name to `import`.
    let behind = before.iter().rev().take_while(in_list).count();
    let (brace, head) = before[..before.len() - behind].split_last()?;
    let (dot, head) = head.split_last()?;
    if brace.kind != Token::LBrace || dot.kind != Token::Dot {
        return None;
    }
    let name = head
        .iter()
        .rev()
        .take_while(|tok| matches!(tok.kind, Token::Ident(_) | Token::Dot))
        .count();
    let import = head.get(head.len().checked_sub(name + 1)?)?;
    if import.kind != Token::Import || name == 0 {
        return None;
    }
    let module = doc.source.text[import.span.end as usize..dot.span.start as usize].trim();
    // (The items behind the cursor, to the closing brace, are written
    // too.)
    let after = &tokens[tokens.partition_point(|tok| (tok.span.start as usize) < cursor)..];
    let listed = (before[before.len() - behind..].iter())
        .chain(after.iter().take_while(in_list))
        .filter_map(item)
        .collect();
    Some((module.to_string(), listed))
}

/// Whether byte `cursor` of `doc` is at the module name of an import
/// being written: `import` first on its line, then a name begun or a
/// space, as the lexer reads the line.
fn at_import_name(doc: &Document, cursor: usize) -> bool {
    let (before, end) = before_word(doc, cursor);
    let Some((import, rest)) = before.split_last() else {
        return false;
    };
    let after = import.span.end as usize;
    import.kind == Token::Import
        && (rest.is_empty() || import.newlines_before > 0)
        && after < end
        && !doc.source.text[after..cursor].contains('\n')
}

/// Where the tokens `before` a word being written end in the braces of
/// a record literal, pattern or update at a field's name (`T { `,
/// `T { a: 1, `, `e.{ `): the index of the `{` and the type written
/// before it (`T`, `m.T`; `None` at an update). Not the braces of a type's
/// declaration, an impl or a body behind a type (`-> T {`).
fn record_braces(before: &[Tok]) -> Option<(usize, Option<String>)> {
    let mut depth = 0usize;
    let mut open = None;
    for (i, tok) in before.iter().enumerate().rev() {
        match tok.kind {
            Token::RParen | Token::RBracket | Token::RBrace => depth += 1,
            Token::LBrace if depth == 0 => {
                open = Some(i);
                break;
            }
            Token::LParen | Token::LBracket | Token::HashBrace | Token::HashBracket
                if depth == 0 =>
            {
                return None;
            }
            Token::LParen
            | Token::LBracket
            | Token::LBrace
            | Token::HashBrace
            | Token::HashBracket => depth -= 1,
            // (A field's name stands right after the brace or a comma.)
            _ if i + 1 == before.len() && tok.kind != Token::Comma => return None,
            _ => {}
        }
    }
    let open = open?;
    let name_at = open.checked_sub(1)?;
    if before[name_at].kind == Token::Dot {
        return Some((open, None));
    }
    let Token::Ident(name) = before[name_at].kind else {
        return None;
    };
    let name = resolve(name);
    if !name.starts_with(|c: char| c.is_ascii_uppercase()) {
        return None;
    }
    let qualified = match name_at
        .checked_sub(2)
        .map(|at| (&before[at].kind, &before[at + 1].kind))
    {
        Some((Token::Ident(module), Token::Dot)) => {
            Some((name_at - 2, format!("{}.{name}", resolve(*module))))
        }
        _ => None,
    };
    let (first, prefix) = qualified.unwrap_or((name_at, name));
    let header = first.checked_sub(1).map(|at| &before[at].kind);
    let declares = matches!(
        header,
        Some(Token::Type | Token::Trait | Token::Pub | Token::Opaque)
    ) || type_at(before, first);
    (!declares).then_some((open, Some(prefix)))
}

/// The names of the fields `inside` (the tokens behind a record's `{`)
/// writes, each at a field's place: first, or right after a comma.
fn written_fields(inside: &[Tok]) -> HashSet<String> {
    let mut depth = 0usize;
    let mut written = HashSet::new();
    let mut at_name = true;
    for tok in inside {
        match &tok.kind {
            Token::LParen
            | Token::LBracket
            | Token::LBrace
            | Token::HashBrace
            | Token::HashBracket => depth += 1,
            Token::RParen | Token::RBracket | Token::RBrace => depth = depth.saturating_sub(1),
            Token::Comma if depth == 0 => {
                at_name = true;
                continue;
            }
            Token::Ident(name) if depth == 0 && at_name => {
                written.insert(resolve(*name));
            }
            _ => {}
        }
        at_name = false;
    }
    written
}

/// The keywords a word being written at byte `word_start` of `doc` can
/// be, by the tokens `before` it, and whether a literal (`true`) can
/// stand there: none in a type's place ([`type_at`]); `match` in an operand's (behind an operator, `=`, a
/// bracket); behind an operand on its line `as`, and `else` in a body
/// or `where` outside one; at the start of a statement `let`, `match`,
/// `return` and `when` (and `as` or `else` first on a line, which go
/// on with the line above); at an arm's start `else`; at a
/// declaration's start what declares, `deep fn` with `fn`.
fn keywords_at(doc: &Document, before: &[Tok], word_start: usize) -> (Vec<&'static str>, bool) {
    use Token::*;
    const DECLARATION: &[Token] = &[Fn, Import, Let, Opaque, Pub, Trait, Type, Where];
    let body = in_body(before);
    let open = innermost_open(before);
    // A match's braces, a function's parameters.
    let in_match = open.is_some_and(|i| match_braces(before, i));
    let in_params = open.is_some_and(|i| before[i].kind == LParen)
        && open.is_some_and(|i| {
            i >= 2 && matches!(before[i - 1].kind, Ident(_)) && before[i - 2].kind == Fn
        });
    let prev = before.last().map(|tok| &tok.kind);
    let line_start = before.last().is_none_or(|tok| {
        (doc.source.text.get(tok.span.end as usize..word_start))
            .is_some_and(|gap| gap.contains('\n'))
    });
    let behind_operand = prev.is_some_and(|tok| {
        matches!(
            tok,
            Ident(_)
                | Int(_)
                | Float(_)
                | Bool(_)
                | StringLit(_)
                | StringEnd(_)
                | RParen
                | RBracket
                | RBrace
                | Question
        )
    });
    let (keywords, literals): (&[Token], bool) = match prev {
        _ if type_at(before, before.len()) => (&[], false),
        Some(Arrow) if in_match => (&[Match, Return], true),
        Some(Arrow) => (&[Let, Match, Return, When], true),
        Some(When) => (&[Let, Match], true),
        Some(Let | Fn | Type | Trait | As | Opaque) => (&[], false),
        Some(Pub) => (&[Fn, Let, Opaque, Trait, Type], false),
        _ if in_match && (prev == Some(&LBrace) || line_start && behind_operand) => (&[Else], true),
        _ if body && line_start && behind_operand => (&[As, Else, Let, Match, Return, When], true),
        Some(LBrace) if body => (&[Let, Match, Return, When], true),
        None | Some(LBrace) => (DECLARATION, false),
        _ if !body && line_start && behind_operand => (DECLARATION, false),
        _ if behind_operand && body => (&[As, Else], false),
        _ if behind_operand => (&[As, Where], false),
        Some(LParen | Comma) if in_params => (&[Type], false),
        _ => (&[Match], true),
    };
    let mut words: Vec<&str> = keywords.iter().filter_map(Token::keyword).collect();
    // (`deep` is a word of its own only right before `fn`.)
    if keywords.contains(&Fn) {
        words.push("deep fn");
    }
    (words, literals)
}

/// Whether what is written at index `end` of `before` (behind
/// `before[..end]`) is a type: behind a `:` that is no record's or
/// map's field, a signature's `->` (also of an `Fn(..)` type), a type
/// alias's `=`, the `for` of a `trait T for`, or in the parentheses
/// of a type (`List(`, `Result(Int, `, a tuple type `(Int, `) or of a
/// variant's fields (`type E { A(`).
fn type_at(before: &[Tok], end: usize) -> bool {
    let Some(at) = end.checked_sub(1) else {
        return false;
    };
    let capital = |i: usize| matches!(before[i].kind, Token::Ident(name) if resolve(name).starts_with(|c: char| c.is_ascii_uppercase()));
    match before[at].kind {
        Token::Colon => !innermost_open(&before[..at]).is_some_and(|i| {
            before[i].kind == Token::HashBrace
                || (before[i].kind == Token::LBrace
                    && i > 0
                    && in_body(&before[..i])
                    && capital(i - 1))
        }),
        Token::Arrow if !in_body(&before[..at]) => true,
        // `Fn(Int) -> ` in a body.
        Token::Arrow => closing(before, at).is_some_and(|open| type_paren(before, open)),
        // `type P = `, `type P(a) = `.
        Token::Eq => {
            let name = match closing(before, at) {
                Some(open) => open.checked_sub(1),
                None => at.checked_sub(1),
            };
            name.is_some_and(|i| capital(i) && i > 0 && before[i - 1].kind == Token::Type)
        }
        Token::Ident(word) => resolve(word) == "for" && !in_body(&before[..at]),
        Token::LParen => type_paren(before, at),
        Token::Comma => innermost_open(&before[..at])
            .is_some_and(|i| before[i].kind == Token::LParen && type_paren(before, i)),
        _ => false,
    }
}

/// Whether the `(` at index `open` of `before` holds types: a type's
/// arguments (`List(`, `m.T(`, `Fn(` where a type is written), a
/// variant's fields in a type's declaration, a tuple type, the
/// parameters of a trait's or a type's header (`trait Conv(Int) for`,
/// `type K(a)`: types or names, no keyword).
fn type_paren(before: &[Tok], open: usize) -> bool {
    let Some(name) = open.checked_sub(1) else {
        return false;
    };
    let Token::Ident(word) = before[name].kind else {
        return type_at(before, open);
    };
    if !resolve(word).starts_with(|c: char| c.is_ascii_uppercase()) {
        return false;
    }
    let start = match name.checked_sub(2) {
        Some(m)
            if before[m + 1].kind == Token::Dot && matches!(before[m].kind, Token::Ident(_)) =>
        {
            m
        }
        _ => name,
    };
    let in_declaration = innermost_open(&before[..start])
        .is_some_and(|i| before[i].kind == Token::LBrace && !in_body(&before[..=i]));
    let header = start
        .checked_sub(1)
        .is_some_and(|i| matches!(before[i].kind, Token::Trait | Token::Type));
    type_at(before, start) || in_declaration || header
}

/// The index of the `(` that the `)` right before index `at` of
/// `before` closes, if one stands there.
fn closing(before: &[Tok], at: usize) -> Option<usize> {
    let close = at.checked_sub(1)?;
    (before[close].kind == Token::RParen).then(|| innermost_open(&before[..close]))?
}

/// The index of the bracket of `before` that is open at its end.
fn innermost_open(before: &[Tok]) -> Option<usize> {
    let mut depth = 0usize;
    for (i, tok) in before.iter().enumerate().rev() {
        match tok.kind {
            Token::RParen | Token::RBracket | Token::RBrace => depth += 1,
            Token::LParen
            | Token::LBracket
            | Token::LBrace
            | Token::HashBrace
            | Token::HashBracket => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return Some(i),
            },
            _ => {}
        }
    }
    None
}

/// Whether the `{` at index `open` of `before` opens a match's arms:
/// `match` and a scrutinee on its line before it.
fn match_braces(before: &[Tok], open: usize) -> bool {
    if before[open].kind != Token::LBrace {
        return false;
    }
    let mut depth = 0usize;
    for tok in before[..open].iter().rev() {
        match tok.kind {
            Token::Match if depth == 0 => return true,
            Token::RParen | Token::RBracket | Token::RBrace => depth += 1,
            Token::LParen
            | Token::LBracket
            | Token::LBrace
            | Token::HashBrace
            | Token::HashBracket => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            Token::Let | Token::Eq | Token::Arrow | Token::Comma | Token::Colon if depth == 0 => {
                return false;
            }
            _ => {}
        }
        if depth == 0 && tok.newlines_before > 0 {
            return false;
        }
    }
    false
}

/// Whether the tokens `before` the cursor leave it in the body of a
/// function, a method or a block, where a statement or an expression is
/// written: in braces that are no type's declaration and no trait's or
/// impl's list of methods. Elsewhere a declaration starts.
fn in_body(before: &[Tok]) -> bool {
    // Each open brace: whether it holds statements.
    let mut open: Vec<bool> = Vec::new();
    let mut declares = false;
    for tok in before {
        match tok.kind {
            Token::LBrace | Token::HashBrace => {
                let body = !open.is_empty() || !declares;
                open.push(body);
            }
            Token::RBrace => {
                open.pop();
                if open.is_empty() {
                    declares = false;
                }
            }
            Token::Type | Token::Trait if open.is_empty() => declares = true,
            Token::Fn | Token::Let | Token::Import if open.is_empty() => declares = false,
            _ => {}
        }
    }
    open.contains(&true)
}

/// The name the `let` being written binds, when the word at byte
/// `word_start` is in its value (`let x = no|`): what the value of a
/// top-level `let` cannot name, so completion leaves it out. Not inside braces of the value
/// (a function there can call itself by the name), not past the end of
/// that statement.
fn name_being_bound(doc: &Document, before: &[Tok], word_start: usize) -> Option<Symbol> {
    let text = &doc.source.text;
    // Whether a line ending in `tok` goes on to the next.
    let ends_open = |tok: &Token| {
        matches!(
            tok,
            Token::Eq
                | Token::Comma
                | Token::Colon
                | Token::Arrow
                | Token::LParen
                | Token::LBracket
                | Token::LBrace
                | Token::HashBrace
                | Token::HashBracket
        ) || tok.continues_a_line()
    };
    let mut depth = 0usize;
    // The start of what follows the token looked at, and whether it
    // continues the line above.
    let mut next_start = word_start;
    let mut next_continues = false;
    for (i, tok) in before.iter().enumerate().rev() {
        let end = tok.span.end as usize;
        let new_line = text
            .get(end..next_start)
            .is_some_and(|gap| gap.contains('\n'));
        if depth == 0 && new_line && !ends_open(&tok.kind) && !next_continues {
            return None;
        }
        match tok.kind {
            Token::RParen | Token::RBracket | Token::RBrace => depth += 1,
            Token::LBrace | Token::HashBrace if depth == 0 => return None,
            Token::LParen
            | Token::LBracket
            | Token::LBrace
            | Token::HashBrace
            | Token::HashBracket => depth = depth.saturating_sub(1),
            Token::Let if depth == 0 => {
                let Some(Tok {
                    kind: Token::Ident(name),
                    ..
                }) = before.get(i + 1)
                else {
                    return None;
                };
                let assigned = before[i + 1..].iter().any(|t| t.kind == Token::Eq);
                return assigned.then_some(*name);
            }
            _ => {}
        }
        next_start = tok.span.start as usize;
        next_continues = tok.kind.continues_a_line();
    }
    None
}
