//! Typed programs as inputs of the oracle: a generator that writes silt
//! programs which check clean, made of a sequence of choices (the bytes
//! of the fuzz target `fuzz_typed`, or a seeded sequence in the suite).
//!
//! The faults the oracle's raw-byte target never reached were in
//! programs that check: decoders at types that reach them through a
//! generic function, a bound or an impl, rigid type variables of `as`
//! and `let` annotations, the impls a builtin runs, tuples counted
//! part by part. A program here is built from types down: first its
//! declarations (generic records and enums, recursive ones, nested type
//! arguments, aliases, some declared after the enum that uses them; in
//! half the programs a record type of a second module with the name of
//! the first declaration, which the decoders and the impls must tell
//! apart from it), then impls of a trait of the program (`Show`,
//! generic ones with bounds), of `Display`, `json.Decode` and
//! `json.Encode`, then
//! generic functions with bounds whose bodies annotate with their type
//! variables, and last `main`, whose statements print values of the
//! declared types: built, passed through closures, `as` and generic
//! functions, compared, hashed, shown, encoded and decoded (by
//! `json.parse`, `json.decode`, `toml.parse`, at a type written at
//! the call or handed on by a function, a bound or a type that grows on
//! each call), put through `list.sequence` and `list.traverse`.
//!
//! Each expression is made for the type it must have, and each trait a
//! use needs is asked of the type first ([`Gen::has`]), so nearly every
//! program checks clean. What a decoder returns, a limit's `Err` too, is
//! printed: it is the program's output, which the two runs must agree
//! on, and no finding.
//!
//! This file uses `std` only: the fuzz target `fuzz_typed` includes it
//! by path.

/// The choices a program is made of. Once the bytes are used up every
/// choice is the first, which is the simplest: the program then ends
/// soon.
pub struct Choices<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Choices<'a> {
    pub fn new(bytes: &'a [u8]) -> Choices<'a> {
        Choices { bytes, at: 0 }
    }

    /// A number below `n`.
    fn below(&mut self, n: usize) -> usize {
        if n <= 1 {
            return 0;
        }
        let Some(&byte) = self.bytes.get(self.at) else {
            return 0;
        };
        self.at += 1;
        usize::from(byte) % n
    }

    /// One time in `n`; never once the bytes are used up.
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 1
    }
}

/// A type of a generated program.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ty {
    Int,
    Float,
    Bool,
    Str,
    /// `json.Value`
    Value,
    /// `json.JsonError`
    JsonError,
    /// `toml.TomlError`
    TomlError,
    List(Box<Ty>),
    Opt(Box<Ty>),
    Res(Box<Ty>, Box<Ty>),
    Map(Box<Ty>, Box<Ty>),
    Set(Box<Ty>),
    /// Two or three parts.
    Tuple(Vec<Ty>),
    /// A declaration of the program at its type arguments.
    Named(usize, Vec<Ty>),
    /// An alias of the program: the type it names.
    Alias(usize),
    /// The type parameter of this number of the declaration, impl or
    /// function it is written in: `a`, `b`, `c`.
    Param(usize),
    /// The record type of the program's second module, `twin.silt`,
    /// that has the name of its first declaration (`twin.Box0`): what
    /// the decoders and the impls must tell apart from that one.
    Other,
}

fn list(t: Ty) -> Ty {
    Ty::List(Box::new(t))
}

fn opt(t: Ty) -> Ty {
    Ty::Opt(Box::new(t))
}

fn res(t: Ty, e: Ty) -> Ty {
    Ty::Res(Box::new(t), Box::new(e))
}

/// The name of type parameter `i`.
fn param_name(i: usize) -> &'static str {
    ["a", "b", "c"][i]
}

/// A trait a use asks of a type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cap {
    Display,
    Equal,
    Compare,
    Hash,
    /// The program's own trait.
    Show,
    Decode,
    Encode,
}

impl Cap {
    const ALL: [Cap; 7] = [
        Cap::Display,
        Cap::Equal,
        Cap::Compare,
        Cap::Hash,
        Cap::Show,
        Cap::Decode,
        Cap::Encode,
    ];

    fn text(self) -> &'static str {
        match self {
            Cap::Display => "Display",
            Cap::Equal => "Equal",
            Cap::Compare => "Compare",
            Cap::Hash => "Hash",
            Cap::Show => "Show",
            Cap::Decode => "json.Decode",
            Cap::Encode => "json.Encode",
        }
    }
}

enum Shape {
    /// Its fields, each a name and a type.
    Record(Vec<(String, Ty)>),
    /// Its variants, each a name and the types of its fields. The
    /// first one never holds the type itself, so every value ends.
    Enum(Vec<(String, Vec<Ty>)>),
}

/// The `json.Decode` impl a declaration has.
#[derive(Clone)]
enum DecodeImpl {
    /// For the type at any arguments, each asked to be decodable.
    Generic,
    /// For the type at these arguments alone.
    At(Vec<Ty>),
}

/// A type declaration of the program, and the impls written for it.
struct Decl {
    name: String,
    params: usize,
    shape: Shape,
    decode: Option<DecodeImpl>,
    /// A generic `json.Encode` impl.
    encode: bool,
    /// A `Show` impl, which asks this trait of each parameter.
    show: Option<Cap>,
    /// A written `Display` impl.
    display: bool,
    /// An impl of the library's `Dec`, whose default method decodes
    /// (`Self.decode`), asking `json.Decode` of each parameter.
    dec: bool,
}

struct Alias {
    name: String,
    target: Ty,
    /// The declaration it is written after: it may be later than one
    /// that uses it.
    after: usize,
}

/// What an expression may use: the variables in scope, and what each
/// type parameter of the function or impl it is in is known to have.
#[derive(Clone, Default)]
struct Cx {
    vars: Vec<(String, Ty)>,
    caps: Vec<Vec<Cap>>,
    /// Whether each type parameter may be written as a type argument
    /// (`json.parse(text, a)`): one of an impl or a `type a` parameter
    /// may, one a value parameter binds may not.
    typed: Vec<bool>,
}

/// A generic function of the program.
struct Func {
    name: String,
    /// What each type variable is asked to have; the last is that of a
    /// `type` parameter when there is one.
    caps: Vec<Vec<Cap>>,
    /// The types of its value parameters.
    params: Vec<Ty>,
    type_param: bool,
}

/// Silt texts of values the generator picks from.
const INTS: &[&str] = &["1", "0", "2", "7", "-3", "42", "100"];
const FLOATS: &[&str] = &["1.5", "0.0", "-2.25", "1e3", "3.0"];
const STRINGS: &[&str] = &[
    "\"a\"",
    "\"\"",
    "\"x y\"",
    "\"\\u{e9}t\\u{e9}\"",
    "\"q\\\"t\"",
    "\"\\{b\\}\"",
    "\"line\\nnext\"",
];
/// JSON documents, some of the shapes the declarations decode from.
const JSON_TEXTS: &[&str] = &[
    "\"null\"",
    "\"[1, 2]\"",
    "\"\"\"{\"f0\": 1, \"f1\": \"s\", \"f2\": [true]}\"\"\"",
    "\"\"\"{\"inner\": 3}\"\"\"",
    "\"\"\"{\"variant\": \"X\", \"fields\": [1]}\"\"\"",
    "\"[[[[1]]]]\"",
    "\"1.5\"",
    "\"\"\"[{\"f0\": 0}, null, \"a\"]\"\"\"",
    "\"{string.repeat(\"[\", 130)}{string.repeat(\"]\", 130)}\"",
];
/// TOML documents.
const TOML_TEXTS: &[&str] = &[
    "\"f0 = 1\\nf1 = \\\"s\\\"\"",
    "\"\"",
    "\"[f0]\\nf0 = 2\"",
    "\"inner = 1\"",
];

/// What every program has before its own declarations: the trait
/// `Show`, a reader trait whose method decodes at a type it is given,
/// and generic functions that hand their types on to the decoders.
const LIBRARY: &str = r#"import json
import list
import result
import set
import string
import toml

type Deep(a) {
  inner: a,
}

type Rd {
  tag: Int,
}

trait Show {
  fn show(self) -> String
  fn show_twice(self) -> String {
    "{Show.show(self)}/{Show.show(self)}"
  }
}

trait Show for Int {
  fn show(self) -> String {
    "i{self}"
  }
}

trait Show for String {
  fn show(self) -> String {
    "s{self}"
  }
}

trait Reader {
  fn get(self, s: String, type t) -> Result(t, json.JsonError) where t: json.Decode
}

trait Reader for Rd {
  fn get(self, s: String, type t) -> Result(t, json.JsonError) where t: json.Decode {
    json.parse(s, t)
  }
}

fn ident(x: a) -> a {
  let y: a = x
  (y as a)
}

fn keep(x: a, xs: List(a)) -> List(a) {
  let ys: List(a) = list.prepend(xs, x)
  (ys as List(a))
}

