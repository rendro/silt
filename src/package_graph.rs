//! The package graph: every package a project depends on, resolved from
//! the manifests.
//!
//! # API
//!
//! ```text
//! pub struct PackageId(pub u32);
//! pub struct PackageNode {
//!     pub id: PackageId,
//!     pub name: Symbol,                         // [package].name, display only
//!     pub root: PathBuf,                        // package root (dir of its silt.toml), canonical
//!     pub src: PathBuf,                         // root/src
//!     pub manifest: FileId,                     // its silt.toml (SourceName::Manifest)
//!     pub deps: Vec<(Symbol, PackageId, Span)>, // key in THIS package's [dependencies] -> package;
//!                                               // span of the key in silt.toml
//! }
//! pub struct PackageGraph { pub root: PackageId, pub packages: Vec<PackageNode>, pub lock: LockChange }
//! pub enum LockPolicy { Update, ReadOnly, Offline, Refresh }
//! pub enum LockChange { Unchanged, Created, Updated }
//! pub fn resolve_packages(project_root: &Path, policy: LockPolicy, sources: &mut SourceMap)
//!     -> Result<PackageGraph, Vec<Diagnostic>>;
//! ```
//!
//! `packages[id.0]` is the node of `id`; the root is `packages[0]`, and
//! the others follow in breadth-first order from it.
//!
//! # Rules
//!
//! - A package is identified by its source: the canonical path of its
//!   root for a path dependency, the URL and the full commit id for a git
//!   dependency. Two dependency keys that point at one source give one
//!   `PackageId`.
//! - The `[dependencies]` key is the name the importing package knows the
//!   dependency by (`import <key>` loads that package's `src/lib.silt`).
//!   A dependency's own `[package].name` is for display and the lockfile.
//! - Two packages of one name from different sources are two packages:
//!   a package's name is for display and the lockfile. One repository
//!   at two commits, or at one commit by two spellings of its URL, is
//!   `DuplicatePackage`, with every dependency chain as labels: a graph
//!   holds one copy of a library, whose types are one program's.
//! - A dependency key equal to a module of the same package
//!   (`src/<key>.silt`) is `DependencyKeyCollision`.
//! - A relative path, and a git URL that is a relative local path (`./x`,
//!   `../x`), resolve against the directory of the manifest that names
//!   them, never against the working directory.
//! - The graph is built from the manifests. The lockfile only supplies
//!   the commit a git dependency was pinned to, and only when its
//!   repository ([`repository_form`], however the lock and the manifest
//!   write its URL) and ref are the manifest's; any other entry is stale.
//!   Under [`LockPolicy::Update`] a stale lock is rewritten, and an entry
//!   whose URL the manifest writes another way takes the manifest's
//!   spelling; under [`LockPolicy::ReadOnly`] and [`LockPolicy::Offline`]
//!   a stale entry, or one so respelled, is `LockfileStale` (a
//!   respelled one says that `silt check` writes the manifest's
//!   spelling and keeps the pin). The lock lives next to the project's
//!   `silt.toml`.
//! - Under [`LockPolicy::Offline`] (the language server) nothing is
//!   fetched: no git command runs. A git dependency is taken from the
//!   cache at the commit the lock pins (or a full `rev` names); one that
//!   is not there is `GitDependency`, "not fetched: run `silt check`",
//!   and one the lock pins no commit for is "not fetched or not pinned in
//!   silt.lock" (a project `silt check` refuses has no lock).
//! - A package fetched over git reaches only its own files: a path
//!   dependency it names (or a path dependency of it names) must be
//!   inside its checkout, and it may name no repository on this machine
//!   (a local path or `file://` URL). Either is
//!   `DependencyOutsideCheckout`. The project's own manifest, and its
//!   path dependencies', may name both.
//! - A package in the checkout of a git package, reached by a path, is a
//!   part of that source: the lock names it by the repository, the ref,
//!   the commit and its directory in the checkout, never by a path into
//!   the cache of this machine, and with a checksum of its own. A path to
//!   the root of the checkout is the git package itself.
//! - A symbolic link in a dependency's `silt.toml` or `src/` is
//!   `SymlinkInDependency`; a git checkout that holds one is not cached.
//! - Under [`LockPolicy::Update`], [`LockPolicy::ReadOnly`] and
//!   [`LockPolicy::Offline`], the
//!   checkout of a git dependency must have the checksum the lock pins
//!   for its repository (by any spelling of its URL) and commit, whether it came from the cache or was just
//!   fetched, or it is `LockfileChecksum`; so must each package in it
//!   that is reached by a path. [`LockPolicy::Refresh`]
//!   fetches every git dependency afresh (a checkout in the cache is
//!   not taken) and pins what it fetched; `refresh_packages` does so for
//!   the project's own dependencies it names, and takes every other pin
//!   from the lock as [`LockPolicy::Update`] does. The path dependencies of
//!   the project and of its path dependencies are not compared: their
//!   sources change by design.
//!
//! Every problem is a [`Diagnostic`] in the `silt.toml` (or `silt.lock`)
//! it is about, a dependency's own manifest included. Nothing here
//! prints.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use crate::diagnostic::{Code, Diagnostic};
use crate::git::{self, GitError, GitRef, escape_for_display};
use crate::intern::{self, Symbol};
use crate::lockfile::{ChecksumError, LockedPackage, LockedSource, Lockfile, normalize_path};
use crate::manifest::{Dependency, DependencyEntry, Manifest, display_path};
use crate::source::{FileId, SourceMap, Span};

/// One resolved package source.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct PackageId(pub u32);

#[derive(Debug, Clone)]
pub struct PackageNode {
    pub id: PackageId,
    /// `[package].name`: for display and the lockfile only.
    pub name: Symbol,
    /// The package root, the directory of its `silt.toml`; canonical.
    pub root: PathBuf,
    /// `root/src`, where its modules are.
    pub src: PathBuf,
    /// Its `silt.toml` in the source map.
    pub manifest: FileId,
    /// Each key of this package's `[dependencies]`, the package it
    /// resolves to, and the span of the key in `silt.toml`.
    pub deps: Vec<(Symbol, PackageId, Span)>,
}

#[derive(Debug, Clone)]
pub struct PackageGraph {
    pub root: PackageId,
    /// Indexed by `PackageId`; the root first.
    pub packages: Vec<PackageNode>,
    /// What happened to `silt.lock`.
    pub lock: LockChange,
}

/// How `silt.lock` is used.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum LockPolicy {
    /// `run`, `check`, `test`, `silt add`: reuse the lock's pins that are
    /// still the manifest's, resolve the rest, and rewrite the lock when
    /// it changed.
    Update,
    /// `disasm`: never write. A lock entry that is not what the
    /// manifest resolves to is an error; with no lock at all the graph
    /// is resolved in memory.
    ReadOnly,
    /// The language server: as [`LockPolicy::ReadOnly`], and nothing is
    /// fetched, so opening a folder in an editor runs no git and
    /// connects to no host. A git dependency comes from the cache, at
    /// the commit the lock pins or a full `rev` names; one that is not
    /// there is an error that says to run `silt check`, which fetches it.
    Offline,
    /// `silt update`: ignore the lock's pins, resolve every branch and
    /// tag again, and write the lock.
    Refresh,
}

impl LockPolicy {
    /// Whether `silt.lock` is only read: a stale entry is an error.
    fn reads_only(self) -> bool {
        matches!(self, LockPolicy::ReadOnly | LockPolicy::Offline)
    }
}

/// What resolving did to `silt.lock`.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum LockChange {
    /// Not written: it already pinned the graph, or the policy is
    /// [`LockPolicy::ReadOnly`].
    Unchanged,
    /// Written where there was none.
    Created,
    /// Rewritten: it pins other packages or sources.
    Updated,
}

impl LockChange {
    /// Say on stderr that silt.lock was rewritten, if it was.
    pub(crate) fn announce(self) {
        if self == LockChange::Updated {
            eprintln!("Updating silt.lock for the dependencies in silt.toml");
        }
    }
}

/// The checkout of each git package resolved in this process, with what
/// the package is in words and the help that leads out of an error in
/// it: how a terminal names a file in it ([`shown_place`]).
static FETCHED: std::sync::Mutex<Vec<(PathBuf, String, String)>> =
    std::sync::Mutex::new(Vec::new());

