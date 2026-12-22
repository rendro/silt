//! The session's view of an open document's module and of the modules it
//! imports, for the features that cross files: definition, hover and
//! signature help on `m.f` and on an item of `import m.{ f }`.

use std::collections::HashMap;
use std::path::Path;

use lsp_types::{CompletionItemKind, Uri};

use crate::ast::{Decl, ImportTarget, Program};
use crate::defs::{DefKind, ModuleId, Vis};
use crate::intern::Symbol;
use crate::lexer::{Tok, Token};
use crate::session::{ImportResolution, ModuleAnalysis, Session};
use crate::typechecker::names::Binding;
use crate::types::{Type, TypeRef};

use super::Server;
use super::definitions::build_definitions;
use super::local_bindings::nearest_local_binding_for;
use super::project::path_key;
use super::state::{DefInfo, Document};

/// An imported module, as the session has it.
pub(super) struct ModuleView {
    /// The module's name, as `import` names it (not an alias).
    pub(super) name: Symbol,
    pub(super) uri: Uri,
    /// Its top-level definitions, with the checker's types.
    pub(super) definitions: HashMap<Symbol, DefInfo>,
    /// What it exports, as the resolver has it, in declaration order,
    /// each with its kind of completion item.
    pub(super) members: Vec<(Symbol, CompletionItemKind)>,
}

/// The members module `id` of `session` exports (`analysis` is its
/// check), in declaration order: its `pub` functions, `let` binders,
/// types and traits, and the variants of its `pub` enums but an opaque
/// type's (another module cannot build its values).
fn members(
    session: &crate::session::Session,
    analysis: &ModuleAnalysis,
) -> Vec<(Symbol, CompletionItemKind)> {
    let defs = session.defs();
    let exports = &analysis.scope.exports;
    let mut out: Vec<(u32, Symbol, CompletionItemKind)> = (exports.values.iter())
        .chain(&exports.types)
        .filter_map(|(name, binding)| {
            let id = match binding {
                Binding::Def(id) => *id,
                Binding::Ambiguous(ids) => *ids.first()?,
                Binding::Module(_) | Binding::Poisoned => return None,
            };
            let def = defs.get(id);
            if let DefKind::Variant { ty, .. } = def.kind
                && defs.get(ty.0).vis == Vis::Opaque
            {
                return None;
            }
            let kind = Server::binding_kind(Some(defs), &Binding::Def(id))?;
            Some((def.span.start, *name, kind))
        })
        .collect();
    out.sort_by_key(|(at, ..)| *at);
    out.into_iter()
        .map(|(_, name, kind)| (name, kind))
        .collect()
}

/// The members the declarations of `program`, a module that was not
/// checked, export, in declaration order: what [`members`] gives a
/// checked one, read from the declarations as they parsed.
fn declared_members(program: &Program) -> Vec<(Symbol, CompletionItemKind)> {
    let mut out = Vec::new();
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) if f.is_pub => out.push((f.name, CompletionItemKind::FUNCTION)),
            Decl::Let {
                pattern,
                is_pub: true,
                ..
            } => out.extend(
                (pattern.binder_names().into_iter()).map(|n| (n, CompletionItemKind::VARIABLE)),
            ),
            Decl::Type(t) if t.is_pub => {
                out.push((t.name, CompletionItemKind::CLASS));
                // (Another module cannot build an opaque type's values.)
                if let crate::ast::TypeBody::Enum(variants) = &t.body
                    && !t.is_opaque
                {
                    out.extend(
                        (variants.iter()).map(|v| (v.name, CompletionItemKind::CONSTRUCTOR)),
                    );
                }
            }
            Decl::Trait(t) if t.is_pub => out.push((t.name, CompletionItemKind::INTERFACE)),
            _ => {}
        }
    }
    out
}

impl Server {
    /// The session's analysis of the open document `doc`'s module.
    pub(super) fn checked_module(&self, doc: &Document) -> Option<&ModuleAnalysis> {
        let (session, module) = self.session_of(doc)?;
        session.module_analysis(module)
    }

    /// Whether the open document `doc` was not checked: its project's
    /// packages cannot be resolved (a `silt.toml` has errors), so what
    /// the checker left in it has no types to show.
    pub(super) fn unchecked(&self, doc: &Document) -> bool {
        (doc.module.as_ref())
            .and_then(|m| self.projects.get(&m.project))
            .is_some_and(|project| project.session.packages_failed())
    }

    /// The session of the open document `doc`'s project, and the
    /// document's module there.
    pub(super) fn session_of(&self, doc: &Document) -> Option<(&Session, ModuleId)> {
        let module = doc.module.as_ref()?;
        Some((&self.projects.get(&module.project)?.session, module.id))
    }

