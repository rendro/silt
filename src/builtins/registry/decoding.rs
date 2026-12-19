//! What the decoding builtins decode: the one description that the
//! checker's check of a decoder's type argument, its help texts, the
//! decoders' refusals at run time and the reference pages read.
//!
//! A decoding builtin's row (`json.parse`, `toml.parse_list`,
//! `postgres.query`, ...) carries a [`Decoding`]: its [`Family`], which
//! says the field types a record given to it may have, and whether its
//! type argument may be a primitive type.

use crate::module::BUILTIN_PRIMITIVE_NAMES;
use crate::typeinfo::FieldType;

/// What to do with a type given to a postgres function to decode rows
/// into that is no record type and no `json.Value`.
pub(crate) const ROW_TYPE_HELP: &str = "declare a record type with a field for each column";

/// The part of a type no decoder has: `Option(Option(T))`, whose
/// `Some(None)` is written as `None` is.
pub(crate) const OPTION_IN_OPTION: &str = "an Option in an Option";

/// How deep the type arguments of an instance of a generic type nested
/// in a decoded type may be: past it, the decoded type is refused as
/// nested too deeply, by the run-time decoder wherever the type comes
/// from, and by the checker where it is written at the decoder's call
/// (`Decoding::routed`; no walk lets a type pass there). A walk of a type that does not grow
/// looks into it to its end otherwise.
pub(crate) const ARGUMENT_DEPTH_LIMIT: usize = 32;

/// How many types (`Pair(Int, Int)` is three) the type arguments of such
/// an instance may hold: past it, too, the type grows with every level.
/// A type that doubles its argument (`p: Option(T(Pair(a, a)))`) reaches
/// it in a dozen levels, long before the depth, whose instance would hold
/// some four billion types.
pub(crate) const ARGUMENT_SIZE_LIMIT: usize = 4096;

/// How often a walk through the fields of a type may, on one way down,
/// meet a type inside an instance of itself at larger arguments
/// (`T(Pair(a, a))` in `T(a)`): past it, too, the type grows with every
/// level. Two fields that each grow (`kids: List(T(List(a)))`, `p:
/// Option(T(Pair(a, a)))`) make an instance of `T` for every way of
/// taking them, twice as many with every level, though each stays small:
/// this ends them in a few levels. Only a type whose definition gives
/// itself ever larger arguments counts (a parameter of it, through the
/// fields of the types it names, put back in its own place inside
/// another type: [`grows_from`]); a type that does not
/// (`W(a) { v: a }` given `R1`, ..., `R8` and `W(W(Int))` by a chain of
/// record types) is met at many arguments without growing.
pub(crate) const GROWTH_LIMIT: usize = 8;

/// Whether `head` at arguments that hold `size` types, met on the way
/// `way` (the instances a walk is inside, each with the size of its
/// arguments), is inside [`GROWTH_LIMIT`] instances of itself at smaller
/// arguments: `T(List(List(a)))` inside `T(List(a))` inside `T(a)`.
pub(crate) fn grows_at(
    way: &[(crate::defs::TypeId, usize)],
    head: crate::defs::TypeId,
    size: usize,
) -> bool {
    (way.iter())
        .filter(|(id, at)| *id == head && *at < size)
        .count()
        >= GROWTH_LIMIT
}

/// Whether the definition of the type `head` gives it ever larger type
/// arguments: a parameter of it is, through the fields of the types it
/// names, at last put back in its own place inside another type (`kids:
/// List(T(List(a)))`; `f: Option(T2(List(a), Option(a)))`, `a` back at its
/// place in `List(a)`). `edges(at)`: of the type `at`'s parameter `i`,
/// each place `(type, j)` a field puts it in, and whether inside another
/// type there; `id`: a type's id. The one rule of the checker and the
/// run-time decoder, each over its own types.
pub(crate) fn grows_from<T: Copy>(
    head: T,
    id: impl Fn(T) -> crate::defs::TypeId,
    edges: impl Fn(T) -> Vec<(usize, (T, usize), bool)>,
) -> bool {
    let mut starts: Vec<usize> = edges(head).iter().map(|(i, ..)| *i).collect();
    starts.sort_unstable();
    starts.dedup();
    starts.into_iter().any(|start| {
        let mut seen = Vec::new();
        let mut todo = vec![((head, start), false)];
        while let Some(((at, i), grew)) = todo.pop() {
            for (from, (to, j), wraps) in edges(at) {
                if from != i {
                    continue;
                }
                let grew = grew || wraps;
                if id(to) == id(head) && j == start && grew {
                    return true;
                }
                if !seen.contains(&((id(to), j), grew)) {
                    seen.push(((id(to), j), grew));
                    todo.push(((to, j), grew));
                }
            }
        }
        false
    })
}

/// Whether the definition of the record or enum type `head` gives it
/// ever larger type arguments ([`grows_from`]): `fields(at)`, the types
/// of the fields of the type `at`, each of its parameters a
/// `FieldType::Param` (none of a type with no fields). The one walk of
/// the checker and the run-time decoder, each over its own types.
pub(crate) fn grows(
    head: crate::defs::TypeId,
    fields: &dyn Fn(crate::defs::TypeId) -> Vec<FieldType>,
) -> bool {
    use crate::defs::TypeId;
    // (The parameters a type holds anywhere.)
    fn params_in(ty: &FieldType, out: &mut Vec<u16>) {
        match ty {
            FieldType::Param(i) => out.push(*i),
            FieldType::KeyedMap(i, t) => {
                out.push(*i);
                params_in(t, out)
            }
            FieldType::List(t) | FieldType::Option(t) | FieldType::Map(t) => params_in(t, out),
            FieldType::Tuple(ts) | FieldType::Applied(_, ts) | FieldType::NoDecoder(_, ts) => {
                ts.iter().for_each(|t| params_in(t, out))
            }
            _ => {}
        }
    }
    // (Of the type's parameter `i`, each place `(type, j)` a field puts
    // it in, and whether inside another type there: at an argument of a
    // type of the program; a function's parts are no place.)
    fn walk(ty: &FieldType, out: &mut Vec<(usize, (TypeId, usize), bool)>) {
        let program = |id: &TypeId| crate::defs::builtin_types().get(id.0.0 as usize).is_none();
        match ty {
            FieldType::Applied(u, args) | FieldType::NoDecoder(u, args) if program(u) => {
                for (j, arg) in args.iter().enumerate() {
                    let mut found = Vec::new();
                    params_in(arg, &mut found);
                    for i in found {
                        out.push((usize::from(i), (*u, j), *arg != FieldType::Param(i)));
                    }
                    walk(arg, out);
                }
            }
            FieldType::NoDecoder(u, _) if *u == crate::types::TypeRef::builtin("Fn").id => {}
            FieldType::List(t)
            | FieldType::Option(t)
            | FieldType::Map(t)
            | FieldType::KeyedMap(_, t) => walk(t, out),
            FieldType::Tuple(ts) | FieldType::NoDecoder(_, ts) => {
                ts.iter().for_each(|t| walk(t, out))
            }
            _ => {}
        }
    }
    let edges = |at| {
        let mut out = Vec::new();
        fields(at).iter().for_each(|field| walk(field, &mut out));
        out
    };
    grows_from(head, |at| at, edges)
}

/// Of each of the `count` parameters of the record or enum type `head`,
/// whether a decoder of it reads what the parameter is given: whether a
/// field puts it where a decoder reads it (itself, in a list, an option,
/// a map, a tuple or a type no decoder has, or at a parameter of a
/// generic type that reads it). All of a type with a written
/// `json.Decode` impl, which reads what it reads, or one met again on
/// the way. `fields(at)`: the types of the fields of the type `at`, each
/// of its parameters a `FieldType::Param`; `None` for a type with a
/// written impl. Each type's answer is taken once: a type whose fields
/// hold the next one twice would ask it twice as often with every level.
/// The one rule of the checker and the run-time decoder, each over its
/// own types.
pub(crate) fn read_params(
    head: crate::defs::TypeId,
    count: usize,
    fields: &dyn Fn(crate::defs::TypeId) -> Option<Vec<FieldType>>,
) -> Vec<bool> {
    struct Walk<'a> {
        fields: &'a dyn Fn(crate::defs::TypeId) -> Option<Vec<FieldType>>,
        visiting: Vec<crate::defs::TypeId>,
        known: std::collections::HashMap<crate::defs::TypeId, Vec<bool>>,
    }
    fn read(walk: &mut Walk, head: crate::defs::TypeId, count: usize) -> Vec<bool> {
        if let Some(known) = walk.known.get(&head) {
            return known.clone();
        }
        let fields = match walk.visiting.contains(&head) {
            true => None,
            false => (walk.fields)(head),
        };
        let Some(fields) = fields else {
            return vec![true; count];
        };
        walk.visiting.push(head);
        let mut out = vec![false; count];
        fields.iter().for_each(|field| mark(walk, field, &mut out));
        walk.visiting.pop();
        walk.known.insert(head, out.clone());
        out
    }
    fn mark(walk: &mut Walk, ty: &FieldType, out: &mut [bool]) {
        let mut param = |i: &u16| {
            if let Some(read) = out.get_mut(usize::from(*i)) {
                *read = true;
            }
        };
        match ty {
            FieldType::Param(i) => param(i),
            FieldType::KeyedMap(i, t) => {
                param(i);
                mark(walk, t, out)
            }
            FieldType::List(t) | FieldType::Option(t) | FieldType::Map(t) => mark(walk, t, out),
            FieldType::Tuple(ts) | FieldType::NoDecoder(_, ts) => {
                ts.iter().for_each(|t| mark(walk, t, out))
            }
            FieldType::Applied(u, ts) => {
                let inner = read(walk, *u, ts.len());
                for (t, _) in ts.iter().zip(inner).filter(|(_, read)| *read) {
                    mark(walk, t, out)
                }
            }
            _ => {}
        }
    }
    let walk = &mut Walk {
        fields,
        visiting: Vec::new(),
        known: std::collections::HashMap::new(),
    };
    read(walk, head, count)
}

