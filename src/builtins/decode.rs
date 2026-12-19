//! The one typed decoder of a document: json's, toml's, and a postgres
//! `json` or `jsonb` cell's (through json's rules). What a value of a
//! document is called in an error, the path that ends each error, the
//! text of a date and a time, and how a record type is looked up are
//! decided here for every format.

use std::sync::{Arc, OnceLock};

use chrono::{NaiveDate, NaiveDateTime, NaiveTime};

use super::registry::decoding::{
    Family, Lack, OPTION_IN_OPTION, ROW_TYPE_HELP, Shortens, Unfilled, shown_short,
};
use super::registry::registry;
use super::time::{LEAP_SECOND, is_leap_second, leap_datetime_message, out_of_range};
use super::typed::Type;
use crate::defs::TypeId;
use crate::typeinfo::{
    Arguments, BuiltinVariant, FieldType, Fitted, Shape, Shaped, TypeInfo, bv, ty,
};
use crate::value::Value;
use crate::vm::{Runtime, VmError};

pub(crate) mod seed;

/// Where in a document a decoder is: the path that the error of a value
/// there ends with (`inner.a`, `xs[1]`, `[2]`, `m["a b"]`). A key is
/// written bare when it is made of letters, digits, `_` and `-`, else as
/// a JSON string in brackets; the element of an array by its index.
#[derive(Clone, Copy)]
pub(crate) enum At<'a> {
    /// The document itself.
    Top,
    /// The value of a key (a field of a record, a key of a map) of an
    /// object.
    Key(&'a At<'a>, &'a str),
    /// An element of an array.
    Index(&'a At<'a>, usize),
}

impl<'a> At<'a> {
    /// The value of `key` here.
    pub(crate) fn key(&'a self, key: &'a str) -> At<'a> {
        At::Key(self, key)
    }

    /// The element `index` here.
    pub(crate) fn index(&'a self, index: usize) -> At<'a> {
        At::Index(self, index)
    }

    /// The keys and indexes from the document to here.
    pub(crate) fn path(&self) -> Vec<Seg> {
        let mut path = Vec::new();
        let mut here = self;
        loop {
            match here {
                At::Top => break,
                At::Key(up, key) => {
                    path.push(Seg::Key(key.to_string()));
                    here = up;
                }
                At::Index(up, index) => {
                    path.push(Seg::Index(*index));
                    here = up;
                }
            }
        }
        path.reverse();
        path
    }

    /// What a message about the value here ends with: ` at <path>`, or
    /// nothing for the document itself.
    pub(crate) fn suffix(&self) -> std::string::String {
        match self {
            At::Top => std::string::String::new(),
            _ => format!(" at {self}"),
        }
    }
}

/// A step of a path into a document: the value of a key, or an
/// element of an array.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Seg {
    Key(std::string::String),
    Index(usize),
}

/// Where in a document a decoder's error is: the path of the value it
/// is about (of a missing field, the table it is missing from), and the
/// byte offset of that value in the text, once the reader of a text has
/// found it there ([`Error::locate`]; 0 until then, and for a
/// `json.Value`, which has no text), with its line and column
/// ([`Error::count_lines`]; 0 where it has no place in a text).
#[derive(Clone, Debug, Default)]
pub(crate) struct Where {
    pub(crate) path: Vec<Seg>,
    pub(crate) offset: usize,
    /// The 1-based line and character column of `offset`.
    pub(crate) line: usize,
    pub(crate) column: usize,
    /// Whether the error is about the key at the end of the path, not
    /// its value: a key no field names is found where the key is.
    pub(crate) key: bool,
    /// The offset of the value when the reader knew it as it read
    /// ([`Error::at_offset`]): of a key written twice, a value the path
    /// would not find (it finds the last).
    pub(crate) exact: Option<usize>,
}

impl Where {
    /// The value `at` a path, not found in a text yet.
    pub(crate) fn of(at: &At) -> Where {
        Where {
            path: at.path(),
            offset: 0,
            line: 0,
            column: 0,
            key: false,
            exact: None,
        }
    }

    /// The key at the end of the path `at`, not found in a text yet.
    pub(crate) fn key(at: &At) -> Where {
        Where {
            key: true,
            ..Where::of(at)
        }
    }
}

impl std::fmt::Display for At<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            At::Top => Ok(()),
            At::Key(up, key) => {
                let bare = !key.is_empty()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                match (bare, up) {
                    (true, At::Top) => f.write_str(key),
                    (true, _) => write!(f, "{up}.{key}"),
                    (false, _) => write!(f, "{up}[{}]", serde_json::Value::from(*key)),
                }
            }
            At::Index(up, index) => write!(f, "{up}[{index}]"),
        }
    }
}

// ── Dates and times ─────────────────────────────────────────────────

/// `s`, the text of a date or a datetime, as chrono reads it: a year of
/// five or more digits, which silt writes without a sign
/// (`12026-01-01`), takes the `+` that chrono's `%Y` wants of one. A
/// year padded with zeros (`02026`) is no text silt writes, and stays
/// refused.
fn signed_year(s: &str) -> std::borrow::Cow<'_, str> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    match digits > 4 && !s.starts_with('0') && s.as_bytes().get(digits) == Some(&b'-') {
        true => format!("+{s}").into(),
        false => s.into(),
    }
}

/// The date that the text `s` of a document writes: `YYYY-MM-DD`, the
/// year with more digits or a sign where it has them, as silt shows it
/// (`12026-01-01`, `-001-01-01`).
pub(crate) fn parse_date(s: &str) -> Result<NaiveDate, chrono::ParseError> {
    NaiveDate::parse_from_str(&signed_year(s), DATE)
}

/// How a document writes a date, a time of day (with seconds or without)
/// and a date and time (with an offset or without).
const DATE: &str = "%Y-%m-%d";
const TIME: &str = "%H:%M:%S%.f";
const TIME_MINUTES: &str = "%H:%M";
const DATETIME_OFFSET: [&str; 2] = ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%d %H:%M:%S%.f%z"];
const DATETIME: [&str; 3] = [
    "%Y-%m-%dT%H:%M:%S%.f",
    "%Y-%m-%d %H:%M:%S%.f",
    "%Y-%m-%dT%H:%M",
];

/// Why the text of a time of day is none: it is not written as one
/// (`Shape`, in chrono's words), or it is and its fields make none
/// (`Value`: an hour 25, a leap second).
#[derive(Debug, PartialEq)]
pub(crate) enum Unread {
    Shape(std::string::String),
    Value(std::string::String),
}

/// The Url a decoder reads from the string `text`, or the message of
/// its error: a text that is no URL, or a URL longer than a string may
/// be (its normal form escapes what it holds: `é` is six bytes).
pub(crate) fn decoded_url(text: &str) -> Result<crate::url::Url, std::string::String> {
    let url = crate::url::parse(text).map_err(invalid_url_message)?;
    let len = url.as_str().len();
    match len > crate::value::MAX_TEXT_LEN {
        true => Err(format!(
            "invalid url.Url: longer than a string may be ({len} bytes > {} limit)",
            crate::value::MAX_TEXT_LEN
        )),
        false => Ok(url),
    }
}

/// The message of a decoder's error for a string that is no URL: what is
/// wrong and where, without the text, which may hold a password.
fn invalid_url_message(why: crate::url::UrlError) -> std::string::String {
    match why {
        crate::url::UrlError::Invalid(what, at) => {
            format!("invalid url.Url: {what} (character {at})")
        }
        crate::url::UrlError::InvalidPart(what) => format!("invalid url.Url: {what}"),
    }
}

/// The message of a decoder's error for `s`, the string of a date that
/// is none, `why`: how a date is written, for a text that is not
/// written so; else the field that is out of its range.
fn invalid_date_message(s: &str, why: chrono::ParseError) -> std::string::String {
    let range = match date_written(s) == Some("") {
        true => out_of_range(&signed_year(s), DATE, "date", why),
        false => None,
    };
    match range {
        Some(range) => format!("invalid date '{s}': {range}"),
        None => format!("invalid date '{s}' (expected YYYY-MM-DD): {why}"),
    }
}

/// The message of a decoder's error for `s`, the string of a time of
/// day that is none, `why`.
fn invalid_time_message(s: &str, why: &Unread) -> std::string::String {
    match why {
        Unread::Shape(why) => format!("invalid time '{s}' (expected HH:MM:SS): {why}"),
        Unread::Value(why) => format!("invalid time '{s}': {why}"),
    }
}

/// The time of day that the text `s` of a document writes: `HH:MM:SS`,
/// with a fraction of a second up to nanoseconds (`13:14:15.25`), or
/// `HH:MM`. Else why it is none: a second 60 is a leap second, which is
/// refused.
/// Why the TOML date or time literal `s` is no day or time of the
/// calendar (`1979-13-01`), if a date, a time and a datetime alike
/// refuse it: as the reading of its form says it.
pub(crate) fn none_literal(s: &str) -> Option<std::string::String> {
    let (date, time, datetime) = (parse_date(s), parse_time(s), parse_datetime(s));
    Some(match (s.contains('-'), s.contains(':')) {
        _ if date.is_ok() || time.is_ok() || datetime.is_ok() => return None,
        (true, true) => datetime.err()?,
        (true, false) => invalid_date_message(s, date.err()?),
        (false, _) => invalid_time_message(s, &time.err()?),
    })
}

pub(crate) fn parse_time(s: &str) -> Result<NaiveTime, Unread> {
    let t = NaiveTime::parse_from_str(s, TIME).or_else(|full| {
        NaiveTime::parse_from_str(s, TIME_MINUTES).map_err(|short| {
            let range = [(TIME, full), (TIME_MINUTES, short)]
                .into_iter()
                .find_map(|(pattern, err)| out_of_range(s, pattern, "time", err));
            match range.filter(|_| time_written(s) == Some("")) {
                Some(range) => Unread::Value(range),
                None => Unread::Shape(short.to_string()),
            }
        })
    })?;
    match is_leap_second(t) {
        true => Err(Unread::Value(LEAP_SECOND.into())),
        false => Ok(t),
    }
}

/// The date and time that the text `s` of a document writes, in UTC
/// where it has an offset: RFC 3339, the same with a space for the `T`,
/// or without an offset; seconds with a fraction up to nanoseconds, or
/// no seconds (`2024-03-09T07:30`); the year as in [`parse_date`]. Else
/// the message of the decoder's error: a second 60 is a leap second,
/// which is refused, and a text written so whose field is out of its
/// range says which.
pub(crate) fn parse_datetime(s: &str) -> Result<NaiveDateTime, std::string::String> {
    let signed = signed_year(s);
    let read = &*signed;
    let offset = DATETIME_OFFSET.into_iter();
    let naive = DATETIME.into_iter();
    let dt = chrono::DateTime::parse_from_rfc3339(read)
        .ok()
        .into_iter()
        .chain(offset.filter_map(|f| chrono::DateTime::parse_from_str(read, f).ok()))
        .map(|dt| dt.naive_utc())
        .chain(naive.filter_map(|f| NaiveDateTime::parse_from_str(read, f).ok()))
        .next();
    match dt {
        Some(dt) if is_leap_second(dt.time()) => Err(leap_datetime_message(s)),
        Some(dt) => Ok(dt),
        None => Err(match datetime_out_of_range(s, read) {
            Some(range) => format!("invalid datetime '{s}': {range}"),
            None => format!("invalid datetime '{s}'"),
        }),
    }
}

/// Why `s` (`read` with its year signed as [`parse_date`] reads it),
/// written as a date and time with or without an offset, is none: the
/// field out of its range. `None` for a text not written so. An offset
/// `Z` is read as `+00:00`, which chrono's `%z` reads.
fn datetime_out_of_range(s: &str, read: &str) -> Option<std::string::String> {
    if datetime_written(s) != Some("") {
        return None;
    }
    let zulu = match read.strip_suffix(['Z', 'z']) {
        Some(before) => format!("{before}+00:00"),
        None => read.to_string(),
    };
    let offset = DATETIME_OFFSET.into_iter().filter_map(|pattern| {
        let err = chrono::DateTime::parse_from_str(&zulu, pattern).err()?;
        Some((pattern, err, &*zulu))
    });
    let naive = DATETIME.into_iter().filter_map(|pattern| {
        let err = NaiveDateTime::parse_from_str(read, pattern).err()?;
        Some((pattern, err, read))
    });
    naive
        .chain(offset)
        .find_map(|(pattern, err, text)| out_of_range(text, pattern, "datetime", err))
}

/// The text after a run of `min` to `max` ASCII digits at the start of
/// `s`, if it starts with one.
fn after_digits(s: &str, min: usize, max: usize) -> Option<&str> {
    let n = s.bytes().take_while(u8::is_ascii_digit).count();
    (min..=max).contains(&n).then(|| &s[n..])
}

/// What follows a date at the start of `s` written as a document writes
/// one, whatever its fields hold: a year of 4 or more digits, or of any
/// number after a sign, `-`, a month of 1 or 2 digits, `-`, a day of 1
/// or 2. `None` if `s` starts with none: a text a message then says how
/// a date is written for.
fn date_written(s: &str) -> Option<&str> {
    let (fewest, s) = match s.strip_prefix(['+', '-']) {
        Some(unsigned) => (1, unsigned),
        None => (4, s),
    };
    let s = after_digits(s, fewest, usize::MAX)?;
    let s = after_digits(s.strip_prefix('-')?, 1, 2)?;
    after_digits(s.strip_prefix('-')?, 1, 2)
}

/// What follows a time of day at the start of `s` written as a document
/// writes one: hours and minutes of 1 or 2 digits each, then seconds, with
/// a fraction, or none. `None` if `s` starts with none.
fn time_written(s: &str) -> Option<&str> {
    let s = after_digits(s, 1, 2)?;
    let s = after_digits(s.strip_prefix(':')?, 1, 2)?;
    let Some(seconds) = s.strip_prefix(':') else {
        return Some(s);
    };
    let s = after_digits(seconds, 1, 2)?;
    match s.strip_prefix('.') {
        Some(fraction) => after_digits(fraction, 1, usize::MAX),
        None => Some(s),
    }
}

/// What follows a date and time at the start of `s` written as a
/// document writes one: a date, `T` or a space, a time of day, and an
/// offset (`Z`, `+hh:mm`, `+hhmm`) or none. `None` if `s` starts
/// with none.
fn datetime_written(s: &str) -> Option<&str> {
    let s = date_written(s)?.strip_prefix(['T', 't', ' '])?;
    let s = time_written(s)?;
    if let Some(after) = s.strip_prefix(['Z', 'z']) {
        return Some(after);
    }
    let Some(offset) = s.strip_prefix(['+', '-']) else {
        return Some(s);
    };
    match after_digits(offset, 4, 4) {
        Some(after) => Some(after),
        None => after_digits(after_digits(offset, 2, 2)?.strip_prefix(':')?, 2, 2),
    }
}

// ── Record types ────────────────────────────────────────────────────

