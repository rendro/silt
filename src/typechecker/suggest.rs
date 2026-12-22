//! The "did you mean ...?" of the resolver's and the checker's
//! diagnostics: the one rule of which name is close enough to offer
//! (`suggest_similar`), and the one guesser (`Guesser`) that asks it for
//! an unknown name of any kind (type, trait, value, module, a member of a
//! module or enum) with one cap and one memo. The distance is
//! [`crate::text::edit_distance`], which the command line's hint uses too.

use std::collections::HashMap;

use crate::text::{Distance, folded};

/// Return the closest candidate to `typo` from `candidates`, or `None`
/// if no candidate is close enough.
///
/// Threshold policy:
/// - Exact matches to `typo` are filtered out (never suggest yourself).
/// - A name of one character is offered only the name it is but for
///   case (`Y` → `y`): one letter is as near to every other letter,
///   and `a`, `e`, `t` are the usual type variables.
/// - For a pair (typo, candidate), define `max = typo.len().max(cand.len())`.
/// - Short pairs (`max <= 5`) accept Levenshtein distance `<= 1`.
///   (`<= 2` would give low-signal hits like `foo` → `Bool`,
///   d=2.) Genuine 1-edit typos
///   on very short names still pass (`fo` → `for`, `namee` → `name`,
///   `Shpae` → `Shape`: a swap of neighbours is one edit).
///   Two-edit typos on slightly longer names remain covered by the
///   scaled rule below: `pintln` → `println` (d=1, max=7, 1*3 <= 7),
///   `lentgh` → `length` (d=2, max=6, 2*3 <= 6).
/// - Longer pairs accept `d * 3 <= max`, i.e. up to ~33% of the longer
///   string may change. Scales with length so 20-character names don't
///   get stuck at the absolute-1 threshold.
///
/// Among accepted candidates the smallest edit distance wins; ties break
/// lexicographically to keep the hint deterministic. A candidate that
/// differs from `typo` only in case and underscores (`Y` and `y`,
/// `MaxSize` and `max_size`) is the name meant: it wins before any
/// distance is counted. Else a lower-case `typo` is not offered a
/// capitalised name: a value or a function is not a constructor or a
/// type (`mk` is not `Ok`). (Where only a capitalised name can stand
/// `Guesser::guess` asks for it.)
pub(crate) fn suggest_similar<I, S>(typo: &str, candidates: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let typo_folded = folded(typo);
    let typo_chars: Vec<char> = typo.chars().collect();
    let one_letter = typo_chars.len() < 2;
    let lower = typo.starts_with(char::is_lowercase);
    let mut best: Option<(usize, String)> = None;
    let mut same: Option<String> = None;
    let (mut distance, mut chars) = (Distance::default(), Vec::new());
    for c in candidates {
        let c = c.as_ref();
        if c == typo {
            // Never suggest the typo itself — this can happen when the
            // caller sweeps its own env and the name is present under
            // a different scope (e.g. a shadowed fn param).
            continue;
        }
        let folds_to_typo = || {
            let mut folded_c = (c.chars())
                .filter(|ch| *ch != '_')
                .flat_map(char::to_lowercase);
            let mut want = typo_folded.chars();
            loop {
                match (folded_c.next(), want.next()) {
                    (None, None) => return true,
                    (a, b) if a == b => {}
                    _ => return false,
                }
            }
        };
        if !typo_folded.is_empty() && folds_to_typo() {
            if same.as_ref().is_none_or(|s| c < s.as_str()) {
                same = Some(c.to_string());
            }
            continue;
        }
        if one_letter || (lower && c.starts_with(char::is_uppercase)) {
            continue;
        }
        chars.clear();
        chars.extend(c.chars());
        // (The most edits accepted, and no more than the best so far.)
        let max = typo_chars.len().max(chars.len());
        let cap = if max <= 5 { 1 } else { max / 3 };
        let cap = best.as_ref().map_or(cap, |(bd, _)| cap.min(*bd));
        let Some(d) = distance.within(&typo_chars, &chars, cap) else {
            continue;
        };
        match &best {
            Some((bd, bc)) if *bd < d => {}
            Some((bd, bc)) if *bd == d && bc.as_str() < c => {}
            _ => best = Some((d, c.to_string())),
        }
    }
    same.or(best.map(|(_, c)| c))
}

/// The unknown names a module gets a guess for (`Guesser::guess`): a
/// module of hundreds of unknown names is being written or was made by a
/// program, and each guess reads every candidate.
pub(crate) const GUESSES: usize = 50;

/// What an unknown name is guessed among: the candidates of each kind are
/// read once while their number is the same.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Kind {
    /// The types an annotation can write.
    Type,
    /// The traits a bound can write (`bound`), or an impl, which
    /// cannot be for a sealed one.
    Trait { bound: bool },
    /// The values of the module's top level and the prelude's (the
    /// locals in scope are the caller's to add: `Guesser::guess_with`),
    /// but the variants of other than `arguments` fields when the name
    /// is called, and for a capitalised name (`types`) the types, which
    /// a type value names: before `.member`, those that have it.
    Value {
        types: bool,
        member: Option<crate::intern::Symbol>,
        arguments: Option<usize>,
    },
    /// The variants of `arity` fields a pattern can name bare.
    Variant { arity: usize },
    /// The modules and types a pattern's qualifier can name.
    Qualifier,
    /// The modules a qualifier can name.
    Module,
    /// The members of a module of one kind (`what`: "type",
    /// "variant", ...).
    Member(crate::defs::ModuleId, &'static str),
    /// The variants of an enum.
    VariantOf(crate::defs::DefId),
}