/// How many types at their arguments (`T(L(Int))`, `T(R(Int))`, ...) a
/// decoded type may hold for a walk through its fields to look into:
/// past it, the decoded type is refused as nested too deeply, by the
/// run-time decoder, and by the checker where it is written at the
/// decoder's call (`Decoding::routed`). Types that each hold two
/// others at other arguments make twice as many with every level,
/// though none grows and none is deep.
pub(crate) const INSTANCE_LIMIT: usize = 4096;

/// How the decoders' limits count a type ([`ARGUMENT_SIZE_LIMIT`],
/// [`ARGUMENT_DEPTH_LIMIT`], and the sizes [`GROWTH_LIMIT`] compares):
/// each type counts one, with the types it holds: a list's, an option's,
/// a tuple's parts, a generic type's arguments, and a map's key and value
/// (`Map(String, Int)` is three). The checker's walks over interned
/// types (`typechecker::arena`) and the run-time decoder's walk
/// (`decode::Seen`, over the descriptions of fields, which drop a map's
/// `String` key and count it) count each type by this rule from the
/// counts of its parts, so that the run time refuses every type the
/// checker leaves to it.
fn each_part(ty: &crate::types::Type, part: &mut dyn FnMut(&crate::types::Type)) {
    use crate::types::Type;
    match ty {
        Type::Generic(_, ts) => ts.iter().for_each(part),
        Type::Container(c) => c.parts().for_each(part),
        _ => {}
    }
}

/// How many types `args` hold, up to one past [`ARGUMENT_SIZE_LIMIT`]
/// (the count ends there).
pub(crate) fn size_of(args: &[crate::types::Type]) -> usize {
    fn count(ty: &crate::types::Type, left: &mut usize) {
        if *left == 0 {
            return;
        }
        *left -= 1;
        each_part(ty, &mut |part| count(part, left));
    }
    let mut left = ARGUMENT_SIZE_LIMIT + 1;
    args.iter().for_each(|arg| count(arg, &mut left));
    ARGUMENT_SIZE_LIMIT + 1 - left
}

/// A field of a decoded type that no decoder fills, as the checker's
/// refusal and the run time's Err both say it ([`Unfilled::refusal`]),
/// each type written short ([`shown_short`]).
pub(crate) struct Unfilled {
    /// The record type that declares the field, or the enum type that
    /// declares the variant.
    pub(crate) record: String,
    /// The field's name, or the name of the variant whose field it is.
    pub(crate) field: String,
    /// The field is one of a variant's: `record` is an enum type.
    pub(crate) in_variant: bool,
    /// The field's type.
    pub(crate) field_type: String,
    pub(crate) why: Lack,
    /// The record type is nested in the decoded one (it may be that one
    /// itself, in a field of its own).
    pub(crate) nested: bool,
}

/// Why no decoder fills a field ([`Unfilled::why`]).
pub(crate) enum Lack {
    /// The part of the field's type that has no decoder (the type
    /// itself, a part of it, or, said in words, `a list` in a cell of a
    /// CSV row), and whether it is a map whose keys are no `String`s.
    Part(String, bool),
    /// A type with `json.Decode` impls for other instantiations only:
    /// the type, and the clause that names the impls (`the only impl is
    /// for `Box(Int)``).
    NoImpl(String, String),
    /// The field's type grows with every level: it gives the generic
    /// type that declares it ever deeper arguments.
    Grows,
    /// The type arguments of a type in the field's type are nested past
    /// [`ARGUMENT_DEPTH_LIMIT`] or [`ARGUMENT_SIZE_LIMIT`].
    Deep,
    /// The decoded type holds more than [`INSTANCE_LIMIT`] types at
    /// their arguments: this field's passed the count.
    Many,
    /// A part of a list, an option, a map or a tuple decoded whole, this
    /// type, is measured as a field's type is, and is nested past
    /// [`ARGUMENT_DEPTH_LIMIT`] or [`ARGUMENT_SIZE_LIMIT`].
    Nested(String),
    /// A part of the field's type lacks a trait that the `where` clause
    /// of the impl decoding it asks: the clause that says so.
    Unmet(String),
}

/// The clause that names the impls a type has, shown `impls` (one or
/// more): "the only impl is for `Box(Int)`", "the impls are for
/// `Box(Int)` and `Box(List(a))`" ([`Lack::NoImpl`]).
pub(crate) fn impls_named(impls: &[String]) -> String {
    let quoted: Vec<String> = impls.iter().map(|i| format!("`{i}`")).collect();
    match quoted.as_slice() {
        [init @ .., last] if !init.is_empty() => {
            format!("the impls are for {} and {last}", init.join(", "))
        }
        _ => format!("the only impl is for {}", quoted.concat()),
    }
}

/// What a decoder reads of a type's arguments ([`Lack::Deep`]).
fn nested_limits() -> String {
    format!(
        "a decoder reads type arguments {ARGUMENT_DEPTH_LIMIT} levels deep and {} types in all",
        crate::typechecker::shape::thousands(ARGUMENT_SIZE_LIMIT)
    )
}

/// Why a map whose keys are no `String`s has no decoder: the keys of a
/// JSON object or a TOML table are strings.
pub(crate) const MAP_KEY: &str = "a decoded map's key type must be String";

impl Lack {
    /// The reason of a part that has no decoder, or of a clause an impl's
    /// header asks that is not met: as the refusal of a decoded type says
    /// it of a part of it (`cannot decode `List(Bytes)`: `Bytes` has no
    /// decoder`), and after "and" of a field's type (`Unfilled::refusal`).
    pub(crate) fn reason(&self) -> String {
        let (part, why) = match self {
            Lack::Part(part, true) => (part, format!(", as {MAP_KEY}")),
            Lack::Part(part, false) => (part, String::new()),
            Lack::NoImpl(part, impls) => (part, format!(": {impls}")),
            Lack::Unmet(clause) => return clause.clone(),
            Lack::Nested(part) => {
                return format!("`{part}` is nested too deeply: {}", nested_limits());
            }
            Lack::Grows | Lack::Deep | Lack::Many => unreachable!("a limit is a field's"),
        };
        match part.starts_with("a ") || part.starts_with("an ") {
            true => format!("{part} has no decoder{why}"),
            false => format!("`{part}` has no decoder{why}"),
        }
    }
}

impl Unfilled {
    /// What a decoder given `whole`, the decoded type, says of this
    /// field (the checker after the decoder's name).
    pub(crate) fn refusal(&self, whole: &str) -> String {
        let Unfilled {
            record,
            field,
            field_type,
            ..
        } = self;
        let (place, has, kind, at) = match self.in_variant {
            true => (
                "variant",
                "a field of type",
                "an enum",
                "a field of variant",
            ),
            false => ("field", "type", "a record", "field"),
        };
        let reason = match &self.why {
            Lack::Many => {
                let limit = crate::typechecker::shape::thousands(INSTANCE_LIMIT);
                let of = match self.nested {
                    true => format!(" of `{record}`"),
                    false => String::new(),
                };
                return format!(
                    "cannot decode `{whole}`: it holds more than {limit} types at their \
                     arguments, and a decoder reads {limit} in one decoded type; the count passes \
                     {limit} at {at} `{field}`{of}"
                );
            }
            Lack::Grows => "which grows with every level".to_string(),
            Lack::Deep => format!("which is nested too deeply: {}", nested_limits()),
            Lack::Part(part, map_key) if part == field_type => match map_key {
                true => format!("which has no decoder, as {MAP_KEY}"),
                false => "which has no decoder".to_string(),
            },
            why => format!("and {}", why.reason()),
        };
        let owner = match self.nested {
            true => format!(" of `{record}`, {kind} type nested in it,"),
            false => String::new(),
        };
        format!(
            "cannot decode `{whole}`: {place} `{field}`{owner} has {has} `{field_type}`, {reason}"
        )
    }
}