/// The record type `ty` a decoder builds, with its fields. `caller` is
/// the builtin on whose behalf the type is looked up (`json.parse`,
/// `toml.parse_list`, ...); it starts the error message. A builtin
/// record type (`Date`) has no decoder as a record, but for `Instant` and
/// `Duration`, which are read back as the records they are written as.
pub(crate) fn decodable_record<'t>(
    caller: &str,
    ty: &'t TypeInfo,
) -> Result<&'t [(std::string::String, FieldType)], VmError> {
    match &ty.shape {
        Shape::Record(fields)
            if !ty.is_builtin() || [ty::INSTANT, ty::DURATION].contains(&ty.id) =>
        {
            Ok(fields)
        }
        _ => Err(VmError::new(format!(
            "{caller}: unknown record type '{}'",
            ty.name
        ))),
    }
}

/// Whether `ty` is an enum type a decoder builds: one of the program's
/// (a builtin enum, such as `Weekday`, has no decoder).
pub(crate) fn decodable_enum(ty: &TypeInfo) -> bool {
    matches!(ty.shape, Shape::Enum(_)) && !ty.is_builtin()
}

/// `field_type` as silt writes it, a record or an enum type by its name.
pub(crate) fn shown(rt: &Runtime, field_type: &FieldType) -> std::string::String {
    field_type.shown(&|id| type_name(rt, id))
}

/// The name of the record or enum type `id` in a decoder's message: a
/// builtin one with its module, `time.Instant`, as the checker writes it,
/// so no type of the program is taken for it.
fn type_name(rt: &Runtime, id: TypeId) -> std::string::String {
    let builtin = crate::defs::builtin_types().get(id.0.0 as usize);
    match (rt.type_info(id), builtin) {
        (Some(info), Some((name, Some(module)))) if info.is_builtin() => format!("{module}.{name}"),
        (info, _) => info.map_or_else(Default::default, |info| info.name.clone()),
    }
}

/// A field type as a run-time error past a decoder's limit writes it
/// short: a record or an enum type by its name.
impl Shortens for Runtime {
    type Type = FieldType;
    /// A list (0), an option (1), or the type `id` at one argument (2).
    type Wrapper = (u8, TypeId);

    fn wrapper<'t>(&self, ty: &'t FieldType) -> Option<((u8, TypeId), &'t FieldType)> {
        match ty {
            FieldType::List(t) => Some(((0, TypeId(crate::defs::DefId(0))), t)),
            FieldType::Option(t) => Some(((1, TypeId(crate::defs::DefId(0))), t)),
            FieldType::Applied(id, args) if args.len() == 1 => Some(((2, *id), &args[0])),
            _ => None,
        }
    }

    fn name(&self, &(kind, id): &(u8, TypeId)) -> std::string::String {
        match kind {
            0 => "List".into(),
            1 => "Option".into(),
            _ => type_name(self, id),
        }
    }

    fn parts<'t>(
        &self,
        ty: &'t FieldType,
    ) -> Result<(std::string::String, Vec<&'t FieldType>), std::string::String> {
        Ok(match ty {
            FieldType::Map(t) => ("Map(String, ".into(), vec![&**t]),
            FieldType::KeyedMap(_, t) => ("Map(_, ".into(), vec![&**t]),
            FieldType::Tuple(ts) => ("(".into(), ts.iter().collect()),
            FieldType::Applied(id, ts) => {
                (format!("{}(", self.name(&(2, *id))), ts.iter().collect())
            }
            leaf => return Err(shown(self, leaf)),
        })
    }
}

/// The path of record fields from the top of a document to a part: what
/// a key of the map of `json.parse_with` and `toml.parse_with` names
/// (`package.default_features`). A list, an option, a map, a tuple or a
/// variant on the way adds nothing to it: a field of the records of
/// `deps: List(Dep)` is `deps.name`.
#[derive(Clone, Copy)]
pub(crate) enum FieldPath<'a> {
    /// The document itself.
    Top,
    /// The field of a record here, of the record type at its arguments
    /// given.
    Field(&'a FieldPath<'a>, &'a str, Record<'a>),
}

/// A record type at its type arguments, as the map's rules tell two
/// apart.
pub(crate) type Record<'a> = (TypeId, &'a [FieldType]);

impl<'a> FieldPath<'a> {
    /// The field `name` of a record of type `record` here.
    pub(crate) fn field(&'a self, name: &'a str, record: Record<'a>) -> FieldPath<'a> {
        FieldPath::Field(self, name, record)
    }
}

/// The key of the document each field is read from, by the path of the
/// field: the map `json.parse_with` and `toml.parse_with` are given. A
/// field the map does not name is read from the key of its own name.
/// With the builtin it was given to, which a fault of the map names.
#[derive(Clone, Default)]
pub(crate) struct Keys(
    std::collections::BTreeMap<std::string::String, std::string::String>,
    std::string::String,
);

/// How many ways of reading a record type the check of a map looks at
/// before it leaves the rest to the reading ([`Keys::of`]).
const MAP_CHECK_PLACES: usize = 2_000;

/// The keys of `json.parse` and `toml.parse`: each field its own name.
pub(crate) static NO_KEYS: Keys = Keys(
    std::collections::BTreeMap::new(),
    std::string::String::new(),
);

impl Keys {
    /// The key the field `name` of a record of type `here` at `path`
    /// is read from: the entry [`Keys::entry`] finds, else its own name.
    pub(crate) fn key<'k>(&'k self, path: &FieldPath, here: Record, name: &'k str) -> &'k str {
        if self.0.is_empty() {
            return name;
        }
        let mut chain = Vec::new();
        let mut at = path;
        while let FieldPath::Field(up, field, record) = at {
            chain.push((*field, *record));
            at = up;
        }
        chain.reverse();
        self.entry(&chain, here, name).unwrap_or(name)
    }

    /// The entry for the field `name` of a record of type `here` that
    /// the fields `chain` lead to from the top (each with the record it
    /// is a field of): the entry of its own path; else the longest entry
    /// whose path the field's comes to when the stretches of it that lead
    /// from a record type back to the same type are left out. So an
    /// entry holds at every depth below its path where a type comes again
    /// inside itself: `label` of `type Node { label: String, kids:
    /// List(Node) }` at `kids.kids.label`, and `val.id` of `type Tree {
    /// val: User, kids: List(Tree) }` at `kids.val.id`, where the
    /// record above `val` is the one that comes again.
    fn entry<'k>(&'k self, chain: &[(&str, Record)], here: Record, name: &str) -> Option<&'k str> {
        let own: Vec<&str> = chain
            .iter()
            .map(|(field, _)| *field)
            .chain([name])
            .collect();
        if let Some(key) = self.0.get(&own.join(".")) {
            return Some(key);
        }
        // Position `p` is the record the first `p` fields lead to.
        let n = chain.len();
        let record = |p: usize| chain.get(p).map_or(here, |(_, record)| *record);
        // From a position, on to every later one of the same type.
        let close = |reach: &mut [bool]| {
            for p in 0..=n {
                if reach[p] {
                    for (q, at) in reach.iter_mut().enumerate().skip(p + 1) {
                        if record(q) == record(p) {
                            *at = true;
                        }
                    }
                }
            }
        };
        let mut best: Option<(usize, &str)> = None;
        for (path, key) in &self.0 {
            let mut segments: Vec<&str> = path.split('.').collect();
            if segments.pop() != Some(name) || best.is_some_and(|(m, _)| m >= segments.len()) {
                continue;
            }
            let mut reach = vec![false; n + 1];
            reach[0] = true;
            close(&mut reach);
            for segment in &segments {
                let mut next = vec![false; n + 1];
                for p in 0..n {
                    if reach[p] && chain[p].0 == *segment {
                        next[p + 1] = true;
                    }
                }
                close(&mut next);
                reach = next;
            }
            if reach[n] {
                best = Some((segments.len(), key));
            }
        }
        best.map(|(_, key)| key)
    }

    /// Two fields of one record that the map reads from one key, at any
    /// place a document of the type can hold the record: a runtime
    /// error of `caller` (up to [`MAP_CHECK_PLACES`] of them). The records are walked from `tops`, the ones
    /// of the document itself, as [`Keys::entry`] reads them: a record is
    /// looked at once for each way the entries' paths can have been
    /// matched on the way to it, so every place that is read alike is
    /// one, and the walk ends however the types nest.
    fn read_once_everywhere(
        &self,
        walk: &mut Walk,
        caller: &str,
        tops: Vec<(Arc<TypeInfo>, Vec<FieldType>)>,
    ) -> Result<(), VmError> {
        // Each entry: the fields of its path above the field, the field,
        // and the key.
        let entries: Vec<(Vec<&str>, &str, &str)> = (self.0.iter())
            .map(|(path, key)| {
                let mut up: Vec<&str> = path.split('.').collect();
                let name = up.pop().unwrap_or_default();
                (up, name, key.as_str())
            })
            .collect();
        // Only the entries of fields that can share a key with another
        // field of their record are followed: each field is read from its
        // own name or the key of an entry of it, so two fields whose keys
        // could never meet are read apart wherever they are, and the
        // other fields, taken by their own names here, meet no key of
        // theirs. (So the walk is one look at each record type for a map
        // whose keys meet nothing, however many entries it has.)
        let candidates = |name: &str| -> Vec<std::string::String> {
            let mut keys: Vec<std::string::String> = (entries.iter())
                .filter(|(_, field, _)| *field == name)
                .map(|(_, _, key)| key.to_string())
                .collect();
            keys.push(name.to_string());
            keys
        };
        let mut relevant: std::collections::HashSet<std::string::String> = Default::default();
        let mut records = tops.clone();
        let mut met: Vec<(TypeId, Vec<FieldType>)> = Vec::new();
        while let Some((info, args)) = records.pop() {
            if met
                .iter()
                .any(|(id, known)| *id == info.id && *known == args)
            {
                continue;
            }
            met.push((info.id, args.clone()));
            let fields = info.fields();
            for (j, (one, _)) in fields.iter().enumerate() {
                let ones = candidates(one);
                for (other, _) in &fields[j + 1..] {
                    if candidates(other).iter().any(|key| ones.contains(key)) {
                        relevant.insert(one.clone());
                        relevant.insert(other.clone());
                    }
                }
            }
            for (_, ty) in fields {
                walk.records(&ty.instantiated(&args), &mut records, &mut Vec::new());
            }
        }
        let entries: Vec<(Vec<&str>, &str, &str)> = (entries.into_iter())
            .filter(|(_, name, _)| relevant.contains(*name))
            .collect();
        // The record types met, each by its place here.
        let mut types: Vec<(TypeId, Vec<FieldType>)> = Vec::new();
        let mut type_of = |id: TypeId, args: &[FieldType]| match (types.iter())
            .position(|(known, known_args)| *known == id && known_args.as_slice() == args)
        {
            Some(at) => at,
            None => {
                types.push((id, args.to_vec()));
                types.len() - 1
            }
        };
        // For each entry, the pairs `(t, r)`: its first `t` fields were
        // matched at a record of type `r` on the way. (An entry holds at
        // a record of type `r` where `(its length, r)` is among them:
        // a stretch from a type back to the same type is left out.)
        type Matched = Vec<Vec<(usize, usize)>>;
        let mut todo: Vec<(Arc<TypeInfo>, Vec<FieldType>, Matched)> = Vec::new();
        for (info, args) in tops {
            let top = type_of(info.id, &args);
            todo.push((info, args, vec![vec![(0, top)]; entries.len()]));
        }
        let mut seen: std::collections::HashSet<(usize, Matched)> = Default::default();
        while let Some((info, args, matched)) = todo.pop() {
            let here = type_of(info.id, &args);
            if !seen.insert((here, matched.clone())) {
                continue;
            }
            // A map whose entries meet the keys of other fields in more
            // ways than the walk looks at is checked no further here:
            // each record is checked as it is read (`seed`'s `record`).
            if seen.len() > MAP_CHECK_PLACES {
                return Ok(());
            }
            let fields = info.fields();
            let keys: Vec<&str> = (fields.iter())
                .map(|(field, _)| {
                    let mut best: Option<(usize, &str)> = None;
                    for ((up, name, key), pairs) in entries.iter().zip(&matched) {
                        if name != field || best.is_some_and(|(m, _)| m >= up.len()) {
                            continue;
                        }
                        if pairs.contains(&(up.len(), here)) {
                            best = Some((up.len(), key));
                        }
                    }
                    best.map_or(field.as_str(), |(_, key)| key)
                })
                .collect();
            for (k, key) in keys.iter().enumerate() {
                if let Some(j) = keys[..k].iter().position(|other| other == key) {
                    return Err(VmError::new(format!(
                        "{caller}: the map reads the fields `{}` and `{}` of {} from one key, `{key}`",
                        fields[j].0, fields[k].0, info.name
                    )));
                }
            }
            for (field, ty) in fields {
                let mut records = Vec::new();
                walk.records(&ty.instantiated(&args), &mut records, &mut Vec::new());
                for (record, record_args) in records {
                    let below = type_of(record.id, &record_args);
                    let next: Matched = (entries.iter().zip(&matched))
                        .map(|((up, _, _), pairs)| {
                            let mut next = pairs.clone();
                            for &(t, at) in pairs {
                                if at == here && up.get(t) == Some(&field.as_str()) {
                                    next.push((t + 1, below));
                                }
                            }
                            next.sort_unstable();
                            next.dedup();
                            next
                        })
                        .collect();
                    todo.push((record, record_args, next));
                }
            }
        }
        Ok(())
    }

    /// Whether every field is read from the key of its own name.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The keys `map`, given to `caller` for values of `expected`,
    /// says; `written`: the slot of the `json.Decode` impl the program
    /// wrote for a type at its arguments, if one. A path that is no field's, one into
    /// a type that decodes itself with such an impl, and two fields of a
    /// record read from one key, are runtime errors of `caller`: the map
    /// is the program's, not the document's.
    pub(crate) fn of(
        rt: &Runtime,
        caller: &str,
        expected: &FieldType,
        map: &crate::value::Map,
        written: &Written,
    ) -> Result<Keys, VmError> {
        let mut keys = std::collections::BTreeMap::new();
        for (path, key) in map.iter() {
            let (Value::String(path, _), Value::String(key, _)) = (&path, &key) else {
                return Err(super::typed::unsound(caller, "keys"));
            };
            let (up, name) = match path.rsplit_once('.') {
                Some((up, name)) => (up.split('.').collect::<Vec<&str>>(), name),
                None => (Vec::new(), &**path),
            };
            let mut own = Vec::new();
            let named = records_at(rt, written, expected, &up, &mut own)
                .iter()
                .any(|(info, _)| info.fields().iter().any(|(field, _)| field == name));
            if let (false, Some(ty)) = (named, own.first()) {
                return Err(VmError::new(format!(
                    "{caller}: the map names the field `{path}`, and {ty} decodes itself with its json.Decode impl"
                )));
            }
            if !named {
                let ty = shown_short(rt, expected);
                let place = match up.is_empty() {
                    true => "of that name",
                    false => "at that path",
                };
                return Err(VmError::new(format!(
                    "{caller}: the map names the field `{path}`, and {ty} has no field {place}"
                )));
            }
            keys.insert(path.to_string(), key.to_string());
        }
        let keys = Keys(keys, caller.to_string());
        // (Every record of the document, its fields' keys.)
        let mut own = Vec::new();
        let mut walk = Walk {
            rt,
            written,
            own: &mut own,
        };
        let mut tops = Vec::new();
        walk.records(expected, &mut tops, &mut Vec::new());
        keys.read_once_everywhere(&mut walk, caller, tops)?;
        Ok(keys)
    }
}

