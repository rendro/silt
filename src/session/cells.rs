//! The entries of a REPL session ("cells"). Each is a module of its own,
//! `<repl:n>`, checked and compiled like any module, that sees what the
//! earlier cells that ran bind: the session imports into it the last
//! committed cell (`import <repl:k>.{ ... }`, a name no program can
//! write), which offers all it saw as well as all it declared (a REPL
//! cell is resolved as `names::ModuleKind::Cell`), and carries the
//! earlier cells' own imports over. A cell therefore imports one cell however long the session is.
//! A trait has one impl for a type in a session as in a file: a second
//! one is an error of the cell that writes it. (A written `Display`
//! impl of a later cell is used from then on where the value was shown
//! by its structure before.)
//!
//! A cell that is not committed (it had an error, or failed when it ran)
//! is never imported, so it leaves the session as it was. What a cell
//! that failed when it ran had installed in the VM (its own impls, the
//! modules it imported) is installed anew, in global slots of its own,
//! when a later cell declares or imports it again: the session takes
//! the failed cell's definitions out of its globals (`Cells::compiled`).
//!
//! A cell's definitions are new ones, with one exception. A name a later
//! cell binds again shadows the earlier binding for the cells after it,
//! while the code of the cells before keeps the definition it was checked
//! against: a type, a trait, a `let` (one that binds a name again reads
//! the old value in its initializer, `let x = x + 1`, but in the closure
//! it binds the name is that closure). In the VM each
//! definition has a global slot of its own, which the session keeps for
//! every cell (see `EarlierCells::globals`).
//!
//! The exception is a function a cell defines again (owner, 2026-11-26,
//! REPL-REDEF): it replaces the old one for every caller, the code of
//! the cells before, their closures and their tasks. With the old one's
//! type it takes the old one's global slot (`EarlierCells::redefined`),
//! and the VM puts it there before the cell runs (`Vm::run_cell`); a
//! call reads the slot as before, so it costs what it did. With another
//! type it is refused while code that the session binds now names the
//! old one (`Cells::users_of`), and is a new function in a slot of its
//! own when nothing does. A function value taken before (`let f = h`)
//! is the function it was then.

// The bookkeeping of the REPL's entries: a build without the REPL keeps
// it in the session but never adds an entry.
#![cfg_attr(not(feature = "repl"), allow(dead_code))]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::ast::{self, Decl, ImportTarget};
use crate::bytecode::Globals;
use crate::compiler::EarlierCells;
use crate::intern::{Symbol, intern, resolve};
use crate::source::{FileId, Span};
#[cfg(feature = "repl")]
use crate::types::{Pred, Scheme, TyVar, Type, free_vars_in, substitute_vars};

use crate::defs::{DefId, DefKind, DefTable, ModuleId, Res, TraitId, TypeId};
use crate::program::cell_name;

/// What a top-level name of a cell is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Fn,
    Let,
    /// A type or a trait.
    Type,
    /// A module, by `import m` or `import m as name`.
    Module,
    /// An item of `import m.{ name }`.
    Item,
}

/// What binds a top-level name of the session now.
#[derive(Clone)]
struct Binder {
    kind: Kind,
    /// For a function, its definition.
    def: Option<DefId>,
    /// Where it is bound: the name in the declaration.
    span: Span,
    /// For an import, the declaration as written and its span.
    import: Option<(ImportTarget, Span)>,
    /// For a `let`: the module that an earlier cell imported by the
    /// name, which the `let` hides.
    hides: Option<Symbol>,
}

/// One cell added to the session.
pub(super) struct CellInfo {
    /// Its number: it is `<repl:n>`.
    pub n: usize,
    pub file: FileId,
    /// How many declarations the session put before the cell's own: the
    /// imports of the earlier cells, then the earlier cells' imports.
    synthesized: usize,
    /// How many of those are imports of an earlier cell (none or one):
    /// the compiler does not see them.
    cell_imports: usize,
    /// The names the cell binds, with what they are.
    own: Vec<(Symbol, Span, Kind, Option<(ImportTarget, Span)>)>,
}

impl CellInfo {
    /// The name of the function that holds the cell's statements, when
    /// it is statements.
    pub(super) fn wrapper(&self) -> String {
        cell_name(self.n)
    }

    /// The names the cell binds.
    pub(super) fn names(&self) -> HashSet<Symbol> {
        self.own.iter().map(|(name, ..)| *name).collect()
    }

    /// The functions the cell declares, each with its name's place.
    pub(super) fn functions(&self) -> impl Iterator<Item = (Symbol, Span)> + '_ {
        (self.own.iter())
            .filter(|(_, _, kind, _)| *kind == Kind::Fn)
            .map(|(name, span, ..)| (*name, *span))
    }

    /// The cell's declarations as the compiler sees them: without the
    /// imports of the earlier cells, whose code is installed already.
    pub(super) fn compiled(&self, checked: &ast::Program) -> ast::Program {
        ast::Program {
            decls: checked.decls[self.cell_imports..].to_vec(),
            unknown: Vec::new(),
            refused_impls: Vec::new(),
            statements: Default::default(),
            late_evidence: checked.late_evidence.clone(),
            dict_owners: checked.dict_owners.clone(),
            pattern_lets: checked.pattern_lets.clone(),
            held_types: checked.held_types.clone(),
            run_refusals: Vec::new(),
        }
    }
}