// ── The one walk of a decoded type ──────────────────────────────────

/// What the written `json.Decode` impls of a record or enum type say of
/// an instance of it: none is written (its fields decode it), one fits
/// (it decodes it, not looked into), or none fits (no decoder has it).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ByImpl {
    None,
    Fits,
    Unfit,
}

/// The types of a decoded type as the one walk for a field no decoder
/// fills ([`unfilled`]) reads them, each by its id: the checker's
/// (`typechecker::arena`) and the run-time decoder's (`decode::Seen`).
/// An instance is a record or enum type of the program at its arguments.
pub(crate) trait Types {
    type Id: Copy + Eq + std::hash::Hash;
    /// The instance's type, with the size of its arguments (a [`Way`]'s step).
    fn step(&self, at: Self::Id) -> (crate::defs::TypeId, usize);
    /// The type `ty` by its outer form, as a decoder reads it.
    fn kind(&self, ty: Self::Id) -> Kind;
    /// The types `ty` holds, a map's values last.
    fn parts(&self, ty: Self::Id) -> Vec<Self::Id>;
    /// The types of the instance's fields, in the order its type declares
    /// them (each variant's in turn), each with whether its declared type
    /// names no parameter (`f: Option(T(W(Int)))`: its instances do not grow).
    fn fields(&mut self, at: Self::Id) -> Vec<(Self::Id, bool)>;
    /// Whether a field's type is unknown where it is written: that error alone.
    fn unknown(&self, _ty: Self::Id) -> bool {
        false
    }
    /// What `family` lacks of the type `ty`, not counting the fields of the
    /// instances it holds; else those, that decoding it builds first.
    fn judge(&mut self, ty: Self::Id, family: Family) -> Result<std::rc::Rc<[Self::Id]>, Lack>;
    fn by_impl(&mut self, at: Self::Id) -> ByImpl;
    /// Why no decoder has the instance (`ByImpl::Unfit`), met in a field of type `field`.
    fn unfit(&mut self, at: Self::Id, field: Self::Id) -> Lack;
    /// The type `ty` as a refusal writes it ([`shown_short`]).
    fn shown(&self, ty: Self::Id) -> String;
    /// Whether the instance's type gives itself ever larger arguments ([`grows_from`]).
    fn grows(&mut self, at: Self::Id) -> bool;
    /// Whether the arguments a decoder reaches of the instance ([`read_params`])
    /// hold more types than [`ARGUMENT_SIZE_LIMIT`], and whether they are past
    /// that or [`ARGUMENT_DEPTH_LIMIT`].
    fn past(&mut self, at: Self::Id) -> (bool, bool);
    /// What the header of the impl decoding the instance asks of its parts,
    /// judged: a clause not met or a part lacking, else the instances judging
    /// the parts builds. (The run-time decoder knows no header.)
    fn asked(&mut self, _at: Self::Id, _family: Family) -> Result<Vec<Self::Id>, Lack> {
        Ok(Vec::new())
    }
    /// The field number `field` of the instance, of type `ty`, unfilled for `why`.
    fn unfilled(&mut self, at: Self::Id, field: usize, ty: Self::Id, why: Lack) -> Unfilled;
}

/// A type of a walk as [`Family::lacks`] reads it.
pub(crate) struct Typed<'a, T: Types>(pub(crate) &'a T, pub(crate) T::Id);

impl<T: Types> Clone for Typed<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: Types> Copy for Typed<'_, T> {}

impl<T: Types> Decoded for Typed<'_, T> {
    fn kind(self) -> Kind {
        self.0.kind(self.1)
    }

    fn parts(self) -> Vec<Self> {
        (self.0.parts(self.1).into_iter())
            .map(|part| Typed(self.0, part))
            .collect()
    }
}

/// The instances a walk through the fields of a decoded type looked
/// into, each for a family: a type may hold thousands ([`INSTANCE_LIMIT`]).
pub(crate) struct Instances<I> {
    seen: std::collections::HashSet<(I, Family)>,
    /// The type of the instance a field of which grows, once found.
    grown: Option<crate::defs::TypeId>,
    /// Those a written impl decodes whose impl's `where` asks were judged.
    asked: std::collections::HashSet<(I, Family)>,
    /// Those a walk past the decoder's limits judged, not counted with these.
    judged: Option<Box<Instances<I>>>,
    /// These are the instances of a walk past the limits.
    judging: bool,
}

impl<I> Default for Instances<I> {
    fn default() -> Self {
        Instances {
            seen: Default::default(),
            grown: None,
            asked: Default::default(),
            judged: None,
            judging: false,
        }
    }
}

impl<I: Copy + Eq + std::hash::Hash> Instances<I> {
    /// Note that what the impl decoding `at` asks is judged for `family`:
    /// whether it was not before.
    pub(crate) fn ask(&mut self, at: I, family: Family) -> bool {
        self.asked.insert((at, family))
    }

    /// Whether the count of instances passes [`INSTANCE_LIMIT`] at `at`.
    fn past_count(&self, at: I, family: Family) -> bool {
        self.seen.len() >= INSTANCE_LIMIT && !self.seen.contains(&(at, family))
    }
}

/// The instances a walk is inside, the outermost first: each type with
/// the size of its arguments.
pub(crate) type Way = Vec<(crate::defs::TypeId, usize)>;

/// The first field that `family` cannot decode in the instance `at`, or
/// in an instance nested in it (which `family.nested()` decodes): the one
/// rule of the checker and the run-time decoder, each over its own types.
/// `None` if there is none, or if `walk` looked into `at` before. A type
/// variable in a field is what a use gives (it owes the check of what it
/// stands for). An instance a written impl decodes is not looked into;
/// what its header asks of its parts is.
/// `(routed, asked)`: `at` came on a route (`Decoding::routed`), where a
/// part past the decoder's limits is not refused, as the run-time decoder
/// refuses it, but what it reaches is still judged, not counted: an
/// `Option(Option(Int))` in `W(W(..))` is refused, though the decoder
/// meets the limits first; it is below a part an impl's header asks.
pub(crate) fn unfilled<T: Types>(
    types: &mut T,
    at: T::Id,
    family: Family,
    routed: (bool, bool),
    walk: &mut Instances<T::Id>,
    way: &mut Way,
) -> Option<Unfilled> {
    if !walk.seen.insert((at, family)) {
        return None;
    }
    way.push(types.step(at));
    let mut found = None;
    for (field, (ty, constant)) in types.fields(at).into_iter().enumerate() {
        if !types.unknown(ty)
            && let Some(here) = in_field(types, (ty, constant), family, routed, walk, way)
        {
            found = Some(match here {
                Ok(found) => found,
                Err(why) => {
                    if matches!(why, Lack::Grows) {
                        walk.grown = Some(types.step(at).0);
                    }
                    types.unfilled(at, field, ty, why)
                }
            });
            break;
        }
    }
    way.pop();
    // (A field that grows is its type's at every instance of it: said of
    // the outermost, which is no type nested in itself.)
    if let Some(found) = &mut found
        && matches!(found.why, Lack::Grows)
        && walk.grown == Some(types.step(at).0)
    {
        found.nested = false;
    }
    found
}

/// The first field of a field of type `field` (with whether its declared
/// type names no parameter) that `family` has no decoder for: the field
/// itself (`Err`, why), or a field of an instance it holds ([`unfilled`]).
/// Outside an instance (`way` empty: a list, an option, a map or a tuple
/// decoded whole), its instances are measured as a field's type is, but
/// none is grown from another.
pub(crate) fn in_field<T: Types>(
    types: &mut T,
    (field, constant): (T::Id, bool),
    family: Family,
    (routed, asked): (bool, bool),
    walk: &mut Instances<T::Id>,
    way: &mut Way,
) -> Option<Result<Unfilled, Lack>> {
    let mut nested: Vec<(T::Id, bool)> = match types.judge(field, family) {
        Err(why) => return Some(Err(why)),
        Ok(nested) => nested.iter().map(|at| (*at, asked)).collect(),
    };
    let family = family.nested();
    let mut next = 0;
    while let Some(&(at, asked)) = nested.get(next) {
        next += 1;
        let by_impl = types.by_impl(at);
        if by_impl == ByImpl::Unfit {
            return Some(Err(types.unfit(at, field)));
        }
        let ((mut large, mut deep), mut grows, mut many) = ((false, false), false, false);
        if !way.is_empty() {
            let (id, size) = types.step(at);
            grows = !constant && types.grows(at) && grows_at(way, id, size);
            (large, deep) = types.past(at);
            many = walk.past_count(at, family);
        } else if !routed && types.past(at).1 {
            // (A part of a list, an option, a map or a tuple decoded
            // whole is measured as a field's type is.)
            return Some(Err(Lack::Nested(types.shown(at))));
        }
        // (Growth below a part an impl's header asks is refused where the
        // type is judged, on a route too: the run-time decoder walks no
        // such part, and each call of the impl decodes it anew.)
        let routed = (routed && !(asked && grows), asked);
        let judging = walk.judging || (routed.0 && (many || deep || grows));
        // (Past the limits, each instance judged once, up to a type that
        // grows or arguments of more types than the limit.)
        if judging {
            let judged = match walk.judging {
                true => &mut *walk,
                false => &mut **walk.judged.get_or_insert_with(|| {
                    Box::new(Instances {
                        judging: true,
                        ..Instances::default()
                    })
                }),
            };
            if grows || large || judged.past_count(at, family) {
                continue;
            }
            if by_impl == ByImpl::None
                && let Some(found) = unfilled(types, at, family, routed, judged, way)
            {
                return Some(Ok(Unfilled {
                    nested: true,
                    ..found
                }));
            }
        } else if let Some(why) = (many.then_some(Lack::Many))
            .or(grows.then_some(Lack::Grows))
            .or(deep.then_some(Lack::Deep))
        {
            return Some(Err(why));
        }
        // (Each once in a decoded type: `P(x, x)` asks `x` twice, and
        // thousands of instances may hold the same type. Below one the
        // run-time decoder refuses past its limits, not as asked.)
        if by_impl == ByImpl::Fits {
            if walk.ask(at, family) {
                match types.asked(at, family) {
                    Err(why) => return Some(Err(why)),
                    Ok(built) => nested.extend(built.into_iter().map(|at| (at, !judging))),
                }
            }
            continue;
        }
        if !judging && let Some(found) = unfilled(types, at, family, routed, walk, way) {
            return Some(Ok(Unfilled {
                nested: true,
                ..found
            }));
        }
    }
    None
}

