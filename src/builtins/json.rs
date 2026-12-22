//! The `json.*` builtin functions and the typed decoding `toml.*` shares.

use super::data::{self, Data, Format};
use super::decode::{self, Decoder, Numbers, Rules};
use super::registry::decoding::Family;
use super::typed::{self, Type, builtins};
use crate::typeinfo::FieldType;
use crate::typeinfo::bv;
use crate::value::Value;
use crate::vm::{Source, Step, Vm, VmError};

// ── JsonError helpers ────────────────────────────────────────────────
//
// Every fallible json.* call gives a `JsonError` variant in `Err(...)`,
// shown by `decode::error_text` as toml's errors are. `JsonError` variants, each with the byte offset of where it is and
// that byte's line and column (`decode::place`):
//   Syntax(message, byte_offset, line, column)
//   TypeMismatch(expected, actual, byte_offset, line, column)
//   MissingField(name, byte_offset, line, column)
//   Other(message, byte_offset, line, column)

/// Classify a `serde_json::Error` of reading `text` into one of the
/// `JsonError` variants. Syntax/Eof errors get `Syntax(msg, offset,
/// line, column)`.
/// Data and Io errors collapse to `Other` because serde_json does not
/// expose the expected/actual type pair for a category=Data error in a
/// way we can meaningfully surface; the typed decoder ([`decode`])
/// reports a value of the wrong type.
pub(crate) fn json_error_to_variant(err: &serde_json::Error, text: &[u8]) -> Value {
    use serde_json::error::Category;
    match err.classify() {
        Category::Syntax | Category::Eof => {
            let offset = syntax_offset(err, text);
            let (line, column) = decode::line_column(text, offset);
            // serde's text ends with where it stopped, as a line and a
            // column; the offset says where, once.
            let full = err.to_string();
            let place = format!(" at line {} column {}", err.line(), err.column());
            let message = full.strip_suffix(&place).unwrap_or(&full);
            // (serde says "leading" of a trailing surrogate with no
            // leading one too, and "unexpected end" of a leading one with
            // no escape after it.)
            let message = match message {
                "lone leading surrogate in hex escape" | "unexpected end of hex escape" => {
                    "a \\u escape of half a surrogate pair"
                }
                message => message,
            };
            let [offset, line, column] = decode::place(offset, line, column);
            Value::variant(
                bv::JSON_SYNTAX,
                [Value::string(message), offset, line, column],
            )
        }
        _ => {
            let [offset, line, column] = decode::NO_PLACE;
            Value::variant(
                bv::JSON_OTHER,
                [Value::string(err.to_string()), offset, line, column],
            )
        }
    }
}

/// `error`, a `JsonError` of the text after a byte order mark of `mark`
/// bytes, with a `Syntax` error's byte counted from before the mark (its
/// line and column are the same: the mark is no column).
fn after_mark(error: Value, mark: usize) -> Value {
    match &error {
        Value::Variant(v) if mark > 0 && v.is(bv::JSON_SYNTAX) => match v.fields() {
            [message, Value::Int(at), line, column] => Value::variant(
                bv::JSON_SYNTAX,
                [
                    message.clone(),
                    Value::Int(at + mark as i64),
                    line.clone(),
                    column.clone(),
                ],
            ),
            _ => error,
        },
        _ => error,
    }
}

/// Build a full `Err(JsonError)` from a `serde_json::Error` of reading
/// `text`, read after a byte order mark of `mark` bytes.
pub(crate) fn json_result_err(err: &serde_json::Error, text: &[u8], mark: usize) -> Value {
    Value::variant(
        bv::ERR,
        [after_mark(json_error_to_variant(err, text), mark)],
    )
}

/// Where in `text` the syntax error `err` is, as a 0-based byte offset
/// (as `toml.Syntax` has it): the byte serde stopped at, which it gives
/// as a line and a 1-based column of bytes in that line (column 0 is
/// the newline that ends the line before: a raw newline in a string);
/// the end of the text for one that ended too soon.
fn syntax_offset(err: &serde_json::Error, text: &[u8]) -> usize {
    if err.classify() == serde_json::error::Category::Eof {
        return text.len();
    }
    let line_start = match err.line().checked_sub(2) {
        // The line after the (line - 1)th newline.
        Some(newlines) => text
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'\n')
            .nth(newlines)
            .map_or(text.len(), |(at, _)| at + 1),
        None => 0,
    };
    let at = match err.column() {
        0 => line_start.saturating_sub(1),
        column => line_start + column - 1,
    };
    at.min(text.len())
}

