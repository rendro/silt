//! Document analysis and diagnostics publishing.
//!
//! `didOpen` and `didChange` store the new text and schedule an analysis
//! ([`DEBOUNCE`] later, or before the next request, whichever comes
//! first). The analysis gives every open document to its project's
//! session as an overlay, analyses each open document as an entry, and
//! publishes the diagnostics of every file of the analysed graphs whose
//! diagnostics changed: an imported module's errors appear in the
//! imported file, and a file that no longer has any is cleared.
//!
//! The features read what the analysis leaves in each open [`Document`]:
//! the session's checked module (the AST with its types), its top-level
//! definitions and its local bindings.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lsp_server::Message;
use lsp_types::notification::{Notification as _, PublishDiagnostics};
use lsp_types::{Diagnostic, DiagnosticSeverity, Position, PublishDiagnosticsParams, Range, Uri};

use crate::defs::ModuleId;
use crate::diagnostic::Phase;
use crate::session::parse_text;
use crate::source::{FileId, SourceFile, SourceMap, SourceName};

use super::Server;
use super::definitions::build_definitions;
use super::fields::RecordFields;
use super::local_bindings::collect_local_bindings;
use super::panic_message;
use super::project::{Project, path_key, project_dir};
use super::state::{Document, ModuleRef};

/// How long after an edit the analysis runs, so that a burst of edits is
/// analysed once.
pub(super) const DEBOUNCE: Duration = Duration::from_millis(150);

/// The one diagnostic published for a document whose analysis panicked.
fn analysis_failed_diagnostic() -> Diagnostic {
    Diagnostic {
        range: Range::new(Position::new(0, 0), Position::new(0, 1)),
        severity: Some(DiagnosticSeverity::ERROR),
        message: "internal error: silt could not analyse this file. Diagnostics, hover and \
                  navigation are unavailable for it until the next edit. Please report this \
                  as a bug."
            .to_string(),
        ..Diagnostic::default()
    }
}

/// Where the package errors of a project are: the file a note on its
/// open documents names.
enum Broken {
    /// The project's own `silt.toml`.
    Manifest,
    /// The project's `silt.lock`, when its `silt.toml` has none.
    Lock,
    /// The manifest of a dependency, as a note names it, when the
    /// project's own files have none.
    Dependency(String),
}

/// The note published on an open document of a project whose packages
/// cannot be resolved: the errors are in a `silt.toml` or the project's
/// `silt.lock` (`broken`), and the document's imports cannot be resolved
/// until they are fixed.
fn broken_manifest_note(broken: &Broken) -> Diagnostic {
    let message = match broken {
        Broken::Manifest => {
            "this file is not checked: the project's silt.toml has errors (see silt.toml)"
                .to_string()
        }
        Broken::Lock => {
            "this file is not checked: silt.lock has errors (see silt.lock)".to_string()
        }
        Broken::Dependency(manifest) => format!(
            "this file is not checked: the silt.toml of a dependency has errors (see {manifest})"
        ),
    };
    Diagnostic {
        range: Range::new(Position::new(0, 0), Position::new(0, 0)),
        severity: Some(DiagnosticSeverity::INFORMATION),
        source: Some("silt".to_string()),
        message,
        ..Diagnostic::default()
    }
}

/// Where the package errors `found` of the project in `dir` are: its own
/// `silt.toml`, else its `silt.lock`, else the manifest of a dependency
/// (inside the project as a path relative to it, written with `/`).
fn where_broken(
    dir: &std::path::Path,
    sources: &SourceMap,
    found: &[crate::diagnostic::Diagnostic],
) -> Broken {
    let (own, lock) = (
        path_key(&dir.join("silt.toml")),
        path_key(&dir.join("silt.lock")),
    );
    let mut manifests = found
        .iter()
        .filter_map(|d| match &sources.get(d.span.file)?.path {
            SourceName::Manifest(path) | SourceName::Path(path) => Some(path.clone()),
            _ => None,
        });
    let has = |key: &PathBuf| manifests.clone().any(|path| path_key(&path) == *key);
    if has(&own) {
        return Broken::Manifest;
    }
    if has(&lock) {
        return Broken::Lock;
    }
    match manifests.next() {
        Some(manifest) => Broken::Dependency(shown_manifest(dir, &manifest)),
        None => Broken::Manifest,
    }
}

