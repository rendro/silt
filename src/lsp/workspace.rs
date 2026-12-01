//! Workspace-wide queries: references, rename targets and symbols.
#![allow(deprecated)] // SymbolInformation.deprecated field is LSP-required
//!
//! A name is found by what it means, not by how it is spelled. The
//! resolver leaves a [`Res`] on every node that names a definition, so a
//! reference to a function, a `let`, a type, a variant or a trait is a
//! node whose `Res` is that definition's [`DefId`]: `mk` of module `geo`
//! is found as `mk`, as `geo.mk` and as the item of `import geo.{ mk }`,
//! and a function `mk` of another module is not. A local binding (a
//! parameter, a `let` in a body, a pattern's binder) is found in its
//! document, by the binding a use resolves to. A record field is found
//! by its record type, which the checker knows at each place that names
//! it: `x` of `P` is not `x` of `Q`. The alias of `import m as a` is
//! found in its document: the import and each `a.` before a name.
//!
//! The modules searched are those the open documents' sessions have
//! checked, and the workspace files that import the module of the
//! definition, which are checked for the query. A definition is the same
//! in every session by where it is declared ([`DefKey`]).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use lsp_types::{Location, SymbolInformation, SymbolKind, Uri};

use crate::ast::{Decl, FnDecl, ImportTarget, PatternKind, Program, Selection, TypeBody, TypeDecl};
use crate::defs::{DefId, DefKind, ModuleId, Res};
use crate::intern::{Symbol, resolve as resolve_sym};
use crate::session::Session;
use crate::source::{SourceFile, Span};
use crate::types::Type;

use super::Server;
use super::ast_walk::written_general;
use super::conversions::span_to_range;
use super::local_bindings::nearest_local_binding_for;
use super::names::{DefUse, FieldUse, Names};
use super::project::{path_key, project_dir};
use super::state::{DefInfo, Document};

/// A definition, named the same way in every session.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub(super) enum DefKey {
    /// One of silt's own: the builtin definitions have the same ids in
    /// every session.
    Builtin(DefId),
    /// The definition whose name is declared at byte `start` of the file
    /// `path` (a path key).
    At {
        path: PathBuf,
        start: u32,
        name: Symbol,
    },
}

/// What the name under the cursor means.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum Target {
    /// Definitions: one, or the value and the type an import item names.
    Defs(Vec<DefKey>),
    /// The local binding of the document whose name starts at this byte
    /// (see `local_bindings.rs`).
    Local(usize),
    /// The method `name` of the trait `tr`: its declaration in the
    /// trait, its impls' methods, its calls (`Tr.name(..)`,
    /// `T.name(..)`).
    Method { tr: DefKey, name: Symbol },
    /// The field `name` of the record type `record`: its declaration,
    /// the literals, updates and patterns that name it, its reads.
    Field { record: DefKey, name: Symbol },
    /// The name `import m as name` of the open document gives a module,
    /// which the import writes at byte `at`: the import and each
    /// `name.` before a name of the module.
    Alias { at: u32, name: Symbol },
}

/// Whether byte `cursor` is in `span` or directly behind it.
fn holds(span: Span, cursor: usize) -> bool {
    span.start as usize <= cursor && cursor <= span.end as usize
}

/// Whether `program` imports a module of its project or of a
/// dependency.
fn imports_a_file(program: &Program) -> bool {
    program.decls.iter().any(|decl| match decl {
        Decl::Import(target, _) => !crate::module::is_builtin_module(&resolve_sym(target.module())),
        _ => false,
    })
}

/// The session-independent name of the definition `id` of `session`.
fn def_key(session: &Session, id: DefId) -> DefKey {
    let def = session.defs().get(id);
    if def.module.is_builtin() || !def.span.is_in_source() {
        return DefKey::Builtin(id);
    }
    DefKey::At {
        path: path_key(&session.graph().module(def.module).path),
        start: def.span.start,
        name: def.name,
    }
}

/// The definition of `session` that `key` names, if the session has its
/// module.
fn def_of_key(session: &Session, key: &DefKey) -> Option<DefId> {
    match key {
        DefKey::Builtin(id) => Some(*id),
        DefKey::At { path, start, name } => {
            let module = session
                .graph()
                .modules()
                .iter()
                .find(|m| path_key(&m.path) == *path)?;
            let defs = session.defs();
            defs.of_module(module.id).iter().copied().find(|id| {
                let def = defs.get(*id);
                def.span.start == *start && def.name == *name
            })
        }
    }
}

/// Whether byte `at` of the text of `program` lies in the recovery stub
/// of a function or method that failed to parse: its header was read,
/// its body was not.
fn in_recovery_stub(program: &Program, at: usize) -> bool {
    let stub_at = |f: &FnDecl| f.is_recovery_stub && holds(f.span, at);
    program.decls.iter().any(|decl| match decl {
        Decl::Fn(f) => stub_at(f),
        Decl::Trait(t) => t.methods.iter().any(stub_at),
        Decl::TraitImpl(ti) => ti.methods.iter().any(stub_at),
        _ => false,
    })
}

/// Where the record type `record` of `session` declares its field
/// `name`: the module and the span of the name.
fn field_declared(session: &Session, record: DefId, name: Symbol) -> Option<(ModuleId, Span)> {
    let def = session.defs().get(record);
    if def.module.is_builtin() || !def.span.is_in_source() {
        return None;
    }
    let analysis = session.module_analysis(def.module)?;
    analysis.ast.decls.iter().find_map(|decl| match decl {
        Decl::Type(td) if td.name_span == def.span => match &td.body {
            TypeBody::Record(fields) => (fields.iter())
                .find(|f| f.name == name)
                .map(|f| (def.module, f.name_span)),
            _ => None,
        },
        _ => None,
    })
}

/// The alias of an import of `program` at byte `cursor`, as the import
/// writes it (`sh` in `import shapes as sh`) or before a dot (`sh` in
/// `sh.area(s)`, in a type `sh.Pt`): its span there and the alias.
fn alias_at(program: &Program, names: &Names, cursor: usize) -> Option<(Span, Target)> {
    let aliases = || {
        program.decls.iter().filter_map(|decl| match decl {
            Decl::Import(ImportTarget::Alias(_, alias, span), _) => Some((*alias, *span)),
            _ => None,
        })
    };
    if let Some((name, span)) = aliases().find(|(_, span)| holds(*span, cursor)) {
        return Some((
            span,
            Target::Alias {
                at: span.start,
                name,
            },
        ));
    }
    let used = names.qualifiers.iter().find(|q| holds(q.span, cursor))?;
    let (name, at) = aliases().find(|(alias, _)| *alias == used.name)?;
    Some((used.span, Target::Alias { at: at.start, name }))
}

/// The method whose name a trait or an impl of `program` declares at
/// byte `at`: its span, its trait and its name.
fn method_declared_at(
    program: &Program,
    session: &Session,
    module: ModuleId,
    at: usize,
) -> Option<(Span, DefId, Symbol)> {
    program.decls.iter().find_map(|decl| {
        let (tr, methods) = match decl {
            Decl::TraitImpl(ti) => match ti.trait_res {
                Some(Res::Def(tr)) => (tr, &ti.methods),
                _ => return None,
            },
            Decl::Trait(t) => {
                let defs = session.defs();
                let tr = (defs.of_module(module).iter().copied())
                    .find(|id| defs.get(*id).span == t.name_span)?;
                (tr, &t.methods)
            }
            _ => return None,
        };
        let m = methods.iter().find(|m| holds(m.name_span, at))?;
        Some((m.name_span, tr, m.name))
    })
}

