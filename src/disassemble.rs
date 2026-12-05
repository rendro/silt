//! Bytecode disassembler for debugging.
//!
//! Pretty-prints compiled `Chunk` objects in human-readable form.

use std::fmt::Write;

use crate::bytecode::ops::{ConstKind, Operand};
use crate::bytecode::{Chunk, Const, Function, Globals, Instr, Segment, decode};
use crate::value::Value;

// ── Helpers ───────────────────────────────────────────────────────

/// Format a constant value for a disassembly comment.
fn constant_comment(chunk: &Chunk, globals: &Globals, k: Const) -> String {
    match chunk.constant(k) {
        // A function is shown by its name; any other constant as a
        // program writes it.
        function @ (Value::VmClosure(_) | Value::BuiltinFn(_) | Value::HostFn(_)) => {
            format!("{function}")
        }
        // A dictionary by its impl, as one that is built prints.
        Value::Dict(crate::bytecode::dict::Dict::Of(index)) => match globals.template_at(*index) {
            Some(template) => format!("<dict:{}>", template.name),
            None => format!("<dict:{index}>"),
        },
        constant => format!("{constant:?}"),
    }
}

// ── Instruction disassembly ───────────────────────────────────────

/// Disassemble the instruction `instr`, decoded at `offset`; the one
/// after it is at `next`. The first `hidden` slots of the frame hold the
/// function's dictionaries.
///
/// An instruction is printed from its operands as its row lists them:
/// its name, then a column for each number, constant, jump distance and
/// list (by its count), then a comment (a constant as a program writes
/// it, a global by its name, a builtin by its name, a trait after "of",
/// a jump's target after "->"), then a line for each item of a list.
/// The few instructions whose operands read otherwise are printed by
/// their own arms.
fn disassemble_instruction(
    chunk: &Chunk,
    globals: &Globals,
    offset: usize,
    instr: Instr,
    next: usize,
    hidden: usize,
) -> String {
    let code = chunk.code();
    let name = instr.op().name();
    let head = format!("{offset:04}  {name:<20}");
    // The operand of a jump is its distance from the next instruction,
    // negative for a jump back.
    let distance = |target: usize| match target >= next {
        true => (target - next).to_string(),
        false => format!("-{}", next - target),
    };
    let comment = |k: Const| constant_comment(chunk, globals, k);

    match instr {
        // GetLocal of a hidden parameter: what it is.
        Instr::GetLocal { slot } if slot < hidden => {
            return format!("{head} {slot:<5} ; dictionary {slot}");
        }
        // The arguments (the dictionaries among them), the impl, and the
        // receiver (arguments counted from 1, as a reader counts them).
        Instr::CallChecked { argc, at, template }
        | Instr::TailCallChecked { argc, at, template } => {
            let at = usize::from(at) + 1;
            return format!("{head} {argc:<5} {template:<3} ; receiver: argument {at}");
        }
        Instr::TailCallKeep { argc, keep } => {
            return format!("{head} {argc:<5} {keep:<3} ; keeps {keep}");
        }
        // The method's place in its trait, the arguments, and the
        // receiver unless it is found from the dictionary.
        Instr::CallDict { method, argc, at } | Instr::TailCallDict { method, argc, at } => {
            return match at {
                u8::MAX => format!("{head} {method:<5} {argc}"),
                at => format!(
                    "{head} {method:<5} {argc:<3} ; receiver: argument {}",
                    usize::from(at) + 1
                ),
            };
        }
        // The parameters, the first of their slots, and the jump back.
        Instr::Recur { argc, first, to } => {
            return format!(
                "{head} {argc}  slot {first}  {:<5} -> {to:04}",
                distance(to)
            );
        }
        // The two bounds of a range pattern.
        Instr::TestIntRange { lo, hi } | Instr::TestFloatRange { lo, hi } => {
            let (l, h) = (lo.index(), hi.index());
            return format!("{head} {l:<5} {h:<5} ; {}..{}", comment(lo), comment(hi));
        }
        // The id of the method's name, argc, and the name with the trait
        // whose method it calls (when the call names one), and the
        // argument it is found by where that is not the first.
        Instr::CallMethod {
            method,
            argc,
            of,
            at,
        }
        | Instr::TailCallMethod {
            method,
            argc,
            of,
            at,
        } => {
            let named = globals.method_name(method).unwrap_or("?");
            let mut line = format!("{head} {method:<5} {argc:<3} ; \"{named}\"");
            if let Some(t) = globals.trait_name(of) {
                write!(line, " of {t}").unwrap();
            }
            if at != 0 {
                write!(line, ", by argument {}", at + 1).unwrap();
            }
            return line;
        }
        _ => {}
    }

    let mut columns: Vec<String> = Vec::new();
    let mut tail = String::new();
    let mut lines = String::new();
    instr.operands(|operand| match operand {
        Operand::Plain(n) | Operand::Slot(n) | Operand::Upvalue(n) => columns.push(n.to_string()),
        Operand::Const(k, kind) => {
            columns.push(k.index().to_string());
            tail = match kind {
                // A variant test is for the variant its constructor makes.
                ConstKind::Tag => format!(" ; <variant:{}>", chunk.tag(k)),
                _ => format!(" ; {}", comment(k)),
            };
        }
        Operand::Global(slot) => {
            columns.push(slot.to_string());
            tail = format!(" ; {}", globals.name(slot));
        }
        Operand::Trait(of) => {
            if let Some(t) = globals.trait_name(of) {
                tail = format!(" ; of {t}");
            }
        }
        // (The builtin's id is its place among the rows of this build.)
        Operand::Builtin(builtin) => tail = format!(" ; {builtin}"),
        Operand::Target(to) => {
            columns.push(distance(to));
            tail = format!(" -> {to:04}");
        }
        Operand::Strs(names) => {
            columns.push(names.len().to_string());
            for k in names.iter(code) {
                write!(lines, "\n      |  field {:<5} ; {}", k.index(), comment(k)).unwrap();
            }
        }
        Operand::Captures(captures) => {
            columns.push(captures.len().to_string());
            for capture in captures.iter(code) {
                let locality = if capture.is_local { "local" } else { "upvalue" };
                write!(lines, "\n      |  {locality} {}", capture.index).unwrap();
                if capture.is_local && capture.index < hidden {
                    write!(lines, " (dictionary {})", capture.index).unwrap();
                }
            }
        }
        Operand::Segments(segments) => {
            columns.push(segments.len().to_string());
            for segment in segments.iter(code) {
                match segment {
                    Segment::Literal(k) => write!(
                        lines,
                        "\n      |  literal {:<5} ; {}",
                        k.index(),
                        comment(k)
                    )
                    .unwrap(),
                    Segment::Value => lines.push_str("\n      |  value"),
                }
            }
        }
    });
    if columns.is_empty() {
        return format!("{offset:04}  {name}{lines}");
    }
    // The first column is 5 wide, the next 3; the last is not padded
    // when nothing follows it on the line.
    let mut line = head;
    let last = columns.len() - 1;
    for (i, column) in columns.iter().enumerate() {
        match (i == last && tail.is_empty(), i) {
            (true, _) => write!(line, " {column}"),
            (false, 0) => write!(line, " {column:<5}"),
            (false, _) => write!(line, " {column:<3}"),
        }
        .unwrap();
    }
    line + &tail + &lines
}

