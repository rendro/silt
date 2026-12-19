//! `textDocument/semanticTokens/full` handler.
//!
//! Emits per-identifier semantic token spans (delta-encoded per LSP spec)
//! so clients can color idents by their semantic role (function name vs
//! type name vs parameter vs variable etc.) — a layer of precision
//! beyond what the textmate grammar can deliver. The names coloured are
//! the module's own definitions where it declares them and the names
//! [`Names::of`] lists (the ones references and rename find), each by
//! what it means. A name that means nothing gets no token; the grammar
//! still handles keywords and literals, so a missing token is harmless.

use lsp_types::{
    SemanticToken, SemanticTokenType, SemanticTokens, SemanticTokensLegend, SemanticTokensParams,
    SemanticTokensResult,
};

use crate::ast::Decl;
use crate::defs::{DefId, DefKind, DefTable};
use crate::source::{SourceFile, Span};

use super::Server;
use super::local_bindings::nearest_local_binding_for;

// ── Token legend ───────────────────────────────────────────────────

/// Ordered list of token types this server emits. Clients use the
/// index into this array as the `tokenType` field on each token.
pub(super) const TOKEN_LEGEND: &[SemanticTokenType] = &[
    SemanticTokenType::FUNCTION,    // 0
    SemanticTokenType::TYPE,        // 1
    SemanticTokenType::ENUM,        // 2
    SemanticTokenType::ENUM_MEMBER, // 3
    SemanticTokenType::INTERFACE,   // 4
    SemanticTokenType::PARAMETER,   // 5
    SemanticTokenType::VARIABLE,    // 6
    SemanticTokenType::PROPERTY,    // 7
    SemanticTokenType::KEYWORD,     // 8
];

const TT_FUNCTION: u32 = 0;
const TT_TYPE: u32 = 1;
const TT_ENUM: u32 = 2;
const TT_ENUM_MEMBER: u32 = 3;
const TT_INTERFACE: u32 = 4;
const TT_PARAMETER: u32 = 5;
const TT_VARIABLE: u32 = 6;
const TT_PROPERTY: u32 = 7;
/// A word that is a keyword only where it stands: `deep` before `fn`.
const TT_KEYWORD: u32 = 8;

pub(super) fn semantic_tokens_legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: TOKEN_LEGEND.to_vec(),
        token_modifiers: vec![],
    }
}

// ── Raw token (pre-delta-encoding) ─────────────────────────────────

/// A classified token in absolute line/column (UTF-16) coordinates.
/// We collect these from the names, then sort and delta-encode at the end.
#[derive(Debug, Clone, Copy)]
struct RawToken {
    line: u32,
    col_utf16: u32,
    length_utf16: u32,
    token_type: u32,
}

impl Server {
    pub(super) fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Option<SemanticTokensResult> {
        let doc = self.documents.get(&params.text_document.uri)?;
        let program = doc.program.as_ref()?;
        let (names, session, module) = self.names_of(doc)?;
        let defs = session.defs();
        let source = &doc.source;
        let mut tokens: Vec<RawToken> = Vec::new();
        let mut push =
            |span: Span, token_type: u32| push_token(source, span, token_type, &mut tokens);

        // Where one place has two meanings (a field written without its
        // pattern or value, `P { x }`, is also a binding or a use), the
        // first pushed is kept: the definitions and locals before the
        // fields.
        for id in defs.of_module(module) {
            push(defs.get(*id).span, token_type(defs, *id));
        }
        // `deep` before `fn` is a keyword there (a name everywhere
        // else, so the grammar does not know it); a method has no
        // definition of its own.
        for decl in &program.decls {
            let methods = match decl {
                Decl::Fn(f) => {
                    if let Some(deep) = f.deep {
                        push(deep, TT_KEYWORD);
                    }
                    continue;
                }
                Decl::Trait(t) => &t.methods,
                Decl::TraitImpl(ti) => &ti.methods,
                _ => continue,
            };
            for method in methods {
                push(method.name_span, TT_FUNCTION);
            }
        }
        for used in &names.defs {
            push(used.span, token_type(defs, used.id));
        }
        for local in &names.locals {
            let start = local.span.start as usize;
            if local.parameter {
                push(local.span, TT_PARAMETER);
            } else if local.binder
                || nearest_local_binding_for(&doc.locals, local.name, start).is_some()
            {
                push(local.span, TT_VARIABLE);
            }
        }
        for method in &names.methods {
            push(method.span, TT_FUNCTION);
        }
        for field in &names.fields {
            push(field.span, TT_PROPERTY);
        }

        // LSP requires tokens to be reported in order (sorted by line, then
        // by starting character). Without this, delta encoding produces
        // nonsense deltas. (The sort is stable: of two tokens at one
        // place, the first pushed is kept.)
        tokens.sort_by_key(|t| (t.line, t.col_utf16));
        tokens.dedup_by_key(|t| (t.line, t.col_utf16));

        let data = encode_deltas(&tokens);
        Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data,
        }))
    }
}