/// The record types, each at its type arguments, whose fields are at
/// the path of field names `path` in a value of `expected`: through a
/// list, an option, a map, a tuple or a variant on the way. A type with
/// a written `json.Decode` impl (`written`) decodes its part itself: the
/// path goes no further into it, and its name is put in `own`.
fn records_at(
    rt: &Runtime,
    written: &Written,
    expected: &FieldType,
    path: &[&str],
    own: &mut Vec<std::string::String>,
) -> Vec<(Arc<TypeInfo>, Vec<FieldType>)> {
    let mut here = Vec::new();
    let mut walk = Walk { rt, written, own };
    walk.records(expected, &mut here, &mut Vec::new());
    for name in path {
        let mut next = Vec::new();
        let mut seen = Vec::new();
        for (info, args) in &here {
            for (field, ty) in info.fields() {
                if field == name {
                    walk.records(&ty.instantiated(args), &mut next, &mut seen);
                }
            }
        }
        here = next;
    }
    here
}

/// What [`records_at`] walks the types with.
struct Walk<'w> {
    rt: &'w Runtime,
    written: &'w Written<'w>,
    own: &'w mut Vec<std::string::String>,
}

impl Walk<'_> {
    /// The record types a value of `ty` holds without a record's field
    /// in between, into `out`; `seen`: the types of records and enums
    /// already looked at.
    fn records(
        &mut self,
        ty: &FieldType,
        out: &mut Vec<(Arc<TypeInfo>, Vec<FieldType>)>,
        seen: &mut Vec<FieldType>,
    ) {
        match ty {
            FieldType::List(inner)
            | FieldType::Option(inner)
            | FieldType::Map(inner)
            | FieldType::KeyedMap(_, inner) => self.records(inner, out, seen),
            FieldType::Tuple(items) => {
                for item in items {
                    self.records(item, out, seen);
                }
            }
            FieldType::Record(id) | FieldType::Enum(id) | FieldType::Applied(id, _) => {
                if seen.contains(ty) {
                    return;
                }
                seen.push(ty.clone());
                let args = match ty {
                    FieldType::Applied(_, args) => args.as_slice(),
                    _ => &[],
                };
                let Some(info) = self.rt.type_info(*id) else {
                    return;
                };
                if (self.written)(*id, &args).slot().is_some() {
                    self.own.push(info.name.clone());
                    return;
                }
                match &info.shape {
                    Shape::Record(_) => out.push((info.clone(), args.to_vec())),
                    Shape::Enum(variants) => {
                        for variant in variants {
                            for field in &variant.fields {
                                self.records(&field.instantiated(args), out, seen);
                            }
                        }
                    }
                    Shape::Opaque | Shape::Applied(_) => {}
                }
            }
            _ => {}
        }
    }
}

/// The value of the type `field_type`, its descriptor, as a `type a`
/// parameter is given it: what a written `decode` of a generic type
/// decodes a type argument by (`a.decode(v)`), and is called with.
pub(crate) fn descriptor(rt: &Runtime, field_type: &FieldType) -> Value {
    let info = |id| rt.type_info(id).map_or(Value::Unit, Value::TypeDescriptor);
    let head = |name| crate::defs::builtin_type_id(name);
    let id = match field_type {
        FieldType::Int => return Value::PrimitiveDescriptor("Int"),
        FieldType::Float => return Value::PrimitiveDescriptor("Float"),
        FieldType::String => return Value::PrimitiveDescriptor("String"),
        FieldType::Bool => return Value::PrimitiveDescriptor("Bool"),
        FieldType::Record(id) | FieldType::Enum(id) => return info(*id),
        FieldType::Date => return info(ty::DATE),
        FieldType::Time => return info(ty::TIME),
        FieldType::DateTime => return info(ty::DATE_TIME),
        FieldType::JsonValue => return info(ty::JSON_VALUE),
        FieldType::Bytes => head("Bytes"),
        FieldType::Url => head("Url"),
        FieldType::List(_) => head("List"),
        FieldType::Option(_) => head("Option"),
        FieldType::Map(_) => head("Map"),
        FieldType::Tuple(_) => head("Tuple"),
        FieldType::Applied(id, _) => Some(*id),
        FieldType::NoDecoder(id, ts) if ts.is_empty() => return info(*id),
        FieldType::NoDecoder(id, _) => Some(*id),
        FieldType::Param(_) | FieldType::KeyedMap(..) | FieldType::Unsupported(_) => None,
    };
    match (id, field_type) {
        (Some(id), FieldType::Bytes | FieldType::Url) => info(id),
        // (A part no decoder has, `Set(Int)` of `Ph(Set(Int))`, which an
        // impl entered later in the REPL may ask with its where clause, is
        // of a type with no impl: its `a.decode(v)` is the decoders' `Err`.)
        (id, _) => Value::TypeDescriptor(Arc::new(TypeInfo {
            id: id.unwrap_or(crate::types::canonical::kind_types().unit),
            name: shown(rt, field_type),
            shape: Shape::Applied(field_type.clone()),
        })),
    }
}

// ── Parts a written impl decodes ────────────────────────────────────
//
// A record or enum type the program wrote a `json.Decode` impl for is
// decoded by the impl, wherever it is in the document: the impl is silt
// code, so the decoder cannot call it. A decoding of such a document
// reads it twice (`seed::Parts`, `vm::decode`): first finding each part
// of such a type (the `json.Value` of its document, the impl), then,
// once the impls have given their values, building the value with them
// in those places. The place of a part matters only to an impl's `Err`,
// which the second reading meets there. A postgres row does the same
// over the documents of its cells: the parts of all of them are found,
// then put in, document after document.

/// What a decoder reads with: the runtime, and the impls a program wrote
/// for the types it decodes, if it honours them (json does).
pub(crate) struct Reader<'a> {
    rt: &'a Runtime,
    /// The slot of the `decode` the program wrote for a type.
    impls: Option<Impls<'a>>,
}

/// Where a reader finds the impls a program wrote.
#[derive(Clone, Copy)]
enum Impls<'a> {
    /// The program's table, which names them too.
    Table(&'a crate::bytecode::Globals),
    /// What a function says of a type at its arguments (postgres's plan,
    /// and the tests).
    #[cfg(any(test, feature = "postgres", feature = "test-hooks"))]
    Written(&'a Written<'a>),
}

/// What the program wrote to decode a type at its type arguments.
pub(crate) type Written<'a> = dyn Fn(TypeId, &dyn Arguments) -> Impl + 'a;

/// What decodes a type at its type arguments, of the `json.Decode`
/// impls a program wrote.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Impl {
    /// No impl is written for the type: its structure decodes it.
    None,
    /// The `decode` in this slot.
    Slot(u16),
    /// Impls are written for some instantiations of the type and none
    /// fits these arguments: no decoder has it.
    Unfit,
}

impl Impl {
    /// The slot of the impl that decodes the type, if one does.
    pub(crate) fn slot(self) -> Option<u16> {
        match self {
            Impl::Slot(slot) => Some(slot),
            Impl::None | Impl::Unfit => None,
        }
    }
}

/// A part of a document of a type with a written `decode`.
pub(crate) struct Hole {
    /// Its document, as a `json.Value`.
    pub(crate) json: Value,
    /// The slot of the type's `decode`.
    pub(crate) slot: u16,
    /// The type's descriptor, for a generic type (`Box(Int)`): what
    /// its `decode` takes its type arguments from. Unit for any other.
    pub(crate) ty: Value,
}

impl std::ops::Deref for Reader<'_> {
    type Target = Runtime;

    fn deref(&self) -> &Runtime {
        self.rt
    }
}

impl<'a> Reader<'a> {
    /// A reader that decodes every type by its structure.
    #[cfg(test)]
    pub(crate) fn new(rt: &'a Runtime) -> Reader<'a> {
        Reader { rt, impls: None }
    }

    /// A reader that honours the impls the program of `table` wrote.
    pub(crate) fn with_impls(rt: &'a Runtime, table: &'a crate::bytecode::Globals) -> Reader<'a> {
        Reader {
            rt,
            impls: Some(Impls::Table(table)),
        }
    }

    /// A reader that honours the impls `written` says.
    #[cfg(any(test, feature = "postgres", feature = "test-hooks"))]
    pub(crate) fn with_written(rt: &'a Runtime, written: &'a Written<'a>) -> Reader<'a> {
        Reader {
            rt,
            impls: Some(Impls::Written(written)),
        }
    }

    /// What the written impls say of values of the type `id` at the type
    /// arguments `args`.
    pub(crate) fn written(&self, id: TypeId, args: &dyn Arguments) -> Impl {
        match self.impls {
            None => Impl::None,
            Some(Impls::Table(table)) => table.decoded(id, args),
            #[cfg(any(test, feature = "postgres", feature = "test-hooks"))]
            Some(Impls::Written(written)) => written(id, args),
        }
    }

    /// Why no decoder has the type `id` at the type arguments `args`,
    /// for which the program wrote impls of some instantiations only
    /// (`Impl::Unfit`): as the checker says it (`Lack::NoImpl`).
    fn unfit(&self, id: TypeId, args: Vec<FieldType>) -> Lack {
        let table = match self.impls {
            Some(Impls::Table(table)) => Some(table),
            _ => None,
        };
        let patterns = (table.into_iter()).flat_map(|table| table.decoded_patterns(id));
        let impls: Vec<std::string::String> = patterns
            .map(|pattern| shown_short(self.rt, &FieldType::Applied(id, pattern.to_vec())))
            .collect();
        Lack::NoImpl(
            shown_short(self.rt, &FieldType::Applied(id, args)),
            crate::builtins::registry::decoding::impls_named(&impls),
        )
    }
}

/// The `JsonError` `error`, which a written impl gave for a part `at` a
/// path, as the decoder's error of a value there: a message ends with
/// the path, a missing field's path starts with it. Where the text is
/// one a decoder made, which ends with the path of a value in what that
/// decoder read (an error the impl got from `json.decode` and gave back
/// as it was, [`made`]), the two paths are one: `at data[2]` at `page`
/// is `at page.data[2]`. A text the impl wrote itself is never read for
/// a path: the part's path is appended to it. At the top the error is as
/// the impl gave it.
pub(crate) fn at_part(error: &Value, at: &str) -> Value {
    let Value::Variant(variant) = error else {
        return error.clone();
    };
    if at.is_empty() || !variant.of(ty::JSON_ERROR) {
        return error.clone();
    }
    let ended = |text: &Value| match text {
        Value::String(s, _) => {
            let (head, path) = match path_start(text) {
                Some(start) if start >= AT.len() => {
                    (&s[..start - AT.len()], joined(at, &s[start..]))
                }
                _ => (&**s, at.to_string()),
            };
            made(format!("{head}{AT}{path}"), head.len() + AT.len())
        }
        other => other.clone(),
    };
    let mut fields = variant.fields().to_vec();
    if variant.is(bv::JSON_MISSING_FIELD) {
        if let Some(Value::String(field, _)) = fields.first() {
            let path = match path_start(&fields[0]) {
                Some(0) => joined(at, field),
                _ => key_path(at, field),
            };
            fields[0] = made(path, 0);
        }
    } else if variant.is(bv::JSON_TYPE_MISMATCH) {
        if let Some(actual) = fields.get_mut(1) {
            *actual = ended(actual);
        }
    } else if let Some(message) = fields.first_mut() {
        // `Syntax(message, offset)`, `Other(message)`.
        *message = ended(message);
    }
    Value::variant(variant.tag(), fields)
}

/// What a message says before the path it ends with.
const AT: &str = " at ";

/// The text `text`, a decoder's, whose path starts at the byte
/// `start` (after a ` at `, or at 0 where the text is a path). The
/// text is known as a decoder's by the mark of its string
/// ([`crate::value::Ascii::mark`]), which a value passed on as it is
/// keeps, not by what it says: a text an impl writes is a new one,
/// whatever it says. The mark counts the ` at `s from the end of the
/// text to the one its path starts after, and one more than the text
/// has where it is a path; a text with more than a mark counts is no
/// decoder's.
fn made(text: std::string::String, start: usize) -> Value {
    let ats = ats(&text).take_while(|at| at + AT.len() >= start).count();
    let ascii = crate::value::Ascii::of(&text);
    match u8::try_from(ats + usize::from(start == 0)) {
        Ok(mark) if mark < REFUSAL => Value::String(text.into(), ascii.marked(mark)),
        _ => Value::String(text.into(), ascii),
    }
}

/// The byte the path of `text` starts at, where `text` is a decoder's
/// ([`made`]).
fn path_start(text: &Value) -> Option<usize> {
    let Value::String(text, ascii) = text else {
        return None;
    };
    let before = match ascii.mark() {
        0 | REFUSAL => return None,
        mark => usize::from(mark - 1),
    };
    Some(ats(text).nth(before).map_or(0, |at| at + AT.len()))
}

/// The mark of the text of a decoder's refusal of a type
/// ([`Error::Refused`]); a mark below it is one of a text with a path
/// ([`made`]).
const REFUSAL: u8 = crate::value::Ascii::MARK_MOST;

/// The message of `error`, where it is a decoder's refusal of a type
/// ([`Error::Refused`]) that an impl gave back.
pub(crate) fn refused_message(error: &Value) -> Option<&str> {
    let Value::Variant(variant) = error else {
        return None;
    };
    match variant.fields().first() {
        Some(Value::String(text, ascii)) if ascii.mark() == REFUSAL => Some(&**text),
        _ => None,
    }
}

/// Where each ` at ` of `text` starts, from its end (one may start at
/// the last space of the one after it).
fn ats(text: &str) -> impl Iterator<Item = usize> + '_ {
    let mut end = text.len();
    std::iter::from_fn(move || {
        let at = text[..end].rfind(AT)?;
        end = at + 1;
        Some(at)
    })
}

/// The text `text` of a decoder's error of a value at `at`: where it
/// ends with the value's path, as a decoder's text that does ([`made`]).
fn ending_with(text: std::string::String, at: &Where) -> Value {
    if at.path.is_empty() {
        return Value::string(text);
    }
    let suffix = format!("{AT}{}", path_text(&at.path));
    match text.strip_suffix(suffix.as_str()) {
        Some(head) => {
            let start = head.len() + AT.len();
            made(text, start)
        }
        None => Value::string(text),
    }
}

/// The path `path` as a decoder writes it ([`At`]).
fn path_text(path: &[Seg]) -> std::string::String {
    let mut text = std::string::String::new();
    for seg in path {
        match seg {
            Seg::Key(key) => {
                let bare = !key.is_empty()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                match (bare, text.is_empty()) {
                    (true, true) => text.push_str(key),
                    (true, false) => {
                        text.push('.');
                        text.push_str(key);
                    }
                    (false, _) => {
                        text.push_str(&format!("[{}]", serde_json::Value::from(key.as_str())))
                    }
                }
            }
            Seg::Index(index) => text.push_str(&format!("[{index}]")),
        }
    }
    text
}