// ── Chunk disassembly ─────────────────────────────────────────────

/// Disassemble a complete `Chunk`, returning the formatted output.
/// Global slots are named by `globals`.
fn disassemble_chunk(chunk: &Chunk, globals: &Globals, name: &str, hidden: usize) -> String {
    let mut output = format!("== {name} ==\n");
    let mut offset = 0;
    while let Some((instr, next)) = decode(chunk.code(), offset) {
        output.push_str(&disassemble_instruction(
            chunk, globals, offset, instr, next, hidden,
        ));
        output.push('\n');
        offset = next;
    }
    output
}

/// Disassemble a compiled `Function`, returning the formatted output.
/// Global slots are named by `globals`, the program's.
///
/// Recursively disassembles nested functions found as `VmClosure` constants.
pub fn disassemble_function(func: &Function, globals: &Globals) -> String {
    // (A function with bounds takes its dictionaries before what the
    // program wrote, in its first slots.)
    let dictionaries = match func.hidden() {
        0 => String::new(),
        n => format!(", dictionaries={n}"),
    };
    let header = format!(
        "{} (arity={}{dictionaries}, upvalues={})",
        func.name(),
        func.arity() - func.hidden(),
        func.upvalue_count()
    );
    let mut output = disassemble_chunk(func.chunk(), globals, &header, func.hidden());

    // Recurse into nested functions stored as VmClosure constants.
    for constant in func.chunk().constants() {
        if let Value::VmClosure(closure) = constant {
            output.push('\n');
            output.push_str(&disassemble_function(&closure.function, globals));
        }
    }

    output
}