    /// `ty` as the open document `doc` writes it, as the checker's
    /// messages and the REPL's `:type` write it: a type of another module
    /// with its module, by the name the document gives the module
    /// (`errs.AppError` under `import da as errs`, `regex.Regex`); a type
    /// no import here can reach described, as they describe it (`InErr of
    /// package inner`); a prelude type and the document's own by its name
    /// (`Session::written_type_name`).
    pub(super) fn written_here(&self, doc: &Document, ty: &Type) -> Type {
        let Some((session, here)) = self.session_of(doc) else {
            return ty.clone();
        };
        crate::types::map_refs(ty, &|r: TypeRef| match session.written_type_name(here, r) {
            Some(name) => TypeRef {
                id: r.id,
                name: crate::intern::intern(&name),
            },
            None => r,
        })
    }

    /// The trait `t` as the open document `doc` writes it, as the
    /// checker's messages write it (`Session::written_trait_name`).
    pub(super) fn written_trait_here(&self, doc: &Document, t: crate::types::TraitKey) -> String {
        match self.session_of(doc) {
            Some((session, here)) => session.written_trait_name(here, t),
            None => t.name.to_string(),
        }
    }

    /// The signature `s` as the open document `doc` writes it, the
    /// function called `name` (`fn m.f`): its types by
    /// [`Server::written_here`], its bounds' traits by
    /// [`Server::written_trait_here`]; a `()` result only with `unit`.
    pub(super) fn written_signature(
        &self,
        doc: &Document,
        s: &crate::typechecker::Signature,
        name: &str,
        unit: bool,
    ) -> (String, Vec<[u32; 2]>) {
        s.written(
            name,
            unit,
            &|t| self.written_here(doc, t).to_string(),
            &|t| self.written_trait_here(doc, t),
        )
    }

    /// The type of the top-level `let` that binds `name` in the open
    /// document `doc`, with its bounds, as `doc` writes it.
    pub(super) fn let_scheme(&self, doc: &Document, name: &str) -> Option<String> {
        let (session, here) = self.session_of(doc)?;
        let scope = &session.module_analysis(here)?.scope;
        let Some(Binding::Def(id)) = scope.values.get(&crate::intern::intern(name)) else {
            return None;
        };
        if session.defs().get(*id).kind != DefKind::Let {
            return None;
        }
        Some(crate::typechecker::written_scheme(
            &session.def_scheme(*id)?,
            &|t| self.written_here(doc, t).to_string(),
            &|t| self.written_trait_here(doc, t),
        ))
    }

    /// The module the name `name` stands for in the open document `doc`:
    /// the one `import name` imports, or `import m as name` (of two
    /// that bind the name, the one the checker binds: the first in the
    /// one order of imports).
    pub(super) fn imported_module(&self, doc: &Document, name: Symbol) -> Option<ModuleView> {
        let program = doc.program.as_ref()?;
        let module_name = crate::ast::imports_in_order(&program.decls)
            .into_iter()
            .find_map(|decl| match decl {
                Decl::Import(ImportTarget::Alias(module, alias, _), _) if *alias == name => {
                    Some(*module)
                }
                _ => None,
            })
            .unwrap_or(name);
        self.module_view(doc, module_name)
    }

    /// The hover of a module of the program as the open document `doc`
    /// imports it: its name, and its file, or for a module of a
    /// dependency where the dependency comes from, as `silt.lock` has it.
    pub(super) fn module_hover(&self, doc: &Document, view: &ModuleView) -> String {
        let place = self.dependency_source(doc, view).unwrap_or_else(|| {
            let path = view.uri.path();
            path.as_str()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string()
        });
        format!(
            "```silt\nmodule {}\n```\n\n{place}",
            crate::intern::resolve(view.name)
        )
    }

    /// Where the package of the module `view` comes from, when it is a
    /// dependency of the package of the open document `doc`: its path,
    /// or its repository, the tag, branch or commit asked for and the
    /// commit `silt.lock` pins, in words.
    fn dependency_source(&self, doc: &Document, view: &ModuleView) -> Option<String> {
        use crate::lockfile::{LockedSource, Lockfile};
        let (session, module) = self.session_of(doc)?;
        let graph = session.graph();
        let key = super::project::path_key(&super::diagnostics::uri_to_path(&view.uri));
        let home = (graph.modules().iter()).find(|m| super::project::path_key(&m.path) == key)?;
        if home.package == graph.module(module).package {
            return None;
        }
        let package = crate::intern::resolve(home.package_name);
        let dir = super::project::project_dir(&doc.path);
        let mut sources = crate::source::SourceMap::new();
        let lock = Lockfile::load(&dir.join("silt.lock"), &mut sources).ok()??;
        let locked = lock.packages.iter().find(|p| p.name == package)?;
        Some(match &locked.source {
            LockedSource::Local => return None,
            LockedSource::Path { path } => format!(
                "of `{package}`, a path dependency at {}",
                crate::source::shown_path(path)
            ),
            LockedSource::Git {
                url,
                ref_spec,
                resolved_sha,
                ..
            } => {
                let asked = match ref_spec {
                    crate::git::GitRef::Tag(tag) => format!("tag {tag}"),
                    crate::git::GitRef::Branch(branch) => format!("branch {branch}"),
                    crate::git::GitRef::Rev(rev) => format!("rev {rev}"),
                };
                let short = resolved_sha.get(..7).unwrap_or(resolved_sha);
                format!(
                    "of `{package}`, a git dependency: {}, {asked} (commit {short})",
                    crate::git::escape_for_display(url)
                )
            }
        })
    }

