//! Which values a set of patterns matches: the matrix algorithm of
//! "Warnings for pattern matching" (Maranget, JFP 2007).
//!
//! The pattern checker (`infer/pattern.rs`) lowers every pattern to a
//! [`Pat`]. Two questions are asked of the lowered patterns, and both are
//! the one question [`Search::covers`] answers: a `match` is exhaustive
//! when its unguarded arms cover every value, and a pattern is irrefutable
//! when it does so alone.

use super::inference::plural;
use super::*;

/// A pattern as the search sees it: what it tests, without names, spans
/// or types.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Pat {
    /// Matches every value: `_` or a name.
    Wild,
    /// A constructor applied to the patterns of its fields.
    Ctor(CtorId, Vec<Pat>),
    /// Matches what any of the alternatives matches.
    Or(Vec<Pat>),
    /// A test whose values are not recorded: a pin, a map pattern.
    Lit,
    /// An integer from the first to the second, both included. A literal
    /// `n` is `n..n`.
    IntRange(i64, i64),
    /// A string literal. No set of them covers `String`: only which
    /// arms they leave nothing to is asked of them.
    Str(String),
    /// The floats from the first to the second, both included, by their
    /// [`float_key`]s: a literal `x` is `x..x`. As for strings, no set
    /// of them covers `Float`.
    FloatRange(i64, i64),
}

/// A float as an integer of the same order, so that float ranges are
/// cut as integer ranges are: `-0.0` is `0.0`, as `==` says.
pub(super) fn float_key(x: f64) -> i64 {
    let x = if x == 0.0 { 0.0 } else { x };
    let bits = x.to_bits() as i64;
    if bits < 0 { bits ^ i64::MAX } else { bits }
}

impl Pat {
    /// The list pattern with the patterns `elems` for its first elements
    /// and `tail` for the list of the others.
    pub(super) fn list(elems: Vec<Pat>, tail: Pat) -> Pat {
        // A pattern nested deeper than the search goes is not built: it
        // is one test, which is what a list pattern with elements is.
        if elems.len() > MAX_DEPTH {
            return Pat::Lit;
        }
        elems
            .into_iter()
            .rev()
            .fold(tail, |tail, elem| Pat::Ctor(CtorId::Cons, vec![elem, tail]))
    }

    /// The pattern of the empty list.
    pub(super) fn nil() -> Pat {
        Pat::Ctor(CtorId::Nil, Vec::new())
    }
}

/// A constructor of a pattern.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum CtorId {
    /// The one constructor of a tuple type; of `()` with no fields.
    Tuple,
    /// The one constructor of a record type, with the names of the
    /// fields the pattern gives, in that order. Patterns
    /// of one column may name different fields; a field a pattern leaves
    /// out takes any value.
    Record(Vec<Symbol>),
    /// A variant of the enum, by its position in the declaration.
    Variant(TypeRef, usize),
    /// `true` or `false`.
    Bool(bool),
    /// The empty list.
    Nil,
    /// A list with a first element and the list of the others.
    Cons,
}

/// A value no row matches, as far as the search tells values apart.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Witness {
    /// Any value: nothing more had to be said of it.
    Any,
    /// A value built with the constructor, of these fields.
    Ctor(CtorId, Vec<Witness>),
    /// The integer.
    Int(i64),
}

impl Witness {
    /// Whether the value is told apart from others of its type: a tuple
    /// or a record of parts nothing is said of is any value of its type.
    fn says_something(&self) -> bool {
        match self {
            Witness::Any => false,
            Witness::Int(_) => true,
            Witness::Ctor(CtorId::Tuple | CtorId::Record(_), fields) => {
                fields.iter().any(Witness::says_something)
            }
            Witness::Ctor(..) => true,
        }
    }
}

/// The search gave up at one of its bounds: nothing was shown either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unverified;

/// How many patterns one search may look at, over all the matrices it
/// builds: about a second of work in a debug build, a tenth of that in a
/// release build. A match of tens of thousands of arms stays far under
/// it; the bound stops a pattern set that would take exponential time.
const MAX_CELLS: usize = 32_000_000;

/// How deep one search may recurse: about one level for every
/// constructor on a path through a pattern.
const MAX_DEPTH: usize = 1_000;

static WILD: Pat = Pat::Wild;

/// A row of the matrix: one pattern for each column.
type Row<'p> = Vec<&'p Pat>;

/// The variants of an enum the search counts: a variant declared a
/// second time under a name (an error of the declaration) is none of its
/// own, since no pattern can name it.
fn distinct_variants(info: &EnumInfo) -> impl Iterator<Item = (usize, &VariantInfo)> {
    let mut seen = std::collections::HashSet::new();
    info.variants
        .iter()
        .enumerate()
        .filter(move |(_, variant)| seen.insert(variant.name))
}

/// One run of the matrix algorithm.
struct Search<'a> {
    enums: &'a HashMap<TypeRef, EnumInfo>,
    /// The patterns looked at so far.
    cells: usize,
}

impl<'a> Search<'a> {
    fn new(enums: &'a HashMap<TypeRef, EnumInfo>, cells: usize) -> Self {
        Search { enums, cells }
    }

    /// Whether the rows together match every row of `width` values. The
    /// rows have that width.
    fn covers(
        &mut self,
        rows: Vec<Row<'_>>,
        width: usize,
        depth: usize,
    ) -> Result<bool, Unverified> {
        Ok(self.uncovered(rows, width, depth)?.is_none())
    }

