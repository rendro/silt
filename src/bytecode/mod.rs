//! Bytecode definitions for Silt's stack-based VM.
//!
//! A `Function` is the compilation unit — it holds a `Chunk` of bytecode,
//! a constant pool, and source span mappings for error reporting.
//!
//! The instructions are one table ([`ops`]). The compiler writes them
//! through the [`Emitter`] and nothing else writes them; every function
//! the emitter gives has passed the verifier ([`verify`](mod@verify)).

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Arc, OnceLock};

use crate::defs::BuiltinId;
use crate::defs::{DefId, ImplArgs, TraitId, TypeId};
use crate::layers::{Layers, Rows};
use crate::source::Span;
use crate::typeinfo::TypeInfo;
use crate::value::Value;

pub(crate) mod ahead;
pub(crate) mod dict;
pub(crate) mod emit;
pub(crate) mod ops;
pub mod verify;

pub(crate) use emit::Emitter;
pub use ops::Instr;
pub(crate) use ops::{Asm, Op, Segments, decode};
pub use verify::verify;

/// A dedup key for simple constant types.  Using a dedicated enum avoids
/// relying on `Value`'s `Hash`/`Eq` and keeps the dedup scope explicit.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
enum ConstantKey {
    Int(i64),
    Bool(bool),
    String(Arc<str>),
    Float(u64), // f64::to_bits()
    /// A variant constructor (a pattern's variant test): its type and
    /// ordinal.
    Variant(TypeId, u16),
    /// A variant without fields.
    Nullary(TypeId, u16),
    /// A type descriptor (a record literal's or pattern's type).
    Type(TypeId),
    /// A builtin function used as a value (`println`), by its row's
    /// id.
    Builtin(BuiltinId),
    /// A primitive type's descriptor (`Int` as a value), by its name.
    Primitive(&'static str),
}

// ── Global slots ───────────────────────────────────────────────────

/// The hash of a method's key, three small numbers: each is mixed in
/// with a rotation and a multiplication. (The hash a `HashMap` has by
/// default is made to withstand keys an adversary chooses, and took
/// longer than the call it found the method for.)
#[derive(Default)]
struct MethodHasher(u64);

impl MethodHasher {
    fn mix(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

impl Hasher for MethodHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.mix(u64::from(*byte));
        }
    }

    fn write_u16(&mut self, n: u16) {
        self.mix(u64::from(n));
    }

    fn write_u32(&mut self, n: u32) {
        self.mix(u64::from(n));
    }
}

/// The global slots of a program. Every top-level function, `let` and
/// host function of its modules has one, and so has every method of an
/// impl, by the impl's trait, the type it is for and the method's name.
/// A REPL session keeps one `Globals` for all its entries: a definition
/// an entry makes again is a new definition with a slot of its own.
///
/// A copy is cheap however many slots there are (its tables are in
/// layers that the copies share, see `layers.rs`): the
/// session, the compiler of each entry, the VM and the VMs of the
/// tasks each have one, and each entry makes new ones.
#[derive(Debug, Clone, Default)]
pub struct Globals {
    /// The name of each slot's definition, as disassembly and errors
    /// show it.
    names: Rows<String>,
    defs: Layers<DefId, u16>,
    /// The names of the program's methods, each once: a method is
    /// named by its place here (a `CallMethod`'s operand, a key of
    /// `methods`), so a call that finds its method where the code runs
    /// compares no text.
    method_names: Rows<String>,
    method_ids: Layers<String, u16>,
    /// The slot of each impl's method: by the impl's trait, the type it
    /// is for and the id of the method's name.
    methods: Layers<(TraitId, TypeId, u16), u16, BuildHasherDefault<MethodHasher>>,
    /// The slot of each method of an impl of a trait with parameters at
    /// its trait arguments (`ImplArgs`; a trait has an impl for a type at
    /// each): by the trait, the type, the trait arguments
    /// and the id of the method's name. A call reaches it through the
    /// impl's dictionary only.
    arg_methods: Layers<(TraitId, TypeId, ImplArgs, u16), u16>,
    /// The default methods of each trait: the body the trait writes,
    /// compiled once, by the trait and the method's place among the
    /// trait's default methods, with the method's name. An impl that
    /// leaves the method out has this slot as its method's.
    defaults: Layers<(TraitId, u16), (String, u16)>,
    /// The slot of `display` of each type a program wrote a `Display`
    /// impl for: what showing a value of the type calls.
    shown: Written,
    /// The slot of `encode` of each type a program wrote a
    /// `json.Encode` impl for: what writing a value of the type calls.
    encoded: Written,
    /// The slot of `decode` of each type a program wrote a
    /// `json.Decode` impl for: what decoding a value of the type calls.
    decoded: Written,
    /// Of each type a program wrote `json.Decode` impls for some of its
    /// instantiations of (`for Box(Int)`, `for Box(String)`): the type
    /// arguments of each impl (its own type parameters standing for
    /// any type) with the slot of its `decode`, the impls of a type
    /// numbered from 0 in the order they are noted.
    decoded_at: Layers<(TypeId, u16), (Arc<[crate::typeinfo::FieldType]>, u16)>,
    /// The traits a `CallMethod` names, by the index its operand holds,
    /// each with its name.
    traits: Rows<(TraitId, String)>,
    trait_indexes: Layers<TraitId, u16>,
    /// The methods of each trait a program declares, in the order it
    /// declares them, each with the place of its parameter `self` (none
    /// for a method that takes no value of the type): a dictionary's
    /// methods are in this order.
    trait_methods: Layers<TraitId, Arc<[(String, Option<u8>)]>>,
    /// The dictionary template of each impl of a trait a program
    /// declares (`dict`).
    templates: Layers<(TraitId, TypeId, ImplArgs), Arc<dict::Template>>,
    /// The templates by their places (`dict::Template::index`): what a
    /// dictionary of an impl whose header asks nothing names.
    template_rows: Rows<Arc<dict::Template>>,
    /// The slot of each dictionary a REPL entry left to a later one
    /// (`crate::evidence::Late`), which that one fills.
    pending: Layers<crate::evidence::Late, u16>,
}