/// How many characters a type written short takes at most
/// ([`shown_short`]).
pub(crate) const SHORT_TYPE: usize = 200;

/// How many characters a type takes at most that [`shown_short`] writes
/// in full.
const FULL_TYPE: usize = 60;

/// The types of one representation as [`shown_short`] writes them: the
/// checker's (`Type`, a type by the name a message gives it) and the run
/// time's (`FieldType`, a type by its name).
pub(crate) trait Shortens {
    type Type;
    /// What tells one wrapper from another.
    type Wrapper: PartialEq;
    /// The wrapper `ty` is (a list, an option, a generic type at one
    /// argument), with the one type it holds.
    fn wrapper<'t>(&self, ty: &'t Self::Type) -> Option<(Self::Wrapper, &'t Self::Type)>;
    /// The name of `wrapper` (`List`, `W`).
    fn name(&self, wrapper: &Self::Wrapper) -> String;
    /// What opens the parts of `ty` (`Map(`, `(`, `Pair(`) with them,
    /// or `Err` of `ty` written, for a type that is written whole.
    fn parts<'t>(&self, ty: &'t Self::Type) -> Result<(String, Vec<&'t Self::Type>), String>;
}

/// `ty` as a decoder's refusal writes it: in full where that takes at
/// most [`FULL_TYPE`] characters (`List(List(List(Bytes)))`), else short:
/// a run of three or more of one wrapper (`W(W(W(..)))`,
/// `List(List(List(..)))`) as `W^3(..)`, and the text cut after
/// [`SHORT_TYPE`] characters with `…`, so a type that doubles with every
/// level makes no long message (nor a long walk to write it). The checker
/// and the run time write a type so, each with its own names.
pub(crate) fn shown_short<S: Shortens>(s: &S, ty: &S::Type) -> String {
    // (`short`: runs counted, cut after `SHORT_TYPE`; else each wrapper
    // written, cut past `FULL_TYPE`.)
    fn write<S: Shortens>(s: &S, ty: &S::Type, out: &mut String, short: bool) {
        let limit = if short { SHORT_TYPE } else { FULL_TYPE };
        if out.len() > limit {
            return;
        }
        if let Some((wrapper, held)) = s.wrapper(ty) {
            let (mut run, mut inner) = (1, held);
            while let Some((next, deeper)) = s.wrapper(inner)
                && next == wrapper
            {
                run += 1;
                inner = deeper;
            }
            out.push_str(&s.name(&wrapper));
            match run {
                // (Too short a run to count: each written.)
                _ if !short => inner = held,
                1 | 2 => inner = held,
                run => out.push_str(&format!("^{run}")),
            }
            out.push('(');
            write(s, inner, out, short);
            out.push(')');
            return;
        }
        match s.parts(ty) {
            Ok((open, parts)) => {
                out.push_str(&open);
                for (at, part) in parts.into_iter().enumerate() {
                    if at > 0 {
                        out.push_str(", ");
                    }
                    write(s, part, out, short);
                    if out.len() > limit {
                        return;
                    }
                }
                out.push(')');
            }
            Err(whole) => out.push_str(&whole),
        }
    }
    let mut out = String::new();
    write(s, ty, &mut out, false);
    if out.len() <= FULL_TYPE {
        return out;
    }
    out.clear();
    write(s, ty, &mut out, true);
    if out.len() > SHORT_TYPE {
        let mut end = SHORT_TYPE;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push('…');
    }
    out
}

/// What the compile error says of `json.Value` given to a family that
/// does not decode it.
pub(crate) const JSON_VALUE_ELSEWHERE: &str = "a type of the json decoders";

/// A family of decoding builtins: they decode the same field types.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Family {
    Json,
    Toml,
    /// The rows of a result: `postgres.query(db, sql, params, T)`.
    Postgres,
    /// The rows of a CSV text: `csv.parse(text, T)`. A cell is text: a
    /// field holds a leaf, or an `Option` of one (an empty cell).
    Csv,
}

/// A field type that holds no other: the field types the families tell
/// apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Leaf {
    Int,
    Float,
    String,
    Bool,
    Bytes,
    Date,
    Time,
    DateTime,
    /// `url.Url`, a string `url.parse` reads.
    Url,
    JsonValue,
}

impl Leaf {
    /// Every leaf, in the order the help texts name them.
    #[cfg(any(test, feature = "test-hooks"))]
    pub const ALL: [Leaf; 10] = [
        Leaf::Int,
        Leaf::Float,
        Leaf::String,
        Leaf::Bool,
        Leaf::Bytes,
        Leaf::Date,
        Leaf::Time,
        Leaf::DateTime,
        Leaf::Url,
        Leaf::JsonValue,
    ];

    /// The leaf as silt writes it.
    pub fn name(self) -> &'static str {
        match self {
            Leaf::Int => "Int",
            Leaf::Float => "Float",
            Leaf::String => "String",
            Leaf::Bool => "Bool",
            Leaf::Bytes => "Bytes",
            // (Each leaf's own name, given to the naming function where a
            // message shows it.)
            Leaf::Date => "time.Date",         // (not a text)
            Leaf::Time => "time.Time",         // (not a text)
            Leaf::DateTime => "time.DateTime", // (not a text)
            Leaf::Url => "url.Url",            // (not a text)
            Leaf::JsonValue => "json.Value",   // (not a text)
        }
    }

    /// The leaf `field_type` is; `None` for a field type that holds
    /// others, a record type and a type no decoder has.
    pub fn of(field_type: &FieldType) -> Option<Leaf> {
        Some(match field_type {
            FieldType::Int => Leaf::Int,
            FieldType::Float => Leaf::Float,
            FieldType::String => Leaf::String,
            FieldType::Bool => Leaf::Bool,
            FieldType::Bytes => Leaf::Bytes,
            FieldType::Date => Leaf::Date,
            FieldType::Time => Leaf::Time,
            FieldType::DateTime => Leaf::DateTime,
            FieldType::Url => Leaf::Url,
            FieldType::JsonValue => Leaf::JsonValue,
            _ => return None,
        })
    }
}

/// The field type of `id`, a builtin type without type arguments
/// that a decoder reads as a leaf (`time.Date`, `Bytes`, ...).
pub(crate) fn named_leaf(id: crate::defs::TypeId) -> Option<FieldType> {
    use crate::typeinfo::ty as bt;
    let builtin = |name| crate::types::TypeRef::builtin(name).id;
    Some(match id {
        id if id == bt::DATE => FieldType::Date,
        id if id == bt::TIME => FieldType::Time,
        id if id == bt::DATE_TIME => FieldType::DateTime,
        id if id == bt::JSON_VALUE => FieldType::JsonValue,
        id if id == builtin("Bytes") => FieldType::Bytes,
        id if id == builtin("Url") => FieldType::Url,
        _ => return None,
    })
}

/// A field type by its outer form, as a decoder reads it: what
/// [`Family::lacks`] reads of a [`FieldType`] and of the checker's
/// types (`typechecker::arena`).
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Kind {
    Leaf(Leaf),
    Param,
    List,
    Option,
    /// A map with `String` keys.
    Map,
    /// A map with keys of a type parameter.
    KeyedMap,
    Tuple,
    /// A record type without type arguments (`time.Instant` too).
    Record,
    /// An enum type without type arguments.
    Enum,
    /// A generic record or enum type of the program at its arguments.
    Applied,
    /// No decoder has it.
    Lacking,
}