fn pick(o: Option(a), d: a) -> a {
  match o {
    Some(v) -> v
    None -> d
  }
}

fn shown(x: a) -> String where a: Display {
  "{x}"
}

fn same(x: a, y: a) -> Bool where a: Equal {
  x == y
}

fn least(x: a, y: a) -> a where a: Compare {
  match {
    x < y -> x
    _ -> y
  }
}

fn bag(xs: List(a)) -> Set(a) where a: Hash {
  set.from_list(xs)
}

fn load(text: String, type a) -> Result(a, json.JsonError) where a: json.Decode {
  json.parse(text, a)
}

fn load_all(text: String, type a) -> Result(List(a), json.JsonError) where a: json.Decode {
  json.parse(text, List(a))
}

fn load_deep(text: String, type a) -> Result(Deep(a), json.JsonError) where a: json.Decode {
  json.parse(text, Deep(a))
}

fn trip(x: a, type t) -> Result(t, json.JsonError) where a: json.Encode, t: json.Decode {
  json.decode(json.encode(x), t)
}

fn round(x: a, type b) -> Result(b, json.JsonError) where a: json.Encode, b: json.Decode {
  json.parse(json.stringify(x), b)
}

fn via(r: q, text: String, type a) -> Result(a, json.JsonError) where q: Reader, a: json.Decode {
  Reader.get(r, text, a)
}

fn grow(n: Int, text: String, type a) -> String where a: json.Decode + Display {
  match n {
    0 -> match json.parse(text, a) {
      Ok(v) -> "{v}"
      Err(e) -> "{e}"
    }
    _ -> grow(n - 1, text, Deep(a))
  }
}

trait Dec: json.Decode {
  fn from_text(s: String) -> Result(Self, json.JsonError) {
    match json.parse(s, json.Value) {
      Ok(v) -> Self.decode(v)
      Err(e) -> Err(e)
    }
  }
}

fn via_dec(s: String, type t) -> Result(t, json.JsonError) where t: Dec {
  t.from_text(s)
}

fn toml_trip(x: a, type b) -> Result(b, toml.TomlError) where a: json.Encode, b: json.Decode {
  match toml.stringify(x) {
    Ok(text) -> toml.parse(text, b)
    Err(e) -> Err(e)
  }
}
"#;

/// The files of the program the choices `bytes` make, each a name and
/// a text: `main.silt` first, then the module it imports, if it does.
pub fn program(bytes: &[u8]) -> Vec<(String, String)> {
    let mut generator = Gen {
        ch: Choices::new(bytes),
        decls: Vec::new(),
        aliases: Vec::new(),
        funcs: Vec::new(),
        fresh: 0,
        other: false,
    };
    let main = generator.program();
    let mut files = vec![("main.silt".to_string(), main)];
    if generator.other {
        let name = &generator.decls[0].name;
        files.push((
            "twin.silt".to_string(),
            format!("pub type {name} {{\n  o: Int,\n}}\n"),
        ));
    }
    files
}

struct Gen<'a> {
    ch: Choices<'a>,
    decls: Vec<Decl>,
    aliases: Vec<Alias>,
    funcs: Vec<Func>,
    /// The count of the names made so far.
    fresh: usize,
    /// Whether the program has a second module, and types use
    /// [`Ty::Other`].
    other: bool,
}

const NAMES: &[&str] = &["Box", "Cell", "Node", "Pair", "Item", "Wrap", "Bag", "Slot"];

