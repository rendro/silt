//! What a builtin asks of its arguments beyond its signature
//! (`Pred::Builtin`): a decoder (`json.parse(text, T)`,
//! `toml.parse(text, T)` and their `_list` / `_map` forms,
//! `postgres.query(db, sql, params, T)` and the other postgres functions
//! that read rows), that its type argument is a type it decodes; a
//! postgres function, that its connection is a `PgPool` or a `PgTx` and
//! a statement's parameters a tuple. What each decoder decodes is its
//! registry row's `Decoding`; the field types of a record are what the
//! decoders decode by at run time (`Tables::decoded_field_type`).

use super::decodable::shown;
use super::solve::Origin;
use super::*;
use crate::builtins::registry::decoding::{
    Decoding, Family, JSON_VALUE_ELSEWHERE, OPTION_IN_OPTION, ROW_TYPE_HELP,
};
use crate::types::canonical::canonicalize;

/// Why a map whose keys are no `String`s has no decoder: the keys of a
/// JSON object or a TOML table are strings.
const MAP_KEY: &str = "a decoded map's key type must be String";

/// What a refusal of a type nested past the decoder's limits says of it
/// (`UndecodableField::deep`).
pub(super) const NESTED_TOO_DEEPLY: &str = "which is nested too deeply";

/// The help of a refusal of a field whose type holds an Option in an
/// Option.
const OPTION_IN_OPTION_HELP: &str =
    "`Some(None)` is written as `None` is: put the inner Option in a field of a record type";

/// Whether the builtin `builtin_name` writes what a decoder reads back
/// (`csv.stringify`): its refusals say "write" where a decoder's say
/// "decode".
pub(super) fn writes(builtin_name: &str) -> bool {
    crate::builtins::registry::registry()
        .named(builtin_name)
        .is_some_and(|row| row.writes.is_some())
}

/// `message` with each `_` that stands for a type in it (`W(_)`) as
/// `name`.
fn name_holes(message: &str, name: &str) -> String {
    let chars: Vec<char> = message.chars().collect();
    let mut out = String::with_capacity(message.len());
    for (at, &c) in chars.iter().enumerate() {
        let before = at.checked_sub(1).map(|i| chars[i]);
        let after = chars.get(at + 1).copied();
        let hole = c == '_'
            && matches!(before, Some('(' | '`' | ' '))
            && matches!(after, Some(')' | '`' | ','));
        match hole {
            true => out.push_str(name),
            false => out.push(c),
        }
    }
    out
}

/// `refusal`, a decoder's, in the words of a builtin that writes what
/// the decoder reads back.
fn as_written(mut refusal: Diagnostic) -> Diagnostic {
    let word = |text: &str| {
        text.replace("cannot decode", "cannot write")
            .replace("has no decoder", "cannot be written in a cell")
            .replace("have no decoder", "cannot be written in a cell")
            .replace("decodable field types", "writable field types")
            .replace("its type argument must be", "a row must be")
    };
    refusal.message = word(&refusal.message);
    for line in refusal.help.iter_mut().chain(refusal.notes.iter_mut()) {
        *line = word(line);
    }
    refusal
}

/// The type in backticks a refusal of an Option in an Option names that
/// is one (`Option(Option(Meta))`), if it names one.
fn option_in_option_named(message: &str) -> Option<&str> {
    message.contains(OPTION_IN_OPTION).then_some(())?;
    (message.split('`').skip(1).step_by(2)).find(|named| named.starts_with("Option(Option("))
}

/// Whether `ty` is an `Option` of an `Option`, which no decoder has:
/// `Some(None)` is written as `None` is.
fn option_in_option(ty: &Type) -> bool {
    matches!(ty, Type::Generic(head, args)
        if head.is_builtin("Option")
            && matches!(args.first(), Some(Type::Generic(inner, _)) if inner.is_builtin("Option")))
}

/// Whether `ty` holds an `Option` of an `Option` anywhere: in a list,
/// a set, a map, a tuple or a type's arguments.
pub(super) fn nests_option(ty: &Type) -> bool {
    option_in_option(ty)
        || match ty {
            Type::Generic(_, args) | Type::Container(Container::Tuple(args)) => {
                args.iter().any(nests_option)
            }
            Type::Container(Container::List(t)) | Type::Container(Container::Set(t)) => {
                nests_option(t)
            }
            Type::Container(Container::Map(k, v)) => nests_option(k) || nests_option(v),
            _ => false,
        }
}

/// The refusal of `builtin` (as the file writes it) of the type `shown`
/// at `span`, which is or holds an `Option` of an `Option`, with the
/// decoder's `help`.
fn option_in_option_refusal(builtin: &str, shown: &str, span: Span, help: String) -> Diagnostic {
    Diagnostic::error(
        Code::Undecodable,
        span,
        format!("`{builtin}` cannot decode `{shown}`: {OPTION_IN_OPTION} has no decoder"),
    )
    .with_help(help)
}

/// Whether `ty` is a map whose key type is known and no `String`.
fn map_with_other_keys(ty: &Type) -> bool {
    matches!(ty, Type::Container(Container::Map(key, _)) if !matches!(**key, Type::String | Type::Var(_)))
}

/// A record field, or a field of an enum's variant, that a decoder
/// cannot decode.
struct UndecodableField {
    /// The record type that declares the field, or the enum type that
    /// declares the variant.
    record: String,
    /// The field's name, or the name of the variant whose field it is.
    field: String,
    /// The field is one of a variant's: `record` is an enum type.
    in_variant: bool,
    /// The field's type.
    field_type: String,
    /// The part of the field's type that has no decoder.
    part: String,
    /// The part is a map whose keys are no `String`s.
    map_key: bool,
    /// The record type is nested in the one given to the decoder (it
    /// may be that one itself, in a field of its own).
    nested: bool,
    /// The field's type grows with every level: it gives the generic
    /// type that declares it ever deeper arguments (`n:
    /// Option(T(List(a)))` in `type T(a)`); `field_type` is as declared.
    grows: bool,
    /// The type arguments of a type in the field's type are nested past
    /// what a decoder looks into (`decodable::too_deep`), though it does
    /// not grow.
    deep: bool,
    /// The decoded type holds more types at their arguments than a
    /// decoder looks into (`decodable::INSTANCE_LIMIT`): this field's
    /// passed it.
    many: bool,
}

/// The note that names the way a type takes to the builtin `builtin`
/// that refuses it: from `passer`, the function or method the use calls,
/// through `links`, the ones each passes it to in turn.
/// The function a `Pred::Builtin` names as passing its type on, and the
/// functions it passes it through, the first first (`tw` passes it to
/// `tonly`, which passes it to `toml.parse`): one symbol, the names apart
/// by spaces, as `Asked::Through` keeps its links.
pub(super) fn passer_path(passer: Symbol) -> (Symbol, Vec<Symbol>) {
    let text = resolve(passer);
    let mut names = text.split(' ').map(intern);
    let head = names.next().unwrap_or(passer);
    (head, names.collect())
}

/// `passer_path` of `head` and `links`, as one symbol.
pub(super) fn join_passer_path(head: Symbol, links: &[Symbol]) -> Symbol {
    if links.is_empty() {
        return head;
    }
    let names: Vec<String> = std::iter::once(head)
        .chain(links.iter().copied())
        .map(resolve)
        .collect();
    intern(&names.join(" "))
}

/// The passer of a `Pred::Builtin` and the functions after it.
pub(super) fn passer_links(passer: Option<Symbol>) -> (Option<Symbol>, Vec<Symbol>) {
    match passer {
        Some(passer) => {
            let (head, links) = passer_path(passer);
            (Some(head), links)
        }
        None => (None, Vec::new()),
    }
}

/// (A function that passes the type to itself, `rot` of a call of
/// `rot` in its own body, says so once, however many rounds it takes:
/// "`rot` passes it to itself, which passes it to `toml.parse`".)
pub(super) fn passes_note(passer: Symbol, links: &[Symbol], builtin: Symbol) -> String {
    let mut note = format!("`{passer}` passes it to ");
    let mut from = passer;
    let mut said_itself = false;
    for &link in links {
        if link == from {
            if !said_itself {
                note.push_str("itself, which passes it to ");
                said_itself = true;
            }
            continue;
        }
        note.push_str(&format!("`{link}`, which passes it to "));
        from = link;
        said_itself = false;
    }
    match builtin == from {
        true if said_itself => {
            // (Ends with the call of itself: "... passes it to itself".)
            note.truncate(note.len() - ", which passes it to ".len());
        }
        true => note.push_str("itself"),
        false => note.push_str(&format!("`{builtin}`")),
    }
    note
}

impl TypeChecker {
    /// The key in `lacking` of a builtin's refusal of the type `ty` at
    /// `span`: a type given to a function whose body hands it to a decoder
    /// that refused it owes no `json.Decode` refusal of its bound there
    /// (`settle_decode_gaps`). (A generic type written with its arguments
    /// open is the generic type, `Box`.)
    pub(super) fn refused_argument(&self, span: Span, ty: &Type) -> (Span, String) {
        let ty = match ty {
            Type::Generic(head, _) if self.open_type_arguments.contains(&span) => {
                Type::Generic(*head, Vec::new())
            }
            ty => ty.clone(),
        };
        (span, format!("builtin argument {}", shown(&ty)))
    }

