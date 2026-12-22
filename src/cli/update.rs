//! `silt update [<name>...]` — regenerate `silt.lock` for the current
//! package's dependencies, or re-resolve only the named ones.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::process;

use crate::git::{GitRef, escape_for_display};
use crate::intern;
use crate::lockfile::{LockedPackage, LockedSource, Lockfile};
use crate::package_graph::{LockPolicy, refresh_packages, resolve_packages};
use crate::source::SourceMap;

use crate::cli::package::{PackageFailure, die_on_manifest_error};

/// Dispatch `silt update [<name>...]`: regenerate the lock for the
/// current package's whole dependency tree, or with names re-resolve only
/// those dependencies.
pub(crate) fn dispatch(args: &[String]) {
    let mut wants_help = false;
    let mut names: Vec<String> = Vec::new();
    for arg in &args[2..] {
        match arg.as_str() {
            "--help" | "-h" => wants_help = true,
            other if other.starts_with('-') => {
                crate::cli::usage_error("update", &crate::cli::unknown_flag(other, &[]));
            }
            name => names.push(name.to_string()),
        }
    }
    if wants_help {
        println!("Usage: {}", crate::cli::help::usage("update"));
        println!();
        println!("Regenerate `silt.lock` from the current package's `silt.toml`.");
        println!("Resolves the full dependency tree, computes the checksums of git");
        println!("dependencies, and writes the result next to `silt.toml`. Prints a");
        println!("line for each dependency whose pin changed.");
        println!();
        println!("With names, only those dependencies of `silt.toml` are resolved");
        println!("again (a branch or tag looked up, the commit fetched afresh), and");
        println!("so is another package's dependency on the same repository and ref;");
        println!("every other dependency keeps the commit `silt.lock` pins it to.");
        println!();
        println!("Arguments:");
        println!("  <name>...          The names the dependencies are imported as.");
        println!();
        println!("To update the silt binary itself, use `silt self-update` instead.");
        process::exit(0);
    }
    run_dependency_update(&names);
}

/// Implementation of `silt update [<name>...]`.
///
/// Walks up from cwd to find a `silt.toml`, resolves the full dep tree
/// fresh from disk, computes git checksums, and writes `silt.lock` next to
/// the manifest, the entire lock. With `names`, only those dependencies
/// of the manifest are resolved afresh, and the others keep their pins; a
/// name that is no key of its `[dependencies]` is an error, before
/// anything is resolved. Then says what changed in the lock: a line for
/// each dependency whose pin moved, was added or was removed, or that the
/// lock is up to date.
///
/// Outside any package (no `silt.toml` reachable) we print a fixed
/// error message and exit 1 — this is the canonical "must be run
/// inside a silt package" diagnostic that tests pin to.
fn run_dependency_update(names: &[String]) {
    let (root, manifest) = crate::cli::package::this_package("update");

    // (A lock that cannot be read is no pin: every dependency is new.)
    let lock_path = root.join("silt.lock");
    let read = || {
        Lockfile::load(&lock_path, &mut SourceMap::new())
            .ok()
            .flatten()
    };
    let mut refresh = HashSet::new();
    for name in names {
        match (manifest.dependencies.keys()).find(|key| intern::resolve(**key) == *name) {
            Some(key) => {
                refresh.insert(*key);
            }
            None => {
                eprintln!(
                    "error: silt update: no dependency '{}' in silt.toml",
                    escape_for_display(name)
                );
                process::exit(1);
            }
        }
    }
    // (A lock that cannot be read pins nothing, and is said once.)
    let before = Lockfile::load(&lock_path, &mut SourceMap::new());
    let unreadable = before.as_ref().err().map(|d| d.code.id());
    let before = before.ok().flatten();
    let mut sources = SourceMap::new();
    let resolved = match names.is_empty() {
        true => resolve_packages(&root, LockPolicy::Refresh, &mut sources),
        false => refresh_packages(&root, refresh, &mut sources),
    };
    if let Err(diagnostics) = resolved {
        die_on_manifest_error(PackageFailure {
            sources,
            diagnostics,
        });
    }
    let after = read();
    let changes = lock_changes(before.as_ref(), after.as_ref(), &root);
    match unreadable {
        Some(code) => {
            eprintln!("silt.lock could not be read ({code}): written again from silt.toml")
        }
        None if changes.is_empty() => eprintln!("silt.lock is up to date."),
        None => {}
    }
    for change in changes {
        eprintln!("{change}");
    }
}

