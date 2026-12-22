//! `textDocument/implementation` handler.
//!
//! Given a cursor on a trait's name, return the impls of that trait
//! across the workspace so the editor can offer a picker; on a method's
//! name (in the trait, in an impl, at a call), the method in each impl
//! that writes it. The trait is what the name resolves to, so another
//! module's trait of the same name is another trait.

use lsp_types::request::{GotoImplementationParams, GotoImplementationResponse};

use super::Server;
use super::conversions::position_to_offset;
use super::workspace::Target;

impl Server {
    // ── Go to implementation ───────────────────────────────────────

    pub(super) fn goto_implementation(
        &mut self,
        params: GotoImplementationParams,
    ) -> Option<GotoImplementationResponse> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        let doc = self.documents.get(uri)?;
        let cursor = position_to_offset(&doc.source, &pos);
        let mut locations = match self.target_at(uri, cursor)?.1 {
            Target::Defs(keys) => self.impls_of(&keys),
            Target::Method { tr, name } => self.method_impls(&tr, name),
            Target::Local(_) | Target::Field { .. } | Target::Alias { .. } => return None,
        };
        match locations.len() {
            0 => None,
            1 => locations.pop().map(GotoImplementationResponse::Scalar),
            _ => Some(GotoImplementationResponse::Array(locations)),
        }
    }
}