    /// Of each type with a written `json.Decode` impl that decoding `ty`
    /// reaches (itself, or one in a field), at its type
    /// arguments: what the impl's body asks of where its decoders put the
    /// type its header's variable is given (`json.decode(value, Page(a))`
    /// of `trait json.Decode for Box(a)`, with a field `x: N(a)` of
    /// `Page(a)`), asked of the argument at the use at `origin`.
    pub(super) fn owe_impl_places(
        &mut self,
        ty: &Type,
        owner: &[crate::defs::ModuleId],
        origin: Origin,
    ) {
        if self.impl_decode_vars.is_empty() {
            return;
        }
        let ty = self.apply(ty);
        let body = self.body_owner;
        let known = (self.impl_place_uses.iter())
            .any(|(t, _, o, at)| *t == ty && o.span == origin.span && *at == body);
        if !known {
            (self.impl_place_uses).push((ty, owner.to_vec(), origin, body));
        }
    }

    /// What the body of the impl whose header has the variable `var`
    /// (`a` of `trait json.Decode for Box(a)`) asks of where its decoders
    /// put the type `var` is given. (What else they ask of it the bound on
    /// the variable asks.)
    fn impl_place_needs(&self, var: TyVar) -> Vec<BuiltinCheck> {
        (self.builtin_needs.iter())
            .filter(|((held, _), _)| *held == var)
            .flat_map(|(_, needs)| needs.iter().copied())
            .filter(|need| matches!(need, BuiltinCheck::Decodes { decoding, .. } if decoding.place_only))
            .collect()
    }

    /// The decoder a `json.Decode` bound's `asker` leads to through the
    /// bounds of the definitions that pass the type on, if it leads to
    /// one (`f0`'s bound on the `t` it gives `json.parse`).
    pub(super) fn bound_decoder(&self, asker: Option<crate::types::Asker>) -> Option<Symbol> {
        let mut seen: Vec<TyVar> = Vec::new();
        let mut by = asker?.by;
        loop {
            match by {
                crate::types::Asked::Builtin(name) | crate::types::Asked::Through(name, _) => {
                    return (crate::builtins::registry::registry().named(&resolve(name)))
                        .is_some()
                        .then_some(name);
                }
                crate::types::Asked::Bound(var) => {
                    let var = self.rigid_rep_var(var);
                    if seen.contains(&var) {
                        return None;
                    }
                    seen.push(var);
                    by = self.bound_askers.get(&var)?.by;
                }
                _ => return None,
            }
        }
    }

    /// The variable of an impl's header whose `json.Decode` bound
    /// `asker` comes from, through the bounds of the definitions that
    /// pass the type on (`fn dec(s, t) { json.parse(s, Box(t)) }`: the
    /// `t` given to `dec` is `a` of `Box(a)`'s impl).
    fn asking_impl_var(&self, asker: Option<crate::types::Asker>) -> Option<TyVar> {
        let mut seen: Vec<TyVar> = Vec::new();
        let mut by = asker?.by;
        loop {
            let crate::types::Asked::Bound(var) = by else {
                return None;
            };
            let var = self.rigid_rep_var(var);
            if self.impl_decode_vars.contains_key(&var) {
                return Some(var);
            }
            if seen.contains(&var) {
                return None;
            }
            seen.push(var);
            by = self.bound_askers.get(&var)?.by;
        }
    }

    /// Owe, of a decode at `origin` of `ty` whose `json.Decode` bound
    /// `asker` asks for an impl's header variable, what that impl's body
    /// asks of where its decoders put `ty` (`owe_impl_places`, through a
    /// definition that passes the type on).
    pub(super) fn owe_impl_var_places(
        &mut self,
        ty: &Type,
        asker: Option<crate::types::Asker>,
        owner: &[crate::defs::ModuleId],
        origin: Origin,
    ) {
        let Some(var) = self.asking_impl_var(asker) else {
            return;
        };
        let passer = asker.and_then(|asker| asker.passer);
        let ty = self.apply(ty);
        let known = (self.impl_var_uses.iter())
            .any(|(v, t, _, o, _)| *v == var && *t == ty && o.span == origin.span);
        if !known {
            (self.impl_var_uses).push((var, ty, owner.to_vec(), origin, passer));
        }
    }

    /// [`Self::owe_impl_places`] and [`Self::owe_impl_var_places`] of each
    /// decode waiting, until no more come (`settle_builtin_needs`).
    pub(super) fn judge_impl_places(&mut self) {
        let mut done = 0;
        while done < self.impl_place_uses.len() {
            done = self.impl_place_uses.len();
            for (ty, owner, origin, body) in self.impl_place_uses.clone() {
                let around = std::mem::replace(&mut self.body_owner, body);
                self.judge_impl_places_of(&ty, &owner, origin);
                self.body_owner = around;
            }
        }
        for (var, ty, owner, origin, passer) in self.impl_var_uses.clone() {
            let Some(&(_, target)) = self.impl_decode_vars.get(&var) else {
                continue;
            };
            // (The note: `dec` passes it to `Box.decode`, which passes it
            // to the decoder of its body.)
            let decode = intern(&format!("{target}.decode"));
            let (head, links) = match passer {
                Some(passer) => (passer, vec![decode]),
                None => (decode, Vec::new()),
            };
            for need in self.impl_place_needs(var) {
                self.check_builtin_argument(need, &ty, (Some(head), &links), &owner, origin);
            }
        }
    }

    /// [`Self::owe_impl_places`] of one decode, now.
    /// The types with a written `json.Decode` impl that decoding `ty`
    /// reaches (itself, or one in a field), each at its type arguments.
    pub(super) fn written_impls_reached(&self, ty: &Type) -> Vec<(TypeRef, Vec<Type>)> {
        fn reached(
            checker: &TypeChecker,
            ty: &Type,
            walk: &mut super::json_decode::FieldWalk,
            out: &mut Vec<(TypeRef, Vec<Type>)>,
        ) {
            match ty {
                Type::Generic(head, args) if is_builtin_type(*head) => {
                    args.iter().for_each(|arg| reached(checker, arg, walk, out))
                }
                Type::Generic(head, args) => {
                    if checker.has_decode_impl_at(*head, args) {
                        let at = (*head, args.clone());
                        if !out.contains(&at) {
                            out.push(at);
                        }
                        return;
                    }
                    let _ = checker.through_structure(*head, args, walk, |field, walk| {
                        reached(checker, field, walk, out);
                        None::<()>
                    });
                }
                Type::Container(c) => c.parts().for_each(|part| reached(checker, part, walk, out)),
                _ => {}
            }
        }
        let mut found = Vec::new();
        reached(
            self,
            ty,
            &mut super::json_decode::FieldWalk::default(),
            &mut found,
        );
        found
    }

    fn judge_impl_places_of(&mut self, ty: &Type, owner: &[crate::defs::ModuleId], origin: Origin) {
        // (Each variable of an impl's header with the type the use gives
        // it, by the impl's type: `Box(a)` at `Box(W(Int))`.)
        fn bind(pattern: &Type, ty: &Type, out: &mut Vec<(TyVar, Type)>) {
            match (pattern, ty) {
                (Type::Var(v), ty) => out.push((*v, ty.clone())),
                (Type::Generic(p, ps), Type::Generic(t, ts)) if p == t && ps.len() == ts.len() => {
                    ps.iter().zip(ts).for_each(|(p, t)| bind(p, t, out))
                }
                (Type::Container(p), Type::Container(t)) => {
                    p.parts().zip(t.parts()).for_each(|(p, t)| bind(p, t, out))
                }
                _ => {}
            }
        }
        let found = self.written_impls_reached(ty);
        let tr = TraitKey::builtin("Decode");
        let mut owed: Vec<(BuiltinCheck, Type, Symbol)> = Vec::new();
        for (head, args) in found {
            let subject = Type::Generic(head, args);
            for key in self.impls_fitting(tr, head, Some(&subject), &[]) {
                let Some(pattern) = self.tables.impl_self_types.get(&key) else {
                    continue;
                };
                let mut given = Vec::new();
                bind(&self.apply(pattern), &subject, &mut given);
                for (var, arg) in given {
                    let var = self.rigid_rep_var(var);
                    if !self.impl_decode_vars.contains_key(&var) {
                        continue;
                    }
                    let passer = intern(&format!("{}.decode", head.name));
                    for need in self.impl_place_needs(var) {
                        owed.push((need, arg.clone(), passer));
                    }
                }
            }
        }
        for (need, arg, passer) in owed {
            self.check_builtin_argument(need, &arg, (Some(passer), &[]), owner, origin);
        }
    }