impl Globals {
    /// The globals a REPL session goes on with after an entry that was
    /// compiled into `self` did not run to its end; `before` are the
    /// globals the entry was compiled onto. The slots the entry took
    /// stay taken, and what its code names by a number stays named
    /// (the names of methods, the traits): code of the entry may still
    /// be about, a closure it sent to a task. Its definitions are taken
    /// back: which slot a definition, an impl's method, a trait's
    /// default method and a type's `display`, `encode` and `decode` has is as
    /// in `before`. So what the entry had defined (its own impls, a module
    /// it imported) gets slots of its own when it is defined again, and
    /// no slot is ever set twice.
    pub fn without_definitions_since(&self, before: &Globals) -> Globals {
        Globals {
            names: self.names.clone(),
            method_names: self.method_names.clone(),
            method_ids: self.method_ids.clone(),
            traits: self.traits.clone(),
            trait_indexes: self.trait_indexes.clone(),
            defs: before.defs.clone(),
            methods: before.methods.clone(),
            arg_methods: before.arg_methods.clone(),
            defaults: before.defaults.clone(),
            shown: before.shown.clone(),
            encoded: before.encoded.clone(),
            decoded: before.decoded.clone(),
            decoded_at: before.decoded_at.clone(),
            trait_methods: before.trait_methods.clone(),
            templates: before.templates.clone(),
            // (Code of the entry may still name one.)
            template_rows: self.template_rows.clone(),
            // (A slot a later entry fills stays: what it names of the
            // earlier entry's code is still there.)
            pending: self.pending.clone(),
        }
    }

    /// The methods of the trait `t` a program declares, in order, each
    /// with the place of its `self`.
    pub fn note_trait_methods(&mut self, t: TraitId, methods: Vec<(String, Option<u8>)>) {
        if self.trait_methods.get(&t).is_none() {
            self.trait_methods.insert(t, methods.into());
        }
    }

    /// The methods of the trait `t`, if a program declares it.
    pub fn trait_methods(&self, t: TraitId) -> Option<&[(String, Option<u8>)]> {
        self.trait_methods.get(&t).map(|methods| &methods[..])
    }

    /// The place of the method `method` among those of the trait `t`,
    /// with the place of its `self`.
    pub fn trait_method(&self, t: TraitId, method: &str) -> Option<(usize, Option<u8>)> {
        let methods = self.trait_methods(t)?;
        let k = methods.iter().position(|(name, _)| name == method)?;
        Some((k, methods[k].1))
    }

    /// The dictionary template of the impl of `t` for `ty` at the trait
    /// arguments `args`.
    pub fn template(&self, t: TraitId, ty: TypeId, args: ImplArgs) -> Option<&Arc<dict::Template>> {
        self.templates.get(&(t, ty, args))
    }

    /// Enter the dictionary template of an impl.
    pub fn add_template(&mut self, template: Arc<dict::Template>) {
        let key = (template.tr, template.ty, template.args);
        if self.templates.get(&key).is_none() {
            self.template_rows.push(template.clone());
            self.templates.insert(key, template);
        }
    }

