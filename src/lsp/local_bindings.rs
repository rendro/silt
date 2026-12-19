//! The local bindings of a document: every name a parameter, a `let` in
//! a body, a `when let`, a match arm or a closure binds, with the span
//! of the name where it is bound and the range of the source it is
//! visible in. Hover, go-to-definition, references and rename find a
//! local by them: a use is the binding of its name with the smallest
//! range around it.

use std::collections::HashMap;

use crate::ast::*;
use crate::intern::{Symbol, resolve};
use crate::types::{Container, Type};

use crate::defs::Res;
use crate::source::Span;
use crate::typechecker::Tables;

use super::fields::RecordFields;
use super::state::{LocalBinding, PatternName};

// ── Local binding collection (for hover/goto on locals) ──────────────

/// `ty`, unless it is only a type variable the checker left unresolved,
/// which is no type to show.
fn known(ty: &Type) -> Option<Type> {
    (!matches!(ty, Type::Var(_))).then(|| ty.clone())
}

/// What the walk of a module's bindings reads, and what it finds.
struct Collect<'a> {
    records: &'a RecordFields,
    /// The checks of the module's session, if it has them: the variants
    /// of each enum.
    tables: Option<&'a Tables>,
    /// The type the check gave each name a pattern binds, by the span
    /// of the name (`ModuleAnalysis::binders`), if the module has a
    /// check: a binding has its type from there alone.
    binders: Option<&'a HashMap<Span, Type>>,
    bindings: Vec<LocalBinding>,
    names: Vec<PatternName>,
    /// Whether the pattern being walked matches a value whose type the
    /// checker left a variable (see `collect_matched`).
    untyped: bool,
}

/// Every local binding of `program`, and every constructor its patterns
/// name.
///
/// Each binding has the type the check gave it (`binders`, by the span
/// of its name). A top-level function's parameters are matched against
/// the checker's type of the function (`top_level`), when there is one,
/// for the names their patterns write that bind nothing.
pub(super) fn collect_local_bindings(
    program: &Program,
    source: &str,
    top_level: Option<&HashMap<Symbol, Type>>,
    binders: Option<&HashMap<Span, Type>>,
    records: &RecordFields,
    tables: Option<&Tables>,
) -> (Vec<LocalBinding>, Vec<PatternName>) {
    let mut out = Collect {
        records,
        tables,
        binders,
        bindings: Vec::new(),
        names: Vec::new(),
        untyped: false,
    };
    for decl in &program.decls {
        match decl {
            Decl::Fn(f) => {
                let body_start = f.body.span.start as usize;
                let body_end = f.body.span.end as usize;
                let param_types = match top_level.and_then(|types| types.get(&f.name)) {
                    Some(Type::Fun(params, _)) if params.len() == f.params.len() => {
                        Some(params.as_slice())
                    }
                    _ => None,
                };
                // The parameters, each name at its own span.
                for (i, param) in f.params.iter().enumerate() {
                    let ty = param_types.map(|types| &types[i]);
                    collect_pattern_bindings(&param.pattern, body_start, ty, body_end, &mut out);
                }
                collect_local_bindings_in_expr(&f.body, body_end, &mut out);
            }
            Decl::Let { value, .. } => {
                collect_local_bindings_in_expr(value, source.len(), &mut out);
            }
            Decl::TraitImpl(ti) => {
                for method in &ti.methods {
                    collect_method_bindings(method, &mut out);
                }
            }
            // A trait's methods: the parameters of each, and what a
            // default body binds.
            Decl::Trait(t) => {
                for method in &t.methods {
                    collect_method_bindings(method, &mut out);
                }
            }
            _ => {}
        }
    }
    (out.bindings, out.names)
}

/// The parameters of a trait's or an impl's method, and what its body
/// binds.
fn collect_method_bindings(method: &FnDecl, out: &mut Collect) {
    let body_end = method.body.span.end as usize;
    param_bindings(&method.params, None, &method.body, out);
    collect_local_bindings_in_expr(&method.body, body_end, out);
}

/// The names the parameters `params` of a function or closure with the
/// body `body` bind, visible in the body. A parameter's pattern is
/// matched against its type of `types` (a closure's, from the checker's
/// type of it).
fn param_bindings(params: &[Param], types: Option<&[Type]>, body: &Expr, out: &mut Collect) {
    let body_start = body.span.start as usize;
    let body_end = body.span.end as usize;
    let types = types.filter(|types| types.len() == params.len());
    for (i, param) in params.iter().enumerate() {
        let ty = types.map(|types| &types[i]);
        match param.pattern.kind {
            PatternKind::Ident(_) => {
                collect_pattern_bindings(&param.pattern, body_start, ty, body_end, out);
            }
            _ => collect_matched(&param.pattern, body_start, ty, body_end, out),
        }
    }
}

