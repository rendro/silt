//! Showing a value: `println`, `print`, interpolation, `string.from`, a
//! panic's message.
//!
//! A value is shown by the VM's formatter (`Value`'s `Display`), but a
//! record or variant of a type the program wrote a `Display` impl for is
//! shown as the impl says, wherever it is inside the value. The impl is
//! silt code, so showing such a value is a frame ([`Calls`]): it calls
//! the impl for each such part, in the order the parts are written, and
//! then writes the value with what the impls gave. A program with no
//! written `Display` impl, and a value with no such part, takes no
//! frame.

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;

use std::sync::Arc;

use super::error::DisplayFailure;
use super::runtime::{Native, Step};
use super::{Vm, VmError};
use crate::builtins::common::Bounded;
use crate::bytecode::Globals;
use crate::typeinfo::ty;
use crate::value::{Shown, Value};

/// How long the text of a shown value may be.
#[derive(Clone, Copy)]
pub(crate) enum Limit {
    /// No longer than a string may be: a longer one is an error of the
    /// builtin named (interpolation, `string.from`).
    Refuse(&'static str),
    /// The first that many bytes, and how many more there were: a
    /// message that must be given whatever its length (a panic's, the
    /// text of `main`'s `Err`).
    Cut(usize),
    /// None kept: only the parts written impls show are wanted (a print,
    /// which writes the text out itself).
    Discard,
    /// All of it (a REPL entry's value, as the released REPL shows it;
    /// the key of a map written as data).
    Whole,
}

/// The most of a message a panic, or the `Err` of `main` or of a test,
/// gives; the rest is said by its length.
pub(crate) const MESSAGE_MOST: usize = 100_000;

/// The most of a print's text that is made whole: a longer one is
/// written out in pieces as it is made ([`HostIo::print_streamed`]).
///
/// [`HostIo::print_streamed`]: super::HostIo::print_streamed
const PRINTED_WHOLE: usize = 1_000_000;

/// The text `write` writes, as `limit` lets it be.
fn written(
    limit: Limit,
    write: impl FnOnce(&mut dyn std::fmt::Write) -> std::fmt::Result,
) -> Result<String, VmError> {
    match limit {
        Limit::Refuse(name) => {
            let mut text = Bounded::default();
            let _ = write(&mut text);
            text.text(name, None)
        }
        Limit::Cut(most) => {
            let mut text = Cut::new(most);
            let _ = write(&mut text);
            Ok(text.text())
        }
        Limit::Whole => {
            let mut text = String::new();
            let _ = write(&mut text);
            Ok(text)
        }
        Limit::Discard => {
            struct Nothing;
            impl std::fmt::Write for Nothing {
                fn write_str(&mut self, _: &str) -> std::fmt::Result {
                    Ok(())
                }
            }
            let _ = write(&mut Nothing);
            Ok(String::new())
        }
    }
}

/// A text kept to its first `most` bytes (at a character's end), with
/// how many more were written.
pub(crate) struct Cut {
    kept: String,
    most: usize,
    more: usize,
}

impl Cut {
    pub(crate) fn new(most: usize) -> Cut {
        Cut {
            kept: String::new(),
            most,
            more: 0,
        }
    }

    /// The text: whole, or its first part and `… (N more bytes)`.
    pub(crate) fn text(self) -> String {
        match self.more {
            0 => self.kept,
            more => format!("{}… ({more} more bytes)", self.kept),
        }
    }
}

impl std::fmt::Write for Cut {
    fn write_str(&mut self, part: &str) -> std::fmt::Result {
        if self.more == 0 {
            let room = self.most - self.kept.len();
            if part.len() <= room {
                self.kept.push_str(part);
                return Ok(());
            }
            let mut end = room;
            while !part.is_char_boundary(end) {
                end -= 1;
            }
            self.kept.push_str(&part[..end]);
            self.more = part.len() - end;
            return Ok(());
        }
        self.more += part.len();
        Ok(())
    }
}

/// A text kept whole as long as it is no longer than `most`: a longer
/// one stops the writing.
struct Whole {
    text: String,
    most: usize,
    over: bool,
}

impl std::fmt::Write for Whole {
    fn write_str(&mut self, part: &str) -> std::fmt::Result {
        if self.text.len() + part.len() > self.most {
            self.over = true;
            return Err(std::fmt::Error);
        }
        self.text.push_str(part);
        Ok(())
    }
}

/// What is done with a shown value: its text given to `then`, as long
/// as `Limit` lets it be; or printed to `stream` (with a line end when
/// `newline`), by the builtin `call`, whatever its length.
pub(crate) enum Deliver {
    Text(Limit, Then),
    Print {
        stream: super::Stream,
        call: &'static str,
        newline: bool,
    },
}

impl Deliver {
    /// The limit of the text made before it is delivered.
    fn limit(&self) -> Limit {
        match self {
            Deliver::Text(limit, _) => *limit,
            Deliver::Print { .. } => Limit::Discard,
        }
    }