/// What a name under the cursor is, for hover.
pub(super) enum Named {
    /// A definition of a file, with what its module knows of it.
    Definition(DefInfo),
    /// A local binding.
    Local,
    /// Anything else: one of silt's own names, a field, no name at all.
    Other,
}

/// Every use of a definition in the checked modules of every session,
/// and the punned declarations, by project directory and module: what a
/// references or rename query walks the workspace for. It holds until
/// the next analysis.
pub(super) struct DefUses {
    projects: Vec<(PathBuf, Vec<ModuleUses>)>,
}

struct ModuleUses {
    module: ModuleId,
    /// The URI of the module's file.
    uri: Option<Uri>,
    uses: Vec<(Span, DefId)>,
    punned: Vec<Span>,
    fields: Vec<FieldUse>,
    unknown_reads: Vec<(Span, Symbol)>,
    unplaced: Vec<(Span, DefId, Symbol)>,
}

/// A place that names a target.
pub(super) struct Place {
    pub(super) location: Location,
    /// The name is a record field written without its value or pattern
    /// (`P { x }`): a rename writes the field out, `P { x: new }`.
    pub(super) punned: bool,
}

/// The 1-based line of byte `at` of `source`.
fn line_of(source: &SourceFile, at: u32) -> u32 {
    span_to_range(
        &Span {
            file: crate::source::FileId::default(),
            start: at,
            end: at,
        },
        source,
    )
    .start
    .line
        + 1
}

