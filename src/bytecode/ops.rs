//! The instruction table.
//!
//! `ops!` is invoked once, at the end of this file, with one row per
//! instruction: its name, its operands, and what it does to the frame.
//! Everything that has to agree about an instruction is generated from
//! its row:
//!
//! - [`Op`], the opcode byte, and its name;
//! - [`Asm`], the instruction as the compiler hands it to the
//!   [`Emitter`](super::Emitter), and its encoder, which is the one place
//!   an operand is narrowed to its encoded width (an operand too large
//!   for it is a [`Limit`]);
//! - [`Instr`], the instruction as [`decode`] reads it back, for the VM
//!   loop, the disassembler and the verifier;
//! - the [`Effect`] of the instruction on the frame's height, which the
//!   emitter keeps the height with and the verifier checks it with, and
//!   what it does with the values it takes ([`Takes`]), which the reading
//!   ahead follows them by;
//! - the [`Operand`]s of a decoded instruction with their kinds, which
//!   the verifier checks one by one and the disassembler prints.
//!
//! # Encoding
//!
//! An instruction is its opcode byte followed by its operands in the
//! order of the row. Multi-byte operands are little-endian.
//!
//! | Kind | Encoded as | In [`Asm`] | In [`Instr`] | The verifier checks |
//! |---|---|---|---|---|
//! | `U8` | `u8` | `usize` | `usize` | |
//! | `Byte` | `u8` | `usize` | `u8` | |
//! | `U16` | `u16` | `usize` | `usize` | |
//! | `Slot` | `u16` | `usize` | `usize` | below the frame's height |
//! | `Cut` | `u16` | `usize` | `usize` | (through the row's `cut`) |
//! | `Upvalue` | `u8` | `usize` | `usize` | below the function's upvalue count |
//! | `Global` | `u16` | `u16` | `u16` | |
//! | `Trait` | `u16` | `u16` | `u16` | |
//! | `Method` | `u16` | `u16` | `u16` | |
//! | `Builtin` | `u16` | [`BuiltinId`] | [`BuiltinId`] | a function row of the builtin registry that is built |
//! | `Const` | `u16` | [`Const`] | [`Const`] | in the pool |
//! | `Str`, `Tag`, `Type`, `Func`, `Int`, `Float` | `u16` | [`Const`] | [`Const`] | in the pool, of that kind |
//! | `Fwd` | `u16` distance forward from the next instruction | [`Label`] | target offset | an instruction starts there |
//! | `Rel` | `i32` distance from the next instruction, forward or back | [`Label`] | target offset | an instruction starts there |
//! | `Strs` | `u8` count, then `u16` each | `&[Const]` | [`Operands<Const>`] | each a string in the pool |
//! | `Captures` | `u8` count, then `u8 is_local, u8 index` each | `&[UpvalueDesc]` | [`Operands<UpvalueDesc>`] | each names a slot below the height or an upvalue of the function |
//! | `Segments` | `u8` count, `u8` count of values, then `u8 is_literal, u16 constant` each | `&[Segment]` | [`Segments`] | each literal a string in the pool; as many values as the count of values says |
//!
//! A narrowed operand (`U8`, `Byte`, `U16`, `Upvalue`, `Strs`,
//! `Captures`, `Segments`)
//! carries, in parentheses, what a program has too many of when the
//! operand does not fit. That is the text of the compile error, and the
//! only one for the limit: the compiler does not check sizes itself.
//!
//! # Effects
//!
//! A first word says what the instruction does with the values it takes
//! ([`Takes`]): `reads` them, `looks` at the top one, `passes` them
//! on, or `other`.
//! `pops P, pushes Q` says the instruction takes `P` values off the top
//! of the frame and leaves `Q` there; an instruction that only looks at
//! the top value pops and pushes it. `cut C` between the two says that,
//! with the `P` values off, the frame is cut back to `C` values before
//! the `Q` are pushed. The expressions name the row's operands. A last
//! word says where control goes: `branch` (on, or to the target),
//! `jump` (to the target), `end` (nowhere: the function returns or
//! stops); without one, on to the next instruction.

use std::marker::PhantomData;

use super::{Const, Label, Segment, UpvalueDesc};
use crate::defs::BuiltinId;

// ── What a row is made of ──────────────────────────────────────────

/// What an instruction does to the height of its frame, and where
/// control goes after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effect {
    /// The values it takes off the top of the frame.
    pub pops: usize,
    /// With those off, the height the frame is cut back to.
    pub cut: Option<usize>,
    /// The values it then pushes.
    pub pushes: usize,
    pub flow: Flow,
}

/// Where control goes after an instruction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// To the next instruction.
    Next,
    /// To the next instruction or to the target.
    Branch,
    /// To the target.
    Jump,
    /// Nowhere in this function.
    End,
}

/// What an instruction does with the values it takes off the frame, as
/// the reading ahead (`super::ahead`) follows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Takes {
    /// Only reads them.
    Reads,
    /// Looks at the top one, puts it back, and pushes a part of it (a
    /// pattern's test and part) or a copy (`Dup`).
    Looks,
    /// May hand them on: to a call, into a value it makes.
    Passes,
    /// Reads or sets the frame's places (beyond what it takes), sets a
    /// global, or ends the frame: each reading has its own rule for it.
    Other,
}

/// The kind of constant an operand names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConstKind {
    Any,
    Str,
    /// A variant's constructor.
    Tag,
    /// A type's descriptor.
    Type,
    /// A function.
    Func,
    Int,
    Float,
}