    /// A row of `width` values that none of the rows matches, or `None`
    /// when the rows together match every one. The rows have that
    /// width. This is the one search: `covers` asks it whether there is
    /// such a row, a diagnostic shows the row.
    fn uncovered<'p>(
        &mut self,
        mut rows: Vec<Row<'p>>,
        width: usize,
        depth: usize,
    ) -> Result<Option<Vec<Witness>>, Unverified> {
        // A row with a test that covers nothing takes part in no answer.
        rows.retain(|row| !row.iter().any(|pat| covers_nothing(pat)));
        if rows.is_empty() {
            return Ok(Some(vec![Witness::Any; width]));
        }
        if width == 0 {
            return Ok(None);
        }
        self.cells += rows.len() * width;
        if self.cells > MAX_CELLS || depth > MAX_DEPTH {
            return Err(Unverified);
        }
        // A row that takes every value answers alone.
        if rows
            .iter()
            .any(|row| row.iter().all(|pat| matches!(pat, Pat::Wild)))
        {
            return Ok(None);
        }
        // The column to split the values by: the first one the first row
        // tests. That row has to be looked at in any case, and rows
        // written to be read together (`(true, _, true)`,
        // `(true, _, false)`) are decided together, where splitting by
        // the columns from left to right would look at every combination
        // of the columns between them.
        let column = rows[0]
            .iter()
            .position(|pat| !matches!(pat, Pat::Wild))
            .unwrap_or(0);
        if column != 0 {
            for row in &mut rows {
                row.swap(0, column);
            }
        }

        let mut expanded: Vec<Row<'p>> = Vec::with_capacity(rows.len());
        for row in rows {
            expand_or(row, &mut expanded);
        }
        expanded.retain(|row| !covers_nothing(row[0]));
        // What the column tests: constructors, or integers.
        let firsts = || expanded.iter().map(|row| row[0]);
        let head = firsts()
            .find(|p| matches!(p, Pat::Ctor(..)))
            .or_else(|| firsts().find(|p| matches!(p, Pat::IntRange(..))));
        // Of a value the rows left do not test, nothing is said.
        let untested = |search: &mut Self| {
            let rest = search.uncovered(default_rows(&expanded), width - 1, depth + 1)?;
            Ok(rest.map(|rest| with_first(Witness::Any, rest)))
        };
        let found = match head {
            Some(Pat::Ctor(id, _)) => match self.signature(id, &expanded) {
                None => untested(self)?,
                Some(signature) => {
                    // The matrices shown to be covered. Two constructors
                    // often leave the same rows (those of an or-pattern
                    // that names both, and the rows that do not test the
                    // column): the rows are looked at once.
                    let mut covered: Vec<Vec<Row<'p>>> = Vec::new();
                    let mut found = None;
                    for (ctor, arity) in &signature {
                        let rows = specialize(&expanded, ctor, *arity);
                        if covered.iter().any(|done| same_rows(done, &rows)) {
                            continue;
                        }
                        let fields = self.uncovered(rows.clone(), arity + width - 1, depth + 1)?;
                        if let Some(mut fields) = fields {
                            let rest = fields.split_off(*arity);
                            found = Some(with_first(Witness::Ctor(ctor.clone(), fields), rest));
                            break;
                        }
                        covered.push(rows);
                    }
                    found
                }
            },
            Some(Pat::IntRange(..)) => self.uncovered_int_column(&expanded, width, depth)?,
            // No row tests the column after all (an or-pattern with an
            // alternative that takes every value).
            _ => untested(self)?,
        };
        Ok(found.map(|mut row| {
            row.swap(0, column);
            row
        }))
    }

    /// Whether some row of values that `q` matches is matched by none of
    /// `rows`: whether an arm of the pattern `q` after arms of the
    /// patterns `rows` ever matches. The rows and `q` have one width. A
    /// test whose values are not recorded (a pin, a map pattern) is
    /// taken to match values no other such test does: an arm is said
    /// to be covered only when it is.
    fn useful<'p>(
        &mut self,
        mut rows: Vec<Row<'p>>,
        mut q: Row<'p>,
        depth: usize,
    ) -> Result<bool, Unverified> {
        // A row with a test that may match nothing does not cover.
        rows.retain(|row| !row.iter().any(|pat| takes_nothing(pat)));
        if q.iter()
            .any(|pat| !matches!(pat, Pat::Lit) && takes_nothing(pat))
        {
            return Ok(false);
        }
        self.cells += (rows.len() + 1) * q.len();
        if self.cells > MAX_CELLS || depth > MAX_DEPTH {
            return Err(Unverified);
        }
        // Where `q` tests nothing, the question is whether the rows
        // leave a value out.
        let Some(column) = q.iter().position(|pat| !matches!(pat, Pat::Wild)) else {
            return Ok(self.uncovered(rows, q.len(), depth)?.is_some());
        };
        if column != 0 {
            q.swap(0, column);
            for row in &mut rows {
                row.swap(0, column);
            }
        }
        let mut expanded: Vec<Row<'p>> = Vec::with_capacity(rows.len());
        for row in rows {
            expand_or(row, &mut expanded);
        }
        expanded.retain(|row| !takes_nothing(row[0]));
        match q[0] {
            Pat::Or(alts) => {
                for alt in alts {
                    let mut one = q.clone();
                    one[0] = alt;
                    if self.useful(expanded.clone(), one, depth + 1)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            // Only the rows that do not test the column take its values.
            Pat::Lit | Pat::Wild => {
                self.useful(default_rows(&expanded), q[1..].to_vec(), depth + 1)
            }
            Pat::Ctor(id, args) => {
                let (ctor, arity) = match id {
                    CtorId::Record(_) | CtorId::Tuple => {
                        let mut column: Vec<Row<'p>> = vec![q.clone()];
                        column.extend(expanded.iter().cloned());
                        self.signature(id, &column)
                            .and_then(|mut signature| signature.pop())
                            .unwrap_or((id.clone(), args.len()))
                    }
                    CtorId::Variant(enum_ty, index) => {
                        let fields = self
                            .enums
                            .get(enum_ty)
                            .and_then(|info| info.variants.get(*index))
                            .map_or(args.len(), |variant| variant.field_types.len());
                        (id.clone(), fields)
                    }
                    _ => (id.clone(), args.len()),
                };
                let rows = specialize(&expanded, &ctor, arity);
                let Some(q) = specialize(&[q], &ctor, arity).pop() else {
                    return Ok(false);
                };
                self.useful(rows, q, depth + 1)
            }
            // Only the rows of that string, and those that do not test the
            // column, take it.
            Pat::Str(text) => {
                let kept = (expanded.iter())
                    .filter(|row| match row[0] {
                        Pat::Wild => true,
                        Pat::Str(other) => other == text,
                        _ => false,
                    })
                    .map(|row| row[1..].to_vec())
                    .collect();
                self.useful(kept, q[1..].to_vec(), depth + 1)
            }
            Pat::IntRange(lo, hi) => {
                self.useful_in_range(&expanded, &q, (*lo, *hi), int_range, depth)
            }
            Pat::FloatRange(lo, hi) => {
                self.useful_in_range(&expanded, &q, (*lo, *hi), float_range, depth)
            }
        }
    }

    /// `useful` where `q` tests its first column for the integers `lo..hi`
    /// (or the floats of those keys): `range` reads such a test of a row.
    /// The ranges of the rows cut `lo..hi` into intervals no range
    /// divides, and each is a question of the other columns.
    fn useful_in_range<'p>(
        &mut self,
        rows: &[Row<'p>],
        q: &Row<'p>,
        (lo, hi): (i64, i64),
        range: fn(&Pat) -> Option<(i64, i64)>,
        depth: usize,
    ) -> Result<bool, Unverified> {
        let (lo, hi) = (i128::from(lo), i128::from(hi));
        let wide = |row: &Row<'p>| range(row[0]).map(|(a, b)| (i128::from(a), i128::from(b)));
        // With no other column, `q` is covered when a row takes every
        // value or the rows' ranges leave no gap in `lo..hi`: one sort,
        // not a pass over the rows for each interval.
        if q.len() == 1 {
            if rows.iter().any(|row| matches!(row[0], Pat::Wild)) {
                return Ok(false);
            }
            let mut ranges: Vec<(i128, i128)> = rows.iter().filter_map(wide).collect();
            ranges.sort_unstable();
            let mut next = lo;
            for (a, b) in ranges {
                if a > next {
                    break;
                }
                next = next.max(b + 1);
            }
            return Ok(next <= hi);
        }
        let mut cuts = vec![lo, hi + 1];
        for (a, b) in rows.iter().filter_map(wide) {
            for cut in [a, b + 1] {
                if lo < cut && cut <= hi {
                    cuts.push(cut);
                }
            }
        }
        cuts.sort_unstable();
        cuts.dedup();
        for w in cuts.windows(2) {
            let (from, to) = (w[0], w[1] - 1);
            // (Each interval looks at every row: that is counted, so that
            // many overlapping ranges stop at the search's bound.)
            self.cells += rows.len();
            if self.cells > MAX_CELLS {
                return Err(Unverified);
            }
            let kept = rows
                .iter()
                .filter(|row| match row[0] {
                    Pat::Wild => true,
                    _ => wide(row).is_some_and(|(a, b)| a <= from && to <= b),
                })
                .map(|row| row[1..].to_vec())
                .collect();
            if self.useful(kept, q[1..].to_vec(), depth + 1)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Every constructor of the type `id` is a constructor of, with its
    /// number of fields. `None` when the type is not known.
    fn signature(&self, id: &CtorId, rows: &[Row<'_>]) -> Option<Vec<(CtorId, usize)>> {
        Some(match id {
            CtorId::Tuple => {
                let arity = rows
                    .iter()
                    .filter_map(|row| match row[0] {
                        Pat::Ctor(CtorId::Tuple, args) => Some(args.len()),
                        _ => None,
                    })
                    .max()
                    .unwrap_or(0);
                vec![(CtorId::Tuple, arity)]
            }
            CtorId::Record(_) => {
                // The fields any row of the column names.
                let mut names: Vec<Symbol> = Vec::new();
                for row in rows {
                    if let Pat::Ctor(CtorId::Record(row_names), _) = row[0] {
                        for name in row_names {
                            if !names.contains(name) {
                                names.push(*name);
                            }
                        }
                    }
                }
                let arity = names.len();
                vec![(CtorId::Record(names), arity)]
            }
            CtorId::Variant(enum_ty, _) => distinct_variants(self.enums.get(enum_ty)?)
                .map(|(i, variant)| (CtorId::Variant(*enum_ty, i), variant.field_types.len()))
                .collect(),
            CtorId::Bool(_) => vec![(CtorId::Bool(true), 0), (CtorId::Bool(false), 0)],
            CtorId::Nil | CtorId::Cons => vec![(CtorId::Nil, 0), (CtorId::Cons, 2)],
        })
    }

    /// `uncovered` for rows whose first column tests integers. The
    /// ranges cut the integers into intervals no range divides. An
    /// interval no range holds is covered by the rows that do not test
    /// the column only, and they are rows of every other interval too:
    /// with such a gap they decide alone. Without one, every interval
    /// must be covered by the rows whose range holds it and those rows.
    fn uncovered_int_column<'p>(
        &mut self,
        rows: &[Row<'p>],
        width: usize,
        depth: usize,
    ) -> Result<Option<Vec<Witness>>, Unverified> {
        let end = i128::from(i64::MAX) + 1;
        let mut ranges: Vec<(i128, i128)> = rows
            .iter()
            .filter_map(|row| match row[0] {
                Pat::IntRange(lo, hi) if lo <= hi => Some((i128::from(*lo), i128::from(*hi))),
                _ => None,
            })
            .collect();
        ranges.sort_unstable();
        // The first integer not known to be in a range.
        let mut next = i128::from(i64::MIN);
        for (lo, hi) in &ranges {
            if *lo > next {
                break;
            }
            next = next.max(hi + 1);
        }
        if next < end {
            let rest = self.uncovered(default_rows(rows), width - 1, depth + 1)?;
            return Ok(rest.map(|rest| with_first(Witness::Int(outside(&ranges)), rest)));
        }
        let mut cuts: Vec<i128> = ranges.iter().flat_map(|(lo, hi)| [*lo, hi + 1]).collect();
        cuts.sort_unstable();
        cuts.dedup();
        let intervals: Vec<(i128, i128)> = cuts.windows(2).map(|w| (w[0], w[1] - 1)).collect();
        let holds = |row: &Row<'p>, from: i128, to: i128| match row[0] {
            Pat::IntRange(lo, hi) => i128::from(*lo) <= from && to <= i128::from(*hi),
            _ => false,
        };
        for (from, to) in intervals {
            let kept = rows
                .iter()
                .filter(|row| matches!(row[0], Pat::Wild) || holds(row, from, to))
                .map(|row| row[1..].to_vec())
                .collect();
            if let Some(rest) = self.uncovered(kept, width - 1, depth + 1)? {
                // The integer of the interval nearest to zero.
                let shown = 0.clamp(from, to) as i64;
                return Ok(Some(with_first(Witness::Int(shown), rest)));
            }
        }
        Ok(None)
    }
}

/// `first` and then `rest`.
fn with_first(first: Witness, rest: Vec<Witness>) -> Vec<Witness> {
    let mut row = Vec::with_capacity(rest.len() + 1);
    row.push(first);
    row.extend(rest);
    row
}

/// An integer in none of the `ranges` (sorted, and leaving one out): the
/// one nearest to zero, a positive one before a negative one.
fn outside(ranges: &[(i128, i128)]) -> i64 {
    let mut up: i128 = 0;
    for (lo, hi) in ranges {
        if *lo <= up && up <= *hi {
            up = hi + 1;
        }
    }
    if let Ok(up) = i64::try_from(up) {
        return up;
    }
    let mut down: i128 = -1;
    for (lo, hi) in ranges.iter().rev() {
        if *lo <= down && down <= *hi {
            down = lo - 1;
        }
    }
    down as i64
}

/// Whether `pat` matches no value that could be counted on to cover
/// its type: a test whose values are not recorded, a string or float
/// test, an integer range without an integer, an or-pattern without
/// alternatives.
/// The guard of `arm` when it is the literal `true` or `false`.
pub(super) fn guard_literal(arm: &MatchArm) -> Option<bool> {
    match arm.guard.as_deref()?.kind {
        ExprKind::Bool(holds) => Some(holds),
        _ => None,
    }
}

fn covers_nothing(pat: &Pat) -> bool {
    match pat {
        Pat::Lit | Pat::Str(_) | Pat::FloatRange(..) => true,
        _ => takes_nothing(pat),
    }
}

/// Whether `pat` matches no value an arm after it could be shown to
/// leave to it: a test whose values are not recorded, a range without a
/// value, an or-pattern without alternatives.
fn takes_nothing(pat: &Pat) -> bool {
    match pat {
        Pat::Lit => true,
        Pat::IntRange(lo, hi) | Pat::FloatRange(lo, hi) => lo > hi,
        Pat::Or(alts) => alts.is_empty(),
        Pat::Wild | Pat::Ctor(..) | Pat::Str(_) => false,
    }
}

/// The integers an integer test takes.
fn int_range(pat: &Pat) -> Option<(i64, i64)> {
    match pat {
        Pat::IntRange(lo, hi) => Some((*lo, *hi)),
        _ => None,
    }
}

/// The float keys a float test takes.
fn float_range(pat: &Pat) -> Option<(i64, i64)> {
    match pat {
        Pat::FloatRange(lo, hi) => Some((*lo, *hi)),
        _ => None,
    }
}

/// Whether some value may match both `a` and `b`: false only when
/// none can (two literals, two variants, two ranges apart).
fn may_overlap(a: &Pat, b: &Pat) -> bool {
    match (a, b) {
        (Pat::Wild | Pat::Lit, _) | (_, Pat::Wild | Pat::Lit) => true,
        (Pat::Or(alts), other) | (other, Pat::Or(alts)) => {
            alts.iter().any(|alt| may_overlap(alt, other))
        }
        (Pat::IntRange(lo, hi), Pat::IntRange(lo2, hi2))
        | (Pat::FloatRange(lo, hi), Pat::FloatRange(lo2, hi2)) => lo <= hi2 && lo2 <= hi,
        (Pat::Str(a), Pat::Str(b)) => a == b,
        (Pat::Ctor(CtorId::Record(names), args), Pat::Ctor(CtorId::Record(names2), args2)) => {
            names.iter().zip(args).all(|(name, arg)| {
                (names2.iter().zip(args2))
                    .find(|(name2, _)| *name2 == name)
                    .is_none_or(|(_, arg2)| may_overlap(arg, arg2))
            })
        }
        (Pat::Ctor(id, args), Pat::Ctor(id2, args2)) => {
            id == id2 && args.iter().zip(args2).all(|(a, b)| may_overlap(a, b))
        }
        _ => true,
    }
}

/// Whether two matrices are the same rows of the same patterns.
fn same_rows(a: &[Row<'_>], b: &[Row<'_>]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.len() == y.len() && x.iter().zip(y).all(|(p, q)| std::ptr::eq(*p, *q)))
}

/// Add `row` to `out`, as one row for each alternative of an or-pattern
/// in its first column.
fn expand_or<'p>(row: Row<'p>, out: &mut Vec<Row<'p>>) {
    match row[0] {
        Pat::Or(alts) => {
            for alt in alts {
                let mut expanded = row.clone();
                expanded[0] = alt;
                expand_or(expanded, out);
            }
        }
        _ => out.push(row),
    }
}

/// The rows that do not test their first column, without it.
fn default_rows<'p>(rows: &[Row<'p>]) -> Vec<Row<'p>> {
    rows.iter()
        .filter(|row| matches!(row[0], Pat::Wild))
        .map(|row| row[1..].to_vec())
        .collect()
}