/// The manifest at `path` as a note names it: inside the project in
/// `dir` as a path relative to it, written with `/`.
fn shown_manifest(dir: &std::path::Path, path: &std::path::Path) -> String {
    match path_key(path).strip_prefix(path_key(dir)) {
        Ok(inside) => (inside.components())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => path.display().to_string(),
    }
}

/// The places in the project's own `silt.toml` (in `dir`) of the
/// dependency lines that lead to the package errors `found`, which are
/// in the manifests of dependencies: the labels the resolver put there
/// (`` `app` depends on `geom` here ``), each with the manifest of the
/// error it leads to, as a note names it.
fn own_lines_leading_there(
    dir: &std::path::Path,
    sources: &SourceMap,
    found: &[crate::diagnostic::Diagnostic],
) -> Vec<(crate::source::Span, String, String)> {
    let own = path_key(&dir.join("silt.toml"));
    let is_own = |file: FileId| match sources.get(file).map(|f| &f.path) {
        Some(SourceName::Manifest(path) | SourceName::Path(path)) => path_key(path) == own,
        _ => false,
    };
    let mut lines = Vec::new();
    for d in found.iter().filter(|d| !is_own(d.span.file)) {
        let manifest = match sources.get(d.span.file).map(|f| &f.path) {
            Some(SourceName::Manifest(path) | SourceName::Path(path)) => shown_manifest(dir, path),
            _ => continue,
        };
        for (span, label) in d.labels.iter().filter(|(span, _)| is_own(span.file)) {
            if !lines.iter().any(|(s, ..): &(_, _, _)| s == span) {
                lines.push((*span, label.clone(), manifest.clone()));
            }
        }
    }
    lines
}

/// The note published on the project's own dependency line at `span`,
/// labelled `label` by the resolver, that leads to the errors in the
/// dependency's manifest `manifest`.
fn leading_line_note(
    sources: &SourceMap,
    span: crate::source::Span,
    label: &str,
    manifest: &str,
) -> Diagnostic {
    let range = match sources.get(span.file) {
        Some(file) => Range::new(file.lsp_position(span.start), file.lsp_position(span.end)),
        None => Range::default(),
    };
    Diagnostic {
        range,
        severity: Some(DiagnosticSeverity::INFORMATION),
        source: Some("silt".to_string()),
        message: format!("{label}, and the silt.toml of a dependency has errors (see {manifest})"),
        ..Diagnostic::default()
    }
}

/// The text of the file at `path` and the document made of it, indexed
/// as a workspace file (not open): its declarations as parsed.
pub(super) fn indexed_document(path: PathBuf, text: Arc<str>) -> Document {
    let mut sources = SourceMap::new();
    let file = sources.add(SourceName::Path(path.clone()), text.clone());
    let (program, _) = parse_text(file, &text);
    let definitions = build_definitions(&program, None);
    let (locals, pattern_names) =
        collect_local_bindings(&program, &text, None, None, &RecordFields::new(), None);
    Document {
        source: SourceFile::new(SourceName::Path(path.clone()), text),
        key: path_key(&path),
        path,
        open: false,
        module: None,
        program: Some(Arc::new(program)),
        definitions,
        locals,
        pattern_names,
        lexed: std::cell::OnceCell::new(),
    }
}

/// The directory under which [`uri_to_path`] puts a document that is no
/// file.
const UNSAVED: &str = "\0unsaved";

/// The path a document's URI names. A URI that names no file by a
/// rooted path (`untitled:wb.silt`, `file:wb.silt`) gets a path that no
/// file has, by its scheme and its own path: such a document is never
/// read from disk and reads nothing from it; it sees the other open
/// documents of its scheme and directory.
pub(super) fn uri_to_path(uri: &Uri) -> PathBuf {
    match super::file_uri_to_path(uri.as_str()) {
        Some(path) if path.has_root() => path,
        _ => {
            let (scheme, rest) = uri.as_str().split_once(':').unwrap_or(("", uri.as_str()));
            // No file name holds a NUL: nothing on disk is at this path.
            PathBuf::from(UNSAVED)
                .join(scheme)
                .join(rest.trim_start_matches('/'))
        }
    }
}