/// An operand of a decoded instruction with its kind, as the verifier
/// checks it and the disassembler prints it.
#[derive(Debug, Clone, Copy)]
pub enum Operand {
    /// A count or an index into a value: nothing to check.
    Plain(usize),
    Slot(usize),
    Upvalue(usize),
    /// A global's slot.
    Global(u16),
    /// A trait's index.
    Trait(u16),
    Const(Const, ConstKind),
    Builtin(BuiltinId),
    Target(usize),
    Strs(Operands<Const>),
    Captures(Operands<UpvalueDesc>),
    Segments(Segments),
}

/// A list operand of a decoded instruction: where its items are in the
/// code.
#[derive(Debug, Clone, Copy)]
pub struct Operands<T> {
    at: usize,
    count: usize,
    item: PhantomData<T>,
}

/// An item of a list operand: `SIZE` bytes of the code.
pub trait Packed: Copy {
    const SIZE: usize;
    /// The item `bytes` encode: `SIZE` of them.
    fn unpack(bytes: &[u8]) -> Self;
}

impl Packed for Const {
    const SIZE: usize = 2;
    fn unpack(bytes: &[u8]) -> Self {
        Const(u16::from_le_bytes([bytes[0], bytes[1]]))
    }
}

impl Packed for UpvalueDesc {
    const SIZE: usize = 2;
    fn unpack(bytes: &[u8]) -> Self {
        UpvalueDesc {
            is_local: bytes[0] != 0,
            index: usize::from(bytes[1]),
        }
    }
}

impl Packed for Segment {
    const SIZE: usize = 3;
    fn unpack(bytes: &[u8]) -> Self {
        match bytes[0] != 0 {
            true => Segment::Literal(Const(u16::from_le_bytes([bytes[1], bytes[2]]))),
            false => Segment::Value,
        }
    }
}

impl<T: Packed> Operands<T> {
    /// The number of items.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The items, read from `code`: the code the instruction was decoded
    /// from.
    pub fn iter<'c>(&self, code: &'c [u8]) -> impl Iterator<Item = T> + Clone + use<'c, T>
    where
        T: 'c,
    {
        code[self.at..self.at + self.count * T::SIZE]
            .chunks_exact(T::SIZE)
            .map(T::unpack)
    }
}

/// The segments of a string interpolation, as an instruction carries
/// them: in the order of the string, each a literal or the next of the
/// values on the stack. (The counts are kept as encoded, so that an
/// [`Instr`] is no larger than with any other operand.)
#[derive(Debug, Clone, Copy)]
pub struct Segments {
    at: usize,
    count: u8,
    values: u8,
}

impl Segments {
    /// The number of segments.
    pub fn len(&self) -> usize {
        usize::from(self.count)
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The number of segments that are values on the stack, as the
    /// instruction says: the verifier checks it against the segments.
    pub fn values(&self) -> usize {
        usize::from(self.values)
    }

    /// The segments, read from `code`: the code the instruction was
    /// decoded from.
    pub fn iter<'c>(&self, code: &'c [u8]) -> impl Iterator<Item = Segment> + Clone + 'c {
        let list: Operands<Segment> = Operands {
            at: self.at,
            count: self.len(),
            item: PhantomData,
        };
        list.iter(code)
    }
}

/// The number of segments that are values, of the segments the
/// compiler hands the emitter.
trait Values {
    fn values(&self) -> usize;
}

impl Values for &[Segment] {
    fn values(&self) -> usize {
        self.iter()
            .filter(|segment| matches!(segment, Segment::Value))
            .count()
    }
}

/// An operand that does not fit its encoding: more of `what` than
/// `max`. Every limit of the bytecode is one of these, and reads
/// `too many <what>: <count> (the limit is <max>)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limit {
    pub what: &'static str,
    pub count: usize,
    pub max: usize,
}

/// What a function has too many of when a slot of its frame is past
/// the last one an operand can name.
pub(super) const FRAME_VALUES: &str = "values in the frame of a function \
     (its local bindings plus the values of the expression being evaluated)";

/// What an encoder writes to: the emitter, which knows where labels are.
pub(super) trait Writer {
    fn u8(&mut self, byte: u8);
    fn u16(&mut self, value: u16) {
        let [lo, hi] = value.to_le_bytes();
        self.u8(lo);
        self.u8(hi);
    }
    /// The operand of a jump forward to `to`, which is not bound yet.
    fn fwd(&mut self, to: Label);
    /// The operand of a jump to `to`, forward or back.
    fn rel(&mut self, to: Label) -> Result<(), Limit>;
}

pub(super) fn narrow_u8(count: usize, what: &'static str) -> Result<u8, Limit> {
    u8::try_from(count).map_err(|_| Limit {
        what,
        count,
        max: usize::from(u8::MAX),
    })
}

fn narrow_u16(count: usize, what: &'static str) -> Result<u16, Limit> {
    u16::try_from(count).map_err(|_| Limit {
        what,
        count,
        max: usize::from(u16::MAX),
    })
}

/// A slot of the frame: one that does not fit means the frame holds
/// more values than slots can name.
fn slot_u16(slot: usize) -> Result<u16, Limit> {
    u16::try_from(slot).map_err(|_| Limit {
        what: FRAME_VALUES,
        count: slot + 1,
        max: usize::from(u16::MAX) + 1,
    })
}

/// The decoder's place in the code. Every read is checked: the verifier
/// decodes code nothing has checked yet.
struct Reader<'c> {
    code: &'c [u8],
    at: usize,
}

