//! Generic AST walkers used by the LSP handlers.
//!
//! Handlers use byte-offset cursor positions to locate the expression,
//! identifier, or binding relevant to a request. These helpers traverse
//! the typed AST produced by the parser/typechecker and surface the
//! deepest (most specific) match for a given cursor.

use crate::ast::*;
use crate::intern::{Symbol, intern};
use crate::source::Span;
use crate::types::{RigidId, TyVar, Type, free_vars_in, substitute_vars};

// ── Type display helpers ───────────────────────────────────────────

/// Returns true if the type contains any unresolved type variables (e.g. Var(189)).
pub(super) fn has_unresolved_vars(ty: &Type) -> bool {
    ty.any(&mut |t| matches!(t, Type::Var(_)))
}

/// `ty` with each type variable nothing decided written as a letter, in
/// the order they first appear (`Fn(a) -> a`).
pub(super) fn written_with_letters(ty: &Type) -> Type {
    written_with_letters_after(ty, &[])
}

/// `written_with_letters`, the variables of `first` named first, in their
/// order: a local's type in the letters of the signature around it (`y`
/// of `fn pair(x: a, y: b)` is `b`).
pub(super) fn written_with_letters_after(ty: &Type, first: &[TyVar]) -> Type {
    let mut order = first.to_vec();
    order.extend(free_vars_in(ty).into_iter().filter(|v| !first.contains(v)));
    let letters: std::collections::HashMap<TyVar, Type> = (order.into_iter())
        .zip(b'a'..=b'z')
        .map(|(var, letter)| {
            let name = intern(&char::from(letter).to_string());
            (var, Type::Rigid(RigidId { var, name }))
        })
        .collect();
    substitute_vars(ty, &letters)
}

// ── AST walkers (offset-based) ─────────────────────────────────────

/// A body of a program: what a function or a top-level `let` runs.
pub(super) enum Body<'a> {
    /// A function's, with its parameters: a top-level one's, or (with
    /// `method`) an impl's or a trait's method's (a method written
    /// without a body, `is_signature_only`, has an empty one).
    Fn { f: &'a FnDecl, method: bool },
    /// A top-level `let`'s value.
    Let {
        pattern: &'a Pattern,
        ty: Option<&'a TypeExpr>,
        value: &'a Expr,
    },
}

impl<'a> Body<'a> {
    /// The expression it runs.
    pub(super) fn expr(&self) -> &'a Expr {
        match self {
            Body::Fn { f, .. } => &f.body,
            Body::Let { value, .. } => value,
        }
    }
}

/// The bodies of the declaration `decl`, in the order it writes them.
pub(super) fn bodies(decl: &Decl) -> impl Iterator<Item = Body<'_>> {
    let (fns, method, value) = match decl {
        Decl::Fn(f) => (std::slice::from_ref(f), false, None),
        Decl::TraitImpl(ti) => (&ti.methods[..], true, None),
        Decl::Trait(t) => (&t.methods[..], true, None),
        Decl::Let {
            pattern, ty, value, ..
        } => {
            let ty = ty.as_ref();
            (&[][..], false, Some(Body::Let { pattern, ty, value }))
        }
        _ => (&[][..], false, None),
    };
    (fns.iter().map(move |f| Body::Fn { f, method })).chain(value)
}

/// Every expression of the bodies of `program` whose span holds byte
/// `cursor` (its end included), in the order a walk meets them: each
/// before the expressions inside it. (A default method's body is typed
/// where it is written, in the trait; the copy an impl that omits the
/// method gets carries no types.)
pub(super) fn exprs_at(program: &Program, cursor: usize) -> Vec<&Expr> {
    fn walk<'a>(expr: &'a Expr, cursor: usize, out: &mut Vec<&'a Expr>) {
        if (expr.span.start as usize..=expr.span.end as usize).contains(&cursor) {
            out.push(expr);
        }
        expr.for_each_child(|child| walk(child, cursor, out));
    }
    let mut out = Vec::new();
    for body in program.decls.iter().flat_map(bodies) {
        // (A method with no body has none to walk.)
        if !matches!(body, Body::Fn { f, .. } if f.is_signature_only) {
            walk(body.expr(), cursor, &mut out);
        }
    }
    out
}

/// The type of the deepest expression at byte `cursor` (its end not
/// included) that the checker gave one. A type written in an expression
/// (`Id` of `let i: Id = v` in a block) is no expression: none.
pub(super) fn find_type_at_offset(program: &Program, cursor: usize) -> Option<Type> {
    for expr in exprs_at(program, cursor).into_iter().rev() {
        if cursor >= expr.span.end as usize {
            continue;
        }
        if in_written_type(expr, cursor) {
            return None;
        }
        if let Some(ty) = &expr.ty {
            return Some(ty.clone());
        }
    }
    None
}

