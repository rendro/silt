//! Build the definition map for a program: the top-level-declaration
//! symbols (functions, types, enum variants, trait names, top-level
//! `let` bindings) mapped to their `DefInfo` record.

use std::collections::HashMap;

use crate::ast::*;
use crate::intern::Symbol;
use crate::types::Type;

use super::state::DefInfo;

// ── Build definitions map from declarations ────────────────────────

/// `defs`, the definitions of the module `module` of `session`, with
/// the signature the checker writes for each of its generic functions,
/// for hover.
pub(super) fn with_signatures(
    mut defs: HashMap<Symbol, DefInfo>,
    session: &crate::session::Session,
    module: crate::defs::ModuleId,
) -> HashMap<Symbol, DefInfo> {
    let Some(analysis) = session.module_analysis(module) else {
        return defs;
    };
    for (name, def) in defs.iter_mut() {
        if let Some(crate::typechecker::names::Binding::Def(id)) = analysis.scope.values.get(name)
            && session.defs().get(*id).module == module
            && let Some(signature) = session.tables().signature_of(*id)
            && signature.generic
        {
            def.signature = Some(signature.clone());
        }
    }
    defs
}

/// `top_level` is the checker's type of each top-level value (`None`
/// for a workspace file that is only parsed).
pub(super) fn build_definitions(
    program: &Program,
    top_level: Option<&HashMap<Symbol, Type>>,
) -> HashMap<Symbol, DefInfo> {
    let checked = |name: Symbol| top_level.and_then(|types| types.get(&name)).cloned();
    let mut defs = HashMap::new();
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) => {
                let fn_ty = checked(f.name);
                let params = fn_param_names(f);
                defs.insert(
                    f.name,
                    DefInfo {
                        signature: None,
                        fields: None,
                        ty: fn_ty,
                        params,
                        doc: f.doc.clone(),
                    },
                );
            }
            Decl::Type(t) => {
                defs.insert(
                    t.name,
                    DefInfo {
                        signature: None,
                        fields: None,
                        ty: None,
                        params: vec![],
                        doc: t.doc.clone(),
                    },
                );
                if let TypeBody::Enum(variants) = &t.body {
                    for v in variants {
                        defs.insert(
                            v.name,
                            DefInfo {
                                signature: None,
                                fields: Some(
                                    v.fields
                                        .iter()
                                        .map(crate::typechecker::type_expr_text)
                                        .collect(),
                                ),
                                ty: None,
                                params: vec![],
                                // Variants inherit the enum's doc
                                // string. Phase 1 does not surface
                                // per-variant docs (no syntax); the
                                // enum-level doc is the nearest useful
                                // bit of context for hover on `Some`
                                // or `Red`.
                                doc: t.doc.clone(),
                            },
                        );
                    }
                }
            }
            Decl::Trait(t) => {
                defs.insert(
                    t.name,
                    DefInfo {
                        signature: None,
                        fields: None,
                        ty: None,
                        params: vec![],
                        doc: t.doc.clone(),
                    },
                );
            }
            // Each name a top-level `let` binds, with the checker's type;
            // only a `let` of one name gives it the `let`'s doc.
            Decl::Let { pattern, doc, .. } => {
                let doc = matches!(pattern.kind, PatternKind::Ident(_)).then(|| doc.clone());
                for name in pattern.binder_names() {
                    let info = DefInfo {
                        signature: None,
                        fields: None,
                        ty: checked(name),
                        params: vec![],
                        doc: doc.clone().flatten(),
                    };
                    defs.insert(name, info);
                }
            }
            _ => {}
        }
    }
    defs
}

pub(super) fn fn_param_names(f: &FnDecl) -> Vec<String> {
    f.params
        .iter()
        .map(|p| match &p.pattern.kind {
            PatternKind::Ident(name) => name.to_string(),
            _ => "_".to_string(),
        })
        .collect()
}

/// Find the type of the first Ident expression matching `name` in the body.
pub(super) fn find_param_type(expr: &Expr, name: Symbol) -> Option<Type> {
    if let ExprKind::Ident(n) = &expr.kind
        && *n == name
    {
        return expr.ty.clone();
    }
    // Search children
    let mut result = None;
    expr.for_each_child(|child| {
        if result.is_none() {
            result = find_param_type(child, name);
        }
    });
    result
}