/// The rows that match a value built with `ctor` in the first column,
/// with that column replaced by the `arity` columns of the constructor's
/// fields. The rows have no or-pattern in the first column.
fn specialize<'p>(rows: &[Row<'p>], ctor: &CtorId, arity: usize) -> Vec<Row<'p>> {
    let mut out = Vec::new();
    for row in rows {
        let mut fields: Row<'p> = match row[0] {
            Pat::Wild => vec![&WILD; arity],
            Pat::Ctor(CtorId::Record(names), args) => {
                let CtorId::Record(all) = ctor else {
                    continue;
                };
                all.iter()
                    .map(|name| {
                        names
                            .iter()
                            .position(|n| n == name)
                            .and_then(|i| args.get(i))
                            .unwrap_or(&WILD)
                    })
                    .collect()
            }
            Pat::Ctor(id, args) if id == ctor => {
                (0..arity).map(|i| args.get(i).unwrap_or(&WILD)).collect()
            }
            _ => continue,
        };
        fields.extend_from_slice(&row[1..]);
        out.push(fields);
    }
    out
}

impl TypeChecker {
    /// Whether `pat` matches every value of its type: whether a `match`
    /// with it as the only arm is exhaustive.
    #[cfg(test)]
    pub(super) fn irrefutable(&self, pat: &Pat) -> Result<bool, Unverified> {
        self.cover_together(&[pat], &mut 0)
    }