/// A field type as [`Family::lacks`] reads it.
pub(crate) trait Decoded: Copy {
    fn kind(self) -> Kind;
    /// The types it holds, a map's values last.
    fn parts(self) -> Vec<Self>;
}

impl Decoded for &FieldType {
    fn kind(self) -> Kind {
        match self {
            FieldType::Param(_) => Kind::Param,
            FieldType::List(_) => Kind::List,
            FieldType::Option(_) => Kind::Option,
            FieldType::Map(_) => Kind::Map,
            FieldType::KeyedMap(..) => Kind::KeyedMap,
            FieldType::Tuple(_) => Kind::Tuple,
            FieldType::Record(_) => Kind::Record,
            FieldType::Enum(_) => Kind::Enum,
            FieldType::Applied(..) => Kind::Applied,
            other => Leaf::of(other).map_or(Kind::Lacking, Kind::Leaf),
        }
    }

    fn parts(self) -> Vec<Self> {
        match self {
            FieldType::List(t)
            | FieldType::Option(t)
            | FieldType::Map(t)
            | FieldType::KeyedMap(_, t) => vec![t],
            FieldType::Tuple(ts) | FieldType::Applied(_, ts) => ts.iter().collect(),
            _ => Vec::new(),
        }
    }
}

impl Family {
    /// Every family, in the order of their numbers (`family as usize`).
    pub const ALL: [Family; 4] = [Family::Json, Family::Toml, Family::Postgres, Family::Csv];

    /// The leaves the family decodes, in the order of [`Leaf::ALL`].
    /// Every family decodes `List(T)`, `Option(T)`, `Map(String, T)`,
    /// tuples and record types of what it decodes (a generic one at its
    /// type arguments).
    pub fn leaves(self) -> &'static [Leaf] {
        use Leaf::*;
        match self {
            Family::Json => &[
                Int, Float, String, Bool, Date, Time, DateTime, Url, JsonValue,
            ],
            Family::Toml => &[
                Int, Float, String, Bool, Date, Time, DateTime, Url, JsonValue,
            ],
            // `Bytes` from a `bytea` column.
            Family::Postgres => &[
                Int, Float, String, Bool, Bytes, Date, Time, DateTime, Url, JsonValue,
            ],
            Family::Csv => &[Int, Float, String, Bool, Date, Time, DateTime, Url],
        }
    }

    /// Whether the family decodes the leaf.
    pub fn decodes(self, leaf: Leaf) -> bool {
        self.leaves().contains(&leaf)
    }

    /// Whether the family decodes an enum type of the program (a generic
    /// one at its type arguments), from what `json.stringify` writes of a variant (the
    /// string of the name of a variant without fields, the table of one
    /// with fields): as the type argument, as an element and as a field,
    /// at any depth. A row has no form for one.
    pub fn decodes_enums(self) -> bool {
        !self.rows()
    }

    /// The family of what a map, a tuple or a nested record of a field
    /// holds: a column fills those only with a json document, so for
    /// postgres it is json's.
    pub fn nested(self) -> Family {
        match self {
            Family::Postgres => Family::Json,
            other => other,
        }
    }

    /// Whether the type argument is the type of a row: of a result, of
    /// a CSV text.
    pub fn rows(self) -> bool {
        matches!(self, Family::Postgres | Family::Csv)
    }

    /// Whether the family reads a type with a written `json.Decode`
    /// impl by the impl: CSV has no JSON for one.
    pub fn honours_impls(self) -> bool {
        self != Family::Csv
    }

    /// What to decode into instead of a type the family has no decoder
    /// for (an enum, a builtin enum), as the help of the compile error
    /// says: a row is decoded into a record of its columns.
    pub fn record_help(self) -> &'static str {
        match self.rows() {
            true => ROW_TYPE_HELP,
            false => "decode into a record type",
        }
    }

    /// What to do instead of giving the family a type argument it does
    /// not take (a container type such as `List`, a primitive type), as
    /// the help of the compile error says.
    pub fn type_argument_help(self) -> &'static str {
        match self.rows() {
            true => ROW_TYPE_HELP,
            false => {
                "declare a record type with a field of the type you want, and decode into the record"
            }
        }
    }

    /// The part of `field_type` that this family has no decoder for,
    /// not counting the fields of the record types it names: a leaf it
    /// does not decode, where the field type holds it; of a cell of a
    /// CSV text, which is one leaf or empty for an `Option` of one, what
    /// it has no form for. (An enum type is named by the check of enums.)
    pub(crate) fn lacks<T: Decoded>(self, field_type: T) -> Option<&'static str> {
        // (A list's or an option's element, a map's values.)
        let inner = |ty: T| ty.parts().pop().expect("a type it holds");
        let leaf = |leaf: Leaf| (!self.decodes(leaf)).then(|| leaf.name());
        match (self, field_type.kind()) {
            // `None` and `Some(None)` are both written as nothing (a
            // `null`, no key): `Some(None)` never reads back.
            (_, Kind::Option) if inner(field_type).kind() == Kind::Option => Some(OPTION_IN_OPTION),
            (Family::Csv, kind) => {
                let cell = match kind {
                    Kind::Option => inner(field_type).kind(),
                    other => other,
                };
                match cell {
                    Kind::List => Some("a list"),
                    Kind::Map | Kind::KeyedMap => Some("a map"),
                    Kind::Tuple => Some("a tuple"),
                    Kind::Record => Some("a record type"),
                    Kind::Applied => Some("a generic type"),
                    Kind::Leaf(l) => leaf(l),
                    _ => None,
                }
            }
            (_, Kind::List | Kind::Option) => self.lacks(inner(field_type)),
            (_, Kind::Map) => self.nested().lacks(inner(field_type)),
            (_, Kind::Tuple) => {
                (field_type.parts().into_iter()).find_map(|t| self.nested().lacks(t))
            }
            (_, Kind::Leaf(l)) => leaf(l),
            _ => None,
        }
    }

    /// The field types it decodes, as shown in compile errors, each name
    /// of a builtin module as `written` writes it (the file's name for it,
    /// `TypeChecker::written_builtin`).
    pub fn help(self, written: impl Fn(&str) -> String) -> String {
        let leaves: Vec<String> = self
            .leaves()
            .iter()
            .map(|leaf| written(leaf.name()))
            .collect();
        if self == Family::Csv {
            return format!(
                "decodable field types are {}, Option(T) of these (an empty cell is None), \
                 and aliases of these",
                leaves.join(", ")
            );
        }
        let named = match self.decodes_enums() {
            true => "record and enum types",
            false => "record types",
        };
        // (`time.Instant` and `time.Duration` are decoded as the records
        // they are written as: no leaves.)
        format!(
            "decodable field types are {}, List(T), Option(T), Map(String, T), tuples, \
             {}, {}, {named} (a generic one with its type arguments), \
             types with a `{}` impl, and aliases of these",
            leaves.join(", "),
            written("time.Instant"),
            written("time.Duration"),
            written("json.Decode"),
        )
    }

    /// What the help adds where the part that has no decoder is
    /// `Bytes`, which the family decodes in some places only.
    pub fn bytes_help(self) -> &'static str {
        match self.decodes(Leaf::Bytes) && !self.nested().decodes(Leaf::Bytes) {
            true => {
                "; Bytes only as a field, in an Option or in a List (a bytea column), \
                 not in a Map, a tuple or a nested record"
            }
            false => "",
        }
    }
}

/// What a decoding builtin decodes into: a record type, a primitive
/// type where it takes one, and `json.Value` where its family decodes
/// one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Decoding {
    pub family: Family,
    /// Whether the type argument may be `Int`, `Float`, `String` or
    /// `Bool`.
    pub primitives: bool,
    /// Whether the type is decoded in an `Option` (what a type variable
    /// in `Option(a)` stands for): an `Option` there is an Option in an
    /// Option.
    pub(crate) in_option: bool,
    /// Whether the type reached the decoder on a route (through a
    /// function, a `json.Decode` impl, a bound or a recursion) and is
    /// judged where the route is given it: the decoder's limits
    /// ([`ARGUMENT_DEPTH_LIMIT`], [`ARGUMENT_SIZE_LIMIT`],
    /// [`GROWTH_LIMIT`], [`INSTANCE_LIMIT`]) are then the run-time
    /// decoder's to keep, which returns its `Err` past them. The checker
    /// keeps them only of a type written at the decoder's call.
    pub(crate) routed: bool,
}

