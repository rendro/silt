//! The projects of the open documents, each with its compilation session.
//!
//! A document belongs to the project of the nearest `silt.toml` above it,
//! or, without one, to its directory. Each project has one
//! [`Session`] (read-only: the LSP never writes `silt.lock`) that lives as
//! long as a document of the project is open, or, for a project of
//! files no document has open, made for a query that needs what their
//! names mean, until a file it read changes. Every open document is an
//! overlay of the session, so each module is read once and checked again
//! only when it or a module it imports changed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::defs::ModuleId;
use crate::diagnostic::Diagnostic;
use crate::manifest::Manifest;
use crate::session::{Config, LockPolicy, ProjectSetup, Session};

/// The project directory of the file at `path`: the directory of the
/// nearest `silt.toml` above it, else the file's own directory.
pub(super) fn project_dir(path: &Path) -> PathBuf {
    let dir = path.parent().unwrap_or(Path::new("."));
    Manifest::find(dir).unwrap_or_else(|| dir.to_path_buf())
}

/// How many texts a session is given before a new one replaces it. The
/// session's source map keeps every text it was given, so a long editing
/// session would otherwise grow without bound.
const TEXTS_PER_SESSION: usize = 1000;

/// `path` as the key of a file: canonical when it exists.
pub(super) fn path_key(path: &Path) -> PathBuf {
    crate::source::canonical_path(path)
}

/// One project and its session.
pub(super) struct Project {
    pub(super) session: Session,
    /// The modification time and size of the project's `silt.toml` and
    /// `silt.lock` when the session was made. The session resolves the
    /// packages once, so a change to either makes a new session.
    stamps: Vec<Stamp>,
    /// The text given to the session for each file, by path key.
    overlays: HashMap<PathBuf, Arc<str>>,
    /// How many texts the session was given.
    texts_given: usize,
    /// The stamp of each file the session read from disk (a module file
    /// no open document overlays) that the client does not watch, as of
    /// the last analysis. They are compared before each analysis and
    /// each request.
    disk: HashMap<PathBuf, Stamp>,
    /// What compiling each analysed entry module found, with the modules
    /// of its graph. Dropped when one of them changes.
    compiled: HashMap<ModuleId, (Vec<ModuleId>, Vec<Diagnostic>)>,
}

impl Project {
    pub(super) fn new(dir: &Path) -> Project {
        // A directory that is not on disk (two unsaved documents, a URI
        // whose path this platform has no directory for) has no manifest
        // to look for: its documents are the modules of an unnamed
        // package, so that they import each other as files there would.
        let project = if dir.is_dir() {
            ProjectSetup::Discover(dir.to_path_buf())
        } else {
            ProjectSetup::Script(dir.to_path_buf())
        };
        let config = Config {
            project,
            // Opening a folder runs no git: nothing is fetched.
            lock: LockPolicy::Offline,
            host: Vec::new(),
            builtins: crate::session::Builtins::All,
        };
        // (The checks keep how each module writes another's types,
        // which hover and the hints read.)
        let mut session = Session::new(config);
        session.set_for_editor(true);
        Project {
            session,
            stamps: stamps(dir),
            overlays: HashMap::new(),
            texts_given: 0,
            disk: HashMap::new(),
            compiled: HashMap::new(),
        }
    }

    /// Whether the session is to be replaced: the project's manifest or
    /// lockfile changed since it was made, or it was given
    /// [`TEXTS_PER_SESSION`] texts.
    pub(super) fn is_stale(&self, dir: &Path) -> bool {
        self.texts_given >= TEXTS_PER_SESSION || stamps(dir) != self.stamps
    }