impl Reader<'_> {
    #[inline(always)]
    fn u8(&mut self) -> Option<u8> {
        let byte = *self.code.get(self.at)?;
        self.at += 1;
        Some(byte)
    }

    #[inline(always)]
    fn u16(&mut self) -> Option<u16> {
        let bytes = self.code.get(self.at..self.at + 2)?;
        self.at += 2;
        Some(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    #[inline(always)]
    fn fwd(&mut self) -> Option<usize> {
        let distance = usize::from(self.u16()?);
        Some(self.at + distance)
    }

    #[inline(always)]
    fn rel(&mut self) -> Option<usize> {
        let bytes = self.code.get(self.at..self.at + 4)?;
        self.at += 4;
        let distance = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        self.at.checked_add_signed(isize::try_from(distance).ok()?)
    }

    #[inline(always)]
    fn list<T: Packed>(&mut self) -> Option<Operands<T>> {
        let count = usize::from(self.u8()?);
        self.items(count)
    }

    #[inline(always)]
    fn items<T: Packed>(&mut self, count: usize) -> Option<Operands<T>> {
        let at = self.at;
        self.at = at + count * T::SIZE;
        (self.at <= self.code.len()).then_some(Operands {
            at,
            count,
            item: PhantomData,
        })
    }

    #[inline(always)]
    fn segments(&mut self) -> Option<Segments> {
        let count = self.u8()?;
        let values = self.u8()?;
        let list = self.items::<Segment>(usize::from(count))?;
        Some(Segments {
            at: list.at,
            count,
            values,
        })
    }
}

// ── Operand kinds ──────────────────────────────────────────────────

/// The type of an operand of the kind in [`Asm`].
macro_rules! asm_ty {
    (U8, $lt:lifetime) => {
        usize
    };
    (Byte, $lt:lifetime) => {
        usize
    };
    (U16, $lt:lifetime) => {
        usize
    };
    (Slot, $lt:lifetime) => {
        usize
    };
    (Cut, $lt:lifetime) => {
        usize
    };
    (Upvalue, $lt:lifetime) => {
        usize
    };
    (Global, $lt:lifetime) => {
        u16
    };
    (Trait, $lt:lifetime) => {
        u16
    };
    (Method, $lt:lifetime) => {
        u16
    };
    (Builtin, $lt:lifetime) => {
        BuiltinId
    };
    (Const, $lt:lifetime) => {
        Const
    };
    (Str, $lt:lifetime) => {
        Const
    };
    (Tag, $lt:lifetime) => {
        Const
    };
    (Type, $lt:lifetime) => {
        Const
    };
    (Func, $lt:lifetime) => {
        Const
    };
    (Int, $lt:lifetime) => {
        Const
    };
    (Float, $lt:lifetime) => {
        Const
    };
    (Fwd, $lt:lifetime) => {
        Label
    };
    (Rel, $lt:lifetime) => {
        Label
    };
    (Strs, $lt:lifetime) => {
        &$lt[Const]
    };
    (Captures, $lt:lifetime) => {
        &$lt[UpvalueDesc]
    };
    (Segments, $lt:lifetime) => {
        &$lt[Segment]
    };
}

/// The type of an operand of the kind in [`Instr`].
macro_rules! instr_ty {
    (U8) => { usize };
    (Byte) => { u8 };
    (U16) => { usize };
    (Slot) => { usize };
    (Cut) => { usize };
    (Upvalue) => { usize };
    (Global) => { u16 };
    (Trait) => { u16 };
    (Method) => { u16 };
    (Builtin) => { BuiltinId };
    (Const) => { Const };
    (Str) => { Const };
    (Tag) => { Const };
    (Type) => { Const };
    (Func) => { Const };
    (Int) => { Const };
    (Float) => { Const };
    (Fwd) => { usize };
    (Rel) => { usize };
    (Strs) => { Operands<Const> };
    (Captures) => { Operands<UpvalueDesc> };
    (Segments) => { Segments };
}

/// Write the operand `$v` of the kind to the writer `$w`.
macro_rules! encode_operand {
    (U8, $v:expr, $what:expr, $w:expr) => {
        $w.u8(narrow_u8($v, $what)?)
    };
    (Byte, $v:expr, $what:expr, $w:expr) => {
        $w.u8(narrow_u8($v, $what)?)
    };
    (U16, $v:expr, $what:expr, $w:expr) => {
        $w.u16(narrow_u16($v, $what)?)
    };
    (Slot, $v:expr, $what:expr, $w:expr) => {
        $w.u16(slot_u16($v)?)
    };
    (Cut, $v:expr, $what:expr, $w:expr) => {
        $w.u16(slot_u16($v)?)
    };
    (Upvalue, $v:expr, $what:expr, $w:expr) => {
        $w.u8(narrow_u8($v, $what)?)
    };
    (Global, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v)
    };
    (Trait, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v)
    };
    (Method, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v)
    };
    (Builtin, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v.0)
    };
    (Const, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v.0)
    };
    (Str, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v.0)
    };
    (Tag, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v.0)
    };
    (Type, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v.0)
    };
    (Func, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v.0)
    };
    (Int, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v.0)
    };
    (Float, $v:expr, $what:expr, $w:expr) => {
        $w.u16($v.0)
    };
    (Fwd, $v:expr, $what:expr, $w:expr) => {
        $w.fwd($v)
    };
    (Rel, $v:expr, $what:expr, $w:expr) => {
        $w.rel($v)?
    };
    (Strs, $v:expr, $what:expr, $w:expr) => {{
        $w.u8(narrow_u8($v.len(), $what)?);
        for k in $v {
            $w.u16(k.0);
        }
    }};
    (Captures, $v:expr, $what:expr, $w:expr) => {{
        $w.u8(narrow_u8($v.len(), $what)?);
        for capture in $v {
            $w.u8(u8::from(capture.is_local));
            $w.u8(narrow_u8(
                capture.index,
                match capture.is_local {
                    true => "values in the frame below a local that a closure captures",
                    false => $what,
                },
            )?);
        }
    }};
    // (The count of values is at most the count of segments, which
    // fits.)
    (Segments, $v:expr, $what:expr, $w:expr) => {{
        $w.u8(narrow_u8($v.len(), $what)?);
        $w.u8(narrow_u8($v.values(), $what)?);
        for segment in $v {
            match *segment {
                Segment::Value => {
                    $w.u8(0);
                    $w.u16(0);
                }
                Segment::Literal(k) => {
                    $w.u8(1);
                    $w.u16(k.0);
                }
            }
        }
    }};
}