    /// The place the template entered next takes.
    pub fn next_template_index(&self) -> u32 {
        u32::try_from(self.template_rows.len()).unwrap_or(u32::MAX)
    }

    /// The template at the place `index`.
    pub fn template_at(&self, index: u32) -> Option<&Arc<dict::Template>> {
        self.template_rows.get(index as usize)
    }

    /// The slot of the dictionary `late` a REPL entry left to a later
    /// one: a new one the first time.
    pub fn pending_slot(&mut self, late: crate::evidence::Late) -> Option<u16> {
        if let Some(slot) = self.pending.get(&late) {
            return Some(*slot);
        }
        let slot = self.add(format!("<pending dictionary {}>", late.id))?;
        self.pending.insert(late, slot);
        Some(slot)
    }

    /// The number of slots.
    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// The slot of the definition `def`.
    pub fn def(&self, def: DefId) -> Option<u16> {
        self.defs.get(&def).copied()
    }

    /// The slot of the method `method` of the impl of the trait `t` for
    /// the type `ty` at the trait arguments `args`.
    pub fn method_at(&self, t: TraitId, ty: TypeId, args: ImplArgs, method: &str) -> Option<u16> {
        if args == ImplArgs::none() {
            return self.method(t, ty, method);
        }
        let method = *self.method_ids.get(method)?;
        self.arg_methods.get(&(t, ty, args, method)).copied()
    }

    /// The slot of the method `method` of the impl of the trait `t` for
    /// the type `ty` (of a trait of no parameters).
    pub fn method(&self, t: TraitId, ty: TypeId, method: &str) -> Option<u16> {
        let method = *self.method_ids.get(method)?;
        self.methods.get(&(t, ty, method)).copied()
    }

    /// The id of the method name `method`: the `CallMethod` operand of
    /// a call of a method of that name. A new one the first time the
    /// name is met; `None` when 65,536 names have ids already.
    pub fn method_id(&mut self, method: &str) -> Option<u16> {
        if let Some(id) = self.method_ids.get(method) {
            return Some(*id);
        }
        let id = u16::try_from(self.method_names.len()).ok()?;
        self.method_names.push(method.to_string());
        self.method_ids.insert(method.to_string(), id);
        Some(id)
    }

    /// The method name a `CallMethod` operand names.
    pub fn method_name(&self, method: u16) -> Option<&str> {
        self.method_names
            .get(usize::from(method))
            .map(String::as_str)
    }

    /// The number of method names a `CallMethod` operand can name.
    pub fn method_count(&self) -> usize {
        self.method_names.len()
    }

    /// The number of traits a `CallMethod` operand can name.
    pub fn trait_count(&self) -> usize {
        self.traits.len()
    }

    /// [`Globals::method`] for the operands of a `CallMethod`: the
    /// trait and the method's name by what the instruction holds of
    /// them.
    pub fn call_method(&self, trait_index: u16, ty: TypeId, method: u16) -> Option<u16> {
        let (t, _) = self.traits.get(trait_index as usize)?;
        self.methods.get(&(*t, ty, method)).copied()
    }

    /// The name of slot `slot`.
    pub fn name(&self, slot: u16) -> &str {
        self.names.get(slot as usize).map_or("?", String::as_str)
    }

    /// The trait a `CallMethod` operand names.
    pub fn trait_at(&self, trait_index: u16) -> Option<TraitId> {
        self.traits.get(trait_index as usize).map(|(t, _)| *t)
    }

    /// The slot of the `display` a program wrote for the type `ty`.
    pub fn shown(&self, ty: TypeId) -> Option<u16> {
        self.shown.get(ty)
    }

    /// Whether the program wrote a `Display` impl for any type.
    pub fn any_shown(&self) -> bool {
        self.shown.any()
    }

    /// The slot of the `encode` a program wrote for the type `ty`.
    pub fn encoded(&self, ty: TypeId) -> Option<u16> {
        self.encoded.get(ty)
    }

    /// Whether the program wrote a `json.Encode` impl for any type.
    pub fn any_encoded(&self) -> bool {
        self.encoded.any()
    }

    /// The `decode` a program wrote for the type `ty` at the type
    /// arguments `args`: of its impl for every instantiation, or of the
    /// one for an instantiation that `args` are; `Unfit` where it wrote
    /// impls for some instantiations and none for this one.
    pub(crate) fn decoded(
        &self,
        ty: TypeId,
        args: &dyn crate::typeinfo::Arguments,
    ) -> crate::builtins::decode::Impl {
        use crate::builtins::decode::Impl;
        if let Some(slot) = self.decoded.get(ty) {
            return Impl::Slot(slot);
        }
        let mut instances = self.decoded_instances(ty).peekable();
        if instances.peek().is_none() {
            return Impl::None;
        }
        instances
            .find(|(pattern, _)| {
                pattern.len() == args.count()
                    && (pattern.iter().enumerate()).all(|(i, pattern)| args.fit(i, pattern))
            })
            .map_or(Impl::Unfit, |(_, slot)| Impl::Slot(*slot))
    }

