//! Which of the checks that earlier REPL cells left waiting for a type
//! still matter: those of code that can still run.
//!
//! A cell may leave a check to the cell that decides the type
//! (`Waiting`). It holds for as long as the code it is in can run, and
//! the source cannot tell that: a function that was defined again may be
//! in a task or a channel still, or gone. So the values and tasks are
//! asked (`crate::vm::held`, `Tables::held`), and what they hold, with
//! the names the session has and the impls, which are never replaced, is
//! where the walk over what refers to what begins.

use std::collections::{HashMap, HashSet};

use super::tables::{CellDecl, Tables};
use super::{Wanted, builtin_scheme, order};
use crate::ast::{Decl, Expr, ExprKind, Program};
use crate::defs::{DefId, DefKind, DefTable, ModuleId, Res};
use crate::intern::{Symbol, resolve};
use crate::source::{FileId, Span};

/// The functions, `let`s, impls and traits of the cell `program`, each
/// with what it defines and what its code refers to.
pub(super) fn cell_decls(defs: &DefTable, module: ModuleId, program: &Program) -> Vec<CellDecl> {
    let mut decls = Vec::new();
    for decl in &program.decls {
        let (span, bodies): (Span, Vec<&Expr>) = match decl {
            Decl::Fn(f) => (f.span, vec![&f.body]),
            Decl::Let { span, value, .. } => (*span, vec![value]),
            Decl::TraitImpl(ti) => (ti.span, ti.methods.iter().map(|m| &m.body).collect()),
            Decl::Trait(t) => (t.span, t.methods.iter().map(|m| &m.body).collect()),
            _ => continue,
        };
        let names: Vec<Symbol> = match decl {
            Decl::Fn(_) | Decl::Let { .. } => (crate::parser::top_level_binders(decl).into_iter())
                .map(|(name, _, _)| name)
                .collect(),
            _ => Vec::new(),
        };
        let own = (defs.of_module(module).iter().copied())
            .filter(|id| names.contains(&defs.get(*id).name))
            .collect();
        let mut decl = CellDecl {
            span,
            // (The function that holds a cell's statements has a name no
            // code can write.)
            name: (names.first().copied())
                .filter(|name| !crate::program::is_cell_name(&resolve(*name))),
            stays: !matches!(decl, Decl::Fn(_) | Decl::Let { .. }),
            defs: own,
            refers: Vec::new(),
            hands_on: false,
        };
        for body in bodies {
            decl.span.start = decl.span.start.min(body.span.start);
            decl.span.end = decl.span.end.max(body.span.end);
            decl.refer(defs, body);
        }
        decls.push(decl);
    }
    decls
}

impl CellDecl {
    /// Add what `body` refers to.
    fn refer(&mut self, defs: &DefTable, body: &Expr) {
        let mut called = HashSet::new();
        order::references_in_expr(body, &mut |mention| {
            if let Some(ExprKind::Call(callee, _) | ExprKind::Pipe(_, callee)) =
                mention.expr.map(|e| &e.kind)
            {
                called.insert(callee.span);
            }
            if let Some(e) = mention.expr
                && !called.contains(&e.span)
                && let ExprKind::FieldAccess(of, ..) = &e.kind
                && let Some(Res::Def(id)) = of.res
                && matches!(defs.get(id).kind, DefKind::Trait(_))
            {
                self.hands_on = true;
            }
            let Some(Res::Def(id)) = mention.res else {
                return;
            };
            let def = defs.get(id);
            if matches!(def.kind, DefKind::Fn | DefKind::Host)
                && let Some(module) = def.module.builtin_name()
            {
                let named = mention.expr.is_none_or(|e| !called.contains(&e.span));
                // (One without a bound asks nothing of a type.)
                let asks = builtin_scheme(def).is_none_or(|s| !s.preds.is_empty());
                self.hands_on |= asks && (named || module == "stream");
            } else if !self.refers.contains(&id) {
                self.refers.push(id);
            }
        });
    }
}

/// The code of a session's cells that can still run.
pub(super) struct StillRuns<'a> {
    decls: Vec<&'a CellDecl>,
    /// The declarations by their files, and by what they define.
    of_file: HashMap<FileId, Vec<usize>>,
    of_def: HashMap<DefId, Vec<usize>>,
    replaced: &'a HashMap<DefId, DefId>,
    held: &'a [Span],
    /// The declarations that have held code, and whether code outside
    /// the functions and `let`s of the cells is held: an impl's, a
    /// module's.
    held_decls: HashSet<usize>,
    held_elsewhere: bool,
    /// What names and impls lead to, and what held code does.
    named: HashSet<DefId>,
    reached: HashSet<DefId>,
}

/// Why a check still matters.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Because {
    /// A name or an impl leads to the code it is in.
    Named,
    /// The code it is in, or a function that code used, is held by a
    /// value or a task.
    Held,
}