/// Read an operand of the kind from the reader `$r`.
macro_rules! decode_operand {
    (U8, $r:expr) => {
        usize::from($r.u8()?)
    };
    (Byte, $r:expr) => {
        $r.u8()?
    };
    (U16, $r:expr) => {
        usize::from($r.u16()?)
    };
    (Slot, $r:expr) => {
        usize::from($r.u16()?)
    };
    (Cut, $r:expr) => {
        usize::from($r.u16()?)
    };
    (Upvalue, $r:expr) => {
        usize::from($r.u8()?)
    };
    (Global, $r:expr) => {
        $r.u16()?
    };
    (Trait, $r:expr) => {
        $r.u16()?
    };
    (Method, $r:expr) => {
        $r.u16()?
    };
    (Builtin, $r:expr) => {
        BuiltinId($r.u16()?)
    };
    (Const, $r:expr) => {
        Const($r.u16()?)
    };
    (Str, $r:expr) => {
        Const($r.u16()?)
    };
    (Tag, $r:expr) => {
        Const($r.u16()?)
    };
    (Type, $r:expr) => {
        Const($r.u16()?)
    };
    (Func, $r:expr) => {
        Const($r.u16()?)
    };
    (Int, $r:expr) => {
        Const($r.u16()?)
    };
    (Float, $r:expr) => {
        Const($r.u16()?)
    };
    (Fwd, $r:expr) => {
        $r.fwd()?
    };
    (Rel, $r:expr) => {
        $r.rel()?
    };
    (Strs, $r:expr) => {
        $r.list::<Const>()?
    };
    (Captures, $r:expr) => {
        $r.list::<UpvalueDesc>()?
    };
    (Segments, $r:expr) => {
        $r.segments()?
    };
}

/// The decoded operand `$v` of the kind, for the verifier and the
/// disassembler.
macro_rules! checked_operand {
    (U8, $v:expr) => {
        Operand::Plain($v)
    };
    (Byte, $v:expr) => {
        Operand::Plain(usize::from($v))
    };
    (U16, $v:expr) => {
        Operand::Plain($v)
    };
    (Slot, $v:expr) => {
        Operand::Slot($v)
    };
    (Cut, $v:expr) => {
        Operand::Plain($v)
    };
    (Upvalue, $v:expr) => {
        Operand::Upvalue($v)
    };
    (Global, $v:expr) => {
        Operand::Global($v)
    };
    (Trait, $v:expr) => {
        Operand::Trait($v)
    };
    (Method, $v:expr) => {
        Operand::Plain(usize::from($v))
    };
    (Builtin, $v:expr) => {
        Operand::Builtin($v)
    };
    (Const, $v:expr) => {
        Operand::Const($v, ConstKind::Any)
    };
    (Str, $v:expr) => {
        Operand::Const($v, ConstKind::Str)
    };
    (Tag, $v:expr) => {
        Operand::Const($v, ConstKind::Tag)
    };
    (Type, $v:expr) => {
        Operand::Const($v, ConstKind::Type)
    };
    (Func, $v:expr) => {
        Operand::Const($v, ConstKind::Func)
    };
    (Int, $v:expr) => {
        Operand::Const($v, ConstKind::Int)
    };
    (Float, $v:expr) => {
        Operand::Const($v, ConstKind::Float)
    };
    (Fwd, $v:expr) => {
        Operand::Target($v)
    };
    (Rel, $v:expr) => {
        Operand::Target($v)
    };
    (Strs, $v:expr) => {
        Operand::Strs($v)
    };
    (Captures, $v:expr) => {
        Operand::Captures($v)
    };
    (Segments, $v:expr) => {
        Operand::Segments($v)
    };
}

macro_rules! what {
    () => {
        ""
    };
    ($what:literal) => {
        $what
    };
}

macro_rules! cut {
    () => {
        None
    };
    ($cut:expr) => {
        Some($cut)
    };
}

macro_rules! takes {
    (reads) => {
        Takes::Reads
    };
    (looks) => {
        Takes::Looks
    };
    (passes) => {
        Takes::Passes
    };
    (other) => {
        Takes::Other
    };
}

macro_rules! flow {
    () => {
        Flow::Next
    };
    (branch) => {
        Flow::Branch
    };
    (jump) => {
        Flow::Jump
    };
    (end) => {
        Flow::End
    };
}

/// The name disassembly shows for the opcode `name`: its own, but `()`
/// for the one that pushes the unit value, as `True` pushes `true`.
macro_rules! op_name {
    (Unit) => {
        "()"
    };
    ($name:ident) => {
        stringify!($name)
    };
}