    /// The impls of `json.Decode` for instantiations of `ty`, each with
    /// the slot of its `decode`.
    fn decoded_instances(
        &self,
        ty: TypeId,
    ) -> impl Iterator<Item = &(Arc<[crate::typeinfo::FieldType]>, u16)> {
        (0u16..).map_while(move |n| self.decoded_at.get(&(ty, n)))
    }

    /// The instantiations of `ty` (`[Int]` of `Box(Int)`) the program
    /// wrote `json.Decode` impls for, in the order it wrote them.
    pub(crate) fn decoded_patterns(
        &self,
        ty: TypeId,
    ) -> impl Iterator<Item = &Arc<[crate::typeinfo::FieldType]>> {
        self.decoded_instances(ty).map(|(pattern, _)| pattern)
    }

    /// Whether the program wrote a `json.Decode` impl for the type `ty`,
    /// for every instantiation or for some.
    pub fn decoded_any(&self, ty: TypeId) -> bool {
        self.decoded.get(ty).is_some() || self.decoded_at.get(&(ty, 0)).is_some()
    }

    /// Whether the program wrote a `json.Decode` impl for any type.
    pub fn any_decoded(&self) -> bool {
        self.decoded.any() || !self.decoded_at.is_empty()
    }

    /// Note the `decode` at `slot` of the impl written for the
    /// instantiation of `ty` at `pattern` (`Box(Int)`: `[Int]`).
    pub fn add_decoded_instance(
        &mut self,
        ty: TypeId,
        pattern: Vec<crate::typeinfo::FieldType>,
        slot: u16,
    ) {
        if self.decoded_instances(ty).any(|(_, at)| *at == slot) {
            return;
        }
        let Ok(n) = u16::try_from(self.decoded_instances(ty).count()) else {
            return;
        };
        self.decoded_at.insert((ty, n), (pattern.into(), slot));
    }

    /// The name of the trait a `CallMethod` operand names.
    pub fn trait_name(&self, trait_index: u16) -> Option<&str> {
        self.traits
            .get(trait_index as usize)
            .map(|(_, n)| n.as_str())
    }

    /// The `CallMethod` operand of the trait `t`, named `name`; `None`
    /// when 65,536 traits are named already.
    pub fn trait_index(&mut self, t: TraitId, name: String) -> Option<u16> {
        if let Some(k) = self.trait_indexes.get(&t) {
            return Some(*k);
        }
        let k = u16::try_from(self.traits.len()).ok()?;
        self.traits.push((t, name));
        self.trait_indexes.insert(t, k);
        Some(k)
    }

    /// A new slot named `name`; `None` when all 65,536 slots are taken.
    fn add(&mut self, name: String) -> Option<u16> {
        let slot = u16::try_from(self.names.len()).ok()?;
        self.names.push(name);
        Some(slot)
    }

    /// The slot of the definition `def`, named `name`: a new one the
    /// first time.
    pub fn add_def(&mut self, def: DefId, name: String) -> Option<u16> {
        if let Some(slot) = self.def(def) {
            return Some(slot);
        }
        let slot = self.add(name)?;
        self.defs.insert(def, slot);
        Some(slot)
    }

    /// Give the definition `def` the slot `slot` of another one: a
    /// function a REPL entry defines again, with the type of the one it
    /// replaces, takes its slot (`EarlierCells::redefined`).
    pub(crate) fn redefine(&mut self, def: DefId, slot: u16) {
        self.defs.insert(def, slot);
    }

    /// The default methods of the trait `t`, each with its slot, in
    /// the order they were added.
    fn defaults_of(&self, t: TraitId) -> impl Iterator<Item = &(String, u16)> {
        (0..=u16::MAX).map_while(move |k| self.defaults.get(&(t, k)))
    }

    /// The slot of the default method `method` of the trait `t`.
    pub fn default_method(&self, t: TraitId, method: &str) -> Option<u16> {
        self.defaults_of(t)
            .find(|(name, _)| name == method)
            .map(|(_, slot)| *slot)
    }

