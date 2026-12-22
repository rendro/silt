//! `textDocument/rename` and `textDocument/prepareRename` handlers.
//!
//! A rename edits every place that names what the name under the cursor
//! names (see `workspace.rs`): the declaration, each use, each item of
//! an `import m.{ item }`. A function of another module with the same
//! name, or a local that shadows it, is something else and is left as
//! it is. A record field is renamed in its type, its literals, updates,
//! reads and patterns; a field of the same name of another record type
//! is another field.
//!
//! What cannot be renamed: one of silt's own definitions (`Some`,
//! `list.map`, `Int`) and their fields, a field of a type of another
//! package, a name that a file of a fetched git dependency holds,
//! `self`, and anything the resolver gave no meaning (a keyword). The
//! new name must be one identifier to the lexer, of the
//! same kind as the old one (a type, a variant or a trait starts with
//! an upper-case letter, anything else does not), and free where the
//! old one is written: a rename that would capture another name, or be
//! captured by one, is refused with the clash; so is a field name the
//! type has already, and a name that an import would come to bind in a
//! file where a local has it (the local would hide the import). Whatever
//! the way, a rename after which a name means something else or a new
//! error is there is refused (see `rename_check.rs`).
//! A record field written without its value (`P { x }`) is written out:
//! renaming what it holds gives `P { x: new }`, since the field keeps
//! its name; renaming the field gives `P { new: x }`, since the local
//! keeps its.
//!
//! The files edited are the open documents, the modules they import,
//! the workspace files that import the definition's module, and the
//! files of the definition's package when it is a path dependency
//! outside the workspace folder (see `whole_packages.rs`). A package
//! that depends on it and whose files the server does not have would
//! keep the old name: such a rename is refused.

use std::collections::HashMap;

use lsp_server::{ErrorCode, Response};
use lsp_types::{PrepareRenameResponse, TextEdit, Uri, WorkspaceEdit};

use crate::lexer;

use super::Server;
use super::conversions::{char_offset_at, span_to_range};
use super::diagnostics::uri_to_path;
use super::workspace::Target;

impl Server {
    /// `textDocument/prepareRename`: the range of the name under the
    /// cursor, if it names something; the error `rename` would answer
    /// whatever the new name is (one of silt's own names, `self`, a name
    /// that a declaration which failed to parse could hold, a file of a
    /// fetched git dependency), so the editor shows why before it asks
    /// for the new name.
    pub(super) fn prepare_rename(
        &mut self,
        params: lsp_types::TextDocumentPositionParams,
        request_id: lsp_server::RequestId,
    ) -> Result<Option<PrepareRenameResponse>, Response> {
        let uri = &params.text_document.uri;
        let Some(doc) = self.documents.get(uri) else {
            return Ok(None);
        };
        let cursor = char_offset_at(&doc.source, &params.position);
        let Some((span, target)) = cursor.and_then(|at| self.target_at(uri, at)) else {
            return Ok(None);
        };
        let range = span_to_range(&span, &doc.source);
        let old_name = doc.source.text[span.start as usize..span.end as usize].to_string();
        let refused = match self.not_renameable(uri, &target) {
            Some(why) => Some(format!("`{old_name}` {why}")),
            None => self.refused_whatever_the_name(uri, &target, &old_name),
        };
        match refused {
            Some(message) => Err(Response::new_err(
                request_id,
                ErrorCode::InvalidParams as i32,
                message,
            )),
            None => Ok(Some(PrepareRenameResponse::Range(range))),
        }
    }