    /// Check `subject`, the type of an argument of a builtin, as `check`
    /// says, for a use at `origin`. The function or method that passes
    /// the type on to the builtin, `passer`, is named in a note, with
    /// the ones it passes it `through`; the
    /// module of the definition that asks it, `owner`, encodes and
    /// decodes its own opaque types (`opaque_encode_refusal`).
    pub(super) fn check_builtin_argument(
        &mut self,
        check: BuiltinCheck,
        subject: &Type,
        (passer, through): (Option<Symbol>, &[Symbol]),
        owner: &[crate::defs::ModuleId],
        origin: Origin,
    ) {
        let ty = canonicalize(self.tables.resolver(), &self.apply(subject));
        // An annotation variable: what the body asks of it, each use of
        // its function asks of the type it gives (`settle_builtin_needs`).
        if let Type::Rigid(r) = ty {
            let key = (self.rigid_rep_var(r.var), self.body_owner);
            let needs = self.builtin_needs.entry(key);
            let needs = needs.or_default();
            // (A need met again only where its type is put is the one
            // need, at the tighter place of the two; but as a body that
            // calls itself at a list of its type meets it round after
            // round, there the place first found is the one owed.)
            let place_kept = self.placing_in_recursion;
            let held_at = (needs.iter()).position(|held| same_need(*held, check.unwritten()));
            if let Some(at) = held_at
                && (place_kept || tighter_place(needs[at], check.unwritten()) == needs[at])
            {
                return;
            }
            // (Given to another module's definition, which gives it to
            // the builtin: that definition is a link, and its module
            // decodes its own opaque types there.)
            let owners: Vec<crate::defs::ModuleId> = (owner.iter().copied())
                .filter(|module| module.builtin_name().is_none())
                .collect();
            // (And the functions it passes it through: `inner` of
            // `outer` giving `W(t)` to `inner`, which gives it to the
            // builtin.)
            let path: Vec<Symbol> = match passer {
                Some(head) => {
                    let (head, links) = passer_path(join_passer_path(head, through));
                    std::iter::once(head).chain(links).collect()
                }
                None => Vec::new(),
            };
            let within = self.owing_within.clone();
            match held_at {
                // (The tighter place, with the way it was found on.)
                Some(at) => {
                    needs[at] = tighter_place(needs[at], check.unwritten());
                    if let Some(slot) = (self.need_paths.get_mut(&key)).and_then(|l| l.get_mut(at))
                    {
                        *slot = path;
                    }
                    if let Some(slot) = (self.need_owners.get_mut(&key)).and_then(|l| l.get_mut(at))
                    {
                        *slot = owners;
                    }
                    if let Some(slot) = (self.need_within.get_mut(&key)).and_then(|l| l.get_mut(at))
                    {
                        *slot = within;
                    }
                }
                None => {
                    needs.push(check.unwritten());
                    self.need_paths.entry(key).or_default().push(path);
                    self.need_owners.entry(key).or_default().push(owners);
                    self.need_within.entry(key).or_default().push(within);
                }
            }
            return;
        }
        if matches!(ty, Type::Var(_) | Type::Error | Type::Never) {
            return;
        }
        // What an encoder is given is encoded at any depth: a type
        // variable in it owes what the whole does (each use of its
        // function, of the type it gives).
        if let BuiltinCheck::Params { builtin } | BuiltinCheck::Encodes { builtin } = check {
            let check = BuiltinCheck::Encodes { builtin };
            self.owe_for_variables_inside(check, &ty, passer, owner, origin);
        }
        let span = origin.span;
        let refusal = match check {
            BuiltinCheck::Decodes {
                builtin,
                decoding,
                written,
            } => self.decode_refusal(&resolve(builtin), decoding, written, &ty, owner, span),
            BuiltinCheck::Connection { builtin } => {
                let names = [
                    self.written_builtin(&resolve(builtin)),
                    self.written_builtin("postgres.PgPool"),
                    self.written_builtin("postgres.PgTx"),
                ];
                connection_refusal(&names, &ty, span)
            }
            // (A statement's parameters are sent encoded as json.)
            BuiltinCheck::Params { builtin } => {
                { params_refusal(&self.written_builtin(&resolve(builtin)), &ty, span) }
                    .or_else(|| self.opaque_encode_refusal(&ty, span, owner))
            }
            BuiltinCheck::Encodes { .. } => self.opaque_encode_refusal(&ty, span, owner),
        };
        let Some(mut diagnostic) = refusal else {
            // A decoded list, option, map or tuple, or a generic type at
            // its arguments: what a type variable in it stands for is
            // decoded too, as a part of it is (`Box(a)` of toml's
            // decoder takes `Int` for `a`; of a CSV row's, a cell).
            // (One directly in an Option, also in a field, is no Option:
            // `a` of `Option(a)`.)
            if let BuiltinCheck::Decodes {
                builtin, decoding, ..
            } = check
            {
                self.owe_impl_places(&ty, owner, origin);
                let nested = match decoding.family {
                    Family::Csv => Decoding::CSV_CELL,
                    family => Decoding {
                        family: family.nested(),
                        primitives: true,
                        in_option: false,
                        depth_room: None,
                        own_args_limited: false,
                        place_only: false,
                    },
                };
                let (outer_room, outer_held) = (decoding.depth_room, decoding.own_args_limited);
                // (The whole way the type took, which the variable's need
                // takes on: `f2` passes it to `f1`, which passes it to
                // `f0`, ...)
                let passer = passer.map(|head| join_passer_path(head, through));
                let outer_place_only = decoding.place_only;
                for (var, in_option, levels) in self.decoded_variables_at(&ty, decoding.family) {
                    // (What else a decoder asks of what the variable stands
                    // for, unless this check asks only where it is put.)
                    if !outer_place_only {
                        let decoding = match in_option {
                            true => nested.in_an_option(),
                            false => nested,
                        };
                        let check = BuiltinCheck::Decodes {
                            builtin,
                            decoding,
                            written: None,
                        };
                        self.owe_for_variable(check, var.clone(), &ty, passer, owner, origin);
                    }
                    // (Where the decoded type puts it, as a check of its own:
                    // a body that calls itself at a list of its type meets it
                    // again one level deeper, and that is the one need.)
                    let unplaced = Decoding {
                        place_only: true,
                        ..nested
                    };
                    let mut decoding =
                        (levels.iter()).fold(unplaced, |d, level| d.with_place(*level));
                    // (This type is held by a field through builtin types: `u`
                    // of `List(u)` given for it is too, `u` of `R(u)` is put
                    // in `R`'s arguments.)
                    if outer_held {
                        let mut places = Vec::new();
                        super::decodable::var_places(&ty, &mut places);
                        for (_, level) in places.iter().filter(|(v, _)| *v == var) {
                            decoding = decoding.with_place(*level);
                        }
                    }
                    // (Where it is put in a field's type arguments, and where
                    // this type is put in turn: `List(u)` given for a `t`
                    // with room 32 leaves `u` 31.)
                    let outer = outer_room.map(|room| {
                        let at = (super::decodable::ARGUMENT_DEPTH_LIMIT + 1)
                            .saturating_sub(usize::from(room));
                        at + super::decodable::level_of(&ty, &var)
                    });
                    let decoding = decoding.with_depth_room(outer);
                    if decoding.depth_room.is_none() && !decoding.own_args_limited {
                        continue;
                    }
                    let check = BuiltinCheck::Decodes {
                        builtin,
                        decoding,
                        written: None,
                    };
                    self.owe_for_variable(check, var, &ty, passer, owner, origin);
                }
            }
            return;
        };
        // One refusal for one type at one place: a definition that gives
        // its type parameter to two decoders that both refuse the type
        // says the first.
        if !self.lacking.insert(self.refused_argument(span, &ty)) {
            return;
        }
        if let Some(passer) = passer {
            let (passer, links) = self.through_let(origin.callee, passer, through.to_vec());
            let builtin = intern(&self.written_builtin(&resolve(check.builtin())));
            diagnostic = diagnostic.with_note(passes_note(passer, &links, builtin));
        }
        // (The bound that passes it on refused the same encoding there:
        // this one, which names the encoder, takes its place.)
        let bound = (span, format!("opaque {}", diagnostic.message));
        if self.lacking.contains(&bound)
            && let Some(earlier) = (self.errors.iter_mut())
                .find(|e| e.span == span && e.message == diagnostic.message && e.notes.is_empty())
        {
            *earlier = diagnostic;
            return;
        }
        // (One error for one refusal at one place: the trait's route said
        // it there first, `toml.parse(s, P(Bool))`'s "the only impl is
        // for ...".)
        // (Nor where the call is refused as needing its type in full, of
        // which this type is made: `R(Self)` of a default's `R { v: self }`;
        // nor for an Option in an Option refused there already, in a type
        // made of it or met one round later: `Pair(Option(Option(Meta)), ..)`
        // of a method that hands `Option(Option(Meta))` on.)
        let nested = option_in_option_named(&diagnostic.message);
        if (self.errors.iter()).any(|e| {
            e.span == span
                && (e.message == diagnostic.message
                    || (e.code == Code::InvalidMethodCall && e.message.contains(" in full here: "))
                    || (nested.is_some() && option_in_option_named(&e.message).is_some()))
        }) {
            return;
        }
        self.errors.push(diagnostic);
    }

    /// Whether `ty` mentions a variable of `open_vars`, also through what
    /// the checker has learnt of its variables.
    pub(super) fn holds_open_vars(&self, ty: &Type) -> bool {
        free_vars_in(ty).into_iter().any(|v| {
            self.open_vars.contains(&v)
                || matches!(self.tables.vars.subst.get(v), Some(Some(resolved))
                    if self.holds_open_vars(resolved))
        })
    }

    /// The error of the decoder `builtin`, which decodes as `decoding`
    /// says, given the type `ty` (a call names it by the alias
    /// `written`, if by one) at `span`, if it has no decoder for it. A
    /// record type, or for json and toml an enum type, of the program is
    /// decoded if each field the decoder would have to fill has a
    /// decoder; the error names the field and its type. A generic type,
    /// an enum given to postgres, a builtin enum, a builtin
    /// container type, or a primitive type given to a decoder that only
    /// decodes records is refused as well. A record or enum type with a
    /// written `json.Decode` impl is decoded by the impl (toml's and
    /// postgres's decoders too: one data layer, one override), and not
    /// looked into, at the top and as the type of a field. A definition
    /// of `owner` decodes that module's opaque types.
    pub(super) fn decode_refusal(
        &self,
        builtin_name: &str,
        decoding: Decoding,
        written: Option<Symbol>,
        ty: &Type,
        owner: &[crate::defs::ModuleId],
        span: Span,
    ) -> Option<Diagnostic> {
        let mut refusal = self.read_refusal(builtin_name, decoding, written, ty, owner, span)?;
        // (A type variable of an unannotated function is shown by the
        // name the code gives it where the type is written: `W(t)`, not
        // `W(_)`.)
        if let Some(name) = self.written_var_name(ty, span) {
            refusal.message = name_holes(&refusal.message, &name);
        }
        Some(match writes(builtin_name) {
            true => as_written(refusal),
            false => refusal,
        })
    }