    /// The default methods of the trait `t`, each with its slot, by
    /// name: whatever declared the trait (the program, a module it
    /// imports, an earlier REPL entry, the builtins).
    pub fn default_methods(&self, t: TraitId) -> Vec<(String, u16)> {
        let mut methods: Vec<(String, u16)> = self.defaults_of(t).cloned().collect();
        methods.sort();
        methods
    }

    /// The slot of the default method `method` of the trait `t`, named
    /// `name`: a new one the first time.
    pub fn add_default_method(&mut self, t: TraitId, method: &str, name: String) -> Option<u16> {
        if let Some(slot) = self.default_method(t, method) {
            return Some(slot);
        }
        let k = u16::try_from(self.defaults_of(t).count()).ok()?;
        let slot = self.add(name)?;
        self.defaults.insert((t, k), (method.to_string(), slot));
        Some(slot)
    }

    /// The impl of the trait `t` for the type `ty` leaves `method` out:
    /// its method is the trait's default, in `slot`. `None` when the
    /// name of the method would need an id and none is left
    /// ([`Globals::method_id`]).
    pub fn default_for_at(
        &mut self,
        t: TraitId,
        ty: TypeId,
        args: ImplArgs,
        method: &str,
        slot: u16,
    ) -> Option<()> {
        if args == ImplArgs::none() {
            return self.default_for(t, ty, method, slot);
        }
        if self.method_at(t, ty, args, method).is_none() {
            let method = self.method_id(method)?;
            self.arg_methods.insert((t, ty, args, method), slot);
        }
        Some(())
    }

    /// [`Globals::default_for_at`] of an impl of a trait of no parameters.
    pub fn default_for(&mut self, t: TraitId, ty: TypeId, method: &str, slot: u16) -> Option<()> {
        if self.method(t, ty, method).is_none() {
            let method = self.method_id(method)?;
            self.methods.insert((t, ty, method), slot);
        }
        Some(())
    }

    /// The slot of the method `method` of the impl of the trait `t` for
    /// the type `ty`, named `name`: a new one the first time. (No
    /// program asks a second time: a trait has one impl for a type, in
    /// a REPL session as in a file, and what an entry that failed when
    /// it ran had defined is taken back before it is defined again,
    /// see [`Globals::without_definitions_since`].)
    pub fn add_method_at(
        &mut self,
        t: TraitId,
        ty: TypeId,
        args: ImplArgs,
        method: &str,
        name: String,
    ) -> Option<u16> {
        if args == ImplArgs::none() {
            return self.add_method(t, ty, method, name);
        }
        if let Some(slot) = self.method_at(t, ty, args, method) {
            return Some(slot);
        }
        let id = self.method_id(method)?;
        let slot = self.add(name)?;
        self.arg_methods.insert((t, ty, args, id), slot);
        Some(slot)
    }

    /// [`Globals::add_method_at`] of an impl of a trait of no parameters.
    pub fn add_method(
        &mut self,
        t: TraitId,
        ty: TypeId,
        method: &str,
        name: String,
    ) -> Option<u16> {
        if let Some(slot) = self.method(t, ty, method) {
            return Some(slot);
        }
        let id = self.method_id(method)?;
        let slot = self.add(name)?;
        self.methods.insert((t, ty, id), slot);
        if method == "display" && crate::defs::builtin_trait_id("Display") == Some(t) {
            self.shown.insert(ty, slot);
        }
        if method == "encode" && crate::defs::builtin_trait_id("Encode") == Some(t) {
            self.encoded.insert(ty, slot);
        }
        if method == "decode" && crate::defs::builtin_trait_id("Decode") == Some(t) {
            self.decoded.insert(ty, slot);
        }
        Some(slot)
    }
}

/// The slot of the method a program wrote for each type, of a trait
/// whose method a value is written or read with at any depth
/// (`display`, `encode`, `decode`).
#[derive(Debug, Clone, Default)]
struct Written {
    slots: Layers<TypeId, u16>,
    /// One bit for each type in `slots`, by the low bits of its id: a
    /// type whose bit is not set has no written method, which is what
    /// writing a value asks of every record and variant in it.
    bits: u64,
}

impl Written {
    fn get(&self, ty: TypeId) -> Option<u16> {
        if self.bits & Self::bit(ty) == 0 {
            return None;
        }
        self.slots.get(&ty).copied()
    }

    fn any(&self) -> bool {
        !self.slots.is_empty()
    }

    fn insert(&mut self, ty: TypeId, slot: u16) {
        self.slots.insert(ty, slot);
        self.bits |= Self::bit(ty);
    }

    fn bit(ty: TypeId) -> u64 {
        1 << (ty.0.0 & 63)
    }
}

// ── Operands the compiler names ────────────────────────────────────

