//! Generic AST walkers used by the LSP handlers.
//!
//! Handlers use byte-offset cursor positions to locate the expression,
//! identifier, or binding relevant to a request. These helpers traverse
//! the typed AST produced by the parser/typechecker and surface the
//! deepest (most specific) match for a given cursor.

use crate::ast::*;
use crate::intern::{Symbol, intern};
use crate::types::{RigidId, Scheme, TyVar, Type, free_vars_in, substitute_vars};

// ── Type display helpers ───────────────────────────────────────────

/// Returns true if the type contains any unresolved type variables (e.g. Var(189)).
pub(super) fn has_unresolved_vars(ty: &Type) -> bool {
    match ty {
        Type::Var(_) => true,
        Type::Fun(params, ret) => {
            params.iter().any(has_unresolved_vars) || has_unresolved_vars(ret)
        }
        Type::Container(c) => c.parts().any(has_unresolved_vars),
        Type::Generic(_, args) | Type::Con(_, args) => args.iter().any(has_unresolved_vars),
        Type::App(k, v) => has_unresolved_vars(k) || has_unresolved_vars(v),
        _ => false,
    }
}

/// The type of the scheme `scheme` with its type variables written as
/// letters, in the order they first appear (`Fn(a, Fn(a) -> b) -> b`).
pub(super) fn written_general(scheme: &Scheme) -> Type {
    let letters: std::collections::HashMap<TyVar, Type> = free_vars_in(&scheme.ty)
        .into_iter()
        .filter(|var| scheme.vars.contains(var))
        .zip(b'a'..=b'z')
        .map(|(var, letter)| {
            let name = intern(&char::from(letter).to_string());
            (var, Type::Rigid(RigidId { var, name }))
        })
        .collect();
    substitute_vars(&scheme.ty, &letters)
}

/// `ty` with each type variable nothing decided written as a letter, in
/// the order they first appear (`Fn(a) -> a`).
pub(super) fn written_with_letters(ty: &Type) -> Type {
    let letters: std::collections::HashMap<TyVar, Type> = (free_vars_in(ty).into_iter())
        .zip(b'a'..=b'z')
        .map(|(var, letter)| {
            let name = intern(&char::from(letter).to_string());
            (var, Type::Rigid(RigidId { var, name }))
        })
        .collect();
    substitute_vars(ty, &letters)
}

// ── AST walkers (offset-based) ─────────────────────────────────────

/// Find the inferred type of the deepest expression at the cursor byte offset.
pub(super) fn find_type_at_offset(program: &Program, cursor: usize) -> Option<Type> {
    let mut best: Option<Type> = None;
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) => {
                find_type_in_expr(&f.body, cursor, &mut best);
            }
            Decl::Let { value, .. } => {
                find_type_in_expr(value, cursor, &mut best);
            }
            Decl::TraitImpl(ti) => {
                for method in &ti.methods {
                    find_type_in_expr(&method.body, cursor, &mut best);
                }
            }
            // A default method's body is typed where it is written: in
            // the trait. (The copy an impl that omits the method gets
            // carries no types.)
            Decl::Trait(t) => {
                for method in &t.methods {
                    find_type_in_expr(&method.body, cursor, &mut best);
                }
            }
            _ => {}
        }
    }
    best
}

/// Recurse depth-first into `expr`, updating `best` with the deepest
/// `expr.ty` whose span holds the cursor. The children are the ones
/// [`Expr::for_each_child`] lists. The pre-check on the outer expression
/// runs first so a deeper match overwrites it.
fn find_type_in_expr(expr: &Expr, cursor: usize, best: &mut Option<Type>) {
    // The cursor must be inside this expression's span. We rely on
    // depth-first traversal: the deepest (most specific) match wins.
    if (expr.span.start as usize..expr.span.end as usize).contains(&cursor)
        && let Some(ref ty) = expr.ty
    {
        *best = Some(ty.clone());
    }
    expr.for_each_child(|child| find_type_in_expr(child, cursor, best));
}

