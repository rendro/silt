//! What the session keeps of one module after its check. Its own module,
//! so that the type is no name of `silt::session`: the tests reach it
//! through `silt::testing::SessionInside`.

use std::collections::HashMap;
use std::sync::Arc;

use crate::ast;
use crate::diagnostic::Diagnostic;
use crate::typechecker::names::ModuleScope;
use crate::types::Type;

/// One module after its check.
pub struct ModuleAnalysis {
    /// The declarations, with what the checker filled in (expression
    /// types, what each field access means).
    pub ast: Arc<ast::Program>,
    /// The module's top-level names, and what it offers its importers.
    pub scope: ModuleScope,
    /// The inferred type of each top-level value the module binds.
    pub top_level: HashMap<crate::intern::Symbol, Type>,
    /// The module's top-level `let`s, by the span of each, in the order
    /// they are initialised in.
    pub let_order: Vec<crate::source::Span>,
    /// The module's type errors and warnings.
    pub diagnostics: Vec<Diagnostic>,
    /// For each top-level `main` and test function whose error type
    /// has no `Display`, the error reported where it is an entry point:
    /// `main` of a file run or checked, a test of a file tested.
    pub entry_display: HashMap<crate::intern::Symbol, Diagnostic>,
    /// What names the other modules of the program as the checker's
    /// messages do, where the module names one of their types
    /// (`ModuleNames::written`, asked a module at a time). Kept only in a
    /// session `for_editor` (None otherwise).
    #[cfg_attr(not(any(feature = "lsp", feature = "repl")), allow(dead_code))]
    pub(crate) module_names: Option<crate::typechecker::ModuleNames>,
    /// The names the module binds the builtin modules it imports to, for
    /// the session's helps (`Session::written_builtin`).
    pub(crate) builtin_bindings: HashMap<crate::defs::ModuleId, crate::intern::Symbol>,
    /// The type of each name a pattern binds, by the span of the name
    /// (`ModuleCheck::binders`). Kept only in a session `for_editor`.
    #[cfg_attr(not(feature = "lsp"), allow(dead_code))]
    pub(crate) binders: HashMap<crate::source::Span, Type>,
}