    /// The name the code at `span` gives the one type variable of `ty`,
    /// a type written there (`t` of `W(t)`, `Page(t, Int)`): none if `ty`
    /// has another number of them, or the text is not written so.
    fn written_var_name(&self, ty: &Type, span: Span) -> Option<String> {
        fn find(ty: &Type, text: &str) -> Option<String> {
            let text = text.trim();
            match ty {
                Type::Var(_) => (!text.is_empty()
                    && text.chars().all(|c| c.is_alphanumeric() || c == '_'))
                .then(|| text.to_string()),
                Type::Generic(_, args) => find_in(args.iter().collect(), text, true),
                Type::Container(Container::Tuple(parts)) => {
                    find_in(parts.iter().collect(), text, false)
                }
                Type::Container(c) => find_in(c.parts().collect(), text, true),
                _ => None,
            }
        }
        // (The parts written inside the outer parentheses, after a name
        // where `named`, apart by the commas at their level.)
        fn find_in(parts: Vec<&Type>, text: &str, named: bool) -> Option<String> {
            let open = text.find('(')?;
            if !named && open != 0 {
                return None;
            }
            let inner = text.get(open + 1..text.len().checked_sub(1)?)?;
            if !text.ends_with(')') {
                return None;
            }
            let mut written = Vec::new();
            let (mut depth, mut from) = (0usize, 0usize);
            for (at, c) in inner.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => depth = depth.checked_sub(1)?,
                    ',' if depth == 0 => {
                        written.push(&inner[from..at]);
                        from = at + 1;
                    }
                    _ => {}
                }
            }
            written.push(&inner[from..]);
            if written.len() != parts.len() {
                return None;
            }
            (parts.into_iter().zip(written))
                .filter(|(part, _)| !free_vars_in(part).is_empty())
                .find_map(|(part, text)| find(part, text))
        }
        let ty = self.apply(ty);
        if free_vars_in(&ty).len() != 1 {
            return None;
        }
        let text = self.source_text.as_deref()?;
        find(&ty, text.get(span.start as usize..span.end as usize)?)
    }

    /// [`Self::decode_refusal`] in a decoder's words.
    fn read_refusal(
        &self,
        builtin_name: &str,
        decoding: Decoding,
        written: Option<Symbol>,
        ty: &Type,
        owner: &[crate::defs::ModuleId],
        span: Span,
    ) -> Option<Diagnostic> {
        let shown_builtin = self.written_builtin(builtin_name);
        // (A generic alias written alone that reaches the decoder through
        // a value, `id(L)`: named as written.)
        let written = written.or_else(|| {
            (self.open_type_arguments.contains(&span))
                .then(|| {
                    (free_vars_in(ty).iter()).find_map(|v| self.open_var_names.get(v).copied())
                })
                .flatten()
        });
        // (What a type variable directly in an Option stands for:
        // `Some(None)` is written as `None` is.)
        if decoding.in_option && head_ref(ty).is_some_and(|head| head.is_builtin("Option")) {
            return Some(option_in_option_refusal(
                &shown_builtin,
                &self.show_type(&Type::option(ty.clone())),
                span,
                decoding.family.help(|n| self.written_builtin(n)),
            ));
        }
        // What a type variable in a field of a CSV row stands for: a
        // cell of the row.
        // (What a type variable stands for, put deep in the type arguments
        // of a type in a field: past the levels a decoder reads there.)
        if (decoding.depth_room).is_some_and(|room| super::decodable::depth(ty) > usize::from(room))
            || (decoding.own_args_limited && super::decodable::holds_too_deep(ty))
        {
            return Some(
                Diagnostic::error(
                    Code::Undecodable,
                    span,
                    format!(
                        "`{shown_builtin}` cannot decode `{}` where the decoded type puts it: \
                         there it is nested too deeply: a decoder reads type arguments {} levels \
                         deep and {} types in all",
                        self.show_type(ty),
                        super::decodable::ARGUMENT_DEPTH_LIMIT,
                        super::shape::thousands(super::decodable::ARGUMENT_SIZE_LIMIT)
                    ),
                )
                .with_help(format!(
                    "write a part of it as `{}` in a field, and decode that value on its own",
                    self.written_builtin("json.Value")
                )),
            );
        }
        // (The rest is another check's.)
        if decoding.place_only {
            return None;
        }
        if (Decoding {
            in_option: false,
            depth_room: None,
            own_args_limited: false,
            place_only: false,
            ..decoding
        }) == Decoding::CSV_CELL
        {
            return self.cell_refusal(&shown_builtin, ty, span);
        }
        // A list, an option, a map with String keys or a tuple
        // (`List(Int)`, `(Int, String)`): a decoder that takes any value
        // reads it as the type of a field, each part as one. (A type
        // with its arguments left open, `List`, is not one type.)
        // (A generic type or alias written alone in the type argument,
        // `L` of `List(L)`, `Box` given to `p(s, type t)` that decodes
        // `List(t)`: it is what is refused, named as written.)
        if self.open_type_arguments.contains(&span)
            && let Some(&(name, head)) = self.bare_written.get(&span)
        {
            match head {
                Some(head) if written != Some(name) => {
                    let part = match head_ref(ty) == Some(head) {
                        true => Some(ty),
                        false => part_with_head(ty, head),
                    };
                    if let Some(part) = part {
                        return self.decode_refusal(
                            builtin_name,
                            decoding,
                            Some(name),
                            part,
                            owner,
                            span,
                        );
                    }
                }
                Some(_) => {}
                // An alias with type parameters of a type with none
                // (`type K(a) = Int`), written alone: a generic type
                // alone, as `L` of `type L(a) = List(a)` is.
                None => {
                    let accepted =
                        decoding.type_arguments(str::to_string, |n| self.written_builtin(n));
                    let help = match decoding.primitives {
                        true => decoding.family.help(|n| self.written_builtin(n)),
                        false => decoding.family.type_argument_help().to_string(),
                    };
                    let message = format!(
                        "`{shown_builtin}` cannot decode `{name}`: its type argument must be {accepted}"
                    );
                    return Some(
                        Diagnostic::error(Code::Undecodable, span, message).with_help(help),
                    );
                }
            }
        }
        // (A part written alone, `List(Box)`: that part is what is
        // refused, as it would be at the top.)
        if self.open_type_arguments.contains(&span)
            && let Some(parts) = decoded_parts(ty)
            && let Some(part) = (parts.into_iter())
                .find(|part| !matches!(part, Type::Var(_)) && self.holds_open_vars(part))
        {
            return self.decode_refusal(builtin_name, decoding, None, part, owner, span);
        }
        // (`None` and `Some(None)` are written alike: no decoder tells
        // them apart.)
        if decoding.primitives && option_in_option(ty) {
            return Some(option_in_option_refusal(
                &shown_builtin,
                &self.show_type(ty),
                span,
                decoding.family.help(|n| self.written_builtin(n)),
            ));
        }
        if decoding.primitives
            && let Some(parts) = decoded_parts(ty)
            && !self.open_type_arguments.contains(&span)
        {
            return (parts.into_iter())
                .find_map(|part| self.part_refusal(builtin_name, decoding, ty, part, owner, span));
        }
        let head = match ty {
            Type::Int | Type::Float | Type::String | Type::Bool => {
                TypeRef::builtin(ty.builtin_name()?)
            }
            // A tuple of types (`json.parse(text, (Int, String))`).
            Type::Container(Container::Tuple(_)) => {
                let accepted = decoding.type_arguments(str::to_string, |n| self.written_builtin(n));
                return Some(
                    Diagnostic::error(
                        Code::Undecodable,
                        span,
                        format!(
                            "`{shown_builtin}` cannot decode `{}`: its type argument must be {accepted}",
                            self.show_type(ty)
                        ),
                    )
                    .with_help(decoding.family.type_argument_help()),
                );
            }
            _ => head_ref(ty)?,
        };
        let family = decoding.family;
        let decodable_types_help = family.help(|n| self.written_builtin(n));
        // What to decode into instead of a type that is no record. A row
        // is decoded into a record of its columns.
        let record_help = family.record_help();
        let generic_help = match family.rows() {
            true => ROW_TYPE_HELP,
            false => decodable_types_help.as_str(),
        };
        // A generic type's arguments (`Box(Int)`; none for `Box`, also
        // where what it was given for them was fixed later).
        let args: &[Type] = match ty {
            Type::Generic(_, args) if !self.open_type_arguments.contains(&span) => args,
            _ => &[],
        };
        // (A type of another module with its module, `time.Date`; an
        // alias by its name; an instance of a generic type with its
        // arguments.)
        let type_name = match written {
            Some(alias) => resolve(alias),
            None if !args.is_empty() && free_vars_in(ty).is_empty() => self.show_type(ty),
            None => self.show_type(&Type::Generic(head, Vec::new())),
        };
        let refusal = |code, message: String, help: &str| {
            Some(Diagnostic::error(code, span, message).with_help(help))
        };
        if crate::defs::builtin_types()
            .get(head.id.0.0 as usize)
            .is_none()
        {
            // A generic type whose arguments are not all known (`Box`, of
            // whatever `a` is): a decoder builds a value of one type, by
            // its structure or by its impl. (Before the enum's help below,
            // which names an impl.) An argument a parameter that holds a
            // type gives where the code runs (`Box(t)`) is known there, as
            // a `type t` parameter's is; a variable only a value's type
            // knows (`Box { v: x }`) is not.
            let open = self.tables.is_generic(head)
                && (args.is_empty()
                    || self.holds_open_vars(ty)
                    || free_vars_in(ty).into_iter().any(|v| !self.held_by_param(v)));
            // (A CSV row is text: there is no JSON to give an impl.)
            if !family.honours_impls() && self.has_decode_impl(head) {
                return refusal(
                    Code::Undecodable,
                    format!(
                        "`{shown_builtin}` cannot decode `{type_name}`: its `{}` impl \
                         reads JSON, and a row of `{shown_builtin}` is text",
                        self.written_builtin("json.Decode")
                    ),
                    record_help,
                );
            }
            if self.has_decode_impl(head) && !open {
                // (Of impls for some instantiations, none for this one,
                // known in full: a parameter holding a type gave it,
                // `boxed(Bool)` of `json.parse(s, Box(t))`.)
                let lacks = free_vars_in(ty).is_empty()
                    && super::inference::rigid_vars(ty).is_empty()
                    && !self.has_decode_impl_at(head, args);
                // (As a decode of it through its trait says: the one impl
                // there is, if one.)
                return lacks.then(|| {
                    let message = match self.only_decode_impl(head) {
                        Some(only) => format!(
                            "type `{}` does not implement trait `{}`: the only impl is for `{}`",
                            self.show_type(ty),
                            self.written_builtin("json.Decode"),
                            self.show_type(&only)
                        ),
                        None => format!(
                            "type '{}' does not implement trait '{}'",
                            self.show_type(ty),
                            self.written_builtin("json.Decode")
                        ),
                    };
                    Diagnostic::error(Code::MissingTraitImpl, span, message)
                });
            }
            // (An opaque type with impls for some instantiations, written
            // alone: refused as a generic type, below.)
            // (Of a CSV row, a field of an opaque type is no cell: the
            // cell's refusal says so, below; a row of one is refused here.)
            let fields_only =
                family == Family::Csv && (self.opaque_outside_of(head, &[self.module])).is_none();
            if !(open && self.has_decode_impl(head))
                && !fields_only
                && let Some(refusal) = self.opaque_decode_refusal(ty, span, owner)
            {
                return Some(refusal);
            }
            let enum_type = self.tables.is_enum(head);
            // Written with its arguments, one of which only a value's type
            // knows (`Box { v: x }` given to a function that decodes its
            // argument's type): refused as a dictionary that needs its
            // type in full is (`refuse_type_without_value`), the variable
            // named by its place among the type's.
            if open
                && !args.is_empty()
                && !self.holds_open_vars(ty)
                && let Some(refusal) = self.in_full_refusal(builtin_name, ty, span)
            {
                return Some(refusal);
            }
            if open {
                let kind = match enum_type {
                    true => "enum",
                    false => "record",
                };
                let message = format!(
                    "`{shown_builtin}` cannot decode `{type_name}`: it is a generic {kind} \
                     type, and a decoder builds a value of one type"
                );
                return refusal(Code::Undecodable, message, generic_help);
            }
            // (A row is decoded into a record of its columns, or by the
            // type's own impl, which the program may write for its enum;
            // not for a generic one.)
            if enum_type && !family.decodes_enums() {
                let help = match self.tables.is_generic(head) {
                    true => generic_help.to_string(),
                    // (A family that gives no impl a value: a record.)
                    false if !family.honours_impls() => record_help.to_string(),
                    false => format!(
                        "declare a record type, or write a `{}` impl for `{}`",
                        self.written_builtin("json.Decode"),
                        self.written_type(head)
                    ),
                };
                return refusal(
                    Code::Undecodable,
                    format!(
                        "`{shown_builtin}` cannot decode `{type_name}`: it is an enum type, and enums have no decoder"
                    ),
                    &help,
                );
            }
            // A toml document is a table: of an enum, only a variant
            // with fields is one.
            if enum_type
                && decoding == Decoding::TOML_RECORD
                && (self.tables.enums.get(&head))
                    .is_some_and(|info| info.variants.iter().all(|v| v.field_types.is_empty()))
            {
                return refusal(
                    Code::Undecodable,
                    format!(
                        "`{shown_builtin}` cannot decode `{type_name}`: a toml document is a \
                         table, and no variant of `{}` has fields",
                        self.show_type(&Type::Generic(head, Vec::new()))
                    ),
                    record_help,
                );
            }
            let found = self.undecodable_field(
                head,
                args,
                family,
                &mut Default::default(),
                &mut Vec::new(),
            )?;
            let (place, has, kind) = match found.in_variant {
                true => ("variant", "a field of type", "an enum"),
                false => ("field", "type", "a record"),
            };
            let owner = if found.nested {
                format!(" of `{}`, {kind} type nested in it,", found.record)
            } else {
                String::new()
            };
            let part = if found.grows {
                "which grows with every level".to_string()
            } else if found.deep {
                format!(
                    "{NESTED_TOO_DEEPLY}: a decoder reads type arguments {} levels deep \
                     and {} types in all",
                    super::decodable::ARGUMENT_DEPTH_LIMIT,
                    super::shape::thousands(super::decodable::ARGUMENT_SIZE_LIMIT)
                )
            } else if found.many {
                format!(
                    "{NESTED_TOO_DEEPLY}: a decoder reads {} types at their arguments in one \
                     decoded type",
                    super::shape::thousands(super::decodable::INSTANCE_LIMIT)
                )
            } else if found.part == found.field_type {
                "which has no decoder".to_string()
            } else if found.part.starts_with("a ") || found.part.starts_with("an ") {
                // (What a family has no form for, said in words: `a list`
                // in a cell of a CSV row.)
                format!("and {} has no decoder", found.part)
            } else {
                format!("and `{}` has no decoder", found.part)
            };
            let part = match found.map_key {
                true => format!("{part}, as {MAP_KEY}"),
                false => part,
            };
            let help = match found.part.as_str() {
                OPTION_IN_OPTION => OPTION_IN_OPTION_HELP.to_string(),
                _ if found.deep || found.many => format!(
                    "write a part of it as `{}` in a field, and decode that value on its own",
                    self.written_builtin("json.Value")
                ),
                "Bytes" => format!("{decodable_types_help}{}", family.bytes_help()),
                _ => decodable_types_help.clone(),
            };
            // (A type with a variable of an unannotated function written in
            // it, `T0(t)`: shown whole, its variable by that name below.)
            let type_name = match written.is_none() && self.written_var_name(ty, span).is_some() {
                true => self.show_type(ty),
                false => type_name,
            };
            return refusal(
                Code::Undecodable,
                format!(
                    "`{shown_builtin}` cannot decode `{type_name}`: {place} `{}`{owner} has {has} `{}`, {part}",
                    found.field, found.field_type
                ),
                &help,
            );
        }
        if head.id == crate::typeinfo::ty::JSON_VALUE {
            if decoding.json_value() {
                return None;
            }
            return refusal(
                Code::Undecodable,
                format!(
                    "`{shown_builtin}` cannot decode `{}`, {JSON_VALUE_ELSEWHERE}",
                    self.written_builtin("json.Value")
                ),
                record_help,
            );
        }
        if !crate::typeinfo::builtin_type(head.id).variants().is_empty() {
            let why = match family.decodes_enums() {
                true => "it is a builtin enum type, which has no decoder",
                false => "it is an enum type, and enums have no decoder",
            };
            return refusal(
                Code::Undecodable,
                format!("`{shown_builtin}` cannot decode `{type_name}`: {why}"),
                record_help,
            );
        }
        // Builtin types, by their declaration. A decoder that takes a
        // primitive type decodes `Int`, `Float`, `String` and `Bool`;
        // the others, and every decoder given a container type such as
        // `List`, need a record type (or `json.Value`).
        let builtin = crate::defs::builtin_types()[head.id.0.0 as usize].0;
        let is_primitive = crate::module::BUILTIN_PRIMITIVE_NAMES.contains(&builtin);
        let is_container = crate::module::BUILTIN_GENERIC_CONTAINER_NAMES.contains(&builtin);
        if is_container || (is_primitive && !decoding.primitives) {
            let accepted = decoding.type_arguments(str::to_string, |n| self.written_builtin(n));
            // A container type the call gives its arguments by its
            // arguments (`List(Int)`).
            let type_name = match written.is_none()
                && free_vars_in(ty).is_empty()
                && !self.open_type_arguments.contains(&span)
            {
                true => self.show_type(ty),
                false => type_name,
            };
            // `toml.parse` reads a list or a map with a function of its
            // own; a decoder that takes any value, the containers of the
            // field types.
            let module = (builtin_name.strip_suffix(".parse")).filter(|_| !family.rows());
            let help = match (module, ty) {
                _ if decoding.primitives => family.help(|n| self.written_builtin(n)),
                (Some(module), Type::Container(Container::List(_))) => {
                    format!("use `{module}.parse_list` for a list")
                }
                (Some(module), Type::Container(Container::Map(..))) => {
                    format!("use `{module}.parse_map` for a map")
                }
                _ => family.type_argument_help().to_string(),
            };
            let why = match decoding.primitives && map_with_other_keys(ty) {
                true => MAP_KEY.to_string(),
                false => format!("its type argument must be {accepted}"),
            };
            return refusal(
                Code::Undecodable,
                format!("`{shown_builtin}` cannot decode `{type_name}`: {why}"),
                &help,
            );
        }
        // Any other builtin type (`time.DateTime`, `Bytes`, `regex.Regex`)
        // is no type argument of a decoder; a decoder decodes some of
        // them as the type of a record's field.
        if !is_primitive {
            let accepted = decoding.type_arguments(str::to_string, |n| self.written_builtin(n));
            // (By the type's own name, `time.DateTime`: the name shown is
            // the file's, `DateTime` after `import time.{ DateTime }`.)
            let own = match crate::defs::builtin_types().get(head.id.0.0 as usize) {
                Some((name, Some(module))) => format!("{module}.{name}"),
                Some((name, None)) => name.to_string(),
                None => type_name.clone(),
            };
            let decoded = (family.leaves().iter()).any(|leaf| leaf.name() == own)
                || [crate::typeinfo::ty::INSTANT, crate::typeinfo::ty::DURATION].contains(&head.id);
            let help = match decoded {
                true => {
                    // (A field named as what it holds.)
                    let field = match head.id == crate::typeinfo::ty::DURATION {
                        true => "timeout",
                        false => "at",
                    };
                    format!(
                        "a decoder decodes a `{type_name}` as the type of a record's field: \
                         `type R {{ {field}: {type_name} }}`"
                    )
                }
                false => family.type_argument_help().to_string(),
            };
            return refusal(
                Code::Undecodable,
                format!(
                    "`{shown_builtin}` cannot decode `{type_name}`: its type argument must be {accepted}"
                ),
                &help,
            );
        }
        None
    }

    /// The refusal of a use at `span` that gives `builtin_name` the type
    /// `ty` with a variable only a value's type knows (`Box { v: x }`
    /// given to a function that decodes its argument's type), as a
    /// dictionary that needs its type in full is refused
    /// (`refuse_type_without_value`), the variable named by its place
    /// among the type's.
    pub(super) fn in_full_refusal(
        &self,
        builtin_name: &str,
        ty: &Type,
        span: Span,
    ) -> Option<Diagnostic> {
        let shown_builtin = self.written_builtin(builtin_name);
        let mut letters = (b'a'..=b'z').map(|letter| char::from(letter).to_string());
        let names: HashMap<TyVar, Type> = (free_vars_in(ty).into_iter())
            .map(|var| {
                let name = intern(&letters.next().unwrap_or_else(|| "_".to_string()));
                (var, Type::Rigid(crate::types::RigidId { var, name }))
            })
            .collect();
        let unheld: Vec<Symbol> = (free_vars_in(ty).into_iter())
            .filter(|v| !self.held_by_param(*v))
            .filter_map(|v| match names.get(&v) {
                Some(Type::Rigid(r)) => Some(r.name),
                _ => None,
            })
            .collect();
        if unheld.is_empty() {
            return None;
        }
        let (said, help) = super::inference::known_only_by_type(&unheld, &unheld);
        let message = format!(
            "`{shown_builtin}` needs the type `{}` in full here: {said}",
            self.show_type(&substitute_vars(ty, &names))
        );
        let diagnostic = Diagnostic::error(Code::InvalidMethodCall, span, message);
        Some(match help {
            Some(help) => diagnostic.with_help(help),
            None => diagnostic,
        })
    }

    /// The error of the decoder `builtin`, which decodes as `decoding`
    /// says, given `whole` at `span`, if `part` of it, a type its list,
    /// option, map or tuple holds, has no decoder: a record or enum type
    /// as the decoder judges it given that type.
    fn part_refusal(
        &self,
        builtin: &str,
        decoding: Decoding,
        whole: &Type,
        part: &Type,
        owner: &[crate::defs::ModuleId],
        span: Span,
    ) -> Option<Diagnostic> {
        let shown_builtin = self.written_builtin(builtin);
        use crate::builtins::registry::decoding::Leaf;
        use crate::typeinfo::ty as bt;
        let family = decoding.family.nested();
        if option_in_option(part) {
            return Some(option_in_option_refusal(
                &shown_builtin,
                &self.show_type(whole),
                span,
                decoding.family.help(|n| self.written_builtin(n)),
            ));
        }
        let leaf = match part {
            // (What a type variable stands for owes the check: see
            // `check_builtin_argument`.)
            Type::Var(_) | Type::Rigid(_) | Type::Error | Type::Never => return None,
            Type::Int => Some(Leaf::Int),
            Type::Float => Some(Leaf::Float),
            Type::String => Some(Leaf::String),
            Type::Bool => Some(Leaf::Bool),
            Type::Generic(t, args) if args.is_empty() => match t.id {
                id if id == bt::DATE => Some(Leaf::Date),
                id if id == bt::TIME => Some(Leaf::Time),
                id if id == bt::DATE_TIME => Some(Leaf::DateTime),
                id if id == bt::JSON_VALUE => Some(Leaf::JsonValue),
                id if id == TypeRef::builtin("Bytes").id => Some(Leaf::Bytes),
                id if id == TypeRef::builtin("Url").id => Some(Leaf::Url),
                _ => None,
            },
            _ => None,
        };
        // A type with impls for some instantiations only, none of them
        // this one: no decoder has it. (Nor of an annotation's type
        // variable, `Box(t)`: no bound can say it has one. A variable of
        // a body with no annotations is the use's to decide.)
        let no_instance = match part {
            Type::Generic(t, args) => {
                free_vars_in(part).is_empty()
                    && self.has_decode_impl(*t)
                    && !self.has_decode_impl_at(*t, args)
            }
            _ => false,
        };
        match (leaf, decoded_parts(part), part) {
            (Some(leaf), ..) if family.decodes(leaf) => None,
            // The records of time a decoder reads back as records.
            (None, None, Type::Generic(t, args))
                if args.is_empty() && (t.id == bt::INSTANT || t.id == bt::DURATION) =>
            {
                None
            }
            (None, Some(parts), _) => (parts.into_iter())
                .find_map(|inner| self.part_refusal(builtin, decoding, whole, inner, owner, span)),
            // A record or enum type of the program.
            (None, None, Type::Generic(t, _))
                if !no_instance
                    && crate::defs::builtin_types()
                        .get(t.id.0.0 as usize)
                        .is_none() =>
            {
                let decoding = Decoding {
                    family,
                    primitives: true,
                    in_option: false,
                    depth_room: None,
                    own_args_limited: false,
                    place_only: false,
                };
                let refusal = self.decode_refusal(builtin, decoding, None, part, owner, span)?;
                // (Needed in full: the whole type the use gives, its list
                // too, `List(Box(Option(a)))`.)
                match refusal.code == Code::InvalidMethodCall {
                    true => self.in_full_refusal(builtin, whole, span).or(Some(refusal)),
                    false => Some(refusal),
                }
            }
            _ => {
                let help = match leaf {
                    Some(Leaf::Bytes) => format!(
                        "{}{}",
                        family.help(|n| self.written_builtin(n)),
                        family.bytes_help()
                    ),
                    _ => family.help(|n| self.written_builtin(n)),
                };
                Some(
                    Diagnostic::error(
                        Code::Undecodable,
                        span,
                        format!(
                            "`{shown_builtin}` cannot decode `{}`: `{}` has no decoder{}",
                            self.show_type(whole),
                            self.show_type(part),
                            match (map_with_other_keys(part), part) {
                                (true, _) => format!(", as {MAP_KEY}"),
                                // (As a decode of it at the top says.)
                                (false, Type::Generic(head, _)) if no_instance => {
                                    match self.only_decode_impl(*head) {
                                        Some(only) => format!(
                                            ": the only impl is for `{}`",
                                            self.show_type(&only)
                                        ),
                                        None => String::new(),
                                    }
                                }
                                (false, _) => String::new(),
                            }
                        ),
                    )
                    .with_help(help),
                )
            }
        }
    }

    /// The type variables in `ty`, a type given to a decoder of
    /// `family` that has a decoder, whose types the decoder decodes too
    /// (`decoded_variables`), each with whether it is directly in an
    /// `Option` there or in a field of a type in it (`x: Option(a)` of
    /// `R(t)`). Of a CSV row, the variables its fields are, or are an
    /// `Option` of: each is a cell.
    /// With each, how many levels into the type arguments of a type in a
    /// field the decoded type puts it at most (`2` of `c` in `next:
    /// N(List(c))`), if it puts it in any.
    fn decoded_variables_at(&self, ty: &Type, family: Family) -> Vec<(Type, bool, Vec<usize>)> {
        fn is_var(ty: &Type) -> bool {
            matches!(ty, Type::Var(_) | Type::Rigid(_))
        }
        let mut out: Vec<(Type, bool, Vec<usize>)> = Vec::new();
        let mut add = |var: &Type, in_option: bool, levels: Vec<usize>| match (out.iter_mut())
            .find(|(v, ..)| v == var)
        {
            Some((_, flag, held)) => {
                *flag |= in_option;
                held.extend(levels);
            }
            None => out.push((var.clone(), in_option, levels)),
        };
        if family == Family::Csv {
            if let Type::Generic(head, args) = ty {
                let walk = &mut super::json_decode::FieldWalk::default();
                let (fields, _) = (self.structure_fields(*head, args, walk)).unwrap_or_default();
                for (field, _) in fields {
                    match self.apply(&field) {
                        var if is_var(&var) => add(&var, false, Vec::new()),
                        Type::Generic(option, inner) if option.is_builtin("Option") => (inner
                            .iter())
                        .filter(|t| is_var(t))
                        .for_each(|var| add(var, true, Vec::new())),
                        _ => {}
                    }
                }
            }
            return out;
        }
        let under = self.vars_under_options(ty);
        let (mut levels, grew) = self.var_levels_of(ty);
        // (A type that grows is refused where it is decoded: no use owes
        // more of it.)
        if grew {
            levels.clear();
        }
        for var in self.read_variables(ty) {
            let in_option = under.contains(&var);
            let mut placed: Vec<usize> = (levels.iter())
                .filter(|(v, _)| *v == var)
                .map(|(_, level)| *level)
                .collect();
            placed.sort_unstable();
            placed.dedup();
            add(&var, in_option, placed);
        }
        out
    }

    /// Each type variable in `ty`, a decoded type, that it puts in the
    /// type arguments of a record or enum type in a field (its own or of
    /// a type nested in it), with how many levels in (`1` of `c` in
    /// `next: N(c)`), into `out`: what `undecodable_field`'s depth
    /// limit counts once the variable is given.
    pub(super) fn var_levels_in_fields(
        &self,
        ty: &Type,
        out: &mut Vec<(Type, usize)>,
        seen: &mut super::json_decode::FieldWalk,
    ) {
        // (A type that names no variable puts none anywhere.)
        if !super::decodable::holds_variable(ty) {
            return;
        }
        match self.apply(ty) {
            Type::Generic(head, args) => {
                let top = seen.at_top();
                if !top && !is_builtin_type(head) && !self.has_decode_impl(head) {
                    for arg in &args {
                        super::decodable::var_levels(&self.apply(arg), 1, out);
                    }
                }
                for arg in &args {
                    match top {
                        true => self.var_levels_in_fields(arg, out, &mut Default::default()),
                        false => self.var_levels_in_fields(arg, out, seen),
                    }
                }
                self.through_structure(head, &args, seen, |field, seen| {
                    // (Where the field itself puts a variable: `x: c`,
                    // `x: List(c)`, `x: N(c)`.)
                    super::decodable::var_places(&self.apply(field), out);
                    self.var_levels_in_fields(field, out, seen);
                    None::<()>
                });
            }
            Type::Container(c) => c
                .parts()
                .for_each(|part| self.var_levels_in_fields(part, out, seen)),
            _ => {}
        }
    }

    /// The type variables directly in an `Option` in `ty`, a decoded
    /// type, or in a field of a type in it, into `out`.
    pub(super) fn vars_in_options(
        &self,
        ty: &Type,
        out: &mut Vec<Type>,
        seen: &mut super::json_decode::FieldWalk,
    ) {
        // (A type that names no variable has none in an Option.)
        if !super::decodable::holds_variable(ty) {
            return;
        }
        match self.apply(ty) {
            Type::Generic(head, args) => {
                if head.is_builtin("Option") {
                    (args.iter())
                        .filter(|arg| matches!(arg, Type::Var(_) | Type::Rigid(_)))
                        .for_each(|arg| out.push(arg.clone()));
                }
                let top = seen.at_top();
                for arg in &args {
                    match top {
                        true => self.vars_in_options(arg, out, &mut Default::default()),
                        false => self.vars_in_options(arg, out, seen),
                    }
                }
                self.through_structure(head, &args, seen, |field, seen| {
                    self.vars_in_options(field, out, seen);
                    None::<()>
                });
            }
            Type::Container(c) => c
                .parts()
                .for_each(|part| self.vars_in_options(part, out, seen)),
            _ => {}
        }
    }

    /// The error of the CSV decoder `shown_builtin` (as the file writes
    /// it) given `ty` at `span` for a cell of a row (`Decoding::CSV_CELL`):
    /// a cell is one leaf, or empty for an `Option` of one.
    fn cell_refusal(&self, shown_builtin: &str, ty: &Type, span: Span) -> Option<Diagnostic> {
        let family = Family::Csv;
        let mut nested = Vec::new();
        let part = match self
            .tables
            .decoded_field_type(ty, &type_variables(ty), &mut nested)
        {
            Err(part) => format!("`{}`", self.show_type(&part)),
            Ok(field_type) => match family.lacks(&field_type) {
                Some(part) if part.starts_with("a ") || part.starts_with("an ") => part.to_string(),
                Some(leaf) => format!("`{}`", self.written_builtin(leaf)),
                // (A row has no form for an enum.)
                None => {
                    let (enum_type, _) = (nested.iter()).find(|(t, _)| self.tables.is_enum(*t))?;
                    format!("`{}`", self.written_type(*enum_type))
                }
            },
        };
        let message = format!(
            "`{shown_builtin}` cannot decode `{}` in a field of a row: {part} has no decoder",
            self.show_type(ty)
        );
        Some(
            Diagnostic::error(Code::Undecodable, span, message)
                .with_help(family.help(|n| self.written_builtin(n))),
        )
    }

    /// The first field that `family` cannot decode, in the record or
    /// enum type `record` at its type arguments `args` (none for a type
    /// without parameters) or in a record or enum type nested in it
    /// (which `family.nested()` decodes). `None` if there is none. A
    /// type variable in a field is what a use gives (it owes the check
    /// of what it stands for). A nested type with a written
    /// `json.Decode` impl is the impl's to decode: it is not looked
    /// into, and an enum type with one is decoded where a family
    /// decodes no enum (a postgres row's field).
    /// `way`: the instances the walk is inside (`decodable::Way`).
    fn undecodable_field(
        &self,
        record: TypeRef,
        args: &[Type],
        family: Family,
        seen: &mut super::decodable::Instances,
        way: &mut super::decodable::Way,
    ) -> Option<UndecodableField> {
        if !seen.insert(record.id, args, family) {
            return None;
        }
        way.push(super::decodable::step(record.id, args));
        let found = self.undecodable_field_in(record, args, family, seen, way);
        way.pop();
        found
    }

    /// [`Self::undecodable_field`] of an instance not looked into before,
    /// `way` ending with it.
    fn undecodable_field_in(
        &self,
        record: TypeRef,
        args: &[Type],
        family: Family,
        seen: &mut super::decodable::Instances,
        way: &mut super::decodable::Way,
    ) -> Option<UndecodableField> {
        let in_variant = self.tables.is_enum(record);
        let fields = match in_variant {
            // (Each field of each variant, by the variant's name.)
            true => (self.tables.decoded_variant_fields(record, args).into_iter())
                .flat_map(|(name, types)| types.into_iter().map(move |ty| (name, ty)))
                .collect(),
            false => self.tables.decoded_record_fields(record, args),
        };
        // (And as the type declares them, over its parameters.)
        let declared: Vec<Type> = match in_variant {
            true => (self.tables.decoded_variant_fields(record, &[]).into_iter())
                .flat_map(|(_, types)| types)
                .collect(),
            false => (self.tables.decoded_record_fields(record, &[]).into_iter())
                .map(|(_, ty)| ty)
                .collect(),
        };
        // (A generic type by its arguments: `Box(Set(Int))`.)
        // (Shown only for a refusal: a type may hold thousands.)
        let record_shown = || match args.is_empty() {
            true => resolve(record.name),
            false => self.show_type(&Type::Generic(record, args.to_vec())),
        };
        let params = self.tables.type_params(record);
        for ((field, ty), declared) in fields.into_iter().zip(declared) {
            // (A field whose declared type names no parameter, `f:
            // Option(T(W(Int)))`, holds the same instances at every
            // argument: they do not grow, however many such fields.)
            let constant = self.tables.names_no_param(&declared, &params);
            // A type that is unknown where the field writes it is that
            // error alone.
            if ty.holds_error() {
                continue;
            }
            let mut nested = Vec::new();
            let mut map_key = false;
            let variables = type_variables(&ty);
            let lacking = match self.tables.decoded_field_type(&ty, &variables, &mut nested) {
                Err(part) => {
                    map_key = map_with_other_keys(&part);
                    Some(self.show_type(&part))
                }
                Ok(field_type) => (family
                    .lacks(&field_type)
                    .map(|leaf| self.written_builtin(leaf)))
                .or_else(|| {
                    let (enum_type, _) = (nested.iter()).find(|(t, args)| {
                        self.tables.is_enum(*t)
                            && !(seen.has_impl(t.id, || self.has_decode_impl(*t))
                                && self.has_decode_impl_at(*t, args))
                    })?;
                    (!family.decodes_enums()).then(|| self.written_type(*enum_type))
                }),
            };
            if let Some(part) = lacking {
                return Some(UndecodableField {
                    record: record_shown(),
                    field: resolve(field),
                    in_variant,
                    field_type: self.show_type(&ty),
                    part,
                    map_key,
                    nested: false,
                    grows: false,
                    deep: false,
                    many: false,
                });
            }
            for (nested_record, nested_args) in nested {
                let family = family.nested();
                let has_impl =
                    seen.has_impl(nested_record.id, || self.has_decode_impl(nested_record));
                if has_impl && self.has_decode_impl_at(nested_record, &nested_args) {
                    continue;
                }
                // (A type with impls for some instantiations only, none
                // of them this one: no decoder has it.)
                if has_impl {
                    let part = Type::Generic(nested_record, nested_args.clone());
                    return Some(UndecodableField {
                        record: record_shown(),
                        field: resolve(field),
                        in_variant,
                        field_type: self.show_type(&ty),
                        part: self.show_type(&part),
                        map_key: false,
                        nested: false,
                        grows: false,
                        deep: false,
                        many: false,
                    });
                }
                let grows = !constant
                    && super::decodable::grows_on(
                        way,
                        nested_record.id,
                        &nested_args,
                        self.type_grows(nested_record),
                    );
                // A type holding more types at their arguments than a
                // decoder looks into: the field that passed the count.
                if seen.len() >= super::decodable::INSTANCE_LIMIT
                    && !seen.contains(nested_record.id, &nested_args, family)
                {
                    return Some(UndecodableField {
                        record: record_shown(),
                        field: resolve(field),
                        in_variant,
                        field_type: self.show_type(&ty),
                        part: String::new(),
                        map_key: false,
                        nested: false,
                        grows: false,
                        deep: false,
                        many: true,
                    });
                }
                // A type written deeper than a decoder looks: the field
                // at the type's arguments.
                if super::decodable::too_deep(&nested_args) && !grows {
                    return Some(UndecodableField {
                        record: record_shown(),
                        field: resolve(field),
                        in_variant,
                        field_type: self.show_type(&ty),
                        part: String::new(),
                        map_key: false,
                        nested: false,
                        grows: false,
                        deep: true,
                        many: false,
                    });
                }
                // This field gives a type ever deeper arguments: the type
                // that declares it, the field as it declares it.
                if grows {
                    return Some(UndecodableField {
                        record: resolve(record.name),
                        field: resolve(field),
                        in_variant,
                        field_type: self.show_type(
                            &self.with_names(&declared, &self.tables.named_type_params(record)),
                        ),
                        part: String::new(),
                        map_key: false,
                        nested: false,
                        grows: true,
                        deep: false,
                        many: false,
                    });
                }
                if let Some(found) =
                    self.undecodable_field(nested_record, &nested_args, family, seen, way)
                {
                    return Some(UndecodableField {
                        nested: true,
                        ..found
                    });
                }
            }
        }
        None
    }
}