/// Note the checkout `root` (canonical) of a git package: what it is
/// (`what`) and the help for an error in it.
fn note_fetched(root: &Path, what: String, help: String) {
    let mut fetched = FETCHED.lock().unwrap_or_else(|e| e.into_inner());
    fetched.retain(|(r, _, _)| r != root);
    fetched.push((root.to_path_buf(), what, help));
}

/// How a terminal names the file `name` when it is in the checkout of a
/// git package resolved in this process: by its path in the package
/// (`src/lib.silt`), with the dependency, its ref and its commit after
/// the place. A checkout is in the cache, far from the package that
/// needs it: its path names neither.
pub(crate) fn shown_place(
    name: &crate::source::SourceName,
) -> Option<crate::diagnostic::ShownPlace> {
    use crate::source::SourceName;
    let (SourceName::Path(path) | SourceName::Manifest(path)) = name else {
        return None;
    };
    let fetched = FETCHED.lock().unwrap_or_else(|e| e.into_inner());
    if fetched.is_empty() {
        return None;
    }
    let canonical = crate::source::canonical_path_lenient(path);
    fetched.iter().find_map(|(root, what, help)| {
        let inner = path
            .strip_prefix(root)
            .or_else(|_| canonical.strip_prefix(root))
            .ok()?;
        let parts: Vec<String> = inner
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        Some(crate::diagnostic::ShownPlace {
            path: parts.join("/"),
            what: what.clone(),
            help: Some(help.clone()),
        })
    })
}

/// Resolve the package graph of the project whose `silt.toml` is in
/// `project_root`, adding every manifest (and the lockfile) to
/// `sources`.
pub fn resolve_packages(
    project_root: &Path,
    policy: LockPolicy,
    sources: &mut SourceMap,
) -> Result<PackageGraph, Vec<Diagnostic>> {
    resolve(project_root, policy, HashSet::new(), sources)
}

/// [`resolve_packages`] under [`LockPolicy::Update`] for `silt update
/// <name>...`: the git dependencies of the project's own `silt.toml`
/// whose keys are `names` are resolved again, as [`LockPolicy::Refresh`]
/// resolves every one (their branch or tag looked up, the commit fetched
/// afresh and pinned), and so is every other package's dependency on the
/// same repository and ref, which takes the same commit; every other
/// package keeps the pin the lock has for it.
pub(crate) fn refresh_packages(
    project_root: &Path,
    names: HashSet<Symbol>,
    sources: &mut SourceMap,
) -> Result<PackageGraph, Vec<Diagnostic>> {
    resolve(project_root, LockPolicy::Update, names, sources)
}

/// [`resolve_packages`], with the dependencies of the project whose keys
/// are `refresh` resolved again ([`refresh_packages`]).
fn resolve(
    project_root: &Path,
    policy: LockPolicy,
    refresh: HashSet<Symbol>,
    sources: &mut SourceMap,
) -> Result<PackageGraph, Vec<Diagnostic>> {
    let root_dir = crate::source::canonical_path(project_root);
    let manifest = Manifest::load(&root_dir.join("silt.toml"), sources).map_err(|d| vec![d])?;
    let lock_path = root_dir.join("silt.lock");
    let existing = match policy {
        LockPolicy::Refresh => None,
        LockPolicy::Update | LockPolicy::ReadOnly | LockPolicy::Offline => {
            Lockfile::load(&lock_path, sources).map_err(|d| vec![d])?
        }
    };

    let mut resolver = Resolver {
        sources,
        policy,
        existing,
        nodes: Vec::new(),
        manifests: Vec::new(),
        locked: Vec::new(),
        via: Vec::new(),
        inside: Vec::new(),
        by_source: HashMap::new(),
        failed: HashSet::new(),
        diagnostics: Vec::new(),
        queue: VecDeque::new(),
        refresh,
        refreshed: Vec::new(),
    };
    let root = resolver.add(
        SourceKey::Path(root_dir.clone()),
        root_dir,
        manifest,
        LockedSource::Local,
        String::new(),
        None,
    );
    while let Some(id) = resolver.queue.pop_front() {
        let entries: Vec<(Symbol, DependencyEntry)> = resolver.manifests[id.0 as usize]
            .dependencies
            .iter()
            .map(|(k, e)| (*k, e.clone()))
            .collect();
        for (key, entry) in entries {
            let reported = resolver.diagnostics.len();
            if let Some(dep) = resolver.resolve_dependency(id, key, &entry) {
                resolver.nodes[id.0 as usize]
                    .deps
                    .push((key, dep, entry.key));
            }
            resolver.lead_to(id, key, &entry, reported);
        }
    }
    resolver.check_one_copy_per_repository();
    resolver.check_key_collisions();
    resolver.check_dependency_targets();
    if !resolver.diagnostics.is_empty() {
        return Err(resolver.diagnostics);
    }

    let fresh = resolver.lockfile();
    let lock = match (policy, &resolver.existing) {
        (LockPolicy::ReadOnly | LockPolicy::Offline, _) => LockChange::Unchanged,
        (LockPolicy::Update, Some(old)) if old.same_pins(&fresh) => LockChange::Unchanged,
        (_, existing) => {
            let created = existing.is_none() && !lock_path.exists();
            if let Err(e) = fresh.write(&lock_path) {
                let root_manifest = resolver.nodes[root.0 as usize].manifest;
                return Err(vec![Diagnostic::error(
                    Code::PackageIo,
                    Span::point(root_manifest, 0),
                    format!(
                        "cannot write {}: {}",
                        crate::source::shown_path(display_path(&lock_path)),
                        escape_for_display(&e.to_string())
                    ),
                )]);
            }
            match created {
                true => LockChange::Created,
                false => LockChange::Updated,
            }
        }
    };
    Ok(PackageGraph {
        root,
        packages: resolver.nodes,
        lock,
    })
}

/// What identifies a package.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum SourceKey {
    /// The canonical path of the package root.
    Path(PathBuf),
    /// The URL (a local one made absolute) and the full commit id.
    Git(String, String),
}

struct Resolver<'a> {
    sources: &'a mut SourceMap,
    policy: LockPolicy,
    existing: Option<Lockfile>,
    /// Indexed by `PackageId`, as are the three below.
    nodes: Vec<PackageNode>,
    manifests: Vec<Manifest>,
    /// The lock entry of each package, without its name and version.
    locked: Vec<(LockedSource, String)>,
    /// The dependency that first reached each package: the package that
    /// declares it and the span of its key. `None` for the root.
    via: Vec<Option<(PackageId, Span)>>,
    /// The git package in whose checkout each package came: a git
    /// package itself, its parent's for a path dependency of one.
    /// `None` for the project and its path dependencies.
    inside: Vec<Option<PackageId>>,
    by_source: HashMap<SourceKey, PackageId>,
    /// Sources whose manifest or sources failed already: reported once.
    failed: HashSet<SourceKey>,
    diagnostics: Vec<Diagnostic>,
    queue: VecDeque<PackageId>,
    /// The keys of the project's own dependencies that are resolved
    /// again although the lock pins them (`silt update <name>`).
    refresh: HashSet<Symbol>,
    /// The repositories ([`repository_form`]) and refs of those dependencies, each with the
    /// commit it was resolved to again: another package's dependency on
    /// the same repository and ref takes that commit too, so that the
    /// graph holds the source once, as after `silt update`.
    refreshed: Vec<(String, GitRef, String)>,
}

