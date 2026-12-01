//! Builtin registration and dispatch.

use std::panic::AssertUnwindSafe;

use super::arithmetic::ordering;
use super::runtime::{Again, Native, Step};
use super::{Vm, VmError};
use crate::value::{HostCall, HostFault, HostFn, HostShape, Value, given_type, witness_type};

/// Call the host function `host` while catching panics that escape it.
///
/// A panicking host function would otherwise tear down the scheduler
/// worker thread (or the main thread), leaving other tasks unable to
/// progress. A caught panic becomes a [`VmError`] whose message preserves
/// the panic payload when it is a `&str` or `String`. A result that is
/// not of the type the signature returns is an error too, of the type a
/// variable of it has at the call where the arguments show it. Every
/// error names the function.
pub(super) fn invoke_host_fn(host: &HostFn, args: &[Value]) -> Result<Value, VmError> {
    let call = HostCall::new(args, &host.types);
    match crate::scheduler::catch_as_error(AssertUnwindSafe(|| (host.call)(&call))) {
        Ok(Ok(value)) => {
            let witnesses = host.witnesses(args);
            let Err(fault) = host.returns.check(&value, &witnesses) else {
                return Ok(value);
            };
            let mut shown = value.format_silt();
            if shown.chars().count() > 80 {
                shown = shown.chars().take(77).collect::<String>() + "...";
            }
            let returns = host.returns.to_string();
            let here = match fault {
                HostFault::Var(at) => witnesses.get(at).map(|witness| {
                    let var = &host.vars[at].name;
                    let source = &witness.source;
                    // (A parameter written as a pattern is named by its
                    // place.)
                    let argument = match &source.name {
                        Some(name) => format!("its argument `{name}`"),
                        None => match ORDINALS.get(source.param) {
                            Some(nth) => format!("its {nth} argument"),
                            None => format!("its argument {}", source.param + 1),
                        },
                    };
                    let from = match (source.of_type, source.path.is_empty()) {
                        (true, _) => format!("its type argument `{var}`"),
                        (false, true) => format!("the type of {argument}"),
                        (false, false) => format!("from {argument}"),
                    };
                    let ty = match source.of_type {
                        true => given_type(&witness.value),
                        false => witness_type(&witness.value),
                    };
                    match &host.returns {
                        HostShape::Var(..) => format!(", here {ty} ({from})"),
                        _ => format!(", where {var} is {ty} ({from})"),
                    }
                }),
                HostFault::Shape => None,
            };
            Err(VmError::new(format!(
                "{}: its signature returns {returns}{}, but it returned {} {shown}",
                host.name,
                here.unwrap_or_default(),
                crate::value::kind_name(&value, &returns)
            )))
        }
        Ok(Err(e)) => Err(VmError {
            message: format!("{}: {}", host.name, e.message),
            ..e
        }),
        Err(payload) => {
            let msg = decode_panic_payload(&payload);
            Err(VmError::ending(format!(
                "host function '{}' panicked: {msg}",
                host.name
            )))
        }
    }
}

/// The places of the first parameters, in words.
const ORDINALS: [&str; 10] = [
    "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth", "tenth",
];

/// Decode a panic payload into a human-readable string, preserving the
/// common `&'static str` and `String` cases and falling back to a
/// placeholder for other payload types.
fn decode_panic_payload(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Run a builtin of `module` under `catch_unwind`, converting any
/// panic that escapes the builtin into a clean `VmError`. This mirrors
/// [`invoke_host_fn`] for host functions — a panic in a builtin
/// would otherwise tear down the current scheduler worker thread.
///
/// Callers that capture `&mut Vm` (or other non-`UnwindSafe` state) should
/// wrap the closure in [`AssertUnwindSafe`] before passing it here.
/// (The error is boxed, as a row gives it: [`crate::builtins::typed::Called`].)
// Inlined into its one caller (`Vm::enter_row`), with the row's call:
// as calls they were a third of what a call of `string.length` costs
// on top of its body (rustc 1.99.1, measured 2026-11-27).
#[inline(always)]
pub(super) fn catch_builtin_panic<F, T>(module: &str, f: F) -> Result<T, Box<VmError>>
where
    F: FnOnce() -> Result<T, Box<VmError>> + std::panic::UnwindSafe,
{
    match crate::scheduler::catch_as_error(f) {
        Ok(result) => result,
        Err(payload) => {
            let msg = decode_panic_payload(&payload);
            Err(Box::new(VmError::ending(format!(
                "builtin module '{module}' panicked: {msg}"
            ))))
        }
    }
}

/// Resume the frame of a builtin, as a call of the builtin is made:
/// a panic that escapes it is an error of the program.
// Inlined into its one caller (`Vm::deliver_native`, in run.rs): as a call,
// which rustc 1.99.0 mostly made of it, list callbacks ran 6 to 8% slower
// (measured 2026-10-13).
#[inline]
pub(super) fn resume_native(
    vm: &mut Vm,
    native: &mut dyn Native,
    input: Value,
) -> Result<Step, VmError> {
    match crate::scheduler::catch_as_error(AssertUnwindSafe(|| native.resume(vm, input))) {
        Ok(step) => step,
        Err(payload) => Err(native_panicked(native, &payload)),
    }
}

/// [`Native::again`] of `native`, while catching panics that escape
/// it, as [`resume_native`] does. A panic is given back as it was
/// caught, for [`native_panicked`]: the frame went into the call, and
/// the function the frame calls again is borrowed from it.
pub(super) fn again_native<'a>(
    native: &'a mut dyn Native,
    input: Value,
    stack: &mut Vec<Value>,
) -> std::thread::Result<Result<Again<'a>, VmError>> {
    crate::scheduler::catch_as_error(AssertUnwindSafe(move || native.again(input, stack)))
}

/// The error of the builtin's frame `native`, which panicked with
/// `payload`.
pub(super) fn native_panicked(
    native: &dyn Native,
    payload: &Box<dyn std::any::Any + Send>,
) -> VmError {
    let msg = decode_panic_payload(payload);
    let module = native.name().split('.').next().unwrap_or_default();
    VmError::ending(format!("builtin module '{module}' panicked: {msg}"))
}

impl Vm {
    // ── Built-in trait methods on primitive types ──────────────────

    /// The methods of the structural traits a program calls,
    /// `Compare.compare` and `Hash.hash`, for a value whose type has the
    /// trait by its structure (the checker decided it has): `compare`
    /// is the order of `<` as -1, 0 or 1, `hash` the hash a map key
    /// gets. None for any other call.
    pub(super) fn dispatch_trait_method(
        &self,
        receiver: &Value,
        method: &str,
        extra_args: &[Value],
    ) -> Option<Result<Value, VmError>> {
        match (method, extra_args) {
            ("compare", [other]) => Some(ordering(receiver, other).map(|order| {
                Value::Int(match order {
                    std::cmp::Ordering::Less => -1,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                })
            })),
            ("hash", []) => {
                // A function has no Hash: `Hash for Value` would give
                // every closure one hash (src/value/key.rs).
                if receiver.contains_fn() {
                    return Some(Err(VmError::type_confusion(
                        "type 'Fn' does not implement Hash",
                    )));
                }
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                receiver.hash(&mut hasher);
                // The full width, bit for bit, as the Int the checker
                // gives `hash`.
                Some(Ok(Value::Int(hasher.finish() as i64)))
            }
            _ => None,
        }
    }
}