// ── Tests ─────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intern::intern;

    // ── build_definitions ─────────────────────────────────────────

    #[test]
    fn test_build_definitions_from_program() {
        let source =
            "fn add(a, b) { a + b }\ntype Color {\n  Red,\n  Green,\n  Blue,\n}\nlet x = 42";
        let (program, top_level) = crate::lsp::testing::checked(source);
        let defs = build_definitions(&program, Some(&top_level));

        assert!(defs.contains_key(&intern("add")), "should have fn 'add'");
        assert!(
            defs.contains_key(&intern("Color")),
            "should have type 'Color'"
        );
        assert!(
            defs.contains_key(&intern("Red")),
            "should have variant 'Red'"
        );
        assert!(
            defs.contains_key(&intern("Green")),
            "should have variant 'Green'"
        );
        assert!(
            defs.contains_key(&intern("Blue")),
            "should have variant 'Blue'"
        );
        assert!(
            defs.contains_key(&intern("x")),
            "should have let binding 'x'"
        );
    }

    #[test]
    fn test_build_definitions_fn_has_params() {
        let source = "fn greet(name, times) { name }";
        let program = crate::lsp::testing::parsed(source);
        let defs = build_definitions(&program, None);

        let def = defs.get(&intern("greet")).unwrap();
        assert_eq!(def.params, vec!["name", "times"]);
    }

    // ── build_definitions: traits and let bindings ────────────────

    #[test]
    fn test_build_definitions_trait() {
        let source = "trait Printable {\n  fn show(self) -> String\n}\nfn main() { 0 }";
        let (program, top_level) = crate::lsp::testing::checked(source);
        let defs = build_definitions(&program, Some(&top_level));

        assert!(
            defs.contains_key(&intern("Printable")),
            "should have trait 'Printable'"
        );
    }

    #[test]
    fn test_build_definitions_let_type() {
        let source = "let x = 42\nfn main() { x }";
        let (program, top_level) = crate::lsp::testing::checked(source);
        let defs = build_definitions(&program, Some(&top_level));

        let def = defs.get(&intern("x")).expect("should have 'x'");
        assert_eq!(def.ty, Some(Type::Int));
    }

    // ── document_symbols via build_definitions ────────────────────

    #[test]
    fn test_build_definitions_enum_variants() {
        let source = "type Shape {\n  Circle(Float),\n  Rect(Float, Float),\n}\nfn main() { 0 }";
        let (program, top_level) = crate::lsp::testing::checked(source);
        let defs = build_definitions(&program, Some(&top_level));

        assert!(defs.contains_key(&intern("Shape")));
        assert!(defs.contains_key(&intern("Circle")));
        assert!(defs.contains_key(&intern("Rect")));
    }

    #[test]
    fn test_build_definitions_multiple_functions() {
        let source = "fn add(a, b) { a + b }\nfn sub(a, b) { a - b }\nfn main() { 0 }";
        let (program, top_level) = crate::lsp::testing::checked(source);
        let defs = build_definitions(&program, Some(&top_level));

        assert!(defs.contains_key(&intern("add")));
        assert!(defs.contains_key(&intern("sub")));
        let add = defs.get(&intern("add")).unwrap();
        assert_eq!(add.params, vec!["a", "b"]);
        // Type should be (Int, Int) -> Int after inference
        assert!(add.ty.is_some());
    }

    /// A function's type is the checker's.
    #[test]
    fn a_function_has_the_checker_type() {
        let source = "fn double(n) { n * 2 }";
        let (program, top_level) = crate::lsp::testing::checked(source);
        let defs = build_definitions(&program, Some(&top_level));
        assert_eq!(
            defs[&intern("double")].ty,
            Some(Type::Fun(vec![Type::Int], Box::new(Type::Int)))
        );
    }

    #[test]
    fn test_fn_param_names() {
        let source = "fn add(x, y) { x + y }";
        let program = crate::lsp::testing::parsed(source);

        if let Decl::Fn(f) = &program.decls[0] {
            let names = fn_param_names(f);
            assert_eq!(names, vec!["x", "y"]);
        } else {
            panic!("expected Fn decl");
        }
    }
}