/// The `JsonError` `error` that a written impl gave for a part that is
/// a `kind` (as the format calls it in a type mismatch): a
/// `TypeMismatch` whose `actual` the impl left empty says `kind`.
pub(crate) fn of_kind(error: Value, kind: &str) -> Value {
    let Value::Variant(variant) = &error else {
        return error;
    };
    if !variant.is(bv::JSON_TYPE_MISMATCH) {
        return error;
    }
    let mut fields = variant.fields().to_vec();
    match fields.get(1) {
        Some(Value::String(actual, _)) if actual.is_empty() => fields[1] = Value::string(kind),
        _ => return error,
    }
    Value::variant(variant.tag(), fields)
}

/// The path `path` of a part of the value at the path `at`, as one
/// path from the document: `at.path`, or `at[..]` where `path` starts
/// with a bracket.
fn joined(at: &str, path: &str) -> std::string::String {
    match path.starts_with('[') {
        true => format!("{at}{path}"),
        false => format!("{at}.{path}"),
    }
}

/// The path of the key `key` of the object at the path `at` (as a
/// decoder's error writes it): `at.key`, `at["a b"]`, or the key alone
/// at the top.
pub(crate) fn key_path(at: &str, key: &str) -> std::string::String {
    let own = At::Top.key(key).to_string();
    match (at.is_empty(), own.starts_with('[')) {
        (true, _) => own,
        (false, true) => format!("{at}{own}"),
        (false, false) => format!("{at}.{own}"),
    }
}

// ── Types no decoder fills ──────────────────────────────────────────
//
// Whether a decoder has a value of the type it is given is decided once,
// before the document is read (a call's type argument; the rows of a
// postgres result once per result), from the family's description in
// the registry: the type's fields, the fields of each variant of an enum,
// and the record and enum types they name, at any depth. A type with a
// field no decoder fills is refused whatever the document holds, and the
// decoding itself walks no type.

/// A type a walk for a field no decoder fills meets, its parts by their
/// ids in the walk's [`Seen`]: each type once, so the walk gives an
/// instance's fields its arguments without copying, comparing, hashing
/// or counting those arguments again at every instance (a type at its
/// arguments holds thousands of types where each level doubles them,
/// and a decoded type thousands of instances), as the checker's walks
/// meet types by their ids (`typechecker::arena`).
#[derive(Clone, PartialEq, Eq, Hash)]
enum Node {
    /// A type that holds none: a leaf, a record or enum type without
    /// parameters, a type parameter, a type without a decoder.
    Leaf(FieldType),
    List(u32),
    Option(u32),
    Map(u32),
    KeyedMap(u16, u32),
    Tuple(Box<[u32]>),
    Applied(TypeId, Box<[u32]>),
}

/// The types looked into by a walk for a field no decoder fills: each
/// at its type arguments, for a family; and those the walk is inside,
/// the outermost first, each with the size of its arguments.
#[derive(Default)]
struct Seen {
    /// The types met, by their ids ([`Node`]).
    nodes: Vec<Node>,
    /// Of each type met: how many types it holds, itself too, up to one
    /// past `ARGUMENT_SIZE_LIMIT`, and how deep it is, as
    /// `decoding::Counted` counts them.
    counts: Vec<(usize, usize)>,
    index: std::collections::HashMap<Node, u32>,
    /// Of each type met and family, whether it lacks a part (`Walked::judge`).
    lacks: std::collections::HashMap<(u32, Family), bool>,
    /// Of each type met, whether its definition gives it ever larger
    /// type arguments (`type_grows`).
    growing: std::collections::HashMap<TypeId, bool>,
    /// Of each type met, which of its parameters a decoder reads
    /// (`Types::reached`).
    read: std::collections::HashMap<TypeId, std::rc::Rc<[bool]>>,
}

// (The decoders' limits: a type nested past them is refused here,
// wherever it comes from; the checker keeps them of a type written at a
// decoder's call.)
use crate::builtins::registry::decoding::{
    ARGUMENT_DEPTH_LIMIT, ARGUMENT_SIZE_LIMIT, ByImpl, Instances, Kind, Typed, Types, grows_from,
};

impl Seen {
    /// The id of `ty`, with each type parameter in it the type at its
    /// place in `args` where `args` are given: a field of a generic type
    /// at those arguments (`FieldType::instantiated`).
    fn at(&mut self, ty: &FieldType, args: &[u32]) -> u32 {
        let node = match ty {
            FieldType::Param(i) if let Some(arg) = args.get(usize::from(*i)) => return *arg,
            FieldType::KeyedMap(i, t)
                if args.get(usize::from(*i)).map(|arg| self.node(*arg))
                    == Some(&Node::Leaf(FieldType::String)) =>
            {
                Node::Map(self.at(t, args))
            }
            // (A type no decoder has, its parts at `args`: a map of
            // other keys too.)
            FieldType::KeyedMap(..) | FieldType::NoDecoder(..) if !args.is_empty() => {
                let args: Vec<FieldType> = args.iter().map(|arg| self.field(*arg)).collect();
                Node::Leaf(ty.instantiated(&args).into_owned())
            }
            FieldType::KeyedMap(i, t) => Node::KeyedMap(*i, self.at(t, args)),
            FieldType::List(t) => Node::List(self.at(t, args)),
            FieldType::Option(t) => Node::Option(self.at(t, args)),
            FieldType::Map(t) => Node::Map(self.at(t, args)),
            FieldType::Tuple(ts) => Node::Tuple(ts.iter().map(|t| self.at(t, args)).collect()),
            FieldType::Applied(id, ts) => {
                Node::Applied(*id, ts.iter().map(|t| self.at(t, args)).collect())
            }
            leaf => Node::Leaf(leaf.clone()),
        };
        self.add(node)
    }

    /// The id of `node`.
    fn add(&mut self, node: Node) -> u32 {
        if let Some(&id) = self.index.get(&node) {
            return id;
        }
        // (A map's key, a string, counts one: the node does not keep it.)
        let key = usize::from(matches!(node, Node::Map(_) | Node::KeyedMap(..)));
        let (mut size, mut depth) = (1 + key, 1);
        for part in Self::parts_of(&node) {
            let (of_size, of_depth) = self.counts[*part as usize];
            size = (size + of_size).min(ARGUMENT_SIZE_LIMIT + 1);
            depth = depth.max(1 + of_depth);
        }
        let id = self.nodes.len() as u32;
        self.nodes.push(node.clone());
        self.counts.push((size, depth));
        self.index.insert(node, id);
        id
    }

    fn node(&self, id: u32) -> &Node {
        &self.nodes[id as usize]
    }

    /// The types `node` holds, a map's values last.
    fn parts_of(node: &Node) -> &[u32] {
        match node {
            Node::Leaf(_) => &[],
            Node::List(t) | Node::Option(t) | Node::Map(t) | Node::KeyedMap(_, t) => {
                std::slice::from_ref(t)
            }
            Node::Tuple(ts) | Node::Applied(_, ts) => ts,
        }
    }

    fn parts(&self, id: u32) -> &[u32] {
        Self::parts_of(self.node(id))
    }

    /// The type `id` is.
    fn field(&self, id: u32) -> FieldType {
        let one = |t: &u32| Box::new(self.field(*t));
        let all = |ts: &[u32]| ts.iter().map(|t| self.field(*t)).collect();
        match self.node(id) {
            Node::Leaf(leaf) => leaf.clone(),
            Node::List(t) => FieldType::List(one(t)),
            Node::Option(t) => FieldType::Option(one(t)),
            Node::Map(t) => FieldType::Map(one(t)),
            Node::KeyedMap(i, t) => FieldType::KeyedMap(*i, one(t)),
            Node::Tuple(ts) => FieldType::Tuple(all(ts)),
            Node::Applied(ty, ts) => FieldType::Applied(*ty, all(ts)),
        }
    }

    /// How many types `args` hold, up to one past `ARGUMENT_SIZE_LIMIT`
    /// (`decoding::size_of`).
    fn size_of(&self, args: &[u32]) -> usize {
        (args.iter())
            .map(|arg| self.counts[*arg as usize].0)
            .fold(0, |all, size| (all + size).min(ARGUMENT_SIZE_LIMIT + 1))
    }

    /// What the written impls of `rt` say of values of the type `ty` at
    /// the type arguments `args`.
    fn written(&self, rt: &Reader, ty: TypeId, args: &[u32]) -> Impl {
        rt.written(ty, &(self, args))
    }

    /// The record and enum types the type `id` names, each with the type
    /// arguments it is given (`FieldType::instances`), added to `out`.
    fn instances(&self, id: u32, out: &mut Vec<(TypeId, Box<[u32]>)>) {
        match self.node(id) {
            Node::Leaf(FieldType::Record(ty) | FieldType::Enum(ty)) => {
                out.push((*ty, Box::new([])))
            }
            Node::Applied(ty, args) => out.push((*ty, args.clone())),
            Node::Leaf(_) => {}
            _ => (self.parts(id).iter()).for_each(|part| self.instances(*part, out)),
        }
    }
}

/// Type arguments of a walk, by their ids in it.
impl Arguments for (&Seen, &[u32]) {
    fn count(&self) -> usize {
        self.1.len()
    }

    fn fit(&self, i: usize, pattern: &FieldType) -> bool {
        pattern.fits((self.0, self.1[i]))
    }
}

/// A type of a walk, by its id in it.
impl<'t> Fitted<'t> for (&'t Seen, u32) {
    fn shaped(self) -> Shaped<'t, Self> {
        let (seen, id) = self;
        let at = |t: &u32| (seen, *t);
        match seen.node(id) {
            Node::List(t) => Shaped::List(at(t)),
            Node::Option(t) => Shaped::Option(at(t)),
            Node::Map(t) => Shaped::Map(at(t)),
            Node::Tuple(ts) => Shaped::Tuple(ts.iter().map(at).collect()),
            Node::Applied(ty, ts) => Shaped::Applied(*ty, ts.iter().map(at).collect()),
            Node::Leaf(leaf) => Shaped::Whole(std::borrow::Cow::Borrowed(leaf)),
            Node::KeyedMap(..) => Shaped::Whole(std::borrow::Cow::Owned(seen.field(id))),
        }
    }
}

/// How many types `field_type` holds, itself too, up to one past
/// `ARGUMENT_SIZE_LIMIT`, how deep it is, and whether it is past the
/// decoders' limits, as a walk for a field no decoder fills counts them.
#[cfg(test)]
pub(crate) fn counted(field_type: &FieldType) -> (usize, usize, bool) {
    let mut seen = Seen::default();
    let id = seen.at(field_type, &[]);
    let (size, depth) = seen.counts[id as usize];
    (
        size,
        depth,
        size > ARGUMENT_SIZE_LIMIT || depth > ARGUMENT_DEPTH_LIMIT,
    )
}