/// The cells of a session.
#[derive(Default)]
pub(super) struct Cells {
    /// The number of cells added.
    pub count: usize,
    pub info: HashMap<ModuleId, CellInfo>,
    /// The cells added, `info`'s keys: what a cell's check is told
    /// the session's cells are.
    ids: Arc<HashSet<ModuleId>>,
    /// The last committed cell.
    last: Option<ModuleId>,
    /// The cells added since that were not committed, and whose
    /// declarations the session has not forgotten yet.
    dropped: Vec<ModuleId>,
    /// What binds each top-level name the committed cells bind.
    scope: HashMap<Symbol, Binder>,
    /// The modules (not cells) whose code the committed cells installed.
    installed: HashSet<ModuleId>,
    /// The global slots of the cells that ran to their end, and the
    /// slots that cells that failed when they ran took: a slot is never
    /// given to another definition.
    pub globals: Globals,
    /// The globals the cell compiled last was compiled into, until it
    /// is committed: they are the session's then. If it is not (it
    /// failed when it ran), its definitions are taken back.
    compiled: Option<Globals>,
    /// The global slots of the definitions that the code of each
    /// top-level function and `let` the session binds now names, by its
    /// name: what a function's body names, what the closures of a
    /// `let`'s initializer name (the rest of it ran once). See
    /// [`Cells::users_of`].
    uses: HashMap<Symbol, HashSet<u16>>,
    /// The same of each method of an impl and default method of a trait
    /// of the committed cells, by its name (`Int.n`, `N.n`).
    method_uses: Vec<(String, HashSet<u16>)>,
    /// What a call of a global slot of the committed cells runs, by
    /// the slot, as its cell's check left it: the recursion check of a
    /// later cell reads it (`Cells::earlier_nodes`). Each top-level
    /// function of the committed cells (one defined again with its type
    /// takes the old one's slot), and each top-level `let` of a
    /// closure or of a name of one (`let h = f`, the function `f` was
    /// then), or of a value with a closure in it. A `let` that binds a
    /// name again has a slot of its own, so the old closure stays: the
    /// code of the cells before still calls it. A `let` of a name
    /// (`let h = g`) is what it names: its slot holds that node, one
    /// node for both slots, as in a file an alias is what it names.
    nodes: HashMap<u16, Arc<EarlierNode>>,
    /// The methods of the impls and the default methods of the traits of
    /// the committed cells, by the trait and the method's name, each
    /// with the type of its impl (none for a default method): a node of
    /// no slot each (`Int.mk`, `Mk.mk`). A value's initialiser that
    /// calls one through its trait ran its body (`note_let_node`), as
    /// a file's initialisation order follows impls.
    methods: HashMap<(TraitId, Symbol), Vec<(Option<TypeId>, Arc<EarlierNode>)>>,
}

/// A function or closure of a committed cell that a call of its global
/// slot runs.
#[derive(Clone)]
pub(super) struct EarlierNode {
    /// The number of the cell that binds it.
    pub(crate) n: usize,
    /// The name it is bound to and where.
    pub(crate) name: Symbol,
    pub(crate) span: Span,
    pub(crate) body: NodeBody,
    /// Of a value (`let g = id(f2)`, `let a = Some(f2)`): what each name
    /// of its initialiser ran when its cell did, which the value holds
    /// still when the name is defined again (as an alias holds it).
    pub(crate) made_of: Vec<(DefId, Arc<EarlierNode>)>,
    /// Of a value: each function or closure that the functions and
    /// closures its initialiser ran named then (`f2` in the body of
    /// `mk2`, of `let g = mk2()`), with where and in what it was
    /// named. The value can hold one, also once it is defined again.
    pub(crate) reaches: Vec<(Span, Symbol, Arc<EarlierNode>)>,
    /// Of a value: its type is no function (`let a = Some(id(f2))`, a
    /// record, a list): what it holds is said of it, not to call it.
    pub(crate) data: bool,
    /// A method of an impl or a default method of a trait, which no
    /// slot runs: a value whose initialiser called it through its trait
    /// holds what it named (`Cells::methods`).
    pub(crate) method: bool,
}

/// What an [`EarlierNode`] runs.
#[derive(Clone)]
pub(super) enum NodeBody {
    Fn(Arc<ast::FnDecl>),
    /// The closure (an `ExprKind::Lambda`).
    Closure(Arc<ast::Expr>),
    /// The value of a `let` with a closure in it: only its closures run
    /// again. With whether its initialiser ran code (it is no plain
    /// value: `id({ ... })`, not `R { run: { ... } }`), as a file's
    /// initialisation order reads it.
    Value(Arc<ast::Expr>, bool),
}

