use super::super::exhaustiveness::{CtorId, Pat, Unverified, float_key};
use super::super::inference::*;
use super::super::*;

/// Where a pattern stands, for `TypeChecker::check_pattern`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::typechecker) enum PatternMode {
    /// At a place with no branch to take when the pattern fails to
    /// match: the pattern must be irrefutable.
    Binding(BindingSite),
    /// In a `match` arm or a `when let ... else`, which go on to the next
    /// arm or to the `else` when the pattern fails to match.
    Arm,
}

/// A place that binds a pattern and has no branch to take when the
/// pattern fails to match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::typechecker) enum BindingSite {
    /// A `let`, as a statement or at the top level.
    Let,
    /// A parameter of a named function or of a trait-impl method.
    FnParam,
    /// A parameter of a closure, `{ pattern -> body }`.
    ClosureParam,
}

impl BindingSite {
    /// The site, as named in a diagnostic.
    fn place(self) -> &'static str {
        match self {
            BindingSite::Let => "`let`",
            BindingSite::FnParam => "function parameter",
            BindingSite::ClosureParam => "closure parameter",
        }
    }

    /// What to write instead of a refutable pattern at this site.
    fn advice(self) -> &'static str {
        match self {
            BindingSite::Let => "use a `match` or `when let ... else` instead",
            BindingSite::FnParam | BindingSite::ClosureParam => {
                "bind the parameter to a name and use a `match` or `when let ... else` \
                 in the body instead"
            }
        }
    }
}

/// Whether `pattern` holds a constructor or record name the resolver
/// resolved to nothing.
pub(in crate::typechecker) fn names_unresolved(pattern: &Pattern) -> bool {
    pattern.res == Some(crate::defs::Res::Error) || pattern.any_child(names_unresolved)
}

/// What the check of one pattern, with the patterns inside it, shares.
struct PatternCx {
    /// The span of the value the pattern is matched against.
    span: Span,
    /// The type of every name the pattern pins, looked up before the
    /// pattern bound a name; `None` for a name that is not in scope.
    pins: HashMap<Symbol, Option<Type>>,
    /// The patterns the usefulness searches of this pattern looked at.
    cells: usize,
    /// Whether one of those searches gave up.
    unverified: bool,
    /// The span of the pattern's top, under any `as`, and, when it is
    /// an or-pattern, its lowered alternatives.
    top: Span,
    alternatives: Option<Vec<Pat>>,
}

/// The names `pattern` pins, with what the resolver found each names.
fn pinned_names(pattern: &Pattern, out: &mut Vec<(Symbol, Option<crate::defs::Res>)>) {
    if let PatternKind::Pin(name, _) = &pattern.kind {
        out.push((*name, pattern.res));
    }
    pattern.for_each_child(|sub| pinned_names(sub, out));
}

/// The variant a constructor pattern names, for the checker. See
/// `TypeChecker::ctor_target`.
enum CtorTarget {
    /// A variant of this enum.
    Enum(TypeRef, EnumInfo),
    /// Nothing to report: the resolver reported the name, or it comes
    /// from a module that failed to load.
    Silent,
    /// No variant of that name: the checker says what is wrong.
    Unknown,
}

impl TypeChecker {
    // ── The one pattern checker ────────────────────────────────────

    /// Check `pattern` against a value of type `expected`: type its
    /// parts, bind its names in `env`, mark it and every pattern inside
    /// it irrefutable or not (`Pattern::irrefutable`, which the compiler
    /// reads), and return what it tests, for the usefulness search.
    ///
    /// `span` is the span of the value. In `PatternMode::Binding` the
    /// pattern must be irrefutable, and is reported when it is not: the
    /// compiler emits no test for the pattern of a `let` or a parameter,
    /// so a refutable one would read the payload of `Cents` as that of
    /// `Dollars`, or index past the fields of `None`.
    pub(in crate::typechecker) fn check_pattern(
        &mut self,
        pattern: &mut Pattern,
        expected: &Type,
        env: &mut TypeEnv,
        span: Span,
        mode: PatternMode,
    ) -> Pat {
        let errors_before = self.errors.len();
        // A pin is the value of a name from outside the pattern: the
        // pinned names are looked up before the pattern binds any.
        let mut pinned = Vec::new();
        pinned_names(pattern, &mut pinned);
        // (As a name in an expression: `^length` after `import list.{
        // length }`.)
        let pins = pinned
            .into_iter()
            .map(|(name, res)| {
                let scheme = self
                    .def_scheme(res, env)
                    .or_else(|| env.lookup(name).cloned());
                (name, scheme.map(|s| self.instantiate_def(&s, res)))
            })
            .collect();
        let mut top = &*pattern;
        while let PatternKind::As { pattern, .. } = &top.kind {
            top = pattern;
        }
        let mut cx = PatternCx {
            span,
            pins,
            cells: 0,
            unverified: false,
            top: top.span,
            alternatives: None,
        };
        let pat = self.type_pattern(pattern, expected, env, &mut cx);
        self.last_alternatives = cx.alternatives.take();
        // What is matched has no type (it comes from a module that failed
        // to load, or an expression already reported): neither has what
        // the pattern binds, so that nothing is asked of it.
        // What is matched never is (`let (a, b) = panic("x")`, `match
        // v.x { .. }` of a `v` that never is): neither is what the
        // pattern binds and leaves undecided, which meets every type as
        // the value does.
        match self.apply(expected) {
            Type::Error => {
                for name in pattern.binder_names() {
                    env.define(name, Scheme::mono(Type::Error));
                }
            }
            // (A name whose type the pattern gives keeps it: the field
            // of `Cfg { port, .. }` is an Int. Only a name the pattern
            // leaves undecided, `p` of `(p, q)` or of `Some(p)`, is.)
            Type::Never => {
                for name in pattern.binder_names() {
                    let undecided = env
                        .lookup(name)
                        .is_some_and(|scheme| matches!(self.apply(&scheme.ty), Type::Var(_)));
                    if undecided {
                        env.define(name, Scheme::mono(Type::Never));
                    }
                }
            }
            _ => {}
        }
        if let PatternMode::Binding(site) = mode {
            // Irrefutability is judged for a pattern that type checked:
            // one that did not has its diagnostic. So has a name in the
            // pattern the resolver reported; what it matches is not
            // known.
            let failed = self.errors[errors_before..]
                .iter()
                .any(|e| matches!(e.severity, Severity::Error));
            if !failed && !pattern.irrefutable && !names_unresolved(pattern) {
                self.report_refutable(pattern, expected, span, site, cx.unverified);
            }
        }
        pat
    }