impl Decoding {
    /// `json.parse`, `json.decode`.
    pub const JSON: Decoding = Decoding {
        family: Family::Json,
        primitives: true,
        in_option: false,
        routed: false,
    };
    /// `toml.parse`: a document is a table, a record or a variant with
    /// fields.
    pub const TOML_RECORD: Decoding = Decoding {
        family: Family::Toml,
        primitives: false,
        in_option: false,
        routed: false,
    };
    /// `toml.parse_list`, `toml.parse_map`.
    pub const TOML: Decoding = Decoding {
        family: Family::Toml,
        primitives: true,
        in_option: false,
        routed: false,
    };
    /// The postgres functions that decode rows: a row is a record of its
    /// columns, or a `json.Value`.
    pub const POSTGRES: Decoding = Decoding {
        family: Family::Postgres,
        primitives: false,
        in_option: false,
        routed: false,
    };
    /// `csv.parse`: a row is a record of its columns.
    pub const CSV: Decoding = Decoding {
        family: Family::Csv,
        primitives: false,
        in_option: false,
        routed: false,
    };
    /// What a type variable in a field of a CSV row stands for (`a` of
    /// `Row(a)` whose field is `x: a`): a cell, one leaf or an `Option`
    /// of one.
    pub(crate) const CSV_CELL: Decoding = Decoding {
        family: Family::Csv,
        primitives: true,
        in_option: false,
        routed: false,
    };

    /// The decoding of a type a need of a type variable in it is judged
    /// in whole (`Row(List(Int))` of a cell given `List(Int)`): a CSV
    /// cell's is the row's, and the whole is in no `Option`.
    pub(crate) fn of_whole(self) -> Decoding {
        let whole = Decoding {
            in_option: false,
            ..self
        };
        match whole.unrouted() == Decoding::CSV_CELL {
            true => Decoding {
                routed: whole.routed,
                ..Decoding::CSV
            },
            false => whole,
        }
    }

    /// The decoding of what a type variable directly in an `Option`
    /// stands for.
    pub(crate) fn in_an_option(self) -> Decoding {
        Decoding {
            in_option: true,
            ..self
        }
    }

    /// The decoding of a type that reached the decoder on a route
    /// (`routed`).
    pub(crate) fn routed(self) -> Decoding {
        Decoding {
            routed: true,
            ..self
        }
    }

    /// The decoding without whether the type came on a route: what a
    /// decoder decodes, wherever the type comes from.
    pub(crate) fn unrouted(self) -> Decoding {
        Decoding {
            routed: false,
            ..self
        }
    }

    /// Whether the type argument may be `json.Value`.
    pub fn json_value(self) -> bool {
        self.family.decodes(Leaf::JsonValue)
    }