#[cfg(test)]
thread_local! {
    /// The methods `Cells::trait_reaches` added to a walk on this
    /// thread: what a walk costs, for a test.
    static REACH_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// See `REACH_STEPS`.
#[cfg(test)]
pub(crate) fn reach_steps() -> usize {
    REACH_STEPS.with(|steps| steps.get())
}

/// The walk of what the initialiser of a value ran (`note_let_node`):
/// the nodes it holds and has followed, those left to follow, and what
/// it holds of what they named (`EarlierNode::reaches`).
struct ReachWalk {
    held: HashSet<*const EarlierNode>,
    followed: HashSet<*const EarlierNode>,
    queue: Vec<Arc<EarlierNode>>,
    reaches: Vec<(Span, Symbol, Arc<EarlierNode>)>,
    /// Whether the methods that code no cell writes can run (the
    /// cells' impls of a trait no cell declares) are held already: the
    /// first place that runs such code holds them all.
    outside_held: bool,
}

impl Cells {
    /// The cells added that were not committed, each given once: what
    /// one declared is forgotten when the next cell is added. One that
    /// was compiled and failed when it ran keeps its global slots and
    /// loses its definitions (`Globals::without_definitions_since`).
    pub(super) fn take_dropped(&mut self) -> Vec<ModuleId> {
        if let Some(failed) = self.compiled.take() {
            self.globals = failed.without_definitions_since(&self.globals);
        }
        std::mem::take(&mut self.dropped)
    }

    /// The cell being evaluated was compiled into `globals`.
    pub(super) fn compiled(&mut self, globals: Globals) {
        self.compiled = Some(globals);
    }

    /// The cells added.
    pub(super) fn ids(&self) -> Arc<HashSet<ModuleId>> {
        self.ids.clone()
    }

    /// Make the parsed cell `id`, the `n`th, see the committed cells: its
    /// own declarations become exported (a later cell imports all of
    /// them), and the imports of what it sees are put before them.
    pub(super) fn prepare(
        &mut self,
        id: ModuleId,
        n: usize,
        file: FileId,
        program: &mut ast::Program,
    ) {
        let wrapper = intern(&cell_name(n));
        let mut own = Vec::new();
        for decl in &mut program.decls {
            let kind = match decl {
                Decl::Fn(f) if f.name == wrapper => continue,
                Decl::Fn(f) => {
                    f.is_pub = true;
                    Kind::Fn
                }
                Decl::Let { is_pub, .. } => {
                    *is_pub = true;
                    Kind::Let
                }
                Decl::Type(t) => {
                    t.is_pub = true;
                    Kind::Type
                }
                Decl::Trait(t) => {
                    t.is_pub = true;
                    Kind::Type
                }
                Decl::TraitImpl(_) => continue,
                Decl::Import(ImportTarget::Items(..), _) => Kind::Item,
                Decl::Import(..) => Kind::Module,
            };
            let import = match decl {
                Decl::Import(target, span) => Some((target.clone(), *span)),
                _ => None,
            };
            for (name, span, _) in crate::parser::top_level_binders(decl) {
                own.push((name, span, kind, import.clone()));
            }
        }
        // What the cell sees: each name bound by a committed cell that the
        // cell does not bind again, but for a `let`: its initializer reads
        // the value the name had (`let x = x + 1`). A function sees
        // itself, and so does a type.
        let own_names: HashSet<Symbol> = own
            .iter()
            .filter(|(_, _, kind, _)| *kind != Kind::Let)
            .map(|(name, ..)| *name)
            .collect();
        let mut seen: Vec<(Symbol, Span)> = Vec::new();
        let mut carried: Vec<Decl> = Vec::new();
        let mut items: BTreeMap<String, (Symbol, Span, Vec<(Symbol, Span)>)> = BTreeMap::new();
        let mut visible: Vec<(&Symbol, &Binder)> = self
            .scope
            .iter()
            .filter(|(name, _)| !own_names.contains(name))
            .collect();
        visible.sort_by_cached_key(|(name, _)| resolve(**name));
        // The modules the committed cells import, in the order of the
        // entries that import them: a module imported under two names is
        // named by its first import, as in a file (the checker reads the
        // imports in order).
        let cell_of: HashMap<FileId, usize> = (self.info.values())
            .map(|info| (info.file, info.n))
            .collect();
        let mut modules: Vec<((usize, u32), Decl)> = Vec::new();
        for (name, binder) in visible {
            match (binder.kind, &binder.import) {
                (Kind::Module, Some((target, span))) => {
                    let at = (cell_of.get(&span.file).copied().unwrap_or(0), span.start);
                    modules.push((at, Decl::Import(target.clone(), *span)));
                }
                (Kind::Item, Some((ImportTarget::Items(module, _), span))) => {
                    items
                        .entry(resolve(*module))
                        .or_insert_with(|| (*module, *span, Vec::new()))
                        .2
                        .push((*name, binder.span));
                }
                _ => seen.push((*name, binder.span)),
            }
        }
        modules.sort_by_key(|(at, _)| *at);
        carried.extend(modules.into_iter().map(|(_, decl)| decl));
        carried.extend(
            items.into_values().map(|(module, span, names)| {
                Decl::Import(ImportTarget::Items(module, names), span)
            }),
        );
        // The last committed cell offers every name of an earlier cell the
        // cell sees, and every type, trait and impl.
        let mut synthesized: Vec<Decl> = self
            .last
            .map(|cell| {
                let info = &self.info[&cell];
                Decl::Import(
                    ImportTarget::Items(intern(&cell_name(info.n)), seen),
                    Span::point(info.file, 0),
                )
            })
            .into_iter()
            .collect();
        let cell_imports = synthesized.len();
        synthesized.extend(carried);
        let count = synthesized.len();
        synthesized.append(&mut program.decls);
        program.decls = synthesized;
        Arc::make_mut(&mut self.ids).insert(id);
        self.dropped.push(id);
        self.info.insert(
            id,
            CellInfo {
                n,
                file,
                synthesized: count,
                cell_imports,
                own,
            },
        );
    }

    /// Note what the code of the declarations `own` of a cell that is
    /// committed names (`uses`, `method_uses`): it binds `names`, and
    /// its statements are the function `wrapper`, which ran.
    fn note_uses(&mut self, own: &[Decl], names: &[Symbol], wrapper: Symbol, lets: &LetFns) {
        for name in names {
            self.uses.remove(name);
        }
        for decl in own {
            match decl {
                Decl::Fn(f) if f.name == wrapper => {}
                Decl::Fn(f) => {
                    let slots = self.slots_named(&f.body, false);
                    self.uses.insert(f.name, slots);
                }
                Decl::Let { pattern, value, .. } => self.note_let_uses(pattern, value, lets),
                Decl::TraitImpl(ti) => {
                    for m in &ti.methods {
                        let slots = self.slots_named(&m.body, false);
                        let name = format!("{}.{}", ti.target_type, m.name);
                        self.method_uses.push((name, slots));
                    }
                }
                Decl::Trait(t) => {
                    for m in t.methods.iter().filter(|m| !m.is_signature_only) {
                        let slots = self.slots_named(&m.body, false);
                        self.method_uses
                            .push((format!("{}.{}", t.name, m.name), slots));
                    }
                }
                Decl::Type(_) | Decl::Import(..) => {}
            }
        }
    }

    /// Note what the closures of the initializer `value` of a `let`
    /// that binds `pattern` name, for each name it binds: of a tuple
    /// written as one (`let (a, b) = ({ -> h() }, 1)`), what its own
    /// part names; of any other part, what all of it names.
    fn note_let_uses(&mut self, pattern: &ast::Pattern, value: &ast::Expr, lets: &LetFns) {
        if let (ast::PatternKind::Tuple(parts), ast::ExprKind::Tuple(values)) =
            (&pattern.kind, &value.kind)
            && parts.len() == values.len()
        {
            for (part, value) in parts.iter().zip(values) {
                self.note_let_uses(part, value, lets);
            }
            return;
        }
        let slots = self.slots_named(value, true);
        pattern.for_each_binder(&mut |name, span, _| {
            // (A value that holds no function, `let total = list.fold(xs,
            // 0) { ... }`, calls nothing of its closures again.)
            match lets.holds_fn(name, span) {
                false => self.uses.insert(name, HashSet::new()),
                true => self.uses.insert(name, slots.clone()),
            };
        });
    }

    /// The global slots of the definitions `body` names; with
    /// `in_closures`, those its closures name only.
    fn slots_named(&self, body: &ast::Expr, in_closures: bool) -> HashSet<u16> {
        let mut slots = HashSet::new();
        let mut named = |e: &ast::Expr| {
            if let Some(Res::Def(def)) = e.res
                && let Some(slot) = self.globals.def(def)
            {
                slots.insert(slot);
            }
        };
        match in_closures {
            false => body.for_each_expr(&mut named),
            true => body.for_each_expr(&mut |e| {
                if matches!(e.kind, ast::ExprKind::Lambda { .. }) {
                    e.for_each_expr(&mut named);
                }
            }),
        }
        slots
    }

    /// Keep what the global slots of the committed cell number `n`
    /// (its declarations `own`, its `lets`) run: its functions (but the
    /// `wrapper`) and its `let`s of a closure, of a name of one, or of a
    /// value that can hold a function.
    fn note_nodes(&mut self, n: usize, own: &[Decl], wrapper: Symbol, lets: &LetFns) {
        for decl in own {
            if let Decl::Fn(f) = decl
                && f.name != wrapper
                && !f.is_recovery_stub
                && !f.is_signature_only
            {
                // (One defined again with the old one's type takes its
                // slot; one of another type has a slot of its own.)
                if let Some((_, slot)) = self.function(f.name) {
                    let node = EarlierNode {
                        n,
                        name: f.name,
                        span: f.name_span,
                        body: NodeBody::Fn(Arc::new(f.clone())),
                        made_of: Vec::new(),
                        reaches: Vec::new(),
                        data: false,
                        method: false,
                    };
                    self.nodes.insert(slot, Arc::new(node));
                }
            }
        }
        for decl in own {
            let (tr, ty, of, methods) = match decl {
                Decl::TraitImpl(ti) => {
                    let (Some(Res::Def(tr)), Some(ty)) = (ti.trait_res, (lets.impl_type)(ti))
                    else {
                        continue;
                    };
                    (TraitId(tr), Some(ty), ti.target_type, &ti.methods)
                }
                Decl::Trait(t) => {
                    let Some(tr) = (lets.defs.named(lets.id, t.name).iter()).find_map(|def| {
                        match lets.defs.get(*def).kind {
                            DefKind::Trait(tr) => Some(tr),
                            _ => None,
                        }
                    }) else {
                        continue;
                    };
                    (tr, None, t.name, &t.methods)
                }
                _ => continue,
            };
            for m in methods.iter().filter(|m| !m.is_signature_only) {
                let node = EarlierNode {
                    n,
                    name: intern(&format!("{of}.{}", m.name)),
                    span: m.name_span,
                    body: NodeBody::Fn(Arc::new(m.clone())),
                    made_of: Vec::new(),
                    reaches: Vec::new(),
                    data: false,
                    method: true,
                };
                (self.methods.entry((tr, m.name)).or_default()).push((ty, Arc::new(node)));
            }
        }
        for decl in own {
            if let Decl::Let { pattern, value, .. } = decl {
                self.note_let_nodes(n, pattern, value, lets);
            }
        }
    }

    /// The trait of the method `e` names (`Mk.mk`, `x.mk`, `Int.mk`),
    /// with the type whose impl the checker picked (none: found where
    /// the code runs, or a type it names) and whether the type is found
    /// where the code runs.
    fn trait_of(e: &ast::Expr, defs: &DefTable) -> Option<(TraitId, Option<TypeId>, bool)> {
        use ast::Selection;
        let ast::ExprKind::FieldAccess(recv, ..) = &e.kind else {
            return None;
        };
        match (e.sel, e.res) {
            (Some(Selection::Impl { tr, ty }), _) => Some((tr, Some(ty), false)),
            (Some(Selection::Dynamic { tr, .. }), _) => Some((tr, None, true)),
            // (`Int.empty`: a method of the type named.)
            (None, Some(Res::Def(def))) => match defs.get(def).kind {
                DefKind::Trait(tr) => {
                    let ty = match recv.res {
                        Some(Res::Def(t)) => match defs.get(t).kind {
                            DefKind::Type(ty) => Some(ty),
                            _ => None,
                        },
                        _ => None,
                    };
                    Some((tr, ty, false))
                }
                _ => None,
            },
            _ => None,
        }
    }

    /// The methods of the committed cells that the method `e` of a
    /// trait names (`Mk.mk`, `x.mk`) can be: of a type the checker
    /// knows, its impl's own or else the trait's default; of a type
    /// found where the code runs, or one no impl of the cells is for
    /// (`Al.mk` of an alias), every impl's and the default.
    fn methods_named(&self, e: &ast::Expr, defs: &DefTable) -> Vec<Arc<EarlierNode>> {
        let (ast::ExprKind::FieldAccess(_, method, _), Some((tr, ty, _))) =
            (&e.kind, Self::trait_of(e, defs))
        else {
            return Vec::new();
        };
        let Some(all) = self.methods.get(&(tr, *method)) else {
            return Vec::new();
        };
        let of = |ty: Option<TypeId>| -> Vec<Arc<EarlierNode>> {
            (all.iter())
                .filter(|(of, _)| *of == ty)
                .map(|(_, node)| node.clone())
                .collect()
        };
        match ty.map(|ty| of(Some(ty))) {
            Some(own) if !own.is_empty() => own,
            Some(_) if e.sel.is_some() => of(None),
            _ => all.iter().map(|(_, node)| node.clone()).collect(),
        }
    }

    /// Whether `e`, which can run the methods `found` of the cells,
    /// can run code no cell writes (a module's): it names a function or
    /// a `let` of a module that is no builtin one, or a builtin that runs
    /// the impls a program writes (a decoder, `json.parse`, runs the
    /// `json.Decode` impls of what it decodes into; `list.sequence` the
    /// Applicative impl it is passed), or calls a method of
    /// a trait no cell declares that is not one of `found` (the
    /// trait's default, a module's impl, or one found where the code
    /// runs). Such code can call back into the cells only through the
    /// function values it is handed, which are named where they are
    /// handed, and through the cells' impls of the traits it knows,
    /// which no cell declares: as code outside a file's module does.
    fn runs_outside(&self, e: &ast::Expr, defs: &DefTable, found: &[Arc<EarlierNode>]) -> bool {
        let of_cells = |def: DefId| self.info.contains_key(&defs.get(def).module);
        if let (ast::ExprKind::Ident(_) | ast::ExprKind::FieldAccess(..), Some(Res::Def(def))) =
            (&e.kind, e.res)
            && matches!(
                defs.get(def).kind,
                DefKind::Fn | DefKind::Let | DefKind::Host
            )
        {
            let module = defs.get(def).module;
            return match module.builtin_name() {
                Some(name) => (crate::builtins::registry::registry().module(name))
                    .and_then(|module| module.row(&resolve(defs.get(def).name)))
                    .is_some_and(|row| row.runs_program_impls()),
                None => !module.is_builtin() && !of_cells(def),
            };
        }
        match Self::trait_of(e, defs) {
            Some((tr, _, dynamic)) => !of_cells(tr.0) && (dynamic || found.is_empty()),
            None => false,
        }
    }

    /// Of the walk of what the initialiser of a value ran
    /// (`note_let_node`): each method of the cells that `body`, of
    /// the function, closure or value `via`, names through its trait
    /// is held by the value, at the name, and is followed; so is each
    /// method of the cells' impls of a trait no cell declares where
    /// `body` runs code no cell writes (`runs_outside`), at that call,
    /// named by what it calls (`tm.Mk.run`, `tm.mk`).
    /// (Those are held once in a walk, at the first such call: a walk
    /// costs what the bodies it follows are, however many calls run
    /// code outside.)
    fn trait_reaches(&self, body: &ast::Expr, via: Symbol, defs: &DefTable, walk: &mut ReachWalk) {
        body.for_each_expr(&mut |e| {
            let found = self.methods_named(e, defs);
            let mut reached: Vec<(Symbol, Arc<EarlierNode>)> =
                found.iter().map(|method| (via, method.clone())).collect();
            if !walk.outside_held
                && self.runs_outside(e, defs, &found)
                && let Some(called) = written_name(e)
            {
                walk.outside_held = true;
                let mut outside: Vec<Arc<EarlierNode>> = (self.methods.iter())
                    .filter(|((tr, _), _)| !self.info.contains_key(&defs.get(tr.0).module))
                    .flat_map(|(_, methods)| methods.iter().map(|(_, node)| node.clone()))
                    .collect();
                // (In the order the cells wrote them: what is said of
                // the call is the same each time.)
                outside.sort_by_key(|method| (method.n, method.span.start));
                reached.extend(outside.into_iter().map(|method| (called, method)));
            }
            for (via, method) in reached {
                #[cfg(test)]
                REACH_STEPS.with(|steps| steps.set(steps.get() + 1));
                let ptr = Arc::as_ptr(&method);
                if walk.held.insert(ptr) {
                    walk.reaches.push((e.span, via, method.clone()));
                }
                if walk.followed.insert(ptr) {
                    walk.queue.push(method);
                }
            }
        });
    }

    /// Keep what the global slots of the names that a top-level `let`
    /// of the committed cell number `n` binds (`pattern`, initialised
    /// with `value`) run: of a tuple written as one (`let (g, x) =
    /// (id(f2), 1)`), what each part binds, as a `let` of its own; of
    /// a name, its closure, what the name it is names, or its value; of
    /// any other pattern (`let R { run } = R { run: id(f2) }`), the
    /// value, for each name it binds that can hold a function.
    fn note_let_nodes(
        &mut self,
        n: usize,
        pattern: &ast::Pattern,
        value: &ast::Expr,
        lets: &LetFns,
    ) {
        if let (ast::PatternKind::Tuple(parts), ast::ExprKind::Tuple(values)) =
            (&pattern.kind, &value.kind)
            && parts.len() == values.len()
        {
            for (part, value) in parts.iter().zip(values) {
                self.note_let_nodes(n, part, value, lets);
            }
            return;
        }
        if let ast::PatternKind::Ident(name) = pattern.kind {
            self.note_let_node(n, name, pattern.span, value, true, lets);
            return;
        }
        let mut binders = Vec::new();
        pattern.for_each_binder(&mut |name, span, _| binders.push((name, span)));
        for (name, span) in binders {
            self.note_let_node(n, name, span, value, false, lets);
        }
    }

    /// See `note_let_nodes`: the name `name` bound at `span` to
    /// `value`, which is all of what it binds (`whole`) or a value it
    /// takes a part of.
    fn note_let_node(
        &mut self,
        n: usize,
        name: Symbol,
        span: Span,
        value: &ast::Expr,
        whole: bool,
        lets: &LetFns,
    ) {
        let Some(def) = lets.def(name, span) else {
            return;
        };
        let Some(slot) = self.globals.def(def) else {
            return;
        };
        let mut target = value;
        while let ast::ExprKind::Ascription(inner, _) = &target.kind {
            target = inner;
        }
        let body = match (&target.kind, target.res) {
            // (A closure under `as` too.)
            (ast::ExprKind::Lambda { .. }, _) if whole => {
                NodeBody::Closure(Arc::new(target.clone()))
            }
            // A name of a function or closure is what it names now:
            // its node, which a later definition of the name leaves
            // to the alias.
            (ast::ExprKind::Ident(_), Some(Res::Def(def))) if whole => {
                if let Some(node) = (self.globals.def(def)).and_then(|slot| self.nodes.get(&slot)) {
                    let node = node.clone();
                    self.nodes.insert(slot, node);
                }
                return;
            }
            // A value that can hold a function: its closures, and
            // what its initialiser made it of (`let g = id(f2)`,
            // `let g = mk()`), run when it is called or handed on.
            // One that holds none made its calls when its cell ran.
            _ if (lets.holds)(def) => {
                NodeBody::Value(Arc::new(value.clone()), !plain_value(value, lets.defs))
            }
            _ => return,
        };
        let mut made_of: Vec<(DefId, Arc<EarlierNode>)> = Vec::new();
        let mut reaches: Vec<(Span, Symbol, Arc<EarlierNode>)> = Vec::new();
        if let NodeBody::Value(..) = body {
            value.for_each_expr(&mut |e| {
                if let (ast::ExprKind::Ident(_), Some(Res::Def(def))) = (&e.kind, e.res)
                    && !made_of.iter().any(|(known, _)| *known == def)
                    && let Some(node) = (self.globals.def(def)).and_then(|s| self.nodes.get(&s))
                {
                    made_of.push((def, node.clone()));
                }
            });
            // What the functions and closures it ran named then, through
            // the functions they ran (`let g = mk2()`, whose body names
            // `f2`): a function the value holds can be one of those, also
            // once it is defined again.
            // A name only called (`f2(1)`) is no value it can hold: a call
            // by name runs the newest version. What the call ran is
            // followed still.
            // A method it ran through its trait (`let g = Mk.mk(3)`, or
            // in the body of `mk2` of `let g = mk2()`) is no name of
            // a slot: it is held as what it names, and followed.
            let followed: HashSet<*const EarlierNode> =
                made_of.iter().map(|(_, node)| Arc::as_ptr(node)).collect();
            let mut walk = ReachWalk {
                held: followed.clone(),
                followed,
                queue: made_of.iter().map(|(_, node)| node.clone()).collect(),
                reaches: Vec::new(),
                outside_held: false,
            };
            // (A plain value, `let h = Mk.mk`, ran nothing.)
            if let NodeBody::Value(_, true) = body {
                self.trait_reaches(value, name, lets.defs, &mut walk);
            }
            while let Some(node) = walk.queue.pop() {
                let body: &ast::Expr = match &node.body {
                    NodeBody::Fn(f) => &f.body,
                    NodeBody::Closure(e) => e,
                    // (A plain value that is a method, `let h = Mk.mk`,
                    // runs it when it is called: `let g = h(3)`, or
                    // `h(3)` in the body of `mk2` of `let g = mk2()`.)
                    NodeBody::Value(e, false) => {
                        self.trait_reaches(e, node.name, lets.defs, &mut walk);
                        continue;
                    }
                    // (A value made by code has what it was made of with
                    // it.)
                    NodeBody::Value(..) => continue,
                };
                let mut callees: HashSet<(u32, u32)> = HashSet::new();
                body.for_each_expr(&mut |e| {
                    let callee = match &e.kind {
                        ast::ExprKind::Call(callee, _) => Some(&**callee),
                        ast::ExprKind::Pipe(_, right) => match &right.kind {
                            ast::ExprKind::Call(callee, _) => Some(&**callee),
                            _ => Some(&**right),
                        },
                        _ => None,
                    };
                    if let Some(callee) = callee
                        && let ast::ExprKind::Ident(_) = callee.kind
                    {
                        callees.insert((callee.span.start, callee.span.end));
                    }
                });
                body.for_each_expr(&mut |e| {
                    if let (ast::ExprKind::Ident(_), Some(Res::Def(def))) = (&e.kind, e.res)
                        && let Some(found) =
                            (self.globals.def(def)).and_then(|s| self.nodes.get(&s))
                    {
                        let ptr = Arc::as_ptr(found);
                        // (A value is followed only for what a plain one
                        // runs when it is called: it has the rest with it.)
                        if let NodeBody::Value(_, ran) = found.body {
                            if !ran && walk.followed.insert(ptr) {
                                walk.queue.push(found.clone());
                            }
                            return;
                        }
                        if !callees.contains(&(e.span.start, e.span.end)) && walk.held.insert(ptr) {
                            walk.reaches.push((e.span, node.name, found.clone()));
                        }
                        if walk.followed.insert(ptr) {
                            walk.queue.push(found.clone());
                        }
                    }
                });
                self.trait_reaches(body, node.name, lets.defs, &mut walk);
            }
            reaches = walk.reaches;
        }
        let node = EarlierNode {
            n,
            name,
            span,
            body,
            data: !(lets.is_fn)(def),
            made_of,
            reaches,
            method: false,
        };
        self.nodes.insert(slot, Arc::new(node));
    }

    /// The global slots of the committed cells' `let`s whose value is
    /// just an element function of `list` (`let fold = list.fold`), with
    /// the argument that is its running value: a call of one is a call
    /// of the function.
    pub(super) fn element_aliases(&self) -> HashMap<u16, usize> {
        (self.nodes.iter())
            .filter_map(|(slot, node)| match &node.body {
                NodeBody::Value(e, _) => {
                    let mut e = &**e;
                    while let ast::ExprKind::Ascription(inner, _) = &e.kind {
                        e = inner;
                    }
                    Some((*slot, crate::typechecker::shape::element_call(e)?))
                }
                _ => None,
            })
            .collect()
    }

    /// The function the committed cells bind to `name`, with its slot.
    pub(super) fn function(&self, name: Symbol) -> Option<(DefId, u16)> {
        let def = self.scope.get(&name)?.def?;
        Some((def, self.globals.def(def)?))
    }

    /// What the global slots of the committed cells run, but the slots
    /// `taken` (a cell's function takes the old one's): each node once,
    /// with its slots, in the order the cells wrote them.
    pub(super) fn earlier_nodes(&self, taken: &HashSet<u16>) -> Vec<(Arc<EarlierNode>, Vec<u16>)> {
        let mut by_node: HashMap<*const EarlierNode, (Arc<EarlierNode>, Vec<u16>)> = HashMap::new();
        for (slot, node) in self.nodes.iter().filter(|(slot, _)| !taken.contains(*slot)) {
            (by_node.entry(Arc::as_ptr(node)))
                .or_insert_with(|| (node.clone(), Vec::new()))
                .1
                .push(*slot);
        }
        let mut nodes: Vec<(Arc<EarlierNode>, Vec<u16>)> = by_node.into_values().collect();
        for (_, slots) in &mut nodes {
            slots.sort_unstable();
        }
        nodes.sort_by_key(|(node, slots)| (node.n, node.span.start, slots[0]));
        nodes
    }

    /// What names the definition of the global slot `slot` of what the
    /// session binds now, but what a cell binds again (`replaced`): its
    /// functions and the `let`s whose closures name it, by name, then
    /// the methods of its impls and traits.
    pub(super) fn users_of(&self, slot: u16, replaced: &HashSet<Symbol>) -> Vec<(String, bool)> {
        let mut users: Vec<(String, bool)> = (self.uses.iter())
            .filter(|(name, slots)| !replaced.contains(*name) && slots.contains(&slot))
            .map(|(name, _)| (resolve(*name), true))
            .collect();
        users.sort();
        users.extend(
            (self.method_uses.iter())
                .filter(|(_, slots)| slots.contains(&slot))
                .map(|(name, _)| (name.clone(), false)),
        );
        users
    }

    /// Each name that the `let` of a committed cell binds where an
    /// earlier cell imported a module by that name, with the module.
    pub(super) fn hidden_imports(&self) -> HashMap<Symbol, Symbol> {
        (self.scope.iter())
            .filter_map(|(name, binder)| Some((*name, binder.hides?)))
            .collect()
    }

    /// What the compiler needs to know of the committed cells to compile
    /// a cell; `index` numbers the modules of its program.
    pub(super) fn earlier(&self, index: &HashMap<ModuleId, usize>) -> EarlierCells {
        EarlierCells {
            installed: self
                .installed
                .iter()
                .filter_map(|module| index.get(module).copied())
                .collect(),
            globals: self.globals.clone(),
            repl: true,
            redefined: HashMap::new(),
        }
    }

    /// The parsed cell `id` will not be checked again, and no later
    /// cell imports it: `program`, its declarations as
    /// [`Cells::prepare`] left them, gives up the names of the import
    /// of the cell before it, which are every name the cell saw. (The
    /// import itself stays: the graph counts a module's imports.)
    pub(super) fn release(&self, id: ModuleId, program: &mut ast::Program) {
        let imported = self.info.get(&id).map_or(0, |info| info.cell_imports);
        for decl in program.decls.iter_mut().take(imported) {
            if let Decl::Import(ImportTarget::Items(_, items), _) = decl {
                *items = Vec::new();
            }
        }
    }

    /// Commit cell `id`, which ran: later cells see what it binds. Its
    /// declarations are `checked`; `modules` are the modules of its
    /// program, whose code is installed now. Gives the cell that was
    /// the last committed one until now: no later cell imports it.
    pub(super) fn commit(
        &mut self,
        id: ModuleId,
        checked: &ast::Program,
        modules: &[ModuleId],
        defs: &DefTable,
        tables: &CellTables,
    ) -> Option<ModuleId> {
        let info = &self.info[&id];
        for (name, span, kind, import) in &info.own {
            let def = (*kind == Kind::Fn)
                .then(|| {
                    (defs.named(id, *name).iter().copied())
                        .find(|def| matches!(defs.get(*def).kind, DefKind::Fn))
                })
                .flatten();
            let hides = match (kind, self.scope.get(name)) {
                (Kind::Let, Some(before)) if before.kind == Kind::Module => {
                    before.import.as_ref().map(|(target, _)| target.module())
                }
                (Kind::Let, Some(before)) => before.hides,
                _ => None,
            };
            self.scope.insert(
                *name,
                Binder {
                    kind: *kind,
                    def,
                    span: *span,
                    import: import.clone(),
                    hides,
                },
            );
        }
        let own = &checked.decls[info.synthesized..];
        // A variant the cell declares shadows a name an earlier cell
        // imported by name: later cells see the variant.
        for decl in own {
            if let Decl::Type(t) = decl
                && let ast::TypeBody::Enum(variants) = &t.body
            {
                for v in variants {
                    if self
                        .scope
                        .get(&v.name)
                        .is_some_and(|b| b.kind == Kind::Item)
                    {
                        self.scope.remove(&v.name);
                    }
                }
            }
        }
        self.dropped.retain(|cell| *cell != id);
        if let Some(globals) = self.compiled.take() {
            self.globals = globals;
        }
        let names: Vec<Symbol> = info.own.iter().map(|(name, ..)| *name).collect();
        let wrapper = intern(&info.wrapper());
        let n = info.n;
        let lets = LetFns {
            id,
            defs,
            holds: tables.holds_fn,
            is_fn: tables.is_fn,
            impl_type: tables.impl_type,
        };
        self.note_uses(own, &names, wrapper, &lets);
        self.note_nodes(n, own, wrapper, &lets);
        self.installed.extend(
            modules
                .iter()
                .filter(|module| !self.info.contains_key(module)),
        );
        self.last.replace(id).filter(|before| *before != id)
    }
}

/// What the session's tables say of the definitions of a cell that is
/// committed (`Cells::commit`).
pub(super) struct CellTables<'a> {
    /// Whether the `let` of the definition can hold a function.
    pub(super) holds_fn: &'a dyn Fn(DefId) -> bool,
    /// Whether the `let` of the definition is of a function type.
    pub(super) is_fn: &'a dyn Fn(DefId) -> bool,
    /// The type an impl is for, as its methods are keyed.
    pub(super) impl_type: &'a dyn Fn(&ast::TraitImpl) -> Option<TypeId>,
}

