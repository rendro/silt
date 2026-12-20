//! The impls the files of a session write: for a type, what REPL
//! `:doc` and an editor's hover show in one line under the type's
//! declaration; for a trait, where an editor's implementation goes.

use crate::defs::{DefId, DefKind, TraitId, TypeId};
use crate::diagnostic::SourceView;
use crate::source::Span;

use super::Session;

impl Session {
    /// The impls the session's files write: each one's trait, the type
    /// it is for, and the span of its `trait T for U { ... }`. One the
    /// checker refused is none, nor is one of a REPL cell that was not
    /// committed: the cell changed nothing.
    pub(crate) fn written_impls(&self) -> impl Iterator<Item = (TraitId, TypeId, Span)> + '_ {
        (self.tables().written_impls()).filter(|(_, _, span)| {
            !(self.file_modules.get(&span.file)).is_some_and(|id| self.cells.is_dropped(*id))
        })
    }

    /// The impls the session's files write for the type `def`, in the
    /// order of the files (as the session read them: an earlier REPL
    /// entry first) and of the lines: each one's file as `view` names
    /// it, its line, and its trait as the impl writes it. None for a
    /// def that is no type.
    pub(crate) fn impls_for(
        &self,
        def: DefId,
        view: &dyn SourceView,
    ) -> Vec<(String, usize, String)> {
        let DefKind::Type(ty) = self.defs().get(def).kind else {
            return Vec::new();
        };
        let mut impls = Vec::new();
        for (_, _, span) in self.written_impls().filter(|(_, of, _)| *of == ty) {
            let source = self.sources().get(span.file);
            let header = source.and_then(|s| s.text.get(span.start as usize..span.end as usize));
            let located = view.locate(span);
            let (Some(header), Some(located)) = (header, located) else {
                continue;
            };
            let Some(position) = located.position else {
                continue;
            };
            // (`trait From(Map(String, Int)) for A {`: the words between
            // `trait` and `for`.)
            let written: Vec<&str> = (header.split_whitespace())
                .skip(1)
                .take_while(|word| *word != "for")
                .collect();
            // (By the display rule of every line silt writes.)
            let file = crate::source::shown_path(&located.file);
            impls.push((span.file, position.line, file, written.join(" ")));
        }
        impls.sort();
        (impls.into_iter())
            .map(|(_, line, file, tr)| (file, line, tr))
            .collect()
    }
}

/// The line that names `impls` (each one's file, line and trait), in
/// their order: each trait, then where each impl is, a file named once
/// for the impls in a row in it (`impls: json.Encode, json.Decode
/// (model.silt:40, :52)`). `None` for no impl.
pub(crate) fn impls_line(impls: &[(String, usize, String)]) -> Option<String> {
    if impls.is_empty() {
        return None;
    }
    let traits: Vec<&str> = impls.iter().map(|(_, _, tr)| tr.as_str()).collect();
    let mut places: Vec<String> = Vec::new();
    for (n, (file, line, _)) in impls.iter().enumerate() {
        match n > 0 && impls[n - 1].0 == *file {
            true => places.push(format!(":{line}")),
            false => places.push(format!("{file}:{line}")),
        }
    }
    Some(format!(
        "impls: {} ({})",
        traits.join(", "),
        places.join(", ")
    ))
}