impl Server {
    /// Store `text` as the text of the open document `uri` and schedule
    /// its analysis.
    ///
    /// Only silt files are analysed: a `silt.toml` the editor opens is
    /// not a module. A document that is no file (an unsaved buffer such
    /// as `untitled:Untitled-1`) has no file name to tell by: the editor
    /// gave it to the silt server, so it is silt, analysed as a file
    /// outside any package. Each edit moves the analysis [`DEBOUNCE`]
    /// later.
    pub(super) fn update_document(&mut self, uri: Uri, text: String) {
        let path = uri_to_path(&uri);
        if !path.starts_with(UNSAVED) && !crate::file_discovery::is_silt_file(&path) {
            return;
        }
        let source = SourceFile::new(SourceName::Overlay(path.clone()), text.into());
        let doc = self
            .documents
            .entry(uri.clone())
            .or_insert_with(|| Document {
                source: SourceFile::new(SourceName::Overlay(path.clone()), "".into()),
                key: path_key(&path),
                path: path.clone(),
                open: true,
                module: None,
                program: None,
                definitions: HashMap::new(),
                locals: Vec::new(),
                pattern_names: Vec::new(),
                lexed: std::cell::OnceCell::new(),
            });
        doc.set_text(source);
        doc.open = true;
        self.pending.insert(uri);
        self.deadline = Some(Instant::now() + DEBOUNCE);
    }

    /// The editor closed `uri`: the file on disk is its text again. A
    /// workspace file stays indexed.
    pub(super) fn close_document(&mut self, uri: Uri) {
        let Some(doc) = self.documents.remove(&uri) else {
            return;
        };
        match std::fs::read_to_string(&doc.path) {
            Ok(text) => {
                self.documents
                    .insert(uri.clone(), indexed_document(doc.path, text.into()));
            }
            // A file deleted while it was open: the sessions that read it
            // read it again, and find it gone.
            Err(_) => self.disk_events.push(doc.path),
        }
        self.pending.insert(uri);
        self.deadline
            .get_or_insert_with(|| Instant::now() + DEBOUNCE);
    }

    /// The client reports that the files `changes` changed on disk. An
    /// open document's text is the editor's, so only the others count:
    /// a workspace file is indexed again (or dropped), and each session
    /// that read one is made again at the next analysis, which is
    /// scheduled.
    pub(super) fn files_changed_on_disk(&mut self, changes: Vec<lsp_types::FileEvent>) {
        for change in changes {
            if self.documents.get(&change.uri).is_some_and(|doc| doc.open) {
                continue;
            }
            let path = uri_to_path(&change.uri);
            let is_silt = crate::file_discovery::is_silt_file(&path);
            match std::fs::read_to_string(&path) {
                Ok(text) if is_silt && change.typ != lsp_types::FileChangeType::DELETED => {
                    self.documents
                        .insert(change.uri, indexed_document(path.clone(), text.into()));
                }
                _ => {
                    self.documents.remove(&change.uri);
                }
            }
            self.disk_events.push(path);
        }
        if !self.disk_events.is_empty() {
            self.deadline
                .get_or_insert_with(|| Instant::now() + DEBOUNCE);
        }
    }

    /// Compare the stamps of the files the sessions read from disk and
    /// the client does not watch; a change schedules an analysis that
    /// makes the session again. A request runs this, so a file created
    /// or changed by another program is seen without an edit.
    pub(super) fn check_disk(&mut self) {
        for project in self.projects.values() {
            self.disk_events.extend(project.changed_files());
        }
    }

    /// Run the scheduled analysis now, if there is one.
    pub(super) fn analyse_pending(&mut self) {
        self.analyse_pending_with(Self::analyse);
    }

    /// [`Server::analyse_pending`] with `analyse` as the analysis.
    ///
    /// A panic inside the analysis is caught and logged to stderr. The
    /// sessions are dropped (the next analysis starts from fresh ones),
    /// and each changed open document is kept without analysis results,
    /// with one diagnostic that says so: the client has applied the edit
    /// already, so answering its next requests from the previous analysis
    /// would hand it positions for a text it no longer has.
    pub(super) fn analyse_pending_with(&mut self, analyse: fn(&mut Self, &BTreeSet<Uri>)) {
        self.deadline = None;
        if self.pending.is_empty() && self.disk_events.is_empty() {
            return;
        }
        // What the last queries learned was true of the texts before.
        self.def_uses = None;
        self.whole_packages.clear();
        if (self.disk_events.iter()).any(|path| path.ends_with("silt.toml")) {
            self.dependents.clear();
        }
        let pending = std::mem::take(&mut self.pending);
        let outcome =
            crate::scheduler::catch_as_error(AssertUnwindSafe(|| analyse(self, &pending)));
        if let Err(payload) = outcome {
            eprintln!(
                "silt-lsp: internal error while analysing the open documents: {}; they are \
                 kept without analysis results and the server keeps running",
                panic_message(payload)
            );
            self.projects.clear();
            for uri in &pending {
                if let Some(doc) = self.documents.get_mut(uri).filter(|d| d.open) {
                    doc.module = None;
                    doc.program = None;
                    doc.definitions.clear();
                    doc.locals.clear();
                    doc.pattern_names.clear();
                    let diagnostics = vec![analysis_failed_diagnostic()];
                    self.published.insert(uri.clone(), diagnostics.clone());
                    self.publish_diagnostics(uri.clone(), diagnostics);
                }
            }
        }
    }