impl Collect<'_> {
    /// The type the check gave the name at `span` that a pattern binds:
    /// none where nothing about it is known (no check, an error).
    fn binder_type(&self, span: Span) -> Option<Type> {
        (self.binders?.get(&span))
            .filter(|ty| !matches!(ty, Type::Error))
            .cloned()
    }
}

/// Collect local bindings inside an expression, given the enclosing scope.
fn collect_local_bindings_in_expr(expr: &Expr, scope_end: usize, out: &mut Collect) {
    match &expr.kind {
        ExprKind::Block(stmts) => {
            // Each `let x = v` in a block is visible from that point to the
            // end of the block: its own closing brace, wherever the
            // block stands.
            let scope_end = scope_end.min(expr.span.end as usize);
            for stmt in stmts.iter() {
                match stmt {
                    Stmt::Let { pattern, value, .. } => {
                        // The names are visible behind the value, not
                        // at the end of its last word: `let x = x + 1`
                        // uses the `x` before it. A closure is its own
                        // name inside it: `let f = { n -> f(n - 1) }`,
                        // also under `as`.
                        let visible = match &pattern.kind {
                            PatternKind::Ident(_) if value.is_closure_literal() => value.span.start,
                            _ => value.span.end + 1,
                        };
                        collect_pattern_bindings(
                            pattern,
                            visible as usize,
                            value.ty.as_ref(),
                            scope_end,
                            out,
                        );
                        collect_local_bindings_in_expr(value, scope_end, out);
                    }
                    Stmt::When {
                        pattern,
                        expr,
                        else_body,
                    } => {
                        // The names are bound in the rest of the block,
                        // behind the `else` body.
                        collect_pattern_bindings(
                            pattern,
                            else_body.span.end as usize,
                            expr.ty.as_ref(),
                            scope_end,
                            out,
                        );
                        collect_local_bindings_in_expr(expr, scope_end, out);
                        collect_local_bindings_in_expr(else_body, scope_end, out);
                    }
                    Stmt::WhenBool {
                        condition,
                        else_body,
                    } => {
                        collect_local_bindings_in_expr(condition, scope_end, out);
                        collect_local_bindings_in_expr(else_body, scope_end, out);
                    }
                    Stmt::Expr(e) => {
                        collect_local_bindings_in_expr(e, scope_end, out);
                    }
                }
            }
        }
        ExprKind::Lambda { params, body, .. } => {
            let body_end = body.span.end as usize;
            let types = match &expr.ty {
                Some(Type::Fun(types, _)) => Some(types.as_slice()),
                _ => None,
            };
            param_bindings(params, types, body, out);
            collect_local_bindings_in_expr(body, body_end, out);
        }
        ExprKind::Match { expr, arms } => {
            if let Some(e) = expr {
                collect_local_bindings_in_expr(e, scope_end, out);
            }
            for arm in arms {
                // An arm's names are visible in its guard and its body.
                let arm_start = match &arm.guard {
                    Some(guard) => guard.span.start as usize,
                    None => arm.body.span.start as usize,
                };
                let arm_end = arm.body.span.end as usize;
                // (The pattern of a condition's arm, in a match without
                // a scrutinee, is a placeholder `_` the parser puts over
                // the condition: it names nothing, and hover on a name
                // in the condition is the name's.)
                if expr.is_some() || arm.guard.is_none() {
                    collect_pattern_bindings(
                        &arm.pattern,
                        arm_start,
                        expr.as_ref().and_then(|e| e.ty.as_ref()),
                        arm_end,
                        out,
                    );
                }
                if let Some(ref g) = arm.guard {
                    collect_local_bindings_in_expr(g, arm_end, out);
                }
                collect_local_bindings_in_expr(&arm.body, arm_end, out);
            }
        }
        _ => {
            expr.for_each_child(|child| {
                collect_local_bindings_in_expr(child, scope_end, out);
            });
        }
    }
}

