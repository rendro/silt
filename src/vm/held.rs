//! What of a REPL session's code can still run, asked of the values and
//! tasks that hold it.
//!
//! All running code and every function value holds its [`Function`] by
//! an `Arc`, most through the `Arc` of a [`VmClosure`]: a frame, a
//! task, an entry of the log of tail calls, a value on a stack, captured,
//! in a channel, a list or a record, one a builtin keeps for later (the
//! function of a stream's stage, a handler of a server). So code that
//! nothing holds but the places it was put in when it was compiled runs
//! no more, unless code that does run reaches it from there by its name.
//! Those places are two, and are counted here: the global slot of the
//! definition that it is, and the constants of the function it is
//! written in. (Any other slot is a holder: `let sh = show`.)

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};

use super::Vm;
use crate::bytecode::{Function, Instr, VmClosure};
use crate::source::Span;
use crate::value::Value;

/// The functions and closures that the entries of a session wrote.
#[derive(Default)]
pub(crate) struct Written {
    code: Vec<Code>,
    /// How many were there when the dead were last let go of.
    swept: usize,
}

/// A function or closure written in the program.
struct Code {
    /// Where it is written.
    site: Span,
    /// As it was compiled: a closure that captures is made anew from
    /// it, of the same `Function`.
    closure: Weak<VmClosure>,
    function: Weak<Function>,
    /// The function it is written in, whose constants have it: none for
    /// one that takes the place of another, which the entry's program had.
    within: Option<Weak<Function>>,
    /// The global slot it is put in, if it is a definition.
    slot: Option<u16>,
}

impl Code {
    fn is_gone(&self) -> bool {
        self.closure.strong_count() == 0 && self.function.strong_count() == 0
    }
}

impl Vm {
    /// Note the slots the VM has now, which a task may keep when the VM
    /// has others.
    pub(super) fn note_slots(&self) {
        let mut slots = self.runtime.newest.slots.lock();
        slots.retain(|view| view.strong_count() > 0);
        if !(slots.iter()).any(|view| std::ptr::eq(view.as_ptr(), Arc::as_ptr(&self.view.slots))) {
            slots.push(Arc::downgrade(&self.view.slots));
        }
    }
}

impl Written {
    /// Note the code of `program`, which has run.
    pub(crate) fn note(&mut self, program: &crate::program::Program) {
        // (The script itself is gone once it has run.)
        for script in &program.functions {
            self.note_written_in(script, None);
        }
        for (slot, value) in &program.redefined {
            self.note_code(value, None, Some(*slot));
        }
        if self.code.len() > 2 * self.swept + 64 {
            self.code.retain(|code| !code.is_gone());
            self.swept = self.code.len();
        }
    }

    /// Note the closures among the constants of `function` (`shared`,
    /// where something can hold it).
    fn note_written_in(&mut self, function: &Function, shared: Option<&Arc<Function>>) {
        let mut slots = HashMap::new();
        let mut pushed = None;
        for (_, instr) in function.chunk().instrs() {
            match instr {
                Instr::SetGlobal { slot } => {
                    if let Some(k) = pushed.take() {
                        slots.insert(k, slot);
                    }
                }
                Instr::Constant { k } => pushed = Some(k.index()),
                Instr::MakeClosure { f, .. } => pushed = Some(f.index()),
                _ => pushed = None,
            }
        }
        for (k, value) in function.chunk().constants().iter().enumerate() {
            self.note_code(value, shared, slots.get(&k).copied());
        }
    }

    fn note_code(&mut self, value: &Value, within: Option<&Arc<Function>>, slot: Option<u16>) {
        let Value::VmClosure(closure) = value else {
            return;
        };
        let function = &closure.function;
        if let Some(site) = function.site() {
            self.code.push(Code {
                site,
                closure: Arc::downgrade(closure),
                function: Arc::downgrade(function),
                within: within.map(Arc::downgrade),
                slot,
            });
        }
        self.note_written_in(function, Some(function));
    }

    /// Where the code is written that something holds besides the places
    /// it was compiled into: what runs, or can be called though no name
    /// may lead to it.
    ///
    /// The counts are read at a moment when every task waits, with the
    /// registry of the waiting tasks locked, so that nothing moves while
    /// they are read. Where tasks go on running, all code that is not
    /// gone counts as held.
    pub(crate) fn held(&mut self, vm: &mut Vm) -> Vec<Span> {
        self.code.retain(|code| !code.is_gone());
        self.swept = self.code.len();
        // (The VM's own copies of what it called are made again at the
        // next call.)
        vm.own = Default::default();
        let runtime = vm.runtime.clone();
        let counted = runtime.scheduler.while_all_wait(|| {
            let views = runtime.newest.slots.lock();
            let views: Vec<_> = views.iter().filter_map(Weak::upgrade).collect();
            let put_in = |code: &Code, view: &Arc<[OnceLock<Value>]>| match view
                .get(usize::from(code.slot?))?
                .get()?
            {
                Value::VmClosure(closure)
                    if std::ptr::eq(Arc::as_ptr(&closure.function), code.function.as_ptr()) =>
                {
                    Some(closure.clone())
                }
                _ => None,
            };
            let is_held = |code: &Code| {
                let put: Vec<_> = views.iter().filter_map(|v| put_in(code, v)).collect();
                // (A `let`'s closure is made from the compiled one when
                // the `let` runs. Of each closure counted here `put` has
                // one more.)
                let compiled = code.closure.strong_count();
                let within = (code.within.as_ref()).is_some_and(|f| f.strong_count() > 0);
                let made = (put.first())
                    .filter(|closure| !std::ptr::eq(Arc::as_ptr(closure), code.closure.as_ptr()));
                let in_slots = match made {
                    Some(_) => 0,
                    None => 2 * put.len(),
                };
                compiled > in_slots + usize::from(within)
                    || code.function.strong_count()
                        > usize::from(compiled > 0) + usize::from(made.is_some())
                    || made.is_some_and(|closure| Arc::strong_count(closure) > 2 * put.len())
            };
            let held = self.code.iter().filter(|code| is_held(code));
            held.map(|code| code.site).collect()
        });
        counted.unwrap_or_else(|| self.code.iter().map(|code| code.site).collect())
    }
}