    /// Analyse every open document, after the documents `pending` changed
    /// (or closed), and publish what changed.
    fn analyse(&mut self, pending: &BTreeSet<Uri>) {
        // The texts the sessions get: every open document's, and the disk
        // text of a document just closed.
        let mut texts: Vec<(PathBuf, Arc<str>)> = Vec::new();
        let mut by_project: BTreeMap<PathBuf, Vec<Uri>> = BTreeMap::new();
        for (uri, doc) in &self.documents {
            if doc.open {
                texts.push((doc.path.clone(), doc.source.text.clone()));
                by_project
                    .entry(project_dir(&doc.path))
                    .or_default()
                    .push(uri.clone());
            } else if pending.contains(uri) {
                texts.push((doc.path.clone(), doc.source.text.clone()));
            }
        }
        let disk_events = std::mem::take(&mut self.disk_events);
        // A project with no open document keeps the session a query made
        // for its files (`check_unopened`), so the next query does not
        // check them again, until a file it read changes or was edited
        // (or closed) in the editor.
        let edited: Vec<&PathBuf> = (pending.iter())
            .filter_map(|uri| Some(&self.documents.get(uri)?.path))
            .collect();
        self.projects.retain(|dir, project| {
            by_project.contains_key(dir)
                || !(project.is_stale(dir)
                    || !project.changed_files().is_empty()
                    || (disk_events.iter().chain(edited.iter().copied()))
                        .any(|path| project.has_module(path)))
        });
        let open_keys: HashSet<PathBuf> = self
            .documents
            .values()
            .filter(|doc| doc.open)
            .map(|doc| doc.key.clone())
            .collect();
        // The files whose stamps are recorded: those not open, and not
        // under the workspace folder the client watches.
        let watched_root = self.root.clone().filter(|_| self.watching);
        let skip = |path: &std::path::Path| {
            let key = path_key(path);
            open_keys.contains(&key) || watched_root.as_ref().is_some_and(|r| key.starts_with(r))
        };

        // The URI of each file: an open document's when it has one (a
        // workspace file can be indexed under another spelling of the
        // same file, through a symbolic link).
        let mut uris_by_key: HashMap<PathBuf, Uri> = HashMap::new();
        for (uri, doc) in self.documents.iter().filter(|(_, doc)| !doc.open) {
            uris_by_key.insert(doc.key.clone(), uri.clone());
        }
        for (uri, doc) in self.documents.iter().filter(|(_, doc)| doc.open) {
            uris_by_key.insert(doc.key.clone(), uri.clone());
        }
        let mut diagnostics: BTreeMap<Uri, Vec<Diagnostic>> = BTreeMap::new();
        let mut analysed: Vec<(Uri, ModuleRef)> = Vec::new();
        let mut seen: HashSet<(String, (u32, u32, u32, u32), String, String)> = HashSet::new();
        for (dir, uris) in &by_project {
            // A session is made again when the project's manifest or
            // lockfile changed, or a file it read from disk changed: as
            // the client reports it, or, for a file the client does not
            // watch, as the file's stamp shows.
            let stale = self.projects.get(dir).is_none_or(|p| {
                p.is_stale(dir)
                    || !p.changed_files().is_empty()
                    || disk_events.iter().any(|path| p.has_module(path))
            });
            if stale {
                self.projects.insert(dir.clone(), Project::new(dir));
            }
            let project = self.projects.get_mut(dir).expect("inserted above");
            let entries: Vec<(Uri, PathBuf)> = uris
                .iter()
                .map(|uri| (uri.clone(), self.documents[uri].path.clone()))
                .collect();
            let modules = analyse_project(project, &entries, &texts);
            project.record_disk(skip);
            let packages_failed = project.session.packages().is_err();
            for (uri, id, mut found, own_name) in modules {
                if packages_failed {
                    // The cascade an unresolved project causes is not
                    // shown; its errors are in the manifest.
                    found.retain(|d| d.phase() == Phase::Package);
                    let sources = project.session.sources();
                    let broken = where_broken(dir, sources, &found);
                    // The project's own lines that lead to that manifest.
                    if let Broken::Dependency(_) = broken {
                        let own = dir.join("silt.toml");
                        let own_uri = (uris_by_key.get(&path_key(&own)).cloned())
                            .or_else(|| super::path_to_file_uri(&own));
                        for (span, label, manifest) in own_lines_leading_there(dir, sources, &found)
                        {
                            let Some(own_uri) = own_uri.clone() else {
                                break;
                            };
                            let note = leading_line_note(sources, span, &label, &manifest);
                            let r = note.range;
                            let key = (
                                own_uri.as_str().to_string(),
                                (r.start.line, r.start.character, r.end.line, r.end.character),
                                note.message.clone(),
                                format!("{:?}{:?}", note.severity, note.code),
                            );
                            if seen.insert(key) {
                                diagnostics.entry(own_uri).or_default().push(note);
                            }
                        }
                    }
                    diagnostics
                        .entry(uri.clone())
                        .or_default()
                        .push(broken_manifest_note(&broken));
                }
                let sources = project.session.sources();
                let uri_of = |f: FileId| uri_of(&uris_by_key, sources, f);
                // The document's own file-name error is its own, whichever
                // document of the same file the session read last.
                let own_name = own_name.filter(|_| !packages_failed);
                let owned = own_name.iter().map(|d| (Some(uri.clone()), d));
                for (to, d) in owned.chain(found.iter().map(|d| (None, d))) {
                    let Some(uri) = to.or_else(|| uri_of(d.span.file)) else {
                        continue;
                    };
                    let converted = crate::diagnostic::to_lsp(sources, d, &uri_of);
                    // (Each once: a file's diagnostics come with every open
                    // document that imports it, and can be thousands.)
                    let r = converted.range;
                    let key = (
                        uri.as_str().to_string(),
                        (r.start.line, r.start.character, r.end.line, r.end.character),
                        converted.message.clone(),
                        format!("{:?}{:?}", converted.severity, converted.code),
                    );
                    if seen.insert(key) {
                        diagnostics.entry(uri).or_default().push(converted);
                    }
                }
                analysed.push((
                    uri,
                    ModuleRef {
                        project: dir.clone(),
                        id,
                    },
                ));
            }
        }

        for (uri, module) in analysed {
            self.store_analysis(&uri, module);
            diagnostics.entry(uri).or_default();
        }

        // Publish each file whose diagnostics changed, each changed open
        // document, and clear each file that has none any more.
        let previous = std::mem::take(&mut self.published);
        for uri in previous.keys() {
            if !diagnostics.contains_key(uri) {
                self.publish_diagnostics(uri.clone(), Vec::new());
            }
        }
        for (uri, list) in &diagnostics {
            if previous.get(uri) != Some(list) || pending.contains(uri) {
                self.publish_diagnostics(uri.clone(), list.clone());
            }
        }
        self.published = diagnostics;
    }