// ── Encoding ───────────────────────────────────────────────────────
/// Convert absolute-positioned tokens into the LSP delta-encoded wire
/// format: each token's `deltaLine` is relative to the previous token's
/// line; if they share a line, `deltaStart` is relative to the previous
/// token's start column, otherwise it's the absolute column.
fn encode_deltas(tokens: &[RawToken]) -> Vec<SemanticToken> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut prev_line: u32 = 0;
    let mut prev_col: u32 = 0;
    for (i, t) in tokens.iter().enumerate() {
        let (delta_line, delta_start) = if i == 0 {
            (t.line, t.col_utf16)
        } else if t.line == prev_line {
            (0, t.col_utf16.saturating_sub(prev_col))
        } else {
            (t.line - prev_line, t.col_utf16)
        };
        out.push(SemanticToken {
            delta_line,
            delta_start,
            length: t.length_utf16,
            token_type: t.token_type,
            token_modifiers_bitset: 0,
        });
        prev_line = t.line;
        prev_col = t.col_utf16;
    }
    out
}

/// A token of type `token_type` on the name written at `span` (none
/// for `_` or a span outside the text).
fn push_token(source: &SourceFile, span: Span, token_type: u32, out: &mut Vec<RawToken>) {
    let Some(name) = (span.is_in_source())
        .then(|| source.text.get(span.start as usize..span.end as usize))
        .flatten()
        .filter(|name| !name.is_empty() && *name != "_")
    else {
        return;
    };
    let pos = source.lsp_position(span.start);
    out.push(RawToken {
        line: pos.line,
        col_utf16: pos.character,
        length_utf16: name.encode_utf16().count() as u32,
        token_type,
    });
}

/// The token of a name that means the definition `id`, by its kind.
fn token_type(defs: &DefTable, id: DefId) -> u32 {
    match defs.get(id).kind {
        DefKind::Fn | DefKind::Host => TT_FUNCTION,
        DefKind::Let => TT_VARIABLE,
        DefKind::TypeAlias => TT_TYPE,
        DefKind::Type(_) if defs.variants(id).is_empty() => TT_TYPE,
        DefKind::Type(_) => TT_ENUM,
        DefKind::Variant { .. } => TT_ENUM_MEMBER,
        DefKind::Trait(_) => TT_INTERFACE,
    }
}

// ── Tests ──────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_deltas_single_token() {
        let tokens = vec![RawToken {
            line: 0,
            col_utf16: 3,
            length_utf16: 3,
            token_type: TT_FUNCTION,
        }];
        let encoded = encode_deltas(&tokens);
        assert_eq!(encoded.len(), 1);
        assert_eq!(encoded[0].delta_line, 0);
        assert_eq!(encoded[0].delta_start, 3);
        assert_eq!(encoded[0].length, 3);
        assert_eq!(encoded[0].token_type, TT_FUNCTION);
    }

    #[test]
    fn encode_deltas_same_line() {
        let tokens = vec![
            RawToken {
                line: 0,
                col_utf16: 3,
                length_utf16: 3,
                token_type: TT_FUNCTION,
            },
            RawToken {
                line: 0,
                col_utf16: 10,
                length_utf16: 2,
                token_type: TT_VARIABLE,
            },
        ];
        let encoded = encode_deltas(&tokens);
        // Second token on same line: delta_line=0, delta_start = 10-3 = 7
        assert_eq!(encoded[1].delta_line, 0);
        assert_eq!(encoded[1].delta_start, 7);
    }

    #[test]
    fn encode_deltas_new_line() {
        let tokens = vec![
            RawToken {
                line: 0,
                col_utf16: 3,
                length_utf16: 3,
                token_type: TT_FUNCTION,
            },
            RawToken {
                line: 2,
                col_utf16: 4,
                length_utf16: 1,
                token_type: TT_VARIABLE,
            },
        ];
        let encoded = encode_deltas(&tokens);
        // New line: delta_line = 2, delta_start = absolute col = 4
        assert_eq!(encoded[1].delta_line, 2);
        assert_eq!(encoded[1].delta_start, 4);
    }

    #[test]
    fn legend_has_expected_entries() {
        let legend = semantic_tokens_legend();
        assert_eq!(legend.token_types.len(), TOKEN_LEGEND.len());
        assert!(legend.token_types.contains(&SemanticTokenType::FUNCTION));
        assert!(legend.token_types.contains(&SemanticTokenType::INTERFACE));
        assert!(legend.token_modifiers.is_empty());
    }
}