    /// The files the session read from disk that changed (or appeared,
    /// or went away) since they were recorded.
    pub(super) fn changed_files(&self) -> Vec<PathBuf> {
        self.disk
            .iter()
            .filter(|(path, stamp)| stamp_of(path) != **stamp)
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// Record the stamp of each module file of the session that
    /// `skip` does not exclude (an open document's, or one the client
    /// watches).
    pub(super) fn record_disk(&mut self, skip: impl Fn(&Path) -> bool) {
        self.disk = self
            .session
            .graph()
            .modules()
            .iter()
            .filter(|m| !skip(&m.path))
            .map(|m| (m.path.clone(), stamp_of(&m.path)))
            .collect();
    }

    /// Give the session `text` for the file at `path`, unless it has that
    /// text already. Returns the file's module when the text was new.
    pub(super) fn set_text(&mut self, path: &Path, text: &Arc<str>) -> Option<ModuleId> {
        let key = path_key(path);
        if self.overlays.get(&key) == Some(text) {
            return None;
        }
        self.overlays.insert(key, text.clone());
        self.texts_given += 1;
        let file = self.session.set_overlay(path, text.to_string());
        Some(self.session.module_of(file))
    }

    /// Check the workspace file at `path`, which is not open, as an
    /// entry, unless the session has checked it: a query needs what its
    /// names mean. Its stamp is recorded, as for every file the session
    /// reads from disk. A file of its graph that the editor has open
    /// (`open`: the path and text of each open document) is read as the
    /// editor has it, as in every other session.
    pub(super) fn check_file(&mut self, path: &Path, open: &[(PathBuf, Arc<str>)]) {
        let checked = self
            .session
            .graph()
            .module_at(path)
            .is_some_and(|id| self.session.module_analysis(id).is_some());
        if checked {
            return;
        }
        if let Ok(file) = self.session.open(path) {
            self.session.analyze(file);
            while !self.give_texts(open).is_empty() {
                self.session.analyze(file);
            }
            self.disk.insert(path.to_path_buf(), stamp_of(path));
        }
    }

    /// Give the session the text of each file of `texts` (a path and its
    /// text) that its graph reads, unless it has that text already: an
    /// editor's text of a file is the file's in every session. Returns
    /// the modules whose text was new; the analyses that read them are
    /// to run again, which can read further files of `texts`.
    pub(super) fn give_texts(&mut self, texts: &[(PathBuf, Arc<str>)]) -> Vec<ModuleId> {
        let mut changed = Vec::new();
        for (path, text) in texts {
            if self.has_module(path)
                && let Some(id) = self.set_text(path, text)
            {
                changed.push(id);
            }
        }
        changed
    }

    /// Another session over this project (at `dir`) with the texts of its
    /// files that this one has, but those of `texts` for the files they
    /// name: every module checked here is checked there.
    pub(super) fn with_texts(&self, dir: &Path, texts: &[(PathBuf, Arc<str>)]) -> Project {
        let mut of: HashMap<PathBuf, Arc<str>> = self.overlays.clone();
        of.extend(texts.iter().cloned());
        let texts: Vec<(PathBuf, Arc<str>)> = of.into_iter().collect();
        let mut other = Project::new(dir);
        for (path, text) in (texts.iter()).filter(|(path, _)| project_dir(path) == *dir) {
            other.set_text(path, text);
        }
        // (Twice: a text given for one file can have dropped the check of
        // another.)
        let checked = |id| self.session.module_analysis(id).is_some();
        let modules = self.session.graph().modules();
        for module in [modules, modules]
            .into_iter()
            .flatten()
            .filter(|m| checked(m.id))
        {
            other.check_file(&module.path, &texts);
        }
        other
    }

    /// Whether the session has a module for the file at `path`.
    pub(super) fn has_module(&self, path: &Path) -> bool {
        self.session.graph().module_at(path).is_some()
    }

    /// The module of the file at `path`, which the session has.
    pub(super) fn module_at(&self, path: &Path) -> ModuleId {
        self.session
            .graph()
            .module_at(path)
            .expect("a file given to the session has a module")
    }

    /// The file of module `id`, which the session has read.
    pub(super) fn file(&self, id: ModuleId) -> crate::source::FileId {
        self.session
            .graph()
            .module(id)
            .file
            .expect("an entered module has a file")
    }

    /// Forget what compiling found for every entry whose graph holds one
    /// of `changed`.
    pub(super) fn forget_compiled(&mut self, changed: &[ModuleId]) {
        self.compiled
            .retain(|_, (modules, _)| !modules.iter().any(|m| changed.contains(m)));
    }

    /// What compiling the entry module `id` finds, once its analysis has
    /// no error: the compile errors (`main` is not required, as for a
    /// test file). Computed once until a module of its graph changes.
    pub(super) fn compile_errors(&mut self, id: ModuleId, modules: &[ModuleId]) -> &[Diagnostic] {
        if !self.compiled.contains_key(&id) {
            let file = self.file(id);
            let errors = match self.session.compile(file, crate::session::Entry::Module) {
                Ok(_) => Vec::new(),
                Err(errors) => errors,
            };
            self.compiled.insert(id, (modules.to_vec(), errors));
        }
        &self.compiled[&id].1
    }
}

/// What tells one version of a file from another: its modification time
/// and size, or nothing when it does not exist.
pub(super) type Stamp = Option<(SystemTime, u64)>;

/// The stamps of the manifest and lockfile in `dir`.
fn stamps(dir: &Path) -> Vec<Stamp> {
    ["silt.toml", "silt.lock"]
        .iter()
        .map(|name| stamp_of(&dir.join(name)))
        .collect()
}

/// The stamp of the file at `path`.
pub(super) fn stamp_of(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}
