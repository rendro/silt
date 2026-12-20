//! The order a module's top-level definitions are checked in.
//!
//! A function or a `let` whose declaration does not give its whole type
//! gets it from its body, so the definitions it refers to are checked
//! first. The functions and `let`s of a module form a graph (an edge for
//! each reference, by the resolver's `Res::Def`); its strongly connected
//! components, callees first, are the groups that are inferred together.

use super::*;

/// A group of top-level definitions inferred together, as indices into
/// the module's declarations, in source order.
pub(super) struct Component {
    pub(super) members: Vec<usize>,
    /// Whether a member refers to a member: itself, or through the
    /// others.
    pub(super) cyclic: bool,
}

impl TypeChecker {
    /// The module's functions and top-level `let`s, grouped and ordered:
    /// each group comes after every group it refers to. A function with
    /// a complete signature (`sigs`) has its scheme before any body is
    /// checked, so a reference to it orders nothing; that keeps annotated
    /// polymorphic recursion, and annotated functions that call each
    /// other, out of each other's groups.
    pub(super) fn definition_order(
        &self,
        decls: &[Decl],
        sigs: &[Option<FnSig>],
    ) -> Vec<Component> {
        // The declaration of each definition the module's names resolve
        // to.
        let mut by_name: HashMap<Symbol, usize> = HashMap::new();
        let mut nodes: Vec<usize> = Vec::new();
        for (i, decl) in decls.iter().enumerate() {
            match decl {
                Decl::Fn(f) => {
                    by_name.insert(f.name, i);
                    nodes.push(i);
                }
                Decl::Let { pattern, .. } => {
                    for name in pattern.binder_names() {
                        by_name.insert(name, i);
                    }
                    nodes.push(i);
                }
                _ => {}
            }
        }
        let mut by_def: HashMap<crate::defs::DefId, usize> = HashMap::new();
        if let Some(defs) = &self.defs {
            for id in defs.of_module(self.module) {
                let def = defs.get(*id);
                if matches!(
                    def.kind,
                    crate::defs::DefKind::Fn | crate::defs::DefKind::Let
                ) && let Some(&i) = by_name.get(&def.name)
                {
                    by_def.insert(*id, i);
                }
            }
        }
        let has_scheme = |i: usize| sigs[i].as_ref().is_some_and(|sig| sig.complete);

        // The definitions each one refers to, in the order it does.
        let mut edges: Vec<Vec<usize>> = vec![Vec::new(); decls.len()];
        for &i in &nodes {
            let mut targets: Vec<usize> = Vec::new();
            let mut note = |mention: Mention| {
                if let Some(crate::defs::Res::Def(id)) = mention.res
                    && let Some(&j) = by_def.get(&id)
                    && !has_scheme(j)
                    && !targets.contains(&j)
                {
                    targets.push(j);
                }
            };
            match &decls[i] {
                Decl::Fn(f) => {
                    for param in &f.params {
                        references_in_pattern(&param.pattern, &mut note);
                    }
                    references_in_expr(&f.body, &mut note);
                }
                Decl::Let { value, .. } => references_in_expr(value, &mut note),
                _ => {}
            }
            edges[i] = targets;
        }
        (strong_parts(&nodes, &edges).into_iter())
            .map(|mut members| {
                let cyclic = is_ring(&members, &edges);
                members.sort_unstable();
                Component { members, cyclic }
            })
            .collect()
    }
}