/// Whether the need `held` of a variable stands for `check`: the same
/// check, also where they differ only in where a field puts the type
/// (`unplaced`), if both ask only that (`Decoding::place_only`) or
/// neither does. (A need that asks the type whole asks nothing of where
/// it is put: a need of the place beside it is one of its own.)
pub(super) fn same_need(
    held: crate::types::BuiltinCheck,
    check: crate::types::BuiltinCheck,
) -> bool {
    let place_only = |check| match check {
        crate::types::BuiltinCheck::Decodes { decoding, .. } => decoding.place_only,
        _ => false,
    };
    unplaced(held) == unplaced(check) && place_only(held) == place_only(check)
}

/// Of two needs that are one (`same_need`), the one at the tighter
/// place: the least depth room of the two, its own arguments limited if
/// either's are.
pub(super) fn tighter_place(
    held: crate::types::BuiltinCheck,
    check: crate::types::BuiltinCheck,
) -> crate::types::BuiltinCheck {
    use crate::types::BuiltinCheck::Decodes;
    match (held, check) {
        (
            Decodes {
                builtin,
                decoding,
                written,
            },
            Decodes { decoding: new, .. },
        ) => {
            let depth_room = match (decoding.depth_room, new.depth_room) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            Decodes {
                builtin,
                decoding: Decoding {
                    depth_room,
                    own_args_limited: decoding.own_args_limited || new.own_args_limited,
                    ..decoding
                },
                written,
            }
        }
        (held, _) => held,
    }
}