    /// Deliver the text `write` writes.
    fn deliver(self, vm: &mut Vm, write: Writer) -> Result<Step, VmError> {
        match self {
            Deliver::Text(limit, then) => {
                let text = written(limit, |out| write(out))?;
                then(vm, text)
            }
            Deliver::Print {
                stream,
                call,
                newline,
            } => print_shown(vm, stream, call, newline, write),
        }
    }
}

/// What writes the text of a shown value, as often as it is asked: a
/// print in pieces writes it on a thread of its own.
pub(crate) type Writer = Arc<dyn Fn(&mut dyn std::fmt::Write) -> std::fmt::Result + Send + Sync>;

/// Print the text `write` writes to `stream`.
///
/// To an embedder's outputs, and in a build for WebAssembly, a print is
/// one write: its text is made whole, as long as a string may be (a
/// longer one is an error of the print). To the process's stdout and
/// stderr, a text no longer than [`PRINTED_WHOLE`] is made whole and
/// printed as any print is; a longer one goes in pieces as it is made
/// ([`crate::builtins::prelude::print_in_pieces`]), so that a text of
/// any length takes no more memory than a few pieces.
fn print_shown(
    vm: &mut Vm,
    stream: super::Stream,
    call: &'static str,
    newline: bool,
    write: Writer,
) -> Result<Step, VmError> {
    if !vm.runtime.io.streams() {
        let mut text = written(Limit::Refuse(call), |out| write(out))?;
        if newline {
            text.push('\n');
        }
        return crate::builtins::prelude::print_to(vm, stream, text, call);
    }
    let mut whole = Whole {
        text: String::new(),
        most: PRINTED_WHOLE,
        over: false,
    };
    let _ = write(&mut whole);
    if !whole.over {
        let mut text = whole.text;
        if newline {
            text.push('\n');
        }
        return crate::builtins::prelude::print_to(vm, stream, text, call);
    }
    drop(whole);
    crate::builtins::prelude::print_in_pieces(vm, stream, call, newline, write)
}

/// Write the text of `value` to `out` if it is a String, an Int, a
/// Float or a Bool: values no written `Display` impl shows, and whose
/// text needs no walk. `false`, and nothing written, for any other.
///
/// The one place these four are written: [`Vm::display_value`] and
/// `Interpolate` (src/vm/run.rs), which writes them straight into the
/// string it builds, so that `DisplayValue` leaves them as they are.
pub(crate) fn write_plain(out: &mut String, value: &Value) -> bool {
    match value {
        Value::String(s, _) => out.push_str(s),
        Value::Int(n) => {
            let _ = write!(out, "{n}");
        }
        Value::Float(f) => {
            let _ = write!(out, "{f}");
        }
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        _ => return false,
    }
    true
}

/// The parts of a value that written impls (of `Display`, of
/// `json.Encode`) handle, each with its global slot and the closure of
/// its impl, in the order the formatter or the writer comes to them.
pub(super) type Parts = Vec<(Value, u16, Value)>;

/// What is done with the text of a value once it is shown.
type Then = Box<dyn FnOnce(&mut Vm, String) -> Result<Step, VmError> + Send>;

/// What a [`Calls`] frame does with what the impls gave, once each has.
type Finish = Box<dyn FnOnce(&mut Vm, Vec<Value>) -> Result<Step, VmError> + Send>;

/// The trait whose written impls a [`Calls`] frame calls.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Written {
    Display,
    Encode,
}