    /// Report `pattern`, which is not irrefutable, at a site that has no
    /// branch for a failed match. The verdict is the usefulness search's
    /// (`unverified`: it gave up); this function only words the
    /// diagnostic, naming the part of the pattern that can fail.
    ///
    /// `span` is the span of the value being bound. A `let` reports a
    /// refutable constructor there and any other refutable part at the
    /// part itself; a parameter always reports at the part.
    fn report_refutable(
        &mut self,
        pattern: &Pattern,
        ty: &Type,
        span: Span,
        site: BindingSite,
        unverified: bool,
    ) {
        let (reason, reason_span) = match self.refutable_part(pattern) {
            _ if unverified => (
                "the pattern is too large to verify that it matches every value".to_string(),
                pattern.span,
            ),
            Some(part) => {
                let reason_span = match (site, &part.kind) {
                    (BindingSite::Let, PatternKind::Constructor { .. }) => span,
                    _ => part.span,
                };
                (self.refutable_part_reason(part, ty), reason_span)
            }
            None => (self.refutable_type_reason(ty), pattern.span),
        };
        self.error(
            Code::InvalidPatternUse,
            format!(
                "refutable pattern in {}: {reason}; {}",
                site.place(),
                site.advice()
            ),
            reason_span,
        );
    }

    /// Refuse the range pattern `lo..hi` whose start is greater than its
    /// end: no value is in it.
    fn empty_range_pattern(&mut self, lo: &str, hi: &str, span: Span) {
        self.errors.push(
            Diagnostic::error(
                Code::InvalidPatternUse,
                span,
                format!(
                    "the range pattern `{lo}..{hi}` matches no value: its start is greater than its end"
                ),
            )
            .with_help(format!("write the smaller end first: `{hi}..{lo}`")),
        );
    }