/// Whether the definition of the type `id` gives it ever larger type
/// arguments (`decoding::grows_from`), as the checker judges it
/// (`TypeChecker::type_grows`). Asked once per walk.
fn type_grows(rt: &Reader, seen: &mut Seen, id: TypeId) -> bool {
    if let Some(&known) = seen.growing.get(&id) {
        return known;
    }
    // (Of the type `at`'s parameter `i`, each place `(type, j)` a field
    // puts it in, and whether inside another type there.)
    let edges = |at: TypeId| -> Vec<(usize, (TypeId, usize), bool)> {
        fn params_in(ty: &FieldType, out: &mut Vec<u16>) {
            match ty {
                FieldType::Param(i) => out.push(*i),
                FieldType::KeyedMap(i, t) => {
                    out.push(*i);
                    params_in(t, out)
                }
                FieldType::List(t) | FieldType::Option(t) | FieldType::Map(t) => params_in(t, out),
                FieldType::Tuple(ts) | FieldType::Applied(_, ts) => {
                    ts.iter().for_each(|t| params_in(t, out))
                }
                _ => {}
            }
        }
        fn walk(ty: &FieldType, out: &mut Vec<(usize, (TypeId, usize), bool)>) {
            match ty {
                FieldType::Applied(u, args) => {
                    for (j, arg) in args.iter().enumerate() {
                        let mut found = Vec::new();
                        params_in(arg, &mut found);
                        for i in found {
                            out.push((usize::from(i), (*u, j), *arg != FieldType::Param(i)));
                        }
                        walk(arg, out);
                    }
                }
                FieldType::List(t)
                | FieldType::Option(t)
                | FieldType::Map(t)
                | FieldType::KeyedMap(_, t) => walk(t, out),
                FieldType::Tuple(ts) => ts.iter().for_each(|t| walk(t, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        if let Some(info) = rt.type_info(at) {
            match &info.shape {
                Shape::Record(fields) => fields.iter().for_each(|(_, field)| walk(field, &mut out)),
                Shape::Enum(variants) => (variants.iter())
                    .flat_map(|v| v.fields.iter())
                    .for_each(|field| walk(field, &mut out)),
                Shape::Opaque | Shape::Applied(_) => {}
            }
        }
        out
    };
    let grows = grows_from(id, |at| at, edges);
    seen.growing.insert(id, grows);
    grows
}

/// The run-time decoder's types as the one walk of a decoded type reads
/// them (`decoding::Types`), by their ids in `seen`.
struct Walked<'a> {
    rt: &'a Reader<'a>,
    seen: &'a mut Seen,
    /// The decoded type, if the walk starts at one (it may be none of
    /// the program's types the run time knows).
    top: Option<&'a TypeInfo>,
    /// Whether the walk met an instance a written impl decodes.
    written: bool,
}

impl Walked<'_> {
    /// `f` of the record or enum type `id`.
    fn with_info<R>(&self, id: TypeId, f: impl FnOnce(&TypeInfo) -> R) -> Option<R> {
        match self.top.filter(|top| top.id == id) {
            Some(top) => Some(f(top)),
            None => self.rt.type_info(id).map(|info| f(&info)),
        }
    }

    /// The instance `at` is: a type of the program at its arguments.
    fn instance(&self, at: u32) -> (TypeId, &[u32]) {
        match self.seen.node(at) {
            Node::Applied(ty, args) => (*ty, args),
            _ => unreachable!("an instance is a type at its arguments"),
        }
    }
}

impl Types for Walked<'_> {
    type Id = u32;

    fn step(&self, at: u32) -> (TypeId, usize) {
        let (ty, args) = self.instance(at);
        (ty, self.seen.size_of(args))
    }

    fn fields(&mut self, at: u32) -> Vec<(u32, bool)> {
        let (ty, args) = self.instance(at);
        let args = args.to_vec();
        let declared: Vec<FieldType> = (self.with_info(ty, |info| {
            (fields_of(info).into_iter())
                .map(|(_, declared)| declared.clone())
                .collect()
        }))
        .unwrap_or_default();
        (declared.iter())
            .map(|declared| (self.seen.at(declared, &args), !declared.has_param()))
            .collect()
    }

    fn kind(&self, ty: u32) -> Kind {
        match self.seen.node(ty) {
            Node::Leaf(leaf) => crate::builtins::registry::decoding::Decoded::kind(leaf),
            Node::List(_) => Kind::List,
            Node::Option(_) => Kind::Option,
            Node::Map(_) => Kind::Map,
            Node::KeyedMap(..) => Kind::KeyedMap,
            Node::Tuple(_) => Kind::Tuple,
            Node::Applied(..) => Kind::Applied,
        }
    }

    fn parts(&self, ty: u32) -> Vec<u32> {
        self.seen.parts(ty).to_vec()
    }

    fn judge(&mut self, ty: u32, family: Family) -> Result<std::rc::Rc<[u32]>, Lack> {
        // (A type no decoder has, or one that holds a leaf the family does
        // not decode, each asked once.)
        let lacks = match self.seen.lacks.get(&(ty, family)) {
            Some(&known) => known,
            None => {
                let found = matches!(
                    self.seen.node(ty),
                    Node::Leaf(
                        FieldType::Unsupported(_) | FieldType::NoDecoder(..) | FieldType::Param(_)
                    ) | Node::KeyedMap(..)
                ) || family.lacks(Typed(&*self, ty)).is_some();
                self.seen.lacks.insert((ty, family), found);
                found
            }
        };
        let (rt, seen) = (self.rt, &*self.seen);
        let mut named = Vec::new();
        seen.instances(ty, &mut named);
        // (An enum type no written impl decodes, where the family decodes
        // none.)
        let lacking_enum = |(id, args): &(TypeId, Box<[u32]>)| {
            seen.written(rt, *id, args).slot().is_none()
                && rt.type_info(*id).is_some_and(|info| decodable_enum(&info))
        };
        if lacks || (!family.decodes_enums() && named.iter().any(lacking_enum)) {
            // (A leaf the family does not decode by its name, as the
            // checker names it: `Bytes` of `List(Bytes)`.)
            let part = match family.lacks(Typed(&*self, ty)) {
                Some(leaf) => leaf.to_string(),
                None => shown_short(&**rt, &seen.field(ty)),
            };
            return Err(Lack::Part(part, false));
        }
        let seen = &mut *self.seen;
        Ok((named.into_iter())
            .filter(|(ty, _)| rt.type_info(*ty).is_some())
            .map(|(ty, args)| seen.add(Node::Applied(ty, args)))
            .collect())
    }

    fn by_impl(&mut self, at: u32) -> ByImpl {
        let (ty, args) = self.instance(at);
        match self.seen.written(self.rt, ty, args) {
            Impl::None => ByImpl::None,
            Impl::Slot(_) => {
                self.written = true;
                ByImpl::Fits
            }
            Impl::Unfit => ByImpl::Unfit,
        }
    }

    fn shown(&self, ty: u32) -> std::string::String {
        shown_short(&**self.rt, &self.seen.field(ty))
    }

    fn unfit(&mut self, at: u32, _field: u32) -> Lack {
        let (ty, args) = self.instance(at);
        let args = args.iter().map(|arg| self.seen.field(*arg)).collect();
        self.rt.unfit(ty, args)
    }

    fn grows(&mut self, at: u32) -> bool {
        type_grows(self.rt, self.seen, self.instance(at).0)
    }

    /// What a type reads is asked once per type and walk.
    fn past(&mut self, at: u32) -> (bool, bool) {
        let (id, args) = self.instance(at);
        let (rt, args) = (self.rt, args.to_vec());
        let seen = &mut *self.seen;
        let read = match seen.read.get(&id) {
            Some(read) => read.clone(),
            None => {
                let fields = |at: TypeId| {
                    if seen.written(rt, at, &[]) != Impl::None {
                        return None;
                    }
                    let info = rt.type_info(at)?;
                    Some(
                        fields_of(&info)
                            .into_iter()
                            .map(|(_, f)| f.clone())
                            .collect(),
                    )
                };
                let read: std::rc::Rc<[bool]> =
                    crate::builtins::registry::decoding::read_params(id, args.len(), &fields)
                        .into();
                seen.read.insert(id, read.clone());
                read
            }
        };
        let reached: Vec<u32> = (args.iter().zip(read.iter()))
            .filter(|(_, read)| **read)
            .map(|(arg, _)| *arg)
            .collect();
        let large = seen.size_of(&reached) > ARGUMENT_SIZE_LIMIT;
        let deep = (reached.iter()).any(|arg| seen.counts[*arg as usize].1 > ARGUMENT_DEPTH_LIMIT);
        (large, large || deep)
    }

    fn unfilled(&mut self, at: u32, field: usize, ty: u32, why: Lack) -> Unfilled {
        let (id, args) = self.instance(at);
        let (rt, seen) = (self.rt, &*self.seen);
        // (Of a type that grows: the field as its type declares it, as the
        // checker names it; but a field whose declared type is a parameter,
        // `v: a`, holds the growing type, named as it holds it.)
        let unfilled = |info: &TypeInfo| {
            let (name, declared) = fields_of(info)[field];
            let grows = matches!(why, Lack::Grows);
            let field_type = match grows && !matches!(declared, FieldType::Param(_)) {
                true => shown_short(&**rt, declared),
                false => shown_short(&**rt, &seen.field(ty)),
            };
            Unfilled {
                record: match grows {
                    true => info.name.clone(),
                    false => shown_at(rt, seen, info, args),
                },
                field: name.clone(),
                in_variant: matches!(info.shape, Shape::Enum(_)),
                field_type,
                why,
                nested: false,
            }
        };
        (self.with_info(id, unfilled)).expect("a type with fields")
    }
}

/// The fields of the record or enum type `ty`, each by its name or by its
/// variant's, in the order it declares them (each variant's in turn).
fn fields_of(ty: &TypeInfo) -> Vec<(&std::string::String, &FieldType)> {
    match &ty.shape {
        Shape::Record(fields) => fields.iter().map(|(name, field)| (name, field)).collect(),
        Shape::Enum(variants) => (variants.iter())
            .flat_map(|v| v.fields.iter().map(move |field| (&v.name, field)))
            .collect(),
        Shape::Opaque | Shape::Applied(_) => Vec::new(),
    }
}

/// The first field of a field of type `field_type` that `family` has no
/// decoder for (`decoding::in_field`): the field itself (`Err`, why), or
/// a field of a record or enum type it names.
/// With whether the walk met a part a written impl decodes.
fn lacking(
    rt: &Reader,
    family: Family,
    field_type: u32,
    seen: &mut Seen,
) -> (Option<Result<Unfilled, Lack>>, bool) {
    let types = &mut Walked {
        rt,
        seen,
        top: None,
        written: false,
    };
    let walk = &mut Instances::default();
    let judged = (false, false);
    let found = crate::builtins::registry::decoding::in_field(
        types,
        (field_type, false),
        family,
        judged,
        walk,
        &mut Vec::new(),
    );
    (found, types.written)
}

/// The first field of the record or enum type `ty` at its type
/// arguments `args`, or of a type a field names, that `family` has no
/// decoder for (`decoding::unfilled`); or why no decoder has the type
/// itself (`Err`: impls are written for other instantiations of it).
/// With whether a written impl decodes it or a part the walk met.
fn lacking_in(
    rt: &Reader,
    family: Family,
    ty: &TypeInfo,
    args: &[u32],
    seen: &mut Seen,
) -> (Option<Result<Unfilled, Lack>>, bool) {
    match seen.written(rt, ty.id, args) {
        Impl::Slot(_) => return (None, true),
        Impl::Unfit => {
            let args = args.iter().map(|arg| seen.field(*arg)).collect();
            return (Some(Err(rt.unfit(ty.id, args))), false);
        }
        Impl::None => {}
    }
    let at = seen.add(Node::Applied(ty.id, args.into()));
    let types = &mut Walked {
        rt,
        seen,
        top: Some(ty),
        written: false,
    };
    let walk = &mut Instances::default();
    let found = crate::builtins::registry::decoding::unfilled(
        types,
        at,
        family,
        (false, false),
        walk,
        &mut Vec::new(),
    );
    (found.map(Ok), types.written)
}

/// The record or enum type `ty` at its type arguments `args` (none for
/// a type without parameters), written short.
fn shown_at(rt: &Reader, seen: &Seen, ty: &TypeInfo, args: &[u32]) -> std::string::String {
    match args.is_empty() {
        true => ty.name.clone(),
        false => {
            let args = args.iter().map(|arg| seen.field(*arg)).collect();
            shown_short(&**rt, &FieldType::Applied(ty.id, args))
        }
    }
}

/// The message of the error of a decoder of `family` given the record or
/// enum type `ty` at its type arguments `args` (none for a type without
/// parameters) to decode into, if a field no decoder fills is in it (or
/// in a record or enum type it names): whatever the document holds.
#[cfg(any(test, feature = "postgres"))]
pub(crate) fn record_refusal(
    rt: &Reader,
    family: Family,
    ty: &TypeInfo,
    args: &[FieldType],
) -> Option<std::string::String> {
    record_judged(rt, family, ty, args).refusal
}

/// What a decoder of a family finds of a type given to it before it
/// reads a document ([`judged`]).
#[derive(Clone, Default)]
pub(crate) struct Judged {
    /// The message of its refusal, if a field no decoder fills is in the
    /// type, or no decoder has the type: whatever the document holds, an
    /// empty one too.
    pub(crate) refusal: Option<std::string::String>,
    /// Whether a written impl decodes the type or a part of it: a first
    /// reading of a document then only finds the parts.
    pub(crate) written: bool,
}

/// What the walk of a decoded type found (`lacking`, `lacking_in`), as
/// the refusal of the type written `whole` says it.
fn refusal_of(
    found: Option<Result<Unfilled, Lack>>,
    whole: impl FnOnce() -> std::string::String,
) -> Option<std::string::String> {
    Some(match found? {
        Ok(unfilled) => unfilled.refusal(&whole()),
        Err(lack) => format!("cannot decode `{}`: {}", whole(), lack.reason()),
    })
}

/// [`judged`] of the record or enum type `ty` at its type arguments
/// `args` (none for a type without parameters).
fn record_judged(rt: &Reader, family: Family, ty: &TypeInfo, args: &[FieldType]) -> Judged {
    let decide = || {
        let mut seen = Seen::default();
        let args: Vec<u32> = args.iter().map(|arg| seen.at(arg, &[])).collect();
        let (found, written) = lacking_in(rt, family, ty, &args, &mut seen);
        let refusal = refusal_of(found, || shown_at(rt, &seen, ty, &args));
        Judged { refusal, written }
    };
    // (Walked once per type and family: see `Runtime::refusals`; with
    // the impls a program wrote, or at a generic type's arguments, once
    // per type at them, family and impls: `Runtime::value_refusals`.)
    if rt.impls.is_some() || !args.is_empty() {
        let at = match (args.is_empty(), &ty.shape) {
            (false, _) => FieldType::Applied(ty.id, args.to_vec()),
            (true, Shape::Enum(_)) => FieldType::Enum(ty.id),
            (true, _) => FieldType::Record(ty.id),
        };
        return known(rt, (at, family, rt.impls.is_some()), decide);
    }
    let (at, of) = (ty.id.0.0 as usize, family as usize);
    if let Some(Some(refusal)) = rt.refusals.read().get(at).map(|known| &known[of]) {
        let refusal = refusal.clone();
        return Judged {
            refusal,
            written: false,
        };
    }
    let found = decide();
    let mut refusals = rt.refusals.write();
    if refusals.len() <= at {
        refusals.resize(at + 1, Default::default());
    }
    refusals[at][of] = Some(found.refusal.clone());
    found
}

/// What the decoders found of the type of `key` (`Runtime::value_refusals`),
/// `decide`d the first time.
fn known(rt: &Reader, key: (FieldType, Family, bool), decide: impl FnOnce() -> Judged) -> Judged {
    if let Some(found) = rt.value_refusals.read().get(&key) {
        return found.clone();
    }
    let found = decide();
    rt.value_refusals.write().insert(key, found.clone());
    found
}

/// What a decoder of `family` given `target` finds of the type before it
/// reads a document: one walk of it, once per type, family and impls.
pub(crate) fn judged(rt: &Reader, family: Family, target: &Target) -> Judged {
    let field_type = match target {
        Target::Record(ty) => return record_judged(rt, family, ty, &[]),
        Target::Value(field_type) => field_type,
    };
    // (A record or enum type, a generic one at its arguments: its fields
    // are the decoded type's own.)
    if let FieldType::Record(id) | FieldType::Enum(id) | FieldType::Applied(id, _) = field_type
        && let Some(info) = rt.type_info(*id)
    {
        let args = match field_type {
            FieldType::Applied(_, args) => &args[..],
            _ => &[],
        };
        return record_judged(rt, family, &info, args);
    }
    // (Walked once per type and family, and with or without the impls
    // the program wrote, which are its own until a program is taken in
    // anew.)
    known(rt, (field_type.clone(), family, rt.impls.is_some()), || {
        let mut seen = Seen::default();
        let id = seen.at(field_type, &[]);
        match lacking(rt, family, id, &mut seen) {
            // (A type argument that is no record or enum is one the family
            // decodes: `target` took it. Its walk stopped there: a part
            // of it may be an impl's. But an Option in an Option in the
            // type itself, of `List(Option(a))` an impl's method gives the
            // decoder at `a` an Option, is refused in the checker's words;
            // another part the family lacks there is the container a
            // decoder makes itself, the list of a CSV text's rows.)
            (Some(Err(lack)), _)
                if !matches!(&lack, Lack::Nested(_))
                    && !matches!(&lack, Lack::Part(part, _) if part == OPTION_IN_OPTION) =>
            {
                Judged {
                    refusal: None,
                    written: rt.impls.is_some(),
                }
            }
            (found, written) => Judged {
                refusal: refusal_of(found, || shown_short(&**rt, field_type)),
                written,
            },
        }
    })
}

/// The message of the error of a decoder of `family` given `target`, if
/// a field no decoder fills is in the type ([`judged`]).
#[cfg(test)]
pub(crate) fn refusal(rt: &Reader, family: Family, target: &Target) -> Option<std::string::String> {
    judged(rt, family, target).refusal
}

/// What the decoders decided of the types given to them that are no
/// record or enum type without parameters, or with the impls a program
/// wrote (`Runtime::value_refusals`): of each type, with its family and
/// whether the decoder had the impls, what it found.
pub(crate) type KnownRefusals = std::collections::HashMap<(FieldType, Family, bool), Judged>;

/// The error a decoder of the format of `rules` gives for `target`, if
/// a field no decoder fills is in the type ([`refusal`]).
#[cfg(test)]
pub(crate) fn refused(rt: &Reader, rules: &Rules, target: &Target) -> Option<Value> {
    Some(refused_by(rules, refusal(rt, rules.family, target)?))
}

/// The error a decoder of the format of `rules` gives for a type it
/// refuses with `message`.
pub(crate) fn refused_by(rules: &Rules, message: std::string::String) -> Value {
    result(rules, Err(Error::Refused(message)))
}

/// Whether a decoder of `family` decodes a value of `field_type`, in the
/// record and enum types it names too.
#[cfg(feature = "postgres")]
pub(crate) fn decodes(rt: &Reader, family: Family, field_type: &FieldType) -> bool {
    let mut seen = Seen::default();
    let id = seen.at(field_type, &[]);
    lacking(rt, family, id, &mut seen).0.is_none()
}
/// The record type `id` a record field names, from the program's types.
fn field_record_type(rt: &Runtime, caller: &str, id: TypeId) -> Result<Arc<TypeInfo>, VmError> {
    rt.type_info(id)
        .ok_or_else(|| VmError::new(format!("{caller}: unknown record type")))
}

// ── The rules of a format ─────────────────────────────────────────

/// How a format's documents decode, where formats differ.
pub(crate) struct Rules {
    /// The builtin a record type in a document is looked up for: it
    /// starts the message of a type that is none.
    pub(crate) caller: &'static str,
    /// What a record and a map expect, the kind of a table.
    pub(crate) table: &'static str,
    /// What an enum expects: the string of a variant's name, or the
    /// table of a variant with fields.
    pub(crate) variant: &'static str,
    /// How a number that is no `Int` is told from one.
    pub(crate) numbers: Numbers,
    /// The family of decoders of the format, which says the field types
    /// it decodes.
    pub(crate) family: Family,
    /// The variants `TypeMismatch`, `MissingField` and `Other` of the
    /// format's error (`JsonError`, `TomlError`).
    pub(crate) errors: [BuiltinVariant; 3],
    /// Whether the format's errors end with the byte offset of their
    /// value in the text (json's and toml's do; csv's say a line and a
    /// column in their text).
    pub(crate) offsets: bool,
    /// The variant of the format's error for a key of a record's table
    /// that no field names, where the format refuses one (TOML, which
    /// people write by hand); `None` where such a key is skipped (JSON
    /// and CSV, which programs write and add to).
    pub(crate) unknown: Option<BuiltinVariant>,
    /// The format's error of the `JsonError` that a written
    /// `json.Decode` impl gave for a part `at` a path ([`at_part`]).
    pub(crate) from_impl: fn(&Value, &str) -> Value,
}

/// How a number that is no `Int` is told from one.
#[derive(PartialEq, Eq)]
pub(crate) enum Numbers {
    /// By its value (JSON has one kind of number): a number held as no
    /// `Int` is one with a fraction or out of `Int`'s range.
    Values,
    /// By its kind (TOML says which kind a number is): a float is no
    /// `Int`, whatever its value.
    Kinds,
}

/// `i64::MAX` is not exactly an `f64` (it rounds up to 2^63): the
/// bound of `Int`'s range that an `f64` can hold, exclusive.
pub(crate) const I64_MAX_PLUS_ONE: f64 = 9223372036854775808.0; // exact

// ── The decoder ─────────────────────────────────────────────────────

/// Why a document is no value of the type it is decoded into: one of the
/// format's error variants, made of it by [`Error::variant`].
#[derive(Debug)]
pub(crate) enum Error {
    /// `TypeMismatch(expected, actual)`: `actual` ends with the path.
    TypeMismatch(&'static str, std::string::String, Where),
    /// `MissingField(path)`: the missing field's own path; where is the
    /// table it is missing from.
    MissingField(std::string::String, Where),
    /// `Other(message)`.
    Other(std::string::String, Where),
    /// `UnknownField(path, expected)`: a key of a record's table that no
    /// field of the record names, where the format refuses one
    /// ([`Rules::unknown`]), and the keys the table takes.
    UnknownField(std::string::String, Vec<std::string::String>, Where),
    /// A value was present for a type no decoder exists for (the type as
    /// written): [`record`] turns it into an `Other` that names the field
    /// whose type it is.
    Unsupported(std::string::String),
    /// The error a written `json.Decode` impl gave for a part, as the
    /// format's error variant; where is the part.
    Given(Value, Where),
    /// `Other(message)` of a decoder's refusal of the type it is given,
    /// before it reads anything ([`refused_by`]): about the type, so of
    /// no place in the document, also where an impl gives it back for a
    /// part.
    Refused(std::string::String),
}

impl From<VmError> for Error {
    fn from(e: VmError) -> Self {
        Error::Other(e.message, Where::default())
    }
}

impl Error {
    /// The type mismatch of a value `at` a path that is `actual`.
    pub(crate) fn mismatch(expected: &'static str, actual: &str, at: &At) -> Error {
        Error::TypeMismatch(expected, format!("{actual}{}", at.suffix()), Where::of(at))
    }

    /// The `Other` of a value `at` a path: `message` ends with the path.
    fn other(message: impl std::fmt::Display, at: &At) -> Error {
        Error::Other(format!("{message}{}", at.suffix()), Where::of(at))
    }

    /// Where the error is in the document, for one that says.
    fn place_mut(&mut self) -> Option<&mut Where> {
        match self {
            Error::TypeMismatch(_, _, at)
            | Error::MissingField(_, at)
            | Error::Other(_, at)
            | Error::UnknownField(_, _, at)
            | Error::Given(_, at) => Some(at),
            Error::Unsupported(_) | Error::Refused(_) => None,
        }
    }

    /// The error with the byte offset of its value in the text a reader
    /// read, which `find` gives for the path of the value (and whether
    /// it is the key at its end that is meant).
    pub(crate) fn locate(&mut self, find: impl FnOnce(&[Seg], bool) -> usize) {
        if let Some(at) = self.place_mut() {
            at.offset = match at.exact {
                Some(offset) => offset,
                None => find(&at.path, at.key),
            };
        }
    }

    /// The error with the offset `offset` of its value, where the reader
    /// knows it, found instead of by its path ([`Error::locate`]).
    pub(crate) fn at_offset(mut self, offset: Option<usize>) -> Error {
        if let Some(at) = self.place_mut() {
            at.exact = offset;
        }
        self
    }

    /// The error with the line and the column of its offset in `text`,
    /// the text its offset was found in ([`Error::locate`]).
    pub(crate) fn count_lines(&mut self, text: &[u8]) {
        if let Some(at) = self.place_mut() {
            (at.line, at.column) = line_column(text, at.offset);
        }
    }

    /// The error with its offset `by` bytes later: of a text read after
    /// as many bytes (a byte order mark).
    pub(crate) fn shift(&mut self, by: usize) {
        if let Some(at) = self.place_mut() {
            at.offset += by;
        }
    }

    /// The variant of the error of the format of `rules`.
    pub(crate) fn variant(self, rules: &Rules) -> Value {
        let [mismatch, missing, other] = rules.errors;
        let string = |s: std::string::String| Value::string(s);
        // (The offset, the line and the column, last, where the format's
        // errors have them.)
        let fields = |mut fields: Vec<Value>, at: &Where| {
            if rules.offsets {
                fields.extend(place(at.offset, at.line, at.column));
            }
            fields
        };
        match self {
            Error::TypeMismatch(expected, actual, at) => {
                let actual = ending_with(actual, &at);
                Value::variant(mismatch, fields(vec![Value::string(expected), actual], &at))
            }
            Error::MissingField(path, at) => {
                Value::variant(missing, fields(vec![made(path, 0)], &at))
            }
            Error::Other(message, at) => {
                let message = ending_with(message, &at);
                Value::variant(other, fields(vec![message], &at))
            }
            Error::UnknownField(path, expected, at) => match rules.unknown {
                Some(unknown) => {
                    let expected = Value::list(expected.into_iter().map(string).collect());
                    Value::variant(unknown, fields(vec![string(path), expected], &at))
                }
                // (Only a format that refuses such a key has the error.)
                None => Value::variant(
                    other,
                    fields(vec![string(format!("unknown field {path}"))], &at),
                ),
            },
            Error::Refused(message) => {
                let ascii = crate::value::Ascii::of(&message);
                let message = Value::String(message.into(), ascii.marked(REFUSAL));
                Value::variant(other, fields(vec![message], &Where::default()))
            }
            // An impl's error is placed at its part: what offset, line
            // and column the impl gave, it read no text.
            Error::Given(error, at) => match &error {
                Value::Variant(given) if rules.offsets && given.fields().len() >= 3 => {
                    let mut fields = given.fields().to_vec();
                    let own = fields.len() - 3;
                    fields.truncate(own);
                    fields.extend(place(at.offset, at.line, at.column));
                    Value::variant(given.tag(), fields)
                }
                _ => error,
            },
            // (Only a record's field holds such a type, and `record`
            // names it: this is the fallback.)
            Error::Unsupported(declared) => Value::variant(
                other,
                fields(
                    vec![string(format!(
                        "a value of type {declared} cannot be decoded"
                    ))],
                    &Where::default(),
                ),
            ),
        }
    }
}

/// The 1-based line and the 1-based column, counted in characters, of
/// the byte `offset` of `text` (as silt's own errors count them); a
/// byte order mark at the start is no column. An offset past the end is
/// the end.
pub(crate) fn line_column(text: &[u8], offset: usize) -> (usize, usize) {
    let before = &text[..offset.min(text.len())];
    let line_start = before
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |at| at + 1);
    let line = 1 + before.iter().filter(|b| **b == b'\n').count();
    let mut part = &before[line_start..];
    if line_start == 0 {
        part = part.strip_prefix("\u{feff}".as_bytes()).unwrap_or(part);
    }
    // (A byte that starts a character: no continuation byte.)
    let column = 1 + part.iter().filter(|b| (**b & 0xC0) != 0x80).count();
    (line, column)
}

/// The last three fields of a `JsonError` and a `TomlError`: the byte
/// `offset` and its `line` and `column` (0 and 0 where it has no place
/// in a text).
pub(crate) fn place(offset: usize, line: usize, column: usize) -> [Value; 3] {
    let int = |n: usize| Value::Int(i64::try_from(n).unwrap_or(i64::MAX));
    [int(offset), int(line), int(column)]
}

/// The place of an error of no place in a text: `toml.stringify`'s, or
/// one of a `json.Value` (`json.decode`).
pub(crate) const NO_PLACE: [Value; 3] = [Value::Int(0), Value::Int(0), Value::Int(0)];

/// `Ok` of the value `decoded`, or `Err` of its error in the format of
/// `rules`.
pub(crate) fn result(rules: &Rules, decoded: Result<Value, Error>) -> Value {
    match decoded {
        Ok(value) => Value::variant(bv::OK, [value]),
        Err(e) => Value::variant(bv::ERR, [e.variant(rules)]),
    }
}

/// `Err` of the `Other` of `message` in the format of `rules`, of no
/// place in a text (`toml.stringify`'s, or one of a `json.Value`).
pub(crate) fn other_err(rules: &Rules, message: impl Into<std::string::String>) -> Value {
    result(rules, Err(Error::Other(message.into(), Where::default())))
}

/// How the error of the format `format` (json's `JsonError`, toml's
/// `TomlError`) shows the variant `tag` with `fields`: `None` if they
/// are no variant of it. (Only a `TomlError` is an `UnknownField`.)
pub(crate) fn error_text(format: &str, tag: &str, fields: &[Value]) -> Option<std::string::String> {
    // Where the error is: ` at line 2, column 5`, nothing for one of no
    // place in a text (line 0).
    let at = |line: &i64, column: &i64| match line {
        0 => std::string::String::new(),
        line => format!(" at line {line}, column {column}"),
    };
    use Value::{Int, List, String};
    Some(match (tag, fields) {
        ("Syntax", [String(m, _), Int(_), Int(line), Int(column)]) => {
            format!("{format} syntax error{}: {m}", at(line, column))
        }
        (
            "TypeMismatch",
            [
                String(exp, _),
                String(act, _),
                Int(_),
                Int(line),
                Int(column),
            ],
        ) => {
            let at = at(line, column);
            format!("{format} type mismatch{at}: expected {exp}, got {act}")
        }
        ("MissingField", [String(n, _), Int(_), Int(line), Int(column)]) => {
            format!("{format} missing field{}: {n}", at(line, column))
        }
        ("Other", [String(m, _), Int(_), Int(line), Int(column)]) => match line {
            0 => m.to_string(),
            _ => format!("{format} error{}: {m}", at(line, column)),
        },
        ("UnknownField", [String(n, _), List(expected), Int(_), Int(line), Int(column)]) => {
            let expected = super::toml::expected_keys(expected);
            format!(
                "{format} unknown field{}: {n}, {expected}",
                at(line, column)
            )
        }
        _ => return None,
    })
}

/// What the type argument of a decoding builtin names, as its decoder
/// decodes it.
pub(crate) enum Target<'a> {
    /// A primitive type, or `json.Value`: decoded as a field of the type
    /// is.
    Value(FieldType),
    /// A record type of the program.
    Record(&'a Arc<TypeInfo>),
}

impl Target<'_> {
    /// The type a decoder decodes the document as: of the elements a
    /// `toml.parse_list` decodes, of the values a `toml.parse_map` decodes.
    pub(crate) fn element(&self) -> FieldType {
        match self {
            Target::Value(field_type) => field_type.clone(),
            Target::Record(ty) => FieldType::Record(ty.id),
        }
    }
}

