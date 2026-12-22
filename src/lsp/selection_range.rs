//! `textDocument/selectionRange` — smart expand/shrink selection.
//!
//! For each cursor position the client sends, we return a chain of
//! expanding ranges: innermost enclosing expression outward to the
//! enclosing declaration. Editors cycle through the chain on
//! Shift+Alt+→ / Shift+Alt+←.
//!
//! Implementation walks the AST collecting every expression whose
//! extent covers the cursor offset, then chains them from innermost
//! to outermost.

use lsp_types::SelectionRange;

use crate::ast::*;
use crate::source::{SourceFile, Span};

use super::Server;
use super::ast_walk::exprs_at;
use super::conversions::{offsets_to_range, position_to_offset};

/// A byte-offset extent `[start, end)` collected during the AST walk:
/// the extent of a node's span. A decl-level element of the chain
/// encloses the cursor (locked by
/// `selection_range_returns_nested_chain`).
#[derive(Copy, Clone)]
struct Extent {
    start: usize,
    end: usize,
}

impl Extent {
    fn of(span: Span) -> Self {
        Extent {
            start: span.start as usize,
            end: span.end as usize,
        }
    }

    fn width(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// Whether the extent holds `cursor` (its end included, so a cursor
    /// right after the last character still selects the node).
    fn holds(&self, cursor: usize) -> bool {
        cursor >= self.start && cursor <= self.end
    }
}

impl Server {
    pub(super) fn selection_range(
        &self,
        params: lsp_types::SelectionRangeParams,
    ) -> Option<Vec<SelectionRange>> {
        let uri = &params.text_document.uri;
        let doc = self.documents.get(uri)?;
        let program = doc.program.as_ref()?;
        let source = &doc.source;

        let mut results = Vec::new();
        for pos in &params.positions {
            let cursor = position_to_offset(source, pos);
            let mut ranges: Vec<Extent> = (program.decls.iter().flat_map(decl_extents))
                .filter(|extent| extent.holds(cursor))
                .collect();
            ranges
                .extend((exprs_at(program, cursor).into_iter()).map(|expr| Extent::of(expr.span)));
            if ranges.is_empty() {
                // Fall back to a degenerate range at the cursor.
                results.push(SelectionRange {
                    range: lsp_types::Range {
                        start: *pos,
                        end: *pos,
                    },
                    parent: None,
                });
                continue;
            }
            // Sort innermost-first by extent width (smaller first); of two
            // nodes of one extent (a call that is its last argument's
            // closure) one step.
            ranges.sort_by_key(|e| (e.width(), e.start));
            ranges.dedup_by_key(|e| (e.start, e.end));
            let chain = build_chain(&ranges, source);
            results.push(chain);
        }
        Some(results)
    }
}

fn build_chain(ranges: &[Extent], source: &SourceFile) -> SelectionRange {
    let mut parent: Option<Box<SelectionRange>> = None;
    // Walk outermost → innermost, building parents as we go.
    for ext in ranges.iter().rev() {
        let range = offsets_to_range(source, ext.start, ext.end);
        parent = Some(Box::new(SelectionRange { range, parent }));
    }
    match parent {
        Some(inner) => *inner,
        None => SelectionRange {
            range: lsp_types::Range::default(),
            parent: None,
        },
    }
}

// ── Declarations ───────────────────────────────────────────────────

/// The extents of the declaration `decl` that a chain holds when the
/// cursor is in them: a function, a `let`, a type; a trait and each of
/// its default methods; each method of an impl. (A chain parent encloses
/// its child: Shift+Alt+→ semantics.)
fn decl_extents(decl: &Decl) -> Vec<Extent> {
    let methods = |methods: &[FnDecl]| -> Vec<Extent> {
        (methods.iter())
            .filter(|m| !m.is_signature_only)
            .map(|m| Extent::of(m.span))
            .collect()
    };
    match decl {
        Decl::Fn(FnDecl { span, .. })
        | Decl::Let { span, .. }
        | Decl::Type(TypeDecl { span, .. }) => vec![Extent::of(*span)],
        Decl::TraitImpl(ti) => methods(&ti.methods),
        Decl::Trait(t) => [vec![Extent::of(t.span)], methods(&t.methods)].concat(),
        _ => Vec::new(),
    }
}
