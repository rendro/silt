//! The impls the files of a session write for a type, in one line: what
//! REPL `:doc` and an editor's hover show under the type's declaration.

use crate::defs::{DefId, DefKind};
use crate::diagnostic::SourceView;

use super::Session;

impl Session {
    /// The line that names the impls the session's files write for the
    /// type `def`: each trait as its impl writes it, then where each
    /// impl is, its file as `view` names it, a file named once for the
    /// impls in a row in it (`impls: json.Encode, json.Decode
    /// (model.silt:40, :52)`). `None` for a type with no impl written,
    /// or no type. An impl of a REPL cell that was not committed is no
    /// impl of the session: the cell changed nothing.
    pub(crate) fn impls_line(&self, def: DefId, view: &dyn SourceView) -> Option<String> {
        let DefKind::Type(ty) = self.defs().get(def).kind else {
            return None;
        };
        // (file, line, trait), in the order of the files and lines.
        let mut impls: Vec<(String, usize, String)> = Vec::new();
        for span in self.tables().written_impl_spans(ty) {
            let dropped =
                (self.file_modules.get(&span.file)).is_some_and(|id| self.cells.is_dropped(*id));
            if dropped {
                continue;
            }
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
            impls.push((file, position.line, written.join(" ")));
        }
        if impls.is_empty() {
            return None;
        }
        impls.sort();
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
}