/// The top-level `let`s of a committed cell, by the name each binds
/// and where: whether its type can hold a function. One that holds no
/// function (an `Int`, a `List(Int)`) made its calls when its cell ran,
/// and nothing of it can call what its initialiser named again.
pub(super) struct LetFns<'a> {
    id: ModuleId,
    defs: &'a DefTable,
    holds: &'a dyn Fn(DefId) -> bool,
    /// Whether the `let` of the definition is of a function type.
    is_fn: &'a dyn Fn(DefId) -> bool,
    /// The type an impl is for, as its methods are keyed.
    impl_type: &'a dyn Fn(&ast::TraitImpl) -> Option<TypeId>,
}

impl LetFns<'_> {
    /// The definition of the `let` that binds `name` at `span`.
    fn def(&self, name: Symbol, span: Span) -> Option<DefId> {
        (self.defs.named(self.id, name).iter().copied()).find(|def| {
            let def = self.defs.get(*def);
            matches!(def.kind, DefKind::Let) && def.span == span
        })
    }

    /// Whether the `let` that binds `name` at `span` can hold a
    /// function (one not found can).
    fn holds_fn(&self, name: Symbol, span: Span) -> bool {
        self.def(name, span).is_none_or(|def| (self.holds)(def))
    }
}

/// Whether two schemes are one type: the same type, and the same
/// bounds, whatever numbers their variables have. The bounds that pass
/// a dictionary are compared in order, which is the order of the
/// dictionaries: the checker orders a scheme's bounds by the place of
/// their variables in its type whatever the body or the `where` clauses
/// (`order_trait_preds`), so only two bounds of one variable can come in
/// another order. The others, which pass nothing, in any order. A function defined again
/// with the same type takes the place of the old one for its callers,
/// which were checked against that type and pass its dictionaries.
/// A variable the scheme does not quantify (a type a later entry
/// decides, of a `let` the function reads) is one variable of the
/// session's: the same in both, or they differ.
#[cfg(feature = "repl")]
pub(super) fn same_scheme(a: &Scheme, b: &Scheme, ordered: bool) -> bool {
    fn canonical(scheme: &Scheme) -> (Type, Vec<Pred>) {
        let mapping: HashMap<TyVar, Type> = (free_vars_in(&scheme.ty).into_iter())
            .filter(|var| scheme.vars.contains(var))
            .enumerate()
            .map(|(k, var)| (var, Type::Var(usize::MAX - k)))
            .collect();
        let preds = scheme
            .preds
            .iter()
            .map(|p| p.substitute(&mapping))
            .collect();
        (substitute_vars(&scheme.ty, &mapping), preds)
    }
    // (What a bound names to say who asks it is no part of the type.)
    fn same_pred(a: &Pred, b: &Pred) -> bool {
        match (a, b) {
            (
                Pred::Trait {
                    tr, args, subject, ..
                },
                Pred::Trait {
                    tr: tr2,
                    args: args2,
                    subject: subject2,
                    ..
                },
            ) => tr == tr2 && args == args2 && subject == subject2,
            (
                Pred::Builtin { check, subject, .. },
                Pred::Builtin {
                    check: check2,
                    subject: subject2,
                    ..
                },
            ) => check.unwritten() == check2.unwritten() && subject == subject2,
            // (Where in the body the method is called is not either.)
            (
                Pred::Via {
                    tr,
                    method,
                    receiver,
                    method_ty,
                    ..
                },
                Pred::Via {
                    tr: tr2,
                    method: method2,
                    receiver: receiver2,
                    method_ty: method_ty2,
                    ..
                },
            ) => tr == tr2 && method == method2 && receiver == receiver2 && method_ty == method_ty2,
            (
                Pred::Given {
                    subject,
                    given,
                    passer,
                    ..
                },
                Pred::Given {
                    subject: subject2,
                    given: given2,
                    passer: passer2,
                    ..
                },
            ) => subject == subject2 && given == given2 && passer == passer2,
            _ => a == b,
        }
    }
    let ((ty, preds), (ty2, preds2)) = (canonical(a), canonical(b));
    let traits = |preds: &[Pred]| -> Vec<Pred> {
        (preds.iter())
            .filter(|p| crate::typechecker::passes_dictionary(p))
            .cloned()
            .collect()
    };
    let (traits1, traits2) = (traits(&preds), traits(&preds2));
    let others = |preds: &[Pred]| -> Vec<Pred> {
        (preds.iter())
            .filter(|p| !crate::typechecker::passes_dictionary(p))
            .cloned()
            .collect()
    };
    let same_bag = |ones: &[Pred], mut twos: Vec<Pred>| {
        ones.len() == twos.len()
            && ones
                .iter()
                .all(|a| match twos.iter().position(|b| same_pred(a, b)) {
                    Some(at) => {
                        twos.swap_remove(at);
                        true
                    }
                    None => false,
                })
    };
    let same_traits = match ordered {
        true => {
            traits1.len() == traits2.len()
                && traits1.iter().zip(&traits2).all(|(a, b)| same_pred(a, b))
        }
        false => same_bag(&traits1, traits2),
    };
    ty == ty2 && same_bag(&others(&preds), others(&preds2)) && same_traits
}