    /// `textDocument/rename`: one edit per place that names the target.
    pub(super) fn rename(
        &mut self,
        params: lsp_types::RenameParams,
        request_id: lsp_server::RequestId,
    ) -> Result<Option<WorkspaceEdit>, Response> {
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        let new_name = params.new_name.clone();
        let invalid = |message: String| {
            Response::new_err(request_id.clone(), ErrorCode::InvalidParams as i32, message)
        };

        // (A keyword names a field, `e.type`, but nothing else.)
        let keyword = is_silt_keyword(&new_name);
        let not_ident = || invalid(format!("`{new_name}` is not a valid silt identifier"));
        if !is_valid_silt_ident(&new_name) && !keyword {
            return Err(not_ident());
        }
        let Some(doc) = self.documents.get(uri) else {
            return Ok(None);
        };
        let cursor = char_offset_at(&doc.source, &pos);
        let Some((span, target)) = cursor.and_then(|at| self.target_at(uri, at)) else {
            return Ok(None);
        };
        if keyword && !matches!(target, Target::Field { .. }) {
            return Err(not_ident());
        }
        let old_name = doc.source.text[span.start as usize..span.end as usize].to_string();
        if let Some(why) = self.not_renameable(uri, &target) {
            return Err(invalid(format!("`{old_name}` {why}")));
        }
        // An upper-case first letter is what makes a name a type, a
        // variant or a trait.
        let upper = |name: &str| name.starts_with(|c: char| c.is_ascii_uppercase());
        if upper(&old_name) != upper(&new_name) {
            let kind = if upper(&old_name) {
                "starts with an upper-case letter, as the name of a type, a variant or a trait does"
            } else {
                "does not start with an upper-case letter, which only the name of a type, a \
                 variant or a trait does"
            };
            return Err(invalid(format!(
                "`{old_name}` {kind}: `{new_name}` would be a name of another kind"
            )));
        }
        if new_name == old_name {
            return Ok(None);
        }
        if let Some(why) = self.fixed_meaning(&target, &old_name, &new_name) {
            return Err(invalid(format!(
                "`{old_name}` cannot be renamed to `{new_name}`: {why}"
            )));
        }
        if let Some(refused) = self.refused_whatever_the_name(uri, &target, &old_name) {
            return Err(invalid(refused));
        }
        if let Some(clash) = self.rename_clash(uri, &target, &new_name) {
            // (A field is named after its value only: no other name
            // can capture it.)
            if let Target::Field { .. } = target {
                return Err(invalid(format!(
                    "`{old_name}` cannot be renamed to `{new_name}`: {clash}"
                )));
            }
            return Err(invalid(format!(
                "`{old_name}` cannot be renamed to `{new_name}`: {clash}, and the rename would \
                 change what a name means"
            )));
        }

        if let Some(hidden) = self.hidden_import(uri, &target, &new_name) {
            return Err(invalid(format!(
                "`{old_name}` cannot be renamed to `{new_name}`: {hidden}"
            )));
        }

        let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
        let field = matches!(target, Target::Field { .. });
        for place in self.places_of(uri, &target, true) {
            // A field written without its value is written out: for a
            // rename of what it holds, `P { x }` becomes `P { x: new }`;
            // for a rename of the field, `P { new: x }`.
            let new_text = match (place.punned, field) {
                (true, false) => format!("{old_name}: {new_name}"),
                (true, true) => format!("{new_name}: {old_name}"),
                (false, _) => new_name.clone(),
            };
            changes
                .entry(place.location.uri)
                .or_default()
                .push(TextEdit {
                    range: place.location.range,
                    new_text,
                });
        }
        if changes.is_empty() {
            return Ok(None);
        }
        // The checks above name the clashes a rename commonly makes; what
        // decides is the program the edits make.
        if let Some(why) = self.rename_changes_the_program(&target, &new_name, &changes) {
            return Err(invalid(format!(
                "`{old_name}` cannot be renamed to `{new_name}`: {why}"
            )));
        }
        Ok(Some(WorkspaceEdit {
            changes: Some(changes),
            document_changes: None,
            change_annotations: None,
        }))
    }
}

impl Server {
    /// Why `target`, named `old_name` in the open document `uri`, cannot
    /// be renamed to any name, beyond what `not_renameable` says: a file
    /// that names it is broken, a read of a field cannot be placed, a
    /// file of a fetched git dependency names it, or a package the
    /// server cannot see depends on its package. The whole message.
    fn refused_whatever_the_name(
        &mut self,
        uri: &Uri,
        target: &Target,
        old_name: &str,
    ) -> Option<String> {
        if let Some(broken) = self.incomplete_for_rename(uri, target) {
            return Some(format!(
                "`{old_name}` cannot be renamed now: {broken}; what the names in the declaration \
                 that holds it mean is not known, and a rename would leave them as they are"
            ));
        }
        if let Some(unknown) = self.unknown_field_reads(target) {
            return Some(format!(
                "`{old_name}` cannot be renamed now: {unknown}; fix that first, so the rename \
                 can find every place of the field"
            ));
        }
        if let Some(fetched) = self.fetched_place(uri, target) {
            return Some(format!("`{old_name}` cannot be renamed: {fetched}"));
        }
        let outside = self.outside_dependents(target)?;
        Some(format!("`{old_name}` cannot be renamed: {outside}"))
    }

