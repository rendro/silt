//! `textDocument/implementation` handler.
//!
//! Given a cursor on a trait's name, return the impls of that trait
//! across the workspace so the editor can offer a picker: the trait is
//! what the name resolves to, so another module's trait of the same name
//! is another trait.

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
        let (_, Target::Defs(keys)) = self.target_at(uri, cursor)? else {
            return None;
        };
        let mut locations = self.impls_of(&keys);
        match locations.len() {
            0 => None,
            1 => locations.pop().map(GotoImplementationResponse::Scalar),
            _ => Some(GotoImplementationResponse::Array(locations)),
        }
    }
}