/// The error of the function `name`, at `span`, that a cell defines
/// again with the type `is` where it was `was`, while `users` name it
/// (each with whether a cell can define it again: a function or a
/// `let`, not a method).
#[cfg(feature = "repl")]
pub(super) fn redefined_with_another_type(
    name: Symbol,
    span: Span,
    was: &str,
    is: &str,
    users: &[(String, bool)],
    reordered: bool,
) -> crate::diagnostic::Diagnostic {
    use crate::diagnostic::{Code, Diagnostic};
    let listed = |names: &[&String]| {
        let names: Vec<String> = names.iter().map(|name| format!("'{name}'")).collect();
        match names.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
            _ => names.concat(),
        }
    };
    let all: Vec<&String> = users.iter().map(|(name, _)| name).collect();
    let verb = if all.len() == 1 { "uses" } else { "use" };
    let again: Vec<&String> = (users.iter())
        .filter(|(_, again)| *again)
        .map(|(name, _)| name)
        .collect();
    let old_bounds = was.split_once(" where ").map(|(_, bounds)| bounds);
    let help = match again.is_empty() || again.len() < users.len() {
        _ if reordered && let Some(bounds) = old_bounds => {
            format!("write its bounds in the old order ({bounds})")
        }
        true => "give the new function another name".to_string(),
        false => format!(
            "give the new function another name, or first define {} again without '{name}'",
            listed(&again)
        ),
    };
    Diagnostic::error(
        Code::TypeMismatch,
        span,
        format!(
            "function '{name}' is defined again with another type, and {} {verb} it",
            listed(&all)
        ),
    )
    .with_note(match was == is && was.contains('_') {
        true => format!("it was {was}, and is {is} here, where a later entry decides each '_'"),
        false => format!("it was {was}, and is {is} here"),
    })
    .with_note(
        "a function defined again replaces the old one for every caller, so it keeps its type",
    )
    .with_help(help)
}

