//! The rule a rename has to keep: after it every name means what it meant
//! before, the renamed ones and all others, and nothing is an error that
//! was none.
//!
//! The edits are made in a session of their own, and what each name of
//! each module means there is compared with what it means now, both as
//! the lists of `names.rs` have it. So a rename is refused whatever the
//! way is in which it would change the program: a value that takes the
//! name of a type variable a method is called on (`m.empty()`), a closure
//! that calls itself by a name that has another meaning, a place the
//! edits left out.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use lsp_types::{TextEdit, Uri};

use crate::defs::{DefId, ModuleId};
use crate::diagnostic::{Diagnostic, Severity};
use crate::intern::{Symbol, intern, resolve};
use crate::session::Session;
use crate::source::SourceFile;

use super::Server;
use super::conversions::position_to_offset;
use super::diagnostics::uri_to_path;
use super::local_bindings::{RecordFields, collect_local_bindings};
use super::names::Names;
use super::project::path_key;
use super::state::LocalBinding;
use super::workspace::{Target, def_of_key};

/// One edit of a file: the byte its place starts at, how far the text
/// behind it had moved before it and has moved after it, and where in
/// the new text the value of a field that is written out starts (`x: new`
/// for `x`; 0 for any other edit).
struct Edit {
    start: u32,
    before: i64,
    after: i64,
    value: i64,
}

/// A file as a rename leaves it.
struct Edited {
    edits: Vec<Edit>,
    text: Arc<str>,
}

impl Edited {
    fn new(source: &SourceFile, edits: &[TextEdit]) -> Edited {
        let mut places: Vec<(usize, usize, &str)> = (edits.iter())
            .map(|e| {
                let at = |pos| position_to_offset(source, pos);
                (at(&e.range.start), at(&e.range.end), e.new_text.as_str())
            })
            .collect();
        places.sort_unstable();
        let (mut text, mut done, mut moved) = (String::new(), 0, 0);
        let mut edits = Vec::new();
        for (start, end, new) in places {
            text.push_str(&source.text[done..start]);
            text.push_str(new);
            done = end;
            let before = moved;
            moved += new.len() as i64 - (end - start) as i64;
            edits.push(Edit {
                start: start as u32,
                before,
                after: moved,
                value: new.find(": ").map_or(0, |colon| colon as i64 + 2),
            });
        }
        text.push_str(&source.text[done..]);
        let text = text.into();
        Edited { edits, text }
    }

    /// Where the name at byte `at` of the old text is in the new one; at
    /// a field that is written out, what it holds with `value`, else the
    /// field.
    fn moved(&self, at: u32, value: bool) -> u32 {
        let behind = self.edits.partition_point(|e| e.start <= at);
        let by = match behind.checked_sub(1).map(|i| &self.edits[i]) {
            None => 0,
            Some(e) if e.start == at => e.before + if value { e.value } else { 0 },
            Some(e) => e.after,
        };
        (i64::from(at) + by) as u32
    }
}

/// The files a rename edits, by path key.
type EditedFiles = HashMap<PathBuf, Edited>;

/// A definition, by the file and the byte its name is declared at; one of
/// silt's own by its id, which every session gives it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Declared {
    At(Symbol, u32),
    Own(DefId),
}

/// What a name means.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Meaning {
    Def(Declared),
    /// The field or the method of this name of a record type or a trait.
    Member(Declared, Symbol),
    /// The local whose name is bound at this byte.
    Local(u32),
    TypeVariable,
    Module,
    /// A field of a value whose type is not known.
    Unknown,
}

/// A session as one side of the comparison: the one before the rename has
/// the edits to come (`edited`) and the member they rename, so that its
/// places and names are given as the other side has them.
struct Side<'a> {
    session: &'a Session,
    files: HashMap<ModuleId, PathBuf>,
    edited: Option<&'a EditedFiles>,
    /// The record or trait, the member's name and its new name.
    renamed: Option<(DefId, Symbol, Symbol)>,
}