impl Server {
    /// The names of the open document `doc`, with its session and module.
    fn names_of<'a>(&'a self, doc: &'a Document) -> Option<(Names<'a>, &'a Session, ModuleId)> {
        let program = doc.program.as_ref()?;
        let module = doc.module.as_ref()?;
        let session = &self.projects.get(&module.project)?.session;
        Some((Names::of(program, session, module.id), session, module.id))
    }

    /// What the name at byte `cursor` of the open document `uri` means,
    /// with the span of the name as written there.
    pub(super) fn target_at(&self, uri: &Uri, cursor: usize) -> Option<(Span, Target)> {
        let doc = self.documents.get(uri)?;
        let (names, session, module) = self.names_of(doc)?;
        let here: Vec<&DefUse> = names
            .defs
            .iter()
            .filter(|used| holds(used.span, cursor))
            .collect();
        if let Some(first) = here.first() {
            let keys = here.iter().map(|used| def_key(session, used.id)).collect();
            return Some((first.span, Target::Defs(keys)));
        }
        // The name of a declaration of this module.
        let defs = session.defs();
        let declared = defs.of_module(module).iter().copied().find_map(|id| {
            let def = defs.get(id);
            (def.span.is_in_source() && holds(def.span, cursor))
                .then(|| (def.span, Target::Defs(vec![def_key(session, id)])))
        });
        if declared.is_some() {
            return declared;
        }
        // A method: at a call, or where a trait or an impl writes it.
        if let Some(used) = names.methods.iter().find(|m| holds(m.span, cursor)) {
            let tr = match used.selection {
                Selection::Impl { tr, .. }
                | Selection::Native { tr }
                | Selection::Dynamic { tr, .. } => tr,
                Selection::Field | Selection::FieldCall => return None,
            };
            let tr = def_key(session, tr.0);
            return Some((
                used.span,
                Target::Method {
                    tr,
                    name: used.name,
                },
            ));
        }
        if let Some((span, tr, name)) =
            method_declared_at(doc.program.as_ref()?, session, module, cursor)
        {
            let tr = def_key(session, tr);
            return Some((span, Target::Method { tr, name }));
        }
        // A field's name. One written without its value or pattern
        // (`P { x }`) is also the name of what it holds: the local, or
        // the definition, is what is meant there.
        let field = |punned: bool| {
            let used =
                (names.fields.iter()).find(|f| f.punned == punned && holds(f.span, cursor))?;
            let target = Target::Field {
                record: def_key(session, used.record),
                name: used.field,
            };
            Some((used.span, target))
        };
        if let Some(found) = field(false) {
            return Some(found);
        }
        if let Some(local) = names.locals.iter().find(|l| holds(l.span, cursor))
            && let Some(binding) = local.binding(&doc.locals)
        {
            return Some((local.span, Target::Local(binding)));
        }
        field(true).or_else(|| alias_at(doc.program.as_ref()?, &names, cursor))
    }

    /// What the name at byte `cursor` of the open document `uri` is: for
    /// a definition, its type and documentation as the module that
    /// declares it has them.
    pub(super) fn named_at(&self, uri: &Uri, cursor: usize) -> Named {
        let Some((_, target)) = self.target_at(uri, cursor) else {
            return Named::Other;
        };
        let keys = match target {
            Target::Local(_) => return Named::Local,
            Target::Method { .. } | Target::Field { .. } | Target::Alias { .. } => {
                return Named::Other;
            }
            Target::Defs(keys) => keys,
        };
        let info = keys.iter().find_map(|key| {
            let DefKey::At { name, .. } = key else {
                return None;
            };
            self.projects.values().find_map(|project| {
                let session = &project.session;
                let def = session.defs().get(def_of_key(session, key)?);
                let checked = session.module_analysis(def.module)?;
                // A variant is known under its own name, as its type is.
                super::definitions::with_signatures(
                    super::definitions::build_definitions(
                        &checked.ast,
                        Some(&checked.top_level),
                        &session.tables().record_fields(),
                    ),
                    &checked.signatures,
                )
                .remove(name)
            })
        });
        match info {
            Some(info) => Named::Definition(info),
            None => Named::Other,
        }
    }

    /// The type (or alias) that the name at byte `cursor` of the open
    /// document `uri` names (`P` in `p: P`), if it names one: a type of
    /// silt's own too (`Int`), which has no declaration in a file.
    pub(super) fn type_named_at(&self, uri: &Uri, cursor: usize) -> Option<crate::defs::TypeId> {
        let (_, Target::Defs(keys)) = self.target_at(uri, cursor)? else {
            return None;
        };
        let module = self.documents.get(uri)?.module.as_ref()?;
        let session = &self.projects.get(&module.project)?.session;
        keys.iter().find_map(|key| {
            let id = def_of_key(session, key)?;
            match session.defs().get(id).kind {
                DefKind::Type(ty) => Some(ty),
                DefKind::TypeAlias => Some(crate::defs::TypeId(id)),
                _ => None,
            }
        })
    }

    /// The type of what an item of an import of the open document `uri`
    /// names at byte `cursor` (`map` in `import list.{ map }`), as its
    /// definition has it: general in its type variables, which are
    /// written as letters (`Fn(List(a), Fn(a) -> b) -> List(b)`).
    pub(super) fn import_item_type_at(&self, uri: &Uri, cursor: usize) -> Option<Type> {
        let doc = self.documents.get(uri)?;
        let on_item = doc.program.as_ref()?.decls.iter().any(|decl| match decl {
            Decl::Import(ImportTarget::Items(_, items), _) => {
                items.iter().any(|(_, span)| holds(*span, cursor))
            }
            _ => false,
        });
        if !on_item {
            return None;
        }
        let (_, Target::Defs(keys)) = self.target_at(uri, cursor)? else {
            return None;
        };
        let module = doc.module.as_ref()?;
        let session = &self.projects.get(&module.project)?.session;
        keys.iter().find_map(|key| {
            let scheme = session.tables().scheme_of(def_of_key(session, key)?)?;
            Some(written_general(&scheme))
        })
    }

    /// The trait that the name at byte `cursor` of the open document
    /// `uri` names (`Display` in `where a: Display`, `json.Encode` in
    /// `trait json.Encode for P`), if it names one: one of silt's own
    /// too, which has no declaration in a file.
    pub(super) fn trait_named_at(&self, uri: &Uri, cursor: usize) -> Option<crate::defs::TraitId> {
        let (span, Target::Defs(keys)) = self.target_at(uri, cursor)? else {
            return None;
        };
        let doc = self.documents.get(uri)?;
        let module = doc.module.as_ref()?;
        let session = &self.projects.get(&module.project)?.session;
        // (The name written there is the trait's own: a method's name at
        // a call is the method, whatever it resolves through.)
        let written = doc.source.text.get(span.start as usize..span.end as usize);
        keys.iter().find_map(|key| {
            let def = session.defs().get(def_of_key(session, key)?);
            match def.kind {
                DefKind::Trait(tr) if written == Some(resolve_sym(def.name).as_str()) => Some(tr),
                _ => None,
            }
        })
    }

    /// The builtin definition the name at byte `cursor` of the open
    /// document `uri` means, as it is reached qualified: `io.NotFound`,
    /// `list.map`; a name of the prelude bare.
    pub(super) fn builtin_at(&self, uri: &Uri, cursor: usize) -> Option<String> {
        let (_, Target::Defs(keys)) = self.target_at(uri, cursor)? else {
            return None;
        };
        keys.iter().find_map(|key| {
            let DefKey::Builtin(id) = key else {
                return None;
            };
            let def = crate::typechecker::names::builtin_def(*id)?;
            Some(match def.module.builtin_name() {
                Some(module) => format!("{module}.{}", def.name),
                None => resolve_sym(def.name),
            })
        })
    }

    /// Why `target`, found in the document `uri`, cannot be renamed, if
    /// it cannot: it is one of silt's own names, or `self`.
    /// Whether `target` is a function declared at the top level of a
    /// module: the kind of definition whose name `main` and the `test_`
    /// prefixes give a meaning.
    pub(super) fn is_top_level_fn(&self, target: &Target) -> bool {
        let Target::Defs(keys) = target else {
            return false;
        };
        self.projects.values().any(|project| {
            let session = &project.session;
            keys.iter().any(|key| {
                def_of_key(session, key)
                    .is_some_and(|id| matches!(session.defs().get(id).kind, DefKind::Fn))
            })
        })
    }

    pub(super) fn not_renameable(&self, uri: &Uri, target: &Target) -> Option<String> {
        match target {
            Target::Defs(keys) => keys
                .iter()
                .any(|key| matches!(key, DefKey::Builtin(_)))
                .then(|| "is a builtin and cannot be renamed".to_string()),
            Target::Method { tr, .. } => matches!(tr, DefKey::Builtin(_))
                .then(|| "is a method of a builtin trait and cannot be renamed".to_string()),
            Target::Field { record, .. } => self.field_not_renameable(uri, record),
            Target::Alias { .. } => None,
            Target::Local(binding) => {
                let doc = self.documents.get(uri)?;
                let local = doc.locals.iter().find(|b| b.binding_offset == *binding)?;
                (resolve_sym(local.name) == "self").then(|| {
                    "is the receiver of a method and cannot be renamed: a method's first \
                     parameter is `self`"
                        .to_string()
                })
            }
        }
    }

    /// Every place that names `target`, which was found in the open
    /// document `uri`; with the declaration if `include_definition`.
    /// Sorted by file and position.
    pub(super) fn places_of(
        &mut self,
        uri: &Uri,
        target: &Target,
        include_definition: bool,
    ) -> Vec<Place> {
        let mut places = match target {
            Target::Local(binding) => self.local_places(uri, *binding, include_definition),
            Target::Method { tr, name } => {
                self.check_unopened(imports_a_file);
                (self
                    .method_places(tr, *name, include_definition)
                    .into_iter())
                .map(|(place, _)| place)
                .collect()
            }
            Target::Defs(keys) => {
                self.walk_if_needed();
                self.def_places(keys, include_definition)
            }
            Target::Field { record, name } => {
                self.walk_if_needed();
                self.field_places(record, *name, include_definition)
            }
            Target::Alias { at, name } => (self.alias_places(uri, *at, *name, include_definition))
                .into_iter()
                .map(|location| Place {
                    location,
                    punned: false,
                })
                .collect(),
        };
        let key = |p: &Place| {
            (
                p.location.uri.as_str().to_string(),
                p.location.range.start.line,
                p.location.range.start.character,
            )
        };
        places.sort_by_key(key);
        places.dedup_by(|a, b| a.location == b.location);
        places
    }

    /// Walk the workspace for the uses of definitions and fields, unless
    /// that was done since the last analysis.
    fn walk_if_needed(&mut self) {
        if self.def_uses.is_none() {
            self.check_unopened(imports_a_file);
            self.def_uses = Some(self.walk_def_uses());
        }
    }

    /// The locations of [`Server::places_of`].
    pub(super) fn references_to(
        &mut self,
        uri: &Uri,
        target: &Target,
        include_definition: bool,
    ) -> Vec<Location> {
        self.places_of(uri, target, include_definition)
            .into_iter()
            .map(|place| place.location)
            .collect()
    }

    /// The binders of the local binding `binding` of the document `uri`
    /// (one per alternative of an or-pattern), and the uses that resolve
    /// to it.
    fn local_places(&self, uri: &Uri, binding: usize, include_binders: bool) -> Vec<Place> {
        let Some(doc) = self.documents.get(uri) else {
            return Vec::new();
        };
        let Some((names, ..)) = self.names_of(doc) else {
            return Vec::new();
        };
        names
            .locals
            .iter()
            .filter(|l| include_binders || !l.binder)
            .filter(|l| l.binding(&doc.locals) == Some(binding))
            .map(|l| Place {
                location: Location::new(uri.clone(), span_to_range(&l.span, &doc.source)),
                punned: l.punned,
            })
            .collect()
    }

    /// Where `target` is declared: a local's binder in the document
    /// `uri` (the first alternative's, of an or-pattern), a definition's
    /// name in its file. Nothing for one of silt's own.
    pub(super) fn declarations_of(&self, uri: &Uri, target: &Target) -> Vec<Location> {
        match target {
            Target::Local(binding) => {
                let binder = self.documents.get(uri).and_then(|doc| {
                    let local = doc.locals.iter().find(|b| b.binding_offset == *binding)?;
                    Some(super::conversions::offsets_to_range(
                        &doc.source,
                        local.binding_offset,
                        local.binding_offset + local.binding_len,
                    ))
                });
                binder
                    .map(|range| Location::new(uri.clone(), range))
                    .into_iter()
                    .collect()
            }
            Target::Method { tr, name } => self
                .method_places(tr, *name, true)
                .into_iter()
                .filter(|(_, declaration)| *declaration)
                .map(|(place, _)| place.location)
                .collect(),
            Target::Field { record, name } => {
                let found = self.projects.values().find_map(|project| {
                    let session = &project.session;
                    let (module, span) =
                        field_declared(session, def_of_key(session, record)?, *name)?;
                    self.location_in(session, module, span)
                });
                found.into_iter().collect()
            }
            Target::Alias { at, name } => (self.alias_places(uri, *at, *name, true).into_iter())
                .filter(|location| {
                    (self.documents.get(uri)).is_some_and(|doc| {
                        super::conversions::position_to_offset(&doc.source, &location.range.start)
                            == *at as usize
                    })
                })
                .collect(),
            Target::Defs(keys) => {
                let mut locations: Vec<Location> = Vec::new();
                for key in keys {
                    let found = self.projects.values().find_map(|project| {
                        let session = &project.session;
                        let def = session.defs().get(def_of_key(session, key)?);
                        if def.module.is_builtin() || !def.span.is_in_source() {
                            return None;
                        }
                        self.location_in(session, def.module, def.span)
                    });
                    if let Some(location) = found
                        && !locations.contains(&location)
                    {
                        locations.push(location);
                    }
                }
                locations
            }
        }
    }

    /// `span` of the module `module` of `session` as a location.
    fn location_in(&self, session: &Session, module: ModuleId, span: Span) -> Option<Location> {
        let module = session.graph().module(module);
        let source = session.sources().get(module.file?)?;
        let uri = self.uri_for_path(&module.path)?;
        Some(Location::new(uri, span_to_range(&span, source)))
    }

    /// Every place that names the method `name` of the trait `tr` in
    /// the checked modules of every session: its calls, and with
    /// `include_definition` its declaration in the trait and the
    /// methods of its impls, each with whether it is a declaration.
    fn method_places(
        &self,
        tr: &DefKey,
        name: Symbol,
        include_definition: bool,
    ) -> Vec<(Place, bool)> {
        let mut places = Vec::new();
        for project in self.projects.values() {
            let session = &project.session;
            let Some(tr) = def_of_key(session, tr) else {
                continue;
            };
            let trait_def = session.defs().get(tr);
            for module in session.graph().modules() {
                let Some(analysis) = session.module_analysis(module.id) else {
                    continue;
                };
                let source = module.file.and_then(|file| session.sources().get(file));
                let (Some(uri), Some(source)) = (self.uri_for_path(&module.path), source) else {
                    continue;
                };
                let place = |span: Span, declaration: bool| {
                    let location = Location::new(uri.clone(), span_to_range(&span, source));
                    let place = Place {
                        location,
                        punned: false,
                    };
                    (place, declaration)
                };
                let names = Names::of(&analysis.ast, session, module.id);
                for used in names.methods.iter().filter(|m| m.name == name) {
                    let of = match used.selection {
                        Selection::Impl { tr, .. }
                        | Selection::Native { tr }
                        | Selection::Dynamic { tr, .. } => tr.0,
                        Selection::Field | Selection::FieldCall => continue,
                    };
                    if of == tr {
                        places.push(place(used.span, false));
                    }
                }
                if !include_definition {
                    continue;
                }
                for decl in &analysis.ast.decls {
                    let methods = match decl {
                        Decl::Trait(t)
                            if trait_def.module == module.id && t.name_span == trait_def.span =>
                        {
                            &t.methods
                        }
                        Decl::TraitImpl(ti) if ti.trait_res == Some(Res::Def(tr)) => &ti.methods,
                        _ => continue,
                    };
                    for m in methods.iter().filter(|m| m.name == name) {
                        places.push(place(m.name_span, true));
                    }
                }
            }
        }
        places
    }

    /// Why the fields of the record type `record`, found in the open
    /// document `uri`, cannot be renamed, if they cannot: the type is
    /// one of silt's own, or a type of another package (a dependency):
    /// its field is renamed from a file of that package.
    fn field_not_renameable(&self, uri: &Uri, record: &DefKey) -> Option<String> {
        if matches!(record, DefKey::Builtin(_)) {
            return Some("is a field of a builtin type and cannot be renamed".to_string());
        }
        let module = self.documents.get(uri)?.module.as_ref()?;
        let session = &self.projects.get(&module.project)?.session;
        let def = session.defs().get(def_of_key(session, record)?);
        let graph = session.graph();
        let home = graph.module(def.module);
        if home.package == graph.module(module.id).package {
            return None;
        }
        let (ty, package) = (resolve_sym(def.name), resolve_sym(home.package_name));
        // A fetched git dependency is kept as it was fetched: no file of
        // it is renamed in.
        let home_path = crate::source::canonical_path_lenient(&home.path);
        Some(match crate::git::is_in_cache(&home_path) {
            true => format!(
                "is a field of `{ty}`, a type of `{package}`, a git dependency that silt \
                 fetched and keeps as it was fetched: rename it in its repository"
            ),
            false => format!(
                "is a field of `{ty}`, a type of the package `{package}`: rename it in a file \
                 of that package"
            ),
        })
    }

    /// Every place in the checked modules of every session that names
    /// the field `name` of the record type `record`, from what the last
    /// walk found; with its declaration if `include_definition`.
    fn field_places(&self, record: &DefKey, name: Symbol, include_definition: bool) -> Vec<Place> {
        let mut places = Vec::new();
        let Some(def_uses) = &self.def_uses else {
            return places;
        };
        for (dir, modules) in &def_uses.projects {
            let Some(project) = self.projects.get(dir) else {
                continue;
            };
            let session = &project.session;
            let Some(record) = def_of_key(session, record) else {
                continue;
            };
            for module in modules {
                let source = session
                    .graph()
                    .module(module.module)
                    .file
                    .and_then(|file| session.sources().get(file));
                let (Some(uri), Some(source)) = (&module.uri, source) else {
                    continue;
                };
                let named = module.fields.iter().filter(|f| {
                    f.record == record && f.field == name && (include_definition || !f.declaration)
                });
                for used in named {
                    places.push(Place {
                        location: Location::new(uri.clone(), span_to_range(&used.span, source)),
                        punned: used.punned,
                    });
                }
            }
        }
        places
    }

    /// Why the field of the record type `record` cannot be called `new`:
    /// the type has a field of that name already. (A method is no
    /// rival: it is called through its trait, `Tr.m(p)`, never `p.m`.)
    fn field_clash(&self, record: &DefKey, new: Symbol) -> Option<String> {
        for project in self.projects.values() {
            let session = &project.session;
            let Some(id) = def_of_key(session, record) else {
                continue;
            };
            let ty = resolve_sym(session.defs().get(id).name);
            if field_declared(session, id, new).is_some() {
                return Some(format!("`{ty}` already has a field `{new}`"));
            }
        }
        None
    }

    /// The places of the open document `uri` that name the alias `name`
    /// that an import writes at byte `at`: each `name.` before a name,
    /// and with `include_declaration` the alias in the import.
    fn alias_places(
        &self,
        uri: &Uri,
        at: u32,
        name: Symbol,
        include_declaration: bool,
    ) -> Vec<Location> {
        let Some(doc) = self.documents.get(uri) else {
            return Vec::new();
        };
        let Some((names, ..)) = self.names_of(doc) else {
            return Vec::new();
        };
        let declared = doc.program.as_ref().and_then(|program| {
            program.decls.iter().find_map(|decl| match decl {
                Decl::Import(ImportTarget::Alias(_, alias, span), _)
                    if *alias == name && span.start == at =>
                {
                    Some(*span)
                }
                _ => None,
            })
        });
        let mut spans: Vec<Span> = (names.qualifiers.iter())
            .filter(|q| q.name == name)
            .map(|q| q.span)
            .chain(declared.filter(|_| include_declaration))
            .collect();
        spans.sort_by_key(|span| span.start);
        spans.dedup();
        spans
            .into_iter()
            .map(|span| Location::new(uri.clone(), span_to_range(&span, &doc.source)))
            .collect()
    }

    /// Why an alias of an import of the open document `uri` cannot be
    /// called `new`: `new` is the name of one of silt's own modules, or
    /// another import of the file names a module so.
    fn alias_clash(&self, uri: &Uri, new: Symbol) -> Option<String> {
        let name = resolve_sym(new);
        if crate::module::is_builtin_module(&name) {
            return Some(format!("`{name}` is the name of one of silt's own modules"));
        }
        let doc = self.documents.get(uri)?;
        let import = doc
            .program
            .as_ref()?
            .decls
            .iter()
            .find_map(|decl| match decl {
                Decl::Import(
                    ImportTarget::Module(module) | ImportTarget::Items(module, _),
                    span,
                ) if *module == new => Some(*span),
                Decl::Import(ImportTarget::Alias(_, alias, _), span) if *alias == new => {
                    Some(*span)
                }
                _ => None,
            })?;
        Some(format!(
            "`{name}` already names the module imported at line {}",
            line_of(&doc.source, import.start)
        ))
    }

    /// The declaration of the method whose name at a call holds byte
    /// `cursor` of the open document `uri`: the method of the impl the
    /// checker selected, when that impl writes it, else the trait's.
    pub(super) fn method_declaration_at(&self, uri: &Uri, cursor: usize) -> Option<Location> {
        let doc = self.documents.get(uri)?;
        let (names, session, _) = self.names_of(doc)?;
        let method = names.methods.iter().find(|m| holds(m.span, cursor))?;
        let (tr, ty) = match method.selection {
            Selection::Impl { tr, ty } => (tr, Some(ty)),
            Selection::Native { tr } | Selection::Dynamic { tr, .. } => (tr, None),
            Selection::Field | Selection::FieldCall => return None,
        };
        let named = |methods: &[FnDecl]| {
            methods
                .iter()
                .find(|m| m.name == method.name)
                .map(|m| m.name_span)
        };
        let mut of_trait = None;
        for module in session.graph().modules() {
            let Some(analysis) = session.module_analysis(module.id) else {
                continue;
            };
            for decl in &analysis.ast.decls {
                match decl {
                    Decl::TraitImpl(ti)
                        if ti.trait_res == Some(Res::Def(tr.0))
                            && ty.is_some_and(|ty| ti.target_res == Some(Res::Def(ty.0))) =>
                    {
                        if let Some(span) = named(&ti.methods) {
                            return self.location_in(session, module.id, span);
                        }
                    }
                    Decl::Trait(t)
                        if session.defs().get(tr.0).module == module.id
                            && t.name_span == session.defs().get(tr.0).span =>
                    {
                        of_trait = named(&t.methods).map(|span| (module.id, span));
                    }
                    _ => {}
                }
            }
        }
        let (module, span) = of_trait?;
        self.location_in(session, module, span)
    }

    /// The declaration of the type `id` in the session of the open
    /// document `doc`, with the module that declares it.
    fn type_decl_of(
        &self,
        doc: &Document,
        id: crate::defs::TypeId,
    ) -> Option<(&Session, ModuleId, &TypeDecl)> {
        let module = doc.module.as_ref()?;
        let session = &self.projects.get(&module.project)?.session;
        let def = session.defs().get(id.0);
        if def.module.is_builtin() || !def.span.is_in_source() {
            return None;
        }
        let analysis = session.module_analysis(def.module)?;
        analysis.ast.decls.iter().find_map(|decl| match decl {
            Decl::Type(td) if td.name_span == def.span => Some((session, def.module, td)),
            _ => None,
        })
    }

    /// Where the field `field` of the record type `id` is declared.
    pub(super) fn field_declaration(
        &self,
        doc: &Document,
        id: crate::defs::TypeId,
        field: Symbol,
    ) -> Option<Location> {
        // (Through an alias, the record it names.)
        let module = doc.module.as_ref()?;
        let session = &self.projects.get(&module.project)?.session;
        let id = crate::defs::TypeId(session.defs().through_alias(id.0));
        let (session, module, td) = self.type_decl_of(doc, id)?;
        let TypeBody::Record(fields) = &td.body else {
            return None;
        };
        let declared = fields.iter().find(|f| f.name == field)?;
        self.location_in(session, module, declared.name_span)
    }

    /// The field named at byte `cursor` of the open document `uri` (`x`
    /// in `Pt { x } ->`, in `P { x: 1 }`, in `p.x`): its declaration.
    pub(super) fn pattern_field_declaration_at(
        &self,
        uri: &Uri,
        cursor: usize,
    ) -> Option<Location> {
        let doc = self.documents.get(uri)?;
        let (names, ..) = self.names_of(doc)?;
        // (A field written alone in a literal or an update, `P { x }`,
        // is a use of what it holds: its definition is that.)
        let a_use = |span: Span| {
            names.locals.iter().any(|l| !l.binder && l.span == span)
                || names.defs.iter().any(|d| d.span == span)
        };
        let used = (names.fields.iter())
            .find(|f| holds(f.span, cursor) && !(f.punned && a_use(f.span)))?;
        self.field_declaration(doc, crate::defs::TypeId(used.record), used.field)
    }

    /// The declaration of the type `id` as it is written, for hover.
    pub(super) fn type_declaration_text(
        &self,
        doc: &Document,
        id: crate::defs::TypeId,
    ) -> Option<String> {
        let (session, module, td) = self.type_decl_of(doc, id)?;
        let source = session
            .sources()
            .get(session.graph().module(module).file?)?;
        let text = source
            .text
            .get(td.span.start as usize..td.span.end as usize)?;
        // Another module sees an opaque type without what is in it: its
        // header, `pub opaque type Email`.
        let outside = doc.module.as_ref().is_some_and(|m| m.id != module);
        if td.is_opaque && outside {
            let header = text.split_once('{').map_or(text, |(header, _)| header);
            return Some(header.trim_end().to_string());
        }
        Some(text.to_string())
    }

    /// The definition of the type `id` of the session of the open
    /// document `doc`, as a target.
    pub(super) fn type_target(&self, doc: &Document, id: crate::defs::TypeId) -> Option<Target> {
        let module = doc.module.as_ref()?;
        let session = &self.projects.get(&module.project)?.session;
        Some(Target::Defs(vec![def_key(session, id.0)]))
    }

    /// Check the workspace files that are not open and that `wanted`
    /// takes: such a file is only parsed until a query needs what its
    /// names mean. Which module an `import` names is the session's to
    /// say (a file of the package, a dependency's library), so every
    /// such file is checked; the query then finds what it looks for by
    /// what the names resolve to.
    fn check_unopened(&mut self, wanted: fn(&Program) -> bool) {
        let paths: Vec<PathBuf> = self
            .documents
            .values()
            .filter(|doc| !doc.open && doc.program.as_deref().is_some_and(wanted))
            .map(|doc| doc.path.clone())
            .collect();
        // A project of the workspace that has no open document gets a
        // session for the query; the next analysis drops it again.
        for path in paths {
            let dir = project_dir(&path);
            self.projects
                .entry(dir.clone())
                .or_insert_with(|| super::project::Project::new(&dir))
                .check_file(&path);
        }
    }

    /// The impls of the trait among `keys` in the checked modules of
    /// every session, in the order of their files. The first such query
    /// after an analysis checks the workspace files with an impl and
    /// keeps every impl it finds.
    pub(super) fn impls_of(&mut self, keys: &[DefKey]) -> Vec<Location> {
        if self.impls.is_none() {
            self.check_unopened(|program| {
                (program.decls.iter()).any(|decl| matches!(decl, Decl::TraitImpl(_)))
            });
            self.impls = Some(self.walk_impls());
        }
        let traits: HashMap<&PathBuf, HashSet<DefId>> = (self.projects.iter())
            .map(|(dir, project)| {
                let session = &project.session;
                (
                    dir,
                    keys.iter()
                        .filter_map(|key| def_of_key(session, key))
                        .collect(),
                )
            })
            .collect();
        let mut locations: Vec<Location> = (self.impls.iter().flatten())
            .filter(|(dir, tr, _)| traits.get(dir).is_some_and(|ids| ids.contains(tr)))
            .map(|(_, _, location)| location.clone())
            .collect();
        locations.sort_by_key(|l| {
            let start = l.range.start;
            (l.uri.as_str().to_string(), start.line, start.character)
        });
        locations.dedup();
        locations
    }

    /// Every impl of a trait in the checked modules of every session: the
    /// project's directory, the trait, where the impl is.
    fn walk_impls(&self) -> Vec<(PathBuf, DefId, Location)> {
        let uris = self.file_uris();
        let mut impls = Vec::new();
        for (dir, project) in &self.projects {
            let session = &project.session;
            for module in session.graph().modules() {
                let Some(analysis) = session.module_analysis(module.id) else {
                    continue;
                };
                let source = module.file.and_then(|file| session.sources().get(file));
                let uri = (uris.get(&path_key(&module.path)).map(|uri| (*uri).clone()))
                    .or_else(|| super::path_to_file_uri(&module.path));
                let (Some(uri), Some(source)) = (uri, source) else {
                    continue;
                };
                for decl in &analysis.ast.decls {
                    if let Decl::TraitImpl(ti) = decl
                        && let Some(Res::Def(tr)) = ti.trait_res
                    {
                        let location = Location::new(uri.clone(), span_to_range(&ti.span, source));
                        impls.push((dir.clone(), tr, location));
                    }
                }
            }
        }
        impls
    }

    /// The URI of each file the server has, an open document's first.
    fn file_uris(&self) -> HashMap<&PathBuf, &Uri> {
        let mut uris: HashMap<&PathBuf, &Uri> = HashMap::new();
        for (uri, doc) in self.documents.iter().filter(|(_, doc)| !doc.open) {
            uris.insert(&doc.key, uri);
        }
        for (uri, doc) in self.documents.iter().filter(|(_, doc)| doc.open) {
            uris.insert(&doc.key, uri);
        }
        uris
    }

    /// The uses of definitions in every checked module of every session.
    fn walk_def_uses(&self) -> DefUses {
        // Looked up once per module, not once per place.
        let uris = self.file_uris();
        let mut projects = Vec::new();
        for (dir, project) in &self.projects {
            let session = &project.session;
            let mut modules = Vec::new();
            for module in session.graph().modules() {
                let Some(analysis) = session.module_analysis(module.id) else {
                    continue;
                };
                let names = Names::of(&analysis.ast, session, module.id);
                modules.push(ModuleUses {
                    module: module.id,
                    uri: uris
                        .get(&path_key(&module.path))
                        .map(|uri| (*uri).clone())
                        .or_else(|| super::path_to_file_uri(&module.path)),
                    uses: names.defs.iter().map(|used| (used.span, used.id)).collect(),
                    punned: names.punned,
                    fields: names.fields,
                    unknown_reads: names.unknown_reads,
                    unplaced: names.unplaced,
                });
            }
            projects.push((dir.clone(), modules));
        }
        DefUses { projects }
    }

    /// Every place in the checked modules of every session that names
    /// one of `keys`, from what the last walk found.
    fn def_places(&self, keys: &[DefKey], include_definition: bool) -> Vec<Place> {
        let mut places = Vec::new();
        let Some(def_uses) = &self.def_uses else {
            return places;
        };
        for (dir, modules) in &def_uses.projects {
            let Some(project) = self.projects.get(dir) else {
                continue;
            };
            let session = &project.session;
            let ids: HashSet<DefId> = keys
                .iter()
                .filter_map(|key| def_of_key(session, key))
                .collect();
            if ids.is_empty() {
                continue;
            }
            for module in modules {
                let source = session
                    .graph()
                    .module(module.module)
                    .file
                    .and_then(|file| session.sources().get(file));
                let (Some(uri), Some(source)) = (&module.uri, source) else {
                    continue;
                };
                let place = |span: Span, punned: bool| Place {
                    location: Location::new(uri.clone(), span_to_range(&span, source)),
                    punned,
                };
                for (span, _) in module.uses.iter().filter(|(_, id)| ids.contains(id)) {
                    places.push(place(*span, module.punned.contains(span)));
                }
                if !include_definition {
                    continue;
                }
                for id in &ids {
                    let def = session.defs().get(*id);
                    if def.module == module.module && def.span.is_in_source() {
                        places.push(place(def.span, module.punned.contains(&def.span)));
                    }
                }
            }
        }
        places
    }

    /// Why a rename of `target`, found in the open document `uri`,
    /// cannot be the same program under another name: a file that it
    /// touches, or that could name the target, has a declaration that
    /// failed to parse (a recovery stub stands in for it, or nothing),
    /// so its names are unknown. The file and the place of its first
    /// error; `None` when every such file is whole.
    ///
    /// The files, for a definition: the document's own, its module and
    /// every checked module that imports it (a module that imports a
    /// broken one sees its names as unknown, too). A parameter or a
    /// local is used inside its declaration only: it is renamed
    /// whatever failed beside it, unless its own declaration is the
    /// recovery stub of one that failed (a parameter of a function
    /// whose body did not parse).
    pub(super) fn incomplete_for_rename(&mut self, uri: &Uri, target: &Target) -> Option<String> {
        // (The importers that are not open are checked for the query.)
        self.places_of(uri, target, true);
        let broken = |session: &Session, id: ModuleId| -> Option<String> {
            let module = session.graph().module(id);
            if !module.incomplete {
                return None;
            }
            let file = module
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let error = module.problems.first()?;
            let (line, col) = session
                .sources()
                .line_col((error.span.file, error.span.start));
            Some(format!(
                "{file} has a syntax error at {line}:{col} ({})",
                error.message
            ))
        };
        let doc = self.documents.get(uri)?;
        let own = self
            .checked(doc)
            .and_then(|(session, module)| broken(session, module));
        let keys = match target {
            Target::Local(binding) => {
                let in_stub = doc
                    .program
                    .as_ref()
                    .is_some_and(|program| in_recovery_stub(program, *binding));
                return own.filter(|_| in_stub);
            }
            Target::Method { tr, .. } | Target::Field { record: tr, .. } => {
                std::slice::from_ref(tr)
            }
            // (An alias is named in its own file only.)
            Target::Alias { .. } => return own,
            Target::Defs(keys) => keys,
        };
        if own.is_some() {
            return own;
        }
        for project in self.projects.values() {
            let session = &project.session;
            let homes: HashSet<ModuleId> = keys
                .iter()
                .filter_map(|key| def_of_key(session, key))
                .map(|id| session.defs().get(id).module)
                .collect();
            if homes.is_empty() {
                continue;
            }
            for module in session.graph().modules() {
                let names_it = homes.contains(&module.id)
                    || !session.graph().reach(module.id).is_disjoint(&homes);
                if names_it && let Some(broken) = broken(session, module.id) {
                    return Some(broken);
                }
            }
        }
        // (A file with an edit is one of those: it names the target.)
        None
    }

    /// Why the places of the field `name` of the record type `record`
    /// cannot all be known, if they cannot: a module that can see the
    /// type (its own, or one that imports it, also through others) was
    /// not checked, reads a field `name` of a value whose record type is
    /// not known (a type error there), or gives the field a value in a
    /// literal or an update where the name of the field was not found in
    /// the text. Such a place may be one of the field's; a rename that
    /// left it would break the program, so it is refused. Every other read has its record type from the checker
    /// and is found. Call after [`Server::places_of`] for the target.
    pub(super) fn field_places_unknown(&self, record: &DefKey, name: Symbol) -> Option<String> {
        let def_uses = self.def_uses.as_ref()?;
        for (dir, modules) in &def_uses.projects {
            let Some(project) = self.projects.get(dir) else {
                continue;
            };
            let session = &project.session;
            let Some(id) = def_of_key(session, record) else {
                continue;
            };
            let home = session.defs().get(id).module;
            let file_of = |m: ModuleId| {
                let path = &session.graph().module(m).path;
                (path.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            for module in session.graph().modules() {
                let sees_it = module.id == home || session.graph().reach(module.id).contains(&home);
                if !sees_it {
                    continue;
                }
                if session.module_analysis(module.id).is_none() {
                    return Some(format!(
                        "{} was not checked, and it can read this field",
                        file_of(module.id)
                    ));
                }
                let uses = (modules.iter()).find(|m| m.module == module.id);
                let unplaced = uses.map_or(&[][..], |m| &m.unplaced[..]);
                if let Some((span, ..)) =
                    (unplaced.iter()).find(|(_, of, field)| *of == id && *field == name)
                {
                    let (line, col) = session.sources().line_col((span.file, span.start));
                    return Some(format!(
                        "{}:{line}:{col} gives a field `{}` a value, and where the name of \
                         that field is written there was not found",
                        file_of(module.id),
                        resolve_sym(name)
                    ));
                }
                let reads = uses.map_or(&[][..], |m| &m.unknown_reads[..]);
                if let Some((span, _)) = reads.iter().find(|(_, read)| *read == name) {
                    let (line, col) = session.sources().line_col((span.file, span.start));
                    return Some(format!(
                        "{}:{line}:{col} reads a field `{}` of a value whose type is not known, \
                         which may be this field",
                        file_of(module.id),
                        resolve_sym(name)
                    ));
                }
            }
        }
        None
    }

    /// The places of the open document `uri` that name `target`, which
    /// was found in it, the declaration included: what a highlight
    /// shows. Nothing but this document is read.
    pub(super) fn places_in_document(&self, uri: &Uri, target: &Target) -> Vec<Location> {
        let keys = match target {
            Target::Local(binding) => {
                return self
                    .local_places(uri, *binding, true)
                    .into_iter()
                    .map(|place| place.location)
                    .collect();
            }
            Target::Method { tr, name } => {
                return (self.method_places(tr, *name, true).into_iter())
                    .map(|(place, _)| place.location)
                    .filter(|location| location.uri == *uri)
                    .collect();
            }
            Target::Alias { at, name } => return self.alias_places(uri, *at, *name, true),
            Target::Field { record, name } => {
                let Some(doc) = self.documents.get(uri) else {
                    return Vec::new();
                };
                let Some((names, session, _)) = self.names_of(doc) else {
                    return Vec::new();
                };
                let Some(record) = def_of_key(session, record) else {
                    return Vec::new();
                };
                let mut spans: Vec<Span> = (names.fields.iter())
                    .filter(|f| f.record == record && f.field == *name)
                    .map(|f| f.span)
                    .collect();
                spans.sort_by_key(|span| span.start);
                spans.dedup();
                return spans
                    .into_iter()
                    .map(|span| Location::new(uri.clone(), span_to_range(&span, &doc.source)))
                    .collect();
            }
            Target::Defs(keys) => keys,
        };
        let Some(doc) = self.documents.get(uri) else {
            return Vec::new();
        };
        let Some((names, session, module)) = self.names_of(doc) else {
            return Vec::new();
        };
        let ids: HashSet<DefId> = keys
            .iter()
            .filter_map(|key| def_of_key(session, key))
            .collect();
        let declared = ids.iter().filter_map(|id| {
            let def = session.defs().get(*id);
            (def.module == module && def.span.is_in_source()).then_some(def.span)
        });
        let mut spans: Vec<Span> = names
            .defs
            .iter()
            .filter(|used| ids.contains(&used.id))
            .map(|used| used.span)
            .chain(declared)
            .collect();
        spans.sort_by_key(|span| span.start);
        spans.dedup();
        spans
            .into_iter()
            .map(|span| Location::new(uri.clone(), span_to_range(&span, &doc.source)))
            .collect()
    }

    /// Why renaming `target`, found in the open document `uri`, to `new`
    /// would change what a name means, if it would: at a place that
    /// names the target, `new` already names something else (a local, a
    /// top-level name of that module, one of silt's own names), so the
    /// renamed name would be taken for that, or that for it.
    pub(super) fn rename_clash(&mut self, uri: &Uri, target: &Target, new: &str) -> Option<String> {
        let new_sym = crate::intern::intern(new);
        // A method is named only after its trait or type: what can clash
        // is another method of the trait.
        if let Target::Method { tr, .. } = target {
            let taken = self.projects.values().any(|project| {
                let session = &project.session;
                def_of_key(session, tr).is_some_and(|id| {
                    let def = session.defs().get(id);
                    session.module_analysis(def.module).is_some_and(|analysis| {
                        analysis.ast.decls.iter().any(|decl| match decl {
                            Decl::Trait(t) if t.name_span == def.span => {
                                t.methods.iter().any(|m| m.name == new_sym)
                            }
                            _ => false,
                        })
                    })
                })
            });
            return taken.then(|| format!("the trait already has a method `{new}`"));
        }
        if let Target::Field { record, .. } = target {
            return self.field_clash(record, new_sym);
        }
        if let Target::Alias { .. } = target
            && let Some(clash) = self.alias_clash(uri, new_sym)
        {
            return Some(clash);
        }
        let places = self.places_of(uri, target, true);
        // One of silt's own names, visible in every module: a builtin
        // function, type, trait or constructor of the prelude. (A type or
        // a constructor of a builtin module, `regex.Regex` or `io.Other`,
        // reserves no name: a program may declare its own; an import of
        // it by name is a top-level name, below.)
        let own = crate::module::builtin_free_function_names().contains(&new)
            || crate::types::builtins::is_prelude_name(new)
            || crate::defs::PRELUDE_TRAITS.contains(&new)
            || {
                let prelude = &crate::typechecker::names::builtins().1.prelude;
                prelude.values.contains_key(&new_sym) || prelude.types.contains_key(&new_sym)
            };
        if own {
            return Some(format!("`{new}` is one of silt's own names"));
        }
        // The module of each file, in the session that checked it.
        let mut modules: HashMap<PathBuf, (&Session, ModuleId)> = HashMap::new();
        for project in self.projects.values() {
            let session = &project.session;
            for module in session.graph().modules() {
                if session.module_analysis(module.id).is_some() {
                    modules.insert(path_key(&module.path), (session, module.id));
                }
            }
        }
        // The places are sorted by file: each file is looked at once.
        let mut top_level_of: Option<(&Uri, bool)> = None;
        for place in &places {
            let Some(doc) = self.documents.get(&place.location.uri) else {
                continue;
            };
            let file = || {
                doc.path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            };
            let at =
                super::conversions::position_to_offset(&doc.source, &place.location.range.start);
            if let Some(local) = nearest_local_binding_for(&doc.locals, new_sym, at) {
                return Some(format!(
                    "`{new}` is already a local name at {}:{} (bound at line {})",
                    file(),
                    place.location.range.start.line + 1,
                    line_of(&doc.source, local.binding_offset as u32)
                ));
            }
            // A top-level name of the module: a declaration, an import.
            let taken = match top_level_of {
                Some((uri, taken)) if *uri == place.location.uri => taken,
                _ => {
                    let taken = modules.get(&doc.key).is_some_and(|(session, module)| {
                        session.module_analysis(*module).is_some_and(|analysis| {
                            analysis.scope.values.contains_key(&new_sym)
                                || analysis.scope.types.contains_key(&new_sym)
                        })
                    });
                    top_level_of = Some((&place.location.uri, taken));
                    taken
                }
            };
            if taken {
                return Some(format!("`{new}` is already a top-level name of {}", file()));
            }
        }
        None
    }

    /// Where a rename of `target` to `new` would make an import bind
    /// `new` in a file that has a local named `new`: the local would
    /// hide the import, which the checker warns of. What and where that
    /// local is, in words.
    pub(super) fn hidden_import(
        &mut self,
        uri: &Uri,
        target: &Target,
        new: &str,
    ) -> Option<String> {
        let new_sym = crate::intern::intern(new);
        let places = self.places_of(uri, target, true);
        for place in &places {
            let Some(doc) = self.documents.get(&place.location.uri) else {
                continue;
            };
            let Some(program) = &doc.program else {
                continue;
            };
            let at =
                super::conversions::position_to_offset(&doc.source, &place.location.range.start);
            let imports_here = program.decls.iter().any(|decl| match decl {
                Decl::Import(ImportTarget::Items(_, items), _) => {
                    items.iter().any(|(_, span)| span.start as usize == at)
                }
                Decl::Import(ImportTarget::Alias(_, _, span), _) => span.start as usize == at,
                _ => false,
            });
            if !imports_here {
                continue;
            }
            if let Some(local) = (doc.locals.iter())
                .filter(|local| local.name == new_sym)
                .min_by_key(|local| local.binding_offset)
            {
                let file = doc
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                return Some(format!(
                    "`{new}` is a local name in {file} (bound at line {}), which would hide the \
                     import of `{new}` there",
                    line_of(&doc.source, local.binding_offset as u32)
                ));
            }
        }
        None
    }

    /// The workspace symbols whose name holds `query`, whatever the
    /// case; every symbol for an empty query. A document a session has
    /// checked gives its definitions; one that is only parsed, its
    /// declarations. Each is at its name.
    pub(super) fn workspace_symbols_matching(&self, query: &str) -> Vec<SymbolInformation> {
        let query = query.to_lowercase();
        let mut results = Vec::new();
        for (uri, doc) in &self.documents {
            let mut symbols = match self.checked(doc) {
                Some((session, module)) => checked_symbols(session, module, uri, &doc.source),
                None => match &doc.program {
                    Some(program) => parsed_symbols(program, uri, &doc.source),
                    None => Vec::new(),
                },
            };
            symbols
                .retain(|symbol| query.is_empty() || symbol.name.to_lowercase().contains(&query));
            results.extend(symbols);
        }
        results
    }

    /// The session that has checked the document `doc`, and its module
    /// there.
    fn checked(&self, doc: &Document) -> Option<(&Session, ModuleId)> {
        self.projects.values().find_map(|project| {
            let session = &project.session;
            let module = session
                .graph()
                .modules()
                .iter()
                .find(|m| path_key(&m.path) == doc.key)?;
            // The text the session checked is the document's.
            let same_text = module
                .file
                .and_then(|file| session.sources().get(file))
                .is_some_and(|source| source.text == doc.source.text);
            (same_text && session.module_analysis(module.id).is_some())
                .then_some((session, module.id))
        })
    }
}

fn symbol(
    name: Symbol,
    kind: SymbolKind,
    span: Span,
    container: Option<Symbol>,
    uri: &Uri,
    source: &SourceFile,
) -> SymbolInformation {
    SymbolInformation {
        name: resolve_sym(name),
        kind,
        tags: None,
        deprecated: None,
        location: Location::new(uri.clone(), span_to_range(&span, source)),
        container_name: container.map(resolve_sym),
    }
}

/// The definitions of the checked module `module`, in the order they
/// were declared.
fn checked_symbols(
    session: &Session,
    module: ModuleId,
    uri: &Uri,
    source: &SourceFile,
) -> Vec<SymbolInformation> {
    let defs = session.defs();
    let mut ids: Vec<DefId> = defs.of_module(module).to_vec();
    ids.sort_by_key(|id| defs.get(*id).span.start);
    ids.into_iter()
        .filter_map(|id| {
            let def = defs.get(id);
            let (kind, container) = match def.kind {
                DefKind::Fn => (SymbolKind::FUNCTION, None),
                DefKind::Let => (SymbolKind::CONSTANT, None),
                // An alias is no type of its own.
                DefKind::TypeAlias => (SymbolKind::TYPE_PARAMETER, None),
                DefKind::Type(_) if defs.variants(id).is_empty() => (SymbolKind::STRUCT, None),
                DefKind::Type(_) => (SymbolKind::ENUM, None),
                DefKind::Variant { ty, .. } => (SymbolKind::ENUM_MEMBER, Some(defs.get(ty.0).name)),
                DefKind::Trait(_) => (SymbolKind::INTERFACE, None),
                DefKind::Host => return None,
            };
            def.span
                .is_in_source()
                .then(|| symbol(def.name, kind, def.span, container, uri, source))
        })
        .collect()
}

/// The declarations of a module that is only parsed.
fn parsed_symbols(program: &Program, uri: &Uri, source: &SourceFile) -> Vec<SymbolInformation> {
    let mut out = Vec::new();
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) => out.push(symbol(
                f.name,
                SymbolKind::FUNCTION,
                f.name_span,
                None,
                uri,
                source,
            )),
            Decl::Let { pattern, .. } => {
                if let PatternKind::Ident(name) = &pattern.kind {
                    out.push(symbol(
                        *name,
                        SymbolKind::CONSTANT,
                        pattern.span,
                        None,
                        uri,
                        source,
                    ));
                }
            }
            Decl::Type(t) => type_symbols(t, uri, source, &mut out),
            Decl::Trait(t) => out.push(symbol(
                t.name,
                SymbolKind::INTERFACE,
                t.name_span,
                None,
                uri,
                source,
            )),
            Decl::TraitImpl(_) | Decl::Import(..) => {}
        }
    }
    out
}

fn type_symbols(t: &TypeDecl, uri: &Uri, source: &SourceFile, out: &mut Vec<SymbolInformation>) {
    let kind = match &t.body {
        TypeBody::Enum(_) => SymbolKind::ENUM,
        TypeBody::Record(_) => SymbolKind::STRUCT,
        TypeBody::Alias(_) => SymbolKind::TYPE_PARAMETER,
    };
    out.push(symbol(t.name, kind, t.name_span, None, uri, source));
    if let TypeBody::Enum(variants) = &t.body {
        for v in variants {
            out.push(symbol(
                v.name,
                SymbolKind::ENUM_MEMBER,
                v.name_span,
                Some(t.name),
                uri,
                source,
            ));
        }
    }
}