// ── The generator ──────────────────────────────────────────────────

macro_rules! ops {
    ($(
        $(#[$doc:meta])*
        $name:ident $( { $( $field:ident : $kind:ident $( ( $what:literal ) )? ),* } )?
            => $takes:ident, pops $pops:expr, $( cut $cut:expr, )? pushes $pushes:expr $( , $flow:ident )? ;
    )*) => {
        /// An opcode: the first byte of an encoded instruction.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        pub enum Op {
            $( $(#[$doc])* $name, )*
        }

        impl Op {
            /// Every opcode, in the order of their bytes.
            pub const ALL: &'static [Op] = &[ $( Op::$name, )* ];

            /// The opcode `byte` is, if it is one.
            pub fn from_byte(byte: u8) -> Option<Op> {
                Self::ALL.get(usize::from(byte)).copied()
            }

            /// The opcode's name, as disassembly shows it.
            pub fn name(self) -> &'static str {
                match self {
                    $( Op::$name => op_name!($name), )*
                }
            }

            /// What the instruction does with the values it takes.
            pub(crate) fn takes(self) -> Takes {
                match self {
                    $( Op::$name => takes!($takes), )*
                }
            }
        }

        /// An instruction as the compiler hands it to the emitter, with
        /// its operands at full width and its jumps to labels.
        #[derive(Debug, Clone, Copy)]
        pub(crate) enum Asm<'a> {
            $( $(#[$doc])* $name $( { $( $field: asm_ty!($kind, 'a), )* } )?, )*
        }

        impl Asm<'_> {
            pub(crate) fn op(&self) -> Op {
                match self {
                    $( Self::$name { .. } => Op::$name, )*
                }
            }

            /// What the instruction does to the frame. (A row says it once
            /// for both: a `Byte` operand, narrow in an [`Instr`], is a
            /// `usize` here already.)
            #[allow(clippy::useless_conversion)]
            pub(crate) fn effect(&self) -> Effect {
                match *self {
                    $( Self::$name $( { $( $field, )* } )? => {
                        $( $( let _ = &$field; )* )?
                        Effect {
                            pops: $pops,
                            cut: cut!($($cut)?),
                            pushes: $pushes,
                            flow: flow!($($flow)?),
                        }
                    } )*
                }
            }

            /// Write the instruction: its opcode, then its operands,
            /// each narrowed to its encoded width.
            pub(super) fn encode(&self, w: &mut impl Writer) -> Result<(), Limit> {
                w.u8(self.op() as u8);
                match *self {
                    $( Self::$name $( { $( $field, )* } )? => {
                        $( $( encode_operand!($kind, $field, what!($($what)?), w); )* )?
                    } )*
                }
                Ok(())
            }
        }

        /// A decoded instruction.
        #[derive(Debug, Clone, Copy)]
        pub enum Instr {
            $( $(#[$doc])* $name $( { $( $field: instr_ty!($kind), )* } )?, )*
        }

        impl Instr {
            pub fn op(&self) -> Op {
                match self {
                    $( Self::$name { .. } => Op::$name, )*
                }
            }

            /// What the instruction does to the frame.
            pub fn effect(&self) -> Effect {
                match *self {
                    $( Self::$name $( { $( $field, )* } )? => {
                        $( $( let _ = &$field; )* )?
                        Effect {
                            pops: $pops,
                            cut: cut!($($cut)?),
                            pushes: $pushes,
                            flow: flow!($($flow)?),
                        }
                    } )*
                }
            }

            /// Hand each operand to `check`, with its kind.
            pub fn operands(&self, mut check: impl FnMut(Operand)) {
                match *self {
                    $( Self::$name $( { $( $field, )* } )? => {
                        $( $( let _ = &$field; )* )?
                        $( $( check(checked_operand!($kind, $field)); )* )?
                    } )*
                }
            }
        }

        /// The instruction encoded at `at` in `code` and the offset of
        /// the one after it; `None` when no instruction is encoded there
        /// (an unknown opcode, operands past the end of the code).
        #[inline(always)]
        pub(crate) fn decode(code: &[u8], at: usize) -> Option<(Instr, usize)> {
            let byte = *code.get(at)?;
            let mut r = Reader { code, at: at + 1 };
            let instr = match byte {
                $( b if b == Op::$name as u8 => {
                    $( $( let $field = decode_operand!($kind, r); )* )?
                    Instr::$name $( { $( $field, )* } )?
                } )*
                _ => return None,
            };
            Some((instr, r.at))
        }
    };
}

// ── The table ──────────────────────────────────────────────────────

ops! {
    // ── Constants & literals ────────────────────────────────────
    /// Push the constant.
    Constant { k: Const } => reads, pops 0, pushes 1;
    /// Push `()`, the unit value.
    Unit => reads, pops 0, pushes 1;
    /// Push true.
    True => reads, pops 0, pushes 1;
    /// Push false.
    False => reads, pops 0, pushes 1;

    // ── Arithmetic ─────────────────────────────────────────────
    Add => reads, pops 2, pushes 1;
    Sub => reads, pops 2, pushes 1;
    Mul => reads, pops 2, pushes 1;
    Div => reads, pops 2, pushes 1;
    Mod => reads, pops 2, pushes 1;
    /// `Constant k; Add` of an Int constant, as one instruction: TOS
    /// plus the constant. (The emitter fuses the two.)
    AddConst { k: Int } => reads, pops 1, pushes 1;
    /// `Constant k; Sub` of an Int constant, as one instruction: TOS
    /// minus the constant.
    SubConst { k: Int } => reads, pops 1, pushes 1;

    // ── Comparison ─────────────────────────────────────────────
    Eq => reads, pops 2, pushes 1;
    Neq => reads, pops 2, pushes 1;
    Lt => reads, pops 2, pushes 1;
    Gt => reads, pops 2, pushes 1;
    Leq => reads, pops 2, pushes 1;
    Geq => reads, pops 2, pushes 1;

    // ── Unary ──────────────────────────────────────────────────
    Negate => reads, pops 1, pushes 1;
    Not => reads, pops 1, pushes 1;

    // ── String interpolation ───────────────────────────────────
    /// The String of the segments, in their order: a literal segment
    /// is the string constant, read where it is (its count is not
    /// touched); a value segment is the text of the next of the values
    /// on the stack, which it takes off: a String, an Int, a Float or a
    /// Bool, as `DisplayValue` left it. A lone segment that is a String
    /// is the String itself.
    Interpolate { segments: Segments("segments of a string interpolation") } => passes, pops segments.values(), pushes 1;
    /// Make TOS a segment of `Interpolate`: a String, an Int, a Float
    /// or a Bool stays as it is, any other value becomes its Display
    /// string.
    DisplayValue => passes, pops 1, pushes 1;

    // ── Variables ──────────────────────────────────────────────
    /// Push the value in the frame's slot.
    GetLocal { slot: Slot } => other, pops 0, pushes 1;
    /// Store TOS into the frame's slot. Does NOT pop.
    SetLocal { slot: Slot } => other, pops 1, pushes 1;
    /// Push the value of the global slot (see [`Globals`](super::Globals)).
    GetGlobal { slot: Global } => reads, pops 0, pushes 1;
    /// Store TOS into the global slot. Does NOT pop.
    SetGlobal { slot: Global } => other, pops 1, pushes 1;

    // ── Upvalues (closures) ────────────────────────────────────
    /// Push the captured upvalue.
    GetUpvalue { index: Upvalue("values a closure captures") } => reads, pops 0, pushes 1;
    /// Push the closure the frame runs: a closure that calls itself
    /// by the name its `let` gives it (`let f = { … f(…) … }`) has
    /// itself in a local.
    GetClosure => reads, pops 0, pushes 1;

    // ── Function calls ─────────────────────────────────────────
    /// Call the function under the top `argc` values with them.
    Call { argc: U8("arguments of a call") } => passes, pops argc + 1, pushes 1;
    /// Tail-call: reuse current frame. Followed by `Return`, which
    /// returns the result of a callee that is not a closure.
    TailCall { argc: U8("arguments of a call") } => passes, pops argc + 1, pushes 1;
    /// `TailCall` of a function whose first `keep` arguments are the
    /// frame's first `keep` values, which stay where they are (a
    /// function with bounds that calls itself, or another, with the
    /// dictionaries it was passed): the top `argc` values follow them.
    TailCallKeep { argc: U8("arguments of a call"), keep: U8("arguments of a call") } => other, pops argc + 1, pushes 1;
    /// Return TOS to caller.
    Return => other, pops 1, pushes 0, end;
    /// Call the builtin, a row of the builtin registry, with the top
    /// `argc` values.
    CallBuiltin { builtin: Builtin, argc: U8("arguments of a call") } => passes, pops argc, pushes 1;

    // ── Closures ───────────────────────────────────────────────
    /// Create a closure of the function with the captured values.
    MakeClosure { f: Func, captures: Captures("values a closure captures") } => other, pops 0, pushes 1;

    // ── Data constructors ──────────────────────────────────────
    /// Create a tuple from the top `count` values.
    MakeTuple { count: U8("elements of a tuple") } => passes, pops count, pushes 1;
    /// Create a list from the top `count` values.
    MakeList { count: U16("elements of a list literal") } => passes, pops count, pushes 1;
    /// Create a map from the top `pairs` key-value pairs.
    MakeMap { pairs: U16("entries of a map literal") } => passes, pops pairs * 2, pushes 1;
    /// Create a set from the top `count` values.
    MakeSet { count: U16("elements of a set literal") } => passes, pops count, pushes 1;
    /// Create a record of the type whose descriptor the constant is,
    /// with the top values as the named fields, in the order they are
    /// written in: each goes where the type declares its field.
    MakeRecord { ty: Type, fields: Strs("fields of a record") } => passes, pops fields.len(), pushes 1;
    /// The value of the type whose descriptor the constant is (`List`,
    /// `Tuple`, `Box`) applied to the top `count` values of types: a
    /// type argument written in full with a type variable in it
    /// (`List(a)`).
    MakeType { ty: Type, count: U8("arguments of a type") } => passes, pops count, pushes 1;
    /// Functional record update: the record under the top values with
    /// them as the named fields. The result has the base's type.
    RecordUpdate { fields: Strs("fields of a record update") } => other, pops fields.len() + 1, pushes 1;
    /// The list of the Ints from the first to the second of the two Ints on the stack, both included.
    MakeRange => passes, pops 2, pushes 1;
    /// Concatenate two lists on the stack into a single list.
    ListConcat => passes, pops 2, pushes 1;

    // ── Field access ───────────────────────────────────────────
    /// The field at `index` of TOS, a record of a declared type: the
    /// field the type declares there.
    GetField { index: U16("fields of a record") } => reads, pops 1, pushes 1;

    // ── Control flow ───────────────────────────────────────────
    /// Jump, forward or back.
    Jump { to: Rel } => reads, pops 0, pushes 0, jump;
    /// Pop TOS; jump forward if falsy.
    JumpIfFalse { to: Fwd } => reads, pops 1, pushes 0, branch;
    /// Pop TOS; jump forward if truthy.
    JumpIfTrue { to: Fwd } => reads, pops 1, pushes 0, branch;
    /// `Lt; JumpIfFalse` as one instruction: pop two values, and jump
    /// forward unless the first is less than the second. (The emitter
    /// fuses a comparison with the conditional jump after it; `Geq;
    /// JumpIfTrue` is this one too.)
    JumpIfNotLt { to: Fwd } => reads, pops 2, pushes 0, branch;
    /// `Gt; JumpIfFalse`, and `Leq; JumpIfTrue`.
    JumpIfNotGt { to: Fwd } => reads, pops 2, pushes 0, branch;
    /// `Leq; JumpIfFalse`, and `Gt; JumpIfTrue`.
    JumpIfNotLeq { to: Fwd } => reads, pops 2, pushes 0, branch;
    /// `Geq; JumpIfFalse`, and `Lt; JumpIfTrue`.
    JumpIfNotGeq { to: Fwd } => reads, pops 2, pushes 0, branch;
    /// `Eq; JumpIfFalse`, and `Neq; JumpIfTrue`.
    JumpIfNotEq { to: Fwd } => reads, pops 2, pushes 0, branch;
    /// `Neq; JumpIfFalse`, and `Eq; JumpIfTrue`.
    JumpIfNotNeq { to: Fwd } => reads, pops 2, pushes 0, branch;
    /// Discard TOS.
    Pop => other, pops 1, pushes 0;
    /// Duplicate TOS.
    Dup => looks, pops 1, pushes 2;

    // ── Pattern matching ───────────────────────────────────────
    /// Test if TOS is the variant whose constructor the constant is.
    /// Peek, push bool.
    TestTag { tag: Tag } => looks, pops 1, pushes 2;
    /// Test if TOS equals the constant. Peek, push bool.
    TestEqual { k: Const } => looks, pops 1, pushes 2;
    /// Test if TOS tuple has length `len`. Peek, push bool.
    TestTupleLen { len: U8("elements of a tuple pattern") } => looks, pops 1, pushes 2;
    /// Test if TOS list has length >= `len`. Peek, push bool.
    TestListMin { len: U8("elements of a list pattern") } => looks, pops 1, pushes 2;
    /// Test if TOS list has length == `len`. Peek, push bool.
    TestListExact { len: U8("elements of a list pattern") } => looks, pops 1, pushes 2;
    /// Test if TOS int is in range [lo, hi]. Peek, push bool.
    TestIntRange { lo: Int, hi: Int } => looks, pops 1, pushes 2;
    /// Test if TOS float is in range. Peek, push bool.
    TestFloatRange { lo: Float, hi: Float } => looks, pops 1, pushes 2;
    /// Extract the tuple element at `index`. Peek tuple, push element.
    DestructTuple { index: U8("elements of a tuple pattern") } => looks, pops 1, pushes 2;
    /// Extract the variant field at `index`. Peek variant, push field.
    DestructVariant { index: U8("fields of a variant pattern") } => looks, pops 1, pushes 2;
    /// Extract the list element at `index`. Peek list, push element.
    DestructList { index: U8("elements of a list pattern") } => looks, pops 1, pushes 2;
    /// Extract the list's tail from `start`. Peek list, push rest.
    DestructListRest { start: U8("elements of a list pattern") } => looks, pops 1, pushes 2;
    /// Extract the field at `index` of a record of a declared type.
    /// Peek record, push value.
    DestructRecordField { index: U16("fields of a record") } => looks, pops 1, pushes 2;
    /// Test if TOS is a record of the type whose descriptor the
    /// constant is. Peek, push bool.
    TestRecordTag { ty: Type } => looks, pops 1, pushes 2;
    /// Test if TOS map contains the key. Peek, push bool.
    TestMapHasKey { key: Str } => looks, pops 1, pushes 2;
    /// Extract the map value of the key. Peek map, push value.
    DestructMapValue { key: Str } => looks, pops 1, pushes 2;

    // ── Self tail call ─────────────────────────────────────────
    /// Store the top `argc` values in the slots from `first` on, cut
    /// the frame back to just above them and jump back to `to`: the
    /// tail call of a function to itself, whose parameters those slots
    /// are, with `to` the start of its code. (The count is a `Byte`, so
    /// that the decoded instruction of three operands stays three words.)
    Recur { argc: Byte("parameters of a self tail call"), first: Cut, to: Rel } => other, pops usize::from(argc), cut first, pushes usize::from(argc), jump;

    // ── Error handling ─────────────────────────────────────────
    /// Unwrap Ok/Some or early-return Err/None.
    QuestionMark => passes, pops 1, pushes 1;
    /// Panic with message string on TOS.
    Panic => other, pops 1, pushes 0, end;

    /// Runtime method dispatch: the method whose name `method` is the
    /// id of ([`Globals::method_id`](super::Globals::method_id)), of the
    /// impl of the trait `of` names (see
    /// [`Globals::call_method`](super::Globals::call_method)) for the
    /// receiver's type, else the builtin trait's native method; call it
    /// with the top `argc` values. The receiver is the argument `at` of
    /// them (the first of type `Self`: the first, but for a method whose
    /// `Self` parameter comes later).
    CallMethod { method: Method, argc: U8("arguments of a method call, the receiver included"), of: Trait, at: U8("the argument a method call finds its method by") } => passes, pops argc, pushes 1;
    /// `CallMethod` in tail position: a method that is a closure runs
    /// in the current frame. Followed by `Return`, which returns the
    /// result of any other.
    TailCallMethod { method: Method, argc: U8("arguments of a method call, the receiver included"), of: Trait, at: U8("the argument a method call finds its method by") } => passes, pops argc, pushes 1;

    // ── Dictionaries (`super::dict`) ───────────────────────────
    /// Pop `n` dictionaries, the header's of the impl whose dictionary
    /// the constant `k` is (with none), and push the impl's dictionary
    /// of them.
    MakeDict { k: Const, n: U8("predicates of an impl's header") } => passes, pops n, pushes 1;
    /// Call the method `method` (its place among the trait's methods) of
    /// the dictionary below the top `argc` values, with those values: the
    /// dictionary stays in the slot of the callee, where the method takes
    /// it from (`FrameDict`). The argument `at` of them is the receiver,
    /// which must be of the dictionary's type (none: `u8::MAX`).
    CallDict { method: U16("methods of a trait"), argc: U8("arguments of a method call, its dictionaries included"), at: Byte("the argument a method call finds its method by") } => passes, pops argc + 1, pushes 1;
    /// `CallDict` in tail position: a method that is a closure runs in
    /// the current frame. Followed by `Return`.
    TailCallDict { method: U16("methods of a trait"), argc: U8("arguments of a method call, its dictionaries included"), at: Byte("the argument a method call finds its method by") } => passes, pops argc + 1, pushes 1;
    /// `Call` of an impl's method through the dictionary of the impl,
    /// whose header asks nothing (the program's `template`th): the
    /// argument `at` is the receiver, which must be of the impl's type.
    CallChecked { argc: U8("arguments of a method call, its dictionaries included"), at: Byte("the argument a method call finds its method by"), template: U16("impls of a program's traits") } => passes, pops argc + 1, pushes 1;
    /// `CallChecked` in tail position. Followed by `Return`.
    TailCallChecked { argc: U8("arguments of a method call, its dictionaries included"), at: Byte("the argument a method call finds its method by"), template: U16("impls of a program's traits") } => passes, pops argc + 1, pushes 1;
    /// Push the dictionary of the impl whose method the frame runs: what
    /// the slot of its callee holds (`CallDict`).
    FrameDict => reads, pops 0, pushes 1;
    /// Pop a dictionary; push its method `method` and the dictionary.
    DictMethod { method: U16("methods of a trait"), of: Trait } => passes, pops 1, pushes 2;
    /// Pop a dictionary; push the dictionary of the `k`th predicate of
    /// its impl's header.
    DictSub { k: U8("predicates of an impl's header") } => passes, pops 1, pushes 1;
    /// Pop a dictionary; push the dictionary of the `index`th supertrait
    /// of its trait.
    SuperDict { index: U8("supertraits of a trait") } => passes, pops 1, pushes 1;
    /// Pop a dictionary; push the dictionary of the `index`th `where`
    /// clause its trait declares on its parameters.
    WhereDict { index: U8("where clauses of a trait's parameters") } => passes, pops 1, pushes 1;
    /// Pop a dictionary; push the descriptor of its impl's type: `Self`
    /// given to a call in a trait's default method (`json.parse(s, Self)`).
    DictType => passes, pops 1, pushes 1;
    /// Pop the descriptor of a type applied to types (`Box(Int)`); push
    /// the descriptor of its `k`th type argument (`Int`): a type
    /// parameter of a written `json.Decode` impl for a generic type, as
    /// the descriptor its `decode` is called with gives it.
    TypeArg { k: U8("type parameters of a type") } => passes, pops 1, pushes 1;
    /// Pop `n` values and the closure below them; push the closure that,
    /// called, is called with those values before its arguments: a
    /// definition with bounds as a value, with its dictionaries.
    Bind { n: U8("dictionaries of a definition") } => passes, pops n + 1, pushes 1;

    /// Move TOS down to the frame's slot `slot` and drop every value
    /// that was above that slot: pop TOS, cut the frame back to `slot`
    /// values, push the popped value. The compiler emits it where a
    /// scope ends with its locals still under the result, and where a
    /// failed pattern test lands, so that the frame again holds exactly
    /// the values the compiler has accounted for.
    Slide { slot: Cut } => other, pops 1, cut slot, pushes 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_byte_below_the_opcode_count_is_its_opcode() {
        for byte in 0u8..=255 {
            match Op::from_byte(byte) {
                Some(op) => {
                    assert_eq!(op as u8, byte);
                    assert!(!op.name().is_empty());
                }
                None => assert!(usize::from(byte) >= Op::ALL.len()),
            }
        }
    }

    /// The VM decodes an `Instr` for every instruction it runs: it stays
    /// three words, a list operand's two and one for the rest.
    #[test]
    fn a_decoded_instruction_is_three_words() {
        assert_eq!(
            std::mem::size_of::<Instr>(),
            3 * std::mem::size_of::<usize>()
        );
    }

    #[test]
    fn an_unknown_opcode_and_a_cut_off_operand_do_not_decode() {
        assert!(decode(&[255], 0).is_none());
        assert!(decode(&[Op::Constant as u8, 0], 0).is_none());
        assert!(decode(&[Op::MakeRecord as u8, 0, 0, 2, 0, 0], 0).is_none());
        // A jump to before the start of the code.
        let [a, b, c, d] = (-9i32).to_le_bytes();
        assert!(decode(&[Op::Jump as u8, a, b, c, d], 0).is_none());
        assert!(decode(&[], 0).is_none());
    }
}