    /// Leave in the open document `uri` what the features read: the
    /// checked module `module`, its definitions and its local bindings.
    fn store_analysis(&mut self, uri: &Uri, module: ModuleRef) {
        let project = &self.projects[&module.project];
        let parsed = project.session.graph().module(module.id).ast.is_some();
        let checked = project
            .session
            .module_analysis(module.id)
            .filter(|_| parsed);
        let doc = self.documents.get_mut(uri).expect("an analysed document");
        match checked {
            Some(checked) => {
                let records = project.session.tables().record_fields();
                doc.definitions = super::definitions::with_signatures(
                    build_definitions(&checked.ast, Some(&checked.top_level)),
                    &project.session,
                    module.id,
                );
                (doc.locals, doc.pattern_names) = collect_local_bindings(
                    &checked.ast,
                    &doc.source.text,
                    Some(&checked.top_level),
                    Some(&checked.binders),
                    &records,
                    Some(project.session.tables()),
                );
                doc.program = Some(checked.ast.clone());
            }
            None => {
                doc.program = None;
                doc.definitions.clear();
                doc.locals.clear();
                doc.pattern_names.clear();
            }
        }
        doc.module = Some(module);
    }

    pub(super) fn publish_diagnostics(&self, uri: Uri, diagnostics: Vec<Diagnostic>) {
        let params = PublishDiagnosticsParams::new(uri, diagnostics, None);
        let notif = lsp_server::Notification::new(PublishDiagnostics::METHOD.to_string(), params);
        self.connection
            .sender
            .send(Message::Notification(notif))
            .ok();
    }
}

