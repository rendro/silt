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
//! A package that depends on the definition's package by path and is
//! outside the folder is read whole too when a document of it is open,
//! or when a package the server analyses depends on it by path (itself
//! or through another package). One with neither would keep the old
//! name: a rename of a name it can see is refused rather than made
//! half. The packages looked at are those in the folder that holds the
//! definition's package, two levels down; they are looked for again
//! when a directory that scan listed or a manifest it read has changed.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::defs::Vis;
use crate::file_discovery::{Found, should_skip_dir, walk_files};
use crate::manifest::{Dependency, Manifest};

use super::Server;
use super::project::{Stamp, path_key, stamp_of};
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
    /// workspace folder (whose files are indexed already), and of each
    /// package beside it that depends on it by path, is not under the
    /// folder either, and that the server reaches: a document of it is
    /// open in the editor, or an analysed package depends on it by path.
    /// The server has that package's library, not its other files (its
    /// tests). Once per package between two analyses. What a query
    /// learned is dropped when a file was new or changed.
    pub(super) fn load_home_packages(&mut self, target: &Target) {
        let mut wanted: Vec<PathBuf> = Vec::new();
        let mut reached: Option<HashSet<PathBuf>> = None;
        for home in keys_of(target).iter().filter_map(home_package) {
            if !self.under_root(&home) {
                wanted.push(home.clone());
            }
            for (dir, _) in self.dependents_of(&home) {
                if self.under_root(&dir) {
                    continue;
                }
                let open =
                    (self.documents.values()).any(|doc| doc.open && doc.key.starts_with(&dir));
                if open
                    || (reached.get_or_insert_with(|| self.path_dependencies_reached()))
                        .contains(&dir)
                {
                    wanted.push(dir);
                }
            }
        }
        for dir in wanted {
            if self.whole_packages.insert(dir.clone()) {
                self.load_whole(&dir);
            }
        }
    }

    /// Index every `.silt` file of the package at `dir`.
    fn load_whole(&mut self, dir: &Path) {
        let mut changed = false;
        let enter = |path: &Path| !should_skip_dir(path);
        let wanted = crate::file_discovery::is_silt_file;
        walk_files(dir, &enter, &wanted, &mut |found| {
            if let Found::File(path) = found
                && let Ok(text) = std::fs::read_to_string(&path)
            {
                changed |= super::preload::load_file(self, &path, text);
            }
            true
        });
        if changed {
            self.def_uses = None;
        }
    }

    /// Why a rename of `target` would leave a package with the old name,
    /// if it would: the definition can be named from another package
    /// (it is `pub`; a field, of a `pub` type), and a package beside
    /// its own depends on that one by path, and the server has not read
    /// it whole (it is not under the workspace folder, and
    /// [`Server::load_home_packages`] did not read it: none of its
    /// documents is open). In words: which package, where.
    pub(super) fn outside_dependents(&mut self, target: &Target) -> Option<String> {
        self.load_home_packages(target);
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
            let home_name = package_name(&home).unwrap_or_default();
            for (dir, name) in self.dependents_of(&home) {
                if self.has_files_of(&dir) {
                    continue;
                }
                return Some(format!(
                    "`{name}` ({}) depends on `{home_name}` by path and would keep the \
                     old name, and it is outside the open folder; open a folder that \
                     holds both packages to rename it",
                    crate::source::shown_path(&dir)
                ));
            }
        }
        None
    }

    /// Whether the server has every file of the package at `dir`: it is
    /// under the workspace folder, or it was read whole for a query.
    fn has_files_of(&self, dir: &Path) -> bool {
        self.under_root(dir) || self.whole_packages.contains(dir)
    }

    /// Whether `dir` is under the workspace folder.
    fn under_root(&self, dir: &Path) -> bool {
        self.root.as_ref().is_some_and(|root| dir.starts_with(root))
    }

    /// The packages beside the one at `home` (in the folder that holds
    /// it, two levels down) that depend on it by path: each one's
    /// directory and name. Looked for again only when a directory the
    /// last look listed or a manifest it read has changed since.
    fn dependents_of(&mut self, home: &Path) -> Vec<(PathBuf, String)> {
        let known = (self.dependents.get(home))
            .filter(|known| (known.read.iter()).all(|(path, stamp)| stamp_of(path) == *stamp));
        if let Some(known) = known {
            return known.found.clone();
        }
        let mut read = Vec::new();
        let found: Vec<(PathBuf, String)> = (home.parent().into_iter())
            .flat_map(|above| packages_under(above, 2, &mut read))
            .filter(|dir| dir != home)
            .filter_map(|dir| {
                let (name, deps) = path_dependencies(&dir)?;
                deps.contains(home).then_some((dir, name))
            })
            .collect();
        let dependents = Dependents {
            found: found.clone(),
            read,
        };
        self.dependents.insert(home.to_path_buf(), dependents);
        found
    }

    /// The packages that the analysed packages depend on by path, each
    /// itself or through another package.
    fn path_dependencies_reached(&self) -> HashSet<PathBuf> {
        let mut reached = HashSet::new();
        let mut left: Vec<PathBuf> = self.projects.keys().cloned().collect();
        while let Some(dir) = left.pop() {
            for dep in path_dependencies(&dir)
                .map(|(_, deps)| deps)
                .unwrap_or_default()
            {
                if reached.insert(dep.clone()) {
                    left.push(dep);
                }
            }
        }
        reached
    }
}

/// What [`Server::dependents_of`] found for a package, and the stamp of
/// each directory it listed and each manifest it looked for.
pub(super) struct Dependents {
    found: Vec<(PathBuf, String)>,
    read: Vec<(PathBuf, Stamp)>,
}

/// The package directories (those with a `silt.toml`) in `dir` and
/// below it, `depth` levels down; not those the walks of silt skip.
/// Each directory listed and each manifest looked for, there or not,
/// goes to `read` with its stamp.
fn packages_under(dir: &Path, depth: usize, read: &mut Vec<(PathBuf, Stamp)>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    read.push((dir.to_path_buf(), stamp_of(dir)));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_dir() && !should_skip_dir(path))
        .collect();
    dirs.sort();
    for sub in dirs {
        let manifest = sub.join("silt.toml");
        read.push((manifest.clone(), stamp_of(&manifest)));
        if manifest.is_file() {
            found.push(path_key(&sub));
        }
        if depth > 1 {
            found.extend(packages_under(&sub, depth - 1, read));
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