/// The name `e` is written as, when it is a name or a name through
/// modules, traits or types (`tm.Mk.run`).
fn written_name(e: &ast::Expr) -> Option<Symbol> {
    match &e.kind {
        ast::ExprKind::Ident(name) => Some(*name),
        ast::ExprKind::FieldAccess(of, name, _) => {
            Some(intern(&format!("{}.{name}", resolve(written_name(of)?))))
        }
        _ => None,
    }
}

/// Whether initialising a `let` with `e` runs no code: the type
/// checker's syntactic values (`TypeChecker::is_syntactic_value`, which
/// the file's initialisation order reads), told from the definitions
/// alone: a literal, a name, a closure, a name through its module, enum,
/// trait or type, and a tuple, list, record, map, set or variant of them.
fn plain_value(e: &ast::Expr, defs: &DefTable) -> bool {
    use ast::ExprKind;
    let all = |es: &[ast::Expr]| es.iter().all(|e| plain_value(e, defs));
    match &e.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Bool(_)
        | ExprKind::StringLit(..)
        | ExprKind::Unit
        | ExprKind::Ident(_)
        | ExprKind::Lambda { .. } => true,
        ExprKind::Ascription(inner, _) => plain_value(inner, defs),
        ExprKind::FieldAccess(obj, ..) => {
            matches!(e.res, Some(Res::Def(_)))
                || matches!(obj.res, Some(Res::Def(def))
                    if matches!(defs.get(def).kind, DefKind::Trait(_) | DefKind::Type(_)))
        }
        ExprKind::Tuple(elems) | ExprKind::SetLit(elems) => all(elems),
        ExprKind::List(elems) => elems.iter().all(|e| match e {
            ast::ListElem::Single(e) => plain_value(e, defs),
            ast::ListElem::Spread(_) => false,
        }),
        ExprKind::RecordCreate { fields, .. } => fields.iter().all(|(_, e)| plain_value(e, defs)),
        ExprKind::Map(entries) => entries
            .iter()
            .all(|(k, v)| plain_value(k, defs) && plain_value(v, defs)),
        ExprKind::Call(callee, args) => {
            matches!(callee.res, Some(Res::Def(def))
                if matches!(defs.get(def).kind, DefKind::Variant { .. }))
                && all(args)
        }
        _ => false,
    }
}
