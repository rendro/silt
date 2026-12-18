//! `uuid.*` builtin functions: UUID generation, parsing, and
//! validation. All functions return UUIDs as lowercase hyphenated
//! strings in the canonical 8-4-4-4-12 form
//! (e.g. `"550e8400-e29b-41d4-a716-446655440000"`).
//!
//! Generators are backed by the `uuid` crate. `uuid.v4` pulls random
//! bits from the OS CSPRNG via `getrandom`; `uuid.v7` combines a 48-bit
//! Unix-millisecond timestamp with random tail bits per RFC 9562, so
//! lexicographic string ordering tracks generation time — useful for
//! B-tree-friendly primary keys.
//!
//! `uuid.parse` and `uuid.is_valid` are version-agnostic: any syntactic
//! UUID (v1..v8, or the nil UUID) is accepted. The `parse` form
//! canonicalizes to lowercase hyphenated output regardless of the input
//! casing or formatting accepted by the underlying parser (hyphenated,
//! braced, urn-prefixed, simple/32-char).

use super::common::ok;
use super::typed::builtins;
use crate::typeinfo::bv;
use crate::value::Value;
use crate::vm::Vm;

/// How `UuidError` shows the variant `tag` with `fields`:
/// `None` if they are no variant of it.
pub(crate) fn error_text(tag: &str, fields: &[Value]) -> Option<String> {
    Some(match (tag, fields) {
        ("Invalid", [Value::String(why, _)]) => format!("invalid uuid: {why}"),
        _ => return None,
    })
}

/// A version 7 UUID whose timestamp is the host clock's time. The VM's
/// counter keeps the UUIDs minted within a millisecond in order.
pub(crate) fn now_v7(vm: &Vm) -> ::uuid::Uuid {
    let now = vm.runtime.io.now();
    ::uuid::Uuid::new_v7(::uuid::Timestamp::from_unix(
        &vm.runtime.uuid_v7,
        now.as_secs(),
        now.subsec_nanos(),
    ))
}

builtins! {
    // ── Generators ─────────────────────────────────────────────────────

    /// A random (version 4) UUID. Random bits come from the OS CSPRNG
    /// via the `getrandom` crate. Returned as the canonical lowercase
    /// hyphenated form.
    fn v4() -> String {
        ::uuid::Uuid::new_v4().to_string()
    }

    /// A time-ordered (version 7) UUID per RFC 9562. The first 48 bits
    /// encode a Unix millisecond timestamp, the remaining bits are
    /// random, so two v7 UUIDs minted in order compare correctly via
    /// lexicographic string comparison. Good for B-tree primary keys.
    fn v7(vm) -> String {
        now_v7(vm).to_string()
    }

    // ── Parse / validate / nil ─────────────────────────────────────────

    /// Validates and canonicalizes a UUID string ([`read`]) and returns
    /// the lowercase hyphenated canonical form on success,
    /// `Err(Invalid(why))` on malformed input.
    fn parse(s: &str) -> Value {
        match read(s) {
            Some(u) => ok(Value::string(u.hyphenated().to_string())),
            None => Value::variant(
                bv::ERR,
                [Value::variant(bv::UUID_INVALID, [Value::string(reason(s))])],
            ),
        }
    }

    /// The all-zero UUID, `"00000000-0000-0000-0000-000000000000"`.
    /// Useful as a sentinel value where a `None`-style Option(String)
    /// would be overkill.
    fn nil() -> String {
        ::uuid::Uuid::nil().hyphenated().to_string()
    }

    /// Predicate form of `parse`.
    fn is_valid(s: &str) -> bool {
        read(s).is_some()
    }
}

/// The prefix of a URN of a UUID, read in this case only.
const URN: &str = "urn:uuid:";

/// The UUID `s` is: hyphenated, simple (32 hex digits), braced
/// hyphenated or `urn:uuid:` and hyphenated; hex digits of either case.
/// The prefix in another case is refused, as it was before the uuid
/// crate began to read it (1.29): what silt reads does not move with
/// the crate.
fn read(s: &str) -> Option<::uuid::Uuid> {
    let other_case_urn = s
        .get(..URN.len())
        .is_some_and(|prefix| prefix != URN && prefix.eq_ignore_ascii_case(URN));
    match other_case_urn {
        true => None,
        false => ::uuid::Uuid::parse_str(s).ok(),
    }
}

/// Why `s`, which [`read`] refused, is no UUID, in silt's words (the
/// crate's own text moved with its versions): the first character that
/// is in no UUID, at its position counted in characters from 0 as
/// `string.slice` counts; else the shape. Inside a `urn:uuid:` prefix or
/// a pair of braces, which are read, only the UUID is looked at; the
/// prefix in another case is a wrong shape.
fn reason(s: &str) -> String {
    const SHAPE: &str = "not 32 hex digits, alone or in groups of 8-4-4-4-12 joined by `-`";
    let (skipped, inner) = match s.get(..URN.len()) {
        Some(URN) => (URN.len(), &s[URN.len()..]),
        Some(prefix) if prefix.eq_ignore_ascii_case(URN) => return SHAPE.to_string(),
        _ => match s.strip_prefix('{').and_then(|rest| rest.strip_suffix('}')) {
            Some(inner) => (1, inner),
            None => (0, s),
        },
    };
    let bad = inner
        .chars()
        .enumerate()
        .find(|(_, c)| !c.is_ascii_hexdigit() && *c != '-');
    match bad {
        Some((at, c)) => format!("invalid character at position {}: {c:?}", skipped + at),
        None => SHAPE.to_string(),
    }
}
