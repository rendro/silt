//! Arithmetic, comparison, and type-checking helpers for the VM.

use std::cmp::Ordering;

use crate::bytecode::Op;
use crate::value::{Float, Value};

use super::VmError;

// ── Arithmetic helpers ────────────────────────────────────────

/// `a op b` of two Ints, for the arithmetic instruction `op`: computed
/// in the caller, the instruction loop. (Operands that are not two
/// Ints are [`float_arithmetic`]'s, a call.) `/` rounds down and `%`
/// takes the sign of the divisor, so `a == a / b * b + a % b`.
#[inline(always)]
pub(super) fn int_arithmetic(op: Op, a: i64, b: i64) -> Result<i64, VmError> {
    let result = match op {
        Op::Add => a.checked_add(b),
        Op::Sub => a.checked_sub(b),
        Op::Mul => a.checked_mul(b),
        Op::Div if b == 0 => return Err(VmError::new("division by zero".to_string())),
        Op::Div => floored_div(a, b),
        Op::Mod if b == 0 => return Err(VmError::new("modulo by zero".to_string())),
        Op::Mod => Some(floored_mod(a, b)),
        _ => unreachable!(),
    };
    match result {
        Some(v) => Ok(v),
        None => Err(int_overflow(op, a, b)),
    }
}

/// `a / b` rounded down, for a `b` that is not 0: `None` where it is
/// no Int (the smallest Int over -1). (`int.checked_div` divides so too.)
#[inline(always)]
pub(crate) fn floored_div(a: i64, b: i64) -> Option<i64> {
    let q = a.checked_div(b)?;
    // Truncation rounded a negative quotient up: one less. (It was not
    // the smallest Int then.)
    Some(if a % b != 0 && (a < 0) != (b < 0) {
        q - 1
    } else {
        q
    })
}

/// `a % b` with the sign of `b`, for a `b` that is not 0. The smallest
/// Int over -1 leaves 0, as every Int over -1 does. (`int.checked_rem`
/// takes the remainder so too.)
#[inline(always)]
pub(crate) fn floored_mod(a: i64, b: i64) -> i64 {
    if b == -1 {
        return 0;
    }
    let r = a % b;
    // Of opposite signs, `r + b` lies between them.
    if r != 0 && (r < 0) != (b < 0) {
        r + b
    } else {
        r
    }
}

/// `x % y` with the sign of `y`, as for Ints, for a `y` that is not 0.
/// (A tiny `x` of the other sign can round to `y` itself.)
fn floored_float_mod(x: f64, y: f64) -> f64 {
    let r = x % y;
    if r != 0.0 && (r < 0.0) != (y < 0.0) {
        r + y
    } else {
        r
    }
}

/// How the arithmetic instruction `op` is written.
fn symbol(op: Op) -> &'static str {
    match op {
        Op::Add => "+",
        Op::Sub => "-",
        Op::Mul => "*",
        Op::Div => "/",
        Op::Mod => "%",
        _ => unreachable!(),
    }
}

#[cold]
fn int_overflow(op: Op, a: i64, b: i64) -> VmError {
    VmError::new(format!("integer overflow: {a} {} {b}", symbol(op)))
}

/// The error of `a op b` that is no Float: a NaN or an infinity.
#[cold]
fn float_overflow(op: Op, a: Float, b: Float) -> VmError {
    let (a, b) = (operand(a), operand(b));
    VmError::new(format!("float overflow: {a} {} {b}", symbol(op)))
}

/// An operand of a float overflow as the message writes it: as
/// `println` does, but in short exponent form (`1e300`) from 1e21 up
/// and below 1e-6, where the digits would run to hundreds.
fn operand(x: Float) -> String {
    let v = x.get().abs();
    if v != 0.0 && !(1e-6..1e21).contains(&v) {
        format!("{:e}", x.get())
    } else {
        x.to_string()
    }
}

/// `a op b` of operands that are not two Ints: two Floats give a
/// Float, anything else is refused.
pub(super) fn float_arithmetic(op: Op, a: &Value, b: &Value) -> Result<Float, VmError> {
    match (a, b) {
        (Value::Float(a), Value::Float(b)) => {
            let (x, y) = (a.get(), b.get());
            let result = match op {
                Op::Add => x + y,
                Op::Sub => x - y,
                Op::Mul => x * y,
                Op::Div if y == 0.0 => {
                    return Err(VmError::new("float division by zero".to_string()));
                }
                Op::Div => x / y,
                Op::Mod if y == 0.0 => return Err(VmError::new("modulo by zero".to_string())),
                Op::Mod => floored_float_mod(x, y),
                _ => unreachable!(),
            };
            // (The text of the error is made where there is one.)
            match Float::new(result) {
                Some(float) => Ok(float),
                None => Err(float_overflow(op, *a, *b)),
            }
        }
        _ => {
            let op_name = symbol(op);
            let a_type = a.kind();
            let b_type = b.kind();
            // Special error for Int/Float mixing
            if (a_type == "Int" && b_type == "Float") || (a_type == "Float" && b_type == "Int") {
                return Err(VmError::type_confusion(
                    "cannot mix Int and Float — use Float.from_int or float.to_int for explicit conversion",
                ));
            }
            // Mirror the typechecker's operand-domain message: a
            // String reaching `+` (e.g. through a polymorphic
            // `fn add(a, b) { a + b }`) gets the same pointer.
            let hint = if op == Op::Add && (a_type == "String" || b_type == "String") {
                "; build strings with interpolation, e.g. \"{a}{b}\""
            } else {
                ""
            };
            Err(VmError::type_confusion(format!(
                "cannot apply '{op_name}' to {a_type} and {b_type}{hint}",
            )))
        }
    }
}