    /// Whether `pats`, each a pattern for the same value, match every
    /// value of its type between them. `cells` is the number of patterns
    /// the searches of the caller have looked at, this one included when
    /// it returns: searches that share it share one bound.
    pub(super) fn cover_together(
        &self,
        pats: &[&Pat],
        cells: &mut usize,
    ) -> Result<bool, Unverified> {
        let mut search = Search::new(&self.tables.enums, *cells);
        let answer = search.covers(pats.iter().map(|pat| vec![*pat]).collect(), 1, 0);
        *cells = search.cells;
        answer
    }

    /// A value none of `pats`, each a pattern for the same value,
    /// matches; `None` when there is none, or none was found within the
    /// search's bounds.
    fn uncovered_by(&self, pats: &[&Pat]) -> Option<Witness> {
        let rows = pats.iter().map(|pat| vec![*pat]).collect();
        let found = Search::new(&self.tables.enums, 0).uncovered(rows, 1, 0);
        found.ok().flatten()?.pop()
    }

    /// Whether a value built with the constructor `id` is every value of
    /// its type: a tuple, a record, the one variant of an enum.
    pub(super) fn stands_alone(&self, id: &CtorId) -> bool {
        match id {
            CtorId::Tuple | CtorId::Record(_) => true,
            CtorId::Variant(enum_ty, _) => self
                .tables
                .enums
                .get(enum_ty)
                .is_some_and(|info| distinct_variants(info).count() == 1),
            CtorId::Bool(_) | CtorId::Nil | CtorId::Cons => false,
        }
    }