impl Resolver<'_> {
    fn add(
        &mut self,
        key: SourceKey,
        root: PathBuf,
        manifest: Manifest,
        locked: LockedSource,
        checksum: String,
        via: Option<(PackageId, Span)>,
    ) -> PackageId {
        let id = PackageId(self.nodes.len() as u32);
        self.nodes.push(PackageNode {
            id,
            name: manifest.package.name,
            src: root.join("src"),
            root,
            manifest: manifest.file,
            deps: Vec::new(),
        });
        self.manifests.push(manifest);
        self.locked.push((locked, checksum));
        self.via.push(via);
        self.inside.push(None);
        self.by_source.insert(key, id);
        self.queue.push_back(id);
        id
    }

    /// The package `entry` (the dependency `key` of `from`) resolves to,
    /// or `None` after reporting why there is none.
    fn resolve_dependency(
        &mut self,
        from: PackageId,
        key: Symbol,
        entry: &DependencyEntry,
    ) -> Option<PackageId> {
        let base = self.nodes[from.0 as usize].root.clone();
        let key_name = intern::resolve(key);
        // The git package in whose checkout `from` came, if it did, and
        // that checkout.
        let inside = self.inside[from.0 as usize];
        let checkout = inside.map(|git| self.nodes[git.0 as usize].root.clone());
        match &entry.source {
            Dependency::Path { path } => {
                let dir = normalize_path(&base.join(path));
                let shown = crate::source::shown_path(path);
                if let Some(checkout) = &checkout
                    && !dir.starts_with(checkout)
                {
                    self.diagnostics.push(outside_checkout_diagnostic(
                        entry.value,
                        &key_name,
                        &shown,
                    ));
                    return None;
                }
                if !dir.exists() {
                    let mut d = Diagnostic::error(
                        Code::DependencyNotFound,
                        entry.value,
                        format!("dependency `{key_name}`: path `{shown}` does not exist"),
                    );
                    // Where it resolves to, when that is not the path as
                    // written.
                    let resolved = crate::source::shown_path(display_path(&dir));
                    if resolved != shown {
                        d = d.with_note(format!(
                            "the path is relative to the directory of this silt.toml and \
                             resolves to {resolved}"
                        ));
                    }
                    self.diagnostics.push(d);
                    return None;
                }
                // Followed: a link here is rejected with the package's
                // other files, by the checksum walk.
                if !dir.join("silt.toml").is_file() {
                    self.diagnostics.push(Diagnostic::error(
                        Code::DependencyNotPackage,
                        entry.value,
                        format!(
                            "dependency `{key_name}`: `{shown}` is not a silt package \
                             (no silt.toml found)"
                        ),
                    ));
                    return None;
                }
                let root = crate::source::canonical_path(&dir);
                // (Through a link, a path inside the checkout can lead
                // out of it.)
                if let Some(checkout) = &checkout
                    && !root.starts_with(checkout)
                {
                    self.diagnostics.push(outside_checkout_diagnostic(
                        entry.value,
                        &key_name,
                        &shown,
                    ));
                    return None;
                }
                if inside.is_some() && checkout.as_ref() == Some(&root) {
                    return inside;
                }
                let project = &self.nodes[0].root;
                let (locked, expected) = match inside {
                    Some(git) => self.locked_inside(git, &root),
                    // Written relative to the project's directory, which
                    // the lockfile is in.
                    None => {
                        let path = crate::lockfile::relative_path(project, &root)
                            .map_or_else(|| root.clone(), PathBuf::from);
                        (LockedSource::Path { path }, None)
                    }
                };
                self.enter(
                    SourceKey::Path(root.clone()),
                    root,
                    locked,
                    expected,
                    from,
                    &key_name,
                    entry,
                )
            }
            Dependency::Git { url, ref_spec } => {
                let written = url;
                if inside.is_some() && git::is_local_git_url(written) {
                    self.diagnostics.push(local_repository_diagnostic(
                        entry.value,
                        &key_name,
                        written,
                    ));
                    return None;
                }
                let url = resolve_git_url(written, &base);
                // The lock names the repository as the manifest does: a
                // relative local URL relative to the project's directory,
                // so a package moved together with it keeps its pin.
                let lock_url = locked_git_url(written, &url, &self.nodes[0].root);
                // A pin is found by the repository, however the lock and
                // the manifest write its URL; the lock then writes the
                // manifest's spelling.
                let repository = repository_form(&url);
                // `silt update` resolves it again: every one, or this
                // dependency of the project named.
                let afresh = self.policy == LockPolicy::Refresh
                    || (from == PackageId(0) && self.refresh.contains(&key));
                // (The project's dependencies come first: a dependency's
                // dependency on a source named is met after it.)
                let refreshed = (self.refreshed.iter())
                    .find(|(u, r, _)| *u == repository && same_ref(ref_spec, r))
                    .map(|(_, _, commit)| commit.clone());
                let pinned = match (afresh, refreshed) {
                    (true, _) => None,
                    (false, Some(commit)) => Some(commit),
                    (false, None) => self.pinned_commit(&repository, ref_spec),
                };
                // (A rev is the same commit when it is resolved again.)
                let pin_moves = pinned.is_some() && !matches!(ref_spec, GitRef::Rev(_));
                let commit = match pinned {
                    Some(commit) => commit,
                    None if self.policy.reads_only() && self.existing.is_some() => {
                        self.diagnostics.push(stale_diagnostic(
                            entry.value,
                            &key_name,
                            "it has no pin for this source",
                        ));
                        return None;
                    }
                    // A branch, a tag or a short rev is resolved over
                    // the network.
                    None if self.policy == LockPolicy::Offline => match ref_spec {
                        GitRef::Rev(rev) if git::is_full_commit_id(rev) => rev.clone(),
                        _ => {
                            self.diagnostics.push(not_fetched_diagnostic(
                                entry.value,
                                &key_name,
                                &url,
                                ref_spec,
                                false,
                            ));
                            return None;
                        }
                    },
                    None => match git::resolve_ref(&url, ref_spec) {
                        Ok(commit) => commit,
                        Err(e) => {
                            let mut d = git_diagnostic(entry.value, &key_name, &url, ref_spec, &e);
                            if let GitError::RefNotFound { .. } = e {
                                d.notes.extend(known_refs_note(&url, ref_spec));
                            }
                            self.diagnostics.push(d);
                            return None;
                        }
                    },
                };
                if afresh && self.policy != LockPolicy::Refresh {
                    self.refreshed
                        .push((repository.clone(), ref_spec.clone(), commit.clone()));
                }
                // A source met before is that package (not fetched
                // again: under `silt update` that would remove the
                // checkout the package was read from).
                let source = SourceKey::Git(url.clone(), commit.clone());
                if let Some(id) = self.by_source.get(&source) {
                    return Some(*id);
                }
                if self.failed.contains(&source) {
                    return None;
                }
                // `silt update` takes nothing from the cache and pins
                // what it fetched; everything else compares the
                // checkout with the lock.
                let (fetched, expected) = match self.policy {
                    _ if afresh => (git::fetch_afresh(&url, &commit), None),
                    // (`LockPolicy::Refresh` fetches every one afresh.)
                    LockPolicy::Update | LockPolicy::ReadOnly | LockPolicy::Refresh => {
                        let expected = self.locked_checksum(&repository, &commit, None);
                        let fetched = git::fetch_pinned(&url, &commit, expected.as_deref());
                        (fetched, expected)
                    }
                    LockPolicy::Offline => {
                        let expected = self.locked_checksum(&repository, &commit, None);
                        match git::cached_checkout(&url, &commit, expected.as_deref()) {
                            Some(dir) => (Ok(dir), expected),
                            None => {
                                self.diagnostics.push(not_fetched_diagnostic(
                                    entry.value,
                                    &key_name,
                                    &url,
                                    ref_spec,
                                    true,
                                ));
                                return None;
                            }
                        }
                    }
                };
                let root = match fetched {
                    Ok(root) => crate::source::canonical_path(&root),
                    Err(e) => {
                        let mut d = git_diagnostic(entry.value, &key_name, &url, ref_spec, &e);
                        if pin_moves && matches!(e, GitError::RefNotFound { .. }) {
                            d = d
                                .with_note(
                                    "silt.lock pins this commit, and the repository does not have \
                                     it any more",
                                )
                                .with_help("run `silt update` to pin the commit there is now");
                        }
                        self.diagnostics.push(d);
                        return None;
                    }
                };
                // A rev is pinned as the full commit it resolved to; the
                // lock writes it as `rev` alone.
                let ref_spec = match ref_spec {
                    GitRef::Rev(_) => GitRef::Rev(commit.clone()),
                    other => other.clone(),
                };
                let locked = LockedSource::Git {
                    url: lock_url,
                    ref_spec,
                    resolved_sha: commit.clone(),
                    path: None,
                };
                self.enter(source, root, locked, expected, from, &key_name, entry)
            }
        }
    }

    /// The package at `root`, entering it into the graph the first time
    /// its source is met. `expected` is the checksum its sources must
    /// have, if the lock pins one.
    #[allow(clippy::too_many_arguments)]
    fn enter(
        &mut self,
        source: SourceKey,
        root: PathBuf,
        locked: LockedSource,
        expected: Option<String>,
        from: PackageId,
        key_name: &str,
        entry: &DependencyEntry,
    ) -> Option<PackageId> {
        if let Some(id) = self.by_source.get(&source) {
            return Some(*id);
        }
        if self.failed.contains(&source) {
            return None;
        }
        let checksum = match crate::lockfile::checksum_path_source(&root) {
            Ok(checksum) => checksum,
            Err(ChecksumError::Symlink(path)) => {
                self.diagnostics
                    .push(symlink_diagnostic(entry.value, key_name, &path));
                self.failed.insert(source);
                return None;
            }
            Err(ChecksumError::Io(e)) => {
                self.diagnostics.push(Diagnostic::error(
                    Code::PackageIo,
                    entry.value,
                    format!(
                        "dependency `{key_name}`: cannot read its sources: {}",
                        escape_for_display(&crate::diagnostic::io_error_text(&e))
                    ),
                ));
                self.failed.insert(source);
                return None;
            }
        };
        if let Some(expected) = expected
            && expected != checksum
        {
            // (A package in the checkout of another goes with all of it:
            // what is fetched again is the commit.)
            let checkout = match (locked.directory(), self.inside[from.0 as usize]) {
                (Some(_), Some(git)) => &self.nodes[git.0 as usize].root,
                _ => &root,
            };
            let d =
                checksum_diagnostic(entry.value, key_name, &expected, &checksum, &root, checkout);
            self.diagnostics.push(d);
            self.failed.insert(source);
            return None;
        }
        if let Some((what, help)) = self.fetched_words(from, key_name, &locked) {
            note_fetched(&root, what, help);
        }
        let manifest = match Manifest::load(&root.join("silt.toml"), self.sources) {
            Ok(manifest) => manifest,
            Err(d) => {
                self.diagnostics.push(d);
                self.failed.insert(source);
                return None;
            }
        };
        if self.policy.reads_only()
            && let Some(lock) = &self.existing
        {
            let name = intern::resolve(manifest.package.name);
            let entries: Vec<&LockedPackage> =
                lock.packages.iter().filter(|p| p.name == name).collect();
            let project = &self.nodes[0].root;
            if !entries.iter().any(|p| p.source == locked) {
                // An entry that pins this repository at this ref and
                // commit, its URL written another way, keeps its pin
                // under `silt check`, which writes the manifest's
                // spelling; `silt update` would move every pin.
                let respelled = match &locked {
                    LockedSource::Git {
                        url,
                        ref_spec,
                        resolved_sha,
                        path: None,
                    } => self.in_lock(
                        &crate::lockfile::repository_from(url, project),
                        |p, locked_url, locked_ref, locked_sha| {
                            (p.name == name
                                && p.source.directory().is_none()
                                && locked_sha == resolved_sha.as_str()
                                && same_ref(ref_spec, locked_ref))
                            .then(|| locked_url.to_string())
                        },
                    ),
                    _ => None,
                };
                let d = match respelled {
                    Some(locked_url) => respelled_diagnostic(entry.value, key_name, &locked_url),
                    None if entries.is_empty() => {
                        stale_diagnostic(entry.value, key_name, "it has no pin for this source")
                    }
                    None => stale_diagnostic(
                        entry.value,
                        key_name,
                        "it pins another source than this one",
                    ),
                };
                self.diagnostics.push(d);
                self.failed.insert(source);
                return None;
            }
        }
        // Only what came over git has its checksum pinned: a path
        // dependency of the project is live, its sources change as you
        // work on them. A git package's dependencies stay inside its
        // checkout, a path dependency's inside the checkout its parent
        // came in.
        let is_git_package = matches!(locked, LockedSource::Git { path: None, .. });
        let pinned = match locked {
            LockedSource::Git { .. } => checksum,
            LockedSource::Local | LockedSource::Path { .. } => String::new(),
        };
        let id = self.add(
            source,
            root,
            manifest,
            locked,
            pinned,
            Some((from, entry.key)),
        );
        self.inside[id.0 as usize] = match is_git_package {
            true => Some(id),
            false => self.inside[from.0 as usize],
        };
        Some(id)
    }

    /// The source of the package whose root `root` is in the checkout of
    /// the git package `git`, as the lock writes it (that package's, and
    /// the directory in it), and the checksum the lock pins for it. (None
    /// for a checkout that was fetched afresh: `silt update` pins what it
    /// fetched.)
    fn locked_inside(&self, git: PackageId, root: &Path) -> (LockedSource, Option<String>) {
        let checkout = &self.nodes[git.0 as usize].root;
        let directory = crate::lockfile::relative_path(checkout, root);
        let mut locked = self.locked[git.0 as usize].0.clone();
        let LockedSource::Git {
            url,
            resolved_sha,
            path,
            ..
        } = &mut locked
        else {
            unreachable!("only a git package has a checkout")
        };
        *path = directory;
        let repository = crate::lockfile::repository_from(url, &self.nodes[0].root);
        let afresh = (self.refreshed.iter())
            .any(|(fetched, _, commit)| *fetched == repository && commit == resolved_sha);
        let expected = match afresh {
            true => None,
            false => self.locked_checksum(&repository, resolved_sha, path.as_deref()),
        };
        (locked, expected)
    }

    /// Whether the existing lock's git URL `locked` names `repository`
    /// (a [`repository_form`]), however each is written.
    fn locks_repository(&self, locked: &str, repository: &str) -> bool {
        crate::lockfile::repository_from(locked, &self.nodes[0].root) == repository
    }

    /// What `pick` takes of the first git entry of the existing lock
    /// (given with its URL, ref and commit) that pins `repository` (a
    /// [`repository_form`]), by any spelling of its URL.
    fn in_lock<T>(
        &self,
        repository: &str,
        pick: impl Fn(&LockedPackage, &str, &GitRef, &str) -> Option<T>,
    ) -> Option<T> {
        let lock = self.existing.as_ref()?;
        lock.packages.iter().find_map(|p| match &p.source {
            LockedSource::Git {
                url,
                ref_spec,
                resolved_sha,
                ..
            } => pick(p, url, ref_spec, resolved_sha)
                .filter(|_| self.locks_repository(url, repository)),
            _ => None,
        })
    }

    /// The checksum the existing lock pins for the package in the checkout
    /// of `repository` (a [`repository_form`]) at `commit`: the one at
    /// its root, or in its directory `directory`.
    fn locked_checksum(
        &self,
        repository: &str,
        commit: &str,
        directory: Option<&str>,
    ) -> Option<String> {
        self.in_lock(repository, |p, _, _, sha| {
            (sha == commit && p.source.directory() == directory).then(|| p.checksum.clone())
        })
    }

    /// The commit the existing lock pins `repository` (a
    /// [`repository_form`]) at `ref_spec` to, when it has an entry of
    /// it with a matching ref.
    fn pinned_commit(&self, repository: &str, ref_spec: &GitRef) -> Option<String> {
        self.in_lock(repository, |_, _, locked_ref, sha| {
            same_ref(ref_spec, locked_ref).then(|| sha.to_string())
        })
    }

    /// `DuplicatePackage` for every repository that two packages come
    /// from (two commits of it, or one commit by two spellings of its
    /// URL). Two packages of one name from different sources are not
    /// one: each is known by its source.
    fn check_one_copy_per_repository(&mut self) {
        let mut by_repository: HashMap<String, Vec<PackageId>> = HashMap::new();
        for node in &self.nodes {
            if let Some((repository, _)) = self.repository(node.id) {
                by_repository.entry(repository).or_default().push(node.id);
            }
        }
        let mut repositories: Vec<Vec<PackageId>> = by_repository
            .into_values()
            .filter(|ids| ids.len() > 1)
            .map(|mut ids| {
                ids.sort();
                ids
            })
            .collect();
        repositories.sort_by_key(|ids| ids[1]);
        for ids in repositories {
            // By the name of the package that the graph reached first.
            let name = intern::resolve(self.nodes[ids[0].0 as usize].name);
            // The last is never the root, which is the first package.
            let last = *ids.last().expect("two or more");
            let (_, at) = self.via[last.0 as usize].expect("only the root has no parent");
            let mut d = Diagnostic::error(
                Code::DuplicatePackage,
                at,
                self.duplicate_message(&name, &ids),
            );
            for &id in &ids {
                // The last key of the last chain is the primary span.
                d.labels
                    .extend(self.chain(id).into_iter().filter(|(span, _)| *span != at));
                let own = intern::resolve(self.nodes[id.0 as usize].name);
                d.notes.push(self.source_note(&own, id));
            }
            d.help.push(self.one_copy_help(&ids));
            self.diagnostics.push(d);
        }
    }

    /// What `DuplicatePackage` says of the packages `ids` of one
    /// repository (however its URL is written), the first named `name`:
    /// that it is required at several commits, or at one by URLs written
    /// in different ways.
    fn duplicate_message(&self, name: &str, ids: &[PackageId]) -> String {
        let found: Vec<(String, String)> =
            (ids.iter()).filter_map(|id| self.repository(*id)).collect();
        let mut commits: Vec<&String> = found.iter().map(|(_, commit)| commit).collect();
        commits.sort();
        commits.dedup();
        let count = count_word(commits.len());
        if commits.len() == 1 {
            // (One commit by two URLs that name one repository.)
            return format!(
                "`{name}` is required from one repository, its URL written in different ways"
            );
        }
        // Each by the dependency that requires it, the package that
        // declares that and its ref, in the order of the keys.
        let mut each: Vec<(String, String, String, &String)> = ids
            .iter()
            .zip(&found)
            .map(|(id, (_, commit))| {
                let parent = match self.via[id.0 as usize] {
                    Some((parent, _)) => intern::resolve(self.nodes[parent.0 as usize].name),
                    None => intern::resolve(self.nodes[id.0 as usize].name),
                };
                let pin = match &self.locked[id.0 as usize].0 {
                    LockedSource::Git {
                        ref_spec: ref_spec @ (GitRef::Branch(name) | GitRef::Tag(name)),
                        ..
                    } => format!(", {} `{}`", ref_spec.kind(), escape_for_display(name)),
                    _ => String::new(),
                };
                (self.via_key(*id), parent.to_string(), pin, commit)
            })
            .collect();
        each.sort();
        let each: Vec<String> = each
            .into_iter()
            .map(|(key, parent, pin, commit)| {
                format!(
                    "{} (dependency `{key}` of `{parent}`{pin})",
                    &commit[..commit.len().min(7)]
                )
            })
            .collect();
        format!(
            "`{name}` is required at {count} commits: {}",
            and_list(&each)
        )
    }

    /// What to do about the packages `ids` of one repository: require it
    /// at one ref, or, where they are one commit, write its URL one way.
    fn one_copy_help(&self, ids: &[PackageId]) -> String {
        let mut commits: Vec<String> = (ids.iter())
            .filter_map(|id| self.repository(*id))
            .map(|(_, commit)| commit)
            .collect();
        commits.sort();
        commits.dedup();
        if commits.len() == 1 {
            return "a graph holds one copy of a repository: write its URL one way in every \
                    dependency on it"
                .to_string();
        }
        let url = match &self.locked[ids[0].0 as usize].0 {
            LockedSource::Git { url, .. } => crate::git::display_url(url),
            _ => "the repository".to_string(),
        };
        format!(
            "a graph holds one copy of a repository: require {url} at the same branch, tag or \
             rev in every dependency on it"
        )
    }

    /// The repository of the git package `id`, in one form however its
    /// URL is written ([`repository_form`]), and its commit; `None` for
    /// a path package.
    fn repository(&self, id: PackageId) -> Option<(String, String)> {
        self.by_source
            .iter()
            .find_map(|(source, found)| match source {
                SourceKey::Git(url, commit) if *found == id => {
                    Some((repository_form(url), commit.clone()))
                }
                _ => None,
            })
    }

    /// What the git package at `locked`, the dependency `key` of `from`,
    /// is in words, and the help for an error in its code; `None` for
    /// another package (one in the checkout of a git package is named by
    /// that one: its files are among that one's). The help names what this
    /// package's own files can change: the ref of the dependency in the
    /// silt.toml that declares it, or, for one that comes with a fetched
    /// package, the ref of that package in the silt.toml that declares it.
    fn fetched_words(
        &self,
        from: PackageId,
        key: &str,
        locked: &LockedSource,
    ) -> Option<(String, String)> {
        let LockedSource::Git {
            ref_spec,
            resolved_sha,
            path: None,
            ..
        } = locked
        else {
            return None;
        };
        let commit = &resolved_sha[..resolved_sha.len().min(7)];
        let pin = match ref_spec {
            GitRef::Rev(_) => format!(" at {commit}"),
            GitRef::Branch(name) | GitRef::Tag(name) => format!(
                ", {} `{}` at {commit}",
                ref_spec.kind(),
                escape_for_display(name)
            ),
        };
        let root = PackageId(0);
        if from == root {
            return Some((
                format!("dependency `{key}`{pin}"),
                format!(
                    "the error is in the dependency `{key}`, not in this package: pin another \
                     branch, tag or rev of it in silt.toml, or have it fixed in its repository"
                ),
            ));
        }
        let parent = self.via_key(from);
        // The first package on the way up that this package's own files
        // declare: the dependency itself when `from` is local, else the
        // fetched package it comes with.
        let (target, declarer) = if self.inside[from.0 as usize].is_none() {
            (key.to_string(), from)
        } else {
            let mut at = from;
            loop {
                let (up, _) = self.via[at.0 as usize]?;
                if self.inside[up.0 as usize].is_none() {
                    break (self.via_key(at), up);
                }
                at = up;
            }
        };
        let manifest = if declarer == root {
            "silt.toml".to_string()
        } else {
            crate::source::shown_path(display_path(
                &self.nodes[declarer.0 as usize].root.join("silt.toml"),
            ))
        };
        let it = if target == key {
            "it".to_string()
        } else {
            format!("`{target}`")
        };
        Some((
            format!("dependency `{key}` of `{parent}`{pin}"),
            format!(
                "the error is in `{key}`, a dependency of `{parent}`, not in this package: pin \
                 another branch, tag or rev of {it} in {manifest}, or have it fixed in its repository"
            ),
        ))
    }

    /// The key of the dependency that first reached `id`; its name for the
    /// root.
    fn via_key(&self, id: PackageId) -> String {
        let key = self.via[id.0 as usize].and_then(|(parent, span)| {
            self.nodes[parent.0 as usize]
                .deps
                .iter()
                .find(|(_, _, at)| *at == span)
                .map(|(key, _, _)| *key)
        });
        intern::resolve(key.unwrap_or(self.nodes[id.0 as usize].name)).to_string()
    }

    /// Each problem reported from `diagnostics[reported..]` while the
    /// dependency `key` (`entry`) of `from` was resolved gets the way to
    /// it from the project: the dependency lines from the project's
    /// `silt.toml` down to `from`, and the line of `key` itself when the
    /// problem is in the dependency's own files (its `silt.toml`). So
    /// the project's own line that leads to an error in a dependency is
    /// marked too.
    fn lead_to(&mut self, from: PackageId, key: Symbol, entry: &DependencyEntry, reported: usize) {
        let own = self.nodes[from.0 as usize].manifest;
        let mut way = match self.via[from.0 as usize] {
            Some(_) => self.chain(from),
            None => Vec::new(),
        };
        way.push((
            entry.key,
            format!(
                "`{}` depends on `{}` here",
                intern::resolve(self.nodes[from.0 as usize].name),
                intern::resolve(key)
            ),
        ));
        for d in &mut self.diagnostics[reported..] {
            // (A problem at the dependency's line of `from` is at that
            // line already.)
            let at_line = d.span.file == own;
            let labels = way
                .iter()
                .take(if at_line { way.len() - 1 } else { way.len() })
                .filter(|(span, _)| *span != d.span && !d.labels.iter().any(|(s, _)| s == span))
                .cloned()
                .collect::<Vec<_>>();
            d.labels.extend(labels);
        }
    }

    /// The dependency chain from the root to `id`, as labels on the keys
    /// that make it up; for the root, its name.
    fn chain(&self, id: PackageId) -> Vec<(Span, String)> {
        let mut labels = Vec::new();
        let mut at = id;
        while let Some((parent, span)) = self.via[at.0 as usize] {
            // By the key written there, where it is not the package's
            // name.
            let (parent_name, name) = (
                intern::resolve(self.nodes[parent.0 as usize].name),
                intern::resolve(self.nodes[at.0 as usize].name),
            );
            let key = self.via_key(at);
            labels.push((
                span,
                match key == name {
                    true => format!("`{parent_name}` depends on `{name}` here"),
                    false => format!("`{parent_name}` depends on `{name}` as `{key}` here"),
                },
            ));
            at = parent;
        }
        if labels.is_empty() {
            let manifest = &self.manifests[id.0 as usize];
            labels.push((manifest.package.name_span, "the package itself".to_string()));
        }
        labels.reverse();
        labels
    }

    /// The note that says where the package `id`, named `name`, comes
    /// from.
    fn source_note(&self, name: &str, id: PackageId) -> String {
        match &self.locked[id.0 as usize].0 {
            LockedSource::Local => format!("`{name}` (this package)"),
            // A path package by its manifest, whose path is shown as every
            // `silt.toml` is.
            LockedSource::Path { .. } => format!(
                "`{name}` from {}",
                escape_for_display(
                    &display_path(&self.nodes[id.0 as usize].root.join("silt.toml"))
                        .display()
                        .to_string(),
                )
            ),
            LockedSource::Git {
                url, resolved_sha, ..
            } => format!(
                "`{name}` from {} at {resolved_sha}",
                crate::git::display_url(url)
            ),
        }
    }

    /// `DependencyKeyCollision` for every key that is also a module of
    /// the package that declares it.
    fn check_key_collisions(&mut self) {
        for node in &self.nodes {
            for (key, _, span) in &node.deps {
                let key = intern::resolve(*key);
                if node.src.join(format!("{key}.silt")).is_file() {
                    self.diagnostics.push(
                        Diagnostic::error(
                            Code::DependencyKeyCollision,
                            *span,
                            format!(
                                "dependency key `{key}` is also the name of the module \
                                 `src/{key}.silt`"
                            ),
                        )
                        .with_help(format!(
                            "`import {key}` must mean one thing: rename the dependency key \
                             or the module"
                        )),
                    );
                }
            }
        }
    }

    /// `DependencyTwice` for every dependency of a package on itself, and
    /// for every key of a package that names a package an earlier key
    /// names: `import` of one package goes by one name.
    fn check_dependency_targets(&mut self) {
        for node in &self.nodes {
            let mut first_key: HashMap<PackageId, Symbol> = HashMap::new();
            // In the order the keys are written.
            let mut deps: Vec<&(Symbol, PackageId, Span)> = node.deps.iter().collect();
            deps.sort_by_key(|(_, _, span)| span.start);
            for (key, dep, span) in deps {
                let message = if *dep == node.id {
                    format!("a package cannot depend on itself: `{key}` is this package")
                } else if let Some(first) = first_key.get(dep) {
                    format!("`{key}` and `{first}` name the same package: keep one")
                } else {
                    first_key.insert(*dep, *key);
                    continue;
                };
                self.diagnostics
                    .push(Diagnostic::error(Code::DependencyTwice, *span, message));
            }
        }
    }

    /// The lockfile that pins this graph.
    fn lockfile(&self) -> Lockfile {
        let packages: Vec<LockedPackage> = self
            .nodes
            .iter()
            .zip(&self.manifests)
            .zip(&self.locked)
            .map(|((node, manifest), (source, checksum))| LockedPackage {
                name: intern::resolve(node.name),
                version: manifest.package.version.clone(),
                source: source.clone(),
                checksum: checksum.clone(),
            })
            .collect();
        Lockfile::new(packages)
    }
}