impl Gen<'_> {
    fn below(&mut self, n: usize) -> usize {
        self.ch.below(n)
    }

    fn pick(&mut self, items: &[&str]) -> String {
        items[self.below(items.len())].to_string()
    }

    /// A name not used before: `prefix` and a number.
    fn fresh(&mut self, prefix: &str) -> String {
        self.fresh += 1;
        format!("{prefix}{}", self.fresh)
    }

    // ── Types ───────────────────────────────────────────────────────

    /// `ty` with every alias replaced by what it names.
    fn norm(&self, ty: &Ty) -> Ty {
        let each = |ts: &[Ty]| ts.iter().map(|t| self.norm(t)).collect();
        let one = |t: &Ty| Box::new(self.norm(t));
        match ty {
            Ty::Alias(k) => self.norm(&self.aliases[*k].target),
            Ty::List(t) => Ty::List(one(t)),
            Ty::Opt(t) => Ty::Opt(one(t)),
            Ty::Set(t) => Ty::Set(one(t)),
            Ty::Res(a, b) => Ty::Res(one(a), one(b)),
            Ty::Map(k, v) => Ty::Map(one(k), one(v)),
            Ty::Tuple(ts) => Ty::Tuple(each(ts)),
            Ty::Named(j, args) => Ty::Named(*j, each(args)),
            other => other.clone(),
        }
    }

    /// The types of the fields of declaration `j` at the arguments
    /// `args`.
    fn fields_of(&self, j: usize, args: &[Ty]) -> Vec<Ty> {
        let raw: Vec<&Ty> = match &self.decls[j].shape {
            Shape::Record(fields) => fields.iter().map(|(_, t)| t).collect(),
            Shape::Enum(variants) => variants.iter().flat_map(|(_, ts)| ts).collect(),
        };
        raw.into_iter().map(|t| subst(t, args)).collect()
    }

    /// Whether `ty` has the trait `cap`, where `caps` says what each
    /// type parameter has.
    fn has(&self, cap: Cap, ty: &Ty, caps: &[Vec<Cap>]) -> bool {
        self.has_in(cap, ty, caps, &mut Vec::new())
    }

    fn has_in(
        &self,
        cap: Cap,
        ty: &Ty,
        caps: &[Vec<Cap>],
        seen: &mut Vec<(usize, Vec<Ty>)>,
    ) -> bool {
        let ty = self.norm(ty);
        let all = |ts: &[&Ty], seen: &mut Vec<(usize, Vec<Ty>)>| {
            ts.iter().all(|t| self.has_in(cap, t, caps, seen))
        };
        match (&ty, cap) {
            (Ty::Param(i), _) => caps.get(*i).is_some_and(|c| c.contains(&cap)),
            (Ty::Int | Ty::Str, _) => true,
            (Ty::Float | Ty::Bool, Cap::Show) => false,
            (Ty::Float | Ty::Bool, _) => true,
            (Ty::Value, Cap::Compare | Cap::Show) => false,
            (Ty::Value, _) => true,
            (Ty::JsonError | Ty::TomlError, Cap::Show | Cap::Decode | Cap::Encode) => false,
            (Ty::JsonError | Ty::TomlError, _) => true,
            (
                Ty::List(_) | Ty::Opt(_) | Ty::Tuple(_) | Ty::Res(..) | Ty::Map(..) | Ty::Set(_),
                Cap::Show,
            ) => false,
            (Ty::List(t), _) => all(&[t], seen),
            (Ty::Opt(t), Cap::Decode) => !matches!(self.norm(t), Ty::Opt(_)) && all(&[t], seen),
            (Ty::Opt(t), _) => all(&[t], seen),
            (Ty::Res(..), Cap::Decode | Cap::Encode) => false,
            (Ty::Res(a, b), _) => all(&[a, b], seen),
            (Ty::Map(..), Cap::Compare) => false,
            (Ty::Map(k, v), Cap::Decode | Cap::Encode) => **k == Ty::Str && all(&[v], seen),
            (Ty::Map(k, v), _) => all(&[k, v], seen),
            (Ty::Set(_), Cap::Compare | Cap::Decode | Cap::Encode) => false,
            (Ty::Set(t), _) => all(&[t], seen),
            (Ty::Tuple(ts), _) => all(&ts.iter().collect::<Vec<_>>(), seen),
            (Ty::Named(j, args), _) => {
                let decl = &self.decls[*j];
                let args_have = |cap: Cap, seen: &mut Vec<(usize, Vec<Ty>)>| {
                    args.iter().all(|t| self.has_in(cap, t, caps, seen))
                };
                match cap {
                    Cap::Show => match decl.show {
                        Some(bound) => args_have(bound, seen),
                        None => false,
                    },
                    Cap::Decode if decl.decode.is_some() => match &decl.decode {
                        Some(DecodeImpl::At(at)) => {
                            at.iter().map(|t| self.norm(t)).collect::<Vec<_>>() == *args
                        }
                        _ => args_have(Cap::Decode, seen),
                    },
                    Cap::Encode if decl.encode => args_have(Cap::Encode, seen),
                    Cap::Display if decl.display => args_have(Cap::Display, seen),
                    _ => {
                        let key = (*j, args.clone());
                        if seen.contains(&key) {
                            return true;
                        }
                        seen.push(key);
                        let fields = self.fields_of(*j, args);
                        fields.iter().all(|t| self.has_in(cap, t, caps, seen))
                    }
                }
            }
            (Ty::Other, Cap::Show) => false,
            (Ty::Other, _) => true,
            (Ty::Alias(_), _) => unreachable!("an alias is replaced"),
        }
    }

    /// `ty` as an annotation writes it.
    fn ty_text(&self, ty: &Ty) -> String {
        let each = |ts: &[Ty]| {
            ts.iter()
                .map(|t| self.ty_text(t))
                .collect::<Vec<_>>()
                .join(", ")
        };
        match ty {
            Ty::Int => "Int".into(),
            Ty::Float => "Float".into(),
            Ty::Bool => "Bool".into(),
            Ty::Str => "String".into(),
            Ty::Value => "json.Value".into(),
            Ty::JsonError => "json.JsonError".into(),
            Ty::TomlError => "toml.TomlError".into(),
            Ty::List(t) => format!("List({})", self.ty_text(t)),
            Ty::Opt(t) => format!("Option({})", self.ty_text(t)),
            Ty::Set(t) => format!("Set({})", self.ty_text(t)),
            Ty::Res(a, b) => format!("Result({}, {})", self.ty_text(a), self.ty_text(b)),
            Ty::Map(k, v) => format!("Map({}, {})", self.ty_text(k), self.ty_text(v)),
            Ty::Tuple(ts) => format!("({})", each(ts)),
            Ty::Named(j, args) if args.is_empty() => self.decls[*j].name.clone(),
            Ty::Named(j, args) => format!("{}({})", self.decls[*j].name, each(args)),
            Ty::Alias(k) => self.aliases[*k].name.clone(),
            Ty::Param(i) => param_name(*i).into(),
            Ty::Other => format!("twin.{}", self.decls[0].name),
        }
    }

    /// `ty` as an annotation writes it, now and then by an alias that
    /// names it.
    fn ty_name(&mut self, ty: &Ty) -> String {
        let norm = self.norm(ty);
        let alias = (0..self.aliases.len()).find(|k| self.norm(&self.aliases[*k].target) == norm);
        match alias {
            Some(k) if self.ch.one_in(2) => self.aliases[k].name.clone(),
            _ => self.ty_text(ty),
        }
    }

    /// A type of a field of declaration `own` with `params`
    /// parameters, nested at most `depth` deep; `own` itself where
    /// `selfish` allows (`Some(true)`: as it is, `Some(false)`: in a
    /// list or an option).
    fn field_ty(&mut self, own: usize, params: usize, depth: u32, selfish: Option<bool>) -> Ty {
        let me = || Ty::Named(own, (0..params).map(Ty::Param).collect());
        let inner =
            |g: &mut Self| g.field_ty(own, params, depth.saturating_sub(1), selfish.map(|_| false));
        match self.below(18) {
            0 => Ty::Int,
            1 => Ty::Str,
            2 => Ty::Bool,
            3 => Ty::Float,
            4..=6 if params > 0 => Ty::Param(self.below(params)),
            7 if depth > 0 => list(inner(self)),
            8 if depth > 0 => {
                let t = inner(self);
                match t {
                    Ty::Opt(_) => list(t),
                    t => opt(t),
                }
            }
            9 if depth > 0 => {
                let key = match self.below(3) {
                    0 => Ty::Str,
                    1 => Ty::Int,
                    _ => Ty::Param(0),
                };
                let key = if key == Ty::Param(0) && params == 0 {
                    Ty::Str
                } else {
                    key
                };
                Ty::Map(Box::new(key), Box::new(inner(self)))
            }
            10 if depth > 0 => Ty::Tuple(vec![inner(self), inner(self)]),
            11 | 12 if own > 0 => {
                // (An argument may hold `own` itself in a list or an
                // option, `Slot(List(Rec))`, where a written impl of `j`
                // bounds its parameter.)
                let j = self.below(own);
                let args = (0..self.decls[j].params)
                    .map(|_| match depth {
                        0 if params > 0 && self.ch.one_in(2) => Ty::Param(self.below(params)),
                        0 => Ty::Int,
                        _ => self.field_ty(own, params, depth - 1, selfish.map(|_| false)),
                    })
                    .collect();
                Ty::Named(j, args)
            }
            13 => match selfish {
                Some(true) => me(),
                Some(false) if self.ch.one_in(2) => opt(me()),
                Some(false) => list(me()),
                None => Ty::Int,
            },
            14 => {
                // An alias that names only earlier types.
                let usable: Vec<usize> = (0..self.aliases.len())
                    .filter(|k| self.aliases[*k].after < own)
                    .collect();
                match usable.is_empty() {
                    true => Ty::Str,
                    false => Ty::Alias(usable[self.below(usable.len())]),
                }
            }
            15 => Ty::Set(Box::new(match params {
                0 => Ty::Int,
                _ => Ty::Param(0),
            })),
            16 if self.other && self.ch.one_in(2) => Ty::Other,
            16 => Ty::Value,
            _ => Ty::Int,
        }
    }

    /// A type without parameters, nested at most `depth` deep, of the
    /// declarations before `decls`.
    fn concrete_ty(&mut self, decls: usize, depth: u32) -> Ty {
        let inner = |g: &mut Self| g.concrete_ty(decls, depth.saturating_sub(1));
        match self.below(16) {
            0 => Ty::Int,
            1 => Ty::Str,
            2 => Ty::Bool,
            3 => Ty::Float,
            4..=8 if decls > 0 => {
                let j = self.below(decls);
                let args = (0..self.decls[j].params)
                    .map(|_| match depth {
                        0 => Ty::Int,
                        _ => inner(self),
                    })
                    .collect();
                Ty::Named(j, args)
            }
            9 if depth > 0 => list(inner(self)),
            10 if depth > 0 => {
                let t = inner(self);
                match t {
                    Ty::Opt(_) => list(t),
                    t => opt(t),
                }
            }
            11 if depth > 0 => Ty::Tuple(vec![inner(self), inner(self)]),
            12 if depth > 0 => {
                let key = match self.ch.one_in(3) {
                    true => Ty::Int,
                    false => Ty::Str,
                };
                Ty::Map(Box::new(key), Box::new(inner(self)))
            }
            13 if !self.aliases.is_empty() => {
                let usable: Vec<usize> = (0..self.aliases.len())
                    .filter(|k| self.aliases[*k].after < decls)
                    .collect();
                match usable.is_empty() {
                    true => Ty::Int,
                    false => Ty::Alias(usable[self.below(usable.len())]),
                }
            }
            14 if depth > 0 => Ty::Set(Box::new(inner(self))),
            15 if self.other && self.ch.one_in(2) => Ty::Other,
            15 => Ty::Value,
            _ => Ty::Int,
        }
    }

    /// A concrete type that has each of `caps`.
    fn satisfying(&mut self, caps: &[Cap]) -> Ty {
        for _ in 0..6 {
            let ty = self.concrete_ty(self.decls.len(), 1);
            if caps.iter().all(|cap| self.has(*cap, &ty, &[])) {
                return ty;
            }
        }
        Ty::Int
    }

    /// A type over the type parameters `0..vars` of a function.
    fn param_ty(&mut self, vars: usize, depth: u32) -> Ty {
        let inner = |g: &mut Self| g.param_ty(vars, depth.saturating_sub(1));
        match self.below(8) {
            1 if depth > 0 => list(inner(self)),
            2 if depth > 0 => match inner(self) {
                Ty::Opt(t) => list(Ty::Opt(t)),
                t => opt(t),
            },
            3 if depth > 0 => Ty::Tuple(vec![inner(self), inner(self)]),
            4 if depth > 0 => Ty::Map(Box::new(Ty::Str), Box::new(inner(self))),
            5 if !self.decls.is_empty() => {
                let j = self.below(self.decls.len());
                let args = (0..self.decls[j].params).map(|_| inner(self)).collect();
                Ty::Named(j, args)
            }
            6 => Ty::Str,
            _ => Ty::Param(self.below(vars)),
        }
    }

    // ── Values and expressions ──────────────────────────────────────

    /// A JSON value.
    fn json_value(&mut self, depth: u32) -> String {
        match self.below(7) {
            0 => "json.Null".into(),
            1 => format!("json.Int({})", self.pick(INTS)),
            2 => format!("json.String({})", self.pick(STRINGS)),
            3 => format!("json.Float({})", self.pick(FLOATS)),
            4 => "json.Bool(true)".into(),
            5 if depth > 0 => {
                let items: Vec<String> = (0..1 + self.below(3))
                    .map(|_| self.json_value(depth - 1))
                    .collect();
                format!("json.Array([{}])", items.join(", "))
            }
            6 if depth > 0 => {
                let key = ["f0", "f1", "inner", "variant", "type"][self.below(5)];
                format!(
                    "json.Object(#{{ \"{key}\": {} }})",
                    self.json_value(depth - 1)
                )
            }
            _ => "json.Null".into(),
        }
    }

    /// A value of `ty` built by literals and constructors; a type
    /// parameter is a variable of `cx`. Where it stands its type is
    /// known (a field, an annotation): `[]` and `None` are not written
    /// alone.
    fn value(&mut self, ty: &Ty, depth: u32, cx: &Cx) -> String {
        let less = depth.saturating_sub(1);
        match ty {
            Ty::Alias(k) => {
                let target = self.aliases[*k].target.clone();
                self.value(&target, depth, cx)
            }
            Ty::Int => self.pick(INTS),
            Ty::Float => self.pick(FLOATS),
            Ty::Bool => self.pick(&["true", "false"]),
            Ty::Str => self.pick(STRINGS),
            Ty::Value => self.json_value(depth.min(2)),
            Ty::JsonError => format!("json.Other({}, 0, 0, 0)", self.pick(STRINGS)),
            Ty::TomlError => format!("toml.Other({}, 0, 0, 0)", self.pick(STRINGS)),
            Ty::Other => {
                let o = self.pick(INTS);
                format!("twin.{} {{ o: {o} }}", self.decls[0].name)
            }
            Ty::List(t) => match depth == 0 || self.below(4) == 0 {
                true => "[]".into(),
                false => {
                    let items: Vec<String> = (0..1 + self.below(2))
                        .map(|_| self.value(t, less, cx))
                        .collect();
                    format!("[{}]", items.join(", "))
                }
            },
            Ty::Opt(t) => match depth == 0 || self.below(3) == 0 {
                true => "None".into(),
                false => format!("Some({})", self.value(t, less, cx)),
            },
            Ty::Res(a, b) => match self.below(2) {
                0 if self.valued(a, cx) => format!("Ok({})", self.value(a, less, cx)),
                _ => format!("Err({})", self.value(b, less, cx)),
            },
            Ty::Map(k, v) => {
                match depth == 0 || self.below(4) == 0 || !self.has(Cap::Hash, k, &cx.caps) {
                    true => "#{}".into(),
                    false => {
                        // (A key written twice is an error of the literal.)
                        let mut entries: Vec<(String, String)> = Vec::new();
                        for _ in 0..1 + self.below(2) {
                            let key = self.value(k, less, cx);
                            let value = self.value(v, less, cx);
                            if !entries.iter().any(|(known, _)| *known == key) {
                                entries.push((key, value));
                            }
                        }
                        let entries: Vec<String> =
                            entries.iter().map(|(k, v)| format!("{k}: {v}")).collect();
                        format!("#{{ {} }}", entries.join(", "))
                    }
                }
            }
            Ty::Set(t) => {
                match depth == 0 || self.below(4) == 0 || !self.has(Cap::Hash, t, &cx.caps) {
                    true => "#[]".into(),
                    false => {
                        let items: Vec<String> = (0..1 + self.below(2))
                            .map(|_| self.value(t, less, cx))
                            .collect();
                        format!("#[{}]", items.join(", "))
                    }
                }
            }
            Ty::Tuple(ts) => {
                let parts: Vec<String> = ts.iter().map(|t| self.value(t, less, cx)).collect();
                format!("({})", parts.join(", "))
            }
            Ty::Param(i) => {
                let found = cx.vars.iter().find(|(_, t)| *t == Ty::Param(*i));
                found.expect("a variable of each type parameter").0.clone()
            }
            Ty::Named(j, args) => {
                let name = self.decls[*j].name.clone();
                match &self.decls[*j].shape {
                    Shape::Record(fields) => {
                        let fields: Vec<(String, Ty)> = fields
                            .iter()
                            .map(|(f, t)| (f.clone(), subst(t, args)))
                            .collect();
                        let parts: Vec<String> = fields
                            .iter()
                            .map(|(f, t)| format!("{f}: {}", self.value(t, less, cx)))
                            .collect();
                        format!("{name} {{ {} }}", parts.join(", "))
                    }
                    Shape::Enum(variants) => {
                        let count = variants.len();
                        let which = match depth {
                            0 => 0,
                            _ => self.below(count),
                        };
                        let (variant, payload) = match &self.decls[*j].shape {
                            Shape::Enum(variants) => variants[which].clone(),
                            Shape::Record(_) => unreachable!(),
                        };
                        if payload.is_empty() {
                            return variant;
                        }
                        let parts: Vec<String> = payload
                            .iter()
                            .map(|t| self.value(&subst(t, args), less, cx))
                            .collect();
                        format!("{variant}({})", parts.join(", "))
                    }
                }
            }
        }
    }

    /// Whether a value of `ty` can be built in `cx`: each type
    /// parameter it names has a variable.
    fn valued(&self, ty: &Ty, cx: &Cx) -> bool {
        (0..cx.caps.len())
            .all(|i| !mentions(ty, i) || cx.vars.iter().any(|(_, t)| *t == Ty::Param(i)))
    }

    /// Whether `ty` may be written as a type argument in `cx`.
    fn typeable(&self, ty: &Ty, cx: &Cx) -> bool {
        (0..cx.caps.len()).all(|i| !mentions(ty, i) || cx.typed.get(i).copied().unwrap_or(false))
    }

    /// Whether the toml decoders take `ty`: a record, an enum with a
    /// variant with fields, a type with a `json.Decode` impl, a
    /// `json.Value`, or a parameter (which the bound vouches for).
    fn toml_ok(&self, ty: &Ty) -> bool {
        match self.norm(ty) {
            Ty::Value | Ty::Param(_) | Ty::Other => true,
            Ty::Named(j, _) => {
                let decl = &self.decls[j];
                decl.decode.is_some()
                    || match &decl.shape {
                        Shape::Record(_) => true,
                        Shape::Enum(variants) => variants.iter().any(|(_, ts)| !ts.is_empty()),
                    }
            }
            _ => false,
        }
    }

    /// The variables of `cx` of type `ty`.
    fn vars_of(&self, ty: &Ty, cx: &Cx) -> Vec<String> {
        let norm = self.norm(ty);
        (cx.vars.iter())
            .filter(|(_, t)| self.norm(t) == norm)
            .map(|(v, _)| v.clone())
            .collect()
    }

    /// An expression of `ty` without parts: a variable, or a value
    /// with its type written.
    fn leaf(&mut self, ty: &Ty, cx: &Cx) -> String {
        let vars = self.vars_of(ty, cx);
        if !vars.is_empty() && self.below(3) != 2 {
            return vars[self.below(vars.len())].clone();
        }
        let value = self.value(ty, 2, cx);
        match self.norm(ty) {
            Ty::Int | Ty::Float | Ty::Bool | Ty::Str | Ty::Param(_) => value,
            _ => format!("({value} as {})", self.ty_name(ty)),
        }
    }

    /// Some type, for a part whose type is free.
    fn any_ty(&mut self, cx: &Cx) -> Ty {
        let params: Vec<usize> = (0..cx.caps.len())
            .filter(|i| cx.vars.iter().any(|(_, t)| *t == Ty::Param(*i)))
            .collect();
        match params.is_empty() || self.ch.one_in(3) {
            true => self.concrete_ty(self.decls.len(), 1),
            false => Ty::Param(params[self.below(params.len())]),
        }
    }

    /// A type that has `cap`, concrete or a parameter of `cx` that
    /// has it.
    fn ty_with(&mut self, cap: Cap, cx: &Cx) -> Ty {
        // A type a decoder is given is written: a parameter of a value
        // is not.
        let params: Vec<usize> = (0..cx.caps.len())
            .filter(|i| cx.caps[*i].contains(&cap))
            .filter(|i| match cap {
                Cap::Decode => cx.typed[*i],
                _ => cx.vars.iter().any(|(_, t)| *t == Ty::Param(*i)),
            })
            .collect();
        if !params.is_empty() && self.ch.one_in(2) {
            return Ty::Param(params[self.below(params.len())]);
        }
        self.satisfying(&[cap])
    }

    /// An expression of type `ty` in `cx`, nested about `depth` deep.
    fn expr(&mut self, ty: &Ty, depth: u32, cx: &Cx) -> String {
        if depth == 0 {
            return self.leaf(ty, cx);
        }
        let d = depth - 1;
        match self.below(14) {
            0 | 1 => self.leaf(ty, cx),
            2 => format!("ident({})", self.expr(ty, d, cx)),
            3 => {
                let e = self.expr(ty, d, cx);
                format!("({e} as {})", self.ty_name(ty))
            }
            4 => {
                let z = self.fresh("z");
                format!("({{ {z} -> {z} }}({}))", self.expr(ty, d, cx))
            }
            5 => {
                let z = self.fresh("z");
                let annotation = self.ty_name(ty);
                format!("({{ {z}: {annotation} -> {z} }}({}))", self.expr(ty, d, cx))
            }
            6 => format!(
                "pick(list.first([{}]), {})",
                self.expr(ty, d, cx),
                self.expr(ty, d, cx)
            ),
            7 => {
                let other = self.any_ty(cx);
                let (u, w) = (self.fresh("u"), self.fresh("w"));
                let first = self.expr(&other, d, cx);
                let second = self.expr(ty, d, cx);
                format!("{{\n    let (_{u}, {w}) = ({first}, {second})\n    {w}\n  }}")
            }
            8 => format!("({} |> ident)", self.expr(ty, d, cx)),
            9 => {
                let w = self.fresh("w");
                let annotation = self.ty_name(ty);
                let e = self.expr(ty, d, cx);
                format!("{{\n    let {w}: {annotation} = {e}\n    {w}\n  }}")
            }
            _ => match self.special(ty, d, cx) {
                Some(e) => e,
                None => self.leaf(ty, cx),
            },
        }
    }

    /// An expression of `ty` that is particular to it, or none.
    fn special(&mut self, ty: &Ty, d: u32, cx: &Cx) -> Option<String> {
        let norm = self.norm(ty);
        let caps = cx.caps.clone();
        Some(match &norm {
            Ty::Int => match self.below(2) {
                0 => {
                    let t = self.any_ty(cx);
                    format!("list.length({})", self.expr(&list(t), d, cx))
                }
                _ => format!(
                    "({} + {})",
                    self.expr(&Ty::Int, d, cx),
                    self.expr(&Ty::Int, d, cx)
                ),
            },
            Ty::Str => match self.below(7) {
                0 => {
                    let t = self.ty_with(Cap::Display, cx);
                    format!("shown({})", self.expr(&t, d, cx))
                }
                1 => {
                    let t = self.ty_with(Cap::Show, cx);
                    let method = self.pick(&["show", "show_twice"]);
                    format!("Show.{method}({})", self.expr(&t, d, cx))
                }
                2 => {
                    let t = self.ty_with(Cap::Encode, cx);
                    let how = self.pick(&["stringify", "pretty"]);
                    format!("json.{how}({})", self.expr(&t, d, cx))
                }
                3 => {
                    let t = self.ty_with(Cap::Decode, cx);
                    if !self.has(Cap::Display, &t, &caps) {
                        return None;
                    }
                    let n = match self.ch.one_in(4) {
                        true => 30 + self.below(8),
                        false => self.below(3),
                    };
                    let text = self.json_text(&t, d, cx);
                    format!("grow({n}, {text}, {})", self.ty_name(&t))
                }
                4 => {
                    let vars: Vec<String> = (cx.vars.iter())
                        .filter(|(_, t)| self.has(Cap::Display, t, &caps))
                        .map(|(v, _)| v.clone())
                        .collect();
                    match vars.is_empty() {
                        true => return None,
                        false => {
                            let v = vars[self.below(vars.len())].clone();
                            format!("\"<{{{v}}}> {{{v}}}\"")
                        }
                    }
                }
                5 => {
                    let t = self.ty_with(Cap::Decode, cx);
                    if !self.has(Cap::Display, &t, &caps) {
                        return None;
                    }
                    format!(
                        "match ({}) {{\n    Ok(v) -> \"{{v}}\"\n    Err(e) -> \"{{e}}\"\n  }}",
                        self.decoded(&t, d, cx)
                    )
                }
                _ => return None,
            },
            Ty::Bool => match self.below(6) {
                0 => {
                    let t = self.ty_with(Cap::Equal, cx);
                    format!("same({}, {})", self.expr(&t, d, cx), self.expr(&t, d, cx))
                }
                1 => {
                    let t = self.ty_with(Cap::Equal, cx);
                    let op = self.pick(&["==", "!="]);
                    format!("({} {op} {})", self.expr(&t, d, cx), self.expr(&t, d, cx))
                }
                2 => {
                    let t = self.ty_with(Cap::Compare, cx);
                    let op = self.pick(&["<", ">=", "<="]);
                    format!("({} {op} {})", self.expr(&t, d, cx), self.expr(&t, d, cx))
                }
                3 => {
                    let t = self.ty_with(Cap::Hash, cx);
                    format!(
                        "set.contains(bag([{}]), {})",
                        self.expr(&t, d, cx),
                        self.expr(&t, d, cx)
                    )
                }
                4 => {
                    let t = self.ty_with(Cap::Decode, cx);
                    format!("result.is_ok({})", self.decoded(&t, d, cx))
                }
                _ => return None,
            },
            Ty::List(t) => match self.below(6) {
                0 => format!("keep({}, {})", self.expr(t, d, cx), self.expr(ty, d, cx)),
                1 => format!("list.reverse({})", self.expr(ty, d, cx)),
                2 if self.has(Cap::Compare, t, &caps) => {
                    format!("list.sort({})", self.expr(ty, d, cx))
                }
                3 if self.has(Cap::Equal, t, &caps) => {
                    format!("list.unique({})", self.expr(ty, d, cx))
                }
                4 => {
                    let q = self.fresh("q");
                    format!("list.map({}) {{ {q} -> ident({q}) }}", self.expr(ty, d, cx))
                }
                5 if self.has(Cap::Hash, t, &caps) => {
                    format!("set.to_list(bag({}))", self.expr(ty, d, cx))
                }
                _ => return None,
            },
            Ty::Opt(t) => match (self.below(4), &**t) {
                (0, _) => format!("list.first({})", self.expr(&list((**t).clone()), d, cx)),
                (1, _) if self.has(Cap::Decode, t, &caps) && self.typeable(t, cx) => {
                    format!("result.to_option({})", self.decoded(t, d, cx))
                }
                (2, Ty::List(u)) => {
                    let items: Vec<String> = (0..self.below(3))
                        .map(|_| self.expr(&opt((**u).clone()), d, cx))
                        .collect();
                    let e = format!("list.sequence([{}])", items.join(", "));
                    format!("({e} as {})", self.ty_name(ty))
                }
                (3, Ty::List(u)) => {
                    let q = self.fresh("q");
                    let xs = self.expr(&list((**u).clone()), d, cx);
                    format!("list.traverse({xs}) {{ {q} -> Some({q}) }}")
                }
                _ => return None,
            },
            Ty::Res(t, e)
                if **e == Ty::JsonError
                    && self.has(Cap::Decode, t, &caps)
                    && self.typeable(t, cx) =>
            {
                self.decoded(t, d, cx)
            }
            Ty::Res(t, e)
                if **e == Ty::TomlError
                    && self.has(Cap::Decode, t, &caps)
                    && self.typeable(t, cx)
                    && self.toml_ok(t) =>
            {
                self.toml_decoded(t, d, cx)
            }
            Ty::Res(t, e) => match &**t {
                Ty::List(u) if self.ch.one_in(2) => {
                    let one = res((**u).clone(), (**e).clone());
                    let items: Vec<String> =
                        (0..self.below(3)).map(|_| self.expr(&one, d, cx)).collect();
                    let s = format!("list.sequence([{}])", items.join(", "));
                    format!("({s} as {})", self.ty_name(ty))
                }
                Ty::List(u) => {
                    let q = self.fresh("q");
                    let xs = self.expr(&list((**u).clone()), d, cx);
                    let s = format!("list.traverse({xs}) {{ {q} -> Ok({q}) }}");
                    format!("({s} as {})", self.ty_name(ty))
                }
                _ => return None,
            },
            Ty::Value => {
                let t = self.ty_with(Cap::Encode, cx);
                format!("json.encode({})", self.expr(&t, d, cx))
            }
            Ty::Set(t) if self.has(Cap::Hash, t, &caps) => {
                format!("bag({})", self.expr(&list((**t).clone()), d, cx))
            }
            Ty::Named(j, args) => match &self.decls[*j].shape {
                Shape::Record(fields) => {
                    let fields = fields.clone();
                    let k = self.below(fields.len());
                    let (field, field_ty) = (fields[k].0.clone(), subst(&fields[k].1, args));
                    let whole = self.expr(ty, d, cx);
                    let part = self.expr(&field_ty, d, cx);
                    format!("({whole}).{{ {field}: {part} }}")
                }
                Shape::Enum(_) => return None,
            },
            _ => return None,
        })
    }

    /// An expression of a JSON text, of a value of `ty` as a rule.
    fn json_text(&mut self, ty: &Ty, d: u32, cx: &Cx) -> String {
        let caps = cx.caps.clone();
        match self.below(4) {
            0 | 1 if self.has(Cap::Encode, ty, &caps) && self.valued(ty, cx) => {
                format!("json.stringify({})", self.expr(ty, d, cx))
            }
            2 => {
                let t = self.ty_with(Cap::Encode, cx);
                format!("json.pretty({})", self.expr(&t, d, cx))
            }
            _ => self.pick(JSON_TEXTS),
        }
    }

    /// An expression of type `Result(ty, json.JsonError)`: a decoding
    /// at `ty`, written at the call or handed on.
    fn decoded(&mut self, ty: &Ty, d: u32, cx: &Cx) -> String {
        let caps = cx.caps.clone();
        let name = self.ty_name(ty);
        let valued = self.valued(ty, cx);
        let encodable = self.has(Cap::Encode, ty, &caps) && valued;
        match self.below(8) {
            0 => format!("json.parse({}, {name})", self.json_text(ty, d, cx)),
            1 => format!("load({}, {name})", self.json_text(ty, d, cx)),
            2 => {
                let value = match encodable && self.ch.one_in(2) {
                    true => format!("json.encode({})", self.expr(ty, d, cx)),
                    false => self.expr(&Ty::Value, d, cx),
                };
                format!("json.decode({value}, {name})")
            }
            3 if encodable => format!("trip({}, {name})", self.expr(ty, d, cx)),
            4 => {
                let t = match encodable {
                    true => ty.clone(),
                    false => self.ty_with(Cap::Encode, cx),
                };
                format!("round({}, {name})", self.expr(&t, d, cx))
            }
            5 => format!(
                "via(Rd {{ tag: 1 }}, {}, {name})",
                self.json_text(ty, d, cx)
            ),
            7 if matches!(self.norm(ty), Ty::Named(j, _) if self.decls[j].dec) => {
                let text = self.json_text(ty, d, cx);
                match self.ch.one_in(2) {
                    true => format!("via_dec({text}, {name})"),
                    false => format!("{name}.from_text({text})"),
                }
            }
            6 if valued => {
                let q = self.fresh("q");
                let fallback = self.expr(ty, d, cx);
                format!(
                    "result.map(load_all({}, {name})) {{ {q} -> pick(list.first({q}), {fallback}) }}",
                    self.json_text(&list(ty.clone()), d, cx)
                )
            }
            _ => {
                let q = self.fresh("q");
                format!(
                    "result.map(load_deep({}, {name})) {{ {q} -> {q}.inner }}",
                    self.pick(JSON_TEXTS)
                )
            }
        }
    }

    /// An expression of type `Result(ty, toml.TomlError)`.
    fn toml_decoded(&mut self, ty: &Ty, d: u32, cx: &Cx) -> String {
        let caps = cx.caps.clone();
        let name = self.ty_name(ty);
        match self.below(3) {
            0 if self.has(Cap::Encode, ty, &caps) && self.valued(ty, cx) => {
                format!("toml_trip({}, {name})", self.expr(ty, d, cx))
            }
            1 => {
                let t = self.ty_with(Cap::Encode, cx);
                let e = self.expr(&t, d, cx);
                format!("toml.parse(result.unwrap_or(toml.stringify({e}), \"\"), {name})")
            }
            _ => format!("toml.parse({}, {name})", self.pick(TOML_TEXTS)),
        }
    }

    // ── Declarations ────────────────────────────────────────────────

    fn declare(&mut self) {
        let count = 1 + self.below(5);
        for own in 0..count {
            // An alias of the types before, written after this one.
            if own > 0 && self.ch.one_in(3) {
                let target = self.concrete_ty(own, 2);
                let name = format!("Al{}", self.aliases.len());
                self.aliases.push(Alias {
                    name,
                    target,
                    after: own,
                });
            }
            let params = self.below(3);
            let name = format!("{}{own}", NAMES[self.below(NAMES.len())]);
            let shape = match self.below(2) {
                0 => {
                    let mut fields = Vec::new();
                    for k in 0..1 + self.below(3) {
                        let field = match self.ch.one_in(10) {
                            true if !fields.iter().any(|(f, _)| f == "type") => "type".to_string(),
                            _ => format!("f{k}"),
                        };
                        fields.push((field, self.field_ty(own, params, 2, Some(false))));
                    }
                    for p in 0..params {
                        if !fields.iter().any(|(_, t)| mentions(t, p)) {
                            fields.push((format!("p{p}"), Ty::Param(p)));
                        }
                    }
                    Shape::Record(fields)
                }
                _ => {
                    let mut variants = Vec::new();
                    for v in 0..1 + self.below(4) {
                        let selfish = match v {
                            0 => None,
                            _ => Some(true),
                        };
                        let payload: Vec<Ty> = (0..self.below(3))
                            .map(|_| self.field_ty(own, params, 1, selfish))
                            .collect();
                        variants.push((format!("{name}V{v}"), payload));
                    }
                    for p in 0..params {
                        if !variants
                            .iter()
                            .any(|(_, ts)| ts.iter().any(|t| mentions(t, p)))
                        {
                            let last = variants.len() - 1;
                            variants[last].1.push(Ty::Param(p));
                        }
                    }
                    Shape::Enum(variants)
                }
            };
            self.decls.push(Decl {
                name,
                params,
                shape,
                decode: None,
                encode: false,
                show: None,
                display: false,
                dec: false,
            });
            // The impls, which later declarations' fields may count on.
            let decode = match self.below(4) {
                1 => Some(DecodeImpl::Generic),
                2 if params > 0 => Some(DecodeImpl::At(
                    (0..params).map(|_| self.concrete_ty(own, 0)).collect(),
                )),
                _ => None,
            };
            let decl = &mut self.decls[own];
            decl.decode = decode;
            decl.encode = self.ch.below(4) == 1;
            decl.show = match self.ch.below(3) {
                1 => Some(Cap::Show),
                2 => Some(Cap::Display),
                _ => None,
            };
            decl.display = self.ch.below(5) == 1;
            let me = Ty::Named(own, (0..params).map(Ty::Param).collect());
            self.decls[own].dec =
                self.ch.one_in(2) && self.has(Cap::Decode, &me, &vec![vec![Cap::Decode]; params]);
        }
    }

    fn decl_text(&self, j: usize) -> String {
        let decl = &self.decls[j];
        let params: Vec<&str> = (0..decl.params).map(param_name).collect();
        let head = match params.is_empty() {
            true => decl.name.clone(),
            false => format!("{}({})", decl.name, params.join(", ")),
        };
        let mut out = format!("type {head} {{\n");
        match &decl.shape {
            Shape::Record(fields) => {
                for (f, t) in fields {
                    out.push_str(&format!("  {f}: {},\n", self.ty_text(t)));
                }
            }
            Shape::Enum(variants) => {
                for (v, ts) in variants {
                    match ts.is_empty() {
                        true => out.push_str(&format!("  {v},\n")),
                        false => {
                            let ts: Vec<String> = ts.iter().map(|t| self.ty_text(t)).collect();
                            out.push_str(&format!("  {v}({}),\n", ts.join(", ")));
                        }
                    }
                }
            }
        }
        out.push_str("}\n");
        out
    }

    /// The head of an impl of `trait_name` for declaration `j`, each
    /// parameter asked to have `bound`.
    fn impl_head(&self, trait_name: &str, j: usize, bound: Cap) -> String {
        let decl = &self.decls[j];
        let params: Vec<&str> = (0..decl.params).map(param_name).collect();
        match params.is_empty() {
            true => format!("trait {trait_name} for {}", decl.name),
            false => {
                let wheres: Vec<String> = params
                    .iter()
                    .map(|p| format!("{p}: {}", bound.text()))
                    .collect();
                format!(
                    "trait {trait_name} for {}({}) where {}",
                    decl.name,
                    params.join(", "),
                    wheres.join(", ")
                )
            }
        }
    }

    /// A text of a value of declaration `j` held in `self`, the parts
    /// shown that have `bound` given that each parameter has it.
    fn describe(&mut self, j: usize, bound: Cap) -> String {
        let caps = vec![vec![bound]; self.decls[j].params];
        let shows = |g: &Self, t: &Ty, e: &str| -> Option<String> {
            match bound {
                Cap::Show if g.has(Cap::Show, t, &caps) => Some(format!("{{Show.show({e})}}")),
                Cap::Display if g.has(Cap::Display, t, &caps) => Some(format!("{{{e}}}")),
                _ => None,
            }
        };
        let name = self.decls[j].name.clone();
        match &self.decls[j].shape {
            Shape::Record(fields) => {
                let parts: Vec<String> = (fields.iter())
                    .filter_map(|(f, t)| shows(self, t, &format!("self.{f}")))
                    .collect();
                format!("\"{name}<{}>\"", parts.join(" "))
            }
            Shape::Enum(variants) => {
                let mut out = "match self {\n".to_string();
                for (v, ts) in variants {
                    let names: Vec<String> = (0..ts.len()).map(|k| format!("x{k}")).collect();
                    let parts: Vec<String> = (ts.iter().zip(&names))
                        .filter_map(|(t, x)| shows(self, t, x))
                        .collect();
                    let pattern = match ts.is_empty() {
                        true => v.clone(),
                        false => {
                            let binds: Vec<String> = (ts.iter().zip(&names))
                                .map(|(t, x)| match shows(self, t, x) {
                                    Some(_) => x.clone(),
                                    None => "_".to_string(),
                                })
                                .collect();
                            format!("{v}({})", binds.join(", "))
                        }
                    };
                    out.push_str(&format!("      {pattern} -> \"{v} {}\"\n", parts.join(" ")));
                }
                out.push_str("    }");
                out
            }
        }
    }

    fn impls_text(&mut self, j: usize) -> String {
        let mut out = String::new();
        let params = self.decls[j].params;
        let name = self.decls[j].name.clone();
        if let Some(bound) = self.decls[j].show {
            let head = self.impl_head("Show", j, bound);
            let body = self.describe(j, bound);
            out.push_str(&format!(
                "\n{head} {{\n  fn show(self) -> String {{\n    {body}\n  }}\n}}\n"
            ));
        }
        if self.decls[j].display {
            let head = self.impl_head("Display", j, Cap::Display);
            let body = self.describe(j, Cap::Display);
            out.push_str(&format!(
                "\n{head} {{\n  fn display(self) -> String {{\n    {body}\n  }}\n}}\n"
            ));
        }
        if self.decls[j].encode {
            let head = self.impl_head("json.Encode", j, Cap::Encode);
            let caps = vec![vec![Cap::Encode]; params];
            let body = match &self.decls[j].shape {
                Shape::Record(fields) => {
                    let mut parts = vec![format!("json.String(\"{name}\")")];
                    parts.extend(
                        (fields.iter())
                            .filter(|(_, t)| self.has(Cap::Encode, t, &caps))
                            .map(|(f, _)| format!("json.encode(self.{f})")),
                    );
                    format!("json.Array([{}])", parts.join(", "))
                }
                Shape::Enum(_) => format!("json.String(\"{name}\")"),
            };
            out.push_str(&format!(
                "\n{head} {{\n  fn encode(self) -> json.Value {{\n    {body}\n  }}\n}}\n"
            ));
        }
        if self.decls[j].dec {
            let head = self.impl_head("Dec", j, Cap::Decode);
            out.push_str(&format!("\n{head} {{}}\n"));
        }
        if let Some(decode) = self.decls[j].decode.clone() {
            let (head, self_ty, cx) = match &decode {
                DecodeImpl::Generic => {
                    let head = self.impl_head("json.Decode", j, Cap::Decode);
                    let cx = Cx {
                        vars: (0..params)
                            .map(|i| (format!("x{i}"), Ty::Param(i)))
                            .collect(),
                        caps: vec![vec![Cap::Decode]; params],
                        typed: vec![true; params],
                    };
                    (head, Ty::Named(j, (0..params).map(Ty::Param).collect()), cx)
                }
                DecodeImpl::At(args) => {
                    let args_text: Vec<String> = args.iter().map(|t| self.ty_text(t)).collect();
                    let head = format!("trait json.Decode for {name}({})", args_text.join(", "));
                    (head, Ty::Named(j, args.clone()), Cx::default())
                }
            };
            let arm = |g: &mut Self, source: &str| {
                let mut lets = String::new();
                for i in 0..cx.caps.len() {
                    let p = param_name(i);
                    match g.ch.one_in(2) {
                        true => lets
                            .push_str(&format!("        let x{i} = json.decode({source}, {p})?\n")),
                        false => {
                            lets.push_str(&format!("        let x{i} = {p}.decode({source})?\n"))
                        }
                    }
                }
                let value = g.value(&self_ty, 2, &cx);
                format!("{{\n{lets}        Ok({value})\n      }}")
            };
            let first = arm(self, "first");
            let other = arm(self, "other");
            out.push_str(&format!(
                "\n{head} {{\n  fn decode(value: json.Value) -> Result(Self, json.JsonError) {{\n    \
                 match value {{\n      json.Null -> Err(json.Other(\"no {name}\", 0, 0, 0))\n      \
                 json.Array([first, ..]) -> {first}\n      other -> {other}\n    }}\n  }}\n}}\n"
            ));
        }
        out
    }

    // ── Functions ───────────────────────────────────────────────────

    /// A generic function: its parameters `p0`, `p1` of its type
    /// variables and others of types over them, bounds, and a body that
    /// annotates with the variables.
    fn function(&mut self) -> String {
        let vars = 1 + self.below(2);
        let mut caps: Vec<Vec<Cap>> = (0..vars)
            .map(|_| {
                Cap::ALL
                    .iter()
                    .copied()
                    .filter(|_| self.ch.one_in(4))
                    .collect()
            })
            .collect();
        // A `type` parameter, which only a decoder is given.
        let type_param = self.ch.one_in(3);
        if type_param {
            caps.push(match self.ch.one_in(2) {
                true => vec![Cap::Decode, Cap::Display],
                false => vec![Cap::Decode],
            });
        }
        let mut params: Vec<Ty> = (0..vars).map(Ty::Param).collect();
        for _ in 0..self.below(3) {
            let t = self.param_ty(vars, 1);
            params.push(t);
        }
        let mut cx = Cx {
            vars: params
                .iter()
                .enumerate()
                .map(|(i, t)| (format!("p{i}"), t.clone()))
                .collect(),
            caps: caps.clone(),
            typed: (0..caps.len()).map(|i| i >= vars).collect(),
        };
        let ret = match self.below(6) {
            0 if type_param && self.ch.one_in(2) => res(Ty::Param(vars), Ty::JsonError),
            0 => Ty::Str,
            1 => Ty::Bool,
            2 => {
                let decodable: Vec<usize> = (0..vars)
                    .filter(|i| caps[*i].contains(&Cap::Decode))
                    .collect();
                match decodable.is_empty() {
                    true => Ty::Param(0),
                    false => res(
                        Ty::Param(decodable[self.below(decodable.len())]),
                        Ty::JsonError,
                    ),
                }
            }
            _ => self.param_ty(vars, 2),
        };
        let mut body = String::new();
        for _ in 0..self.below(3) {
            let t = self.param_ty(vars, 1);
            let y = self.fresh("y");
            let annotation = self.ty_name(&t);
            let e = self.expr(&t, 2, &cx);
            body.push_str(&format!("  let {y}: {annotation} = {e}\n"));
            cx.vars.push((y, t));
        }
        if self.ch.one_in(3) {
            let t = self.param_ty(vars, 1);
            let annotation = self.ty_text(&t);
            let f = self.fresh("f");
            let z = self.fresh("z");
            body.push_str(&format!(
                "  let {f}: Fn({annotation}) -> {annotation} = {{ {z} -> {z} }}\n"
            ));
            let arg = self.expr(&t, 1, &cx);
            body.push_str(&format!("  let _ = {f}({arg})\n"));
        }
        let last = self.expr(&ret, 3, &cx);
        body.push_str(&format!("  {last}\n"));
        let name = format!("g{}", self.funcs.len());
        let mut param_text: Vec<String> = (params.iter().enumerate())
            .map(|(i, t)| format!("p{i}: {}", self.ty_text(t)))
            .collect();
        if type_param {
            param_text.push(format!("type {}", param_name(vars)));
        }
        let wheres: Vec<String> = (caps.iter().enumerate())
            .filter(|(_, c)| !c.is_empty())
            .map(|(i, c)| {
                let traits: Vec<&str> = c.iter().map(|cap| cap.text()).collect();
                format!("{}: {}", param_name(i), traits.join(" + "))
            })
            .collect();
        let where_text = match wheres.is_empty() {
            true => String::new(),
            false => format!(" where {}", wheres.join(", ")),
        };
        let text = format!(
            "fn {name}({}) -> {}{where_text} {{\n{body}}}\n",
            param_text.join(", "),
            self.ty_text(&ret)
        );
        self.funcs.push(Func {
            name,
            caps,
            params,
            type_param,
        });
        text
    }

    // ── main ────────────────────────────────────────────────────────

    /// A type for a statement of `main`: a declared one as a rule.
    fn main_ty(&mut self) -> Ty {
        let decls = self.decls.len();
        match self.below(3) {
            0 if decls > 0 => {
                let j = self.below(decls);
                let args = (0..self.decls[j].params)
                    .map(|_| self.concrete_ty(decls, 1))
                    .collect();
                Ty::Named(j, args)
            }
            _ => self.concrete_ty(decls, 2),
        }
    }

    fn statement(&mut self, cx: &mut Cx) -> String {
        let ty = self.main_ty();
        match self.below(9) {
            0 | 1 => {
                let v = self.fresh("v");
                let e = self.expr(&ty, 3, cx);
                let annotation = match self.ch.one_in(3) {
                    true => String::new(),
                    false => format!(": {}", self.ty_name(&ty)),
                };
                cx.vars.push((v.clone(), ty));
                format!("let {v}{annotation} = {e}")
            }
            2 => format!("println({})", self.expr(&ty, 3, cx)),
            3 | 4 => {
                let t = self.ty_with(Cap::Decode, cx);
                let e = match self.below(3) {
                    0 if self.toml_ok(&t) => self.toml_decoded(&t, 2, cx),
                    _ => self.decoded(&t, 2, cx),
                };
                format!("println({e})")
            }
            5 if !self.funcs.is_empty() => {
                let k = self.below(self.funcs.len());
                let caps = self.funcs[k].caps.clone();
                let chosen: Vec<Ty> = caps.iter().map(|c| self.satisfying(c)).collect();
                let params = self.funcs[k].params.clone();
                let mut args: Vec<String> = params
                    .iter()
                    .map(|t| self.expr(&subst(t, &chosen), 2, cx))
                    .collect();
                if self.funcs[k].type_param {
                    let last = chosen
                        .last()
                        .expect("the type of the type parameter")
                        .clone();
                    args.push(self.ty_name(&last));
                }
                format!("println({}({}))", self.funcs[k].name, args.join(", "))
            }
            6 => {
                let t = match self.below(2) {
                    0 => Ty::Bool,
                    _ => Ty::Str,
                };
                format!("println({})", self.expr(&t, 3, cx))
            }
            7 => match &ty {
                Ty::Named(j, args) => {
                    let e = self.expr(&ty, 2, cx);
                    let arms = match &self.decls[*j].shape {
                        Shape::Record(_) => {
                            format!("    {} {{ .. }} -> \"record\"\n", self.decls[*j].name)
                        }
                        Shape::Enum(variants) => {
                            let mut arms = String::new();
                            for (v, ts) in variants {
                                match ts.is_empty() {
                                    true => arms.push_str(&format!("    {v} -> \"{v}\"\n")),
                                    false => {
                                        let mut binds = vec!["_".to_string(); ts.len()];
                                        binds[0] = "x".to_string();
                                        arms.push_str(&format!(
                                            "    {v}({}) -> \"{v} {{x}}\"\n",
                                            binds.join(", ")
                                        ));
                                    }
                                }
                            }
                            arms
                        }
                    };
                    let _ = args;
                    format!("println(match ({e}) {{\n{arms}  }})")
                }
                _ => format!("println({})", self.expr(&ty, 2, cx)),
            },
            _ => {
                let inner = self.concrete_ty(self.decls.len(), 1);
                let t = match self.ch.one_in(2) {
                    true => opt(list(inner)),
                    false => res(list(inner), Ty::Str),
                };
                format!("println({})", self.expr(&t, 3, cx))
            }
        }
    }

    fn program(&mut self) -> String {
        // (A second module, with a type of the name of the first
        // declaration.)
        self.other = self.ch.one_in(2);
        self.declare();
        let mut decls = String::new();
        for j in 0..self.decls.len() {
            decls.push('\n');
            decls.push_str(&self.decl_text(j));
            for k in 0..self.aliases.len() {
                if self.aliases[k].after == j {
                    decls.push_str(&format!(
                        "\ntype {} = {}\n",
                        self.aliases[k].name,
                        self.ty_text(&self.aliases[k].target)
                    ));
                }
            }
        }
        for j in 0..self.decls.len() {
            let impls = self.impls_text(j);
            decls.push_str(&impls);
        }
        let mut functions = String::new();
        for _ in 0..self.below(4) {
            functions.push('\n');
            let function = self.function();
            functions.push_str(&function);
        }
        // Top-level values, each of the ones before it: some written
        // before the declarations whose types they have, the others
        // before `main`.
        let mut cx = Cx::default();
        let (mut early, mut late) = (String::new(), String::new());
        for _ in 0..self.below(4) {
            let ty = self.main_ty();
            let c = self.fresh("c");
            let e = self.expr(&ty, 2, &cx);
            let annotation = self.ty_name(&ty);
            let text = format!("\nlet {c}: {annotation} = {e}\n");
            match self.ch.one_in(2) {
                true => early.push_str(&text),
                false => late.push_str(&text),
            }
            cx.vars.push((c, ty));
        }
        let mut out = match self.other {
            true => String::from("import twin\n"),
            false => String::new(),
        };
        out.push_str(LIBRARY);
        for part in [&early, &decls, &functions, &late] {
            out.push_str(part);
        }
        out.push_str("\nfn main() {\n");
        for _ in 0..2 + self.below(12) {
            let statement = self.statement(&mut cx);
            out.push_str(&format!("  {statement}\n"));
        }
        out.push_str("  println(\"end\")\n}\n");
        out
    }
}

