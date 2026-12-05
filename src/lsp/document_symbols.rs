//! `textDocument/documentSymbol` handler, and the symbols a module's
//! declarations declare, which the outline and the workspace symbols
//! both list.

use lsp_types::{DocumentSymbol, DocumentSymbolResponse, SymbolKind};

use crate::ast::*;
use crate::intern::{Symbol, intern};
use crate::source::Span;

use super::Server;
use super::conversions::span_to_range;

/// A symbol a declaration declares.
pub(super) struct DeclSymbol {
    pub(super) name: String,
    pub(super) kind: SymbolKind,
    /// Where the name is written (an impl, which has none: the whole
    /// impl).
    pub(super) name_span: Span,
    /// The whole declaration.
    pub(super) span: Span,
    /// The enum of a variant.
    pub(super) container: Option<Symbol>,
}

/// The symbols the declarations of `program` declare, in order: each
/// function, type (a variant after its enum), trait, name a top-level
/// `let` binds (a constant), and each impl, as `impl T for X`.
pub(super) fn decl_symbols(program: &Program) -> Vec<DeclSymbol> {
    let mut out = Vec::new();
    let mut push = |name: String, kind, name_span, span, container| {
        out.push(DeclSymbol {
            name,
            kind,
            name_span,
            span,
            container,
        });
    };
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) => push(
                f.name.to_string(),
                SymbolKind::FUNCTION,
                f.name_span,
                f.span,
                None,
            ),
            Decl::Type(t) => {
                let kind = match &t.body {
                    TypeBody::Enum(_) => SymbolKind::ENUM,
                    TypeBody::Record(_) => SymbolKind::STRUCT,
                    // (An alias is no type of its own.)
                    TypeBody::Alias(_) => SymbolKind::TYPE_PARAMETER,
                };
                push(t.name.to_string(), kind, t.name_span, t.span, None);
                if let TypeBody::Enum(variants) = &t.body {
                    for v in variants {
                        let kind = SymbolKind::ENUM_MEMBER;
                        push(
                            v.name.to_string(),
                            kind,
                            v.name_span,
                            v.name_span,
                            Some(t.name),
                        );
                    }
                }
            }
            Decl::Trait(t) => push(
                t.name.to_string(),
                SymbolKind::INTERFACE,
                t.name_span,
                t.span,
                None,
            ),
            Decl::Let { pattern, span, .. } => {
                for (name, at) in pattern.binders() {
                    push(name.to_string(), SymbolKind::CONSTANT, at, *span, None);
                }
            }
            Decl::TraitImpl(ti) => {
                let name = format!("impl {} for {}", ti.trait_name, ti.target_type);
                push(name, SymbolKind::NAMESPACE, ti.span, ti.span, None);
            }
            Decl::Import(..) => {}
        }
    }
    out
}

impl Server {
    /// The outline of a document: its declarations' symbols, the
    /// variants of an enum as its children; a function and a constant
    /// with the checker's type.
    #[allow(deprecated)] // DocumentSymbol::deprecated field
    pub(super) fn document_symbols(
        &self,
        params: lsp_types::DocumentSymbolParams,
    ) -> Option<DocumentSymbolResponse> {
        let doc = self.documents.get(&params.text_document.uri)?;
        let program = doc.program.as_ref()?;
        let mut symbols: Vec<DocumentSymbol> = Vec::new();
        for symbol in decl_symbols(program) {
            let typed = matches!(symbol.kind, SymbolKind::FUNCTION | SymbolKind::CONSTANT);
            let detail = (doc.definitions.get(&intern(&symbol.name)))
                .filter(|_| typed)
                .and_then(|d| d.ty.as_ref())
                .map(|t| format!("{}", self.written_here(doc, t)));
            let entry = DocumentSymbol {
                name: symbol.name,
                detail,
                kind: symbol.kind,
                range: span_to_range(&symbol.span, &doc.source),
                selection_range: span_to_range(&symbol.name_span, &doc.source),
                tags: None,
                deprecated: None,
                children: None,
            };
            match (symbol.container, symbols.last_mut()) {
                (Some(_), Some(ty)) => ty.children.get_or_insert_with(Vec::new).push(entry),
                _ => symbols.push(entry),
            }
        }
        Some(DocumentSymbolResponse::Nested(symbols))
    }
}