/// A constant of a function, by its index in the function's pool. The
/// emitter hands them out (`Emitter::constant`); the decoder reads
/// them back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Const(u16);

impl Const {
    /// The index of the constant in its pool.
    pub fn index(self) -> usize {
        usize::from(self.0)
    }
}

/// A place in a function's code that jumps go to. The emitter hands
/// them out ([`Emitter::label`]) and gives each its place
/// ([`Emitter::bind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Label(usize);

/// Describes how to capture an upvalue when creating a closure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpvalueDesc {
    /// If true, captures a local from the immediately enclosing scope.
    /// If false, captures an upvalue from the enclosing closure (transitive).
    pub is_local: bool,
    /// The slot index (local slot or parent upvalue index).
    pub index: usize,
}

/// A segment of a string interpolation, as `Interpolate` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Segment {
    /// The next of the values on the stack: an expression's value, as
    /// `DisplayValue` left it.
    Value,
    /// The string constant, a literal part of the string.
    Literal(Const),
}

// ── Chunk ──────────────────────────────────────────────────────────

/// A chunk of bytecode with its constant pool and source mappings. Only
/// the `Emitter` writes one.
#[derive(Debug, Clone)]
pub struct Chunk {
    /// The encoded instructions (see [`ops`]).
    code: Vec<u8>,
    /// Constant pool (int, float, string literals and function objects).
    constants: Vec<Value>,
    /// Source spans for error reporting, run-length encoded: (bytecode_offset, span).
    spans: Vec<(usize, Span)>,
    /// O(1) lookup for deduplicating simple constants.
    constant_dedup: HashMap<ConstantKey, u16>,
    /// The places just after the calls of builtins that change a
    /// collection in place, and what the code after each reads of the
    /// frame ([`Chunk::ahead_at`]): found at the first such call.
    ahead: OnceLock<ahead::Sites>,
    /// Of the function's parameters, which it may hand on to where they
    /// could be changed in place ([`Chunk::passes_on`]).
    passes: OnceLock<u64>,
}

impl Chunk {
    fn new() -> Self {
        Chunk {
            code: Vec::new(),
            constants: Vec::new(),
            spans: Vec::new(),
            constant_dedup: HashMap::new(),
            ahead: OnceLock::new(),
            passes: OnceLock::new(),
        }
    }

    /// What the code from `ip`, just after a call of a builtin that
    /// changes a collection in place ([`ahead::puts`]), reads of the
    /// frame's `olds` values below the call's arguments: read at the
    /// first call there, and kept. `None` where the reading gives no
    /// answer, and where no such call is.
    #[inline]
    pub(crate) fn ahead_at(&self, ip: usize, olds: usize) -> Option<&ahead::Ahead> {
        self.ahead
            .get_or_init(|| ahead::Sites::of(&self.code))
            .at(&self.code, ip, olds)
    }

    /// Of the parameters of the function of `arity` parameters whose code
    /// this is, a bit for each it may hand on to where it could be changed
    /// in place ([`ahead::passes_on`]): read once.
    #[inline]
    pub(crate) fn passes_on(&self, arity: usize) -> u64 {
        *self
            .passes
            .get_or_init(|| ahead::passes_on(&self.code, arity))
    }

    /// The encoded instructions.
    pub fn code(&self) -> &[u8] {
        &self.code
    }

    /// The constant pool.
    pub fn constants(&self) -> &[Value] {
        &self.constants
    }