/// The frame that calls the written impl of a trait for each part of a
/// value, in order, checks that each gives a value of the type its
/// method returns, and then finishes with what they gave.
pub(super) struct Calls {
    of: Written,
    parts: Parts,
    /// What the impls gave so far.
    given: Vec<Value>,
    /// Whether a call is under way.
    calling: bool,
    finish: Option<Finish>,
}

impl Calls {
    /// The frame, as the step that runs it.
    pub(super) fn step(
        of: Written,
        parts: Parts,
        finish: impl FnOnce(&mut Vm, Vec<Value>) -> Result<Step, VmError> + Send + 'static,
    ) -> Step {
        Step::Run(Box::new(Calls {
            of,
            parts,
            given: Vec::new(),
            calling: false,
            finish: Some(Box::new(finish)),
        }))
    }
}

impl Native for Calls {
    fn name(&self) -> &str {
        match self.of {
            Written::Display => "display",
            Written::Encode => "json.encode",
        }
    }

    /// An error passes through while the written `display` of a part
    /// runs: that is the impl that failed, unless one dropped before
    /// (further in) was.
    fn abandon(&mut self, vm: &mut Vm) {
        if self.of == Written::Display
            && self.calling
            && vm.display_failed.is_none()
            && let Some((part, ..)) = self.parts.get(self.given.len())
        {
            vm.display_failed = Some(vm.user_facing_type_name(part));
        }
    }

    fn resume(&mut self, vm: &mut Vm, input: Value) -> Result<Step, VmError> {
        if self.calling {
            let (method, returns, right) = match self.of {
                Written::Display => ("display", "a String", matches!(input, Value::String(..))),
                Written::Encode => (
                    "encode",
                    "a json.Value",
                    matches!(&input, Value::Variant(variant) if variant.of(ty::JSON_VALUE)),
                ),
            };
            if !right {
                return Err(VmError::type_confusion(format!(
                    "{method} returned {}, not {returns}",
                    vm.user_facing_type_name(&input)
                )));
            }
            self.given.push(input);
        }
        if let Some((part, slot, written)) = self.parts.get(self.given.len()) {
            self.calling = true;
            // (The VM's own copy of the impl's closure, as a call of
            // the impl's method would take.)
            let written = vm.own.value(*slot, written.clone());
            return Ok(vm.call(written, [part.clone()]));
        }
        let finish = self
            .finish
            .take()
            .ok_or_else(|| VmError::internal("the calls of written impls were finished twice"))?;
        finish(vm, std::mem::take(&mut self.given))
    }
}

/// Where the `display` the program wrote for the type of `value`, a
/// record or a variant, is kept, by the table `table`.
fn written_slot(table: &Globals, value: &Value) -> Option<u16> {
    let ty = match value {
        Value::Record(record) => record.type_id(),
        Value::Variant(variant) => variant.type_id(),
        _ => return None,
    };
    table.shown(ty)
}

impl Vm {
    /// The `display` the program wrote for the type of `value`, and its
    /// global slot.
    ///
    /// An impl of `Display` is written in the module that declares its
    /// type, and a module's functions are set before any of its code
    /// runs, so a value of the type is never there before the impl is:
    /// an impl that is not set yet is a bug of silt, and said so, not
    /// taken for a type without one.
    fn written_display(
        &self,
        table: &Globals,
        value: &Value,
    ) -> Result<Option<(u16, Value)>, VmError> {
        let Some(slot) = written_slot(table, value) else {
            return Ok(None);
        };
        match self.global(slot).cloned() {
            Some(display) => Ok(Some((slot, display))),
            None => Err(VmError::type_confusion(format!(
                "the `display` written for '{}' is called before it is set",
                self.user_facing_type_name(value)
            ))),
        }
    }