impl<'a> StillRuns<'a> {
    /// Of the cells of `tables`, with `own`, those of the cell being
    /// checked. The names lead to `named`; `taken` has the functions
    /// that cell defines again, which only code that runs already may
    /// still call, until the cell runs.
    pub(super) fn new(
        tables: &'a Tables,
        own: &'a [CellDecl],
        named: impl Iterator<Item = DefId>,
        taken: &HashMap<DefId, DefId>,
    ) -> Self {
        let cells = tables.waiting.values().flat_map(|cell| &cell.decls);
        let decls: Vec<&CellDecl> = cells.chain(&tables.failed).chain(own).collect();
        let (mut of_file, mut of_def) = (HashMap::<_, Vec<_>>::new(), HashMap::<_, Vec<_>>::new());
        for (i, decl) in decls.iter().enumerate() {
            of_file.entry(decl.span.file).or_default().push(i);
            for id in &decl.defs {
                of_def.entry(*id).or_default().push(i);
            }
        }
        let mut runs = StillRuns {
            decls,
            of_file,
            of_def,
            replaced: &tables.replaced,
            held: &tables.held,
            held_decls: HashSet::new(),
            held_elsewhere: false,
            named: HashSet::new(),
            reached: HashSet::new(),
        };
        for at in runs.held {
            match runs.decl_at(at) {
                Some(i) if !runs.decls[i].stays => {
                    runs.held_decls.insert(i);
                }
                _ => runs.held_elsewhere = true,
            }
        }
        let stays = (runs.decls.iter())
            .filter(|decl| decl.stays)
            .flat_map(|decl| decl.refers.iter().copied());
        runs.named = runs.walk(named.chain(stays), taken, false);
        let running = runs
            .held_decls
            .iter()
            .flat_map(|&i| runs.decls[i].refers.iter().copied());
        runs.reached = runs.walk(running, &HashMap::new(), false);
        runs
    }

    /// The innermost declaration `at` is in.
    fn decl_at(&self, at: &Span) -> Option<usize> {
        let mut decls = self.of_file.get(&at.file)?.iter().copied();
        decls.find(|&i| self.decls[i].span.contains(at))
    }

    /// The definitions that `from` leads to through the declarations of
    /// each. A function that was defined again (or is, `taken`) leads to
    /// its newest definition, which is what a call by its name runs now;
    /// with `every` also to itself and each one between, which such a
    /// call may have run. Each is followed once, however many lead to it.
    pub(super) fn walk(
        &self,
        from: impl Iterator<Item = DefId>,
        taken: &HashMap<DefId, DefId>,
        every: bool,
    ) -> HashSet<DefId> {
        let mut seen = HashSet::new();
        let mut next: Vec<DefId> = from.collect();
        while let Some(id) = next.pop() {
            let later = self.replaced.get(&id).or_else(|| taken.get(&id));
            if later.is_none() || every {
                if !seen.insert(id) {
                    continue;
                }
                for &i in self.of_def.get(&id).into_iter().flatten() {
                    next.extend(self.decls[i].refers.iter().filter(|id| !seen.contains(id)));
                }
            }
            next.extend(later);
        }
        seen
    }

    /// Whether the check `w` of an earlier cell still matters, and why.
    pub(super) fn because(&self, w: &Wanted) -> Option<Because> {
        let at = &w.origin.span;
        if self.held.iter().any(|site| site.contains(at)) {
            return Some(Because::Held);
        }
        let Some(i) = self.decl_at(at) else {
            return Some(Because::Named);
        };
        let decl = self.decls[i];
        let leads = |to: &HashSet<DefId>| decl.defs.iter().any(|id| to.contains(id));
        if decl.stays || leads(&self.named) {
            return Some(Because::Named);
        }
        // An operator's check is of its own code. Any other may be what
        // a function the code used asks of the type (`send(keep, show)`,
        // `start(ch)`), and that one, or a closure it made, may be held
        // though the code that used it is gone; or be a builtin's, which
        // is not counted.
        let handed_on = || {
            decl.hands_on || self.held_elsewhere || {
                let used = self.walk(decl.refers.iter().copied(), &HashMap::new(), true);
                let mut used = used.iter().filter_map(|id| self.of_def.get(id)).flatten();
                used.any(|i| self.held_decls.contains(i) || self.decls[*i].hands_on)
            }
        };
        let held = leads(&self.reached) || (w.origin.op.is_none() && handed_on());
        held.then_some(Because::Held)
    }

    /// The name of the function or `let` that `at` is in, and what the
    /// declaration defines.
    pub(super) fn name_at(&self, at: &Span) -> Option<(Symbol, &'a [DefId])> {
        let decl = self.decls[self.decl_at(at)?];
        Some((decl.name?, &decl.defs))
    }
}