    /// The fields of a value built with `ctor`, which has `arity` fields,
    /// that none of `rows` matches, each a pattern for the same value;
    /// `None` when they cover every such value (or the search gave up).
    /// With it, whether any row matches a value built with `ctor` at all.
    fn uncovered_of_ctor(
        &self,
        rows: &[&Pat],
        ctor: &CtorId,
        arity: usize,
    ) -> Option<(Vec<Witness>, bool)> {
        let mut expanded = Vec::new();
        for row in rows {
            expand_or(vec![*row], &mut expanded);
        }
        let rows = specialize(&expanded, ctor, arity);
        let matched = !rows.is_empty();
        let found = Search::new(&self.tables.enums, 0).uncovered(rows, arity, 0);
        Some((found.ok().flatten()?, matched))
    }

    /// Of the arms of a match with the guard `when true`, read as if each
    /// guard were gone: the guards of those still reached after the arms
    /// before them, and the patterns of those that then never match.
    fn when_true_reached(&self, arms: &[MatchArm], pats: &[Pat]) -> (Vec<Span>, Vec<Span>) {
        let (mut reached, mut unreached) = (Vec::new(), Vec::new());
        let mut before: Vec<&Pat> = Vec::new();
        let mut cells = 0;
        for (arm, pat) in arms.iter().zip(pats) {
            match (guard_literal(arm), arm.guard.as_deref()) {
                (Some(true), Some(guard)) => match self.covered_by(&before, pat, &mut cells) {
                    Ok(true) => unreached.push(arm.pattern.span),
                    _ => reached.push(guard.span),
                },
                (_, Some(_)) => continue,
                (_, None) => {}
            }
            before.push(pat);
        }
        (reached, unreached)
    }

    /// Report a `match` whose arms leave a value of the scrutinee's type
    /// unmatched. `pats` are the lowered patterns of `arms`, one each.
    pub(super) fn check_exhaustiveness(
        &mut self,
        arms: &[MatchArm],
        pats: &[Pat],
        scrutinee_ty: &Type,
        span: Span,
    ) -> Vec<Span> {
        let mut named = Vec::new();
        // An arm with a guard may not be taken: it covers nothing.
        let rows: Vec<&Pat> = arms
            .iter()
            .zip(pats)
            .filter(|(arm, _)| arm.guard.is_none())
            .map(|(_, pat)| pat)
            .collect();

        // The type's aliases expanded, so that what is missing is
        // described by the variants or fields of the type itself.
        let scrutinee_ty = self.apply(scrutinee_ty);
        let scrutinee_ty =
            crate::types::canonical::canonicalize(&self.tables.resolver, &scrutinee_ty);

        // A type without values needs no arm: `match x { }` on a
        // `Never`. The search takes every type to have a value, so it is
        // not asked.
        if arms.is_empty() && self.is_uninhabited(&scrutinee_ty) {
            return named;
        }

        match self.cover_together(&rows, &mut 0) {
            Ok(true) => {}
            Ok(false) => {
                let msg = self.missing_description(&rows, &scrutinee_ty);
                // Arms that all have a guard cover nothing: the help says
                // why.
                let guarded = !arms.is_empty() && rows.is_empty();
                // (An arm `when true` would count, written without it: when
                // the arms cover every value so, the help names each such
                // guard whose arm is still reached once the guards before
                // it are gone, and each arm that then never matches. None
                // of the guards is then warned of as well.)
                let when_true: Vec<Span> = (arms.iter())
                    .filter(|arm| guard_literal(arm) == Some(true))
                    .filter_map(|arm| arm.guard.as_deref().map(|guard| guard.span))
                    .collect();
                let without_guards: Vec<&Pat> = (arms.iter().zip(pats))
                    .filter(|(arm, _)| arm.guard.is_none() || guard_literal(arm) == Some(true))
                    .map(|(_, pat)| pat)
                    .collect();
                let help = (!when_true.is_empty()
                    && matches!(self.cover_together(&without_guards, &mut 0), Ok(true)))
                .then(|| {
                    named = when_true.clone();
                    let (reached, unreached) = self.when_true_reached(arms, pats);
                    let at = |spans: &[Span]| {
                        const SHOWN: usize = 6;
                        let mut places: Vec<String> = (spans.iter())
                            .filter_map(|at| self.line_col(*at))
                            .map(|(line, col)| format!("{line}:{col}"))
                            .take(SHOWN)
                            .collect();
                        if spans.len() > SHOWN {
                            places.push(format!("{} more", spans.len() - SHOWN));
                        }
                        match places.as_slice() {
                            [] => String::new(),
                            [one] => format!(" at {one}"),
                            [first @ .., last] => format!(" at {} and {last}", first.join(", ")),
                        }
                    };
                    let guards = match reached.len() {
                        1 => "the guard always holds",
                        _ => "the guards always hold",
                    };
                    let then = match unreached.len() {
                        0 => String::new(),
                        1 => format!("; the arm{} then never matches: remove it", at(&unreached)),
                        _ => format!("; the arms{} then never match: remove them", at(&unreached)),
                    };
                    format!(
                        "remove `when true`{}: {guards}, and an arm with a guard covers no \
                         value{then}",
                        at(&reached)
                    )
                });
                let help = help.or_else(|| {
                    guarded.then(|| {
                        "every arm has a guard, and guards are not counted for coverage; end \
                     with an arm without one (`_ -> ...`)"
                            .to_string()
                    })
                });
                // (Variants this module cannot write, of a type of a
                // module no import here reaches: matched by `_` only.)
                let help = help.or_else(|| {
                    let Type::Generic(enum_ty, _) = &scrutinee_ty else {
                        return None;
                    };
                    let info = self.tables.enums.get(enum_ty)?;
                    let first = info.variants.first()?;
                    let (these, them) = match msg.starts_with("missing variants ") {
                        true => ("these are variants", "them"),
                        false => ("this is a variant", "it"),
                    };
                    (msg.starts_with("missing variant")
                        && self.variant_out_of_reach(*enum_ty, first.name))
                    .then(|| {
                        let ty = self.show_type(&Type::Generic(*enum_ty, Vec::new()));
                        format!(
                            "{these} of {ty}, whose module no import here reaches, so no \
                             pattern here can name {them}: an arm `_ -> ...` matches {them}"
                        )
                    })
                });
                self.error_help(
                    Code::NonExhaustive,
                    (format!("non-exhaustive match: {msg}"), help),
                    span,
                );
            }
            Err(Unverified) => {
                self.error(
                    Code::NonExhaustive,
                    "could not verify that the match is exhaustive: its patterns are too \
                     large to analyse; add a wildcard arm (`_ -> ...`)",
                    span,
                );
            }
        }
        named
    }

