//! The bytecode verifier.
//!
//! [`verify`] checks the code of one function by abstract
//! interpretation of the height of its frame, with the effects of the
//! instruction table (`ops`). Code that passes cannot make
//! the VM take a value off an empty frame, read a slot, a constant or an
//! upvalue that is not there, find a constant of the wrong
//! kind, or continue at a place where no instruction starts; so the VM
//! does not look for any of that. What the verifier does not know is
//! what kind of value an instruction finds: that is the typechecker's
//! claim, and the VM's `type_confusion` errors are for when it is wrong.
//!
//! The rules:
//!
//! - The code is instructions from its first byte to its last, and the
//!   last one does not go on to a next one.
//! - An instruction takes no more values off the frame than the frame
//!   holds, and a `cut` is no higher than what is left.
//! - A slot operand is below the height; an upvalue operand is below the
//!   function's upvalue count; a jump goes to the start of an
//!   instruction.
//! - A constant operand is in the pool and of the kind the table says.
//!   A function constant that captures values is only the operand of a
//!   `MakeClosure` that captures as many, each from a slot below the
//!   height or from an upvalue the function has.
//! - A builtin that is called (`CallBuiltin`) or used as a value (a
//!   constant) is a function row of the builtin registry that is built,
//!   and a call gives it as many arguments as the row has parameters
//!   (one fewer where its last may be left out).
//! - `CallMethod` has a receiver.
//! - The height is the same on every path into an instruction, with one
//!   exception. Where paths arrive with different heights, the frame is
//!   known to hold the smallest of them, and only these may follow until
//!   the height is one number again: `GetLocal` and `Constant` (pushes
//!   that need nothing above the known values), `Jump`, `Return` and
//!   `Panic` (which leave), and `Slide`, which cuts the frame to a
//!   height of its own and so ends the exception. This is the shape of
//!   the code the compiler emits where a pattern test fails with the
//!   sub-values it was looking at still in the frame, and where the arms
//!   of a `match` end with their bindings still under their results.

use std::fmt;

use crate::builtins::registry::{Row, registry};
use crate::defs::BuiltinId;
use crate::value::Value;

use super::ops::{ConstKind, Effect, Flow, Instr, Operand, decode};
use super::{Const, Function, Segment};

/// Why a function's code is malformed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyError {
    /// The offset of the instruction that is wrong.
    pub at: usize,
    pub what: String,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "at offset {}: {}", self.at, self.what)
    }
}

/// The row of the builtin `id` that `op` names: a function that is
/// built.
fn builtin(op: &str, id: BuiltinId) -> Result<&'static Row, String> {
    match registry().builtin(id) {
        Some(row) if row.enabled && !row.is_constant() => Ok(row),
        Some(row) => Err(format!(
            "`{op}` names the builtin {}, which is no function of this build",
            row.qualified()
        )),
        None => Err(format!(
            "`{op}` names the builtin {}, and there is none",
            id.0
        )),
    }
}

/// Check what the code of `function` names of the program's globals:
/// each global slot is one of `globals`' slots, and the trait of each
/// method call one of its traits. ([`verify`] checks a function alone,
/// when it is made; this is checked where the globals are known.)
pub fn verify_globals(function: &Function, globals: &super::Globals) -> Result<(), VerifyError> {
    let code = function.chunk().code();
    let mut at = 0;
    while at < code.len() {
        let Some((instr, next)) = decode(code, at) else {
            return Err(VerifyError {
                at,
                what: "no instruction is encoded here".into(),
            });
        };
        let what = match instr {
            Instr::GetGlobal { slot } | Instr::SetGlobal { slot }
                if usize::from(slot) >= globals.len() =>
            {
                Some(format!(
                    "`{}` names global {slot} of {}",
                    instr.op().name(),
                    globals.len()
                ))
            }
            Instr::CallMethod { of, .. } | Instr::TailCallMethod { of, .. }
                if usize::from(of) >= globals.trait_count() =>
            {
                Some(format!(
                    "`{}` names trait {of} of {}",
                    instr.op().name(),
                    globals.trait_count()
                ))
            }
            Instr::CallMethod { method, .. } | Instr::TailCallMethod { method, .. }
                if usize::from(method) >= globals.method_count() =>
            {
                Some(format!(
                    "`{}` names method {method} of {}",
                    instr.op().name(),
                    globals.method_count()
                ))
            }
            _ => None,
        };
        if let Some(what) = what {
            return Err(VerifyError { at, what });
        }
        at = next;
    }
    Ok(())
}