/// `ty` with each type parameter replaced by its argument of `args`.
fn subst(ty: &Ty, args: &[Ty]) -> Ty {
    let each = |ts: &[Ty]| ts.iter().map(|t| subst(t, args)).collect();
    let one = |t: &Ty| Box::new(subst(t, args));
    match ty {
        Ty::Param(i) => args.get(*i).cloned().unwrap_or(Ty::Param(*i)),
        Ty::List(t) => Ty::List(one(t)),
        Ty::Opt(t) => Ty::Opt(one(t)),
        Ty::Set(t) => Ty::Set(one(t)),
        Ty::Res(a, b) => Ty::Res(one(a), one(b)),
        Ty::Map(k, v) => Ty::Map(one(k), one(v)),
        Ty::Tuple(ts) => Ty::Tuple(each(ts)),
        Ty::Named(j, ts) => Ty::Named(*j, each(ts)),
        other => other.clone(),
    }
}

/// Whether `ty` names the type parameter `p`.
fn mentions(ty: &Ty, p: usize) -> bool {
    match ty {
        Ty::Param(i) => *i == p,
        Ty::List(t) | Ty::Opt(t) | Ty::Set(t) => mentions(t, p),
        Ty::Res(a, b) | Ty::Map(a, b) => mentions(a, p) || mentions(b, p),
        Ty::Tuple(ts) | Ty::Named(_, ts) => ts.iter().any(|t| mentions(t, p)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::program;
    use crate::oracle::{Expect, Input, NotRun, Source, Verdict};
    use crate::sweep::{check_listed, chosen, conclude, full, run, skips};

    /// How many programs a run generates.
    const PROGRAMS: usize = 150;
    const PROGRAMS_FULL: usize = 3000;

    /// The seed of the programs, unless `SILT_ORACLE_SEED` gives one.
    const SEED: u64 = 1;

    /// The choices of program `number` of `seed` (splitmix64).
    fn choices(seed: u64, number: usize) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x2545_F491_4F6C_DD1D) ^ number as u64;
        (0..1024)
            .flat_map(|_| {
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                (z ^ (z >> 31)).to_le_bytes()
            })
            .collect()
    }

    fn input(seed: u64, number: usize) -> Input {
        Input {
            name: format!("typed/{seed}/{number}"),
            source: Source::Memory(program(&choices(seed, number))),
            real_time: false,
            expect: Expect::default(),
        }
    }

    /// The text of the program of a generated input: its files, each
    /// after a line with its name.
    fn source_of(input: &Input) -> String {
        match &input.source {
            Source::Memory(files) => (files.iter())
                .map(|(name, text)| format!("-- {name}\n{text}"))
                .collect(),
            _ => unreachable!("a generated program is in memory"),
        }
    }

    /// `SILT_ORACLE_TYPED_DUMP=<dir>` writes the programs there
    /// instead, each in a directory of its own (`typed_3/main.silt`),
    /// to be checked by hand.
    #[test]
    fn typed_programs_check_clean_and_run_alike() {
        let seed = match std::env::var("SILT_ORACLE_SEED") {
            Ok(seed) => seed.parse().expect("SILT_ORACLE_SEED is a number"),
            Err(_) => SEED,
        };
        let count = if full() { PROGRAMS_FULL } else { PROGRAMS };
        let all: Vec<Input> = (0..count).map(|number| input(seed, number)).collect();
        if let Ok(dir) = std::env::var("SILT_ORACLE_TYPED_DUMP") {
            for (number, input) in all.iter().enumerate() {
                let Source::Memory(files) = &input.source else {
                    unreachable!("a generated program is in memory");
                };
                let program = std::path::Path::new(&dir).join(format!("typed_{number}"));
                std::fs::create_dir_all(&program).expect("make a program's directory");
                for (name, text) in files {
                    std::fs::write(program.join(name), text).expect("write a program");
                }
            }
            return;
        }
        check_listed(&all, |name| name.starts_with("typed/"));
        let skips = skips();
        let inputs = chosen(all);
        let verdicts = run(&inputs);
        let refused: Vec<&Input> = (inputs.iter().zip(&verdicts))
            .filter(|(_, (verdict, _))| matches!(verdict, Verdict::NotRun(NotRun::CheckError)))
            .map(|(input, _)| input)
            .collect();
        eprintln!(
            "typed programs: {} of {} check clean",
            inputs.len() - refused.len(),
            inputs.len()
        );
        // The generator asks of each type what a use needs: nine in
        // ten programs at least check clean.
        assert!(
            refused.len() * 10 <= inputs.len(),
            "{} of {} typed programs do not check clean; the first, {}:\n{}",
            refused.len(),
            inputs.len(),
            refused[0].name,
            source_of(refused[0])
        );
        conclude("typed programs", &inputs, &verdicts, &skips);
    }
}