    /// Whether `before`, patterns for one value, match every value
    /// `pat` matches; `cells` as for `cover_together`.
    fn covered_by(
        &self,
        before: &[&Pat],
        pat: &Pat,
        cells: &mut usize,
    ) -> Result<bool, Unverified> {
        let mut search = Search::new(&self.tables.enums, *cells);
        // (Only a pattern that may match a value `pat` matches can take
        // part: of a long match of literals that is mostly none.)
        let rows = (before.iter())
            .filter(|before| !takes_nothing(before) && may_overlap(before, pat))
            .map(|before| vec![*before])
            .collect();
        let answer = search.useful(rows, vec![pat], 0);
        *cells = search.cells;
        answer.map(|useful| !useful)
    }

    /// Warn of each arm of a `match` that never matches: the arms
    /// before it without a guard take every value it would. So of each
    /// alternative of an arm's or-pattern that the arms and alternatives
    /// before it take (in an arm with a guard, the arms before it). `pats` are the lowered patterns of `arms`, one
    /// each; `alternatives` the lowered alternatives of the arms that
    /// are or-patterns. The searches share one bound: past it nothing
    /// more is said.
    pub(super) fn warn_unreachable_arms(
        &mut self,
        arms: &[MatchArm],
        pats: &[Pat],
        alternatives: &[Option<Vec<Pat>>],
    ) -> Vec<Span> {
        let mut cells = 0;
        // The arms warned of, by their patterns' places: a literal guard
        // of one is not warned of as well.
        let mut warned = Vec::new();
        // The arms before, without a guard: where each starts, and its
        // pattern; by its text, the first of them written so.
        let mut before: Vec<(Span, &Pat)> = Vec::new();
        let mut written_before: HashMap<&str, Span> = HashMap::new();
        let mut warnings = Vec::new();
        for (i, (arm, pat)) in arms.iter().zip(pats).enumerate() {
            let rows: Vec<&Pat> = before.iter().map(|(_, pat)| *pat).collect();
            match self.covered_by(&rows, pat, &mut cells) {
                Err(Unverified) => break,
                Ok(true) => {
                    let by = self.covering_one(&before, pat, &mut cells);
                    // (Of two arms that take the same values, the later
                    // one is not put before: it is the one to remove.)
                    let same = by.is_some_and(|by| {
                        before.iter().any(|(at, one)| {
                            *at == by && self.covered_by(&[pat], one, &mut cells) == Ok(true)
                        })
                    });
                    // (An arm whose guard is `false` never runs, put
                    // before either.)
                    let never = guard_literal(arm) == Some(false);
                    warnings.push(("arm", arm.pattern.span, by, same || never));
                    warned.push(arm.pattern.span);
                }
                // A test whose values the search does not record (a
                // pin, a map pattern) is the same test written again.
                Ok(false)
                    if let Some(by) = (self.written_pattern(arm.pattern.span))
                        .and_then(|written| written_before.get(written)) =>
                {
                    warnings.push(("arm", arm.pattern.span, Some(*by), true));
                    warned.push(arm.pattern.span);
                }
                Ok(false) => {
                    let mut top = &arm.pattern;
                    while let PatternKind::As { pattern, .. } = &top.kind {
                        top = pattern;
                    }
                    if let (PatternKind::Or(written), Some(Some(alts))) =
                        (&top.kind, alternatives.get(i))
                    {
                        self.covered_alternatives(
                            arm,
                            (alts, written),
                            &before,
                            &mut warnings,
                            &mut cells,
                        );
                    }
                }
            }
            if arm.guard.is_none() {
                before.push((arm.pattern.span, pat));
                if let Some(written) = self.written_pattern(arm.pattern.span) {
                    written_before.entry(written).or_insert(arm.pattern.span);
                }
            }
        }
        for (what, span, by, same) in warnings {
            let several = match what {
                "arm" => "the arms before it",
                _ => "the patterns before it",
            };
            let (by, takes, help) = match by {
                Some(by) => {
                    let one = match before.iter().any(|(at, _)| *at == by) {
                        true => "the arm",
                        false => "the alternative",
                    };
                    let one = match self.line_col(by) {
                        Some((line, col)) => format!("{one} at {line}:{col}"),
                        None => one.to_string(),
                    };
                    let help = match same {
                        true => "remove it".to_string(),
                        false => format!("remove it, or put it before {one}"),
                    };
                    (one, "takes", help)
                }
                None => (several.to_string(), "take", "remove it".to_string()),
            };
            self.errors.push(
                Diagnostic::warning(
                    Code::UnreachableArm,
                    span,
                    format!("this {what} never matches: {by} {takes} every value it would"),
                )
                .with_help(help),
            );
        }
        warned
    }