/// What is known about the frame where an instruction starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Frame {
    /// The number of values the frame holds on every path here.
    height: usize,
    /// Whether some path arrives with more.
    ragged: bool,
}

/// Check the code of `function` (not of the functions among its
/// constants, which were checked when they were made).
pub fn verify(function: &Function) -> Result<(), VerifyError> {
    let code = function.chunk().code();
    let fail = |at: usize, what: String| Err(VerifyError { at, what });

    // The instructions, and which one starts at each offset.
    const NONE: usize = usize::MAX;
    let mut instrs = Vec::new();
    let mut starting_at = vec![NONE; code.len()];
    let mut at = 0;
    while at < code.len() {
        let Some((instr, next)) = decode(code, at) else {
            return fail(at, "no instruction is encoded here".into());
        };
        starting_at[at] = instrs.len();
        instrs.push((at, instr, next));
        at = next;
    }
    match instrs.last() {
        None => return fail(0, "the function has no code".into()),
        Some((at, instr, _)) if matches!(instr.effect().flow, Flow::Next | Flow::Branch) => {
            return fail(*at, "the code runs off its end".into());
        }
        Some(_) => {}
    }

    let mut frames: Vec<Option<Frame>> = vec![None; instrs.len()];
    frames[0] = Some(Frame {
        height: function.arity(),
        ragged: false,
    });
    // Tell the instruction `target` that control arrives with `frame`;
    // whether that is news to it.
    fn arrive(frames: &mut [Option<Frame>], target: usize, frame: Frame) -> bool {
        let merged = match frames[target] {
            None => frame,
            Some(known) => Frame {
                height: known.height.min(frame.height),
                ragged: known.ragged || frame.ragged || known.height != frame.height,
            },
        };
        let news = frames[target] != Some(merged);
        frames[target] = Some(merged);
        news
    }
    // The instructions whose frame changed. Each is followed on to the
    // ones after it for as long as theirs change too.
    let mut work = vec![0];
    while let Some(mut index) = work.pop() {
        loop {
            let (at, instr, _) = instrs[index];
            let frame = frames[index].expect("an instruction in the work list has a frame");
            let effect = instr.effect();
            let after = check(function, at, &instr, &effect, frame)?;
            if matches!(effect.flow, Flow::Branch | Flow::Jump) {
                let mut offset = 0;
                instr.operands(|operand| {
                    if let Operand::Target(target) = operand {
                        offset = target;
                    }
                });
                let Some(&target) = starting_at.get(offset).filter(|index| **index != NONE) else {
                    return fail(
                        at,
                        format!("control goes to {offset}, where no instruction starts"),
                    );
                };
                if arrive(&mut frames, target, after) {
                    work.push(target);
                }
            }
            // The last instruction goes on to no next one (checked
            // above), so there is an instruction at `index + 1`.
            if matches!(effect.flow, Flow::Jump | Flow::End)
                || !arrive(&mut frames, index + 1, after)
            {
                break;
            }
            index += 1;
        }
    }
    Ok(())
}