/// The URI of the file `file` of `sources`: the document's, when one
/// names the same file (`uris_by_key`, by path key).
fn uri_of(uris_by_key: &HashMap<PathBuf, Uri>, sources: &SourceMap, file: FileId) -> Option<Uri> {
    let path = match &sources.get(file)?.path {
        SourceName::Path(p) | SourceName::Overlay(p) | SourceName::Manifest(p) => p,
        _ => return None,
    };
    uris_by_key
        .get(&path_key(path))
        .cloned()
        .or_else(|| super::path_to_file_uri(path))
}

/// Give `project`'s session the texts it needs and analyse each of its
/// open documents (`entries`, with their paths) as an entry. Returns each
/// entry's module and its static diagnostics: the analysis's and, when
/// that has no error, what compiling finds.
///
/// The session gets the text of each open document of the project, and
/// of each other file in `texts` (every open document's, and the disk
/// text of each document just closed) that its graph reads, so an edit
/// in another package's file is seen by the packages that import it.
fn analyse_project(
    project: &mut Project,
    entries: &[(Uri, PathBuf)],
    texts: &[(PathBuf, Arc<str>)],
) -> Vec<(
    Uri,
    ModuleId,
    Vec<crate::diagnostic::Diagnostic>,
    Option<crate::diagnostic::Diagnostic>,
)> {
    let mut changed: Vec<ModuleId> = Vec::new();
    let mut modules: Vec<(Uri, ModuleId, PathBuf)> = Vec::new();
    for (uri, path) in entries {
        let text = &texts
            .iter()
            .find(|(p, _)| p == path)
            .expect("an open document has a text")
            .1;
        let id = match project.set_text(path, text) {
            Some(id) => {
                changed.push(id);
                id
            }
            None => project.module_at(path),
        };
        modules.push((uri.clone(), id, path.clone()));
    }
    // Each other file in `texts` that a graph reads gets its text, and
    // the analyses run again. Each round gives one more file its text, so
    // this ends.
    loop {
        for (_, id, _) in &modules {
            let file = project.file(*id);
            project.session.analyze(file);
        }
        let given = project.give_texts(texts);
        if given.is_empty() {
            break;
        }
        changed.extend(given);
    }
    project.forget_compiled(&changed);
    modules
        .into_iter()
        .map(|(uri, id, path)| {
            let file = project.file(id);
            let analysis = project.session.analyze(file).clone();
            let mut found = analysis.diagnostics;
            // A document is judged by its own file name, also where
            // another open document (a link) is the same file: the
            // analysis's verdict, by the name given last, goes, and the
            // document's own is given with it.
            let (shared, own) = project.session.entry_name_problems(id, &path);
            if !found.iter().any(crate::diagnostic::Diagnostic::is_error) {
                found.extend(
                    project
                        .compile_errors(id, &analysis.modules)
                        .iter()
                        .cloned(),
                );
            }
            // (The analysis can be one made before the file was given its
            // last name, and compiling repeats its errors: the error is
            // known by what it says.)
            if let Some(shared) = shared {
                found.retain(|d| d.code != shared.code || d.message != shared.message);
            }
            (uri, id, found, own)
        })
        .collect()
}

