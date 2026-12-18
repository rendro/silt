//! A type's or a trait's declaration as a reader of it sees it, from the
//! text of the file that declares it: what REPL `:doc` and an editor's
//! hover show.

use crate::ast::{Decl, FnDecl, TraitDecl};
use crate::builtins::registry::docs::assemble;
use crate::defs::DefId;

use super::Session;

impl Session {
    /// The declaration of the type or trait `def`, from the text of its
    /// file: a type as it is written, an opaque one by its header when
    /// `outside` (another module sees the type and none of what is in
    /// it: `pub opaque type Email`); a trait by its signature, its header
    /// and each method's signature (its default body left out), one a
    /// line. `None` for a builtin's, or a definition no file declares.
    pub(crate) fn declared_text(&self, def: DefId, outside: bool) -> Option<String> {
        let def = self.defs().get(def);
        if def.module.is_builtin() || !def.span.is_in_source() {
            return None;
        }
        let module = self.graph().module(def.module);
        let text = &self.sources().get(module.file?)?.text;
        module
            .ast
            .as_ref()?
            .decls
            .iter()
            .find_map(|decl| match decl {
                Decl::Type(t) if t.name_span == def.span => {
                    let declared = text.get(t.span.start as usize..t.span.end as usize)?;
                    Some(match t.is_opaque && outside {
                        true => (declared.split_once('{'))
                            .map_or(declared, |(header, _)| header)
                            .trim_end()
                            .to_string(),
                        false => declared.to_string(),
                    })
                }
                Decl::Trait(t) if t.name_span == def.span => Some(trait_signature(t, text)),
                _ => None,
            })
    }

    /// The method `method` of the trait `def`, from the text of its
    /// file: its signature, its default body left out (`fn
    /// describe(self) -> String`), as hover shows a method. `None` as
    /// [`Session::declared_text`] says, or for no such method.
    pub(crate) fn declared_method_text(&self, def: DefId, method: &str) -> Option<String> {
        let def = self.defs().get(def);
        if def.module.is_builtin() || !def.span.is_in_source() {
            return None;
        }
        let module = self.graph().module(def.module);
        let text = &self.sources().get(module.file?)?.text;
        let t = (module.ast.as_ref()?.decls.iter()).find_map(|decl| match decl {
            Decl::Trait(t) if t.name_span == def.span => Some(t),
            _ => None,
        })?;
        let f = (t.methods.iter()).find(|f| crate::intern::resolve(f.name) == method)?;
        Some(member(text, f, ""))
    }
}

/// The signature of the trait `t`, each part written as it is in
/// `text`, the text of the file that declares it.
fn trait_signature(t: &TraitDecl, text: &str) -> String {
    let slice = |start: u32, end: u32| text.get(start as usize..end as usize).unwrap_or_default();
    // The header runs to the brace that opens the body: the first one
    // outside the brackets of the trait's arguments and bounds.
    let mut depth = 0i32;
    let header_end = text
        .char_indices()
        .skip_while(|(at, _)| *at < t.name_span.end as usize)
        .find(|(_, c)| match c {
            '(' | '[' => {
                depth += 1;
                false
            }
            ')' | ']' => {
                depth -= 1;
                false
            }
            '{' => depth == 0,
            _ => false,
        })
        .map_or(t.span.end as usize, |(at, _)| at);
    let header = slice(t.span.start, header_end as u32).trim_end();
    let members = t.methods.iter().map(|f| member(text, f, "  "));
    assemble(header, members)
}

/// The signature of the method `f` of a trait, written as it is in
/// `text`, the text of the file that declares it (its default body
/// left out): indented by `indent`, a line of it that goes on below the
/// first as far further in as it is in the file.
fn member(text: &str, f: &FnDecl, indent: &str) -> String {
    let end = match f.is_signature_only {
        true => f.span.end,
        false => f.body.span.start,
    };
    let start = f.span.start as usize;
    let part = text.get(start..end as usize).unwrap_or_default();
    let line_start = text[..start].rfind('\n').map_or(0, |at| at + 1);
    let column = text[line_start..start].chars().count();
    let mut lines = part.trim_end().lines();
    let mut out = format!("{indent}{}", lines.next().unwrap_or_default());
    for line in lines {
        let kept = line.chars().take(column).all(char::is_whitespace);
        let line = match kept {
            true => line.chars().skip(column).collect::<String>(),
            false => line.trim_start().to_string(),
        };
        out.push_str(&format!("\n{indent}{line}"));
    }
    out
}