/// Check the instruction `instr` at `at`, which starts with `frame`,
/// and give the frame it leaves.
fn check(
    function: &Function,
    at: usize,
    instr: &Instr,
    effect: &Effect,
    frame: Frame,
) -> Result<Frame, VerifyError> {
    let chunk = function.chunk();
    let op = instr.op().name();
    let fail = |what: String| Err(VerifyError { at, what });

    if frame.ragged
        && !matches!(
            instr,
            Instr::GetLocal { .. }
                | Instr::Constant { .. }
                | Instr::Slide { .. }
                | Instr::Jump { .. }
                | Instr::Return
                | Instr::Panic
        )
    {
        return fail(format!(
            "`{op}` runs where the paths into it leave different heights"
        ));
    }

    let constant = |k: Const, kind: ConstKind| -> Result<(), String> {
        let Some(value) = chunk.constants().get(k.index()) else {
            return Err(format!(
                "`{op}` names constant {} of {}",
                k.index(),
                chunk.constants().len()
            ));
        };
        let fits = match kind {
            // A function that captures values is made by `MakeClosure`
            // only.
            ConstKind::Any => match value {
                Value::VmClosure(closure) => {
                    closure.function.upvalue_count() == closure.upvalues.len()
                }
                // A builtin function as a value is one that can be
                // called.
                Value::BuiltinFn(id) => return builtin(op, *id).map(|_| ()),
                _ => true,
            },
            ConstKind::Str => matches!(value, Value::String(_, _)),
            ConstKind::Tag => matches!(value, Value::VariantConstructor(_)),
            ConstKind::Type => matches!(value, Value::TypeDescriptor(_)),
            ConstKind::Func => matches!(value, Value::VmClosure(_)),
            ConstKind::Int => matches!(value, Value::Int(_)),
            ConstKind::Float => matches!(value, Value::Float(_)),
        };
        match fits {
            true => Ok(()),
            false => Err(format!(
                "`{op}` names constant {} as {kind:?}, and it is {value:?}",
                k.index()
            )),
        }
    };

    let mut wrong: Option<String> = None;
    instr.operands(|operand| {
        let result = match operand {
            Operand::Plain(_) | Operand::Global(_) | Operand::Trait(_) | Operand::Target(_) => {
                Ok(())
            }
            Operand::Slot(slot) if slot >= frame.height => Err(format!(
                "`{op}` names slot {slot} of a frame of {}",
                frame.height
            )),
            Operand::Slot(_) => Ok(()),
            Operand::Upvalue(index) if index >= function.upvalue_count() => Err(format!(
                "`{op}` names upvalue {index} of {}",
                function.upvalue_count()
            )),
            Operand::Upvalue(_) => Ok(()),
            Operand::Const(k, kind) => constant(k, kind),
            Operand::Builtin(id) => builtin(op, id).map(|_| ()),
            Operand::Strs(names) => names
                .iter(chunk.code())
                .try_for_each(|k| constant(k, ConstKind::Str)),
            Operand::Captures(captures) => captures.iter(chunk.code()).try_for_each(|capture| {
                let index = capture.index;
                match capture.is_local {
                    true if index >= frame.height => Err(format!(
                        "`{op}` captures slot {index} of a frame of {}",
                        frame.height
                    )),
                    false if index >= function.upvalue_count() => Err(format!(
                        "`{op}` captures upvalue {index} of {}",
                        function.upvalue_count()
                    )),
                    _ => Ok(()),
                }
            }),
            Operand::Segments(segments) => {
                let values = segments
                    .iter(chunk.code())
                    .filter(|segment| *segment == Segment::Value)
                    .count();
                match values == segments.values() {
                    true => segments
                        .iter(chunk.code())
                        .try_for_each(|segment| match segment {
                            Segment::Literal(k) => constant(k, ConstKind::Str),
                            Segment::Value => Ok(()),
                        }),
                    false => Err(format!(
                        "`{op}` says {} of its segments are values, and {values} are",
                        segments.values()
                    )),
                }
            }
        };
        if wrong.is_none() {
            wrong = result.err();
        }
    });
    if let Some(what) = wrong {
        return fail(what);
    }

    match *instr {
        Instr::MakeClosure { f, captures }
            if chunk.closure(f).function.upvalue_count() != captures.len() =>
        {
            return fail(format!(
                "`{op}` captures {} values for a function that has {} upvalues",
                captures.len(),
                chunk.closure(f).function.upvalue_count()
            ));
        }
        Instr::CallMethod { argc: 0, .. } | Instr::TailCallMethod { argc: 0, .. } => {
            return fail(format!("`{op}` has no receiver"));
        }
        Instr::TailCallKeep { keep, .. } if keep > function.arity() => {
            return fail(format!(
                "`{op}` keeps {keep} values of a function of {} parameters",
                function.arity()
            ));
        }
        Instr::FrameDict if !function.dict_slot() => {
            return fail(format!(
                "`{op}` in a function a call leaves no dictionary to"
            ));
        }
        Instr::CallDict { argc, at, .. }
        | Instr::TailCallDict { argc, at, .. }
        | Instr::CallChecked { argc, at, .. }
        | Instr::TailCallChecked { argc, at, .. }
            if usize::from(at) >= argc && at != u8::MAX =>
        {
            return fail(format!(
                "`{op}` checks the receiver at argument {} of {argc}",
                usize::from(at) + 1
            ));
        }
        Instr::MakeDict { k, .. } if !matches!(chunk.constant(k), Value::Dict(_)) => {
            return fail(format!(
                "`{op}` makes the dictionary of a constant that is none"
            ));
        }
        Instr::CallMethod { argc, at, .. } | Instr::TailCallMethod { argc, at, .. }
            if at >= argc =>
        {
            return fail(format!(
                "`{op}` finds its method by argument {} of {argc}",
                at + 1
            ));
        }
        Instr::CallBuiltin { builtin: id, argc } => {
            // (The operand was checked above: it is a row.)
            if let Ok(row) = builtin(op, id) {
                let takes = row.arity();
                if argc != takes {
                    return fail(format!(
                        "`{op}` calls {} with {argc} arguments, and it takes {takes}",
                        row.qualified(),
                    ));
                }
            }
        }
        _ => {}
    }

    if effect.pops > frame.height {
        return fail(format!(
            "`{op}` takes {} values off a frame of {}",
            effect.pops, frame.height
        ));
    }
    let popped = frame.height - effect.pops;
    if let Some(cut) = effect.cut
        && cut > popped
    {
        return fail(format!(
            "`{op}` cuts a frame of {popped} values back to {cut}"
        ));
    }
    Ok(Frame {
        height: effect.cut.unwrap_or(popped) + effect.pushes,
        ragged: frame.ragged && effect.cut.is_none(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::bytecode::{Asm, Emitter, Op, VmClosure};
    use crate::source::Span;

    // Hand-built functions: the bytes are written here, not by the
    // emitter, which would refuse most of them itself.

    fn op(op: Op) -> u8 {
        op as u8
    }

    /// Why the verifier rejects the code `code` of a function with no
    /// parameters, no upvalues and the constants `constants`.
    fn rejected(code: Vec<u8>, constants: Vec<Value>) -> String {
        rejected_fn(Function::unverified(0, 0, code, constants))
    }

    fn rejected_fn(function: Function) -> String {
        verify(&function)
            .expect_err("the verifier must reject this function")
            .to_string()
    }

    /// A verified function with one upvalue, as a constant.
    fn capturing_function() -> Value {
        let mut e = Emitter::new("inner".into(), 0, Span::BUILTIN).unwrap();
        e.emit(Asm::GetUpvalue { index: 0 }, Span::BUILTIN).unwrap();
        e.emit(Asm::Return, Span::BUILTIN).unwrap();
        Value::VmClosure(Arc::new(VmClosure::new(
            Arc::new(e.finish(1).unwrap()),
            vec![],
        )))
    }

    #[test]
    fn bad_01_no_code() {
        assert_eq!(
            rejected(vec![], vec![]),
            "at offset 0: the function has no code"
        );
    }

    #[test]
    fn bad_02_unknown_opcode() {
        let why = rejected(vec![op(Op::Unit), 250, op(Op::Return)], vec![]);
        assert_eq!(why, "at offset 1: no instruction is encoded here");
    }

    #[test]
    fn bad_03_operand_cut_off_by_the_end_of_the_code() {
        let why = rejected(
            vec![op(Op::Unit), op(Op::Return), op(Op::Constant), 0],
            vec![],
        );
        assert_eq!(why, "at offset 2: no instruction is encoded here");
    }

    #[test]
    fn bad_04_code_runs_off_its_end() {
        let why = rejected(vec![op(Op::Unit), op(Op::Pop)], vec![]);
        assert_eq!(why, "at offset 1: the code runs off its end");
    }

    #[test]
    fn bad_05_stack_underflow() {
        let why = rejected(vec![op(Op::Unit), op(Op::Add), op(Op::Return)], vec![]);
        assert_eq!(why, "at offset 1: `Add` takes 2 values off a frame of 1");
        // A count operand above the frame is the same defect.
        let why = rejected(vec![op(Op::MakeTuple), 5, op(Op::Return)], vec![]);
        assert_eq!(
            why,
            "at offset 0: `MakeTuple` takes 5 values off a frame of 0"
        );
        let why = rejected(vec![op(Op::MakeMap), 3, 0, op(Op::Return)], vec![]);
        assert_eq!(
            why,
            "at offset 0: `MakeMap` takes 6 values off a frame of 0"
        );
        let why = rejected(vec![op(Op::Unit), op(Op::Call), 1, op(Op::Return)], vec![]);
        assert_eq!(why, "at offset 1: `Call` takes 2 values off a frame of 1");
    }

    #[test]
    fn bad_06_slot_out_of_the_frame() {
        let code = vec![op(Op::Unit), op(Op::SetLocal), 100, 0, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 1: `SetLocal` names slot 100 of a frame of 1"
        );
        let code = vec![op(Op::GetLocal), 0, 0, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 0: `GetLocal` names slot 0 of a frame of 0"
        );
    }

    #[test]
    fn bad_07_constant_out_of_the_pool() {
        let code = vec![op(Op::Constant), 3, 0, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![Value::Int(1)]),
            "at offset 0: `Constant` names constant 3 of 1"
        );
    }

    #[test]
    fn bad_08_constant_of_the_wrong_kind() {
        // A map key that is no string.
        let code = vec![op(Op::Unit), op(Op::TestMapHasKey), 0, 0, op(Op::Return)];
        let why = rejected(code, vec![Value::Int(7)]);
        assert_eq!(
            why,
            "at offset 1: `TestMapHasKey` names constant 0 as Str, and it is 7"
        );
        // A closure made of something that is no function.
        let code = vec![op(Op::MakeClosure), 0, 0, 0, op(Op::Return)];
        let why = rejected(code, vec![Value::Int(42)]);
        assert_eq!(
            why,
            "at offset 0: `MakeClosure` names constant 0 as Func, and it is 42"
        );
        // A variant test against something that is no variant.
        let code = vec![op(Op::Unit), op(Op::TestTag), 0, 0, op(Op::Return)];
        let why = rejected(code, vec![Value::string("Some")]);
        assert!(why.contains("`TestTag` names constant 0 as Tag"), "{why}");
        // A field name in a list that is no string.
        let code = vec![op(Op::Unit), op(Op::RecordUpdate), 1, 0, 0, op(Op::Return)];
        let why = rejected(code, vec![Value::Int(7)]);
        assert!(
            why.contains("`RecordUpdate` names constant 0 as Str"),
            "{why}"
        );
    }

    #[test]
    fn bad_09_jump_into_the_middle_of_an_instruction() {
        // 0000 Jump -> 0006, which is the operand of the Constant at 0005.
        let code = vec![
            op(Op::Jump),
            1,
            0,
            0,
            0,
            op(Op::Constant),
            0,
            0,
            op(Op::Return),
        ];
        assert_eq!(
            rejected(code, vec![Value::Int(1)]),
            "at offset 0: control goes to 6, where no instruction starts"
        );
        // And past the end of the code.
        let code = vec![op(Op::Jump), 9, 0, 0, 0, op(Op::Unit), op(Op::Return)];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 0: control goes to 14, where no instruction starts"
        );
        // And back into the operand of the jump itself.
        let [a, b, c, d] = (-2i32).to_le_bytes();
        let code = vec![op(Op::Unit), op(Op::Jump), a, b, c, d];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 1: control goes to 4, where no instruction starts"
        );
    }

    #[test]
    fn bad_10_paths_with_different_heights_into_an_ordinary_instruction() {
        // 0000 True; 0001 JumpIfFalse -> 0006; 0004 (); 0005 ();
        // 0006 (): reached with 0 values (the jump) and with 2.
        let code = vec![
            op(Op::True),
            op(Op::JumpIfFalse),
            2,
            0,
            op(Op::Unit),
            op(Op::Unit),
            op(Op::Unit),
            op(Op::Return),
        ];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 6: `()` runs where the paths into it leave different heights"
        );
    }

    #[test]
    fn paths_with_different_heights_into_a_slide_are_accepted() {
        // The same join, followed by what the compiler emits there: a
        // push and a `Slide` that cuts the frame to one height.
        // 0000 (); 0001 True; 0002 JumpIfFalse -> 0007; 0005 ();
        // 0006 (); 0007 GetLocal 0; 0010 Slide 0; 0013 Return.
        let code = vec![
            op(Op::Unit),
            op(Op::True),
            op(Op::JumpIfFalse),
            2,
            0,
            op(Op::Unit),
            op(Op::Unit),
            op(Op::GetLocal),
            0,
            0,
            op(Op::Slide),
            0,
            0,
            op(Op::Return),
        ];
        verify(&Function::unverified(0, 0, code, vec![])).unwrap();
    }

    #[test]
    fn bad_11_upvalue_the_function_does_not_have() {
        let code = vec![op(Op::GetUpvalue), 0, op(Op::Return)];
        assert_eq!(
            rejected(code.clone(), vec![]),
            "at offset 0: `GetUpvalue` names upvalue 0 of 0"
        );
        verify(&Function::unverified(0, 1, code, vec![])).unwrap();
    }

    #[test]
    fn bad_12_closure_made_with_the_wrong_captures() {
        // No captures for a function with one upvalue.
        let code = vec![op(Op::MakeClosure), 0, 0, 0, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![capturing_function()]),
            "at offset 0: `MakeClosure` captures 0 values for a function that has 1 upvalues"
        );
        // A capture of a slot the frame does not have.
        let code = vec![op(Op::MakeClosure), 0, 0, 1, 1, 3, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![capturing_function()]),
            "at offset 0: `MakeClosure` captures slot 3 of a frame of 0"
        );
        // A capture of an upvalue the function does not have.
        let code = vec![op(Op::MakeClosure), 0, 0, 1, 0, 0, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![capturing_function()]),
            "at offset 0: `MakeClosure` captures upvalue 0 of 0"
        );
        // The function used as a plain constant, with nothing captured.
        let code = vec![op(Op::Constant), 0, 0, op(Op::Return)];
        let why = rejected(code, vec![capturing_function()]);
        assert!(why.contains("`Constant` names constant 0 as Any"), "{why}");
    }

    #[test]
    fn a_function_names_only_globals_and_traits_the_program_has() {
        let globals = crate::bytecode::Globals::default();
        let [lo, hi] = 0u16.to_le_bytes();
        // A method call of a trait the program does not have.
        let code = vec![
            op(Op::Unit),
            op(Op::CallMethod),
            0,
            0,
            1,
            lo,
            hi,
            0,
            op(Op::Return),
        ];
        let function = Function::unverified(0, 0, code, vec![Value::string("foo")]);
        assert_eq!(verify(&function), Ok(()));
        assert_eq!(
            verify_globals(&function, &globals).unwrap_err().to_string(),
            "at offset 1: `CallMethod` names trait 0 of 0"
        );
        // Of a trait it has, a method name it has not; and one it has.
        let mut globals = globals;
        let display = crate::defs::builtin_trait_id("Display").expect("a builtin trait");
        assert_eq!(globals.trait_index(display, "Display".into()), Some(0));
        assert_eq!(
            verify_globals(&function, &globals).unwrap_err().to_string(),
            "at offset 1: `CallMethod` names method 0 of 0"
        );
        assert_eq!(globals.method_id("display"), Some(0));
        assert_eq!(verify_globals(&function, &globals), Ok(()));
        let globals = crate::bytecode::Globals::default();
        // A global slot the program does not have.
        let code = vec![op(Op::GetGlobal), 3, 0, op(Op::Return)];
        let function = Function::unverified(0, 0, code, Vec::new());
        assert_eq!(
            verify_globals(&function, &globals).unwrap_err().to_string(),
            "at offset 0: `GetGlobal` names global 3 of 0"
        );
    }

    #[test]
    fn bad_13_method_call_without_a_receiver() {
        let [lo, hi] = 0u16.to_le_bytes();
        let code = vec![op(Op::CallMethod), 0, 0, 0, lo, hi, 0, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![Value::string("foo")]),
            "at offset 0: `CallMethod` has no receiver"
        );
        // And with more arguments than the frame holds.
        let code = vec![
            op(Op::Unit),
            op(Op::CallMethod),
            0,
            0,
            5,
            lo,
            hi,
            0,
            op(Op::Return),
        ];
        assert_eq!(
            rejected(code, vec![Value::string("foo")]),
            "at offset 1: `CallMethod` takes 5 values off a frame of 1"
        );
        // And by an argument it is not given.
        let code = vec![
            op(Op::Unit),
            op(Op::CallMethod),
            0,
            0,
            1,
            lo,
            hi,
            1,
            op(Op::Return),
        ];
        assert_eq!(
            rejected(code, vec![Value::string("foo")]),
            "at offset 1: `CallMethod` finds its method by argument 2 of 1"
        );
    }

    #[test]
    fn bad_14_frame_cut_back_to_more_than_it_holds() {
        let code = vec![op(Op::Unit), op(Op::Slide), 5, 0, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 1: `Slide` cuts a frame of 0 values back to 5"
        );
        // `Recur` of one binding into slot 3 of a frame of one value,
        // jumping to the next instruction.
        let code = vec![
            op(Op::Unit),
            op(Op::Recur),
            1,
            3,
            0,
            0,
            0,
            0,
            0,
            op(Op::Return),
        ];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 1: `Recur` cuts a frame of 0 values back to 3"
        );
    }

    /// A closure's tail call of itself jumps to offset 0 with the frame
    /// cut back to its argument, so its `GetClosure` runs again: the
    /// paths into offset 0 leave one height. Cut to no value, or to one
    /// more than its parameters, it is refused.
    #[test]
    fn a_recur_to_the_start_of_a_closure_of_one_parameter() {
        let [a, b, c, d] = (-12i32).to_le_bytes();
        // GetClosure; GetLocal 0; Recur 1 0 -> 0.
        let code = |first: u8| {
            vec![
                op(Op::GetClosure),
                op(Op::GetLocal),
                0,
                0,
                op(Op::Recur),
                1,
                first,
                0,
                a,
                b,
                c,
                d,
            ]
        };
        assert_eq!(verify(&Function::unverified(1, 0, code(0), vec![])), Ok(()));
        assert_eq!(
            rejected_fn(Function::unverified(1, 0, code(1), vec![])),
            "at offset 0: `GetClosure` runs where the paths into it leave different heights"
        );
    }

    #[test]
    fn bad_15_jump_back_before_the_start_of_the_code() {
        let [a, b, c, d] = (-9i32).to_le_bytes();
        let code = vec![op(Op::Unit), op(Op::Jump), a, b, c, d];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 1: no instruction is encoded here"
        );
    }

    #[test]
    fn bad_16_builtin_that_is_no_function() {
        use crate::builtins::registry::registry;
        // A call of a builtin with a number no row has.
        let code = vec![op(Op::CallBuiltin), 0xff, 0xff, 0, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 0: `CallBuiltin` names the builtin 65535, and there is none"
        );
        // A call of a row that is a constant.
        let [lo, hi] = registry()
            .named("math.pi")
            .expect("math.pi")
            .id
            .0
            .to_le_bytes();
        let code = vec![op(Op::CallBuiltin), lo, hi, 0, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 0: `CallBuiltin` names the builtin math.pi, which is no function of this build"
        );
        // A builtin function as a value is checked the same way.
        let gone = Value::BuiltinFn(crate::defs::BuiltinId(0xffff));
        let code = vec![op(Op::Constant), 0, 0, op(Op::Return)];
        assert_eq!(
            rejected(code.clone(), vec![gone]),
            "at offset 0: `Constant` names the builtin 65535, and there is none"
        );
        let pi = Value::BuiltinFn(registry().named("math.pi").expect("math.pi").id);
        assert_eq!(
            rejected(code.clone(), vec![pi]),
            "at offset 0: `Constant` names the builtin math.pi, which is no function of this build"
        );
        let abs = registry().named("int.abs").expect("int.abs").value();
        verify(&Function::unverified(0, 0, code, vec![abs])).unwrap();
        // A call of a function is fine.
        let [lo, hi] = registry()
            .named("math.random")
            .expect("math.random")
            .id
            .0
            .to_le_bytes();
        let code = vec![op(Op::CallBuiltin), lo, hi, 0, op(Op::Return)];
        verify(&Function::unverified(0, 0, code, vec![])).unwrap();
    }

    #[test]
    fn bad_17_builtin_called_with_arguments_it_has_no_parameters_for() {
        use crate::builtins::registry::registry;
        let call = |name: &str, argc: u8| {
            let [lo, hi] = registry().named(name).expect(name).id.0.to_le_bytes();
            let mut code = vec![op(Op::Unit); usize::from(argc)];
            code.extend([op(Op::CallBuiltin), lo, hi, argc, op(Op::Return)]);
            Function::unverified(0, 0, code, vec![])
        };
        assert_eq!(
            rejected_fn(call("int.abs", 2)),
            "at offset 2: `CallBuiltin` calls int.abs with 2 arguments, and it takes 1"
        );
        assert_eq!(
            rejected_fn(call("list.map", 1)),
            "at offset 1: `CallBuiltin` calls list.map with 1 arguments, and it takes 2"
        );
        assert_eq!(
            rejected_fn(call("println", 0)),
            "at offset 0: `CallBuiltin` calls println with 0 arguments, and it takes 1"
        );
        verify(&call("int.abs", 1)).unwrap();
        // No row has a parameter that may be left out.
        verify(&call("channel.new", 1)).unwrap();
        assert_eq!(
            rejected_fn(call("channel.new", 0)),
            "at offset 0: `CallBuiltin` calls channel.new with 0 arguments, and it takes 1"
        );
        verify(&call("test.assert_eq", 2)).unwrap();
        assert_eq!(
            rejected_fn(call("test.assert_eq", 3)),
            "at offset 3: `CallBuiltin` calls test.assert_eq with 3 arguments, and it takes 2"
        );
    }

    #[test]
    fn bad_18_interpolation_whose_segments_do_not_agree() {
        let interpolate = |values: u8, segments: &[[u8; 3]]| {
            let mut code = vec![op(Op::Unit), op(Op::Unit)];
            code.extend([op(Op::Interpolate), segments.len() as u8, values]);
            code.extend(segments.iter().flatten());
            code.push(op(Op::Return));
            code
        };
        let (literal, value) = ([1, 0, 0], [0, 0, 0]);
        let hi = || vec![Value::string("hi")];
        verify(&Function::unverified(
            0,
            0,
            interpolate(2, &[literal, value, literal, value]),
            hi(),
        ))
        .unwrap();
        // A count of values that is not the count of value segments.
        assert_eq!(
            rejected(interpolate(1, &[value, value]), hi()),
            "at offset 2: `Interpolate` says 1 of its segments are values, and 2 are"
        );
        assert_eq!(
            rejected(interpolate(2, &[literal, value]), hi()),
            "at offset 2: `Interpolate` says 2 of its segments are values, and 1 are"
        );
        // More values than the frame holds.
        assert_eq!(
            rejected(interpolate(3, &[value, value, value]), hi()),
            "at offset 2: `Interpolate` takes 3 values off a frame of 2"
        );
        // A literal that is no string.
        assert_eq!(
            rejected(interpolate(0, &[literal]), vec![Value::Int(7)]),
            "at offset 2: `Interpolate` names constant 0 as Str, and it is 7"
        );
        // Segments cut off by the end of the code.
        let code = vec![op(Op::Interpolate), 2, 0, 1, 0, 0, 1, 0];
        assert_eq!(
            rejected(code, hi()),
            "at offset 0: no instruction is encoded here"
        );
    }

    #[test]
    fn bad_19_dictionary_instructions_out_of_place() {
        // The dictionary a call leaves below the arguments is there only
        // for a method of an impl.
        assert_eq!(
            rejected(vec![op(Op::FrameDict), op(Op::Return)], vec![]),
            "at offset 0: `FrameDict` in a function a call leaves no dictionary to"
        );
        let mut e = Emitter::new("m".into(), 0, Span::BUILTIN).unwrap();
        e.takes_dict_slot();
        e.emit(Asm::FrameDict, Span::BUILTIN).unwrap();
        e.emit(Asm::Return, Span::BUILTIN).unwrap();
        e.finish(0).unwrap();
        // A tail call keeps no more values than the function's arguments.
        let code = vec![op(Op::Unit), op(Op::TailCallKeep), 0, 2, op(Op::Return)];
        verify(&Function::unverified(2, 0, code.clone(), vec![])).unwrap();
        assert_eq!(
            rejected_fn(Function::unverified(1, 0, code, vec![])),
            "at offset 1: `TailCallKeep` keeps 2 values of a function of 1 parameters"
        );
        // A receiver checked at an argument the call does not have.
        let code = vec![
            op(Op::Unit),
            op(Op::Unit),
            op(Op::CallDict),
            0,
            0,
            1,
            1,
            op(Op::Return),
        ];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 2: `CallDict` checks the receiver at argument 2 of 1"
        );
        let code = vec![
            op(Op::Unit),
            op(Op::Unit),
            op(Op::CallChecked),
            1,
            1,
            0,
            0,
            op(Op::Return),
        ];
        assert_eq!(
            rejected(code, vec![]),
            "at offset 2: `CallChecked` checks the receiver at argument 2 of 1"
        );
        // The dictionary `MakeDict` makes is of an impl's.
        let code = vec![op(Op::MakeDict), 0, 0, 0, op(Op::Return)];
        assert_eq!(
            rejected(code, vec![Value::Int(7)]),
            "at offset 0: `MakeDict` makes the dictionary of a constant that is none"
        );
    }

    #[test]
    fn unreachable_code_is_decoded_and_not_interpreted() {
        // After the `Return`, an `Add` nobody runs: fine. A byte that is
        // no instruction: not fine.
        let code = vec![op(Op::Unit), op(Op::Return), op(Op::Add), op(Op::Return)];
        verify(&Function::unverified(0, 0, code, vec![])).unwrap();
    }

    #[test]
    fn the_arguments_are_the_frame_a_function_starts_with() {
        let code = vec![op(Op::GetLocal), 1, 0, op(Op::Return)];
        verify(&Function::unverified(2, 0, code.clone(), vec![])).unwrap();
        assert_eq!(
            rejected_fn(Function::unverified(1, 0, code, vec![])),
            "at offset 0: `GetLocal` names slot 1 of a frame of 1"
        );
    }
}