/// Collect what the pattern `p` binds, matched against a value of type
/// `ty`, as [`collect_pattern_bindings`] does. A type the checker left a
/// variable is no type to show: the names `p` binds then show none (not
/// the type of the expression around them).
fn collect_matched(
    p: &Pattern,
    visible_from: usize,
    ty: Option<&Type>,
    scope_end: usize,
    out: &mut Collect,
) {
    let Some(Type::Var(_)) = ty else {
        return collect_pattern_bindings(p, visible_from, ty, scope_end, out);
    };
    let was = std::mem::replace(&mut out.untyped, true);
    collect_pattern_bindings(p, visible_from, None, scope_end, out);
    out.untyped = was;
}

/// Collect the identifiers introduced by a (let/match/when) pattern, each
/// at its own span, visible from `visible_from` to `scope_end`.
fn collect_pattern_bindings(
    pattern: &Pattern,
    visible_from: usize,
    expr_ty: Option<&Type>,
    scope_end: usize,
    out: &mut Collect,
) {
    match &pattern.kind {
        // `_` has the type of what it matches.
        PatternKind::Wildcard => out.names.push(PatternName {
            span: pattern.span,
            ty: expr_ty.and_then(known),
            matched: expr_ty.and_then(known),
        }),
        PatternKind::Ident(name) if resolve(*name) != "_" => {
            out.bindings.push(LocalBinding {
                name: *name,
                binding_offset: pattern.span.start as usize,
                binding_len: resolve(*name).len(),
                scope_start: visible_from,
                scope_end,
                ty: out.binder_type(pattern.span),
                same_as: None,
            });
            if out.untyped {
                out.names.push(PatternName {
                    span: pattern.span,
                    ty: None,
                    matched: None,
                });
            }
        }
        PatternKind::Tuple(pats) => {
            // Propagate element types when the value's type is a tuple of
            // the same arity, so `let (a, b) = (1, 2)` gives `a: Int, b: Int`.
            let elem_tys: Option<Vec<Type>> = match expr_ty {
                Some(Type::Container(Container::Tuple(tys))) if tys.len() == pats.len() => {
                    Some(tys.clone())
                }
                _ => None,
            };
            for (i, p) in pats.iter().enumerate() {
                let inner = elem_tys.as_ref().and_then(|tys| tys.get(i));
                collect_pattern_bindings(p, visible_from, inner, scope_end, out);
            }
        }
        // The alternatives bind the same names: the binders of the first
        // are the bindings, those of the others are further sites of them.
        PatternKind::Or(pats) => {
            let before = out.bindings.len();
            for (i, p) in pats.iter().enumerate() {
                let first_of_this = out.bindings.len();
                collect_pattern_bindings(p, visible_from, expr_ty, scope_end, out);
                if i == 0 {
                    continue;
                }
                for k in first_of_this..out.bindings.len() {
                    let canonical = out.bindings[before..first_of_this]
                        .iter()
                        .find(|b| b.name == out.bindings[k].name)
                        .map(LocalBinding::id);
                    if out.bindings[k].same_as.is_none() {
                        out.bindings[k].same_as = canonical;
                    }
                }
            }
        }
        PatternKind::Constructor {
            name,
            name_span,
            args,
            ..
        } => {
            // The types of the variant's fields, at the type of the
            // value it matches (`Circle` of `Shape`: `[Float]`, `Some`
            // of `Option(Int)`: `[Int]`).
            let fields = match (expr_ty, out.tables) {
                (Some(Type::Generic(ty, ty_args)), Some(tables)) => {
                    tables.variant_fields_at(*ty, ty_args, *name)
                }
                _ => None,
            };
            // Without the type it matches, the variant's own, general.
            let ty = match (&fields, expr_ty) {
                (Some(fields), Some(ty)) if fields.is_empty() => Some(ty.clone()),
                (Some(fields), Some(ty)) => Some(Type::Fun(fields.clone(), Box::new(ty.clone()))),
                _ => match (pattern.res, out.tables) {
                    (Some(Res::Def(id)), Some(tables)) => {
                        tables.scheme_of(id).map(|scheme| scheme.lettered())
                    }
                    _ => None,
                },
            };
            out.names.push(PatternName {
                span: *name_span,
                matched: match (expr_ty, &ty) {
                    (Some(matched), _) => Some(matched.clone()),
                    (None, Some(Type::Fun(_, matched))) => Some((**matched).clone()),
                    (None, general) => general.clone(),
                },
                ty,
            });
            // (The fields of `Ok`, `Err` and `Some` have always been
            // given as they are, a variable too.)
            let prelude = matches!(resolve(*name).as_str(), "Ok" | "Err" | "Some");
            for (i, p) in args.iter().enumerate() {
                let field = fields.as_ref().and_then(|fields| fields.get(i));
                match prelude {
                    true => collect_pattern_bindings(p, visible_from, field, scope_end, out),
                    false => collect_matched(p, visible_from, field, scope_end, out),
                }
            }
        }
        PatternKind::Record {
            name_span, fields, ..
        } => {
            // The record's name has the type of the value it matches,
            // when it is known (hover shows the record's declaration: a
            // type's name is looked up first).
            if let Some(ty) = expr_ty {
                out.names.push(PatternName {
                    span: *name_span,
                    ty: Some(ty.clone()),
                    matched: Some(ty.clone()),
                });
            }
            // Each field's type at the type of the value it matches
            // (`item` of `Box(Int)`: `Int`), when that is a record the
            // module sees.
            let field_tys = match (expr_ty, out.tables) {
                (Some(Type::Generic(ty, args)), Some(tables)) if out.records.contains_key(ty) => {
                    tables.record_fields_at(*ty, args)
                }
                _ => None,
            };
            let lookup_field_ty = |fname: Symbol| -> Option<Type> {
                field_tys
                    .as_ref()
                    .and_then(|fs| fs.iter().find(|(n, _)| *n == fname).map(|(_, t)| t.clone()))
            };
            for (name, name_span, sub) in fields {
                if let Some(p) = sub {
                    // The field's name (`x` in `P { x: a }`) has its type.
                    let ty = lookup_field_ty(*name);
                    out.names.push(PatternName {
                        span: *name_span,
                        ty: ty.as_ref().and_then(known),
                        matched: ty.as_ref().and_then(known),
                    });
                    collect_pattern_bindings(p, visible_from, ty.as_ref(), scope_end, out);
                } else {
                    out.bindings.push(LocalBinding {
                        name: *name,
                        binding_offset: name_span.start as usize,
                        binding_len: resolve(*name).len(),
                        scope_start: visible_from,
                        scope_end,
                        ty: out.binder_type(*name_span),
                        same_as: None,
                    });
                }
            }
        }
        PatternKind::Map(entries) => {
            // Map-pattern values bind (`#{ "k": v }` binds
            // `v`); keys are string literals, never binders. A value
            // has the map's value type.
            let value_ty = match expr_ty {
                Some(Type::Container(Container::Map(_, value))) => Some(&**value),
                _ => None,
            };
            for (_, _, p) in entries {
                collect_matched(p, visible_from, value_ty, scope_end, out);
            }
        }
        PatternKind::List(pats, rest) => {
            // A list destructure binds each head element to the list's
            // element type and the tail to the full list type.
            let (elem_ty, list_ty): (Option<Type>, Option<Type>) = match expr_ty {
                Some(t @ Type::Container(Container::List(inner))) => {
                    (Some((**inner).clone()), Some(t.clone()))
                }
                _ => (None, None),
            };
            for p in pats {
                collect_pattern_bindings(p, visible_from, elem_ty.as_ref(), scope_end, out);
            }
            if let Some(r) = rest {
                collect_pattern_bindings(r, visible_from, list_ty.as_ref(), scope_end, out);
            }
        }
        // `p as name`: the name is the whole value, of the type `p`
        // matches.
        PatternKind::As {
            pattern,
            name,
            name_span,
        } => {
            collect_pattern_bindings(pattern, visible_from, expr_ty, scope_end, out);
            out.bindings.push(LocalBinding {
                name: *name,
                binding_offset: name_span.start as usize,
                binding_len: resolve(*name).len(),
                scope_start: visible_from,
                scope_end,
                ty: out.binder_type(*name_span),
                same_as: None,
            });
            if out.untyped {
                out.names.push(PatternName {
                    span: *name_span,
                    ty: None,
                    matched: None,
                });
            }
        }
        _ => {}
    }
}