    /// The instructions with their offsets, in the order of the code.
    pub fn instrs(&self) -> impl Iterator<Item = (usize, Instr)> + '_ {
        let mut at = 0;
        std::iter::from_fn(move || {
            let (instr, next) = decode(&self.code, at)?;
            let offset = std::mem::replace(&mut at, next);
            Some((offset, instr))
        })
    }

    /// The constant `k`.
    pub fn constant(&self, k: Const) -> &Value {
        &self.constants[k.index()]
    }

    /// The string constant `k`: the operand of an instruction that takes
    /// a string, as the verifier checked.
    pub fn string(&self, k: Const) -> &str {
        match self.constant(k) {
            Value::String(s, _) => s,
            other => unreachable!("verified code names a string constant, not {other:?}"),
        }
    }

    /// The variant of the constructor constant `k` (a pattern's variant
    /// test).
    pub fn tag(&self, k: Const) -> &crate::typeinfo::Tag {
        match self.constant(k) {
            Value::VariantConstructor(tag) => tag,
            other => unreachable!("verified code names a variant constant, not {other:?}"),
        }
    }

    /// The type of the descriptor constant `k` (a record literal's or
    /// pattern's type).
    pub fn type_info(&self, k: Const) -> &Arc<TypeInfo> {
        match self.constant(k) {
            Value::TypeDescriptor(ty) => ty,
            other => unreachable!("verified code names a type constant, not {other:?}"),
        }
    }

    /// The function constant `k` (the function a `MakeClosure` closes).
    pub fn closure(&self, k: Const) -> &Arc<VmClosure> {
        match self.constant(k) {
            Value::VmClosure(closure) => closure,
            other => unreachable!("verified code names a function constant, not {other:?}"),
        }
    }

    /// Append a byte of the instruction at `span`.
    fn push(&mut self, byte: u8, span: Span) {
        // Only record span if it differs from the last recorded span.
        if self.spans.last().is_none_or(|(_, s)| *s != span) {
            self.spans.push((self.code.len(), span));
        }
        self.code.push(byte);
    }

    /// Take the code from `at` on off again, with its spans: the
    /// instruction there is fused with the next one.
    fn truncate(&mut self, at: usize) {
        self.code.truncate(at);
        while self.spans.last().is_some_and(|(offset, _)| *offset >= at) {
            self.spans.pop();
        }
    }

    /// Add a constant to the pool, returning its index; `None` when the
    /// pool is full (65,536 constants).
    /// Deduplicates integers, booleans, strings, and floats via O(1) HashMap lookup.
    fn add_constant(&mut self, value: Value) -> Option<Const> {
        let key = match &value {
            Value::Int(n) => Some(ConstantKey::Int(*n)),
            Value::Bool(b) => Some(ConstantKey::Bool(*b)),
            Value::String(s, _) => Some(ConstantKey::String(s.clone())),
            Value::Float(f) => Some(ConstantKey::Float(f.get().to_bits())),
            Value::VariantConstructor(tag) => {
                Some(ConstantKey::Variant(tag.type_id(), tag.ordinal()))
            }
            Value::Variant(variant) if variant.fields().is_empty() => {
                Some(ConstantKey::Nullary(variant.type_id(), variant.ordinal()))
            }
            // (A type applied to types has its head's id.)
            Value::TypeDescriptor(ty) if matches!(ty.shape, crate::typeinfo::Shape::Applied(_)) => {
                None
            }
            Value::TypeDescriptor(ty) => Some(ConstantKey::Type(ty.id)),
            Value::BuiltinFn(id) => Some(ConstantKey::Builtin(*id)),
            Value::PrimitiveDescriptor(name) => Some(ConstantKey::Primitive(name)),
            _ => None,
        };
        if let Some(&index) = key.as_ref().and_then(|k| self.constant_dedup.get(k)) {
            return Some(Const(index));
        }
        let index = u16::try_from(self.constants.len()).ok()?;
        self.constants.push(value);
        if let Some(k) = key {
            self.constant_dedup.insert(k, index);
        }
        Some(Const(index))
    }

    /// Get the source span for a bytecode offset: `Span::BUILTIN` before
    /// the first recorded span.
    pub fn span_at(&self, offset: usize) -> Span {
        // Linear scan for the last span entry <= offset. The spans table is
        // appended in strictly ascending offset order during emission, so a
        // forward scan that breaks on the first entry past `offset` is
        // correct; it's deliberately linear to keep the common (near-end)
        // case fast and to avoid binary-search bookkeeping overhead.
        let mut result = Span::BUILTIN;
        for &(off, span) in &self.spans {
            if off <= offset {
                result = span;
            } else {
                break;
            }
        }
        result
    }

    /// Current length of bytecode.
    pub fn len(&self) -> usize {
        self.code.len()
    }

    /// Whether the chunk contains no bytecode.
    pub fn is_empty(&self) -> bool {
        self.code.is_empty()
    }
}

// ── Function ───────────────────────────────────────────────────────

/// A compiled function (or the top-level script). Every `Function` has
/// passed the verifier ([`verify`](mod@verify)): `Emitter::finish` is the one way
/// to make one, so the VM runs verified code only.
#[derive(Debug, Clone)]
pub struct Function {
    /// Function name (for debugging and stack traces).
    name: String,
    /// Number of parameters.
    arity: u8,
    /// Number of upvalues this function captures.
    upvalue_count: u8,
    /// The compiled bytecode.
    chunk: Chunk,
    /// How many of its parameters, the first, are hidden: the
    /// dictionaries of a definition with bounds (`dict`). The program
    /// wrote the others.
    hidden: u8,
    /// Whether it is a method of an impl of a trait a program declares,
    /// whose dictionary a call leaves in the slot of the callee
    /// (`Instr::FrameDict`).
    dict_slot: bool,
    /// Where it is written: a closure's braces, a `fn`'s definition.
    site: Span,
}