// ── Tests ─────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_server::Connection;
    use std::str::FromStr;

    fn published_diagnostics(client: &Connection) -> Vec<Vec<Diagnostic>> {
        client
            .receiver
            .try_iter()
            .filter_map(|msg| match msg {
                Message::Notification(notif) if notif.method == PublishDiagnostics::METHOD => {
                    let params: PublishDiagnosticsParams =
                        serde_json::from_value(notif.params).expect("publishDiagnostics params");
                    Some(params.diagnostics)
                }
                _ => None,
            })
            .collect()
    }

    /// A lexer error on a multi-byte character yields a diagnostic over
    /// that character; the text is stored with what parses of it.
    #[test]
    fn lex_error_on_non_ascii_character_is_a_diagnostic() {
        let (connection, client) = Connection::memory();
        let mut server = Server::new(connection);
        let uri = Uri::from_str("file:///lexing.silt").unwrap();
        let source = "fn main() {\n  println(“hello”)\n}\n";
        server.update_document(uri.clone(), source.to_string());
        server.analyse_pending();

        let doc = server.documents.get(&uri).expect("document is stored");
        assert_eq!(&*doc.source.text, source);
        assert!(doc.program.is_some());
        let published = published_diagnostics(&client);
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].len(), 1);
        let diagnostic = &published[0][0];
        assert_eq!(diagnostic.range.start, Position::new(1, 10));
        assert_eq!(diagnostic.range.end, Position::new(1, 11));
    }

    /// A file open under two names (`Demo.silt` and a link `lnk.silt` to
    /// it) is one analysis, and each document is judged by its own name:
    /// `Demo.silt` gets the error that a module's name is all lowercase,
    /// `lnk.silt` does not, in whichever order they are opened. (The
    /// shared analysis judged both by the name given last.)
    #[cfg(unix)]
    #[test]
    fn a_document_is_judged_by_its_own_file_name() {
        let dir = std::env::temp_dir().join(format!("silt_lsp_link_name_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let text = "fn main() {\n  println(1)\n}\n";
        std::fs::write(dir.join("Demo.silt"), text).unwrap();
        std::os::unix::fs::symlink(dir.join("Demo.silt"), dir.join("lnk.silt")).unwrap();
        // (The URIs as an editor gives them: the link's own path.)
        let uri = |name: &str| Uri::from_str(&format!("file://{}/{name}", dir.display())).unwrap();
        let (demo, link) = (uri("Demo.silt"), uri("lnk.silt"));
        let names_error = |server: &Server, uri: &Uri| {
            let found = server
                .published
                .get(uri)
                .expect("diagnostics are published");
            found
                .iter()
                .any(|d| d.message.contains("is not a valid module name"))
        };
        for order in [[&demo, &link], [&link, &demo]] {
            let (connection, _client) = Connection::memory();
            let mut server = Server::new(connection);
            for uri in order {
                server.update_document(uri.clone(), text.to_string());
            }
            server.analyse_pending();
            assert!(
                names_error(&server, &demo),
                "Demo.silt: {:?}",
                server.published
            );
            assert!(
                !names_error(&server, &link),
                "lnk.silt: {:?}",
                server.published
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A file named `.silt` is a silt file to the server as to every walk:
    /// opened, it is analysed (it has no module name); changed on disk
    /// once closed, it is indexed again, not dropped. FAIL before: it was
    /// never analysed, and its first change dropped it.
    #[cfg(unix)]
    #[test]
    fn a_file_named_dot_silt_is_analysed_and_kept() {
        let dir = std::env::temp_dir().join(format!("silt_lsp_dot_silt_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".silt"), "fn main() { 1 }\n").unwrap();
        let uri = Uri::from_str(&format!("file://{}/.silt", dir.display())).unwrap();
        let (connection, _client) = Connection::memory();
        let mut server = Server::new(connection);
        server.update_document(uri.clone(), "fn main() { 1 }\n".to_string());
        server.analyse_pending();
        let found = server
            .published
            .get(&uri)
            .expect("diagnostics are published");
        assert!(
            found
                .iter()
                .any(|d| d.message.contains("has no module name")),
            "{found:?}"
        );
        server.close_document(uri.clone());
        let typ = lsp_types::FileChangeType::CHANGED;
        server.files_changed_on_disk(vec![lsp_types::FileEvent::new(uri.clone(), typ)]);
        assert!(server.documents.contains_key(&uri));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A panic inside the analysis must not leave the previous text in the
    /// store, must not escape, and must not stop later analyses.
    #[test]
    fn panicking_analysis_stores_the_new_text_and_reports_it() {
        let (connection, client) = Connection::memory();
        let mut server = Server::new(connection);
        let uri = Uri::from_str("file:///test.silt").unwrap();
        server.update_document(uri.clone(), "fn main() { 1 }".to_string());
        server.analyse_pending();

        server.update_document(uri.clone(), "fn main() { 2 }".to_string());
        server.analyse_pending_with(|_, _| panic!("deliberate panic in a test"));

        let doc = server.documents.get(&uri).expect("document is stored");
        assert_eq!(&*doc.source.text, "fn main() { 2 }");
        assert!(doc.program.is_none());
        let cached = server.published.get(&uri).expect("diagnostics are cached");
        assert_eq!(cached.len(), 1);
        assert!(cached[0].message.starts_with("internal error"));
        let published = published_diagnostics(&client);
        assert_eq!(published.len(), 2);
        assert_eq!(published[1].len(), 1);
        assert_eq!(published[1][0].message, cached[0].message);

        server.update_document(uri.clone(), "fn main() { 3 }".to_string());
        server.analyse_pending();
        let doc = server.documents.get(&uri).expect("document is stored");
        assert_eq!(&*doc.source.text, "fn main() { 3 }");
        assert!(doc.program.is_some());
    }

    fn published_uris(client: &Connection) -> Vec<Uri> {
        client
            .receiver
            .try_iter()
            .filter_map(|msg| match msg {
                Message::Notification(notif) if notif.method == PublishDiagnostics::METHOD => {
                    let params: PublishDiagnosticsParams =
                        serde_json::from_value(notif.params).expect("publishDiagnostics params");
                    Some(params.uri)
                }
                _ => None,
            })
            .collect()
    }

    /// The open documents are analysed in the order of their URIs,
    /// whatever the order they were opened in: the session enters their
    /// modules in that order. What an analysis publishes, what a failed
    /// one reports and what closing clears follow the same order.
    #[test]
    fn documents_are_analysed_in_the_order_of_their_uris() {
        let (connection, client) = Connection::memory();
        let mut server = Server::new(connection);
        let uri =
            |name: &str| Uri::from_str(&format!("file:///silt_lsp_order/{name}.silt")).unwrap();
        let opened = ["h", "c", "f", "a", "e", "b", "g", "d"];
        let mut sorted: Vec<Uri> = opened.iter().map(|name| uri(name)).collect();
        sorted.sort();

        for name in opened {
            server.update_document(uri(name), format!("fn {name}() {{ missing }}\n"));
        }
        server.analyse_pending();
        let ids: Vec<ModuleId> = sorted
            .iter()
            .map(|uri| server.documents[uri].module.as_ref().expect("analysed").id)
            .collect();
        assert!(ids.is_sorted(), "the modules were entered as {ids:?}");
        assert_eq!(published_uris(&client), sorted);

        for name in opened {
            server.update_document(uri(name), format!("fn {name}() {{ 1 }}\n"));
        }
        server.analyse_pending_with(|_, _| panic!("deliberate panic in a test"));
        assert_eq!(published_uris(&client), sorted);

        for name in opened {
            server.close_document(uri(name));
        }
        server.analyse_pending();
        assert_eq!(published_uris(&client), sorted);
    }

    /// The session a query made for a workspace file that no document
    /// has open (here, to find the impls of a trait) is kept across an
    /// analysis: an edit of another file does not make the next query
    /// check that file again. Editing the file itself drops it.
    #[test]
    fn an_edit_elsewhere_keeps_the_session_of_an_unopened_file() {
        let dir = std::env::temp_dir().join(format!("silt_lsp_kept_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        let dir = crate::source::canonical_path(&dir);
        let (main, lib) = (
            dir.join("a").join("main.silt"),
            dir.join("b").join("lib.silt"),
        );
        let lib_text = "pub trait Sz {\n  fn sz(self) -> Int\n}\n\ntrait Sz for Int {\n  fn sz(self) -> Int { 1 }\n}\n";
        std::fs::write(&main, "fn main() {\n  println(1)\n}\n").unwrap();
        std::fs::write(&lib, lib_text).unwrap();
        let (connection, _client) = Connection::memory();
        let mut server = Server::new(connection);
        let lib_uri = super::super::path_to_file_uri(&lib).unwrap();
        (server.documents).insert(
            lib_uri.clone(),
            indexed_document(lib.clone(), lib_text.into()),
        );
        let main_uri = super::super::path_to_file_uri(&main).unwrap();
        server.update_document(
            main_uri.clone(),
            "fn main() {\n  println(1)\n}\n".to_string(),
        );
        server.analyse_pending();
        server.impls_of(&[]);
        let lib_dir = super::super::project::project_dir(&lib);
        let checked = |server: &Server| {
            server.projects.get(&lib_dir).is_some_and(|project| {
                let module = project.session.graph().module_at(&lib);
                module.is_some_and(|id| project.session.module_analysis(id).is_some())
            })
        };
        assert!(checked(&server), "the query checks the unopened file");
        server.update_document(main_uri, "fn main() {\n  println(2)\n}\n".to_string());
        server.analyse_pending();
        assert!(
            checked(&server),
            "an edit of another file keeps its session"
        );
        server.update_document(lib_uri, format!("{lib_text}\n"));
        server.analyse_pending();
        let fresh = &server.projects[&lib_dir].session;
        assert!(
            fresh.graph().module_at(&lib).is_some(),
            "opened, it is analysed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
