//! The packages a rename or a references query reads whole, and those
//! it cannot see.
//!
//! A definition of a path dependency outside the workspace folder is
//! named in that package's own files too: its tests, the modules its
//! library does not import. The session of the project reads only the
//! dependency's library, so before such a query every `.silt` file of
//! the dependency's package is indexed as a workspace file is, and the
//! files that import a module are checked as for the folder's own.
//!
//! A package that depends on the definition's package by path, and
//! whose files the server does not have (it is outside the folder),
//! would keep the old name: a rename of a name it can see is refused
//! rather than made half. The packages looked at are those in the
//! folder that holds the definition's package, two levels down.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::defs::Vis;
use crate::file_discovery::{Found, should_skip_dir, walk_files};
use crate::manifest::{Dependency, Manifest};

use super::Server;
use super::project::path_key;
use super::workspace::{DefKey, Target, def_of_key};

/// The definitions a target is named after: none for a local or an
/// alias, which are named in their own file only.
fn keys_of(target: &Target) -> &[DefKey] {
    match target {
        Target::Defs(keys) => keys,
        Target::Method { tr, .. } | Target::Field { record: tr, .. } => std::slice::from_ref(tr),
        Target::Local(_) | Target::Alias { .. } => &[],
    }
}

/// The directory of the package that declares `key`, unless it is one
/// of silt's own or a fetched git dependency (which no rename edits).
fn home_package(key: &DefKey) -> Option<PathBuf> {
    let DefKey::At { path, .. } = key else {
        return None;
    };
    if crate::git::is_in_cache(path) {
        return None;
    }
    Manifest::find(path.parent()?).map(|dir| path_key(&dir))
}

impl Server {
    /// Index every `.silt` file of the package of each definition
    /// `target` is named after, when that package is not under the
    /// workspace folder (whose files are indexed already); once per
    /// package between two analyses. What a query learned is dropped
    /// when a file was new or changed.
    pub(super) fn load_home_packages(&mut self, target: &Target) {
        let homes: Vec<PathBuf> = keys_of(target)
            .iter()
            .filter_map(home_package)
            .filter(|home| {
                !self
                    .root
                    .as_ref()
                    .is_some_and(|root| home.starts_with(root))
            })
            .collect();
        for home in homes {
            if !self.whole_packages.insert(home.clone()) {
                continue;
            }
            let mut changed = false;
            let enter = |path: &Path| !should_skip_dir(path);
            let wanted = crate::file_discovery::is_silt_file;
            walk_files(&home, &enter, &wanted, &mut |found| {
                if let Found::File(path) = found
                    && let Ok(text) = std::fs::read_to_string(&path)
                {
                    changed |= super::preload::load_file(self, &path, text);
                }
                true
            });
            if changed {
                self.def_uses = None;
                self.impls = None;
            }
        }
    }

    /// Why a rename of `target` would leave a package with the old name,
    /// if it would: the definition can be named from another package
    /// (it is `pub`; a field, of a `pub` type), and a package beside
    /// its own depends on that one by path, with none of its files open
    /// or under the workspace folder. In words: which package, where.
    pub(super) fn outside_dependents(&self, target: &Target) -> Option<String> {
        for key in keys_of(target) {
            let Some(home) = home_package(key) else {
                continue;
            };
            let named_outside = self.projects.values().any(|project| {
                let session = &project.session;
                def_of_key(session, key).is_some_and(|id| {
                    let vis = session.defs().get(id).vis;
                    match target {
                        // (The fields of an opaque type are its module's.)
                        Target::Field { .. } => vis == Vis::Pub,
                        _ => vis != Vis::Private,
                    }
                })
            });
            if !named_outside {
                continue;
            }
            let Some(above) = home.parent() else {
                continue;
            };
            let home_name = package_name(&home).unwrap_or_default();
            for dir in packages_under(above, 2) {
                if dir == home || self.has_files_of(&dir) {
                    continue;
                }
                let Some((name, deps)) = path_dependencies(&dir) else {
                    continue;
                };
                if deps.contains(&home) {
                    return Some(format!(
                        "`{name}` ({}) depends on `{home_name}` by path and would keep the \
                         old name, and it is outside the open folder; open a folder that \
                         holds both packages to rename it",
                        crate::source::shown_path(&dir)
                    ));
                }
            }
        }
        None
    }

    /// Whether the server has the files of the package at `dir`: it is
    /// under the workspace folder, a document of it is open, or it was
    /// read whole for a query.
    fn has_files_of(&self, dir: &Path) -> bool {
        self.root.as_ref().is_some_and(|root| dir.starts_with(root))
            || self.whole_packages.contains(dir)
            || (self.documents.values()).any(|doc| doc.open && doc.key.starts_with(dir))
    }
}

/// The package directories (those with a `silt.toml`) in `dir` and
/// below it, `depth` levels down; not those the walks of silt skip.
fn packages_under(dir: &Path, depth: usize) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_dir() && !should_skip_dir(path))
        .collect();
    dirs.sort();
    for sub in dirs {
        if sub.join("silt.toml").is_file() {
            found.push(path_key(&sub));
        }
        if depth > 1 {
            found.extend(packages_under(&sub, depth - 1));
        }
    }
    found
}

/// The name of the package at `dir`, as its manifest gives it.
fn package_name(dir: &Path) -> Option<String> {
    path_dependencies(dir).map(|(name, _)| name)
}

/// The name of the package at `dir` and the directories of its path
/// dependencies; `None` when its manifest does not read.
fn path_dependencies(dir: &Path) -> Option<(String, HashSet<PathBuf>)> {
    let mut sources = crate::source::SourceMap::new();
    let manifest = Manifest::load(&dir.join("silt.toml"), &mut sources).ok()?;
    let deps = (manifest.dependencies.values())
        .filter_map(|entry| match &entry.source {
            Dependency::Path { path } => Some(path_key(&dir.join(path))),
            Dependency::Git { .. } => None,
        })
        .collect();
    Some((crate::intern::resolve(manifest.package.name), deps))
}