    /// The hover of the module an import of the open document `doc`
    /// names at byte `cursor` (`list` in `import list`, `time` and `t`
    /// in `import time as t`): a module of the program as
    /// `module_hover` shows it, one of silt's own as
    /// `builtin_module_hover` does.
    pub(super) fn imported_module_hover(&self, doc: &Document, cursor: usize) -> Option<String> {
        let module = import_module_at(doc, cursor, true)?;
        if let Some(view) = self.module_view(doc, module) {
            return Some(self.module_hover(doc, &view));
        }
        builtin_module_hover(module)
    }

    /// The hover of the builtin module the name `name` stands for in the
    /// open document `doc`, as the checker binds it: the one `import
    /// name` imports, or `import m as name` (of two, the first in the
    /// one order of imports).
    pub(super) fn imported_builtin_module_hover(
        &self,
        doc: &Document,
        name: Symbol,
    ) -> Option<String> {
        let program = doc.program.as_ref()?;
        let module = crate::ast::imports_in_order(&program.decls)
            .into_iter()
            .find_map(|decl| match decl {
                Decl::Import(ImportTarget::Alias(module, alias, _), _) if *alias == name => {
                    Some(*module)
                }
                Decl::Import(ImportTarget::Module(module), _) if *module == name => Some(*module),
                _ => None,
            })?;
        builtin_module_hover(module)
    }

    /// The module that binds `name` bare in the open document `doc`
    /// through `import m.{ name }` (of two, the first in the one order
    /// of imports, as the checker binds it).
    pub(super) fn item_module(&self, doc: &Document, name: Symbol) -> Option<ModuleView> {
        let program = doc.program.as_ref()?;
        let imports = crate::ast::imports_in_order(&program.decls);
        let module_name = imports.into_iter().find_map(|decl| match decl {
            Decl::Import(ImportTarget::Items(module, items), _)
                if items.iter().any(|(item, _)| *item == name) =>
            {
                Some(*module)
            }
            _ => None,
        })?;
        self.module_view(doc, module_name)
    }

    /// The file of the module an import of the open document `doc`
    /// names at byte `cursor` (`geometry` in `import geometry`, in
    /// `import geometry as g`, in `import geometry.{ area }`): none for
    /// one of silt's own modules, which has no file.
    pub(super) fn imported_module_file_at(&self, doc: &Document, cursor: usize) -> Option<Uri> {
        let module = import_module_at(doc, cursor, false)?;
        Some(self.module_view(doc, module)?.uri)
    }

    /// The module the import of `module_name` in `doc` resolves to.
    fn module_view(&self, doc: &Document, module_name: Symbol) -> Option<ModuleView> {
        let (session, module) = self.session_of(doc)?;
        let graph = session.graph();
        let target =
            graph
                .module(module)
                .imports
                .iter()
                .find_map(|import| match import.resolution {
                    ImportResolution::Module(id) if import.name == module_name => Some(id),
                    _ => None,
                })?;
        let target_module = graph.module(target);
        target_module.file?;
        // (A module that is not checked, being imported while it has a
        // syntax error or an impl refused at its header, offers what its
        // text declares, as far as it parses.)
        let (definitions, members) = match session.module_analysis(target) {
            Some(checked) => (
                super::definitions::with_signatures(
                    build_definitions(&checked.ast, Some(&checked.top_level)),
                    session,
                    target,
                ),
                members(session, checked),
            ),
            None => {
                let ast = target_module.ast.as_ref()?;
                (build_definitions(ast, None), declared_members(ast))
            }
        };
        Some(ModuleView {
            name: module_name,
            uri: self.uri_for_path(&target_module.path)?,
            definitions,
            members,
        })
    }

    /// The URI of the file at `path`: the open document's when one names
    /// it, else an indexed one's.
    pub(super) fn uri_for_path(&self, path: &Path) -> Option<Uri> {
        let key = path_key(path);
        let named = |doc: &Document| doc.path == path || doc.key == key;
        let found = |open: bool| {
            self.documents
                .iter()
                .find(|(_, doc)| doc.open == open && named(doc))
                .map(|(uri, _)| uri.clone())
        };
        found(true)
            .or_else(|| found(false))
            .or_else(|| super::path_to_file_uri(path))
    }
}