/// Whether the name at byte `cursor` is an expression (a name used as a
/// value) that the checker gave no type a value of a type has: one it
/// rejected (`Option` in `(Option, 1)`), not one it took as a type value
/// (`Int` in `json.parse(s, Int)`).
pub(super) fn rejected_type_value_at(program: &Program, cursor: usize) -> bool {
    fn walk(expr: &Expr, cursor: usize, found: &mut Option<bool>) {
        if (expr.span.start as usize..expr.span.end as usize).contains(&cursor) {
            *found = Some(match (&expr.kind, &expr.ty) {
                (ExprKind::Ident(_), Some(Type::Generic(name, _))) => {
                    !name.is_builtin(crate::defs::TYPE_OF)
                }
                (ExprKind::Ident(_), _) => true,
                _ => false,
            });
        }
        expr.for_each_child(|child| walk(child, cursor, found));
    }
    let mut found = None;
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) => walk(&f.body, cursor, &mut found),
            Decl::Let { value, .. } => walk(value, cursor, &mut found),
            Decl::TraitImpl(ti) => ti
                .methods
                .iter()
                .for_each(|m| walk(&m.body, cursor, &mut found)),
            Decl::Trait(t) => t
                .methods
                .iter()
                .for_each(|m| walk(&m.body, cursor, &mut found)),
            _ => {}
        }
    }
    found.unwrap_or(false)
}

/// The field access whose field name holds byte `cursor` (`p.age` with
/// the cursor on `age`), as the receiver's type and the field: one the
/// checker selected as a field, not a method.
pub(super) fn find_field_access_at(program: &Program, cursor: usize) -> Option<(Type, Symbol)> {
    fn walk(expr: &Expr, cursor: usize, found: &mut Option<(Type, Symbol)>) {
        if let ExprKind::FieldAccess(receiver, field, field_span) = &expr.kind
            && (field_span.start as usize..=field_span.end as usize).contains(&cursor)
            && matches!(expr.sel, Some(Selection::Field | Selection::FieldCall))
            && let Some(ty) = &receiver.ty
        {
            *found = Some((ty.clone(), *field));
        }
        expr.for_each_child(|child| walk(child, cursor, found));
    }
    let mut found = None;
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) => walk(&f.body, cursor, &mut found),
            Decl::Let { value, .. } => walk(value, cursor, &mut found),
            Decl::TraitImpl(ti) => ti
                .methods
                .iter()
                .for_each(|m| walk(&m.body, cursor, &mut found)),
            Decl::Trait(t) => t
                .methods
                .iter()
                .for_each(|m| walk(&m.body, cursor, &mut found)),
            _ => {}
        }
    }
    found
}

/// The method named through its trait whose name holds byte `cursor`
/// (`size` in `Sized.size(b)`), as its trait and its name.
pub(super) fn find_trait_method_at(
    program: &Program,
    cursor: usize,
) -> Option<(crate::defs::TraitId, Symbol)> {
    fn walk(expr: &Expr, cursor: usize, found: &mut Option<(crate::defs::TraitId, Symbol)>) {
        if let ExprKind::FieldAccess(receiver, field, field_span) = &expr.kind
            && (field_span.start as usize..=field_span.end as usize).contains(&cursor)
            && receiver.ty.is_none()
            && let Some(
                Selection::Impl { tr, .. }
                | Selection::Native { tr }
                | Selection::Dynamic { tr, .. },
            ) = expr.sel
        {
            *found = Some((tr, *field));
        }
        expr.for_each_child(|child| walk(child, cursor, found));
    }
    let mut found = None;
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) => walk(&f.body, cursor, &mut found),
            Decl::Let { value, .. } => walk(value, cursor, &mut found),
            Decl::TraitImpl(ti) => ti
                .methods
                .iter()
                .for_each(|m| walk(&m.body, cursor, &mut found)),
            Decl::Trait(t) => t
                .methods
                .iter()
                .for_each(|m| walk(&m.body, cursor, &mut found)),
            _ => {}
        }
    }
    found
}

/// Walk the entire AST to find the type of a variable by name.
/// Returns the most deeply nested (most specific) type found for the identifier.
pub(super) fn find_ident_type_by_name(program: &Program, name: &str) -> Option<Type> {
    let sym = intern(name);
    let mut result: Option<Type> = None;
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) => find_ident_type_in_expr(&f.body, sym, &mut result),
            Decl::Let { value, .. } => find_ident_type_in_expr(value, sym, &mut result),
            Decl::TraitImpl(ti) => {
                for method in &ti.methods {
                    find_ident_type_in_expr(&method.body, sym, &mut result);
                }
            }
            _ => {}
        }
    }
    result
}

fn find_ident_type_in_expr(expr: &Expr, name: Symbol, result: &mut Option<Type>) {
    if let ExprKind::Ident(ident_name) = &expr.kind
        && *ident_name == name
        && let Some(ty) = &expr.ty
        && !has_unresolved_vars(ty)
    {
        *result = Some(ty.clone());
    }
    expr.for_each_child(|child| find_ident_type_in_expr(child, name, result));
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