/// `items` as a message lists them: `a`, `a and b`, `a, b and c`.
fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The git URL `url` (a local one made absolute) in one form for each
/// repository: a local one by the canonical path of the git directory
/// git opens for it ([`git_directory`]: `r` for `r.git`, a working
/// repository for its `.git`), whether written as a path or a
/// `file://` URL (with a host and a user or not, which git does not
/// read: [`file_url_path`]), with or without a `/` at its end;
/// any other without a user and password (`https://ann@host/r.git` is
/// `https://host/r.git`) and without a `/` at its end.
pub(crate) fn repository_form(url: &str) -> String {
    let Some(path) = local_repository_path(url) else {
        return git::without_userinfo(url).trim_end_matches('/').to_string();
    };
    let canonical = git_directory(&path).unwrap_or(path);
    let shown = canonical.display().to_string();
    match shown.trim_end_matches(['/', '\\']) {
        "" => shown,
        trimmed => trimmed.to_string(),
    }
}

/// The canonical path that the local git URL `url` (absolute) names;
/// `None` for a URL of the network.
fn local_repository_path(url: &str) -> Option<PathBuf> {
    if !git::is_local_git_url(url) {
        return None;
    }
    let path = match url.strip_prefix("file://") {
        Some(rest) => file_url_path(rest, cfg!(windows)),
        None => url.to_string(),
    };
    Some(crate::source::canonical_path_lenient(Path::new(&path)))
}