impl<'a> Side<'a> {
    fn new(session: &'a Session, edited: Option<&'a EditedFiles>) -> Side<'a> {
        let modules = session.graph().modules().iter();
        Side {
            session,
            files: modules.map(|m| (m.id, path_key(&m.path))).collect(),
            edited,
            renamed: None,
        }
    }

    /// Byte `at` of the module `module`, in the text after the rename.
    fn at(&self, module: ModuleId, at: u32, value: bool) -> u32 {
        (self.edited)
            .and_then(|edited| edited.get(&self.files[&module]))
            .map_or(at, |edited| edited.moved(at, value))
    }

    fn declared(&self, id: DefId) -> Declared {
        let def = self.session.defs().get(id);
        if def.module.is_builtin() || !def.span.is_in_source() {
            return Declared::Own(id);
        }
        let file = intern(&self.files[&def.module].to_string_lossy());
        Declared::At(file, self.at(def.module, def.span.start, true))
    }

    fn member(&self, of: DefId, name: Symbol) -> Meaning {
        let name = match self.renamed {
            Some((renamed, old, new)) if renamed == of && old == name => new,
            _ => name,
        };
        Meaning::Member(self.declared(of), name)
    }

    /// What each name the module `id` writes means, by where it is.
    fn meanings(&self, id: ModuleId) -> HashSet<(u32, Meaning)> {
        let (Some(analysis), Some(source)) = (self.session.module_analysis(id), self.source(id))
        else {
            return HashSet::new();
        };
        let names = Names::of(&analysis.ast, self.session, id);
        let mut locals: HashMap<Symbol, Vec<LocalBinding>> = HashMap::new();
        let none = RecordFields::default();
        for local in collect_local_bindings(&analysis.ast, &source.text, None, None, &none, None).0
        {
            locals.entry(local.name).or_default().push(local);
        }
        let value = |at: u32| self.at(id, at, true);
        let mut out = HashSet::new();
        for used in &names.defs {
            out.insert((value(used.span.start), Meaning::Def(self.declared(used.id))));
        }
        for used in &names.locals {
            let binding = (locals.get(&used.name)).and_then(|named| used.binding(named));
            let means = match binding {
                Some(at) => Meaning::Local(value(at as u32)),
                None => Meaning::TypeVariable,
            };
            out.insert((value(used.span.start), means));
        }
        for used in &names.methods {
            out.insert((value(used.span.start), self.member(used.tr.0, used.name)));
        }
        for used in &names.fields {
            let at = self.at(id, used.span.start, false);
            out.insert((at, self.member(used.record, used.field)));
        }
        for used in &names.qualifiers {
            out.insert((value(used.span.start), Meaning::Module));
        }
        for (span, _) in &names.unknown_reads {
            out.insert((value(span.start), Meaning::Unknown));
        }
        out
    }

    /// The errors of the module `id`, with where each is.
    fn errors(&self, id: ModuleId) -> Vec<(u32, &'a Diagnostic)> {
        let checked = self.session.module_analysis(id).map(|a| &a.diagnostics);
        (self.session.graph().module(id).problems.iter())
            .chain(checked.into_iter().flatten())
            .filter(|d| d.severity == Severity::Error)
            .map(|d| (self.at(id, d.span.start, true), d))
            .collect()
    }

    fn source(&self, id: ModuleId) -> Option<&'a SourceFile> {
        let file = self.session.graph().module(id).file?;
        self.session.sources().get(file)
    }

    /// `FILE:LINE` of byte `at` of the module `id`.
    fn place(&self, id: ModuleId, at: u32) -> String {
        let file = self.files[&id].file_name().unwrap_or_default();
        let line = self.source(id).map_or(0, |source| source.line_col(at).0);
        format!("{}:{line}", file.to_string_lossy())
    }

    /// `meaning`, of a name of the module `id`, in words.
    fn words(&self, id: ModuleId, meaning: Option<Meaning>) -> String {
        match meaning {
            Some(Meaning::Def(Declared::At(file, at))) => {
                let module =
                    (self.files.iter()).find(|(_, path)| path.to_string_lossy() == resolve(file));
                let place = module.map_or(String::new(), |(id, _)| self.place(*id, at));
                format!("the definition at {place}")
            }
            Some(Meaning::Def(Declared::Own(_))) => "one of silt's own names".to_string(),
            Some(Meaning::Member(..)) => "a field or a method".to_string(),
            Some(Meaning::Local(at)) => format!("the local bound at {}", self.place(id, at)),
            Some(Meaning::TypeVariable) => "the type variable".to_string(),
            Some(Meaning::Module) => "a module".to_string(),
            Some(Meaning::Unknown) => "a field of a value whose type is not known".to_string(),
            None => "nothing".to_string(),
        }
    }
}