/// Whether byte `cursor` is in a type that `expr` itself writes: the
/// annotation of a `let` of a block, of a closure's parameter, of an
/// ascription.
fn in_written_type(expr: &Expr, cursor: usize) -> bool {
    let holds = |ty: &TypeExpr| (ty.span.start as usize..ty.span.end as usize).contains(&cursor);
    match &expr.kind {
        ExprKind::Block(stmts) => stmts.iter().any(|stmt| match stmt {
            Stmt::Let { ty: Some(ty), .. } => holds(ty),
            _ => false,
        }),
        ExprKind::Lambda { params, .. } => params.iter().any(|p| p.ty.as_ref().is_some_and(holds)),
        ExprKind::Ascription(_, ty) => holds(ty),
        _ => false,
    }
}

/// Whether the name at byte `cursor` is an expression (a name used as a
/// value) that the checker gave no type a value of a type has: one it
/// rejected (`Option` in `(Option, 1)`), not one it took as a type value
/// (`Int` in `json.parse(s, Int)`).
pub(super) fn rejected_type_value_at(program: &Program, cursor: usize) -> bool {
    let deepest =
        (exprs_at(program, cursor).into_iter().rev()).find(|expr| cursor < expr.span.end as usize);
    match deepest.map(|expr| (&expr.kind, &expr.ty)) {
        Some((ExprKind::Ident(_), Some(Type::Generic(name, _)))) => {
            !name.is_builtin(crate::defs::TYPE_OF)
        }
        Some((ExprKind::Ident(_), _)) => true,
        _ => false,
    }
}

/// The field access whose field name holds byte `cursor` (`p.age` with
/// the cursor on `age`, its end included), when the checker selected a
/// field there, not a method: the access, the receiver's type, the field
/// and the span of its name.
pub(super) fn find_field_access_at(
    program: &Program,
    cursor: usize,
) -> Option<(&Expr, &Type, Symbol, Span)> {
    exprs_at(program, cursor)
        .into_iter()
        .rev()
        .find_map(|expr| match (&expr.kind, expr.sel) {
            (
                ExprKind::FieldAccess(receiver, field, span),
                Some(Selection::Field | Selection::FieldCall),
            ) if (span.start as usize..=span.end as usize).contains(&cursor) => {
                Some((expr, receiver.ty.as_ref()?, *field, *span))
            }
            _ => None,
        })
}

/// The method named through its trait whose name holds byte `cursor`
/// (`size` in `Sized.size(b)`), as its trait and its name.
pub(super) fn find_trait_method_at(
    program: &Program,
    cursor: usize,
) -> Option<(crate::defs::TraitId, Symbol)> {
    exprs_at(program, cursor)
        .into_iter()
        .rev()
        .find_map(|expr| match (&expr.kind, expr.sel) {
            (
                ExprKind::FieldAccess(receiver, field, span),
                Some(
                    Selection::Impl { tr, .. }
                    | Selection::Native { tr }
                    | Selection::Dynamic { tr, .. },
                ),
            ) if (span.start as usize..=span.end as usize).contains(&cursor)
                && receiver.ty.is_none() =>
            {
                Some((tr, *field))
            }
            _ => None,
        })
}