/// Whether `url` names a repository on this machine that is not there
/// (moved, deleted, on a drive not mounted).
pub(crate) fn is_missing_local_repository(url: &str) -> bool {
    local_repository_path(url).is_some_and(|path| git_directory(&path).is_none())
}

/// The git directory that git opens for the local repository at the
/// canonical `path`, canonical: the first of `<path>/.git`, `<path>`,
/// `<path>.git/.git` and `<path>.git` that is one, in the order git
/// looks a local URL up. A `.git` file (of a linked worktree, of a
/// submodule) names the directory, and a linked worktree's directory
/// that of its repository (its `commondir`), whose branches and tags
/// it shares. `None` when none of them is a git directory.
fn git_directory(path: &Path) -> Option<PathBuf> {
    let with_git = |path: &Path| {
        let mut text = path.as_os_str().to_owned();
        text.push(".git");
        PathBuf::from(text)
    };
    let candidates = [
        path.join(".git"),
        path.to_path_buf(),
        with_git(path).join(".git"),
        with_git(path),
    ];
    let found = candidates.into_iter().find_map(|candidate| {
        let metadata = std::fs::metadata(&candidate).ok()?;
        if metadata.is_file() {
            // `gitdir: <dir>`, relative to the file's directory.
            let text = std::fs::read_to_string(&candidate).ok()?;
            let named = text.strip_prefix("gitdir:")?.trim();
            let dir = candidate.parent()?.join(named);
            return common_git_directory(&dir);
        }
        common_git_directory(&candidate)
    })?;
    Some(crate::source::canonical_path_lenient(&found))
}