/// The first error of `after` that `before` does not have: of another
/// code at its place, and one more of its code.
fn new_error<'d>(
    before: &[(u32, &Diagnostic)],
    after: Vec<(u32, &'d Diagnostic)>,
) -> Option<&'d Diagnostic> {
    let mut known: Vec<_> = before.iter().map(|(at, d)| (*at, d.code)).collect();
    let mut take = |same: &dyn Fn(u32, crate::diagnostic::Code) -> bool| {
        let found = known.iter().position(|(at, code)| same(*at, *code));
        found.map(|i| known.swap_remove(i)).is_some()
    };
    let mut left = after;
    left.retain(|(at, d)| !take(&|a, code| a == *at && code == d.code));
    left.retain(|(_, d)| !take(&|_, code| code == d.code));
    left.first().map(|(_, d)| *d)
}

impl Server {
    /// Why the edits `changes`, which rename `target` to `new`, would
    /// change the program, if they would: a name that would mean something
    /// else, an error that is none now.
    pub(super) fn rename_changes_the_program(
        &self,
        target: &Target,
        new: &str,
        changes: &HashMap<Uri, Vec<TextEdit>>,
    ) -> Option<String> {
        let edited: EditedFiles = (changes.iter())
            .filter_map(|(uri, edits)| {
                let path = path_key(&uri_to_path(uri));
                let source = self.projects.values().find_map(|project| {
                    let id = project.session.graph().module_at(&path)?;
                    Side::new(&project.session, None).source(id)
                })?;
                Some((path, Edited::new(source, edits)))
            })
            .collect();
        let texts: Vec<(PathBuf, Arc<str>)> = (edited.iter())
            .map(|(path, edited)| (path.clone(), edited.text.clone()))
            .collect();
        for (dir, project) in &self.projects {
            if !edited.keys().any(|path| project.has_module(path)) {
                continue;
            }
            let trial = project.with_texts(dir, &texts);
            let mut before = Side::new(&project.session, Some(&edited));
            if let Target::Method { tr: of, name } | Target::Field { record: of, name } = target {
                before.renamed =
                    def_of_key(&project.session, of).map(|of| (of, *name, intern(new)));
            }
            let after = Side::new(&trial.session, None);
            let modules: Vec<(ModuleId, ModuleId)> = (project.session.graph().modules().iter())
                .filter(|m| project.session.module_analysis(m.id).is_some())
                .filter_map(|m| Some((m.id, trial.session.graph().module_at(&m.path)?)))
                .collect();
            for (old, now) in &modules {
                if let Some(error) = new_error(&before.errors(*old), after.errors(*now)) {
                    return Some(format!(
                        "it would be an error at {}: {}",
                        after.place(*now, error.span.start),
                        error.message
                    ));
                }
            }
            for (old, now) in modules {
                let (was, is) = (before.meanings(old), after.meanings(now));
                let Some(at) = was.symmetric_difference(&is).map(|(at, _)| *at).min() else {
                    continue;
                };
                let only = |of: &HashSet<(u32, Meaning)>, other: &HashSet<(u32, Meaning)>| {
                    (of.iter().find(|name| name.0 == at && !other.contains(name))).map(|n| n.1)
                };
                let text = after
                    .source(now)
                    .map_or("", |source| &source.text[at as usize..]);
                let word = text
                    .split(|c: char| !c.is_alphanumeric() && c != '_')
                    .next();
                return Some(format!(
                    "`{}` at {} would mean {}, not {}",
                    word.unwrap_or_default(),
                    after.place(now, at),
                    after.words(now, only(&is, &was)),
                    after.words(now, only(&was, &is)),
                ));
            }
        }
        None
    }
}