/// Find the binding whose identifier span contains the given cursor offset.
pub(super) fn find_local_binding_at_offset(
    locals: &[LocalBinding],
    cursor: usize,
) -> Option<&LocalBinding> {
    locals
        .iter()
        .find(|b| cursor >= b.binding_offset && cursor < b.binding_offset + b.binding_len)
}

/// The local bindings visible at byte `cursor`: of each name bound
/// there, the binding a use of it at `cursor` means (the one
/// [`nearest_local_binding_for`] picks), in the order they are bound.
/// One pass over `locals`.
pub(super) fn visible_at(locals: &[LocalBinding], cursor: usize) -> Vec<&LocalBinding> {
    let mut nearest: HashMap<Symbol, &LocalBinding> = HashMap::new();
    for b in locals.iter().filter(|b| holds(b, cursor)) {
        let entry = nearest.entry(b.name).or_insert(b);
        if nearer(b, entry).is_lt() {
            *entry = b;
        }
    }
    let mut visible: Vec<&LocalBinding> = nearest.into_values().collect();
    visible.sort_by_key(|b| b.binding_offset);
    visible
}

/// Whether the scope of `b` holds byte `cursor` (its end included).
fn holds(b: &LocalBinding, cursor: usize) -> bool {
    cursor >= b.scope_start && cursor <= b.scope_end
}