/// The directory that holds the objects and refs of the git directory
/// `dir` (its `commondir` for a linked worktree's, else `dir`), when
/// `dir` is a git directory: a `HEAD` file and those two directories.
fn common_git_directory(dir: &Path) -> Option<PathBuf> {
    if !dir.join("HEAD").is_file() {
        return None;
    }
    let common = match std::fs::read_to_string(dir.join("commondir")) {
        Ok(text) => dir.join(text.trim()),
        Err(_) => dir.to_path_buf(),
    };
    (common.join("objects").is_dir() && common.join("refs").is_dir()).then_some(common)
}

/// The path that a `file://` URL names, `rest` the part after its
/// `//`, as git reads it on Windows (`windows`) or elsewhere: what
/// follows the host, which git does not read, nor a user and password
/// in front of it (`file://localhost/srv/r` and
/// `file://ann@localhost/srv/r` name `/srv/r`, as `file:///srv/r`
/// does). On Windows a drive comes after the `//` or the `/`
/// (`file://C:/repo` and `file:///C:/repo` name `C:/repo`), and a host
/// is the server of a UNC path (`file://server/share/r` names
/// `//server/share/r`). Its escapes are read first, as git reads them
/// (`file:///srv/u%61` names `/srv/ua`).
fn file_url_path(rest: &str, windows: bool) -> String {
    let rest = &percent_decoded(rest);
    let drive = |path: &str| path.as_bytes().get(1) == Some(&b':');
    if windows {
        return match rest.strip_prefix('/') {
            Some(path) if drive(path) => path.to_string(),
            Some(_) => rest.to_string(),
            None if drive(rest) => rest.to_string(),
            None => format!("//{rest}"),
        };
    }
    match rest.find('/') {
        Some(slash) => rest[slash..].to_string(),
        None => rest.to_string(),
    }
}