    /// What the formatter writes for `value`, with nothing for the
    /// parts a written impl of the table `table` shows, and those parts,
    /// each with its type's `display`, in the order the formatter comes
    /// to them; and whether a record or variant the formatter came to
    /// has no written impl in the table. An error if the formatter comes
    /// to a list that cannot be written out: what a part a written impl
    /// shows holds is the impl's, and is not looked at.
    fn parts_shown(
        &self,
        table: &Globals,
        value: &Value,
        limit: Limit,
    ) -> (Result<(String, Parts), VmError>, bool) {
        let parts: RefCell<Parts> = RefCell::new(Vec::new());
        let failed: RefCell<Option<VmError>> = RefCell::new(None);
        let unwritten = Cell::new(false);
        let shown = Shown(value, &|part, _| {
            let found = match part {
                Value::List(items) => items.writable().map(|()| None).map_err(VmError::from),
                part => self.written_display(table, part).inspect(|found| {
                    unwritten.set(unwritten.get() || found.is_none());
                }),
            };
            match found {
                Ok(found) => {
                    let (slot, display) = found?;
                    parts.borrow_mut().push((part.clone(), slot, display));
                    Some(Ok(()))
                }
                Err(error) => {
                    failed.borrow_mut().get_or_insert(error);
                    Some(Err(std::fmt::Error))
                }
            }
        });
        let text = written(limit, |out| write!(out, "{shown}"));
        let found = match failed.into_inner() {
            Some(error) => Err(error),
            None => text.map(|text| (text, parts.into_inner())),
        };
        (found, unwritten.get())
    }

    /// The text the key `key` of a map is written with where the map is
    /// written as data (`json.stringify`): as `println` shows it.
    /// `None` if a written `Display` impl of `table` shows a part of it:
    /// the impl is to be called ([`Vm::show_each`]).
    pub(super) fn key_text(
        &self,
        table: Option<&Globals>,
        key: &Value,
    ) -> Result<Option<String>, VmError> {
        let Some(table) = table else {
            key.writable()?;
            return Ok(Some(key.to_string()));
        };
        let (text, parts) = self.parts_shown(table, key, Limit::Whole).0?;
        Ok(parts.is_empty().then_some(text))
    }

    /// The table [`Vm::key_text`] finds the written `Display` impls by:
    /// the program's newest, `None` if it has no such impl.
    pub(super) fn shown_table(&mut self) -> Option<Arc<Globals>> {
        self.wider_table(Globals::any_shown).or_else(|| {
            let table = &self.view.table;
            Globals::any_shown(table).then(|| table.clone())
        })
    }

    /// Show each of `values`, one after the other, and go on with
    /// `then`, which gets their texts.
    pub(super) fn show_each(
        &mut self,
        mut values: std::vec::IntoIter<Value>,
        mut texts: Vec<String>,
        then: Box<dyn FnOnce(&mut Vm, Vec<String>) -> Result<Step, VmError> + Send>,
    ) -> Result<Step, VmError> {
        let Some(value) = values.next() else {
            return then(self, texts);
        };
        let next: Then = Box::new(move |vm, text| {
            texts.push(text);
            vm.show_each(values, texts, then)
        });
        self.show_to(&value, Deliver::Text(Limit::Whole, next))
    }

    /// A record or variant has no written impl (of `Display`, of
    /// `json.Encode`) in this VM's table: the table that may have one,
    /// if there is one and `any` says it has an impl of the trait. That
    /// is the program's newest, with what the REPL entry being run adds
    /// (see [`Vm::look_again`]): a later entry may have written the
    /// impl, for the VM of a task of an earlier one.
    ///
    /// A program that is no REPL session asks nothing: its VMs have
    /// all of it in their table (`table` is `entry`, one table), and
    /// nothing newer ever comes. So does the VM that runs a session's
    /// entry. Only the VM of a session's task goes on from here.
    pub(super) fn wider_table(&mut self, any: fn(&Globals) -> bool) -> Option<Arc<Globals>> {
        match Arc::ptr_eq(&self.view.table, &self.view.entry) {
            true => None,
            false => self.entry_table(any),
        }
    }

    /// [`Vm::wider_table`], for a VM that may not have all of the
    /// program in its table.
    #[cold]
    #[inline(never)]
    fn entry_table(&mut self, any: fn(&Globals) -> bool) -> Option<Arc<Globals>> {
        self.look_again();
        any(&self.view.entry).then(|| self.view.entry.clone())
    }