/// Which of two bindings of a name a use in both their scopes means
/// first: the one of the innermost scope (the smallest), of two such
/// the later one, so a shadowed binding gives way to the most recent.
fn nearer(a: &LocalBinding, b: &LocalBinding) -> std::cmp::Ordering {
    let width = |b: &LocalBinding| b.scope_end.saturating_sub(b.scope_start);
    (width(a).cmp(&width(b))).then_with(|| b.binding_offset.cmp(&a.binding_offset))
}

/// Find the nearest (by scope) local binding with the given name visible at the cursor.
pub(super) fn nearest_local_binding_for(
    locals: &[LocalBinding],
    name: Symbol,
    cursor: usize,
) -> Option<&LocalBinding> {
    (locals.iter())
        .filter(|b| b.name == name && holds(b, cursor))
        .min_by(|a, b| nearer(a, b))
}

// ── Tests ─────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::testing::checked_program;

    /// The names visible at byte `cursor` of `source`.
    fn visible_names(source: &str, cursor: usize) -> Vec<String> {
        let program = checked_program(source);
        let (locals, _) =
            collect_local_bindings(&program, source, None, None, &RecordFields::new(), None);
        (visible_at(&locals, cursor).iter())
            .map(|b| resolve(b.name))
            .collect()
    }

    #[test]
    fn a_function_sees_its_own_parameters_and_lets_and_no_other_functions() {
        let source = "fn first(alpha) { alpha }\nfn second(beta) {\n  let x = 10\n  x + beta\n}";
        let names = visible_names(source, source.len() - 4);
        assert_eq!(names, ["beta", "x"]);
        assert!(
            visible_names(source, 0).is_empty(),
            "nothing outside a body"
        );
    }

    #[test]
    fn match_map_and_or_binders_are_visible_in_their_arms() {
        let source = "type T { A(Int), B(Int) }\nfn g(m, x) {\n  let a = match m {\n    #{\"k\": v} -> v\n    _ -> 0\n  }\n  let b = match x { A(v2) | B(v2) -> v2 }\n  a + b\n}";
        let at = |text: &str| source.rfind(text).unwrap();
        assert!(visible_names(source, at("-> v\n") + 3).contains(&"v".to_string()));
        assert!(visible_names(source, at("-> v2") + 3).contains(&"v2".to_string()));
        assert_eq!(
            visible_names(source, source.len() - 2),
            ["m", "x", "a", "b"]
        );
    }

    /// A binding of the name `name` at byte `at`, visible in `scope`.
    fn binding(name: &str, at: usize, scope: std::ops::Range<usize>) -> LocalBinding {
        LocalBinding {
            name: crate::intern::intern(name),
            binding_offset: at,
            binding_len: name.len(),
            scope_start: scope.start,
            scope_end: scope.end,
            ty: None,
            same_as: None,
        }
    }

    #[test]
    fn visible_at_takes_one_pass_over_many_bindings() {
        // 50,000 bindings in scope: one pass answers in milliseconds, a
        // pass for each binding (as a lookup of each name would be)
        // takes minutes.
        let mut locals: Vec<LocalBinding> = (0..50_000)
            .map(|i| binding(&format!("v{i}"), i, i..100_000))
            .collect();
        // `v7` again, in an inner scope: the inner one is meant.
        locals.push(binding("v7", 60_000, 60_000..70_000));
        let started = std::time::Instant::now();
        let visible = visible_at(&locals, 65_000);
        let took = started.elapsed();
        assert_eq!(visible.len(), 50_000);
        let v7 = visible.iter().find(|b| resolve(b.name) == "v7").unwrap();
        assert_eq!(v7.binding_offset, 60_000);
        assert!(took < std::time::Duration::from_secs(2), "took {took:?}");
    }
}