/// `text` with each escape `%` and two hex digits read as the byte it
/// names, as git reads a URL; another `%` stays. A text whose bytes are
/// then no UTF-8 stays as it is.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |at: usize| (bytes.get(at)).and_then(|b| (*b as char).to_digit(16));
        match (bytes[i], hex(i + 1), hex(i + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                i += 3;
            }
            (byte, ..) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// `n` as a word for a message: "two", "three", ... .
fn count_word(n: usize) -> String {
    match n {
        2 => "two".into(),
        3 => "three".into(),
        4 => "four".into(),
        n => n.to_string(),
    }
}

/// Whether the lock's `locked` ref pins the manifest's `wanted`: the same
/// branch or tag, or, for a rev, a full commit id that the manifest's
/// rev is (a prefix of).
fn same_ref(wanted: &GitRef, locked: &GitRef) -> bool {
    match (wanted, locked) {
        (GitRef::Rev(rev), GitRef::Rev(commit)) => {
            git::is_valid_sha_shape(rev) && commit.starts_with(rev.as_str())
        }
        (GitRef::Branch(a), GitRef::Branch(b)) | (GitRef::Tag(a), GitRef::Tag(b)) => a == b,
        _ => false,
    }
}

/// A git URL as written in the manifest at `base`: a relative local path
/// (`./x`, `../x`) made absolute against `base`, any other URL as it is.
fn resolve_git_url(url: &str, base: &Path) -> String {
    if url.starts_with("./") || url.starts_with("../") {
        normalize_path(&base.join(url)).display().to_string()
    } else {
        url.to_string()
    }
}

/// The URL the lock writes for a git dependency written `written` in a
/// manifest and resolved to `resolved`: a relative local URL (`./x`,
/// `../x`) relative to the project's directory `project`, as a path
/// dependency is, any other URL as it is.
fn locked_git_url(written: &str, resolved: &str, project: &Path) -> String {
    if !(written.starts_with("./") || written.starts_with("../")) {
        return written.to_string();
    }
    crate::lockfile::local_url(project, Path::new(resolved)).unwrap_or_else(|| resolved.to_string())
}

/// A git failure at the dependency `key` on `url` at `ref_spec`: git's
/// message, then its own output as notes, each line marked as git's; a
/// symbolic link in the checkout as at every other dependency.
fn git_diagnostic(at: Span, key: &str, url: &str, ref_spec: &GitRef, err: &GitError) -> Diagnostic {
    if let GitError::Symlink { path } = err {
        return symlink_diagnostic(at, key, path);
    }
    // `GitError`'s rendering escapes every value and puts git's output
    // on lines of its own.
    let rendered = err.to_string();
    let mut lines = rendered.lines();
    let head = lines.next().unwrap_or_default();
    let mut d = Diagnostic::error(
        Code::GitDependency,
        at,
        format!(
            "git dependency `{key}` (`{}`, {} = `{}`): {head}",
            crate::git::display_url(url),
            ref_spec.kind(),
            escape_for_display(ref_spec.as_ref_string())
        ),
    );
    // Each line of git's output is a note of its own; the renderer puts
    // it after `= note:`, so the indent it has as a line of the message
    // is dropped: `= note: git: fatal: ...`.
    d.notes
        .extend(lines.map(|line| line.trim_start().to_string()));
    d
}

/// For a branch or a tag `ref_spec` that `url` does not have: which
/// it has, the last few in the order of versions. `None` for a rev, or
/// when git cannot list them.
fn known_refs_note(url: &str, ref_spec: &GitRef) -> Option<String> {
    const SHOWN: usize = 5;
    let (tags, word) = match ref_spec {
        GitRef::Tag(_) => (true, "tags"),
        GitRef::Branch(_) => (false, "branches"),
        GitRef::Rev(_) => return None,
    };
    let names = git::remote_ref_names(url, tags).ok()?;
    if names.is_empty() {
        return Some(format!("the repository has no {word}"));
    }
    let shown = &names[names.len().saturating_sub(SHOWN)..];
    let list = shown
        .iter()
        .map(|name| format!("`{}`", escape_for_display(name)))
        .collect::<Vec<_>>()
        .join(", ");
    Some(match names.len() > SHOWN {
        true => format!("{word} there: {list} (the last {SHOWN} of {})", names.len()),
        false => format!("{word} there: {list}"),
    })
}

/// The git dependency `key` on `url` at `ref_spec` is not in the cache,
/// or (not `pinned`) silt.lock pins no commit for it, which the language
/// server, fetching nothing, cannot resolve a branch or a tag to. (A
/// project that `silt check` refuses has no lock written: its
/// dependencies may be in the cache, unpinned.)
fn not_fetched_diagnostic(
    at: Span,
    key: &str,
    url: &str,
    ref_spec: &GitRef,
    pinned: bool,
) -> Diagnostic {
    let what = match pinned {
        true => "not fetched: run `silt check`",
        false => {
            "not fetched or not pinned in silt.lock: run `silt check`, which fetches it and \
             pins its commit, or says why it cannot"
        }
    };
    Diagnostic::error(
        Code::GitDependency,
        at,
        format!(
            "git dependency `{key}` (`{}`, {} = `{}`): {what}",
            crate::git::display_url(url),
            ref_spec.kind(),
            escape_for_display(ref_spec.as_ref_string())
        ),
    )
    .with_note(
        "the language server fetches nothing; `silt check`, `silt run` and `silt test` \
         fetch the dependencies of silt.toml",
    )
}

/// The path dependency `key`, written `shown`, of a package that came
/// over git leads out of its checkout.
fn outside_checkout_diagnostic(at: Span, key: &str, shown: &str) -> Diagnostic {
    Diagnostic::error(
        Code::DependencyOutsideCheckout,
        at,
        format!(
            "dependency `{key}`: path `{shown}` is outside the checkout of this package, \
             which was fetched over git"
        ),
    )
    .with_help(
        "a package fetched over git reads only its own files: its path dependencies must be \
         inside its checkout",
    )
}

/// The git dependency `key` of a package that came over git names a
/// repository on this machine, `url`.
fn local_repository_diagnostic(at: Span, key: &str, url: &str) -> Diagnostic {
    Diagnostic::error(
        Code::DependencyOutsideCheckout,
        at,
        format!(
            "git dependency `{key}`: `{}` is a repository on this machine, and this package \
             was fetched over git",
            crate::git::display_url(url)
        ),
    )
    .with_help(
        "a package fetched over git reads only its own files: its git dependencies must be \
         network URLs (`https://`, `ssh://`, `git://`)",
    )
}

fn symlink_diagnostic(at: Span, key: &str, path: &Path) -> Diagnostic {
    Diagnostic::error(
        Code::SymlinkInDependency,
        at,
        format!(
            "dependency `{key}` contains a symbolic link: `{}`",
            crate::source::shown_path(path)
        ),
    )
    .with_help("a dependency's files must be its own; replace the link with the file")
}

/// The sources in `root` of the dependency `key`, which came in the
/// checkout `checkout`, have not the checksum the lock pins.
fn checksum_diagnostic(
    at: Span,
    key: &str,
    expected: &str,
    found: &str,
    root: &Path,
    checkout: &Path,
) -> Diagnostic {
    let root = crate::source::shown_path(display_path(root));
    let checkout = crate::source::shown_path(display_path(checkout));
    Diagnostic::error(
        Code::LockfileChecksum,
        at,
        format!("dependency `{key}`: its checkout does not match the checksum in silt.lock"),
    )
    .with_note(format!("silt.lock: {}", escape_for_display(expected)))
    .with_note(format!("found:     {found} in {root}"))
    .with_help(format!(
        "delete {checkout} so that the commit is fetched again; if the checksum still \
         differs, silt.lock was changed: restore it, or run `silt update`, which looks \
         every branch and tag up again"
    ))
}

/// The lock has no entry for the dependency `key` as the manifests have
/// it. The way out is a command that writes the lock and keeps its pins,
/// not `silt update`, which moves them.
fn stale_diagnostic(at: Span, key: &str, reason: &str) -> Diagnostic {
    Diagnostic::error(
        Code::LockfileStale,
        at,
        format!("silt.lock is out of date for dependency `{key}`: {reason}"),
    )
    .with_help(
        "run `silt check` to write silt.lock again; every pin in it that silt.toml still \
         asks for is kept",
    )
}

/// The lock pins the dependency `key`'s repository at its ref, its URL
/// written `locked_url`, another spelling than the manifest's: a
/// command that writes the lock writes the manifest's and keeps the pin.
fn respelled_diagnostic(at: Span, key: &str, locked_url: &str) -> Diagnostic {
    Diagnostic::error(
        Code::LockfileStale,
        at,
        format!(
            "silt.lock writes the URL of dependency `{key}` another way than silt.toml: `{}`",
            crate::git::display_url(locked_url)
        ),
    )
    .with_help("run `silt check` to write it as silt.toml does; the commit silt.lock pins is kept")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rev_prefix_is_pinned_by_the_commit_it_starts() {
        let commit = "abcdef1".to_string() + &"0".repeat(33);
        assert!(same_ref(
            &GitRef::Rev("abcdef1".into()),
            &GitRef::Rev(commit.clone())
        ));
        assert!(same_ref(
            &GitRef::Rev(commit.clone()),
            &GitRef::Rev(commit.clone())
        ));
        assert!(!same_ref(
            &GitRef::Rev("abcdef2".into()),
            &GitRef::Rev(commit.clone())
        ));
        // A tag is never a rev, whatever its name.
        assert!(!same_ref(
            &GitRef::Tag("abcdef1".into()),
            &GitRef::Rev(commit)
        ));
        assert!(same_ref(
            &GitRef::Branch("main".into()),
            &GitRef::Branch("main".into())
        ));
        assert!(!same_ref(
            &GitRef::Branch("main".into()),
            &GitRef::Tag("main".into())
        ));
    }

    /// The path of a `file://` URL is what git reads: past its host and
    /// user, and on Windows a drive, or a host as the server of a UNC
    /// path. FAILS on the base: `file://localhost/srv/r` was the
    /// relative path `localhost/srv/r`.
    #[test]
    fn a_file_url_names_the_path_git_reads() {
        for (rest, unix, windows) in [
            ("/srv/r", "/srv/r", "/srv/r"),
            ("localhost/srv/r", "/srv/r", "//localhost/srv/r"),
            (
                "ann:pw@localhost/srv/r",
                "/srv/r",
                "//ann:pw@localhost/srv/r",
            ),
            ("/C:/repo", "/C:/repo", "C:/repo"),
            ("C:/repo", "/repo", "C:/repo"),
            ("/srv/u%61%2fb", "/srv/ua/b", "/srv/ua/b"),
            ("/srv/a%zz%4", "/srv/a%zz%4", "/srv/a%zz%4"),
            ("/srv/%ff", "/srv/%ff", "/srv/%ff"),
        ] {
            assert_eq!(file_url_path(rest, false), unix, "{rest}");
            assert_eq!(file_url_path(rest, true), windows, "{rest}");
        }
    }

    /// One repository has one form, however its URL is written.
    #[cfg(unix)]
    #[test]
    fn a_repository_has_one_form_however_its_url_is_written() {
        for url in [
            "/srv/none/repo",
            "/srv/none/repo/",
            "file:///srv/none/repo",
            "file://localhost/srv/none/repo",
            "file://ann@localhost/srv/none/repo/",
            "file://ann:pw@other/srv/none/repo",
        ] {
            assert_eq!(repository_form(url), "/srv/none/repo", "{url}");
        }
        for url in [
            "https://example.com/r.git/",
            "https://ann@example.com/r.git",
            "https://ann:pw@example.com/r.git",
        ] {
            assert_eq!(repository_form(url), "https://example.com/r.git", "{url}");
        }
        assert_ne!(
            repository_form("/srv/none/a"),
            repository_form("/srv/none/b")
        );
        // An `@` of the path is no user: two hosts are two repositories.
        // FAILS on the base: both were `https://lib/r.git`.
        assert_eq!(
            repository_form("https://ann@first.example/team@lib/r.git"),
            "https://first.example/team@lib/r.git"
        );
        assert_ne!(
            repository_form("https://first.example/team@lib/r.git"),
            repository_form("https://second.example/other@lib/r.git")
        );
        assert_eq!(
            and_list(&["a".into(), "b".into(), "c".into()]),
            "a, b and c"
        );
    }

    /// A local repository has the form of the git directory git opens
    /// for it: `r` for `r.git`, and a linked worktree (a `.git` file)
    /// that of its repository.
    #[test]
    fn a_local_repository_has_the_form_of_its_git_directory() {
        let base = std::env::temp_dir().join(format!("silt_repo_form_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let bare = base.join("r.git");
        for dir in ["objects", "refs", "worktrees/w"] {
            std::fs::create_dir_all(bare.join(dir)).unwrap();
        }
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(bare.join("worktrees/w/HEAD"), "ref: refs/heads/w\n").unwrap();
        std::fs::write(bare.join("worktrees/w/commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(base.join("w")).unwrap();
        std::fs::write(base.join("w/.git"), "gitdir: ../r.git/worktrees/w\n").unwrap();
        let form = |path: &str| repository_form(&base.join(path).display().to_string());
        assert_eq!(form("r"), form("r.git"));
        assert_eq!(form("w"), form("r.git"));
        assert_ne!(form("w"), form("w/.."));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_relative_git_url_resolves_against_the_manifest_directory() {
        let base = Path::new("/srv/app");
        // A resolved path is written with the platform's separator.
        let native = |path: &str| path.replace('/', std::path::MAIN_SEPARATOR_STR);
        assert_eq!(resolve_git_url("../repo", base), native("/srv/repo"));
        assert_eq!(
            resolve_git_url("./vendor/r", base),
            native("/srv/app/vendor/r")
        );
        assert_eq!(resolve_git_url("/abs/r", base), "/abs/r");
        assert_eq!(
            resolve_git_url("https://example.com/r.git", base),
            "https://example.com/r.git"
        );
    }

    #[test]
    fn a_relative_git_url_is_locked_relative_to_the_project() {
        let project = Path::new("/srv/app");
        let resolved = |url: &str| resolve_git_url(url, project);
        assert_eq!(
            locked_git_url("../repo", &resolved("../repo"), project),
            "../repo"
        );
        assert_eq!(
            locked_git_url("./vendor/r", &resolved("./vendor/r"), project),
            "./vendor/r"
        );
        assert_eq!(locked_git_url("/abs/r", "/abs/r", project), "/abs/r");
        // Each reads as a local path again. FAILS on the base: `..repo`
        // and `..`, which read as no local path, so their pins were never
        // found.
        assert_eq!(
            locked_git_url("./..repo", &resolved("./..repo"), project),
            "./..repo"
        );
        assert_eq!(locked_git_url("../", &resolved("../"), project), "../");
        assert_eq!(locked_git_url("./", &resolved("./"), project), "./");
        assert_eq!(
            locked_git_url(
                "https://example.com/r.git",
                "https://example.com/r.git",
                project
            ),
            "https://example.com/r.git"
        );
    }

    #[test]
    fn git_output_lines_stay_marked_in_the_diagnostic() {
        const HOSTILE: &str = "x\nerror: FORGED\u{1b}[2K\u{202e}";
        let d = git_diagnostic(
            Span::point(FileId::default(), 0),
            "remote",
            "file:///srv/r.git",
            &GitRef::Branch("main".into()),
            &GitError::CommandFailed {
                command: "git ls-remote".into(),
                stderr: format!("fatal: no\nremote: {HOSTILE}\n"),
                exit_code: Some(128),
            },
        );
        assert_eq!(
            d.message,
            "git dependency `remote` (`file:///srv/r.git`, branch = `main`): \
             git command failed (exit 128): `git ls-remote`"
        );
        assert_eq!(
            d.notes,
            [
                "git: fatal: no",
                "git: remote: x",
                "git: error: FORGED\\u{1b}[2K\\u{202e}",
            ]
        );
    }
}