/// The strongly connected parts of the graph `next` (each node's
/// successors, by node) that the nodes `nodes` reach, each part after the
/// parts it reaches. Tarjan's search, without recursion: a module may be
/// one long chain of calls.
pub(super) fn strong_parts(nodes: &[usize], next: &[Vec<usize>]) -> Vec<Vec<usize>> {
    const UNSEEN: usize = usize::MAX;
    let mut index: Vec<usize> = vec![UNSEEN; next.len()];
    let mut low: Vec<usize> = vec![0; next.len()];
    let mut on_stack: Vec<bool> = vec![false; next.len()];
    let mut stack: Vec<usize> = Vec::new();
    let mut seen = 0;
    let mut parts = Vec::new();
    for &root in nodes {
        if index[root] != UNSEEN {
            continue;
        }
        // (The node, and how many of its successors are looked at.)
        let mut work: Vec<(usize, usize)> = vec![(root, 0)];
        while let Some(&mut (node, ref mut at)) = work.last_mut() {
            if *at == 0 && index[node] == UNSEEN {
                index[node] = seen;
                low[node] = seen;
                seen += 1;
                stack.push(node);
                on_stack[node] = true;
            }
            if let Some(&succ) = next[node].get(*at) {
                *at += 1;
                if index[succ] == UNSEEN {
                    work.push((succ, 0));
                } else if on_stack[succ] {
                    low[node] = low[node].min(index[succ]);
                }
                continue;
            }
            work.pop();
            if let Some(&(parent, _)) = work.last() {
                low[parent] = low[parent].min(low[node]);
            }
            if low[node] == index[node] {
                let mut part = Vec::new();
                while let Some(member) = stack.pop() {
                    on_stack[member] = false;
                    part.push(member);
                    if member == node {
                        break;
                    }
                }
                parts.push(part);
            }
        }
    }
    parts
}

/// Whether the strongly connected part `part` of `next` is a ring: more
/// than one node, or one that is its own successor.
pub(super) fn is_ring(part: &[usize], next: &[Vec<usize>]) -> bool {
    part.len() > 1 || next[part[0]].contains(&part[0])
}

/// The shortest way from the node `start` to the node `goal` (breadth
/// first over `next`, each node's successors in its order, the first way
/// found kept): each node after `start`, with what `next` gives with the
/// step to it, `goal` last. Empty where `goal` is not reached. A ring is
/// the way from a node to itself.
pub(super) fn way_to<E: Copy, I: IntoIterator<Item = (usize, E)>>(
    mut next: impl FnMut(usize) -> I,
    start: usize,
    goal: usize,
) -> Vec<(usize, E)> {
    let mut from: HashMap<usize, (usize, E)> = HashMap::new();
    let mut queue = std::collections::VecDeque::from([start]);
    while let Some(node) = queue.pop_front() {
        for (to, step) in next(node) {
            let std::collections::hash_map::Entry::Vacant(unseen) = from.entry(to) else {
                continue;
            };
            unseen.insert((node, step));
            if to == goal {
                let mut way = vec![(to, step)];
                let mut at = node;
                while at != start {
                    let (before, step) = from[&at];
                    way.push((at, step));
                    at = before;
                }
                way.reverse();
                return way;
            }
            queue.push_back(to);
        }
    }
    Vec::new()
}

/// What a definition's body mentions: what a name resolves to, and,
/// for an expression, the expression (a field access says what method
/// it calls).
pub(super) struct Mention<'a> {
    pub(super) res: Option<crate::defs::Res>,
    pub(super) expr: Option<&'a Expr>,
}

/// Call `note` with each expression in `expr` and what each name written
/// in it resolves to.
pub(super) fn references_in_expr<'a>(expr: &'a Expr, note: &mut impl FnMut(Mention<'a>)) {
    note(Mention {
        res: expr.res,
        expr: Some(expr),
    });
    let _ = expr.try_for_each_node(&mut |child| {
        match child {
            Child::Expr(e) => references_in_expr(e, note),
            Child::Pattern(p) => references_in_pattern(p, note),
        }
        std::ops::ControlFlow::<()>::Continue(())
    });
}

/// Call `note` with what each name written in `pattern` resolves to: a
/// pinned name (`^limit`) may be a top-level `let`.
pub(super) fn references_in_pattern<'a>(pattern: &'a Pattern, note: &mut impl FnMut(Mention<'a>)) {
    note(Mention {
        res: pattern.res,
        expr: None,
    });
    pattern.for_each_child(|p| references_in_pattern(p, note));
}