    /// The table the parts of a value that written impls of a trait
    /// handle are found by, and what `find` finds with it (it also says
    /// whether a record or variant it came to has no impl in the
    /// table): this VM's table, or the wider one ([`Vm::wider_table`])
    /// where this VM's has no impl of the trait (`any`) and the value
    /// `holds_parts`, or where this VM's has none for a part. `None`
    /// where this VM's table has no impl of the trait and no wider one
    /// is asked about or found: the value has no such part.
    pub(super) fn find_parts<T, E>(
        &mut self,
        any: fn(&Globals) -> bool,
        holds_parts: bool,
        find: impl Fn(&Vm, &Globals) -> (Result<T, E>, bool),
    ) -> Option<(Arc<Globals>, Result<T, E>)> {
        let (mut table, widened) = match any(&self.view.table) {
            true => (self.view.table.clone(), false),
            false => (holds_parts.then(|| self.wider_table(any)).flatten()?, true),
        };
        let (mut found, unwritten) = find(self, &table);
        if !widened
            && unwritten
            && let Some(wider) = self.wider_table(any)
        {
            found = find(self, &wider).0;
            table = wider;
        }
        Some((table, found))
    }

    /// Show `value` as a message (a panic's): cut at [`MESSAGE_MOST`]
    /// bytes, and go on with `then`, which gets its text.
    pub(crate) fn show(
        &mut self,
        value: &Value,
        then: impl FnOnce(&mut Vm, String) -> Result<Step, VmError> + Send + 'static,
    ) -> Result<Step, VmError> {
        self.show_to(
            value,
            Deliver::Text(Limit::Cut(MESSAGE_MOST), Box::new(then)),
        )
    }

    /// Print `value` to `stream` for the builtin `call` (`println`,
    /// `io.eprint`), with a line end when `newline`: its whole text,
    /// whatever its length.
    pub(crate) fn print_value(
        &mut self,
        value: &Value,
        stream: super::Stream,
        call: &'static str,
        newline: bool,
    ) -> Result<Step, VmError> {
        self.show_to(
            value,
            Deliver::Print {
                stream,
                call,
                newline,
            },
        )
    }

    /// [`Vm::show`], with a text no longer than a string may hold: an
    /// error of the builtin `limit` names (`string.from`, string
    /// interpolation) if it would be.
    pub(crate) fn show_within(
        &mut self,
        value: &Value,
        limit: &'static str,
        then: impl FnOnce(&mut Vm, String) -> Result<Step, VmError> + Send + 'static,
    ) -> Result<Step, VmError> {
        self.show_to(value, Deliver::Text(Limit::Refuse(limit), Box::new(then)))
    }

    /// Show `value` and deliver its text: at once when no written
    /// `Display` impl has a part in it, else as a frame that calls the
    /// impls first.
    fn show_to(&mut self, value: &Value, deliver: Deliver) -> Result<Step, VmError> {
        let limit = deliver.limit();
        // Only a value that can hold a record or a variant is asked about
        // in a wider table.
        let holds_parts = matches!(
            value,
            Value::Record(_)
                | Value::Variant(_)
                | Value::List(_)
                | Value::Tuple(_)
                | Value::Map(_)
                | Value::Set(_)
        );
        let found = self.find_parts(Globals::any_shown, holds_parts, |vm, table| {
            vm.parts_shown(table, value, limit)
        });
        let Some((table, found)) = found else {
            value.writable()?;
            let value = value.clone();
            return deliver.deliver(
                self,
                Arc::new(move |out| match &value {
                    Value::String(s, _) => out.write_str(s),
                    Value::Int(n) => write!(out, "{n}"),
                    Value::Float(f) => write!(out, "{f}"),
                    Value::Bool(b) => out.write_str(if *b { "true" } else { "false" }),
                    value => write!(out, "{value}"),
                }),
            );
        };
        // What the formatter writes, with nothing for the parts a
        // written impl shows: complete if there is no such part.
        let (text, parts) = found?;
        if parts.is_empty() {
            return match deliver {
                Deliver::Text(_, then) => then(self, text),
                print => {
                    let value = value.clone();
                    print.deliver(self, Arc::new(move |out| write!(out, "{value}")))
                }
            };
        }
        let value = value.clone();
        Ok(Calls::step(Written::Display, parts, move |vm, texts| {
            // (Written again from the start each time: a print may write
            // it twice, the second time on a thread of its own.)
            deliver.deliver(
                vm,
                Arc::new(move |out| {
                    let next = Cell::new(0);
                    let shown = Shown(&value, &|part, f| {
                        written_slot(&table, part)?;
                        let Value::String(text, _) = texts.get(next.get())? else {
                            return None;
                        };
                        next.set(next.get() + 1);
                        Some(f.write_str(text))
                    });
                    write!(out, "{shown}")
                }),
            )
        }))
    }