/// What changed between the lock `before` and the lock `after` (of the
/// package in `root`): a line for each dependency, by name, whose pin is
/// new, gone or another. The package itself is not one. A name is not a
/// package: each entry is paired with the one of its own place (its
/// repository, however its URL is written, or its directory), so a
/// package that leaves and another of its name that comes are a line
/// each. A line names the place after the name where the name alone
/// does not tell which package it is about, and so does each line of a
/// git dependency that is added. A package that changed its name is one
/// line, under the name it had.
fn lock_changes(before: Option<&Lockfile>, after: Option<&Lockfile>, root: &Path) -> Vec<String> {
    let dependencies = |lock: Option<&Lockfile>| -> BTreeMap<String, Vec<LockedPackage>> {
        let mut by_name: BTreeMap<String, Vec<LockedPackage>> = BTreeMap::new();
        for p in (lock
            .map(|lock| lock.packages.as_slice())
            .unwrap_or_default())
        .iter()
        .filter(|p| p.source != LockedSource::Local)
        {
            by_name.entry(p.name.clone()).or_default().push(p.clone());
        }
        by_name
    };
    let (mut old, mut new) = (dependencies(before), dependencies(after));
    let mut renamed: Vec<(String, String)> = Vec::new();
    for (name, packages) in &mut old {
        packages.retain(|p| {
            let here = |q: &LockedPackage| same_origin(&p.source, &q.source, root);
            if new.get(name).is_some_and(|same| same.iter().any(here)) {
                return true;
            }
            let Some((other, at)) = (new.iter())
                .find_map(|(other, all)| Some((other.clone(), all.iter().position(here)?)))
            else {
                return true;
            };
            let now = new.get_mut(&other).expect("found above").remove(at);
            let mut line = format!("now named `{}`", escape_for_display(&other));
            if let Some(change) = change(p, &now) {
                line = format!("{line}, {change}");
            }
            renamed.push((name.clone(), line));
            false
        });
    }
    let mut names: Vec<&String> = (old.keys().chain(new.keys())).collect();
    names.sort();
    names.dedup();
    let mut lines = Vec::new();
    for name in names {
        let (old, new) = (
            old.get(name).map(Vec::as_slice).unwrap_or_default(),
            new.get(name).map(Vec::as_slice).unwrap_or_default(),
        );
        // Each line of the name: the place it is about, whether the line
        // names it whatever else the name has, and what changed.
        let mut changes: Vec<(String, bool, String)> = Vec::new();
        let mut paired = vec![false; new.len()];
        for old in old {
            let at = new
                .iter()
                .enumerate()
                .position(|(i, new)| !paired[i] && same_origin(&old.source, &new.source, root));
            let change = match at {
                Some(i) => {
                    paired[i] = true;
                    match change(old, &new[i]) {
                        Some(change) => change,
                        None => continue,
                    }
                }
                None => "removed".to_string(),
            };
            changes.push((place(&old.source), false, change));
        }
        for (new, _) in new.iter().zip(&paired).filter(|(_, paired)| !**paired) {
            // (A path is its own place, and its pin says it.)
            let (place, pin) = (place(&new.source), pin(&new.source));
            changes.push((place.clone(), place != pin, format!("added, {pin}")));
        }
        for (_, line) in renamed.iter().filter(|(from, _)| from == name) {
            lines.push(format!("{}: {line}", escape_for_display(name)));
        }
        let alone = old.len() <= 1 && new.len() <= 1 && changes.len() == 1;
        let shown = escape_for_display(name);
        for (place, named, change) in changes {
            match named || !alone && !change.starts_with("added, ") {
                true => lines.push(format!("{shown} ({place}): {change}")),
                false => lines.push(format!("{shown}: {change}")),
            }
        }
    }
    lines
}

/// Whether `old` and `new` come from one place: one directory, or one
/// repository (at any commit) however its URL is written, a local one
/// from the directory of the lock (`root`), and one directory in it.
fn same_origin(old: &LockedSource, new: &LockedSource, root: &Path) -> bool {
    let repository = |url: &str| crate::lockfile::repository_from(url, root);
    match (old, new) {
        (LockedSource::Git { url: a, .. }, LockedSource::Git { url: b, .. }) => {
            repository(a) == repository(b) && old.directory() == new.directory()
        }
        (a, b) => a == b,
    }
}