// ── Tests ─────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bytecode::{Asm, Emitter, Op, UpvalueDesc, VmClosure};
    use crate::source::Span;
    use std::sync::Arc;

    fn span() -> Span {
        Span::BUILTIN
    }

    /// The disassembly of the function `build` emits, which takes
    /// `arity` arguments and has `upvalues` upvalues.
    fn disassembly(arity: usize, upvalues: usize, build: impl FnOnce(&mut Emitter)) -> String {
        let mut emitter = Emitter::new("test".into(), arity, span()).unwrap();
        build(&mut emitter);
        let function = emitter.finish(upvalues).unwrap_or_else(|e| panic!("{e:?}"));
        disassemble_function(&function, &Globals::default())
    }

    #[test]
    fn test_simple_ops() {
        let output = disassembly(0, 0, |e| {
            e.emit(Asm::True, span()).unwrap();
            e.emit(Asm::False, span()).unwrap();
            e.emit(Asm::Eq, span()).unwrap();
            e.emit(Asm::Return, span()).unwrap();
        });
        assert!(output.contains("== test (arity=0, upvalues=0) =="));
        assert!(output.contains("0000  True"));
        assert!(output.contains("0001  False"));
        assert!(output.contains("0002  Eq"));
        assert!(output.contains("0003  Return"));
    }

    #[test]
    fn test_constant_op() {
        let output = disassembly(0, 0, |e| {
            let k = e.constant(Value::Int(42), span()).unwrap();
            e.emit(Asm::Constant { k }, span()).unwrap();
            e.emit(Asm::Return, span()).unwrap();
        });
        assert!(
            output.contains("0000  Constant             0     ; 42"),
            "{output}"
        );
    }

    #[test]
    fn test_jump_targets() {
        let output = disassembly(0, 0, |e| {
            let start = e.label();
            let end = e.label();
            e.bind(start, span()).unwrap(); // 0000
            e.emit(Asm::True, span()).unwrap(); // 0000
            e.emit(Asm::JumpIfTrue { to: end }, span()).unwrap(); // 0001
            e.emit(Asm::Jump { to: start }, span()).unwrap(); // 0004
            e.bind(end, span()).unwrap(); // 0009
            e.emit(Asm::Unit, span()).unwrap();
            e.emit(Asm::Return, span()).unwrap();
        });
        // A jump shows its distance from the next instruction, then its
        // target.
        assert!(
            output.contains("0001  JumpIfTrue           5     -> 0009"),
            "{output}"
        );
        assert!(
            output.contains("0004  Jump                 -9    -> 0000"),
            "{output}"
        );
    }

    #[test]
    fn test_make_closure() {
        let inner = {
            let mut e = Emitter::new("inner".into(), 0, span()).unwrap();
            e.emit(Asm::GetUpvalue { index: 1 }, span()).unwrap();
            e.emit(Asm::Return, span()).unwrap();
            e.finish(2).unwrap()
        };
        let output = disassembly(4, 1, |e| {
            let f = e
                .constant(
                    Value::VmClosure(Arc::new(VmClosure::new(Arc::new(inner), vec![]))),
                    span(),
                )
                .unwrap();
            let captures = [
                UpvalueDesc {
                    is_local: true,
                    index: 3,
                },
                UpvalueDesc {
                    is_local: false,
                    index: 0,
                },
            ];
            e.emit(
                Asm::MakeClosure {
                    f,
                    captures: &captures,
                },
                span(),
            )
            .unwrap();
            e.emit(Asm::Return, span()).unwrap();
        });
        assert!(
            output.contains("MakeClosure          0     2   ; "),
            "{output}"
        );
        assert!(
            output.contains("\n      |  local 3\n      |  upvalue 0\n"),
            "{output}"
        );
        // The function among the constants is disassembled too.
        assert!(
            output.contains("== inner (arity=0, upvalues=2) =="),
            "{output}"
        );
    }

    #[test]
    fn test_interpolate() {
        let output = disassembly(1, 0, |e| {
            let v = e.constant(Value::string("v"), span()).unwrap();
            let end = e.constant(Value::string("!"), span()).unwrap();
            let segments = [Segment::Literal(v), Segment::Value, Segment::Literal(end)];
            e.emit(
                Asm::Interpolate {
                    segments: &segments,
                },
                span(),
            )
            .unwrap();
            e.emit(Asm::Return, span()).unwrap();
        });
        let expected = "0000  Interpolate          3\n      \
                        |  literal 0     ; \"v\"\n      \
                        |  value\n      \
                        |  literal 1     ; \"!\"\n\
                        0012  Return";
        assert!(output.contains(expected), "{output}");
    }

    #[test]
    fn test_make_record() {
        let output = disassembly(2, 0, |e| {
            let date = crate::typeinfo::builtin_type(crate::typeinfo::ty::DATE);
            let ty = e
                .constant(Value::TypeDescriptor(date.clone()), span())
                .unwrap();
            let x = e.constant(Value::string("x"), span()).unwrap();
            let y = e.constant(Value::string("y"), span()).unwrap();
            e.emit(
                Asm::MakeRecord {
                    ty,
                    fields: &[x, y],
                },
                span(),
            )
            .unwrap();
            e.emit(Asm::Return, span()).unwrap();
        });
        assert!(
            output.contains("0000  MakeRecord           0     2   ; "),
            "{output}"
        );
        assert!(
            output.contains("\n      |  field 1     ; \"x\""),
            "{output}"
        );
        assert!(
            output.contains("\n      |  field 2     ; \"y\""),
            "{output}"
        );
        // The next instruction is decoded after the field names.
        assert!(output.contains("0008  Return"), "{output}");
    }

    #[test]
    fn test_call_builtin() {
        let output = disassembly(1, 0, |e| {
            let builtin = crate::builtins::registry::registry()
                .named("print")
                .expect("print")
                .id;
            e.emit(Asm::CallBuiltin { builtin, argc: 1 }, span())
                .unwrap();
            e.emit(Asm::Return, span()).unwrap();
        });
        assert!(
            output.contains("0000  CallBuiltin          1     ; print"),
            "{output}"
        );
    }

    #[test]
    fn test_number_operands() {
        let output = disassembly(3, 0, |e| {
            e.emit(Asm::MakeTuple { count: 2 }, span()).unwrap();
            e.emit(Asm::Call { argc: 1 }, span()).unwrap();
            e.emit(Asm::GetLocal { slot: 0 }, span()).unwrap();
            e.emit(Asm::Slide { slot: 0 }, span()).unwrap();
            e.emit(Asm::Return, span()).unwrap();
        });
        assert!(
            output.contains("0000  MakeTuple            2\n"),
            "{output}"
        );
        assert!(
            output.contains("0002  Call                 1\n"),
            "{output}"
        );
        assert!(
            output.contains("0004  GetLocal             0\n"),
            "{output}"
        );
        assert!(
            output.contains("0007  Slide                0\n"),
            "{output}"
        );
        assert!(output.contains("0010  Return"), "{output}");
    }

    #[test]
    fn test_record_update() {
        let output = disassembly(2, 0, |e| {
            let x = e.constant(Value::string("x"), span()).unwrap();
            e.emit(Asm::RecordUpdate { fields: &[x] }, span()).unwrap();
            e.emit(Asm::Return, span()).unwrap();
        });
        assert!(
            output.contains("0000  RecordUpdate         1\n"),
            "{output}"
        );
        assert!(output.contains("      |  field 0     ; \"x\""), "{output}");
    }

    #[test]
    fn test_call_method_format() {
        // The method is named by the id of its name among the
        // program's method names, and shown by the name.
        let mut globals = Globals::default();
        assert_eq!(globals.method_id("size"), Some(0));
        let method = globals.method_id("len").expect("an id");
        assert_eq!((method, globals.method_id("len")), (1, Some(1)));
        let mut emitter = Emitter::new("test".into(), 1, span()).unwrap();
        let call = Asm::CallMethod {
            method,
            argc: 1,
            of: 0,
            at: 0,
        };
        emitter.emit(call, span()).unwrap();
        emitter.emit(Asm::Return, span()).unwrap();
        let function = emitter.finish(0).unwrap_or_else(|e| panic!("{e:?}"));
        let output = disassemble_function(&function, &globals);
        assert!(
            output.contains("0000  CallMethod           1     1   ; \"len\"\n"),
            "{output}"
        );
        // The next instruction is decoded after the trait operand.
        assert!(output.contains("0007  Return"), "{output}");
    }

    #[test]
    fn test_every_opcode_has_a_name() {
        for op in Op::ALL {
            assert!(!op.name().is_empty());
        }
    }
}