impl Kind {
    /// Whether every name of the kind starts with a capital letter.
    fn is_capitalised(self) -> bool {
        !matches!(self, Kind::Value { .. } | Kind::Qualifier | Kind::Module)
    }
}

/// The guesses of one module: of every kind, at most `GUESSES` names
/// (the cap), each name's guess kept while its candidates are the same
/// (the memo), with the candidates offered.
#[derive(Clone, Default, Debug)]
pub(crate) struct Guesser {
    /// Each name guessed, with the number of candidates when guessed and
    /// the guess.
    made: HashMap<(Kind, String), (usize, Option<(bool, String)>)>,
    /// The candidates of each kind, by name, each as the help writes it,
    /// with their number when read.
    offered: HashMap<Kind, (usize, HashMap<String, String>)>,
}

impl Guesser {
    /// The candidate closest to the unknown name `name` of the kind
    /// `kind` (`suggest_similar`), as `offer` writes it (each
    /// candidate by name, with its spelling), and whether it is the name
    /// but for case and `_`. `known` is the number of the candidates
    /// now: `offer` is asked when it changes, not again. None past
    /// `GUESSES` names.
    pub(crate) fn guess(
        &mut self,
        kind: Kind,
        name: &str,
        known: usize,
        offer: impl FnOnce() -> HashMap<String, String>,
    ) -> Option<(bool, String)> {
        let key = (kind, name.to_string());
        match self.made.get(&key) {
            Some((at, guess)) if *at == known => return guess.clone(),
            None if self.made.len() >= GUESSES => return None,
            _ => {}
        }
        let offered = self.offered(kind, known, offer);
        // (Only a capitalised name can be a type, a trait or a variant:
        // `time.durtion` is `Duration` misspelt.)
        let capital = || {
            let mut chars = name.chars();
            let first = chars.next().filter(|_| kind.is_capitalised())?;
            let name: String = first.to_uppercase().chain(chars).collect();
            suggest_similar(&name, offered.keys())
        };
        let guess = suggest_similar(name, offered.keys())
            .or_else(capital)
            .and_then(|meant| {
                let same = folded(&meant) == folded(name);
                Some((same, offered.get(&meant)?.clone()))
            });
        self.made.insert(key, (known, guess.clone()));
        guess
    }

    /// Whether a candidate of `kind` (`guess`) is `name` but for case
    /// and `_`: a rule of what a name means asks it, so not under the cap.
    pub(crate) fn has_folded(
        &mut self,
        kind: Kind,
        name: &str,
        known: usize,
        offer: impl FnOnce() -> HashMap<String, String>,
    ) -> bool {
        let want = folded(name);
        (self.offered(kind, known, offer).keys()).any(|c| c != name && folded(c) == want)
    }

    /// The candidates of `kind`, read again where their number `known`
    /// changed.
    fn offered(
        &mut self,
        kind: Kind,
        known: usize,
        offer: impl FnOnce() -> HashMap<String, String>,
    ) -> &HashMap<String, String> {
        let at = self
            .offered
            .entry(kind)
            .or_insert_with(|| (usize::MAX, HashMap::new()));
        if at.0 != known {
            *at = (known, offer());
        }
        &at.1
    }

    /// The guess for `name` among the candidates of `kind` (`guess`)
    /// but `except`, and `more`, which change from place to place (the
    /// locals in scope): the nearest of the two. Each candidate is
    /// written as it is named. None past `GUESSES` names, as `guess`.
    pub(crate) fn guess_with<S: AsRef<str>>(
        &mut self,
        kind: Kind,
        name: &str,
        offer: impl FnOnce() -> HashMap<String, String>,
        more: impl IntoIterator<Item = S>,
        except: &[String],
    ) -> Option<String> {
        if self.made.len() >= GUESSES && !self.made.contains_key(&(kind, name.to_string())) {
            return None;
        }
        let mut found = self.guess(kind, name, 0, offer);
        if let Some((_, shown)) = &found
            && except.contains(shown)
        {
            let others = (self.offered[&kind].1.keys()).filter(|c| !except.contains(c));
            found = suggest_similar(name, others).map(|meant| (false, meant));
        }
        let more: Vec<String> = more.into_iter().map(|m| m.as_ref().to_string()).collect();
        // (The nearest of the union is the nearer of the two nearest.)
        match (found, suggest_similar(name, more.iter())) {
            (None, local) => local,
            (Some((_, shown)), None) => Some(shown),
            (Some((_, shown)), Some(local)) => suggest_similar(name, [shown, local]),
        }
    }
}

#[cfg(test)]
mod tests;