/// `check` without where a field puts its type (`Decoding::depth_room`,
/// `own_args_limited`): two needs that differ only there are one.
pub(super) fn unplaced(check: crate::types::BuiltinCheck) -> crate::types::BuiltinCheck {
    match check {
        crate::types::BuiltinCheck::Decodes {
            builtin,
            decoding,
            written,
        } => crate::types::BuiltinCheck::Decodes {
            builtin,
            decoding: Decoding {
                depth_room: None,
                own_args_limited: false,
                place_only: false,
                ..decoding
            },
            written,
        },
        other => other,
    }
}

/// The type variables in `ty`, at any depth: those a decoded field
/// type holds where a use of a generic type gives them (`Box(a)`).
fn type_variables(ty: &Type) -> Vec<Type> {
    fn walk(ty: &Type, out: &mut Vec<Type>) {
        match ty {
            Type::Var(_) | Type::Rigid(_) if !out.contains(ty) => out.push(ty.clone()),
            Type::Generic(_, ts) => ts.iter().for_each(|t| walk(t, out)),
            Type::Container(c) => c.parts().for_each(|t| walk(t, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(ty, &mut out);
    out
}

/// The error of the postgres function `builtin_name` given the
/// connection of the type `ty` at `span`, if it is no `PgPool` and no
/// `PgTx`.
fn connection_refusal(names: &[String; 3], ty: &Type, span: Span) -> Option<Diagnostic> {
    let [builtin, pool, tx] = names;
    match ty {
        Type::Generic(t, _)
            if t.id == crate::typeinfo::ty::PG_POOL || t.id == crate::typeinfo::ty::PG_TX =>
        {
            None
        }
        _ => Some(Diagnostic::error(
            Code::TypeMismatch,
            span,
            format!("the connection of `{builtin}` must be a {pool} or a {tx}"),
        )),
    }
}

/// The error of the postgres function `builtin_name` given the
/// parameters of the type `ty` at `span`, if they are no tuple and not
/// `()` (`(id)` is `id`: the help says to write `(id,)`).
fn params_refusal(builtin_name: &str, ty: &Type, span: Span) -> Option<Diagnostic> {
    match ty {
        Type::Container(Container::Tuple(_)) | Type::Unit => None,
        other => Some(
            Diagnostic::error(
                Code::TypeMismatch,
                span,
                format!(
                    "the parameters of `{builtin_name}` must be a tuple, got `{}`",
                    shown(other)
                ),
            )
            .with_help("write (id,)"),
        ),
    }
}

/// Whether `t` is a builtin type, no type of the program.
fn is_builtin_type(t: TypeRef) -> bool {
    crate::defs::builtin_types()
        .get(t.id.0.0 as usize)
        .is_some()
}

/// The types a list, an option, a map with String keys or a tuple `ty`
/// holds, which a decoder reads as the types of fields; `None` for any
/// other type.
pub(super) fn decoded_parts(ty: &Type) -> Option<Vec<&Type>> {
    match ty {
        Type::Container(Container::List(t)) => Some(vec![&**t]),
        Type::Container(Container::Map(k, v)) if matches!(**k, Type::String) => Some(vec![&**v]),
        // (A map whose key a later use decides, `#{}`: its key is a part
        // that use must make `String`.)
        Type::Container(Container::Map(k, v)) if matches!(**k, Type::Var(_)) => {
            Some(vec![&**k, &**v])
        }
        Type::Container(Container::Tuple(ts)) if !ts.is_empty() => Some(ts.iter().collect()),
        Type::Generic(t, args) if t.id == crate::typeinfo::ty::OPTION && args.len() == 1 => {
            Some(vec![&args[0]])
        }
        _ => None,
    }
}

/// A walk of `TypeChecker::read_params`: the types it is inside, and
/// what each type it answered reads.
#[derive(Default)]
struct ReadParams {
    visiting: Vec<TypeRef>,
    known: HashMap<TypeRef, Vec<bool>>,
}

impl TypeChecker {
    /// The type variables among the types a list, an option, a map with
    /// String keys or a tuple `ty` holds, or a generic record or enum
    /// type of the program is given (`Box(a)`) at a parameter a field
    /// reads (`b` of `type P(a, b) { x: b }`; `a` is no part of what is
    /// decoded), at any depth through these.
    pub(super) fn read_variables(&self, ty: &Type) -> Vec<Type> {
        let parts: Vec<&Type> = match ty {
            Type::Generic(t, args) if !args.is_empty() && !is_builtin_type(*t) => {
                let read = self.read_params(*t, &mut Default::default());
                (args.iter().enumerate())
                    .filter(|(at, _)| read.get(*at).copied().unwrap_or(true))
                    .map(|(_, arg)| arg)
                    .collect()
            }
            _ => decoded_parts(ty).unwrap_or_default(),
        };
        let mut out = Vec::new();
        for part in parts {
            match part {
                Type::Var(_) | Type::Rigid(_) => out.push(part.clone()),
                _ => out.extend(self.read_variables(part)),
            }
        }
        out
    }

    /// Of each parameter of the record or enum type `head`, whether a
    /// decoder of it reads what the parameter is given: whether a field
    /// names it where a decoder reads it (itself, in a list, an option, a
    /// map or a tuple, or at a parameter of a type of the program that
    /// reads it). All of a type with a written `json.Decode` impl, which
    /// reads what it reads, or one met again on the way. Each type's
    /// answer is taken once (`ReadParams`): a type whose fields hold the
    /// next one twice would ask it twice as often with every level.
    fn read_params(&self, head: TypeRef, walk: &mut ReadParams) -> Vec<bool> {
        fn mark(
            checker: &TypeChecker,
            ty: &Type,
            params: &[TyVar],
            read: &mut [bool],
            visiting: &mut ReadParams,
        ) {
            match ty {
                Type::Var(v) => {
                    if let Some(at) = params.iter().position(|p| p == v) {
                        read[at] = true;
                    }
                }
                Type::Generic(t, args) if !is_builtin_type(*t) && !args.is_empty() => {
                    let inner = checker.read_params(*t, visiting);
                    for (at, arg) in args.iter().enumerate() {
                        if inner.get(at).copied().unwrap_or(true) {
                            mark(checker, arg, params, read, visiting);
                        }
                    }
                }
                Type::Generic(_, args) => args
                    .iter()
                    .for_each(|arg| mark(checker, arg, params, read, visiting)),
                Type::Container(c) => c
                    .parts()
                    .for_each(|part| mark(checker, part, params, read, visiting)),
                // (Any other type naming a parameter: as read.)
                other => {
                    for var in free_vars_in(other) {
                        if let Some(at) = params.iter().position(|p| *p == var) {
                            read[at] = true;
                        }
                    }
                }
            }
        }
        if let Some(known) = walk.known.get(&head) {
            return known.clone();
        }
        let params = self.tables.type_params(head);
        if walk.visiting.contains(&head) || self.has_decode_impl(head) {
            return vec![true; params.len()];
        }
        walk.visiting.push(head);
        let mut read = vec![false; params.len()];
        for (field, _) in self.tables.decoded_fields(head, &[]) {
            mark(self, &field, &params, &mut read, walk);
        }
        walk.visiting.pop();
        walk.known.insert(head, read.clone());
        read
    }
}

/// The head of `ty`, a type named by one: `Box` of `Box(Int)`, `List` of
/// `List(Int)`.
pub(super) fn head_ref(ty: &Type) -> Option<TypeRef> {
    match ty {
        Type::Generic(t, _) => Some(*t),
        _ => Some(ty.container_head()?.type_ref()),
    }
}

/// The first part of `ty` below its top whose head is `head`.
fn part_with_head(ty: &Type, head: TypeRef) -> Option<&Type> {
    let parts: Vec<&Type> = match ty {
        Type::Container(Container::Tuple(ts)) => ts.iter().collect(),
        _ => ty.head_and_args().map(|(_, args)| args).unwrap_or_default(),
    };
    (parts.iter().copied())
        .find(|part| head_ref(part) == Some(head))
        .or_else(|| {
            parts
                .into_iter()
                .find_map(|part| part_with_head(part, head))
        })
}