impl Function {
    /// A function named `name` that takes `arity` arguments and returns
    /// unit: a stand-in where a function value is needed and its code is
    /// not (a test of how closures compare or print).
    pub fn returning_unit(name: String, arity: u8) -> Self {
        let span = Span::BUILTIN;
        let build = || {
            let mut emitter = Emitter::new(name, usize::from(arity), span)?;
            emitter.emit(Asm::Unit, span)?;
            emitter.emit(Asm::Return, span)?;
            emitter.finish(0)
        };
        build().expect("the code of a function that returns unit is well-formed")
    }

    /// The function's name (for debugging and stack traces).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The number of parameters.
    pub fn arity(&self) -> usize {
        usize::from(self.arity)
    }

    /// How many of its first parameters are hidden dictionaries.
    pub fn hidden(&self) -> usize {
        usize::from(self.hidden)
    }

    /// Whether a call leaves its dictionary in the slot of the callee:
    /// a method of an impl of a trait a program declares.
    pub fn dict_slot(&self) -> bool {
        self.dict_slot
    }

    /// The number of upvalues the function captures.
    pub fn upvalue_count(&self) -> usize {
        usize::from(self.upvalue_count)
    }

    /// The compiled bytecode.
    pub fn chunk(&self) -> &Chunk {
        &self.chunk
    }

    /// Where the function is written, if that is a place in the
    /// program.
    pub(crate) fn site(&self) -> Option<Span> {
        Some(self.site).filter(|site| site.is_in_source())
    }

    /// The function `name` of no parameters made of `code` and
    /// `constants` as they are, which silt writes itself.
    pub(crate) fn of_code(name: String, code: Vec<u8>, constants: Vec<Value>) -> Self {
        Function {
            name,
            arity: 0,
            upvalue_count: 0,
            chunk: Chunk {
                code,
                constants,
                spans: Vec::new(),
                constant_dedup: HashMap::new(),
                ahead: OnceLock::new(),
                passes: OnceLock::new(),
            },
            hidden: 0,
            dict_slot: false,
            site: Span::BUILTIN,
        }
    }

    /// A function made of `code` and `constants` as they are, unverified:
    /// what the verifier's tests hand it.
    #[cfg(test)]
    pub(crate) fn unverified(
        arity: u8,
        upvalue_count: u8,
        code: Vec<u8>,
        constants: Vec<Value>,
    ) -> Self {
        Function {
            name: "<unverified>".into(),
            arity,
            upvalue_count,
            chunk: Chunk {
                code,
                constants,
                spans: Vec::new(),
                constant_dedup: HashMap::new(),
                ahead: OnceLock::new(),
                passes: OnceLock::new(),
            },
            hidden: 0,
            dict_slot: false,
            site: Span::BUILTIN,
        }
    }
}

// ── VmClosure ──────────────────────────────────────────────────────

/// Build a tiny script that calls the function in global slot `slot`,
/// `name`, with no arguments and returns the result: the test runner
/// calls each test so. The call is silt's own, so its code has
/// `Span::BUILTIN`.
pub(crate) fn call_global_script(slot: u16, name: &str) -> Function {
    let span = Span::BUILTIN;
    let build = || {
        let mut emitter = Emitter::new(format!("<call:{name}>"), 0, span)?;
        emitter.emit(Asm::GetGlobal { slot }, span)?;
        emitter.emit(Asm::Call { argc: 0 }, span)?;
        emitter.emit(Asm::Return, span)?;
        emitter.finish(0)
    };
    build().expect("the code of a call of a global is well-formed")
}

/// A runtime closure: a compiled function + captured upvalues.
///
/// Since silt is fully immutable, upvalues are simple value copies
/// captured at closure creation time. No open/closed distinction needed.
#[derive(Debug, Clone)]
pub struct VmClosure {
    pub function: Arc<Function>,
    pub upvalues: Vec<Value>,
    /// What a call of it is given before its arguments: the dictionaries
    /// of a definition with bounds used as a value (`Instr::Bind`).
    pub bound: Box<[Value]>,
}

impl VmClosure {
    /// The closure of `function` with the captured values `upvalues`.
    pub fn new(function: Arc<Function>, upvalues: Vec<Value>) -> Self {
        VmClosure {
            function,
            upvalues,
            bound: Box::default(),
        }
    }
}

impl Drop for VmClosure {
    fn drop(&mut self) {
        // On no native stack, however deep the captured values nest:
        // a closure may capture a closure that captures a closure.
        if !self.upvalues.is_empty() {
            crate::value::drop_held(std::mem::take(&mut self.upvalues));
        }
    }
}