    /// What the type argument may be, each type as `name` writes it:
    /// `Int, Float, String, Bool, json.Value, time.Date, ..., a record
    /// type, an enum type, a type with a `json.Decode` impl, or List(T), Option(T),
    /// Map(String, T) or a tuple of decodable types`, `a record type,
    /// json.Value, or a type with a `json.Decode` impl`. Every family
    /// decodes a type with a written impl by the impl; a decoder that
    /// takes any value takes the containers of the field types.
    /// A name of a builtin module in it is as `written` writes it.
    pub fn type_arguments(
        self,
        name: impl Fn(&str) -> String,
        written: impl Fn(&str) -> String,
    ) -> String {
        let json_value = self
            .json_value()
            .then(|| name(&written(Leaf::JsonValue.name())));
        let record = "a record type".to_string();
        // (`json.Value` with the primitive types where they are taken.)
        // (A date, a time, a URL, an instant and a duration, as in a
        // field, where the primitive types are taken.)
        let records = match self.family {
            Family::Csv => &[][..],
            _ => &["time.Instant", "time.Duration"][..], // (not a text)
        };
        let leaves = (self.family.leaves().iter())
            .filter(|leaf| !matches!(leaf, Leaf::Int | Leaf::Float | Leaf::String | Leaf::Bool))
            .filter(|leaf| !matches!(leaf, Leaf::JsonValue | Leaf::Bytes))
            .map(|leaf| leaf.name())
            .chain(records.iter().copied())
            .map(|leaf| name(&written(leaf)));
        let mut types: Vec<String> = match self.primitives {
            true => (BUILTIN_PRIMITIVE_NAMES.iter().map(|t| name(t)))
                .chain(json_value)
                .chain(leaves)
                .chain([record])
                .collect(),
            false => [record].into_iter().chain(json_value).collect(),
        };
        if self.unrouted() == Decoding::TOML_RECORD {
            // (A toml document is a table: of an enum, a variant with
            // fields.)
            types.push("an enum type that has a variant with fields".to_string());
        } else if self.family.decodes_enums() {
            types.push("an enum type".to_string());
        }
        if self.family.honours_impls() {
            types.push(format!("a type with a `{}` impl", written("json.Decode")));
        }
        if self.primitives {
            types.push(format!(
                "{}, {}, {} or a tuple of decodable types",
                name("List(T)"),
                name("Option(T)"),
                name("Map(String, T)")
            ));
        }
        if types.len() > 1
            && let Some(last) = types.last_mut()
        {
            *last = format!("or {last}");
        }
        types.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins::decode::{self, Error};
    use crate::builtins::registry::{Row, registry};
    use crate::builtins::typed::Type;
    use crate::typeinfo::{TypeInfo, ty};

    /// A family's number is its place in `Family::ALL`, by which a
    /// runtime keeps what the family decodes.
    #[test]
    fn a_family_s_number_is_its_place() {
        for (at, family) in Family::ALL.into_iter().enumerate() {
            assert_eq!(family as usize, at, "{family:?}");
        }
    }

    /// A type in a decoder's refusal is written in full up to
    /// `FULL_TYPE` characters (`List(List(List(Bytes)))`), a longer one
    /// short, a run of one wrapper with its count.
    #[test]
    fn a_type_is_written_short_only_when_it_is_long() {
        let vm = crate::vm::Vm::new(crate::vm::HostIo::process());
        let lists = |n| (0..n).fold(FieldType::Bytes, |t, _| FieldType::List(Box::new(t)));
        assert_eq!(
            shown_short(&*vm.runtime, &lists(3)),
            "List(List(List(Bytes)))"
        );
        assert_eq!(shown_short(&*vm.runtime, &lists(12)), "List^12(Bytes)");
    }

    /// A decoded type as the one walk reads it ([`unfilled`]), with a
    /// count of the walk's calls: each instance a number, its fields the
    /// instances they hold (`0` holds none), and of an instance a
    /// written impl decodes, the parts the impl's header asks.
    #[derive(Default)]
    struct Counted {
        holds: std::collections::BTreeMap<u32, Vec<u32>>,
        asks: std::collections::BTreeMap<u32, Vec<u32>>,
        /// The instances past the decoder's limits.
        deep: std::collections::HashSet<u32>,
        /// How often the walk read each instance's fields.
        fields: std::collections::BTreeMap<u32, usize>,
        /// How often the walk judged what each impl's header asks.
        asked: std::collections::BTreeMap<u32, usize>,
    }

    impl Types for Counted {
        type Id = u32;

        fn step(&self, at: u32) -> (crate::defs::TypeId, usize) {
            (crate::defs::TypeId(crate::defs::DefId(at)), 1)
        }

        fn kind(&self, _: u32) -> Kind {
            unreachable!("the walk judges a type by judge")
        }

        fn parts(&self, _: u32) -> Vec<u32> {
            unreachable!("the walk judges a type by judge")
        }

        fn fields(&mut self, at: u32) -> Vec<(u32, bool)> {
            let calls = self.fields.entry(at).or_default();
            *calls += 1;
            // (A walk that meets an instance again and again ends here,
            // its count past what the test asks.)
            match *calls > 8 {
                true => Vec::new(),
                false => self.holds[&at].iter().map(|ty| (*ty, false)).collect(),
            }
        }

        fn judge(&mut self, ty: u32, _: Family) -> Result<std::rc::Rc<[u32]>, Lack> {
            Ok(match ty {
                0 => Vec::new(),
                ty => vec![ty],
            }
            .into())
        }

        fn by_impl(&mut self, at: u32) -> ByImpl {
            match self.asks.contains_key(&at) {
                true => ByImpl::Fits,
                false => ByImpl::None,
            }
        }

        fn unfit(&mut self, _: u32, _: u32) -> Lack {
            unreachable!("every impl fits")
        }

        fn shown(&self, at: u32) -> String {
            at.to_string()
        }

        fn grows(&mut self, _: u32) -> bool {
            false
        }

        fn past(&mut self, at: u32) -> (bool, bool) {
            (false, self.deep.contains(&at))
        }

        fn asked(&mut self, at: u32, _: Family) -> Result<Vec<u32>, Lack> {
            *self.asked.entry(at).or_default() += 1;
            Ok(self.asks[&at].clone())
        }

        fn unfilled(&mut self, _: u32, _: usize, _: u32, _: Lack) -> Unfilled {
            unreachable!("every field is filled")
        }
    }

    impl Counted {
        /// The walk from `root` at the top of a decoded type, written at
        /// the decoder's call or (`routed`) come on a route with every
        /// instance below `root` past the limits; then that it looked
        /// into each instance once and judged each impl's asks once.
        fn walked_once(mut self, root: u32, routed: bool) {
            if routed {
                self.deep = self
                    .holds
                    .keys()
                    .copied()
                    .filter(|at| *at != root)
                    .collect();
            }
            let found = unfilled(
                &mut self,
                root,
                Family::Json,
                (routed, false),
                &mut Instances::default(),
                &mut Way::new(),
            );
            assert!(found.is_none(), "every field is filled");
            let once = |of: &std::collections::BTreeMap<u32, Vec<u32>>| {
                of.keys().map(|at| (*at, 1)).collect()
            };
            assert_eq!(
                self.fields,
                once(&self.holds),
                "fields read, routed {routed}"
            );
            assert_eq!(self.asked, once(&self.asks), "asks judged, routed {routed}");
        }
    }

    /// What the header of an impl decoding an instance asks is judged
    /// once in a decoded type, however many instances hold it: a record
    /// of a tree of 63 instances, each holding `D^10(Int)` (`D(x)` is
    /// `P(x, x)`, whose impl asks `x` twice), asks 11 times, not 63 x
    /// 2,047.
    #[test]
    fn what_an_impl_asks_is_judged_once_in_a_decoded_type() {
        let (levels, k) = (6, 10);
        let d = |j: u32| 1000 + j;
        let mut types = Counted::default();
        types.holds.insert(100, vec![1]);
        for at in 1..(1 << levels) {
            let below = match at < 1 << (levels - 1) {
                true => vec![2 * at, 2 * at + 1],
                false => vec![0],
            };
            types.holds.insert(at, [below, vec![d(k)]].concat());
        }
        types.asks.insert(d(0), Vec::new());
        for j in 1..=k {
            types.asks.insert(d(j), vec![d(j - 1), d(j - 1)]);
        }
        for routed in [false, true] {
            let types = Counted {
                holds: types.holds.clone(),
                asks: types.asks.clone(),
                ..Counted::default()
            };
            types.walked_once(100, routed);
        }
    }

    /// An instance is looked into once in a decoded type, past the
    /// decoder's limits on a route too: in a chain of 10 diamonds (2^10
    /// ways down) and in two types that hold each other.
    #[test]
    fn an_instance_is_looked_into_once_in_a_decoded_type() {
        // The diamond: 1 holds 2 and 3, which hold 4, which holds 5 and
        // 6, ...: two ways of entering the walk past the limits at 2 and 3.
        let diamonds = 10;
        let mut chain = std::collections::BTreeMap::new();
        for i in 0..diamonds {
            let top = 1 + 3 * i;
            chain.insert(top, vec![top + 1, top + 2]);
            chain.insert(top + 1, vec![top + 3]);
            chain.insert(top + 2, vec![top + 3]);
        }
        chain.insert(1 + 3 * diamonds, vec![0]);
        // The pair: 1 holds 2, and 2 and 3 hold each other.
        let pair = [(1, vec![2]), (2, vec![3]), (3, vec![2, 0])];
        for holds in [chain, pair.into_iter().collect()] {
            for routed in [false, true] {
                let types = Counted {
                    holds: holds.clone(),
                    ..Counted::default()
                };
                types.walked_once(1, routed);
            }
        }
    }

    /// What a program imports: `postgres` where it is built.
    const IMPORTS: &str = match cfg!(feature = "postgres") {
        true => "import csv\nimport json\nimport postgres\nimport time\nimport toml\nimport url\n",
        false => "import csv\nimport json\nimport time\nimport toml\nimport url\n",
    };

    /// A program with the record types `R { f: field }` and `Inner { x:
    /// leaf }`, the enum types `E`, `GE(t)` and `EB` (a variant with a
    /// field of `leaf`), a record `RE` of an `EB`, and `body`.
    fn program(leaf: &str, field: &str, body: &str) -> String {
        format!(
            "{IMPORTS}type Gen(t) {{ v: t }}\ntype Inner {{ x: {leaf} }}\n\
             type E {{ A, B(Int) }}\ntype GE(t) {{ G(t) }}\n\
             type EB {{ Raw({leaf}), Plain }}\ntype RE {{ e: EB }}\n\
             type R {{ f: {field} }}\n{body}\n"
        )
    }

    /// A call of `row` whose type argument is `ty`, its other arguments
    /// values of their types (`db` and `tx` a pool and a transaction).
    fn call(row: &Row, ty: &str) -> String {
        let (label, params) = row.qualified_signature(row.module).expect("a function");
        let args: Vec<String> = params
            .iter()
            .map(|[start, end]| {
                let param = &label[*start as usize..*end as usize];
                let param_type = param.split_once(": ").map_or("", |(_, t)| t);
                match param_type {
                    _ if param.starts_with("type ") => ty.to_string(),
                    "String" => "\"\"".to_string(),
                    "Int" => "1".to_string(),
                    "json.Value" => "json.Null".to_string(),
                    // (`csv.parse_with`'s map of columns.)
                    "Map(String, String)" => "#{}".to_string(),
                    "postgres.PgTx" => "tx".to_string(),
                    // The connection, a pool; the parameters, none.
                    "a" => "db".to_string(),
                    "p" => "()".to_string(),
                    other => panic!("no argument for `{param}` ({other}) of {}", row.qualified()),
                }
            })
            .collect();
        format!("{}({})", row.qualified(), args.join(", "))
    }

    /// The function that calls `row` with the type `ty`.
    fn caller(row: &Row, ty: &str) -> String {
        let params = match row.module {
            "postgres" => "db: postgres.PgPool, tx: postgres.PgTx",
            _ => "",
        };
        format!("fn call({params}) {{\n  {}\n}}", call(row, ty))
    }

    /// The function that gives `row` its type through a `type t`
    /// parameter, and the one that calls it with the type `ty`.
    fn through_a_parameter(row: &Row, ty: &str) -> String {
        let (params, args) = match row.module {
            "postgres" => ("db: postgres.PgPool, tx: postgres.PgTx", "db, tx, "),
            _ => ("", ""),
        };
        let given = match params {
            "" => "type t".to_string(),
            _ => format!("{params}, type t"),
        };
        // (A json or toml decoder says what it asks of its type:
        // `json.Decode`.)
        let bound = match row.module {
            "json" | "toml" => " where t: json.Decode",
            _ => "",
        };
        format!(
            "fn pass({given}){bound} {{\n  {}\n}}\nfn call({params}) {{\n  pass({args}{ty})\n}}",
            call(row, "t")
        )
    }

    /// The compile errors of `source`, none if it compiles.
    fn compiled(
        source: &str,
    ) -> Result<crate::session::Program, Vec<crate::diagnostic::Diagnostic>> {
        crate::session::testing::compile_decls_str(source)
    }

    /// The TOML document of the JSON document `json` (which has no
    /// `null`).
    fn toml_of(json: &serde_json::Value) -> ::toml::Value {
        use ::toml::Value as T;
        use serde_json::Value as J;
        match json {
            J::Bool(b) => T::Boolean(*b),
            J::Number(n) => T::Integer(n.as_i64().expect("an integer")),
            J::String(s) => T::String(s.clone()),
            J::Array(items) => T::Array(items.iter().map(toml_of).collect()),
            J::Object(members) => T::Table(
                members
                    .iter()
                    .map(|(key, value)| (key.clone(), toml_of(value)))
                    .collect(),
            ),
            J::Null => panic!("TOML has no null"),
        }
    }

    /// The leaves a help text of the checker names: those it lists
    /// before `List(T)`.
    fn helped(help: &str) -> Vec<&str> {
        let list = help
            .strip_prefix("decodable field types are ")
            .and_then(|rest| {
                rest.split_once(", List(T)")
                    .or_else(|| rest.split_once(", Option(T)"))
            })
            .map_or("", |(leaves, _)| leaves);
        list.split(", ").collect()
    }

    /// The part a compile error of a field says has no decoder.
    fn lacking_part(message: &str) -> Option<&str> {
        match message.split_once(", and `") {
            Some((_, rest)) => rest.split_once('`').map(|(part, _)| part),
            None => message
                .rsplit_once("has type ")
                .and_then(|(_, rest)| rest.split('`').nth(1)),
        }
    }

    /// Every decoding builtin of the registry, for field types made of
    /// each leaf (the leaf, a list, a map and a tuple of it, a record
    /// type that has a field of it and a list of that record) and of
    /// types no decoder has: the checker accepts a record with a field
    /// of the type exactly when the run time decodes it (json's and
    /// toml's decoders reading a document; postgres's plan, which needs
    /// no server, by its first step), and the help of a refusal names the
    /// leaves the family decodes and not the leaf it lacks.
    #[test]
    fn compile_check_help_and_run_time_agree_on_every_field_type() {
        let rows: Vec<&Row> = registry()
            .modules
            .iter()
            .flat_map(|module| module.enabled_rows())
            .filter(|row| row.decoding.is_some())
            .collect();
        // (Every family that is built has its rows here: postgres's only
        // with its feature.)
        for family in Family::ALL {
            let built = family != Family::Postgres || cfg!(feature = "postgres");
            let has_rows = rows
                .iter()
                .any(|row| row.decoding.is_some_and(|d| d.family == family));
            assert_eq!(has_rows, built, "the decoding rows of {family:?}");
        }
        // Each field type with the leaf `Inner` and `EB` hold, and, for a
        // type that names an enum, a document of a value of it (see the
        // known cases below).
        let mut fields: Vec<(&str, String, Option<String>)> = Vec::new();
        let raw = r#"{"variant": "Raw", "fields": [0]}"#;
        for leaf in Leaf::ALL {
            let l = leaf.name();
            for field in [
                l.to_string(),
                format!("List({l})"),
                format!("Map(String, {l})"),
                format!("(Int, {l})"),
                "Inner".to_string(),
                "Option(List(Inner))".to_string(),
            ] {
                fields.push((l, field, None));
            }
            // An enum whose variant has a field of the leaf, at the top,
            // in a list and in a record.
            fields.push((l, "EB".to_string(), Some(raw.to_string())));
            fields.push((l, "List(EB)".to_string(), Some("[RAW]".to_string())));
            fields.push((l, "RE".to_string(), Some(r#"{"e": RAW}"#.to_string())));
        }
        for field in ["Set(Int)", "Map(Int, Int)", "Gen(Int)", "GE(Int)"] {
            fields.push(("Int", field.to_string(), None));
        }
        let a = r#""A""#;
        for (field, present) in [
            ("E", a.to_string()),
            ("Option(E)", a.to_string()),
            ("List(E)", format!("[{a}]")),
            ("Map(String, E)", format!(r#"{{"k": {a}}}"#)),
            ("(Int, E)", format!("[1, {a}]")),
        ] {
            fields.push(("Int", field.to_string(), Some(present)));
        }
        let mut compared = 0;
        for (inner, field, present) in &fields {
            // (A VM of its own: each program numbers its types from the
            // same id, and a runtime decides a type's decoder once.)
            let vm = crate::vm::Vm::new(crate::vm::HostIo::process());
            let rt = &decode::Reader::new(&vm.runtime);
            // The types as the run time has them: through a `type a`
            // that reaches no decoder, which the checker asks nothing of.
            let generic = program(
                inner,
                field,
                "fn go(type a) -> a {\n  panic(\"\")\n}\nfn main() {\n  let _: R = go(R)\n}",
            );
            let program_types = compiled(&generic)
                .unwrap_or_else(|e| panic!("{field}: {}\n{generic}", e[0].message))
                .types;
            for info in program_types.iter() {
                rt.types.lock().insert(info.clone());
            }
            let r: &std::sync::Arc<TypeInfo> = program_types
                .iter()
                .find(|info| info.name == "R")
                .expect("R is described");
            let (_, f) = &r.fields()[0];
            // The document `{}`, and the one whose `f` is `present`.
            let absent = serde_json::json!({});
            let present = present.as_ref().map(|value| {
                let text = format!(r#"{{"f": {}}}"#, value.replace("RAW", raw));
                serde_json::from_str::<serde_json::Value>(&text).expect("JSON")
            });
            for row in &rows {
                let decoding = row.decoding.expect("a decoder");
                let family = decoding.family;
                let name = row.qualified();
                // Refused at run time, as the builtin's body refuses it:
                // the type argument is taken, and then, before the document
                // is read, the type is refused (json and toml through
                // decode::refused, postgres's plan through record_refusal);
                // else decoding the document (for postgres, a json or jsonb
                // cell, the one column that fills a nested type) refuses
                // nothing.
                let decoder = decode::Decoder::new(Box::leak(name.clone().into_boxed_str()));
                let target =
                    decode::target(&decoder, Type::Named(r)).expect("a record type is taken");
                let refused = |doc: &serde_json::Value| {
                    let refusal = match family {
                        Family::Postgres | Family::Csv => {
                            decode::record_refusal(rt, family, r, &[])
                        }
                        _ => decode::refusal(rt, family, &target),
                    };
                    if refusal.is_some() {
                        return refusal;
                    }
                    let parts = decode::seed::Parts::finding();
                    let json = |doc: &serde_json::Value, expected| {
                        let text = doc.to_string();
                        decode::seed::json_text(
                            rt,
                            expected,
                            text.as_bytes(),
                            &decode::NO_KEYS,
                            &parts,
                        )
                        .expect("JSON")
                    };
                    let decoded = match family {
                        Family::Json => json(doc, &target.element()),
                        Family::Toml => {
                            let text = ::toml::to_string(&toml_of(doc)).expect("TOML");
                            let element = target.element();
                            let top = decode::seed::Top::One(&element);
                            crate::builtins::toml::read_text(rt, &top, &text, &parts).expect("TOML")
                        }
                        Family::Postgres => match doc.get("f") {
                            Some(cell) => json(cell, f),
                            None => Ok(crate::value::Value::Unit),
                        },
                        // (A cell is text: what a field may be is all
                        // the plan refuses.)
                        Family::Csv => Ok(crate::value::Value::Unit),
                    };
                    match decoded {
                        Err(Error::Other(message, _)) if message.starts_with("cannot decode") => {
                            Some(message)
                        }
                        _ => None,
                    }
                };
                let direct = program(inner, field, &caller(row, "R"));
                let compile = compiled(&direct);
                // Given through a `type t` parameter, the type is checked
                // at the call that gives it, as where it is written.
                let through = program(inner, field, &through_a_parameter(row, "R"));
                assert_eq!(
                    compiled(&through).is_ok(),
                    compile.is_ok(),
                    "{name}, a field of {field} through a type parameter\n{through}"
                );
                // A field with no decoder is refused whatever the document
                // holds: one without the field, and one with a value there.
                for doc in std::iter::once(&absent).chain(present.as_ref()) {
                    let at_run_time = refused(doc);
                    assert_eq!(
                        compile.is_ok(),
                        at_run_time.is_none(),
                        "{name}, a field of {field} in {doc}: the checker {} it, the run time \
                         {at_run_time:?}\n{direct}",
                        if compile.is_ok() {
                            "accepts"
                        } else {
                            "refuses"
                        },
                    );
                }
                let help = family.help(str::to_string);
                let listed = helped(&help);
                assert_eq!(
                    listed,
                    family
                        .leaves()
                        .iter()
                        .map(|leaf| leaf.name())
                        .collect::<Vec<_>>(),
                    "{help}"
                );
                assert_eq!(
                    help.contains("record and enum types"),
                    family.decodes_enums(),
                    "{help}"
                );
                match compile {
                    Ok(_) => {
                        // Every leaf of an accepted field is one the help names.
                        for leaf in Leaf::ALL {
                            let l = leaf.name();
                            let holds_inner =
                                ["Inner", "EB", "RE"].iter().any(|t| field.contains(t));
                            if field.contains(l) || (holds_inner && l == *inner) {
                                assert!(listed.contains(&leaf.name()), "{name}, {field}: {help}");
                            }
                        }
                    }
                    Err(errors) => {
                        let error = &errors[0];
                        let help_text = error.help.join("\n");
                        if let Some(part) = lacking_part(&error.message)
                            && let Some(leaf) =
                                Leaf::ALL.into_iter().find(|leaf| leaf.name() == part)
                        {
                            match family.decodes(leaf) {
                                // Decoded in some places only: the help says where.
                                true => assert!(
                                    help_text.contains(family.bytes_help())
                                        && !family.bytes_help().is_empty(),
                                    "{name}, {field}: {help_text}"
                                ),
                                false => assert!(
                                    !helped(&help_text).contains(&part),
                                    "{name}, {field}: {help_text}"
                                ),
                            }
                        }
                    }
                }
                compared += 1;
            }
        }
        assert_eq!(compared, fields.len() * rows.len());
        // A type argument that is a primitive type, `json.Value` or an
        // enum type: the checker takes it where the run time does.
        let generic = program(
            "Int",
            "Int",
            "fn go(type a) -> a {\n  panic(\"\")\n}\nfn main() {\n  let _: E = go(E)\n}",
        );
        let program_types = compiled(&generic).expect("a program").types;
        let e = program_types
            .iter()
            .find(|info| info.name == "E")
            .expect("E is described");
        for row in &rows {
            let name = row.qualified();
            for (written, ty) in [
                ("Int", Type::Field(FieldType::Int)),
                ("String", Type::Field(FieldType::String)),
                (
                    "json.Value",
                    Type::Named(crate::typeinfo::builtin_type(ty::JSON_VALUE)),
                ),
                ("E", Type::Named(e)),
            ] {
                let direct = program("Int", "Int", &caller(row, written));
                assert_eq!(
                    compiled(&direct).is_ok(),
                    decode::target(
                        &decode::Decoder::new(Box::leak(name.clone().into_boxed_str())),
                        ty
                    )
                    .is_ok(),
                    "{name}({written})\n{direct}"
                );
            }
        }
    }
}