    /// Why renaming `target` from `old` to `new` would give the name, or
    /// take from it, a meaning that no other name has, if it would:
    /// `Self` names only the type of a trait or an impl, `self` only the
    /// receiver of a method; a top-level
    /// function named `main` is where a program starts; one whose name
    /// starts with `test_` or `skip_test_` is a test.
    fn fixed_meaning(&self, target: &Target, old: &str, new: &str) -> Option<String> {
        if new == "Self" {
            return Some(
                "`Self` stands only in a trait and in the methods of an impl, for the type \
                 they are for"
                    .to_string(),
            );
        }
        if new == "self" && !matches!(target, Target::Field { .. }) {
            return Some("`self` is the name of a method's receiver".to_string());
        }
        if !self.is_top_level_fn(target) {
            return None;
        }
        let entry = crate::program::ENTRY_POINT;
        if (old == entry) != (new == entry) {
            return Some(format!(
                "a program starts at its top-level function `{entry}`, and the rename would \
                 change where"
            ));
        }
        let test = crate::program::test_kind;
        (test(old) != test(new)).then(|| {
            "a top-level function whose name starts with `test_` or `skip_test_` is a test, \
             and the rename would change which functions are tests"
                .to_string()
        })
    }

    /// Where a rename of `target` would edit a file of a fetched git
    /// dependency, which silt keeps as it fetched it (the lock's
    /// checksum covers it, and the files are read-only): what that
    /// dependency is, in words. `None` when every place is elsewhere.
    fn fetched_place(&mut self, uri: &Uri, target: &Target) -> Option<String> {
        let canonical = |path: &std::path::Path| crate::source::canonical_path_lenient(path);
        let fetched = self
            .places_of(uri, target, true)
            .into_iter()
            .map(|place| canonical(&uri_to_path(&place.location.uri)))
            .find(|path| crate::git::is_in_cache(path))?;
        let package = self
            .projects
            .values()
            .flat_map(|project| project.session.graph().modules())
            .find(|module| canonical(&module.path) == fetched)
            .map(|module| crate::intern::resolve(module.package_name));
        Some(match package {
            Some(name) => format!(
                "it is named in the files of `{name}`, a git dependency that silt fetched and \
                 keeps as it was fetched; rename it in its repository"
            ),
            None => "it is named in the files of a git dependency that silt fetched and keeps as \
                     it was fetched; rename it in its repository"
                .to_string(),
        })
    }

    /// For a field: why not every place of it can be known now (see
    /// `field_places_unknown`). The places are looked up first.
    fn unknown_field_reads(&self, target: &Target) -> Option<String> {
        let Target::Field { record, name } = target else {
            return None;
        };
        // (`incomplete_for_rename` walked the workspace already; the
        // walk is kept until the next analysis.)
        self.field_places_unknown(record, *name)
    }
}

/// Whether `name` is one keyword to the lexer (`type`, `match`): what a
/// rename may give a field, and nothing else.
fn is_silt_keyword(name: &str) -> bool {
    let Ok(lexed) = lexer::Lexer::new(crate::source::FileId::default(), name)
        .tokenize()
        .checked()
    else {
        return false;
    };
    let mut tokens = lexed.tokens.iter().map(|tok| &tok.kind);
    lexed.comments.is_empty()
        && matches!(
            (tokens.next(), tokens.next()),
            (Some(kw), Some(lexer::Token::Eof)) if kw.keyword() == Some(name)
        )
}

/// Whether `name` is one identifier to the lexer: what a rename may give
/// a name. `_`, which binds nothing, a keyword, and anything the lexer
/// reads as more or less than one name (`x9é`, `a b`, `1x`) are not.
pub fn is_valid_silt_ident(name: &str) -> bool {
    let Ok(lexed) = lexer::Lexer::new(crate::source::FileId::default(), name)
        .tokenize()
        .checked()
    else {
        return false;
    };
    let mut tokens = lexed.tokens.iter().map(|tok| &tok.kind);
    name != "_"
        && lexed.comments.is_empty()
        && matches!(
            (tokens.next(), tokens.next()),
            (Some(lexer::Token::Ident(sym)), Some(lexer::Token::Eof))
                if crate::intern::resolve(*sym) == name
        )
}