    /// The text `value` is shown with, for a host that has a value in
    /// hand after the code that made it has returned (a REPL entry's
    /// value): as `println` would write it, written `Display` impls
    /// included. The impls run here, on this thread, as a call of the
    /// VM's own. If one of them fails, or cannot run to its end (it
    /// waits for something that never comes), the text is the value's
    /// plain structure, and what failed is given with it.
    pub fn show_text(&mut self, value: &Value) -> (String, Option<DisplayFailure>) {
        match self.show_or_fail(value, Limit::Whole) {
            Ok(text) => (text, None),
            Err(e) => (value.to_string(), Some(self.display_failure(&e, value))),
        }
    }

    /// [`Vm::show_text`] for the `Err` that `main` or a test returned,
    /// but what ends the run in a `Display` impl (a `process.exit`, the
    /// step budget used up) is the result: that impl is code of the
    /// program. Any other failure of it shows the value's structure,
    /// cut as a message is, and what failed, as [`Vm::show_text`] does.
    pub(crate) fn show_text_of_err(
        &mut self,
        value: &Value,
    ) -> Result<(String, Option<DisplayFailure>), VmError> {
        match self.show_or_fail(value, Limit::Cut(MESSAGE_MOST)) {
            Err(e) if e.exit.is_some() || e.exit_in_a_test || e.out_of_steps => Err(e),
            Err(e) => Ok((message_of(value), Some(self.display_failure(&e, value)))),
            Ok(text) => Ok((text, None)),
        }
    }

    /// What failed when `value` was shown, from the error `e` it ended
    /// with: the innermost written `display` the showing ran (a part's,
    /// also one an impl shows in an interpolation), by the type it was
    /// run for, as values of it are shown ([`Vm::display_failed`]), else
    /// the type of `value`; the message, its first line and at most
    /// [`DisplayFailure::MOST`] bytes of it, with `…` where more is
    /// left out; its place.
    fn display_failure(&mut self, e: &VmError, value: &Value) -> DisplayFailure {
        let type_name =
            (self.display_failed.take()).unwrap_or_else(|| self.user_facing_type_name(value));
        let first = e.message.lines().next().unwrap_or_default();
        let mut end = first.len().min(DisplayFailure::MOST);
        while !first.is_char_boundary(end) {
            end -= 1;
        }
        let mut message = first[..end].to_string();
        if end < e.message.trim_end().len() {
            message.push('…');
        }
        DisplayFailure {
            type_name,
            message,
            span: e.span,
        }
    }

    fn show_or_fail(&mut self, value: &Value, limit: Limit) -> Result<String, VmError> {
        // (What an earlier error left there is not this showing's.)
        self.display_failed = None;
        let floor = self.frames.len();
        let stack_floor = self.stack.len();
        let shown = self.show_to(
            value,
            Deliver::Text(
                limit,
                Box::new(|_, text| Ok(Step::Done(Value::string(text)))),
            ),
        )?;
        match shown {
            Step::Done(Value::String(text, _)) => Ok(text.to_string()),
            Step::Run(showing) => {
                self.push_native_frame(showing);
                let run = self.run_thread(floor, |vm| vm.run_frames(floor, vm.slice_steps()));
                match self.finish_run(run, floor, stack_floor)? {
                    Value::String(text, _) => Ok(text.to_string()),
                    _ => Ok(message_of(value)),
                }
            }
            _ => Ok(message_of(value)),
        }
    }

    /// [`Vm::shown`] for the builtin `name`, whose text is a string a
    /// program holds: no longer than a string may be.
    pub(crate) fn shown_within(
        &mut self,
        value: &Value,
        name: &'static str,
    ) -> Result<Step, VmError> {
        self.show_within(value, name, |_, text| Ok(Step::Done(Value::string(text))))
    }
}

/// The structure of `value` as a message: cut at [`MESSAGE_MOST`] bytes.
fn message_of(value: &Value) -> String {
    let mut text = Cut::new(MESSAGE_MOST);
    let _ = write!(text, "{value}");
    text.text()
}