/// A decoding builtin as its body names it: what it decodes is its
/// registry row's [`Decoding`], looked up once.
///
/// [`Decoding`]: super::registry::Decoding
pub(crate) struct Decoder {
    /// Its name as a program calls it (`json.parse`), which begins its
    /// errors.
    pub(crate) name: &'static str,
    decoding: OnceLock<Option<super::registry::Decoding>>,
}

impl Decoder {
    pub(crate) const fn new(name: &'static str) -> Decoder {
        Decoder {
            name,
            decoding: OnceLock::new(),
        }
    }

    /// What its registry row says it decodes.
    fn decoding(&self) -> Option<super::registry::Decoding> {
        *self
            .decoding
            .get_or_init(|| registry().named(self.name).and_then(|row| row.decoding))
    }
}

/// What the type argument `ty` of the decoding builtin `decoder` names:
/// a type its registry row's [`Decoding`] says it decodes into, or the
/// error of the program. (The checker refuses the others wherever a
/// program gives one, `Pred::Builtin`: this is the decoders' guard.)
///
/// [`Decoding`]: super::registry::Decoding
pub(crate) fn target<'a>(decoder: &Decoder, ty: Type<'a>) -> Result<Target<'a>, VmError> {
    let caller = decoder.name;
    let decoding = decoder
        .decoding()
        .ok_or_else(|| VmError::new(format!("{caller} decodes no type")))?;
    // (The texts of the errors are written only for an error.)
    let accepted = || decoding.type_arguments(str::to_string, str::to_string);
    // A row is decoded into a record of its columns: the error says what
    // the type is not.
    let not_a_row = |name: &str| {
        VmError::new(format!(
            "{caller}: a row decodes into {}, not {name}; {ROW_TYPE_HELP}",
            accepted()
        ))
    };
    match ty {
        Type::Field(field_type) if decoding.primitives => Ok(Target::Value(field_type)),
        // A generic record or enum type at its arguments (`Box(Int)`),
        // which a decoder of records decodes as it does a record type.
        Type::Field(field_type @ FieldType::Applied(..)) => Ok(Target::Value(field_type)),
        Type::Field(field_type) => Err(match decoding.family.rows() {
            true => not_a_row(&field_type.shown(&|_| std::string::String::new())),
            false => VmError::new(format!("{caller}: type argument must be {}", accepted())),
        }),
        Type::Named(ty) if ty.id == ty::JSON_VALUE && decoding.json_value() => {
            Ok(Target::Value(FieldType::JsonValue))
        }
        // (A date, a time, a URL: as in a field, where a decoder takes a
        // field's type.)
        Type::Named(ty)
            if decoding.primitives
                && let Some(leaf) = super::registry::decoding::named_leaf(ty.id)
                && decoding.family.lacks(&leaf).is_none() =>
        {
            Ok(Target::Value(leaf))
        }
        Type::Named(ty) if decoding.family.decodes_enums() && decodable_enum(ty) => {
            Ok(Target::Value(FieldType::Enum(ty.id)))
        }
        Type::Named(ty) => match decodable_record(caller, ty) {
            Ok(_) => Ok(Target::Record(ty)),
            Err(_) if decoding.family.rows() => Err(not_a_row(&ty.name)),
            Err(e) => Err(e),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A type the program never names, an Option in an Option an impl's
    /// method gives a decoder at the top (the checker refuses what it
    /// sees of it), is refused before the document is read, and the
    /// type, a tuple doubled twelve times, is written short.
    #[test]
    fn an_option_in_an_option_at_the_top_is_refused_and_written_short() {
        let vm = crate::vm::Vm::new(crate::vm::HostIo::process());
        let reader = Reader::new(&vm.runtime);
        let mut doubled = FieldType::Int;
        for _ in 0..12 {
            doubled = FieldType::Tuple(vec![doubled.clone(), doubled]);
        }
        let ty = FieldType::Option(Box::new(FieldType::Option(Box::new(doubled))));
        let target = Target::Value(ty);
        for family in [Family::Json, Family::Toml] {
            let text = refusal(&reader, family, &target).expect("refused");
            assert!(
                text.starts_with("cannot decode `Option(Option(((((("),
                "{text}"
            );
            assert!(
                text.ends_with(": an Option in an Option has no decoder"),
                "{text}"
            );
            assert!(text.len() < 600, "{} chars: {text}", text.len());
        }
        // (The list of rows a CSV decoder makes itself is no part it
        // refuses.)
        let rows = Target::Value(FieldType::List(Box::new(FieldType::Int)));
        assert_eq!(refusal(&reader, Family::Csv, &rows), None);
    }

    /// A time and a datetime are read with a fraction of a second up to
    /// nanoseconds, as silt shows them, and without one.
    #[test]
    fn times_are_read_with_a_fraction_of_a_second() {
        let time = |s: &str| parse_time(s).map(|t| t.to_string()).ok();
        assert_eq!(time("13:14:15.250000000").as_deref(), Some("13:14:15.250"));
        assert_eq!(
            time("13:14:15.123456789").as_deref(),
            Some("13:14:15.123456789")
        );
        assert_eq!(time("13:14:15").as_deref(), Some("13:14:15"));
        assert_eq!(time("13:14").as_deref(), Some("13:14:00"));
        assert_eq!(time("13:14:15.").as_deref(), None);
        let datetime = |s: &str| parse_datetime(s).map(|t| t.to_string()).ok();
        assert_eq!(
            datetime("2026-10-19T13:14:15.5").as_deref(),
            Some("2026-10-19 13:14:15.500")
        );
        assert_eq!(
            datetime("2026-10-19 13:14:15.5+02:00").as_deref(),
            Some("2026-10-19 11:14:15.500")
        );
        assert_eq!(
            datetime("2026-10-19T13:14").as_deref(),
            Some("2026-10-19 13:14:00")
        );
        assert_eq!(datetime("2026-10-19").as_deref(), None);
        // A year as silt shows it: five digits without a sign, or a sign.
        let date = |s: &str| parse_date(s).map(|d| d.to_string()).ok();
        assert_eq!(date("12026-01-02").as_deref(), Some("+12026-01-02"));
        assert_eq!(date("-001-01-02").as_deref(), Some("-0001-01-02"));
        assert_eq!(date("2026-1-2").as_deref(), Some("2026-01-02"));
        assert_eq!(date("02026-01-02").as_deref(), None);
        assert_eq!(date("002026-01-02").as_deref(), None);
        assert_eq!(datetime("02026-01-02T03:04").as_deref(), None);
        assert_eq!(
            datetime("12026-01-02T03:04").as_deref(),
            Some("+12026-01-02 03:04:00")
        );
    }

    /// A second 60, a leap second, is refused by both readers, at any
    /// minute, with a fraction and with an offset; second 59 is read.
    #[test]
    fn a_leap_second_is_refused() {
        let leap = || Err(Unread::Value(LEAP_SECOND.to_string()));
        assert_eq!(parse_time("23:59:60"), leap());
        assert_eq!(parse_time("12:30:60.5"), leap());
        assert!(parse_time("23:59:59.999999999").is_ok());
        for s in [
            "2016-12-31T23:59:60",
            "2016-12-31 23:59:60.5",
            "2016-12-31T23:59:60Z",
            "2017-01-01T00:59:60+01:00",
        ] {
            assert_eq!(parse_datetime(s), Err(leap_datetime_message(s)), "{s}");
        }
        assert!(parse_datetime("2016-12-31T23:59:59").is_ok());
    }

    /// The TOML document of the same shape as the JSON document `json`:
    /// a member that is `null` is left out, as TOML has no null.
    fn toml_of(json: &serde_json::Value) -> Option<::toml::Value> {
        use ::toml::Value as T;
        use serde_json::Value as J;
        Some(match json {
            J::Null => return None,
            J::Bool(b) => T::Boolean(*b),
            J::Number(n) => match n.as_i64() {
                Some(n) => T::Integer(n),
                None => T::Float(n.as_f64()?),
            },
            J::String(s) => T::String(s.clone()),
            J::Array(items) => T::Array(items.iter().filter_map(toml_of).collect()),
            J::Object(members) => T::Table(
                members
                    .iter()
                    .filter_map(|(key, value)| Some((key.clone(), toml_of(value)?)))
                    .collect(),
            ),
        })
    }

    /// What a decoder made of a document, as far as two formats agree on
    /// it: the value; or the kind of the error, with the path it ends
    /// with (and the whole message of an `Other`).
    fn outcome(decoded: Result<Value, Error>) -> String {
        let path = |text: &str| match text.rsplit_once(" at ") {
            Some((_, path)) => path.to_string(),
            None => "(top)".to_string(),
        };
        match decoded {
            Ok(value) => format!("{value}"),
            Err(Error::TypeMismatch(_, actual, _)) => format!("TypeMismatch at {}", path(&actual)),
            Err(Error::MissingField(at, _)) => format!("MissingField {at}"),
            Err(Error::Other(message, _)) => format!("Other {message}"),
            Err(Error::UnknownField(at, _, _)) => format!("UnknownField {at}"),
            Err(Error::Unsupported(declared)) => format!("Unsupported {declared}"),
            Err(Error::Given(error, _)) => format!("Given {error}"),
            Err(Error::Refused(message)) => format!("Refused {message}"),
        }
    }

    /// What the decoder makes of the JSON text `text` and of the TOML
    /// text `toml` as a value of `expected`.
    fn decoded(rt: &Reader, expected: &FieldType, json: &str, toml: &str) -> [String; 2] {
        let parts = seed::Parts::finding();
        let from_json = match seed::json_text(rt, expected, json.as_bytes(), &NO_KEYS, &parts) {
            Ok(decoded) => outcome(decoded),
            Err(e) => format!("Syntax {e}"),
        };
        let top = seed::Top::One(expected);
        let from_toml = match crate::builtins::toml::read_text(rt, &top, toml, &parts) {
            Ok(decoded) => outcome(decoded),
            Err(result) => format!("Syntax {result}"),
        };
        [from_json, from_toml]
    }

    /// A document written in JSON and the same document in TOML decode
    /// alike into a record and a map: to the same value, or to an error
    /// of the same kind at the same path. Where the formats differ on
    /// purpose (a whole float, a datetime literal, null, `json.Value`)
    /// each does what its documentation says.
    /// A decoder decides of a type given to it that is no record or enum
    /// type without parameters once per family
    /// (`Runtime::value_refusals`): the walk of a generic type looks
    /// into every instance its fields hold, at its arguments, and a
    /// program may decode one such type on every call.
    #[test]
    fn a_decoder_decides_of_a_generic_type_once() {
        use crate::defs::DefId;
        use FieldType as F;
        let vm = crate::vm::Vm::new(crate::vm::HostIo::process());
        let rt = &Reader::new(&vm.runtime);
        let boxed =
            TypeInfo::new_record(TypeId(DefId(9010)), "Box", vec![("v".into(), F::Param(0))]);
        rt.types.lock().insert(boxed.clone());
        for (arg, refused) in [(F::Int, false), (F::Bytes, true)] {
            let target = Target::Value(F::Applied(boxed.id, vec![arg]));
            let first = refusal(rt, Family::Json, &target);
            assert_eq!(first.is_some(), refused, "{first:?}");
            assert_eq!(refusal(rt, Family::Json, &target), first);
            assert_eq!(refusal(rt, Family::Toml, &target), first);
        }
        assert_eq!(rt.value_refusals.read().len(), 4);
    }

    /// The walk for a field no decoder fills meets each type once, by
    /// its id: at the decoders' bounds (2,047 instances, each at
    /// arguments of 2,047 types, the type of the golden
    /// `a_type_at_the_decoders_bounds_is_checked_in_a_moment`) it costs
    /// about what it costs at arguments of 31 types, where giving every
    /// instance its arguments afresh cost seconds. So with the impls a
    /// program wrote too, which it asks of each instance at its arguments
    /// (`json.parse` reads with them, whether the program wrote any).
    #[test]
    fn a_walk_at_the_decoders_bounds_costs_what_it_costs_at_small_arguments() {
        use crate::defs::DefId;
        use FieldType as F;
        let vm = crate::vm::Vm::new(crate::vm::HostIo::process());
        let rt = &Reader::new(&vm.runtime);
        let boxed = |at: u32, name: &str| {
            TypeInfo::new_record(TypeId(DefId(at)), name, vec![("v".into(), F::Param(0))])
        };
        let (l, r) = (boxed(9120, "L"), boxed(9121, "R"));
        // (`T(k)(a) { l: T(k+1)(L(a)), r: T(k+1)(R(a)) }`, `T10(a) { v: a }`.)
        let mut levels = vec![boxed(9110, "T10")];
        for k in (0..10).rev() {
            let next = levels.last().expect("a level").id;
            let at = |w: TypeId| F::Applied(next, vec![F::Applied(w, vec![F::Param(0)])]);
            let fields = vec![("l".into(), at(l.id)), ("r".into(), at(r.id))];
            levels.push(TypeInfo::new_record(
                TypeId(DefId(9100 + k)),
                &format!("T{k}"),
                fields,
            ));
        }
        let top = levels.last().expect("a level").id;
        for ty in [l, r].into_iter().chain(levels) {
            rt.types.lock().insert(ty);
        }
        let doubled = |depth| (0..depth).fold(F::Int, |t, _| F::Tuple(vec![t.clone(), t]));
        let none = |_, _: &dyn Arguments| Impl::None;
        let with_impls = &Reader::with_written(&vm.runtime, &none);
        let cost = |rt: &Reader, depth| {
            let target = Target::Value(F::Applied(top, vec![doubled(depth)]));
            (0..3)
                .map(|_| {
                    rt.value_refusals.write().clear();
                    let start = std::time::Instant::now();
                    assert_eq!(refusal(rt, Family::Json, &target), None);
                    start.elapsed()
                })
                .min()
                .expect("three walks")
        };
        for rt in [rt, with_impls] {
            let (small, large) = (cost(rt, 4), cost(rt, 10));
            assert!(
                large < small * 4,
                "{large:?} at arguments of 2,047 types, {small:?} at 31"
            );
        }
    }

    /// A written impl's pattern fits the walk's view of an instance's
    /// arguments, by their ids, as it fits the types themselves.
    #[test]
    fn a_pattern_fits_the_walks_ids_as_it_fits_the_types() {
        use crate::defs::DefId;
        use FieldType as F;
        let b = TypeId(DefId(9130));
        let c = TypeId(DefId(9131));
        let set = |t: F| F::NoDecoder(crate::types::TypeRef::builtin("Set").id, vec![t]);
        let map = |k: F, v: F| F::NoDecoder(F::map_head(), vec![k, v]);
        let one = |t: F| Box::new(t);
        let types = vec![
            F::Int,
            F::String,
            F::Param(0),
            F::Record(b),
            F::List(one(F::Int)),
            F::Option(one(F::String)),
            F::Map(one(F::Int)),
            F::KeyedMap(0, one(F::Int)),
            F::Tuple(vec![F::Int, F::String]),
            F::Applied(b, vec![F::Int]),
            F::Applied(b, vec![F::List(one(F::Int))]),
            set(F::Int),
            set(F::Record(b)),
            set(F::Record(c)),
            map(F::Int, F::Int),
            F::Applied(b, vec![set(F::Record(c))]),
        ];
        let patterns = (types.iter().cloned()).chain([
            F::List(one(F::Param(0))),
            F::Map(one(F::Param(1))),
            F::Applied(b, vec![F::Param(0)]),
            F::Applied(b, vec![F::List(one(F::Param(0)))]),
            F::Tuple(vec![F::Param(0), F::String]),
            set(F::Param(0)),
            map(F::Int, F::Param(0)),
            F::KeyedMap(0, one(F::Param(1))),
            F::Applied(b, vec![set(F::Record(b))]),
            F::Unsupported("Set(Int)".into()),
        ]);
        let mut seen = Seen::default();
        for actual in &types {
            let id = seen.at(actual, &[]);
            for pattern in patterns.clone() {
                let by_id = (&seen, &[id][..]).fit(0, &pattern);
                assert_eq!(by_id, pattern.fits(actual), "{pattern:?} of {actual:?}");
            }
        }
        // A part no decoder has is fitted by its type and its parts, as
        // the checker unifies them: a set of one record type is no set of
        // another of the same name, a set of a type parameter is a set of
        // any type, a map keyed by a type parameter is one of any keys.
        assert!(
            !F::Applied(b, vec![set(F::Record(b))]).fits(&F::Applied(b, vec![set(F::Record(c))]))
        );
        assert!(set(F::Param(0)).fits(&set(F::Record(c))));
        assert!(!set(F::Int).fits(&map(F::Int, F::Int)));
        assert!(F::KeyedMap(0, one(F::Param(1))).fits(&map(F::Int, F::Int)));
        assert!(F::KeyedMap(0, one(F::Param(1))).fits(&F::Map(one(F::Int))));
        assert!(!map(F::Int, F::Param(0)).fits(&F::Map(one(F::Int))));
        // (A type known by its text alone fits no type, that text too.)
        assert!(!F::Unsupported("Set(Int)".into()).fits(&F::Unsupported("Set(Int)".into())));
    }

    #[test]
    fn json_and_toml_decode_a_document_of_one_shape_alike() {
        use crate::defs::DefId;
        use FieldType as F;
        let vm = crate::vm::Vm::new(crate::vm::HostIo::process());
        let rt = &Reader::new(&vm.runtime);
        let inner = TypeInfo::new_record(
            TypeId(DefId(9001)),
            "Inner",
            vec![
                ("n".into(), F::Int),
                ("tag".into(), F::Option(Box::new(F::String))),
            ],
        );
        let cfg = TypeInfo::new_record(
            TypeId(DefId(9002)),
            "Cfg",
            vec![
                ("name".into(), F::String),
                ("inner".into(), F::Record(inner.id)),
                ("xs".into(), F::List(Box::new(F::Int))),
                ("m".into(), F::Map(Box::new(F::Float))),
                ("t".into(), F::Tuple(vec![F::Int, F::String])),
                ("d".into(), F::Date),
                ("tm".into(), F::Time),
                ("at".into(), F::DateTime),
                ("o".into(), F::Option(Box::new(F::Bool))),
                ("rows".into(), F::List(Box::new(F::Record(inner.id)))),
            ],
        );
        let bytes = TypeInfo::new_record(
            TypeId(DefId(9003)),
            "B",
            vec![("b".into(), F::List(Box::new(F::Bytes)))],
        );
        rt.types.lock().insert(inner.clone());
        rt.types.lock().insert(cfg.clone());
        // Each document as JSON, with what both decoders make of it (a
        // value that is not the whole record by the fields it shows).
        let whole = r#"{"name": "x", "inner": {"n": 2}, "xs": [1, 2],
            "m": {"a": 1, "b c": 2.5}, "t": [1, "s"], "d": "2026-10-19",
            "tm": "12:30:00.25", "at": "2026-10-19T12:30:00+02:00",
            "rows": [{"n": 1, "tag": "a"}, {"n": 2}]}"#;
        let object = |text: &str| match serde_json::from_str(text).expect("JSON") {
            serde_json::Value::Object(members) => members,
            other => panic!("{other}"),
        };
        // The whole document with the members of `change` in its place,
        // a member that is null left out.
        let with = |change: &str| {
            let mut doc = object(whole);
            for (key, value) in object(change) {
                match value {
                    serde_json::Value::Null => doc.remove(&key),
                    value => doc.insert(key, value),
                };
            }
            serde_json::Value::Object(doc).to_string()
        };
        let records = [
            (
                with("{}"),
                "Cfg { name: \"x\", inner: Inner { n: 2, tag: None }, xs: [1, 2], \
                 m: #{ \"a\": 1.0, \"b c\": 2.5 }, t: (1, \"s\"), d: 2026-10-19, \
                 tm: 12:30:00.250, at: 2026-10-19T10:30:00, o: None, \
                 rows: [Inner { n: 1, tag: Some(\"a\") }, Inner { n: 2, tag: None }] }",
            ),
            (with(r#"{"o": true}"#), "o: Some(true)"),
            (
                with(r#"{"xs": [9223372036854775807, -1]}"#),
                "xs: [9223372036854775807, -1]",
            ),
            (with(r#"{"name": null}"#), "MissingField name"),
            (with(r#"{"name": true}"#), "TypeMismatch at name"),
            (with(r#"{"inner": 5}"#), "TypeMismatch at inner"),
            (with(r#"{"inner": {"n": "x"}}"#), "TypeMismatch at inner.n"),
            (with(r#"{"inner": {"n": 1.5}}"#), "TypeMismatch at inner.n"),
            (with(r#"{"inner": {"tag": "a"}}"#), "MissingField inner.n"),
            (with(r#"{"xs": [1, "a"]}"#), "TypeMismatch at xs[1]"),
            (with(r#"{"xs": {}}"#), "TypeMismatch at xs"),
            (with(r#"{"m": {"b c": "x"}}"#), "TypeMismatch at m[\"b c\"]"),
            (with(r#"{"m": []}"#), "TypeMismatch at m"),
            (with(r#"{"t": [1, 2]}"#), "TypeMismatch at t[1]"),
            (
                with(r#"{"t": [1, "s", 3]}"#),
                "Other expected an array of 2 elements for a tuple, got 3 at t",
            ),
            (
                with(r#"{"d": "2026-13-01"}"#),
                "Other invalid date '2026-13-01': the month is out of range at d",
            ),
            (
                with(r#"{"d": "11-23-2026"}"#),
                "Other invalid date '11-23-2026' (expected YYYY-MM-DD): input is out of range at d",
            ),
            (
                with(r#"{"d": "2025-13-01x"}"#),
                "Other invalid date '2025-13-01x' (expected YYYY-MM-DD): input is out of range at d",
            ),
            (with(r#"{"d": 20261019}"#), "TypeMismatch at d"),
            (
                with(r#"{"tm": "25:00"}"#),
                "Other invalid time '25:00': the hour is out of range at tm",
            ),
            (
                with(r#"{"tm": "930"}"#),
                "Other invalid time '930' (expected HH:MM:SS): input is out of range at tm",
            ),
            (
                with(r#"{"at": "2026-02-30T10:00:00Z"}"#),
                "Other invalid datetime '2026-02-30T10:00:00Z': the day is out of range: February 2026 has 28 days at at",
            ),
            (
                with(r#"{"at": "11-23-2026 10:00"}"#),
                "Other invalid datetime '11-23-2026 10:00' at at",
            ),
            (
                with(r#"{"at": "2016-12-31T23:59:60Z"}"#),
                "Other invalid datetime '2016-12-31T23:59:60Z': a leap second (second 60) is not read at at",
            ),
            (
                with(r#"{"rows": [{"n": 1}, {"tag": "a"}]}"#),
                "MissingField rows[1].n",
            ),
            (
                with(r#"{"rows": [{"n": 1, "tag": 5}]}"#),
                "TypeMismatch at rows[0].tag",
            ),
        ];
        let toml_text = |json: &str| {
            let doc = serde_json::from_str(json).expect("JSON");
            ::toml::to_string(&toml_of(&doc).expect("a table")).expect("TOML")
        };
        for (text, expected) in &records {
            let decoded = decoded(rt, &F::Record(cfg.id), text, &toml_text(text));
            assert_eq!(decoded[0], decoded[1], "{text}");
            assert!(
                decoded[0] == *expected || decoded[0].contains(&format!(", {expected}")),
                "{text}: {}",
                decoded[0]
            );
        }
        // A field whose type holds `Bytes`, which neither format has: the
        // type is refused before the document is read.
        for family in [Family::Json, Family::Toml] {
            assert_eq!(
                refusal(rt, family, &Target::Record(&bytes)).as_deref(),
                Some(
                    "cannot decode `B`: field `b` has type `List(Bytes)`, and `Bytes` has no decoder"
                )
            );
        }
        // A map of records.
        let maps = [
            (
                r#"{"a": {"n": 1}}"#,
                "#{ \"a\": Inner { n: 1, tag: None } }",
            ),
            (r#"{"a": {"n": 1}, "b": {}}"#, "MissingField b.n"),
        ];
        let map = F::Map(Box::new(F::Record(inner.id)));
        for (text, expected) in maps {
            let decoded = decoded(rt, &map, text, &toml_text(text));
            assert_eq!(decoded, [expected; 2].map(String::from), "map {text}");
        }
        // Where the formats differ on purpose: a field `v` of each type.
        let shown = |expected: &FieldType, json: &str, toml: &str| {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(9100);
            let id = TypeId(DefId(
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ));
            let v = TypeInfo::new_record(id, "V", vec![("v".into(), expected.clone())]);
            rt.types.lock().insert(v.clone());
            let json = format!("{{\"v\": {json}}}");
            decoded(rt, &F::Record(id), &json, toml)
        };
        // A whole float: an `Int` by its value to JSON, a float to TOML.
        assert_eq!(
            shown(&F::Int, "2.0", "v = 2.0"),
            ["V { v: 2 }", "TypeMismatch at v"]
        );
        // A datetime literal: a `Date` as its string is, no `String`.
        assert_eq!(
            shown(&F::Date, r#""2026-10-19""#, "v = 2026-10-19"),
            ["V { v: 2026-10-19 }"; 2]
        );
        assert_eq!(
            shown(&F::String, r#""2026-10-19""#, "v = 2026-10-19"),
            ["V { v: \"2026-10-19\" }", "TypeMismatch at v"]
        );
        // A null: JSON's is a `None` and no `String`; TOML leaves it out.
        assert_eq!(
            shown(&F::Option(Box::new(F::Int)), "null", ""),
            ["V { v: None }"; 2]
        );
        assert_eq!(shown(&F::String, "null", "")[0], "TypeMismatch at v");
        // A `json.Value` is decoded from both: TOML's array is a
        // `json.Array` of its values.
        assert_eq!(
            shown(&F::JsonValue, "[1, 2.5]", "v = [1, 2.5]"),
            ["V { v: Array([Int(1), Float(2.5)]) }"; 2]
        );
    }

    /// Lines and columns count from 1, columns in characters; a byte
    /// order mark is no column; an offset past the end is the end.
    #[test]
    fn a_byte_has_its_line_and_character_column() {
        let line_column = super::line_column;
        let text = "ab\nλx\r\n\ny".as_bytes();
        assert_eq!(line_column(text, 0), (1, 1));
        assert_eq!(line_column(text, 2), (1, 3));
        assert_eq!(line_column(text, 3), (2, 1));
        // `λ` is two bytes, one column.
        assert_eq!(line_column(text, 5), (2, 2));
        assert_eq!(line_column(text, 6), (2, 3));
        assert_eq!(line_column(text, 8), (3, 1));
        assert_eq!(line_column(text, 9), (4, 1));
        assert_eq!(line_column(text, 10), (4, 2));
        assert_eq!(line_column(text, 99), (4, 2));
        let marked = "\u{feff}ab".as_bytes();
        assert_eq!(line_column(marked, 3), (1, 1));
        assert_eq!(line_column(marked, 4), (1, 2));
        assert_eq!(line_column(b"", 0), (1, 1));
    }

    /// A decoder's text that ends with a path (or, of a missing field, is
    /// one) has it joined to the part's path, again at each level a value
    /// it is passed on to; a text an impl wrote gets the part's path
    /// appended, whatever it says, and a missing field it names is a key.
    #[test]
    fn a_decoder_s_path_is_joined_to_its_part_s_and_an_impl_s_text_is_not_read() {
        let place = || NO_PLACE.to_vec();
        let shown = |error: &Value| {
            let Value::Variant(v) = error else {
                panic!("no variant: {error}")
            };
            error_text("json", v.name(), v.fields()).expect("a JsonError")
        };
        let rules = &crate::builtins::json::RULES;
        // What json.decode gives an impl: errors a decoder made.
        let (top, quoted) = (At::Top, At::Top.key("m"));
        let (k, m) = (top.key("k"), quoted.key("a at b"));
        let index = top.index(2);
        let made = [
            (
                Error::mismatch("Int", "string", &k).variant(rules),
                "got string at p[1].k",
            ),
            (
                Error::mismatch("Int", "string", &index.key("k")).variant(rules),
                "got string at p[1][2].k",
            ),
            (
                Error::mismatch("Int", "string", &m.key("c")).variant(rules),
                r#"got string at p[1].m["a at b"].c"#,
            ),
            (Error::other("bad", &k).variant(rules), "bad at p[1].k"),
            (
                Error::other("seen at", &k).variant(rules),
                "seen at at p[1].k",
            ),
            (
                Error::other("seen at at", &m).variant(rules),
                r#"seen at at at p[1].m["a at b"]"#,
            ),
            (
                Error::MissingField("a.b".into(), Where::default()).variant(rules),
                "missing field: p[1].a.b",
            ),
            (
                Error::MissingField(r#"m["a at b"]"#.into(), Where::default()).variant(rules),
                r#"missing field: p[1].m["a at b"]"#,
            ),
        ];
        for (error, ends) in made {
            let once = at_part(&error, "p[1]");
            assert!(
                shown(&once).ends_with(ends),
                "{} does not end with {ends}",
                shown(&once)
            );
            // (Passed on by an impl around it, it is joined again.)
            let twice = shown(&at_part(&once, "q"));
            assert!(
                twice.contains(" q.p[1]") || twice.contains(": q.p[1]"),
                "{twice}"
            );
        }
        // What an impl writes, the same texts.
        let mismatch = |actual: &str| {
            let fields = [vec![Value::string("Int"), Value::string(actual)], place()];
            Value::variant(bv::JSON_TYPE_MISMATCH, fields.concat())
        };
        let other =
            |m: &str| Value::variant(bv::JSON_OTHER, [vec![Value::string(m)], place()].concat());
        let missing = |m: &str| {
            Value::variant(
                bv::JSON_MISSING_FIELD,
                [vec![Value::string(m)], place()].concat(),
            )
        };
        let written = [
            (mismatch("string at k"), "got string at k at p"),
            (mismatch("too hot at 3.5"), "got too hot at 3.5 at p"),
            (
                other("must be paid at checkout"),
                "must be paid at checkout at p",
            ),
            (missing("a.b"), r#"missing field: p["a.b"]"#),
            (missing("a"), "missing field: p.a"),
        ];
        for (error, ends) in written {
            let text = shown(&at_part(&error, "p"));
            assert!(text.ends_with(ends), "{text} does not end with {ends}");
        }
        // (At the top the text is the impl's.)
        assert_eq!(
            shown(&at_part(&mismatch("string at k"), "")),
            "json type mismatch: expected Int, got string at k"
        );
    }

    /// A decoder's text is known as one by the mark of its string, not
    /// by a table: nothing but the error holds it, so it goes with the
    /// error.
    #[test]
    fn a_decoder_s_text_is_held_by_its_error_alone() {
        let rules = &crate::builtins::json::RULES;
        let at = At::Top.key("k");
        for error in [
            Error::other("bad", &at).variant(rules),
            Error::MissingField("a.b".into(), Where::default()).variant(rules),
        ] {
            let Value::Variant(variant) = &error else {
                panic!("no variant: {error}")
            };
            let Some(Value::String(text, _)) = variant.fields().first() else {
                panic!("no message: {error}")
            };
            assert!(path_start(&variant.fields()[0]).is_some(), "{text}");
            assert_eq!((Arc::strong_count(text), Arc::weak_count(text)), (1, 0));
        }
    }

    /// An empty `actual` of an impl's `TypeMismatch` is the kind of its
    /// part; one the impl wrote, and every other variant, are kept.
    #[test]
    fn an_impl_s_empty_actual_is_the_kind_of_its_part() {
        let with = |tag, fields: Vec<Value>| {
            let fields = [fields, NO_PLACE.to_vec()].concat();
            match of_kind(Value::variant(tag, fields), "table") {
                Value::Variant(v) => v.fields().iter().map(|f| f.to_string()).collect::<Vec<_>>(),
                other => panic!("no variant: {other}"),
            }
        };
        let mismatch = |actual: &str| vec![Value::string("Int"), Value::string(actual)];
        assert_eq!(with(bv::JSON_TYPE_MISMATCH, mismatch(""))[1], "table");
        assert_eq!(
            with(bv::JSON_TYPE_MISMATCH, mismatch("a list"))[1],
            "a list"
        );
        assert_eq!(with(bv::JSON_OTHER, vec![Value::string("")])[0], "");
    }

    /// An `Other` of a place in a text shows it, as every other variant
    /// does; one of no place shows its message alone.
    #[test]
    fn an_other_shows_its_place() {
        let other = |line, column| {
            [
                vec![Value::string("bad at d")],
                place(4, line, column).to_vec(),
            ]
            .concat()
        };
        assert_eq!(
            error_text("json", "Other", &other(2, 3)).as_deref(),
            Some("json error at line 2, column 3: bad at d")
        );
        assert_eq!(
            error_text("toml", "Other", &other(1, 5)).as_deref(),
            Some("toml error at line 1, column 5: bad at d")
        );
        assert_eq!(
            error_text("json", "Other", &other(0, 0)).as_deref(),
            Some("bad at d")
        );
    }
}