/// `json`, which is made of data, with every `f64` that `json.parse` reads
/// as an `Int` held as that `i64`: that of the digits `json.stringify`
/// writes of it. Below 2^53 they are the number's own; past it they are
/// rounded (`1152921504606847000` for 2^60) and can be out of `Int`'s
/// range (-2^63), so they are read, as `json.parse` reads them.
fn whole_numbers(json: &mut serde_json::Value) {
    match json {
        serde_json::Value::Number(n) => {
            const OWN_DIGITS_BELOW: f64 = (1u64 << 53) as f64;
            if n.is_f64()
                && let Some(f) = n.as_f64().filter(|f| f.fract() == 0.0)
                && let Some(whole) = match f.abs() < OWN_DIGITS_BELOW {
                    true => Some(f as i64),
                    false => exact_int(n.to_string().as_bytes()),
                }
            {
                *n = whole.into();
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(whole_numbers),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(whole_numbers),
        _ => {}
    }
}

/// `data` as JSON: a date and a time as the text silt shows of them
/// (`2026-10-19`, `12:30:00.250000000`, `2026-10-19T12:30:00`), which
/// their decoders read back; `None` and `()` as `null`.
struct Json<'d>(&'d Data);

impl serde::Serialize for Json<'_> {
    fn serialize<S: serde::Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        use serde::ser::{Error, SerializeMap, SerializeSeq};
        match self.0 {
            Data::Null | Data::Unit => to.serialize_unit(),
            Data::Int(n) => to.serialize_i64(*n),
            Data::Float(f) => to.serialize_f64(*f),
            Data::Bool(b) => to.serialize_bool(*b),
            Data::String(s) => to.serialize_str(s),
            Data::Bytes(_) => Err(S::Error::custom(data::unsupported("Bytes"))),
            Data::Date(date) => to.collect_str(date),
            Data::Time(time) => to.collect_str(time),
            Data::DateTime(at) => {
                let (date, time) = &**at;
                to.collect_str(&format_args!("{date}T{time}"))
            }
            Data::Array(items) | Data::Tuple(items) => {
                let mut seq = to.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&Json(item))?;
                }
                seq.end()
            }
            Data::Table(members) => {
                let mut map = to.serialize_map(Some(members.len()))?;
                for (key, value) in members {
                    map.serialize_entry(key, &Json(value))?;
                }
                map.end()
            }
            Data::Json(content) => Json(content).serialize(to),
            Data::Hole(_) | Data::Keyed(_) => Err(S::Error::custom(data::UNFILLED)),
        }
    }
}

/// `data` as a `json.Value`: what `json.parse` reads of the text
/// `json.stringify` writes of it (a whole number in `Int`'s range is a
/// `json.Int`, a record an object whose keys are sorted).
pub(crate) fn json_value_of(caller: &str, data: &Data) -> Result<Value, VmError> {
    let mut json =
        serde_json::to_value(Json(data)).map_err(|e| VmError::new(format!("{caller}: {e}")))?;
    whole_numbers(&mut json);
    Ok(json_value(&json))
}

