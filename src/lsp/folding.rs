//! `textDocument/foldingRange` — emit fold regions for blocky
//! constructs so editors can collapse them.
//!
//! Covered:
//!   * Bodies (`fn foo() { ... }`, a method's, the blocks of a
//!     top-level `let`'s value) — fold the `{ ... }`.
//!   * Trait decls & trait impls — fold the body braces.
//!   * Type decls with a body — fold the enum/record body.
//!   * Match arms' RHS blocks and block expressions.
//!
//! Each fold uses `Region` kind. silt has nested `{- -}` block comments
//! (see `lexer::Lexer::skip_block_comment`), but the folding range
//! handler does not currently emit folds for them; import groups and
//! docstring spans are also not yet distinguished.

use lsp_types::{FoldingRange, FoldingRangeKind};

use crate::ast::*;
use crate::source::{SourceFile, Span};

use super::Server;
use super::ast_walk::bodies;

impl Server {
    pub(super) fn folding_range(
        &self,
        params: lsp_types::FoldingRangeParams,
    ) -> Option<Vec<FoldingRange>> {
        let uri = &params.text_document.uri;
        let doc = self.documents.get(uri)?;
        let program = doc.program.as_ref()?;
        let source = &doc.source;

        let mut folds: Vec<FoldingRange> = Vec::new();
        for decl in &program.decls {
            // A type's, a trait's or an impl's span covers the whole
            // declaration: fold from its first line to its last.
            if let Decl::Type(TypeDecl { span, .. })
            | Decl::Trait(TraitDecl { span, .. })
            | Decl::TraitImpl(TraitImpl { span, .. }) = decl
            {
                push_span_fold(span, source, &mut folds);
            }
            // A body's block is folded by the walk (its `Block` arm).
            for body in bodies(decl) {
                walk_expr_folds(body.expr(), source, &mut folds);
            }
        }
        if folds.is_empty() { None } else { Some(folds) }
    }
}

fn walk_expr_folds(expr: &Expr, source: &SourceFile, out: &mut Vec<FoldingRange>) {
    match &expr.kind {
        ExprKind::Block(_) => {
            push_span_fold(&expr.span, source, out);
            expr.for_each_child(|c| walk_expr_folds(c, source, out));
        }
        ExprKind::Match { arms, .. } => {
            // Fold arm bodies that are themselves blocks.
            for arm in arms {
                if let ExprKind::Block(_) = arm.body.kind {
                    push_span_fold(&arm.body.span, source, out);
                }
                walk_expr_folds(&arm.body, source, out);
            }
        }
        _ => {
            expr.for_each_child(|c| walk_expr_folds(c, source, out));
        }
    }
}

/// A fold over the lines of `span`, when it runs over more than one.
fn push_span_fold(span: &Span, source: &SourceFile, out: &mut Vec<FoldingRange>) {
    // LSP lines are 0-based.
    let start_line = source.lsp_position(span.start).line;
    let end_line = source.lsp_position(span.end).line;
    if end_line > start_line {
        out.push(FoldingRange {
            start_line,
            start_character: None,
            end_line,
            end_character: None,
            kind: Some(FoldingRangeKind::Region),
            collapsed_text: None,
        });
    }
}