/// How `a` and `b` are ordered, for the comparison instructions. Two
/// Ints are compared in the caller, the instruction loop; anything
/// else is a call.
#[inline(always)]
pub(super) fn ordering(a: &Value, b: &Value) -> Result<Ordering, VmError> {
    match (a, b) {
        (Value::Int(a), Value::Int(b)) => Ok(a.cmp(b)),
        _ => other_ordering(a, b),
    }
}

/// [`ordering`] of operands that are not two Ints: two [`operands`]
/// of `Compare`, ordered as `Value::cmp` orders them (src/value/key.rs:
/// a Float by its value, a String, Bytes and a URL by their text,
/// `false` before `true`, a list, a tuple, a record and a variant part
/// by part).
fn other_ordering(a: &Value, b: &Value) -> Result<Ordering, VmError> {
    operands(a, b, "Compare")?;
    Ok(a.cmp(b))
}

// ── Type compatibility ────────────────────────────────────────

/// Check that `a` and `b` can be compared, by `==` and `!=` (`trait_name`
/// `Equal`) or by `<` and `Compare.compare` (`Compare`): they are of one
/// kind, and neither is, or holds, a function ([`refuse_fn`]). Two
/// functions are of one kind, whatever made them (a closure, a builtin,
/// a host function, a constructor): to a program each is an `Fn`.
pub(super) fn operands(a: &Value, b: &Value, trait_name: &str) -> Result<(), VmError> {
    if std::mem::discriminant(a) != std::mem::discriminant(b) && !(a.is_fn() && b.is_fn()) {
        return Err(VmError::type_confusion(format!(
            "unsupported operation: cannot compare {} and {}",
            a.kind(),
            b.kind()
        )));
    }
    refuse_fn(trait_name, [a, b])
}

/// The one run-time gate of the structural traits a function lacks:
/// an error if one of `values` is, or holds, a function
/// (`Value::contains_fn`). The checker refuses `==`, `<`,
/// `Compare.compare` and `Hash.hash` on such a value (`Equal`,
/// `Compare` and `Hash` are decided by structure), so this is met only
/// where the checker is wrong: without it `Value::cmp` would order two
/// closures by where they are, and `Hash for Value` give every closure
/// one hash (src/value/key.rs). What the collection builtins compare
/// or hash, the checker has decided the same way, and they do not ask
/// again.
pub(super) fn refuse_fn<'a>(
    trait_name: &str,
    values: impl IntoIterator<Item = &'a Value>,
) -> Result<(), VmError> {
    match values.into_iter().any(Value::contains_fn) {
        true => Err(VmError::type_confusion(format!(
            "type 'Fn' does not implement {trait_name}"
        ))),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int(op: Op, a: i64, b: i64) -> i64 {
        int_arithmetic(op, a, b).expect("an Int")
    }

    #[test]
    fn int_division_rounds_down_and_modulo_takes_the_divisors_sign() {
        let cases = [
            (-7, 3, -3, 2),
            (7, -3, -3, -2),
            (-7, -3, 2, -1),
            (7, 3, 2, 1),
            (-6, 3, -2, 0),
            (6, -3, -2, 0),
            (0, -5, 0, 0),
            (i64::MIN, 3, -3074457345618258603, 1),
            (i64::MIN, i64::MAX, -2, i64::MAX - 1),
            (i64::MAX, -2, -4611686018427387904, -1),
            (i64::MAX, i64::MIN, -1, -1),
        ];
        for (a, b, quotient, modulo) in cases {
            assert_eq!(int(Op::Div, a, b), quotient, "{a} / {b}");
            assert_eq!(int(Op::Mod, a, b), modulo, "{a} % {b}");
            let whole = i128::from(quotient) * i128::from(b) + i128::from(modulo);
            assert_eq!(whole, i128::from(a), "{a} = {a} / {b} * {b} + {a} % {b}");
        }
    }

    #[test]
    fn float_modulo_takes_the_divisors_sign() {
        let float = |n: f64| Value::Float(Float::new(n).expect("finite"));
        let cases = [
            (-7.5, 2.0, 0.5),
            (7.5, -2.0, -0.5),
            (-7.5, -2.0, -1.5),
            (7.5, 2.0, 1.5),
            (-6.0, 3.0, 0.0),
            (6.0, -3.0, 0.0),
        ];
        for (x, y, modulo) in cases {
            let got = float_arithmetic(Op::Mod, &float(x), &float(y)).expect("a Float");
            assert_eq!(got.get(), modulo, "{x} % {y}");
        }
    }

    #[test]
    fn the_smallest_int_modulo_minus_one_is_zero_and_its_quotient_overflows() {
        assert_eq!(int(Op::Mod, i64::MIN, -1), 0);
        let err = int_arithmetic(Op::Div, i64::MIN, -1).expect_err("no Int");
        assert_eq!(err.message, "integer overflow: -9223372036854775808 / -1");
    }
}