/// The module an import of the open document `doc` names at byte
/// `cursor`: where the import writes the module's name, and with
/// `alias` where it writes its alias (`t` in `import time as t`).
fn import_module_at(doc: &Document, cursor: usize, alias: bool) -> Option<Symbol> {
    let program = doc.program.as_ref()?;
    let text = &doc.source.text;
    program.decls.iter().find_map(|decl| {
        let Decl::Import(target, span) = decl else {
            return None;
        };
        let module = target.module();
        let rest = text
            .get(span.start as usize..span.end as usize)?
            .strip_prefix("import")?;
        let start = span.start as usize + "import".len() + rest.len() - rest.trim_start().len();
        let end = start + crate::intern::resolve(module).len();
        // (Directly behind a name is on it, as for every other name.)
        let written_alias = match target {
            ImportTarget::Alias(_, _, at) if alias => Some(at.start as usize..=at.end as usize),
            _ => None,
        };
        ((start..=end).contains(&cursor) || written_alias.is_some_and(|at| at.contains(&cursor)))
            .then_some(module)
    })
}

/// The hover of silt's own module `module`, if its feature is built: its
/// name and the sentence that opens its reference page.
fn builtin_module_hover(module: Symbol) -> Option<String> {
    let name = crate::intern::resolve(module);
    let about = crate::builtins::registry::docs::module_docs().get(name.as_str())?;
    Some(format!("```silt\nmodule {name}\n```\n\n{about}"))
}

/// The `(module, member)` of the qualified access `module.member` whose
/// member name holds `cursor`, when its receiver is a plain identifier.
pub(super) fn qualified_access_at(program: &Program, cursor: usize) -> Option<(Symbol, Symbol)> {
    find_qualified_access(program, cursor, |_, member| member.contains(&cursor))
}

/// The name before a dot at byte `cursor` of the open document `doc`
/// that names a module, if one does (`geo` in `geo.mk`, `json` in
/// `json.Encode`): in an expression, a receiver that is no local of
/// that name; in a type or a pattern, a qualifier, which is a module
/// whatever local is spelled like it.
pub(super) fn module_qualifier_at(doc: &Document, cursor: usize) -> Option<Symbol> {
    match qualifier_at(doc.program.as_ref()?, cursor) {
        Some(name) => Some(name)
            .filter(|name| nearest_local_binding_for(&doc.locals, *name, cursor).is_none()),
        None => type_qualifier_at(doc.tokens(), cursor),
    }
}

/// The name before a dot at byte `cursor` when a capitalised name
/// follows the dot, as the lexer reads `tokens`: the module of a
/// qualified type name written in an annotation (`helpers` in `q:
/// helpers.PtA`), which is no expression. Not in a string or a comment,
/// which are no names, and not on the dot.
fn type_qualifier_at(tokens: &[Tok], cursor: usize) -> Option<Symbol> {
    let at = tokens
        .iter()
        .position(|tok| (tok.span.start as usize..tok.span.end as usize).contains(&cursor))?;
    match tokens.get(at..at + 3)? {
        [
            Tok {
                kind: Token::Ident(module),
                ..
            },
            Tok {
                kind: Token::Dot, ..
            },
            Tok {
                kind: Token::Ident(name),
                ..
            },
        ] if crate::intern::resolve(*name).starts_with(|c: char| c.is_ascii_uppercase()) => {
            Some(*module)
        }
        _ => None,
    }
}

/// The receiver `module` of a qualified access `module.member` whose
/// receiver holds `cursor`, when it is a plain identifier.
fn qualifier_at(program: &Program, cursor: usize) -> Option<Symbol> {
    find_qualified_access(program, cursor, |receiver, _| receiver.contains(&cursor)).map(|(m, _)| m)
}

/// The `(receiver, member)` of the deepest qualified access
/// `name.member` (a plain identifier before the dot) at byte `cursor`
/// for which `hit` accepts the byte ranges of the receiver and of the
/// member name.
fn find_qualified_access(
    program: &Program,
    cursor: usize,
    hit: impl Fn(std::ops::Range<usize>, std::ops::Range<usize>) -> bool,
) -> Option<(Symbol, Symbol)> {
    use crate::ast::ExprKind;
    let range = |span: crate::source::Span| span.start as usize..span.end as usize;
    (super::ast_walk::exprs_at(program, cursor).into_iter().rev()).find_map(|expr| {
        match &expr.kind {
            ExprKind::FieldAccess(receiver, field, field_span) => match receiver.kind {
                ExprKind::Ident(module) if hit(range(receiver.span), range(*field_span)) => {
                    Some((module, *field))
                }
                _ => None,
            },
            _ => None,
        }
    })
}
