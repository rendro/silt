//! `textDocument/inlayHint` handler.
//!
//! Silt's tagline ("types without annotations") makes inferred-type
//! hints especially valuable — users see the types the compiler gave
//! their bindings without having to write them.
//!
//! Scope for v1:
//!   * `let x = expr` where the user did not write `: Type` → emit
//!     `: <type>` after the pattern.
//!   * Function and closure parameters without annotations → emit
//!     `: <type>` after the parameter pattern.
//!
//! Skipped (intentional):
//!   * Destructuring patterns — compound pattern widths aren't carried
//!     in the AST. Hoverable types are still available via hover.
//!   * Return-type hints on fns — silt's fn header already displays
//!     the inferred signature in hover / completion.
//!   * Generic `Type::Var(_)` placeholders — suppressed to avoid
//!     showing `?17` to users.

use std::collections::HashMap;

use lsp_types::{InlayHint, InlayHintKind, InlayHintLabel};

use crate::ast::*;
use crate::source::{SourceFile, Span};
use crate::types::Type;

use super::Server;
use super::ast_walk::has_unresolved_vars;
use super::conversions::position_to_offset;

impl Server {
    pub(super) fn inlay_hints(&self, params: lsp_types::InlayHintParams) -> Option<Vec<InlayHint>> {
        let uri = &params.text_document.uri;
        let doc = self.documents.get(uri)?;
        let program = doc.program.as_ref()?;
        let source = &doc.source;

        let start_offset = position_to_offset(source, &params.range.start);
        let end_offset = position_to_offset(source, &params.range.end);

        // (The type the check gave each binding, by where its name is.)
        let binders: HashMap<usize, &Type> = (doc.locals.iter())
            .filter_map(|b| Some((b.binding_offset, b.ty.as_ref()?)))
            .collect();
        let mut hints: Vec<HintRecord> = Vec::new();
        for decl in &program.decls {
            walk_decl(decl, &binders, &mut hints);
        }

        let lsp_hints: Vec<InlayHint> = hints
            .into_iter()
            .filter(|h| {
                let off = h.ident_span.start as usize;
                off >= start_offset && off <= end_offset
            })
            .map(|h| HintRecord {
                ty: self.written_here(doc, &h.ty),
                ..h
            })
            .filter_map(|h| render_hint(h, source))
            .collect();

        if lsp_hints.is_empty() {
            None
        } else {
            Some(lsp_hints)
        }
    }
}

// ── Hint collection ────────────────────────────────────────────────

struct HintRecord {
    /// Span of the ident the hint follows. The hint text is rendered
    /// at its end.
    ident_span: Span,
    ty: Type,
}

fn walk_decl(decl: &Decl, binders: &HashMap<usize, &Type>, out: &mut Vec<HintRecord>) {
    match decl {
        Decl::Fn(f) => {
            collect_fn_hints(f, binders, out);
        }
        Decl::Let {
            pattern, ty, value, ..
        } => {
            if ty.is_none()
                && let Some(binding_ty) = &value.ty
            {
                emit_ident_hint(pattern, binding_ty, out);
            }
            walk_expr(value, out);
        }
        Decl::TraitImpl(ti) => {
            for method in &ti.methods {
                collect_fn_hints(method, binders, out);
            }
        }
        Decl::Trait(td) => {
            // Default-method bodies inside trait declarations: same
            // shape as `Decl::TraitImpl`. Methods with no body (pure
            // signatures) yield no hints because `walk_expr` walks an
            // empty body. (A catch-all `_ => {}` arm here once
            // dropped the hints of default bodies.)
            for method in &td.methods {
                collect_fn_hints(method, binders, out);
            }
        }
        _ => {}
    }
}

fn collect_fn_hints(f: &FnDecl, binders: &HashMap<usize, &Type>, out: &mut Vec<HintRecord>) {
    // Param hints: only for params whose author didn't write `: T`.
    for param in &f.params {
        if param.ty.is_some() || param.kind != ParamKind::Data {
            continue;
        }
        if let PatternKind::Ident(_) = &param.pattern.kind {
            // The type the check gave the parameter.
            if let Some(ty) = binders.get(&(param.pattern.span.start as usize))
                && !has_unresolved_vars(ty)
            {
                out.push(HintRecord {
                    ident_span: param.pattern.span,
                    ty: (*ty).clone(),
                });
            }
        }
    }
    walk_expr(&f.body, out);
}

fn walk_expr(expr: &Expr, out: &mut Vec<HintRecord>) {
    if let ExprKind::Block(stmts) = &expr.kind {
        for stmt in stmts {
            match stmt {
                Stmt::Let { pattern, ty, value } => {
                    if ty.is_none()
                        && let Some(binding_ty) = &value.ty
                    {
                        emit_ident_hint(pattern, binding_ty, out);
                    }
                    walk_expr(value, out);
                }
                Stmt::Expr(e) => walk_expr(e, out),
                Stmt::When {
                    expr, else_body, ..
                } => {
                    walk_expr(expr, out);
                    walk_expr(else_body, out);
                }
                Stmt::WhenBool {
                    condition,
                    else_body,
                } => {
                    walk_expr(condition, out);
                    walk_expr(else_body, out);
                }
            }
        }
        return;
    }
    // Closure params without `: T`: the inferred parameter types sit in
    // the closure's own `Fn` type.
    if let ExprKind::Lambda { params, .. } = &expr.kind
        && let Some(Type::Fun(param_tys, _)) = &expr.ty
    {
        for (param, ty) in params.iter().zip(param_tys) {
            if param.ty.is_none() {
                emit_ident_hint(&param.pattern, ty, out);
            }
        }
    }
    expr.for_each_child(|child| walk_expr(child, out));
}

fn emit_ident_hint(pattern: &Pattern, ty: &Type, out: &mut Vec<HintRecord>) {
    if let PatternKind::Ident(name) = &pattern.kind {
        let name_str = crate::intern::resolve(*name);
        if name_str == "_" {
            return;
        }
        if has_unresolved_vars(ty) {
            return;
        }
        out.push(HintRecord {
            ident_span: pattern.span,
            ty: ty.clone(),
        });
    }
    // Destructuring patterns (tuple/record/constructor) intentionally
    // skipped — widths aren't in the AST and hover already covers them.
}

fn render_hint(h: HintRecord, source: &SourceFile) -> Option<InlayHint> {
    // The hint sits just past the identifier.
    let position = source.lsp_position(h.ident_span.end);

    Some(InlayHint {
        position,
        label: InlayHintLabel::String(format!(": {}", h.ty)),
        kind: Some(InlayHintKind::TYPE),
        text_edits: None,
        tooltip: None,
        padding_left: Some(false),
        padding_right: Some(false),
        data: None,
    })
}