    /// `warn_unreachable_arms` for the alternatives of `arm`'s
    /// or-pattern, lowered and as written, after the arms `before`.
    fn covered_alternatives<'p>(
        &self,
        arm: &MatchArm,
        (alts, written): (&'p [Pat], &[Pattern]),
        before: &[(Span, &'p Pat)],
        warnings: &mut Vec<(&'static str, Span, Option<Span>, bool)>,
        cells: &mut usize,
    ) {
        let mut earlier = before.to_vec();
        for (alt, written) in alts.iter().zip(written) {
            let rows: Vec<&Pat> = earlier.iter().map(|(_, pat)| *pat).collect();
            match self.covered_by(&rows, alt, cells) {
                Err(Unverified) => return,
                Ok(true) => {
                    let by = self.covering_one(&earlier, alt, cells);
                    warnings.push(("alternative", written.span, by, true));
                }
                Ok(false) => {}
            }
            // (An alternative of an arm with a guard is tried again when
            // the guard of one before it fails.)
            if arm.guard.is_none() {
                earlier.push((written.span, alt));
            }
        }
    }

    /// The first of `before` that alone takes every value `pat` would.
    fn covering_one(&self, before: &[(Span, &Pat)], pat: &Pat, cells: &mut usize) -> Option<Span> {
        before
            .iter()
            .find(|(_, one)| self.covered_by(&[*one], pat, cells) == Ok(true))
            .map(|(at, _)| *at)
    }

    /// The text of the pattern at `span`: two patterns of one `match`
    /// written alike are one test.
    fn written_pattern(&self, span: Span) -> Option<&str> {
        let text = self.source_text.as_deref()?;
        text.get(span.start as usize..span.end as usize)
    }

    /// The line and column, from 1, where `span` starts in the module's
    /// text.
    pub(super) fn line_col(&self, span: Span) -> Option<(usize, usize)> {
        let text = self.source_text.as_deref()?;
        let at = span.start as usize;
        text.get(..at)?;
        // (From the line table, built once: counting the lines before
        // each place made a file of many warned arms check in time
        // that grew with the square of their number.)
        let starts = self.source_lines.get_or_init(|| {
            std::iter::once(0)
                .chain(text.match_indices('\n').map(|(i, _)| i + 1))
                .collect()
        });
        let line = starts.partition_point(|&start| start <= at);
        let col = text[starts[line - 1]..at].chars().count() + 1;
        Some((line, col))
    }

    /// The enum that owns the variant a constructor pattern names, with
    /// its type.
    pub(super) fn pattern_constructor_enum(
        &self,
        pattern: &Pattern,
    ) -> Option<(TypeRef, &EnumInfo)> {
        if !matches!(pattern.kind, PatternKind::Constructor { .. }) {
            return None;
        }
        let enum_ty = self.res_variant_enum(pattern.res)?;
        let info = self.tables.enums.get(&enum_ty)?;
        Some((enum_ty, info))
    }

    /// Whether `ty` has no value: `Never`, the one type without one
    /// (every enum has a variant and every record a field). A
    /// composite type with such a part (a tuple, a record) is not looked
    /// into: taking a type with values for an empty one would accept a
    /// match that misses them.
    pub(super) fn is_uninhabited(&self, ty: &Type) -> bool {
        matches!(ty, Type::Never)
    }

    /// What the rows of a non-exhaustive match on a value of type `ty`
    /// leave out, for the diagnostic: the variants of an enum no row
    /// names, the values of a `Bool`, and otherwise a value no row
    /// matches (`Some(None)`, `(true, false)`, `[_, _, ..]`, `2`,
    /// `R { p: false, .. }`).
    fn missing_description(&self, rows: &[&Pat], ty: &Type) -> std::string::String {
        const UNSPECIFIC: &str = "not all patterns are covered";
        match ty {
            Type::Bool => {
                let values: Vec<&str> = [(true, "true"), (false, "false")]
                    .into_iter()
                    .filter(|(value, _)| {
                        self.uncovered_of_ctor(rows, &CtorId::Bool(*value), 0)
                            .is_some()
                    })
                    .map(|(_, name)| name)
                    .collect();
                if values.is_empty() {
                    UNSPECIFIC.into()
                } else {
                    format!("missing {}", values.join(", "))
                }
            }
            Type::Generic(name, _) => {
                if let Some(enum_info) = self.tables.enums.get(name) {
                    // A variant no row names is missing. Of a variant
                    // some rows name, a value they leave out is shown;
                    // when the search tells no such value apart (the
                    // rows test strings, say), that it is covered in
                    // part.
                    let (mut missing, mut left_out, mut in_part) =
                        (Vec::new(), Vec::new(), Vec::new());
                    for (i, variant) in distinct_variants(enum_info) {
                        let ctor = CtorId::Variant(*name, i);
                        let arity = variant.field_types.len();
                        let Some((fields, matched)) = self.uncovered_of_ctor(rows, &ctor, arity)
                        else {
                            continue;
                        };
                        let told_apart = fields.iter().any(Witness::says_something);
                        let shown =
                            format!("`{}`", self.show_witness(&Witness::Ctor(ctor, fields), ty));
                        match (matched, told_apart) {
                            (false, _) => missing.push(self.written_variant(*name, variant.name)),
                            (true, true) => left_out.push(shown),
                            (true, false) => in_part.push(shown),
                        }
                    }
                    let mut parts: Vec<std::string::String> = Vec::new();
                    if !missing.is_empty() {
                        parts.push(format!(
                            "missing {} {}",
                            plural(missing.len(), "variant", "variants"),
                            missing.join(", ")
                        ));
                    }
                    if !left_out.is_empty() {
                        parts.push(format!(
                            "{} {} not covered",
                            left_out.join(", "),
                            plural(left_out.len(), "is", "are")
                        ));
                    }
                    if !in_part.is_empty() {
                        parts.push(format!(
                            "{} {} covered only in part",
                            in_part.join(", "),
                            plural(in_part.len(), "is", "are")
                        ));
                    }
                    if parts.is_empty() {
                        UNSPECIFIC.into()
                    } else {
                        parts.join("; ")
                    }
                } else if self.tables.records.contains_key(name) {
                    // A value of the record no row matches, whole; where
                    // none can be written (the rows test strings, say),
                    // that the record is not covered.
                    match self.uncovered_by(rows) {
                        Some(value) if value.says_something() => {
                            format!("`{}` is not covered", self.show_witness(&value, ty))
                        }
                        _ => {
                            let rec_name = self.show_type(&Type::Generic(*name, Vec::new()));
                            format!("not all patterns of {rec_name} are covered")
                        }
                    }
                } else {
                    UNSPECIFIC.into()
                }
            }
            _ => match self.uncovered_by(rows) {
                Some(value) if value.says_something() => {
                    format!("`{}` is not covered", self.show_witness(&value, ty))
                }
                _ => UNSPECIFIC.into(),
            },
        }
    }

    /// The value `value` of type `ty` as a pattern would write it. A
    /// part nothing is said of is `_`; a list of which only the first
    /// elements are said ends in `..`; a record that leaves fields out
    /// ends in `..`.
    fn show_witness(&self, value: &Witness, ty: &Type) -> std::string::String {
        let ty = crate::types::canonical::canonicalize(&self.tables.resolver, &self.apply(ty));
        let (ctor, fields) = match value {
            Witness::Any => return "_".into(),
            Witness::Int(n) => return n.to_string(),
            Witness::Ctor(ctor, fields) => (ctor, fields),
        };
        let unknown = Type::Error;
        match ctor {
            CtorId::Bool(value) => value.to_string(),
            CtorId::Tuple => {
                let types: &[Type] = match &ty {
                    Type::Container(Container::Tuple(types)) => types,
                    _ => &[],
                };
                let shown: Vec<_> = fields
                    .iter()
                    .enumerate()
                    .map(|(i, field)| self.show_witness(field, types.get(i).unwrap_or(&unknown)))
                    .collect();
                format!("({})", shown.join(", "))
            }
            CtorId::Nil | CtorId::Cons => {
                let elem = match &ty {
                    Type::Container(Container::List(elem)) => elem,
                    _ => &unknown,
                };
                let mut shown: Vec<std::string::String> = Vec::new();
                let mut rest = value;
                loop {
                    match rest {
                        Witness::Ctor(CtorId::Cons, parts) if parts.len() == 2 => {
                            shown.push(self.show_witness(&parts[0], elem));
                            rest = &parts[1];
                        }
                        Witness::Ctor(CtorId::Nil, _) => break,
                        _ => {
                            shown.push("..".into());
                            break;
                        }
                    }
                }
                format!("[{}]", shown.join(", "))
            }
            CtorId::Variant(enum_ty, i) => {
                let Some(info) = self.tables.enums.get(enum_ty) else {
                    return "_".into();
                };
                let Some(variant) = info.variants.get(*i) else {
                    return "_".into();
                };
                let written = self.written_variant(*enum_ty, variant.name);
                if fields.is_empty() {
                    return written;
                }
                // The payloads' types at the type's arguments, so that a
                // record in `Option(R)` is shown as an `R`.
                let mapping: HashMap<TyVar, Type> = match &ty {
                    Type::Generic(_, args) if args.len() == info.param_var_ids.len() => info
                        .param_var_ids
                        .iter()
                        .copied()
                        .zip(args.iter().cloned())
                        .collect(),
                    _ => HashMap::new(),
                };
                let shown: Vec<_> = fields
                    .iter()
                    .enumerate()
                    .map(|(i, field)| {
                        let field_ty = variant
                            .field_types
                            .get(i)
                            .map_or(unknown.clone(), |t| substitute_vars(t, &mapping));
                        self.show_witness(field, &field_ty)
                    })
                    .collect();
                format!("{written}({})", shown.join(", "))
            }
            CtorId::Record(names) => {
                // A record is shown by its name, with `..` when it leaves
                // fields out (`_` where its type is not known).
                let declared: Option<(std::string::String, Vec<(Symbol, Type)>)> = match &ty {
                    Type::Generic(name, args) => self.tables.records.get(name).map(|info| {
                        let mapping: HashMap<TyVar, Type> = self
                            .tables
                            .record_param_var_ids
                            .get(name)
                            .filter(|ids| ids.len() == args.len())
                            .map(|ids| ids.iter().copied().zip(args.iter().cloned()).collect())
                            .unwrap_or_default();
                        let fields = info
                            .fields
                            .iter()
                            .map(|(n, t)| (*n, substitute_vars(t, &mapping)))
                            .collect();
                        (self.show_type(&Type::Generic(*name, Vec::new())), fields)
                    }),
                    _ => None,
                };
                let mut shown: Vec<std::string::String> = names
                    .iter()
                    .zip(fields)
                    .filter(|(_, field)| field.says_something())
                    .map(|(name, field)| {
                        let field_ty = declared
                            .as_ref()
                            .and_then(|(_, fields)| fields.iter().find(|(n, _)| n == name))
                            .map(|(_, t)| t)
                            .unwrap_or(&unknown);
                        format!("{name}: {}", self.show_witness(field, field_ty))
                    })
                    .collect();
                match declared {
                    Some((type_name, all)) => {
                        if shown.len() < all.len() {
                            shown.push("..".into());
                        }
                        format!("{type_name} {{ {} }}", shown.join(", "))
                    }
                    None => "_".to_string(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