/// Where a package of a lock comes from, in words: its directory or its
/// repository, with the directory in it of one that is not at its root.
fn place(source: &LockedSource) -> String {
    match source {
        LockedSource::Git { url, path, .. } => {
            let directory = path
                .iter()
                .map(|p| format!(", directory {}", escape_for_display(p)));
            crate::git::display_url(url) + &directory.collect::<String>()
        }
        _ => pin(source),
    }
}

/// How the pin of one dependency changed from `old` to `new`, or `None`
/// when it did not.
fn change(old: &LockedPackage, new: &LockedPackage) -> Option<String> {
    let version = (old.version != new.version).then(|| {
        format!(
            "version {} -> {}",
            escape_for_display(&old.version),
            escape_for_display(&new.version)
        )
    });
    let source = if old.source == new.source {
        match &new.source {
            // The lock held another checksum for the commit (edited by
            // hand): it has the commit's again.
            LockedSource::Git { resolved_sha, .. } if old.checksum != new.checksum => Some(
                format!("the checksum of {} written again", short(resolved_sha)),
            ),
            _ => None,
        }
    } else {
        Some(match (&old.source, &new.source) {
            (
                LockedSource::Git {
                    url: old_url,
                    ref_spec: old_ref,
                    resolved_sha: old_sha,
                    ..
                },
                LockedSource::Git {
                    url: new_url,
                    ref_spec: new_ref,
                    resolved_sha: new_sha,
                    ..
                },
            ) if old_url == new_url && old_ref == new_ref => {
                let moved = match new_ref {
                    GitRef::Tag(_) => "now names another commit",
                    _ => "moved",
                };
                format!(
                    "{} -> {} ({} `{}` {moved})",
                    short(old_sha),
                    short(new_sha),
                    new_ref.kind(),
                    escape_for_display(new_ref.as_ref_string())
                )
            }
            (
                LockedSource::Git {
                    url: old_url,
                    ref_spec: old_ref,
                    resolved_sha: old_sha,
                    ..
                },
                LockedSource::Git {
                    url: new_url,
                    ref_spec: new_ref,
                    resolved_sha: new_sha,
                    ..
                },
            ) if old_url != new_url => {
                // The URL that changed, then the pin: once when it is the
                // same, with an arrow when it moved too.
                let (old_shown, new_shown) = (
                    crate::git::display_url(old_url),
                    crate::git::display_url(new_url),
                );
                let url = match old_shown == new_shown {
                    true => "the user or password of its URL changed".to_string(),
                    false => format!("URL {old_shown} -> {new_shown}"),
                };
                match old_ref == new_ref && old_sha == new_sha {
                    true => format!("{url}, {}", pin(&new.source)),
                    false => format!("{url}, {} -> {}", pin(&old.source), pin(&new.source)),
                }
            }
            _ => format!("{} -> {}", pin(&old.source), pin(&new.source)),
        })
    };
    match (source, version) {
        (None, None) => None,
        (Some(source), None) => Some(source),
        (None, Some(version)) => Some(version),
        (Some(source), Some(version)) => Some(format!("{source}, {version}")),
    }
}

/// A pin in words: tag `v1.0.0` at 3b8d81f, commit 3b8d81f, path ../calc.
fn pin(source: &LockedSource) -> String {
    match source {
        LockedSource::Local => "this package".to_string(),
        LockedSource::Path { path } => format!("path {}", crate::source::shown_path(path)),
        LockedSource::Git {
            ref_spec: GitRef::Rev(_),
            resolved_sha,
            ..
        } => format!("commit {}", short(resolved_sha)),
        LockedSource::Git {
            ref_spec,
            resolved_sha,
            ..
        } => format!(
            "{} `{}` at {}",
            ref_spec.kind(),
            escape_for_display(ref_spec.as_ref_string()),
            short(resolved_sha)
        ),
    }
}

/// The first seven characters of the commit id `sha`.
fn short(sha: &str) -> String {
    escape_for_display(&sha[..sha.len().min(7)])
}