// ── Tests ─────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::testing::checked_program;
    use crate::types::Container;

    // ── has_unresolved_vars ───────────────────────────────────────

    #[test]
    fn test_has_unresolved_vars_concrete() {
        assert!(!has_unresolved_vars(&Type::Int));
        assert!(!has_unresolved_vars(&Type::String));
        assert!(!has_unresolved_vars(&Type::Fun(
            vec![Type::Int],
            Box::new(Type::Bool)
        )));
    }

    #[test]
    fn test_has_unresolved_vars_with_var() {
        assert!(has_unresolved_vars(&Type::Var(0)));
        assert!(has_unresolved_vars(&Type::Fun(
            vec![Type::Var(1)],
            Box::new(Type::Int)
        )));
        assert!(has_unresolved_vars(&Type::Container(Container::List(
            Box::new(Type::Var(2))
        ))));
    }

    #[test]
    fn test_has_unresolved_vars_nested() {
        assert!(has_unresolved_vars(&Type::Generic(
            crate::types::TypeRef::test("Foo"),
            vec![Type::Var(0)]
        )));
        assert!(!has_unresolved_vars(&Type::Generic(
            crate::types::TypeRef::test("Foo"),
            vec![Type::Int]
        )));
    }

    // ── has_unresolved_vars: function types ───────────────────────

    #[test]
    fn test_has_unresolved_vars_in_return_type() {
        let ty = Type::Fun(vec![Type::Int], Box::new(Type::Var(5)));
        assert!(has_unresolved_vars(&ty));
    }

    #[test]
    fn test_has_unresolved_vars_tuple() {
        assert!(!has_unresolved_vars(&Type::Container(Container::Tuple(
            vec![Type::Int, Type::String]
        ))));
        assert!(has_unresolved_vars(&Type::Container(Container::Tuple(
            vec![Type::Int, Type::Var(0)]
        ))));
    }

    // ── find_type_at_offset ──────────────────────────────────────

    #[test]
    fn test_find_type_at_offset_typed() {
        let source = "fn main() { 42 }";
        let program = crate::lsp::testing::checked_program(source);

        // The literal 42 should have type Int
        let ty = find_type_at_offset(&program, 13); // offset of "42"
        assert_eq!(ty, Some(Type::Int));
    }

    // ── find_type_at_offset: richer expressions ──────────────────

    #[test]
    fn test_find_type_at_offset_string() {
        let source = r#"fn main() { "hello" }"#;
        let program = crate::lsp::testing::checked_program(source);

        let ty = find_type_at_offset(&program, 13);
        assert_eq!(ty, Some(Type::String));
    }

    #[test]
    fn test_find_type_at_offset_bool() {
        let source = "fn main() { true }";
        let program = crate::lsp::testing::checked_program(source);

        let ty = find_type_at_offset(&program, 13);
        assert_eq!(ty, Some(Type::Bool));
    }

    #[test]
    fn test_find_type_at_offset_binary_expr() {
        let source = "fn main() { 1 + 2 }";
        let program = crate::lsp::testing::checked_program(source);

        // The whole binary expression should be Int
        let ty = find_type_at_offset(&program, 13);
        assert_eq!(ty, Some(Type::Int));
    }

    #[test]
    fn test_find_type_at_offset_list() {
        // The `[` at offset 12 is the list start; offset 13 lands on element `1`
        // which is the deepest expression and has type Int.
        // Use the bracket offset to find the list type.
        let source = "fn main() { [1, 2, 3] }";
        let program = crate::lsp::testing::checked_program(source);

        let ty = find_type_at_offset(&program, 12);
        assert_eq!(
            ty,
            Some(Type::Container(Container::List(Box::new(Type::Int))))
        );
    }

    // ── find_type_at_offset: let bindings ────────────────────────

    #[test]
    fn test_find_type_at_offset_in_let() {
        let source = "fn main() {\n  let x = 42\n  x\n}";
        let program = checked_program(source);

        // 'x' in the last expression (offset 27)
        let ty = find_type_at_offset(&program, 27);
        assert_eq!(ty, Some(Type::Int));
    }

    // ── find_type_at_offset: call callee identifiers ──

    #[test]
    fn test_find_type_at_offset_callee_ident_is_fn_signature() {
        // The cursor on a call's CALLEE identifier must surface the
        // fn's signature, not the call's RESULT type. The typechecker's
        // named-callee shortcut in the `ExprKind::Call` arm used to
        // skip stashing `callee.ty`, so this walk fell back to the
        // enclosing Call node's result type (`Int` here).
        let source = "fn add(a: Int, b: Int) -> Int { a + b }\nfn main() { add(1, 2) }\n";
        let program = checked_program(source);

        let callee_offset = source.rfind("add(").unwrap();
        let ty = find_type_at_offset(&program, callee_offset);
        assert_eq!(
            ty,
            Some(Type::Fun(vec![Type::Int, Type::Int], Box::new(Type::Int))),
            "callee ident must carry the fn signature, not the call result"
        );
    }

    #[test]
    fn test_find_type_at_offset_piped_callee_ident_is_fn_signature() {
        // Same lock for the Pipe arm's named-callee shortcut:
        // `1 |> add(2)` desugars to `add(1, 2)` and the callee ident
        // must carry the fn signature.
        let source = "fn add(a: Int, b: Int) -> Int { a + b }\nfn main() { 1 |> add(2) }\n";
        let program = checked_program(source);

        let callee_offset = source.rfind("add(").unwrap();
        let ty = find_type_at_offset(&program, callee_offset);
        assert_eq!(
            ty,
            Some(Type::Fun(vec![Type::Int, Type::Int], Box::new(Type::Int))),
            "piped callee ident must carry the fn signature"
        );
    }
}