/// The `json.Value` that holds the JSON document `json`: a number an
/// `Int` where it is held as an `i64`, else a `Float`.
fn json_value(json: &serde_json::Value) -> Value {
    use serde_json::Value as J;
    match json {
        J::Null => Value::variant(bv::JSON_NULL, []),
        J::Bool(b) => Value::variant(bv::JSON_BOOL, [Value::Bool(*b)]),
        J::Number(n) => match (n.as_i64(), n.as_f64().and_then(crate::value::Float::new)) {
            (Some(n), _) => Value::variant(bv::JSON_INT, [Value::Int(n)]),
            (None, Some(f)) => Value::variant(bv::JSON_FLOAT, [Value::Float(f)]),
            // (JSON has no number that is no finite float.)
            (None, None) => Value::variant(bv::JSON_NULL, []),
        },
        J::String(s) => Value::variant(bv::JSON_STRING, [Value::string(s.as_str())]),
        J::Array(items) => Value::variant(
            bv::JSON_ARRAY,
            [Value::list(items.iter().map(json_value).collect())],
        ),
        J::Object(members) => Value::variant(
            bv::JSON_OBJECT,
            [Value::map(members.iter().map(|(key, member)| {
                (Value::string(key.as_str()), json_value(member))
            }))],
        ),
    }
}

/// `data` as the JSON text of `caller`, compact or `pretty`: an object
/// keeps its members in the order of the data (a record's fields as
/// its type declares them). `Bytes` in it, which only a postgres
/// parameter holds, has no form.
/// The text is no longer than a string may be: it is written into a
/// [`Bounded`](super::common::Bounded), which stops it there (the data
/// can hold one long string many times).
pub(crate) fn text(caller: &str, data: &Data, pretty: bool) -> Result<String, VmError> {
    let mut out = super::common::Bounded::default();
    let written = match pretty {
        true => serde_json::to_writer_pretty(&mut out, &Json(data)),
        false => serde_json::to_writer(&mut out, &Json(data)),
    };
    out.text(caller, written.err().map(|e| format!("{caller}: {e}")))
}

// ── Reading a document ──────────────────────────────────────────────

/// The numbers of the JSON text `text`, read again from their digits
/// (`decode::seed`): serde_json reads every number that is no integer
/// literal of 64 bits as an `f64`, which rounds (`9007199254740993.0`)
/// and hides a fraction or a number out of range
/// (`-9223372036854775809`); a number whose text is a whole number in
/// `Int`'s range (`1`, `1.0`, `1e3`, `9223372036854775807.0`) is an
/// `Int`. `at` is how far the numbers of the text are read: serde_json
/// gives the values in the order the text has them, so the next number
/// it gives is the next number token after `at`. `finite`: the parser
/// reads the text as [`finite_numbers`] has it, so the value of a number
/// that is no integer is read from its digits too.
#[derive(Clone, Copy)]
pub(crate) struct Numerals<'t> {
    text: &'t [u8],
    at: &'t std::cell::Cell<usize>,
    pub(crate) finite: bool,
}