    /// The part of a refutable `pattern` to name in a diagnostic: the
    /// first pattern in it, outermost first and left to right, whose own
    /// form can fail to match whatever its parts are. `None` when the
    /// pattern is irrefutable, or when only its parts together fail.
    fn refutable_part<'p>(&self, pattern: &'p Pattern) -> Option<&'p Pattern> {
        if pattern.irrefutable {
            return None;
        }
        let form_can_fail = match &pattern.kind {
            PatternKind::Wildcard
            | PatternKind::Ident(_)
            | PatternKind::Tuple(_)
            | PatternKind::Record { .. }
            | PatternKind::Or(_)
            | PatternKind::As { .. } => false,
            PatternKind::Constructor { .. } => self
                .pattern_constructor_enum(pattern)
                .is_none_or(|(_, info)| info.variants.len() != 1),
            // `[..rest]` takes a list of any length.
            PatternKind::List(elems, rest) => !(elems.is_empty() && rest.is_some()),
            PatternKind::Int(_)
            | PatternKind::Float(_)
            | PatternKind::Bool(_)
            | PatternKind::StringLit(..)
            | PatternKind::Range(..)
            | PatternKind::FloatRange(..)
            | PatternKind::Map(..)
            | PatternKind::Pin(..) => true,
        };
        if form_can_fail {
            return Some(pattern);
        }
        let mut part = None;
        pattern.any_child(|p| {
            part = self.refutable_part(p);
            part.is_some()
        });
        part
    }

    /// Why `part`, the refutable part of a pattern bound against `ty`,
    /// can fail to match.
    fn refutable_part_reason(&self, part: &Pattern, ty: &Type) -> String {
        match &part.kind {
            PatternKind::Constructor { name, .. } => match self.pattern_constructor_enum(part) {
                Some((enum_ref, info)) => format!(
                    "constructor '{}' is only one of {} variants of enum '{}'",
                    self.written_variant(enum_ref, *name),
                    info.variants.len(),
                    self.show_type(&Type::Generic(enum_ref, Vec::new()))
                ),
                None => self.refutable_type_reason(ty),
            },
            PatternKind::List(..) => "list patterns can fail to match".to_string(),
            PatternKind::Int(_) => {
                "integer literal patterns test a runtime value and can fail to match".to_string()
            }
            PatternKind::Float(_) => {
                "float literal patterns test a runtime value and can fail to match".to_string()
            }
            PatternKind::Bool(_) => {
                "boolean literal patterns test a runtime value and can fail to match".to_string()
            }
            PatternKind::StringLit(..) => {
                "string literal patterns test a runtime value and can fail to match".to_string()
            }
            PatternKind::Range(..) | PatternKind::FloatRange(..) => {
                "range patterns test a runtime value and can fail to match".to_string()
            }
            PatternKind::Pin(..) => {
                "pin patterns test a runtime value and can fail to match".to_string()
            }
            PatternKind::Map(..) => {
                "map patterns test a runtime value and can fail to match".to_string()
            }
            // The own shape of these always matches; only their parts can
            // fail, and `refutable_part` names the part.
            PatternKind::Wildcard
            | PatternKind::Ident(_)
            | PatternKind::Tuple(_)
            | PatternKind::Record { .. }
            | PatternKind::Or(_)
            | PatternKind::As { .. } => self.refutable_type_reason(ty),
        }
    }

    /// The reason given when no single part of a refutable pattern can be
    /// named.
    fn refutable_type_reason(&self, ty: &Type) -> String {
        format!(
            "the pattern does not match every value of type '{}'",
            self.show_type(&self.apply(ty))
        )
    }

    // ── Pattern type binding ────────────────────────────────────────

    /// Duplicate bindings within a single conjunctive
    /// pattern scope (tuple elements, constructor args, record fields,
    /// list elements, fn param list) are errors, for soundness: they
    /// would silently shadow each other (`let (a, a) = (1, 2)` binding
    /// `a = 2` at runtime, `fn f(a: Int, a: Int)`, `match (1, 2) {
    /// (x, x) -> x }`). Walk the pattern once before type
    /// binding and emit a diagnostic for every duplicate.
    ///
    /// Or-patterns (`p1 | p2`) are intentionally exempted: the same name
    /// appearing in both alternatives is how `|` works. We descend into
    /// each alternative with a fresh duplicate map so a name may appear
    /// once per alternative, then merge the union of binder sets back up
    /// into the outer conjunctive scope (all alternatives must bind the
    /// same set of vars — that invariant is enforced separately in the
    /// `Or` arm of `type_pattern_form`).
    ///
    /// A fn's parameter list is one such scope: all binders across every
    /// param pattern must be unique (`fn f(a: Int, a: Int)`), so its
    /// patterns are walked with one `seen`.
    pub(in crate::typechecker) fn check_duplicate_bindings<'p>(
        &mut self,
        patterns: impl IntoIterator<Item = &'p Pattern>,
    ) {
        let mut seen: HashMap<Symbol, Span> = HashMap::new();
        let mut dups: Vec<(Symbol, Span)> = Vec::new();
        for pattern in patterns {
            Self::collect_pattern_binders_into(pattern, &mut seen, &mut |name, dup_span| {
                dups.push((name, dup_span));
            });
        }
        for (name, dup_span) in dups {
            self.error(
                Code::DuplicateBinding,
                format!("duplicate binding '{}' in pattern", resolve(name)),
                dup_span,
            );
        }
    }

    /// Walk `pattern` in conjunctive-scope order, accumulating binder
    /// symbols into `seen`. When a name is seen twice in the same
    /// conjunctive scope, call `on_dup` with the name and the span of the
    /// second occurrence. Or-patterns open a sub-scope per alternative:
    /// each alternative is walked with a cloned `seen` (so duplicates
    /// inside an alternative are still caught), and the union of binders
    /// from all alternatives is merged back into the caller's `seen`
    /// (since any of them would bind that name at runtime).
    fn collect_pattern_binders_into(
        pattern: &Pattern,
        seen: &mut HashMap<Symbol, Span>,
        on_dup: &mut dyn FnMut(Symbol, Span),
    ) {
        match &pattern.kind {
            PatternKind::Ident(name) => {
                if seen.contains_key(name) {
                    on_dup(*name, pattern.span);
                } else {
                    seen.insert(*name, pattern.span);
                }
            }
            PatternKind::Record { fields, .. } => {
                for (field_name, _, sub_pat) in fields {
                    match sub_pat {
                        Some(sp) => {
                            Self::collect_pattern_binders_into(sp, seen, on_dup);
                        }
                        None => {
                            // Shorthand `{ x }` binds `x` itself.
                            if seen.contains_key(field_name) {
                                on_dup(*field_name, pattern.span);
                            } else {
                                seen.insert(*field_name, pattern.span);
                            }
                        }
                    }
                }
            }
            PatternKind::Or(alts) => {
                // Each alternative is its own conjunctive scope (so a
                // duplicate inside a single alternative still fires), but
                // all alternatives at runtime bind the same name into the
                // outer scope — so the union of each alternative's binders
                // merges into `seen` before we continue. The or-pattern-
                // validation logic elsewhere guarantees the alternatives
                // bind the same set of names when well-formed, but we do
                // not rely on that here — we take the union defensively.
                let mut union_binders: HashMap<Symbol, Span> = HashMap::new();
                for alt in alts {
                    let mut alt_seen = seen.clone();
                    Self::collect_pattern_binders_into(alt, &mut alt_seen, on_dup);
                    // Take only the names added by this alternative.
                    for (name, sp) in alt_seen.iter() {
                        if !seen.contains_key(name) {
                            union_binders.entry(*name).or_insert(*sp);
                        }
                    }
                }
                for (name, sp) in union_binders {
                    seen.insert(name, sp);
                }
            }
            PatternKind::As {
                pattern,
                name,
                name_span,
            } => {
                Self::collect_pattern_binders_into(pattern, seen, on_dup);
                if seen.contains_key(name) {
                    on_dup(*name, *name_span);
                } else {
                    seen.insert(*name, *name_span);
                }
            }
            _ => pattern.for_each_child(|p| Self::collect_pattern_binders_into(p, seen, on_dup)),
        }
    }

    /// Bind the names `pattern` binds to the error type: its head names
    /// something the resolver reported, so nothing is known of its parts.
    fn bind_unresolved(&mut self, pattern: &Pattern, env: &mut TypeEnv) {
        for name in pattern.binder_names() {
            env.define(name, Scheme::mono(Type::Error));
        }
    }

    /// The variant the constructor pattern `pattern` names: the one the
    /// resolver resolved it to.
    fn ctor_target(&self, pattern: &Pattern) -> CtorTarget {
        let PatternKind::Constructor { name, .. } = &pattern.kind else {
            return CtorTarget::Unknown;
        };
        if pattern.res == Some(crate::defs::Res::Error) || self.names_rejected(pattern.res, *name) {
            return CtorTarget::Silent;
        }
        let enum_name = self.res_variant_enum(pattern.res);
        match enum_name.and_then(|e| self.tables.enums.get(&e).map(|info| (e, info))) {
            Some((e, info)) if info.variants.iter().any(|v| v.name == *name) => {
                CtorTarget::Enum(e, info.clone())
            }
            _ => CtorTarget::Unknown,
        }
    }

    /// `check_pattern` for a pattern and, through itself, the patterns
    /// inside it. What it returns for a pattern that matches every value
    /// is `Pat::Wild`, whatever the pattern's form: that is its mark.
    fn type_pattern(
        &mut self,
        pattern: &mut Pattern,
        expected: &Type,
        env: &mut TypeEnv,
        cx: &mut PatternCx,
    ) -> Pat {
        let pat = self.type_pattern_form(pattern, expected, env, cx);
        pattern.irrefutable = matches!(pat, Pat::Wild);
        pat
    }

    /// Refuse the record pattern at `span`, which leaves the fields
    /// `left_out` of `record` out and has no `..` (`empty`: it names no
    /// field at all).
    fn refuse_left_out(&mut self, record: TypeRef, left_out: &[Symbol], empty: bool, span: Span) {
        const SHOWN: usize = 3;
        if left_out.is_empty() {
            return;
        }
        let record = self.show_type(&Type::Generic(record, Vec::new()));
        let mut names: Vec<String> = (left_out.iter().take(SHOWN))
            .map(|name| format!("`{name}`"))
            .collect();
        if left_out.len() > SHOWN {
            names.push(format!("{} more", left_out.len() - SHOWN));
        }
        let last = names.pop().unwrap_or_default();
        let names = match names.is_empty() {
            true => last,
            false => format!("{} and {last}", names.join(", ")),
        };
        let many = left_out.len();
        let message = match empty {
            true => format!("this pattern names no field of `{record}`, which has {names}"),
            false => format!(
                "`{record}` has the {} {names} too",
                plural(many, "field", "fields")
            ),
        };
        let help = match empty {
            true => format!("write `{record} {{ .. }}` for any `{record}`"),
            false => format!(
                "write {}, or `..` behind the last field for the rest",
                plural(many, "it", "them")
            ),
        };
        self.error_help(Code::MissingField, (message, Some(help)), span);
    }

    /// The pattern of the constructor `id` with the patterns `args` of
    /// its fields.
    fn ctor_pat(&self, id: CtorId, args: Vec<Pat>) -> Pat {
        if args.iter().all(|arg| matches!(arg, Pat::Wild)) && self.stands_alone(&id) {
            Pat::Wild
        } else {
            Pat::Ctor(id, args)
        }
    }

    /// The or-pattern of the alternatives `alts`. Whether they cover the
    /// type between them is the one question of a pattern that needs a
    /// search; the searches of one pattern share a bound (`cx.cells`).
    fn or_pat(&self, alts: Vec<Pat>, cx: &mut PatternCx) -> Pat {
        if alts.iter().any(|alt| matches!(alt, Pat::Wild)) {
            return Pat::Wild;
        }
        let rows: Vec<&Pat> = alts.iter().collect();
        match self.cover_together(&rows, &mut cx.cells) {
            Ok(true) => Pat::Wild,
            Ok(false) => Pat::Or(alts),
            // A search that gave up shows nothing: the pattern keeps its
            // test.
            Err(Unverified) => {
                cx.unverified = true;
                Pat::Or(alts)
            }
        }
    }

    /// `ty` with the variables at its head replaced by what they stand
    /// for; its parts are left as they are.
    pub(in crate::typechecker) fn head<'t>(&'t self, mut ty: &'t Type) -> &'t Type {
        while let Type::Var(v) = ty
            && let Some(Some(bound)) = self.tables.vars.subst.get(*v)
        {
            ty = bound;
        }
        ty
    }

    /// `type_pattern` without the mark.
    fn type_pattern_form(
        &mut self,
        pattern: &mut Pattern,
        expected: &Type,
        env: &mut TypeEnv,
        cx: &mut PatternCx,
    ) -> Pat {
        let span = cx.span;
        let pattern_span = pattern.span;
        let res = pattern.res;
        match &mut pattern.kind {
            PatternKind::Wildcard => Pat::Wild,
            PatternKind::Ident(name) => {
                if let Type::Var(v) = self.apply(expected)
                    && !self.met_never_class(v)
                {
                    self.open_bindings.push(v);
                }
                self.note_binder(pattern_span, expected);
                env.define(*name, Scheme::mono(expected.clone()));
                Pat::Wild
            }
            PatternKind::Int(n) => {
                self.unify_pattern(&Type::Int, expected, pattern_span);
                Pat::IntRange(*n, *n)
            }
            PatternKind::Float(x) => {
                self.unify_pattern(&Type::Float, expected, pattern_span);
                let key = float_key(*x);
                Pat::FloatRange(key, key)
            }
            PatternKind::Bool(b) => {
                self.unify_pattern(&Type::Bool, expected, pattern_span);
                Pat::Ctor(CtorId::Bool(*b), Vec::new())
            }
            PatternKind::StringLit(text) => {
                self.unify_pattern(&Type::String, expected, pattern_span);
                Pat::Str(text.clone())
            }
            PatternKind::Range(lo, hi) => {
                self.unify_pattern(&Type::Int, expected, pattern_span);
                if lo > hi {
                    self.empty_range_pattern(&lo.to_string(), &hi.to_string(), pattern_span);
                }
                if (*lo, *hi) == (i64::MIN, i64::MAX) {
                    Pat::Wild
                } else {
                    Pat::IntRange(*lo, *hi)
                }
            }
            PatternKind::FloatRange(lo, hi) => {
                self.unify_pattern(&Type::Float, expected, pattern_span);
                if lo > hi {
                    let shown = |n: f64| {
                        crate::value::Float::new(n).map_or_else(|| n.to_string(), |n| n.to_string())
                    };
                    self.empty_range_pattern(&shown(*lo), &shown(*hi), pattern_span);
                }
                Pat::FloatRange(float_key(*lo), float_key(*hi))
            }
            PatternKind::Tuple(pats) => {
                // `()` is the unit pattern: the type of the empty tuple
                // is `Type::Unit`.
                if pats.is_empty() {
                    self.unify_pattern(&Type::Unit, expected, pattern_span);
                    return Pat::Wild;
                }
                // A value known to be a tuple of that many elements gives
                // their types as they are (no variable for each, and no
                // walk through the whole type for each level of a deep
                // pattern).
                let elem_types: Vec<Type> = match self.head(expected) {
                    Type::Container(Container::Tuple(elems)) if elems.len() == pats.len() => {
                        elems.clone()
                    }
                    _ => {
                        let fresh: Vec<Type> = pats.iter().map(|_| self.fresh_var()).collect();
                        self.unify_pattern(
                            &Type::Container(Container::Tuple(fresh.clone())),
                            expected,
                            pattern_span,
                        );
                        fresh
                    }
                };
                let subs = pats
                    .iter_mut()
                    .zip(&elem_types)
                    .map(|(p, t)| self.type_pattern(p, t, env, cx))
                    .collect();
                self.ctor_pat(CtorId::Tuple, subs)
            }
            PatternKind::Constructor {
                qualifier, name, ..
            } => {
                // A prelude variant's name, bare: see
                // `TypeChecker::prelude_variant_uses`.
                if qualifier.is_empty()
                    && crate::builtins::registry::is_prelude_variant(&crate::intern::resolve(*name))
                {
                    self.prelude_variant_uses.push((pattern_span, *name, None));
                }
                self.type_constructor_pattern(pattern, expected, env, cx)
            }
            PatternKind::List(pats, rest) => {
                let elem_ty = match self.head(expected) {
                    Type::Container(Container::List(elem)) => (**elem).clone(),
                    _ => {
                        let elem_ty = self.fresh_var();
                        let list_ty = Type::Container(Container::List(Box::new(elem_ty.clone())));
                        self.unify_pattern(&list_ty, expected, pattern_span);
                        elem_ty
                    }
                };
                let elems: Vec<Pat> = pats
                    .iter_mut()
                    .map(|p| self.type_pattern(p, &elem_ty, env, cx))
                    .collect();
                // A list is `nil` or `cons`: `[a, b]` is
                // `cons(a, cons(b, nil))`, and `[a, ..rest]` is
                // `cons(a, rest)`.
                let tail = match rest {
                    Some(rest_pat) => {
                        let rest_ty = Type::Container(Container::List(Box::new(elem_ty)));
                        self.type_pattern(rest_pat, &rest_ty, env, cx)
                    }
                    None => Pat::nil(),
                };
                Pat::list(elems, tail)
            }
            PatternKind::Record {
                name,
                fields,
                has_rest,
                ..
            } => {
                let before = self.errors.len();
                // A field named twice (`Point { x: a, x: b }`): the
                // binder check sees only the shorthand `{ x, x }`.
                self.refuse_repeats(
                    fields.iter().map(|(field, at, _)| (*field, *at)),
                    Code::DuplicateRecordField,
                    "first written here",
                    |field| format!("duplicate field '{field}' in record pattern"),
                );
                if res == Some(crate::defs::Res::Error) {
                    self.bind_unresolved(pattern, env);
                    return Pat::Wild;
                }
                // The record type the pattern names, with its fields in
                // the order of the declaration.
                let declared = self.named_record(res, *name, pattern_span, true).map(
                    |(rec_ref, _, param_ids, fixed)| {
                        let args: Vec<Type> = (param_ids.iter().flatten())
                            .map(|_| self.fresh_var())
                            .collect();
                        let fields = self.instantiate_record_fields_with_args(rec_ref, &args);
                        // An alias's arguments (`BI { .. }` for `type BI = B(Int)`).
                        for (arg, fixed) in args.iter().zip(fixed.iter().flatten()) {
                            self.unify(arg, fixed, span);
                        }
                        let reported = self.errors.len();
                        let given = Type::Generic(rec_ref, args);
                        self.unify_pattern(&given, expected, pattern_span);
                        if self.errors.len() > reported {
                            self.misread_pattern(expected, &given, reported, pattern_span);
                        }
                        (rec_ref, fields, given)
                    },
                );
                if let Some((rec_ref, ..)) = &declared
                    && let Some(module) = self.opaque_outside(*rec_ref)
                {
                    let message = format!(
                        "cannot take a '{}' apart outside module '{module}': the type is opaque",
                        crate::typechecker::opaque::opaque_name(*rec_ref, module)
                    );
                    self.opaque_error(message, module, pattern_span);
                    self.bind_unresolved(pattern, env);
                    return Pat::Wild;
                }
                let field_types: HashMap<Symbol, &Type> = (declared.iter())
                    .flat_map(|(_, declared_fields, _)| declared_fields)
                    .map(|(name, ty)| (*name, ty))
                    .collect();
                // (Of a pattern with another error, a field it misspells
                // say, what it leaves out is not known.)
                if let Some((rec_ref, declared_fields, _)) = &declared
                    && !*has_rest
                    && self.errors.len() == before
                    && (fields.iter()).all(|(f, ..)| field_types.contains_key(f))
                {
                    let named: std::collections::HashSet<Symbol> =
                        fields.iter().map(|(f, ..)| *f).collect();
                    let left_out: Vec<Symbol> = (declared_fields.iter().map(|(n, _)| *n))
                        .filter(|n| !named.contains(n))
                        .collect();
                    self.refuse_left_out(*rec_ref, &left_out, fields.is_empty(), pattern_span);
                }
                let mut subs: Vec<(Symbol, Pat)> = Vec::with_capacity(fields.len());
                for (field_name, field_span, sub_pat) in fields.iter_mut() {
                    let field_ty = match &declared {
                        Some((_, declared_fields, given)) => match field_types.get(field_name) {
                            Some(ft) => (*ft).clone(),
                            None => {
                                self.unknown_field(
                                    given,
                                    *field_name,
                                    declared_fields,
                                    *field_span,
                                );
                                self.fresh_var()
                            }
                        },
                        None => self.fresh_var(),
                    };
                    let sub = match sub_pat {
                        Some(sp) => self.type_pattern(sp, &field_ty, env, cx),
                        None => {
                            // Shorthand `{ x }` binds `x`.
                            self.note_binder(*field_span, &field_ty);
                            env.define(*field_name, Scheme::mono(field_ty));
                            Pat::Wild
                        }
                    };
                    subs.push((*field_name, sub));
                }
                // The pattern names a record type, and what is matched
                // is of that type (the `unify` above says so). Where it
                // is not, the mismatch is reported and the pattern
                // covers nothing.
                let fits = match self.apply(expected) {
                    Type::Generic(n, _) => match &declared {
                        Some((rec_ref, ..)) => n == *rec_ref,
                        None => self.tables.records.contains_key(&n),
                    },
                    Type::Error | Type::Var(_) | Type::Never => true,
                    _ => false,
                };
                if !fits {
                    return Pat::Lit;
                }
                let (names, subs) = subs.into_iter().unzip();
                self.ctor_pat(CtorId::Record(names), subs)
            }
            PatternKind::Or(alts) => {
                // All alternatives bind the same names: an error points
                // at the alternative that binds others.
                if let Some((first, others)) = alts.split_first() {
                    let first_vars: BTreeSet<Symbol> = first.binder_names().into_iter().collect();
                    for (i, alt) in others.iter().enumerate() {
                        let alt_vars: BTreeSet<Symbol> = alt.binder_names().into_iter().collect();
                        if first_vars != alt_vars {
                            self.error(
                                Code::InvalidPatternUse,
                                format!(
                                    "or-pattern alternatives must bind the same variables; \
                                     first alternative binds {}, alternative {} binds {}",
                                    format_symbol_set(&first_vars),
                                    i + 2,
                                    format_symbol_set(&alt_vars)
                                ),
                                alt.span,
                            );
                        }
                    }
                }
                // Each alternative is checked in a frame of its own, and
                // every name must have one type in all of them
                // (`Left(x) | Right(x)` with an `Int` on one side and a
                // `String` on the other is rejected). The names of the
                // first alternative are the ones the or-pattern binds.
                let mut subs = Vec::with_capacity(alts.len());
                let mut bound: Option<Vec<(Symbol, Scheme)>> = None;
                for alt in alts.iter_mut() {
                    let alt_span = alt.span;
                    env.push();
                    subs.push(self.type_pattern(alt, expected, env, cx));
                    let names = env.pop();
                    let Some(first) = &bound else {
                        bound = Some(names);
                        continue;
                    };
                    for (name, first_scheme) in first {
                        let Some((_, scheme)) = names.iter().find(|(n, _)| n == name) else {
                            continue;
                        };
                        let a = self.apply(&first_scheme.ty);
                        let b = self.apply(&scheme.ty);
                        if self.unify_types(&a, &b).is_err() {
                            self.error(
                                Code::TypeMismatch,
                                format!(
                                    "or-pattern alternatives bind '{name}' to conflicting \
                                     types: {a} vs {b}"
                                ),
                                alt_span,
                            );
                        }
                    }
                }
                for (name, scheme) in bound.unwrap_or_default() {
                    env.define(name, scheme);
                }
                if pattern_span == cx.top {
                    cx.alternatives = Some(subs.clone());
                }
                self.or_pat(subs, cx)
            }
            PatternKind::Map(entries) => {
                // A map pattern's keys are string literals. A scrutinee
                // with another key type gets an error that says so.
                let val_ty = self.fresh_var();
                if let Type::Container(Container::Map(existing_key, _)) = self.apply(expected) {
                    let existing_key = self.apply(&existing_key);
                    if !matches!(existing_key, Type::String | Type::Var(_) | Type::Error) {
                        self.error(Code::InvalidPatternUse,
                            format!(
                                "map patterns currently only match string keys; your scrutinee has key type '{existing_key}'"
                            ),
                            span,
                        );
                    }
                }
                let map_ty = Type::Container(Container::Map(
                    Box::new(Type::String),
                    Box::new(val_ty.clone()),
                ));
                self.unify_pattern(&map_ty, expected, pattern_span);
                let val_ty = self.apply(&val_ty);
                // A key written twice: the pattern can never match, or
                // gives one value two names.
                let mut seen = std::collections::HashSet::new();
                for (key, key_span, _) in entries.iter() {
                    if !seen.insert(key) {
                        self.error(
                            Code::DuplicateRecordField,
                            format!("duplicate key {key:?} in map pattern"),
                            *key_span,
                        );
                    }
                }
                for (_key, _, pat) in entries.iter_mut() {
                    self.type_pattern(pat, &val_ty, env, cx);
                }
                // A key may be missing whatever the value patterns are.
                // Without keys (`#{}`, which the parser refuses) the
                // pattern takes every map: the match is not also called
                // non-exhaustive.
                match entries.is_empty() {
                    true => Pat::Wild,
                    false => Pat::Lit,
                }
            }
            PatternKind::Pin(name, _) => {
                // A pin binds nothing: it compares with the value a name
                // has outside the pattern. A name the pattern binds
                // itself (`(x, ^x)`) is not that name.
                if let Some(pinned_ty) = cx.pins.get(name).cloned().flatten() {
                    // A function or a type value is never compared: that
                    // is the one error, not also a mismatch with the
                    // scrutinee.
                    let resolved = self.apply(&pinned_ty);
                    let never_equal = match &resolved {
                        Type::Fun(..) => true,
                        Type::Generic(head, args) => {
                            head.is_builtin(crate::defs::TYPE_OF) && args.len() == 1
                        }
                        _ => false,
                    };
                    if never_equal {
                        let shown = self.show_type(&resolved);
                        let message =
                            format!("the pin '^{name}' requires a comparable type, got '{shown}'");
                        self.error(Code::UnsupportedOperation, message, pattern_span);
                        return Pat::Lit;
                    }
                    self.unify_pattern(&pinned_ty, expected, pattern_span);
                    // A pin compares as `==` does: the type has `Equal`.
                    self.want(
                        Pred::Trait {
                            tr: TraitKey::builtin("Equal"),
                            args: Vec::new(),
                            subject: pinned_ty,
                            asker: None,
                        },
                        Origin {
                            span: pattern_span,
                            callee: Some(*name),
                            op: Some(super::super::solve::PIN),
                            header: None,
                        },
                    );
                } else if res != Some(crate::defs::Res::Error) {
                    // (The resolver reported a name that resolves to
                    // nothing.)
                    let message = format!("undefined variable '{name}' in pin pattern");
                    self.error(Code::UndefinedVariable, message, pattern_span);
                }
                Pat::Lit
            }
            // The name is the whole value: what the pattern tests is the
            // inner pattern's test.
            PatternKind::As {
                pattern,
                name,
                name_span,
            } => {
                let pat = self.type_pattern(pattern, expected, env, cx);
                if let Type::Var(v) = self.apply(expected)
                    && !self.met_never_class(v)
                {
                    self.open_bindings.push(v);
                }
                self.note_binder(*name_span, expected);
                env.define(*name, Scheme::mono(expected.clone()));
                pat
            }
        }
    }

    /// For an editor (`TypeChecker::binders`): the name at `span` of a
    /// pattern binds a value of type `ty`.
    pub(in crate::typechecker) fn note_binder(&mut self, span: Span, ty: &Type) {
        if self.for_editor {
            self.binders.push((span, ty.clone()));
        }
    }

    /// `type_pattern_form` for a constructor pattern.
    fn type_constructor_pattern(
        &mut self,
        pattern: &mut Pattern,
        expected: &Type,
        env: &mut TypeEnv,
        cx: &mut PatternCx,
    ) -> Pat {
        let target = self.ctor_target(pattern);
        if matches!(target, CtorTarget::Silent) {
            self.bind_unresolved(pattern, env);
            return Pat::Wild;
        }
        let pattern_span = pattern.span;
        let res = pattern.res;
        if let CtorTarget::Enum(enum_ref, _) = &target
            && let Some(module) = self.opaque_outside(*enum_ref)
        {
            let message = format!(
                "cannot take a '{}' apart outside module '{module}': the type is opaque",
                crate::typechecker::opaque::opaque_name(*enum_ref, module)
            );
            self.opaque_error(message, module, pattern_span);
            self.bind_unresolved(pattern, env);
            return Pat::Wild;
        }
        let PatternKind::Constructor { name, args, .. } = &mut pattern.kind else {
            return Pat::Wild;
        };
        let name = *name;
        let CtorTarget::Enum(enum_ref, enum_info) = target else {
            // No variant of that name. A record type's name written as a
            // constructor gets the record syntax pointed out.
            if self.names_record(res, name) {
                self.error(Code::InvalidPatternUse,
                    format!(
                        "'{name}' is a record type; use record-pattern syntax `{name} {{ ... }}` instead of constructor-pattern syntax"
                    ),
                    pattern_span,
                );
            } else {
                self.error(
                    Code::UndefinedConstructor,
                    format!("undefined constructor '{name}' in pattern"),
                    pattern_span,
                );
            }
            for arg in args.iter_mut() {
                let tv = self.fresh_var();
                self.type_pattern(arg, &tv, env, cx);
            }
            return Pat::Wild;
        };
        let Some(index) = enum_info.variants.iter().position(|v| v.name == name) else {
            return Pat::Wild;
        };
        let field_types = &enum_info.variants[index].field_types;
        if args.len() != field_types.len() {
            let expected = field_types.len();
            self.error(
                Code::ArityMismatch,
                format!(
                    "constructor '{}' expects {} {}, but pattern has {}",
                    self.written_variant(enum_ref, name),
                    expected,
                    plural(expected, "field", "fields"),
                    args.len()
                ),
                pattern_span,
            );
        }
        // The value is of the enum, with the type arguments it already
        // has when it is known to be of it: `let Ok(x) = 42` is a type
        // error. A part an error left with no type is first what the
        // pattern's pins decide (`^ch` of `Received(^ch, Some(msg))`);
        // what they leave open has none, once the fields are typed.
        let mut untyped = Vec::new();
        let type_args: Vec<Type> = match self.head(expected) {
            Type::Generic(n, args) if *n == enum_ref && args.len() == enum_info.params.len() => {
                (args.clone().into_iter())
                    .map(|arg| match self.apply(&arg) {
                        Type::Error => {
                            let open = self.fresh_var();
                            untyped.push((open.clone(), arg));
                            open
                        }
                        _ => arg,
                    })
                    .collect()
            }
            _ => {
                let fresh: Vec<Type> = enum_info.params.iter().map(|_| self.fresh_var()).collect();
                let of_enum = Type::Generic(enum_ref, fresh.clone());
                match self.apply(expected) {
                    Type::Error => untyped.push((of_enum, expected.clone())),
                    _ => self.unify_pattern(&of_enum, expected, pattern_span),
                }
                fresh
            }
        };
        let params = (enum_info.param_var_ids.iter().copied())
            .zip(type_args)
            .collect();
        let subs = args
            .iter_mut()
            .enumerate()
            .map(|(i, arg)| {
                let field_ty = match field_types.get(i) {
                    Some(ft) => substitute_vars(ft, &params),
                    None => self.fresh_var(),
                };
                self.type_pattern(arg, &field_ty, env, cx)
            })
            .collect();
        for (open, error) in untyped {
            self.unify_pattern(&open, &error, pattern_span);
        }
        self.ctor_pat(CtorId::Variant(enum_ref, index), subs)
    }
}