impl<'t> Numerals<'t> {
    /// The numbers of the text `text`, read up to `at`.
    pub(crate) fn new(
        text: &'t [u8],
        at: &'t std::cell::Cell<usize>,
        finite: bool,
    ) -> Numerals<'t> {
        Numerals { text, at, finite }
    }

    /// Where the number read last starts: the number ends where the
    /// reading is, and is preceded by no byte of a number.
    pub(crate) fn last_start(self) -> usize {
        let text = &self.text[..self.at.get().min(self.text.len())];
        let number = |b: &u8| matches!(b, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E');
        text.len() - text.iter().rev().take_while(|b| number(b)).count()
    }

    /// The text of the next number of the document.
    pub(crate) fn next_number(self) -> &'t [u8] {
        let text = self.text;
        let mut i = self.at.get();
        let mut in_string = false;
        while let Some(&b) = text.get(i) {
            match (in_string, b) {
                (true, b'\\') => i += 1,
                (_, b'"') => in_string = !in_string,
                (false, b'-' | b'0'..=b'9') => break,
                _ => {}
            }
            i += 1;
        }
        let start = i;
        while text
            .get(i)
            .is_some_and(|b| matches!(b, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'))
        {
            i += 1;
        }
        self.at.set(i);
        &text[start..i]
    }
}

/// Whether `err`, of reading a JSON text, is serde_json's of a number
/// beyond `f64` (`1e400`, 400 digits), which it refuses as no JSON.
pub(crate) fn beyond_f64(err: &serde_json::Error) -> bool {
    err.classify() == serde_json::error::Category::Syntax
        && err.to_string().starts_with("number out of range")
}

/// The JSON text `text` with each number of it that is beyond `f64`
/// written as one of the same length that is not (`1e000` for `1e400`),
/// so that serde_json reads the document and its places stay; the
/// decoder reads the number from its digits in `text` (`Numerals`),
/// and a valid JSON number that no field can hold is a type mismatch,
/// placed where it starts. A number that is no JSON (`01`) is kept.
pub(crate) fn finite_numbers(text: &[u8]) -> Vec<u8> {
    let mut out = text.to_vec();
    let mut i = 0;
    let mut in_string = false;
    while let Some(&b) = text.get(i) {
        match (in_string, b) {
            (true, b'\\') => i += 1,
            (_, b'"') => in_string = !in_string,
            (false, b'-' | b'0'..=b'9') => {
                let start = i;
                while text
                    .get(i)
                    .is_some_and(|b| matches!(b, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'))
                {
                    i += 1;
                }
                let number = &text[start..i];
                let beyond = json_number(number)
                    && std::str::from_utf8(number)
                        .ok()
                        .and_then(|n| n.parse::<f64>().ok())
                        .is_some_and(f64::is_infinite);
                if beyond {
                    // (Such a number has five bytes at least: `1e309`.)
                    let sign = usize::from(number[0] == b'-');
                    let place = &mut out[start..i];
                    place.fill(b'0');
                    place[..sign].fill(b'-');
                    place[sign] = b'1';
                    place[sign + 1] = b'e';
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// Whether `text` is a number as JSON writes one (RFC 8259):
/// `-?(0|[1-9][0-9]*)(\.[0-9]+)?([eE][+-]?[0-9]+)?`.
fn json_number(text: &[u8]) -> bool {
    let digits = |at: usize| text[at..].iter().take_while(|b| b.is_ascii_digit()).count();
    let mut at = usize::from(text.first() == Some(&b'-'));
    match (text.get(at), digits(at)) {
        (Some(b'0'), 1) => at += 1,
        (Some(b'1'..=b'9'), n) => at += n,
        _ => return false,
    }
    if text.get(at) == Some(&b'.') {
        match digits(at + 1) {
            0 => return false,
            n => at += 1 + n,
        }
    }
    if matches!(text.get(at), Some(b'e' | b'E')) {
        at += 1;
        if matches!(text.get(at), Some(b'+' | b'-')) {
            at += 1;
        }
        match digits(at) {
            0 => return false,
            n => at += n,
        }
    }
    at == text.len()
}

/// The `Int` the JSON number `text` is, decided on its digits: `None`
/// when it has a fraction or is out of `Int`'s range.
pub(crate) fn exact_int(text: &[u8]) -> Option<i64> {
    let (negative, text) = match text.split_first() {
        Some((b'-', rest)) => (true, rest),
        _ => (false, text),
    };
    let (mantissa, exponent) = match text.iter().position(|b| matches!(b, b'e' | b'E')) {
        Some(e) => (&text[..e], &text[e + 1..]),
        None => (text, &b""[..]),
    };
    let (whole, fraction) = match mantissa.iter().position(|&b| b == b'.') {
        Some(dot) => (&mantissa[..dot], &mantissa[dot + 1..]),
        None => (mantissa, &b""[..]),
    };
    // (A text the parser broke off in, as `1e3-` of `[1e3-]`, is no
    // number: the parser's error follows.)
    let digit = |b: &u8| b.checked_sub(b'0').filter(|d| *d < 10);
    // The digits, and the power of ten they are multiplied by.
    let digits: Vec<u8> = whole
        .iter()
        .chain(fraction)
        .map(digit)
        .collect::<Option<_>>()?;
    let first = digits.iter().position(|&d| d != 0);
    let last = digits.iter().rposition(|&d| d != 0);
    let (Some(first), Some(last)) = (first, last) else {
        return Some(0);
    };
    // An exponent past what any digits make up for is out of range one
    // way or a fraction the other: kept within `i64` as such.
    let mut power: i64 = 0;
    let (sign, exponent) = match exponent.split_first() {
        Some((b'-', rest)) => (-1, rest),
        Some((b'+', rest)) => (1, rest),
        _ => (1, exponent),
    };
    for b in exponent {
        power = (power * 10 + i64::from(digit(b)?)).min(1 << 40);
    }
    let power = sign * power - fraction.len() as i64 + (digits.len() - 1 - last) as i64;
    let significant = &digits[first..=last];
    if power < 0 || significant.len() as i64 + power > 19 {
        return None;
    }
    let mut n: i128 = 0;
    for &d in significant {
        n = n * 10 + i128::from(d);
    }
    n *= 10i128.pow(power as u32);
    i64::try_from(if negative { -n } else { n }).ok()
}

// ── Decoding a document ─────────────────────────────────────────────

/// How a JSON document decodes: a number is an `Int` by its value (a
/// whole number in range, read from its digits), a date and a time are
/// strings, and a `json.Value` is decoded.
pub(crate) const RULES: Rules = Rules {
    caller: "json.parse",
    table: "object",
    variant: "String or object",
    numbers: Numbers::Values,
    family: Family::Json,
    errors: [
        bv::JSON_TYPE_MISMATCH,
        bv::JSON_MISSING_FIELD,
        bv::JSON_OTHER,
    ],
    offsets: true,
    unknown: None,
    from_impl: decode::at_part,
};

/// The value of the field type `expected` that the JSON text `text` is,
/// for a decoder of a format that holds JSON documents (postgres's
/// `json` and `jsonb` columns), read by `r`, its parts of a type with
/// a written `json.Decode` impl as `parts` says. An `Err` is how the
/// `JsonError` of why there is none is shown: the outer one where silt
/// reads no document in the text (half a surrogate pair, more levels
/// than it reads), before any part is an impl's.
#[cfg(feature = "postgres")]
pub(crate) fn decode_field(
    r: &decode::Reader,
    text: &[u8],
    expected: &FieldType,
    parts: &decode::seed::Parts,
) -> Result<Result<Value, std::string::String>, std::string::String> {
    let decoded = decode::seed::json_text(r, expected, text, &decode::NO_KEYS, parts)
        .map_err(|e| message(&json_error_to_variant(&e, text)))?;
    let decoded = located(decoded, text, 0);
    Ok(decoded.map_err(|e| message(&e.variant(&RULES))))
}

/// How the `JsonError` `error` is shown.
#[cfg(feature = "postgres")]
pub(crate) fn message(error: &Value) -> std::string::String {
    let text = match error {
        Value::Variant(why) => decode::error_text("json", why.name(), why.fields()),
        _ => None,
    };
    text.unwrap_or_else(|| error.to_string())
}

/// `json.decode(value, ty)`, and `T.decode(value)` of a type with no
/// written `json.Decode` impl.
pub(crate) fn decode_value(vm: &mut Vm, value: &Value, ty: Type) -> Result<Step, VmError> {
    // A `json.Value` holds only what JSON has a form for, so the one way
    // to fail here is a value nested past the limit: an `Err`, as
    // `json.parse` gives one for a document nested too deep.
    let expected = decode::target(&DECODE, ty)?.element();
    let read = |r: &decode::Reader, expected: &FieldType, parts: &decode::seed::Parts| {
        decode::seed::json_value(r, expected, value, parts)
            .map_err(|m| decode::other_err(&RULES, m))
    };
    let source = || -> Box<dyn Source> { Box::new(Read(value.clone())) };
    vm.decode_read("json.decode", &RULES, expected, read, source)
}

/// A `json.Value` decoded, read again.
struct Read(Value);

impl Source for Read {
    fn read(
        &self,
        r: &decode::Reader,
        expected: &FieldType,
        parts: &decode::seed::Parts,
    ) -> Result<decode::seed::Outcome, Value> {
        decode::seed::json_value(r, expected, &self.0, parts)
            .map_err(|m| decode::other_err(&RULES, m))
    }
}

/// `outcome` of decoding the JSON text `text`, read after `mark` bytes
/// (a byte order mark), its error with the byte offset of its value.
fn located(mut outcome: decode::seed::Outcome, text: &[u8], mark: usize) -> decode::seed::Outcome {
    if let Err(e) = &mut outcome {
        // (JSON refuses no key: every error is about a value.)
        e.locate(|path, _| offset_at(text, path));
        e.count_lines(text);
        e.shift(mark);
    }
    outcome
}

/// The byte offset in the JSON text `text`, a document, of the value
/// at `path` (of a key written twice, the last, which the decoder
/// reads): as far as the path leads in the text.
pub(crate) fn offset_at(text: &[u8], path: &[decode::Seg]) -> usize {
    let space = |mut at: usize| {
        while text.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        at
    };
    // Past the string that starts at `at`.
    let string_end = |mut at: usize| {
        at += 1;
        while let Some(b) = text.get(at) {
            match b {
                b'\\' => at += 2,
                b'"' => return at + 1,
                _ => at += 1,
            }
        }
        text.len()
    };
    // Past the value that starts at `at`.
    let value_end = |mut at: usize| {
        let mut depth = 0usize;
        while let Some(b) = text.get(at) {
            match b {
                b'"' => {
                    at = string_end(at);
                    if depth == 0 {
                        return at;
                    }
                    continue;
                }
                b'{' | b'[' => depth += 1,
                b'}' | b']' if depth > 0 => {
                    depth -= 1;
                    if depth == 0 {
                        return at + 1;
                    }
                }
                b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r' if depth == 0 => return at,
                _ => {}
            }
            at += 1;
        }
        text.len()
    };
    let mut at = space(0);
    for seg in path {
        let found = match (text.get(at), seg) {
            (Some(b'{'), decode::Seg::Key(key)) => {
                let mut found = None;
                let mut next = space(at + 1);
                while text.get(next) == Some(&b'"') {
                    let end = string_end(next);
                    let name: Option<std::string::String> =
                        serde_json::from_slice(&text[next..end]).ok();
                    next = space(end);
                    if text.get(next) != Some(&b':') {
                        break;
                    }
                    next = space(next + 1);
                    if name.as_deref() == Some(key.as_str()) {
                        found = Some(next);
                    }
                    next = space(value_end(next));
                    match text.get(next) {
                        Some(b',') => next = space(next + 1),
                        _ => break,
                    }
                }
                found
            }
            (Some(b'['), decode::Seg::Index(index)) => {
                let mut next = space(at + 1);
                let mut found = None;
                for k in 0.. {
                    if matches!(text.get(next), None | Some(b']')) {
                        break;
                    }
                    if k == *index {
                        found = Some(next);
                        break;
                    }
                    next = space(value_end(next));
                    match text.get(next) {
                        Some(b',') => next = space(next + 1),
                        _ => break,
                    }
                }
                found
            }
            _ => None,
        };
        match found {
            Some(found) => at = found,
            None => break,
        }
    }
    at
}

/// A JSON text read again, read after a byte order mark of so many
/// bytes, each field from the key the keys give it.
struct Text(Box<[u8]>, usize, decode::Keys);

impl Source for Text {
    fn read(
        &self,
        r: &decode::Reader,
        expected: &FieldType,
        parts: &decode::seed::Parts,
    ) -> Result<decode::seed::Outcome, Value> {
        decode::seed::json_text(r, expected, &self.0, &self.2, parts)
            .map(|outcome| located(outcome, &self.0, self.1))
            .map_err(|e| json_result_err(&e, &self.0, self.1))
    }
}

// ── The functions ───────────────────────────────────────────────────

/// The JSON text `caller` writes of `value`, compact or `pretty`.
fn written_text(
    vm: &mut Vm,
    caller: &'static str,
    value: &Value,
    pretty: bool,
) -> Result<Step, VmError> {
    vm.encode(caller, Format::Json, value, move |_, data| {
        let text = text(caller, &data?, pretty)?;
        Ok(Step::Done(Value::string(text)))
    })
}

static DECODE: Decoder = Decoder::new("json.decode");
static PARSE: Decoder = Decoder::new("json.parse");
static PARSE_WITH: Decoder = Decoder::new("json.parse_with");

/// The JSON text `s` decoded into a value of the type `ty` by `decoder`,
/// each field from the key `keys` gives it (of `json.parse_with`), else
/// from the key of its own name. One byte order mark before the document
/// is dropped, as toml and csv drop it; a syntax error's byte is still
/// counted in `s`.
fn parse_text(
    vm: &mut Vm,
    decoder: &'static Decoder,
    s: &str,
    keys: Option<&crate::value::Map>,
    ty: Type,
) -> Result<Step, VmError> {
    let mark = match s.starts_with('\u{feff}') {
        true => '\u{feff}'.len_utf8(),
        false => 0,
    };
    let text = &s.as_bytes()[mark..];
    let expected = decode::target(decoder, ty)?.element();
    let keys = match keys {
        Some(keys) => {
            let table = vm.decoding_table();
            let written = |id, args: &dyn crate::typeinfo::Arguments| table.decoded(id, args);
            decode::Keys::of(&vm.runtime, decoder.name, &expected, keys, &written)?
        }
        None => decode::Keys::default(),
    };
    let read = |r: &decode::Reader, expected: &FieldType, parts: &decode::seed::Parts| {
        decode::seed::json_text(r, expected, text, &keys, parts)
            .map(|outcome| located(outcome, text, mark))
            .map_err(|e| json_result_err(&e, text, mark))
    };
    let source = || -> Box<dyn Source> { Box::new(Text(text.into(), mark, keys.clone())) };
    vm.decode_read("json.decode", &RULES, expected, read, source)
}

builtins! {
    fn decode(vm, value: &Value, ty: Type) -> Result<Step, VmError> {
        decode_value(vm, value, ty)
    }

    fn parse(vm, s: &str, ty: Type) -> Result<Step, VmError> {
        parse_text(vm, &PARSE, s, None, ty)
    }

    // As `parse`, each field the map names (by its path of fields,
    // `a.b`) read from the key the map gives for it.
    fn parse_with(vm, s: &str, keys: typed::Map, ty: Type) -> Result<Step, VmError> {
        parse_text(vm, &PARSE_WITH, s, Some(keys), ty)
    }

    // (A part of a type with a written `json.Encode` impl is written
    // as the impl says, which is the program's code: a step.)
    fn encode(vm, value: &Value) -> Result<Step, VmError> {
        vm.encode_json("json.encode", value)
    }

    fn stringify(vm, value: &Value) -> Result<Step, VmError> {
        written_text(vm, "json.stringify", value, false)
    }

    fn pretty(vm, value: &Value) -> Result<Step, VmError> {
        written_text(vm, "json.pretty", value, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins::data::MAX_ENCODE_DEPTH;

    /// The offset of a value is where it starts, of a key written twice
    /// the last one's; of a path that leads out of the text, as far as
    /// it leads.
    #[test]
    fn a_value_is_found_where_it_starts() {
        use decode::Seg::{Index, Key};
        let key = |k: &str| Key(k.to_string());
        let text = br#" {"a": 1, "s": "x\"}", "o": {"b": [true, {"c": null}]}, "a": [2]} "#;
        let at = |path: &[decode::Seg]| offset_at(text, path);
        let find = |s: &str| {
            (text.windows(s.len()))
                .position(|w| w == s.as_bytes())
                .unwrap_or(0)
        };
        assert_eq!(at(&[]), 1);
        assert_eq!(at(&[key("a")]), find("[2]"));
        assert_eq!(at(&[key("s")]), find("\"x"));
        assert_eq!(at(&[key("o"), key("b"), Index(1), key("c")]), find("null"));
        assert_eq!(at(&[key("o"), key("b"), Index(5)]), find("[true"));
        assert_eq!(at(&[key("none")]), 1);
    }

    /// A whole `Float` below 2^53 is cast, one past it is read from its
    /// digits: on both sides of the border the cast and the digits are one
    /// number, so where the border is cannot be seen.
    #[test]
    fn a_whole_float_is_the_int_of_its_digits_on_both_sides_of_the_cast() {
        let border = 2f64.powi(53);
        for f in [0.0, 1.0, 1e15, border - 1.0, border, border + 2.0] {
            for f in [f, -f] {
                let mut json = serde_json::Value::from(f);
                let digits = exact_int(json.to_string().as_bytes());
                assert_eq!(digits, Some(f as i64), "{f}");
                whole_numbers(&mut json);
                assert_eq!(json, serde_json::Value::from(f as i64), "{f}");
            }
        }
        // Further out the digits are rounded, and count.
        let mut json = serde_json::Value::from(2f64.powi(60));
        whole_numbers(&mut json);
        assert_eq!(json, serde_json::Value::from(1152921504606847000i64));
    }

    use crate::builtins::decode::shown;
    use crate::typeinfo::{FieldType, TypeInfo};

    /// A field whose type holds `Bytes` has no decoder, whatever the
    /// document holds there: an empty list, a `null` for an `Option`,
    /// a list of numbers, or nothing (an `Option` whose key is left
    /// out).
    #[test]
    fn a_field_that_holds_bytes_is_never_decoded() {
        use crate::defs::{DefId, TypeId};
        let vm = crate::vm::Vm::new(crate::vm::HostIo::process());
        for (k, (field, text)) in [
            (FieldType::List(Box::new(FieldType::Bytes)), r#"{"b": []}"#),
            (FieldType::List(Box::new(FieldType::Bytes)), r#"{"b": [1]}"#),
            (
                FieldType::Option(Box::new(FieldType::Bytes)),
                r#"{"b": null}"#,
            ),
            (FieldType::Option(Box::new(FieldType::Bytes)), r#"{}"#),
            (
                FieldType::Tuple(vec![FieldType::Int, FieldType::Bytes]),
                r#"{"b": [1, 2]}"#,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let shown = shown(&vm.runtime, &field);
            let fields = vec![("b".to_string(), field)];
            // (An id of its own: a runtime decides a type's decoder once.)
            let ty = TypeInfo::new_record(TypeId(DefId(9000 + k as u32)), "B", fields.clone());
            // As json.parse decodes it: the type is refused before the
            // document (`text`) is read.
            let target = decode::Target::Record(&ty);
            let decoded = decode::refused(&decode::Reader::new(&vm.runtime), &RULES, &target)
                .unwrap_or_else(|| panic!("{text} is read"));
            assert_eq!(
                decoded.to_string(),
                format!(
                    "Err(cannot decode `B`: field `b` has type `{shown}`, and `Bytes` has no decoder)"
                ),
                "{text}"
            );
        }
    }

    /// The deepest value the encoder writes, of the shape that makes
    /// the deepest document (a list in a variant: three levels of the
    /// document for two of the value), is written on a stack of 16 MiB,
    /// the least a thread that runs silt code has
    /// (`scheduler::WORKER_STACK_BYTES` where pointers have 32 bits),
    /// in a debug build too, where it takes some 5 MiB; and a value
    /// one level deeper is refused.
    #[test]
    fn the_deepest_value_is_written_on_the_smallest_stack() {
        let (text, pretty, refused) = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(|| {
                let nested = |levels: usize| {
                    (0..levels / 2).fold(Value::Int(1), |inner, _| {
                        Value::variant(bv::OK, [Value::list(vec![inner])])
                    })
                };
                let deepest = nested(MAX_ENCODE_DEPTH);
                let json = data::data("json.stringify", Format::Json, &deepest).expect("data");
                let compact = text("json.stringify", &json, false).expect("written");
                let pretty = text("json.pretty", &json, true).expect("written");
                drop(json);
                let too_deep = nested(MAX_ENCODE_DEPTH + 2);
                let refused = data::data("json.pretty", Format::Json, &too_deep).unwrap_err();
                (compact, pretty, refused.message)
            })
            .expect("a thread")
            .join()
            .expect("the thread ends");
        assert!(text.starts_with(r#"{"fields":[[{"fields":[[{"#));
        assert!(text.contains(r#"{"fields":[[1]],"variant":"Ok"}"#));
        assert_eq!(text.len(), MAX_ENCODE_DEPTH / 2 * 30 + 1);
        assert!(pretty.len() > text.len());
        assert_eq!(
            refused,
            format!("json.pretty: the value is nested more than {MAX_ENCODE_DEPTH} levels deep")
        );
    }
}
