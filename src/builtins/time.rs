//! The `time.*` builtin functions.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use chrono::format::Parsed;
use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Weekday};

use super::typed::{Arg, builtins};
use crate::defs::TypeId;
use crate::runtime::sync::Wait;
use crate::typeinfo::{bv, ty};
use crate::value::{Record, Value};
use crate::vm::{Step, VmError};

/// Compute (year, month, day) from Unix epoch seconds.
/// Uses Howard Hinnant's civil_from_days algorithm (public domain).
#[cfg(not(feature = "local-clock"))]
fn civil_from_epoch_secs(secs: i64) -> (i32, u32, u32) {
    let z = secs.div_euclid(86400) + 719468;
    let era = z.div_euclid(146097);
    let doe = (z - era * 146097) as u32; // day of era [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year [0, 365]
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m, d)
}

/// Whether `year` is a leap year.
fn leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

/// The number of days in the month (1-12) of the year.
fn days_in(year: i64, month: u32) -> u32 {
    match month {
        4 | 6 | 9 | 11 => 30,
        2 if leap(year) => 29,
        2 => 28,
        _ => 31,
    }
}

/// `Err(TimeError)` of a chrono `ParseError` of reading the text `s` by
/// `pattern`, whose items ([`ready`]) are `items`, as a value of the type
/// `of`: `InvalidFormat` for a pattern
/// that is no format or whose fields are not enough for the value (what
/// [`fits`] and [`enough`] have said before the text was read, in nearly
/// every case), `OutOfRange` for a field that is out of its range,
/// `ParseFormat` for text that does not match the pattern. The message
/// names the text and the pattern, and says why as [`why_unread`] finds.
fn time_parse_err(
    s: &str,
    pattern: &str,
    items: &[chrono::format::Item<'static>],
    of: Of,
    err: chrono::ParseError,
) -> Value {
    use chrono::format::ParseErrorKind;
    let (variant, msg) = match err.kind() {
        ParseErrorKind::BadFormat | ParseErrorKind::NotEnough => {
            (bv::TIME_INVALID_FORMAT, err.to_string())
        }
        kind => {
            let variant = match kind {
                ParseErrorKind::OutOfRange => bv::TIME_OUT_OF_RANGE,
                _ => bv::TIME_PARSE_FORMAT,
            };
            let what = match of {
                Of::Date => "date",
                Of::DateTime => "datetime",
                Of::Instant => "instant",
            };
            let why = why_unread(s, items, what, err);
            (
                variant,
                format!("invalid {what} '{s}' for '{pattern}': {why}"),
            )
        }
    };
    Value::variant(bv::ERR, [Value::variant(variant, [Value::string(msg)])])
}

/// Why `pattern` does not read `s`, which chrono refused with `err`:
/// the pattern is read again one part at a time, so the part that
/// refused is known (`the month is out of range`, `expected '-' at byte
/// 4`); if every part reads, the text goes on behind them or the fields
/// make no value of `what` (`February 2025 has 28 days`).
fn why_unread(
    s: &str,
    items: &[chrono::format::Item<'static>],
    what: &str,
    err: chrono::ParseError,
) -> String {
    use chrono::format::ParseErrorKind;
    let mut parsed = Parsed::new();
    let mut rest = s;
    for item in items {
        let at = s.len() - rest.len();
        match read_item(&mut parsed, rest, item) {
            Ok(behind) => rest = behind,
            Err(e) => {
                let part = part_name(item);
                // An offset of hours alone (`+02`) where hours and minutes
                // are read.
                if is_hours_and_minutes(item) && hours_alone(rest) {
                    return format!(
                        "{part} at byte {at} needs hours and minutes (+hh:mm or +hhmm)"
                    );
                }
                return match e.kind() {
                    ParseErrorKind::OutOfRange => format!("{part} is out of range"),
                    // A field read a second time with another value, or
                    // one that another rules out (an hour 13 and `AM`).
                    ParseErrorKind::Impossible => format!(
                        "{part} at byte {at} does not agree with \
                         what was read before it"
                    ),
                    // Too short is also a field of fewer digits than it
                    // takes (`%.3f` of `.12`): the end only if nothing is
                    // left.
                    ParseErrorKind::TooShort if rest.is_empty() => {
                        format!("expected {part} at byte {at}, the end of the text")
                    }
                    _ => format!("expected {part} at byte {at}"),
                };
            }
        }
    }
    if !rest.is_empty() {
        let at = s.len() - rest.len();
        return format!("unexpected text at byte {at}: '{rest}'");
    }
    // The year as chrono makes it of a century and a year of it
    // (`%C%y`), or of a year of a century alone (`%y`: 1970 to 2069).
    let year = match (parsed.year(), parsed.year_div_100(), parsed.year_mod_100()) {
        (Some(year), _, _) => Some(year),
        (None, Some(century), Some(of)) => century.checked_mul(100).and_then(|c| c.checked_add(of)),
        (None, None, Some(of)) => Some(of + if of < 70 { 2000 } else { 1900 }),
        _ => None,
    };
    let date = year.zip(parsed.month()).zip(parsed.day());
    match err.kind() {
        ParseErrorKind::OutOfRange => {
            if let Some(((year, month), day)) = date
                && day > days_in(i64::from(year), month)
            {
                let name = MONTH_NAMES[month as usize - 1];
                let days = days_in(i64::from(year), month);
                return format!("the day is out of range: {name} {year} has {days} days");
            }
            if let (Some(year), Some(ordinal)) = (year, parsed.ordinal()) {
                let days = if leap(i64::from(year)) { 366 } else { 365 };
                if ordinal > days {
                    return format!("the day of the year is out of range: {year} has {days} days");
                }
            }
            if parsed.timestamp().is_some() {
                return "the timestamp is out of range".to_string();
            }
            // (chrono reads an offset of up to 99 hours.)
            if parsed
                .offset()
                .is_some_and(|offset| offset.abs() >= 24 * 3600)
            {
                return "the UTC offset is out of range".to_string();
            }
            format!("the fields make no {what}")
        }
        _ => {
            let read =
                date.and_then(|((year, month), day)| NaiveDate::from_ymd_opt(year, month, day));
            match (read, parsed.weekday()) {
                (Some(date), Some(weekday)) if date.weekday() != weekday => {
                    let name = WEEKDAY_NAMES[date.weekday().num_days_from_monday() as usize];
                    format!("the weekday is not the date's: {date} is a {name}")
                }
                _ => "the fields do not agree".to_string(),
            }
        }
    }
}

/// The weekdays' names, Monday first.
const WEEKDAY_NAMES: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// The months' names, January first.
const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// What a part of a pattern reads, as a message names it: `the month`,
/// `'-'`, `a space`.
fn part_name(item: &chrono::format::Item<'_>) -> String {
    use chrono::format::{Fixed, Item, Numeric};
    // (`%#z`, an item of chrono's own.)
    if matches!(item, Item::Fixed(Fixed::Internal(_))) && reads_an_offset(item) {
        return "the UTC offset".to_string();
    }
    let field = match item {
        Item::Literal(text) => return format!("'{text}'"),
        Item::OwnedLiteral(text) => return format!("'{text}'"),
        Item::Space(_) | Item::OwnedSpace(_) => return "a space".to_string(),
        Item::Numeric(numeric, _) => match numeric {
            Numeric::Year | Numeric::IsoYear => "year",
            Numeric::YearDiv100 | Numeric::IsoYearDiv100 => "century",
            Numeric::YearMod100 | Numeric::IsoYearMod100 => "year of the century",
            Numeric::Quarter => "quarter",
            Numeric::Month => "month",
            Numeric::Day => "day",
            Numeric::WeekFromSun | Numeric::WeekFromMon | Numeric::IsoWeek => "week",
            Numeric::NumDaysFromSun | Numeric::WeekdayFromMon => "weekday",
            Numeric::Ordinal => "day of the year",
            Numeric::Hour | Numeric::Hour12 => "hour",
            Numeric::Minute => "minute",
            Numeric::Second => "second",
            Numeric::Nanosecond => "fraction of a second",
            Numeric::Timestamp => "timestamp",
            _ => "field",
        },
        Item::Fixed(fixed) => match fixed {
            Fixed::ShortMonthName | Fixed::LongMonthName => "month name",
            Fixed::ShortWeekdayName | Fixed::LongWeekdayName => "weekday name",
            Fixed::LowerAmPm | Fixed::UpperAmPm => return "AM or PM".to_string(),
            // (Only a parse of an Instant reads one.)
            Fixed::TimezoneOffset
            | Fixed::TimezoneOffsetColon
            | Fixed::TimezoneOffsetDoubleColon
            | Fixed::TimezoneOffsetTripleColon
            | Fixed::TimezoneOffsetZ
            | Fixed::TimezoneOffsetColonZ => "UTC offset",
            Fixed::RFC3339 => return "an RFC 3339 date and time".to_string(),
            // `%.f`, `%.3f` ... and `%3f` ... (chrono's internal
            // items, of which a pattern of a parse has no other but
            // `%#z`, above).
            Fixed::Nanosecond
            | Fixed::Nanosecond3
            | Fixed::Nanosecond6
            | Fixed::Nanosecond9
            | Fixed::Internal(_) => "fraction of a second",
            _ => "field",
        },
        Item::Error => "field",
    };
    format!("the {field}")
}

/// `Err(InvalidFormat(why))`: the pattern of a format is none.
fn invalid_format_err(why: String) -> Value {
    Value::variant(
        bv::ERR,
        [Value::variant(
            bv::TIME_INVALID_FORMAT,
            [Value::string(why)],
        )],
    )
}

/// Build `Err(OutOfRange(msg))` for explicit range rejections from
/// `time.date` / `time.time`, and for a leap second `time.parse` reads.
fn time_out_of_range_err(msg: String) -> Value {
    Value::variant(
        bv::ERR,
        [Value::variant(bv::TIME_OUT_OF_RANGE, [Value::string(msg)])],
    )
}

/// Why a reader of a time from text (`time.parse`, the JSON and TOML
/// decoders) refuses one at second 60, a leap second, which no `Time`
/// holds. (chrono reads it, at any minute, as second 59 with a second
/// more of nanoseconds.)
pub(crate) const LEAP_SECOND: &str = "a leap second (second 60) is not read";

/// Whether `t`, a time read from text, is a leap second.
pub(crate) fn is_leap_second(t: NaiveTime) -> bool {
    t.nanosecond() >= 1_000_000_000
}

/// The message of a reader's error for the text `s` of a datetime that
/// is a leap second.
pub(crate) fn leap_datetime_message(s: &str) -> String {
    format!("invalid datetime '{s}': {LEAP_SECOND}")
}

/// Why `s`, which chrono refused (`err`) as a `what` written by
/// `pattern`, is none, where `s` is written so and a field is out of its
/// range: in [`why_unread`]'s words (`the month is out of range`, `the
/// day is out of range: February 2026 has 28 days`). `None` where `err`
/// is of another kind: then `s` is not written as `pattern` writes.
pub(crate) fn out_of_range(
    s: &str,
    pattern: &'static str,
    what: &str,
    err: chrono::ParseError,
) -> Option<String> {
    use chrono::format::{ParseErrorKind, StrftimeItems};
    if err.kind() != ParseErrorKind::OutOfRange {
        return None;
    }
    let items: Vec<_> = StrftimeItems::new(pattern).collect();
    Some(why_unread(s, &items, what, err))
}

// ── Time helpers ────────────────────────────────────────────────────

/// Build a Silt `Date` record Value from chrono NaiveDate.
pub(crate) fn make_date(d: NaiveDate) -> Value {
    Value::builtin_record(
        ty::DATE,
        [
            ("year", Value::Int(d.year() as i64)),
            ("month", Value::Int(d.month() as i64)),
            ("day", Value::Int(d.day() as i64)),
        ],
    )
}

/// Build a Silt `Time` record Value from chrono NaiveTime.
pub(crate) fn make_time(t: NaiveTime) -> Value {
    Value::builtin_record(
        ty::TIME,
        [
            ("hour", Value::Int(t.hour() as i64)),
            ("minute", Value::Int(t.minute() as i64)),
            ("second", Value::Int(t.second() as i64)),
            ("ns", Value::Int(t.nanosecond() as i64)),
        ],
    )
}

/// Build a Silt `DateTime` record Value from chrono NaiveDateTime.
pub(crate) fn make_datetime(dt: NaiveDateTime) -> Value {
    Value::builtin_record(
        ty::DATE_TIME,
        [
            ("date", make_date(dt.date())),
            ("time", make_time(dt.time())),
        ],
    )
}

/// Build a Silt `Instant` record Value.
pub(crate) fn make_instant(epoch_ns: i64) -> Value {
    Value::builtin_record(ty::INSTANT, [("epoch_ns", Value::Int(epoch_ns))])
}

/// Build a Silt `Duration` record Value.
fn make_duration(ns: i64) -> Value {
    Value::builtin_record(ty::DURATION, [("ns", Value::Int(ns))])
}

// ── The arguments ───────────────────────────────────────────────────

/// `value`, if it is a record of the builtin type `ty`.
fn record(value: &Value, ty: TypeId) -> Option<&Record> {
    match value {
        Value::Record(record) if record.type_id() == ty => Some(record),
        _ => None,
    }
}

/// The `Int` field `name` of a record.
fn int(fields: &Record, name: &str) -> Option<i64> {
    i64::take(fields.get(name)?)
}

/// `n` as the `what` of a date (its year), for `name`: an error if it
/// is no `i32`. (A cast would truncate: the year `u32::MAX + 1999`
/// would be 1999.)
fn as_i32(name: &str, what: &str, n: i64) -> Result<i32, VmError> {
    i32::try_from(n).map_err(|_| VmError::new(format!("{name}: {what} {n} is out of range")))
}

/// The same for the parts that are a `u32` (month, day, hour, minute,
/// second, nanosecond).
fn as_u32(name: &str, what: &str, n: i64) -> Result<u32, VmError> {
    u32::try_from(n).map_err(|_| VmError::new(format!("{name}: {what} {n} is out of range")))
}

/// A `Date` argument: its fields, which a program can set to what is
/// no date of the calendar ([`Date::naive`]).
#[derive(Clone, Copy)]
struct Date {
    year: i64,
    month: i64,
    day: i64,
}

impl<'a> Arg<'a> for Date {
    fn take(value: &'a Value) -> Option<Self> {
        let fields = record(value, ty::DATE)?;
        Some(Date {
            year: int(fields, "year")?,
            month: int(fields, "month")?,
            day: int(fields, "day")?,
        })
    }
}

impl Date {
    /// The date, or the runtime error of `name`, the function given it,
    /// for a hand-built `Date` that is none (`day: 31` of February).
    fn naive(self, name: &str) -> Result<NaiveDate, VmError> {
        let y = as_i32(name, "year", self.year)?;
        let m = as_u32(name, "month", self.month)?;
        let d = as_u32(name, "day", self.day)?;
        NaiveDate::from_ymd_opt(y, m, d)
            .ok_or_else(|| VmError::new(format!("{name}: invalid date: {y}-{m}-{d}")))
    }
}

/// A `Time` argument: its fields, like a [`Date`]'s.
#[derive(Clone, Copy)]
struct Time {
    hour: i64,
    minute: i64,
    second: i64,
    ns: i64,
}

impl<'a> Arg<'a> for Time {
    fn take(value: &'a Value) -> Option<Self> {
        let fields = record(value, ty::TIME)?;
        Some(Time {
            hour: int(fields, "hour")?,
            minute: int(fields, "minute")?,
            second: int(fields, "second")?,
            ns: int(fields, "ns")?,
        })
    }
}

impl Time {
    /// The time, or the runtime error of `name`, as for a `Date`.
    fn naive(self, name: &str) -> Result<NaiveTime, VmError> {
        let h = as_u32(name, "hour", self.hour)?;
        let m = as_u32(name, "minute", self.minute)?;
        let s = as_u32(name, "second", self.second)?;
        let ns = as_u32(name, "ns", self.ns)?;
        NaiveTime::from_hms_nano_opt(h, m, s, ns)
            .ok_or_else(|| VmError::new(format!("{name}: invalid time: {h}:{m}:{s}.{ns}")))
    }
}

/// A `DateTime` argument.
#[derive(Clone, Copy)]
struct DateTime {
    date: Date,
    time: Time,
}

impl<'a> Arg<'a> for DateTime {
    fn take(value: &'a Value) -> Option<Self> {
        let fields = record(value, ty::DATE_TIME)?;
        Some(DateTime {
            date: Date::take(fields.get("date")?)?,
            time: Time::take(fields.get("time")?)?,
        })
    }
}

impl DateTime {
    fn naive(self, name: &str) -> Result<NaiveDateTime, VmError> {
        Ok(NaiveDateTime::new(
            self.date.naive(name)?,
            self.time.naive(name)?,
        ))
    }
}

/// An `Instant` argument: its nanoseconds since the epoch.
#[derive(Clone, Copy)]
struct Instant(i64);

impl<'a> Arg<'a> for Instant {
    fn take(value: &'a Value) -> Option<Self> {
        int(record(value, ty::INSTANT)?, "epoch_ns").map(Instant)
    }
}

impl Instant {
    /// The date and time of the instant in UTC.
    fn utc(self) -> Result<NaiveDateTime, VmError> {
        // Rust `i64 % i64` carries the sign of the dividend, so for a
        // negative instant whose magnitude isn't a multiple of 1e9 the
        // remainder is negative; casting to `u32` wraps it to a huge
        // value and chrono then rejects the instant. With
        // div_euclid/rem_euclid the remainder is always in
        // `[0, 1_000_000_000)` and seconds round toward negative
        // infinity, which matches chrono's own expectations.
        let secs = self.0.div_euclid(1_000_000_000);
        let nanos = self.0.rem_euclid(1_000_000_000) as u32;
        chrono::DateTime::from_timestamp(secs, nanos)
            .map(|at| at.naive_utc())
            .ok_or_else(|| VmError::new("instant out of range".into()))
    }

    /// The instant of a date and time in UTC.
    fn of_utc(at: NaiveDateTime) -> Result<Value, VmError> {
        at.and_utc()
            .timestamp_nanos_opt()
            .map(make_instant)
            .ok_or_else(|| VmError::new("datetime out of range for nanosecond epoch".into()))
    }
}

/// A `Duration` argument: its nanoseconds.
#[derive(Clone, Copy)]
pub(crate) struct Duration(pub(crate) i64);

impl<'a> Arg<'a> for Duration {
    fn take(value: &'a Value) -> Option<Self> {
        int(record(value, ty::DURATION)?, "ns").map(Duration)
    }
}

/// The duration of `n` units of `per_unit` nanoseconds, for `name`.
fn duration_of(name: &str, n: i64, per_unit: i64) -> Result<Value, VmError> {
    let ns = n.checked_mul(per_unit).ok_or_else(|| {
        VmError::new(format!(
            "time arithmetic overflow: {name}({n}) exceeds i64 nanoseconds"
        ))
    })?;
    Ok(make_duration(ns))
}

/// `Ok(value)`.
fn ok(value: Value) -> Value {
    Value::variant(bv::OK, [value])
}

/// The type a pattern is of: what its format writes and its parse
/// reads.
#[derive(Clone, Copy)]
enum Of {
    Date,
    DateTime,
    /// Read only (`time.parse_instant`): a date and a time of day with
    /// their UTC offset.
    Instant,
}

impl Of {
    fn name(self) -> &'static str {
        match self {
            Of::Date => "time.Date",
            Of::DateTime => "time.DateTime",
            Of::Instant => "time.Instant",
        }
    }
}

/// A moment that has every field, for asking chrono what a pattern
/// takes.
fn moment() -> Option<NaiveDateTime> {
    NaiveDate::from_ymd_opt(2001, 2, 3).and_then(|date| date.and_hms_milli_opt(16, 5, 6, 789))
}

/// Whether `pattern` is a pattern of the type `of`: every specifier in
/// it is one chrono knows, and one a value of the type has. `Err` with
/// the reason: an unknown specifier, one of a time of day for a `Date`,
/// one of a time zone for a `Date` or a `DateTime` (neither has one), a
/// time zone's name for an `Instant` (it is read with its offset, and
/// chrono reads no name). An unknown specifier
/// is said first, wherever in the pattern it stands: such a pattern is
/// one of no type.
///
/// This is the one answer for both directions: a format and its parse
/// take the same specifiers. It is a list of what a type TAKES, and the
/// list is chrono's own: a type takes a specifier if a value of it
/// writes that specifier. So nothing reaches chrono's formatter that it
/// cannot write, and a specifier chrono comes to know later is refused
/// or taken by the same question. (Chrono's `to_string` panics on a
/// specifier the value cannot write; `write!` gives the error.)
fn fits(pattern: &str, of: Of) -> Result<(), String> {
    use chrono::format::{Item, StrftimeItems};
    use std::fmt::Write;

    let invalid = || format!("invalid format specifier in '{pattern}'");
    let Some(moment) = moment() else {
        return Err(invalid());
    };
    fn writes(shown: impl std::fmt::Display) -> bool {
        write!(String::new(), "{shown}").is_ok()
    }
    if StrftimeItems::new(pattern).any(|item| matches!(item, Item::Error)) {
        return Err(invalid());
    }
    for item in StrftimeItems::new(pattern) {
        let one = || std::iter::once(&item);
        // What a date writes, every value has.
        if writes(moment.date().format_with_items(one())) {
            continue;
        }
        let of_a_time = writes(moment.format_with_items(one()));
        // (`%#z`, an offset chrono reads and does not write, is one of a
        // zone for a parse of an Instant; for the others it is no
        // specifier, as before.)
        let of_a_zone = !of_a_time
            && (writes(moment.and_utc().format_with_items(one()))
                || (matches!(of, Of::Instant) && reads_an_offset(&item)));
        let what = of.name();
        let a_name = matches!(item, Item::Fixed(chrono::format::Fixed::TimezoneName));
        return Err(match (of, of_a_time, of_a_zone) {
            (Of::DateTime | Of::Instant, true, _) => continue,
            (Of::Instant, false, true) if a_name => format!(
                "a time zone name (%Z) in '{pattern}' is not read: \
                 a {what} is read with its UTC offset (%z or %:z)"
            ),
            (Of::Instant, false, true) => continue,
            (Of::Date, true, _) => {
                format!("a specifier of a time of day in '{pattern}' is not valid for a {what}")
            }
            (_, false, true) => format!(
                "a specifier of a time zone in '{pattern}' is not valid for a {what}: \
                 a {what} has no time zone"
            ),
            // (One that chrono reads and does not write.)
            (_, false, false) => invalid(),
        });
    }
    Ok(())
}

/// Whether the fields of `pattern`, which [`fits`] the type, are enough
/// to read a value of it: `Err` with the reason for a pattern by which
/// no text is such a value (no time of day for a `DateTime`, no date,
/// nothing at all). That is the pattern's fault and is said of the
/// pattern alone, before any text is looked at. Only a parse asks: a
/// format writes the fields it is given, however few.
///
/// Which fields are enough is chrono's to say (a year with a month
/// and a day, or with a day of the year, or a week and a weekday; a
/// 12-hour clock only with its half of the day; a timestamp alone),
/// so it is asked: the pattern writes a moment that has every field,
/// and reads its own text back. Only "not enough" counts; a pattern
/// that cannot read what it wrote for another reason is left to the
/// text.
fn enough(pattern: &str, of: Of) -> Result<(), String> {
    use chrono::format::ParseErrorKind;
    use std::fmt::Write;

    let what = of.name();
    if pattern.is_empty() {
        return Err(format!(
            "the pattern is empty: no text read by it is a {what}"
        ));
    }
    let Some(moment) = moment() else {
        return Ok(());
    };
    // (`%#z` is read and not written, and chrono's parse of `%::z` and
    // `%:::z` does not read what they write: whether the fields are
    // enough is asked of `%:z`, an offset as they are.)
    let asked = &["%#z", "%::z", "%:::z"]
        .iter()
        .fold(pattern.to_string(), |p, offset| p.replace(offset, "%:z"));
    let mut text = String::new();
    let written = match (of, chrono::FixedOffset::east_opt(2 * 3600)) {
        (Of::Date, _) => write!(text, "{}", moment.date().format(asked)),
        (Of::DateTime, _) => write!(text, "{}", moment.format(asked)),
        (Of::Instant, Some(offset)) => match moment.and_local_timezone(offset).single() {
            Some(at) => write!(text, "{}", at.format(asked)),
            None => return Ok(()),
        },
        (Of::Instant, None) => return Ok(()),
    };
    if written.is_err() {
        return Ok(());
    }
    let lacks = |result: Option<chrono::ParseError>| {
        result.is_some_and(|error| error.kind() == ParseErrorKind::NotEnough)
    };
    let no_date = lacks(NaiveDate::parse_from_str(&text, asked).err());
    match of {
        Of::Date if no_date => Err(format!(
            "the fields of '{pattern}' do not make a date: no text read by it is a {what}"
        )),
        Of::Date => Ok(()),
        Of::DateTime | Of::Instant => {
            if !lacks(NaiveDateTime::parse_from_str(&text, asked).err()) {
                return match of {
                    Of::Instant if lacks(chrono::DateTime::parse_from_str(&text, asked).err()) => {
                        Err(format!(
                            "the fields of '{pattern}' do not make a UTC offset (%z or %:z): \
                             no text read by it is a {what}"
                        ))
                    }
                    _ => Ok(()),
                };
            }
            let missing = match no_date {
                true => "a date",
                false => "a time of day",
            };
            Err(format!(
                "the fields of '{pattern}' do not make {missing}: no text read by it is a {what}"
            ))
        }
    }
}

/// `items` with the century of `year` written in the place of a `%C`:
/// chrono writes one before 0 or after 99 with characters that are no
/// digits. Such a century has a sign, as the year of `%Y` has.
fn with_century<'i>(
    items: &'i [chrono::format::Item<'static>],
    year: i32,
) -> std::borrow::Cow<'i, [chrono::format::Item<'static>]> {
    use chrono::format::{Item, Numeric, Pad};
    let century = year.div_euclid(100);
    let is_century = |item: &Item| matches!(item, Item::Numeric(Numeric::YearDiv100, _));
    if (0..=99).contains(&century) || !items.iter().any(is_century) {
        return items.into();
    }
    let signed = |item: &Item<'static>| match item {
        Item::Numeric(Numeric::YearDiv100, pad) => Item::OwnedLiteral(match pad {
            Pad::Zero => format!("{century:+03}").into(),
            Pad::Space => format!("{century:+3}").into(),
            Pad::None => format!("{century:+}").into(),
        }),
        item => item.clone(),
    };
    items.iter().map(signed).collect()
}

/// `Ok(text)` of what `shown` writes, a value that `name` formats by a
/// pattern that [`fits`] it; the text is stopped where it would be longer
/// than a string may be.
fn written(
    name: &str,
    shown: chrono::format::DelayedFormat<std::slice::Iter<'_, chrono::format::Item<'static>>>,
    pattern: &str,
) -> Result<Value, VmError> {
    let mut text = super::common::Bounded::default();
    let wrote = shown.write_to(&mut text);
    let text = text.text(name, None)?;
    Ok(match wrote {
        Ok(()) => ok(Value::string(text)),
        Err(_) => invalid_format_err(format!("invalid format specifier in '{pattern}'")),
    })
}

// ── The patterns a thread has seen ──────────────────────────────────

/// What a pattern is used for: a format or a parse, of a type.
#[derive(Clone, Copy)]
enum Use {
    Format(Of),
    Parse(Of),
}

impl Use {
    /// Its place in [`Seen::uses`].
    fn index(self) -> usize {
        match self {
            Use::Format(Of::Date) => 0,
            Use::Format(Of::DateTime) => 1,
            Use::Parse(Of::Date) => 2,
            Use::Parse(Of::DateTime) => 3,
            // (Nothing formats an Instant by a pattern.)
            Use::Format(Of::Instant) => 4,
            Use::Parse(Of::Instant) => 5,
        }
    }
}

/// A pattern made ready for a use: its items, read once.
struct Ready {
    items: Vec<chrono::format::Item<'static>>,
    /// The items of the pattern with a time of day after it, which a
    /// parse of a date reads first ([`parse_date`]); empty for the
    /// other uses.
    padded: Vec<chrono::format::Item<'static>>,
}

/// What a pattern is for each use it was put to: ready, or `Err` with
/// why it is no pattern for it.
type Seen = [Option<Rc<Result<Ready, String>>>; 6];

/// The most patterns a thread keeps; when it has that many, the oldest
/// quarter of them goes.
const PATTERNS_MOST: usize = 256;

/// The longest pattern a thread keeps, in bytes: a longer one is made
/// ready on each use, so the patterns kept stay small however long the
/// patterns a program makes.
const PATTERN_KEPT_LONGEST: usize = 1024;

thread_local! {
    /// The patterns of time this thread has formatted or parsed by, and
    /// the order it first saw them in. Asking whether a pattern fits a
    /// type ([`fits`], [`enough`]) formats and parses a moment by it,
    /// which cost a parse of a short text four times over; the answer
    /// is the pattern's alone, so it is asked once.
    static PATTERNS: RefCell<(HashMap<String, Seen>, VecDeque<String>)> =
        RefCell::new((HashMap::new(), VecDeque::new()));
}

/// `pattern` made ready for `use_`, or why it is no pattern for it: what
/// [`fits`] (and for a parse [`enough`]) answers, worked out once.
fn ready(pattern: &str, use_: Use) -> Rc<Result<Ready, String>> {
    use chrono::format::StrftimeItems;

    PATTERNS.with_borrow_mut(|(seen, order)| {
        if let Some(Some(known)) = seen.get(pattern).map(|uses| &uses[use_.index()]) {
            return known.clone();
        }
        let owned = |text: &str| StrftimeItems::new(text).parse_to_owned();
        let invalid = || format!("invalid format specifier in '{pattern}'");
        let made = match use_ {
            Use::Format(of) => fits(pattern, of).and_then(|()| {
                let items = owned(pattern).map_err(|_| invalid())?;
                Ok(Ready {
                    items,
                    padded: Vec::new(),
                })
            }),
            Use::Parse(of) => fits(pattern, of)
                .and_then(|()| enough(pattern, of))
                .and_then(|()| {
                    let items = owned(pattern).map_err(|_| invalid())?;
                    let padded = match of {
                        Of::Date => owned(&format!("{pattern}T%H:%M:%S")).map_err(|_| invalid())?,
                        Of::DateTime | Of::Instant => Vec::new(),
                    };
                    let items = match of {
                        Of::Instant => items.into_iter().map(zulu).collect(),
                        Of::Date | Of::DateTime => items,
                    };
                    Ok(Ready { items, padded })
                }),
        };
        let made = Rc::new(made);
        if pattern.len() > PATTERN_KEPT_LONGEST {
            return made;
        }
        if !seen.contains_key(pattern) {
            if seen.len() >= PATTERNS_MOST {
                for old in order.drain(..PATTERNS_MOST / 4) {
                    seen.remove(&old);
                }
            }
            order.push_back(pattern.to_string());
        }
        seen.entry(pattern.to_string()).or_default()[use_.index()] = Some(made.clone());
        made
    })
}

/// An offset's item that also reads `Z` (UTC), as RFC 3339 writes it,
/// of a parse of an Instant: `%z` and `%:z` read `+hhmm` and `+hh:mm`;
/// `%:::z` (`+hh`) and `%#z` read chrono's permissive form (`+hh`,
/// `+hhmm`, `+hh:mm`); `%::z` (`+hh:mm:ss`) is read by [`read_item`].
fn zulu(item: chrono::format::Item<'static>) -> chrono::format::Item<'static> {
    use chrono::format::{Fixed, Item};
    match item {
        Item::Fixed(Fixed::TimezoneOffset) => Item::Fixed(Fixed::TimezoneOffsetZ),
        Item::Fixed(Fixed::TimezoneOffsetColon) => Item::Fixed(Fixed::TimezoneOffsetColonZ),
        Item::Fixed(Fixed::TimezoneOffsetTripleColon) => permissive_offset(),
        other => other,
    }
}

/// chrono's permissive offset, the item of `%#z`.
fn permissive_offset() -> chrono::format::Item<'static> {
    chrono::format::StrftimeItems::new("%#z")
        .parse_to_owned()
        .ok()
        .and_then(|items| items.into_iter().next())
        .unwrap_or(chrono::format::Item::Fixed(
            chrono::format::Fixed::TimezoneOffsetColonZ,
        ))
}

/// Whether `item` reads a UTC offset: `+02:00` sets one.
fn reads_an_offset(item: &chrono::format::Item<'_>) -> bool {
    let mut parsed = Parsed::new();
    chrono::format::parse_and_remainder(&mut parsed, "+02:00", std::iter::once(item)).is_ok()
        && parsed.offset() == Some(2 * 3600)
}

/// Whether `item` is an offset of hours and minutes: `%z`, `%:z`.
fn is_hours_and_minutes(item: &chrono::format::Item<'_>) -> bool {
    use chrono::format::{Fixed, Item};
    matches!(
        item,
        Item::Fixed(
            Fixed::TimezoneOffsetZ
                | Fixed::TimezoneOffsetColonZ
                | Fixed::TimezoneOffset
                | Fixed::TimezoneOffsetColon
        )
    )
}

/// Whether `rest` starts with an offset of hours alone: `+02`, and no
/// digit or colon after it.
fn hours_alone(rest: &str) -> bool {
    let b = rest.trim_start().as_bytes();
    b.len() >= 3
        && matches!(b[0], b'+' | b'-')
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
        && !b.get(3).is_some_and(|c| c.is_ascii_digit() || *c == b':')
}

/// Read `item` at the start of `rest` into `parsed`: what is behind it.
/// `%::z` (`+hh:mm:ss`, or `Z`) is read here, as chrono reads only
/// `+hh:mm` by it; so is `%f`, which chrono reads as a whole number of
/// nanoseconds, as the digits of a fraction of a second
/// ([`fraction_of_a_second`]); every other item is chrono's.
fn read_item<'s>(
    parsed: &mut Parsed,
    rest: &'s str,
    item: &chrono::format::Item<'_>,
) -> chrono::ParseResult<&'s str> {
    use chrono::format::{Fixed, Item, Numeric, parse_and_remainder};
    match item {
        Item::Fixed(Fixed::TimezoneOffsetDoubleColon) => {
            let (offset, behind) = offset_with_seconds(rest.trim_start())?;
            parsed.set_offset(offset)?;
            Ok(behind)
        }
        Item::Numeric(Numeric::Nanosecond, _) => {
            let (nanos, behind) = fraction_of_a_second(rest)?;
            parsed.set_nanosecond(nanos)?;
            Ok(behind)
        }
        // (chrono reads `%s` with no sign: no time before 1970 was read.)
        Item::Numeric(Numeric::Timestamp, _) if rest.trim_start().starts_with('-') => {
            let digits = &rest.trim_start()[1..];
            let n = digits.bytes().take_while(u8::is_ascii_digit).count();
            if n == 0 {
                return Err(chrono_error(digits.is_empty()));
            }
            let Ok(seconds) = digits[..n].parse::<i64>() else {
                // (Too many digits: chrono's own error of them, that the
                // count is out of range, as without the sign.)
                let theirs = parse_and_remainder(&mut Parsed::new(), digits, std::iter::once(item));
                return theirs.and(Err(chrono_error(false)));
            };
            parsed.set_timestamp(-seconds)?;
            Ok(&digits[n..])
        }
        other => parse_and_remainder(parsed, rest, std::iter::once(other)),
    }
}

/// chrono's error of a text that is too short for an item (`short`), or
/// that is not what the item reads: errors of chrono's own kinds.
fn chrono_error(short: bool) -> chrono::ParseError {
    use chrono::format::{Item, parse_and_remainder};
    let item = [Item::Literal("+")];
    let text = match short {
        true => "",
        false => "x",
    };
    match parse_and_remainder(&mut Parsed::new(), text, item.iter()) {
        Err(e) => e,
        Ok(_) => unreachable!("'{text}' is no '+'"),
    }
}

/// The digits at the start of `s` read as the fraction of a second they
/// write after a decimal point, in nanoseconds, and what is behind
/// them: `5` is half a second, `123` 123 milliseconds, `500000000` half a
/// second too. Digits past the ninth are cut, as `%.f` cuts them.
fn fraction_of_a_second(s: &str) -> chrono::ParseResult<(i64, &str)> {
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return Err(chrono_error(s.is_empty()));
    }
    let nanos = (s.bytes().take(9))
        .take(digits)
        .fold(0, |n, d| n * 10 + i64::from(d - b'0'));
    let nanos = nanos * 10_i64.pow(9 - digits.min(9) as u32);
    Ok((nanos, &s[digits..]))
}

/// An offset of `%::z` at the start of `s`, in seconds, and what is
/// behind it: `+hh:mm:ss`, or `Z` (or `z`) for UTC.
fn offset_with_seconds(s: &str) -> chrono::ParseResult<(i64, &str)> {
    if let Some(behind) = s.strip_prefix(['Z', 'z']) {
        return Ok((0, behind));
    }
    let b = s.as_bytes();
    let sign = match b.first() {
        Some(b'+') => 1,
        Some(b'-') => -1,
        _ => return Err(chrono_error(b.is_empty())),
    };
    let two = |at: usize| -> Option<i64> {
        let d = b.get(at..at + 2)?;
        (d[0].is_ascii_digit() && d[1].is_ascii_digit())
            .then(|| i64::from(d[0] - b'0') * 10 + i64::from(d[1] - b'0'))
    };
    match (two(1), b.get(3), two(4), b.get(6), two(7)) {
        (Some(h), Some(b':'), Some(m), Some(b':'), Some(sec)) if m < 60 && sec < 60 => {
            Ok((sign * (h * 3600 + m * 60 + sec), &s[9..]))
        }
        // A minute or a second of 60 or more, as chrono says it of `%:z`.
        (Some(_), Some(b':'), Some(_), Some(b':'), Some(_)) => Err(Parsed::new()
            .set_offset(i64::MAX)
            .expect_err("no offset is that large")),
        _ => Err(chrono_error(b.len() < 9)),
    }
}

/// The fields `s` gives by the items of a pattern [`ready`], each item
/// read by [`read_item`]: chrono's `parse`, but for the items it reads
/// otherwise.
fn read_fields(s: &str, items: &[chrono::format::Item<'static>]) -> chrono::ParseResult<Parsed> {
    let mut parsed = Parsed::new();
    let mut rest = s;
    for item in items {
        rest = read_item(&mut parsed, rest, item)?;
    }
    if !rest.is_empty() {
        // (chrono's error of text behind a pattern.)
        let behind = chrono::format::parse(
            &mut Parsed::new(),
            rest,
            std::iter::empty::<chrono::format::Item>(),
        );
        return Err(behind.expect_err("text behind no item"));
    }
    Ok(parsed)
}

/// `DateTime::parse_from_str` by the items of a pattern [`ready`].
fn read_instant(
    s: &str,
    items: &[chrono::format::Item<'static>],
) -> chrono::ParseResult<chrono::DateTime<chrono::FixedOffset>> {
    read_fields(s, items)?.to_datetime()
}

/// `NaiveDateTime::parse_from_str` by the items of a pattern [`ready`].
fn read_datetime(
    s: &str,
    items: &[chrono::format::Item<'static>],
) -> chrono::ParseResult<NaiveDateTime> {
    read_fields(s, items)?.to_naive_datetime_with_offset(0)
}

/// `NaiveDate::parse_from_str` by the items of a pattern [`ready`].
fn read_date(s: &str, items: &[chrono::format::Item<'static>]) -> chrono::ParseResult<NaiveDate> {
    read_fields(s, items)?.to_naive_date()
}

// ── The functions ───────────────────────────────────────────────────

builtins! {
    fn sleep(vm, duration: Duration) -> Result<Step, VmError> {
        let Ok(nanos @ 1..) = u64::try_from(duration.0) else {
            return Ok(Step::Done(Value::Unit));
        };
        let duration = std::time::Duration::from_nanos(nanos);
        // The program's own thread asks the clock to sleep (`Clock::sleep`),
        // but in a REPL entry that a Ctrl-C can stop (its `cancelled`).
        // What its code let go of is stopped first, as before any wait of
        // a task (a stream it left, whose source still runs).
        if !vm.spawned && vm.cancelled.is_none() {
            crate::scheduler::run_deferred();
            vm.runtime.io.sleep(duration);
            return Ok(Step::Done(Value::Unit));
        }
        // A task, or such an entry, waits for the clock to reach the end
        // of the sleep.
        let end =
            vm.runtime.io.deadline_after(duration).ok_or_else(|| {
                VmError::new("cannot start a timer: the duration is out of range".into())
            })?;
        if let Some(failure) = vm.runtime.io.clock_failure() {
            return Err(VmError::ending(failure));
        }
        let wait = Wait::new(Vec::new()).deadline(Some(end));
        Ok(vm.park("time.sleep", wait, |_, _| Ok(Step::Done(Value::Unit))))
    }

    fn now(vm) -> Result<Value, VmError> {
        // The clock's own resolution, to the nanosecond.
        let epoch_ns = i64::try_from(vm.runtime.io.now().as_nanos()).map_err(|_| {
            VmError::new("time.now: the clock's nanoseconds since 1970 overflow Int".into())
        })?;
        Ok(make_instant(epoch_ns))
    }

    fn today(vm) -> Result<Value, VmError> {
        let out_of_range = || VmError::new("time.today: date out of range".into());
        let now = vm.runtime.io.now();
        let secs = i64::try_from(now.as_secs()).map_err(|_| out_of_range())?;
        // The date of the host clock's time: in the local time zone
        // where the build knows it, in UTC otherwise.
        #[cfg(feature = "local-clock")]
        {
            use chrono::TimeZone;
            let local = chrono::Local
                .timestamp_opt(secs, now.subsec_nanos())
                .single()
                .ok_or_else(out_of_range)?;
            Ok(make_date(local.date_naive()))
        }
        #[cfg(not(feature = "local-clock"))]
        {
            let (y, m, d) = civil_from_epoch_secs(secs);
            let date = NaiveDate::from_ymd_opt(y, m, d).ok_or_else(out_of_range)?;
            Ok(make_date(date))
        }
    }

    // A part out of the range of what chrono takes (a negative month,
    // a year past `i32`) is no date either: `Err`, like month 13.
    fn date(year: i64, month: i64, day: i64) -> Value {
        let date = (|| NaiveDate::from_ymd_opt(year.try_into().ok()?, month.try_into().ok()?, day.try_into().ok()?))();
        match date {
            Some(date) => ok(make_date(date)),
            None => time_out_of_range_err(format!("invalid date: {year}-{month}-{day}")),
        }
    }

    fn time(hour: i64, min: i64, sec: i64) -> Value {
        let time = (|| NaiveTime::from_hms_opt(hour.try_into().ok()?, min.try_into().ok()?, sec.try_into().ok()?))();
        match time {
            Some(time) => ok(make_time(time)),
            None => time_out_of_range_err(format!("invalid time: {hour}:{min}:{sec}")),
        }
    }

    fn datetime(date: Date, time: Time) -> Result<Value, VmError> {
        Ok(make_datetime(NaiveDateTime::new(date.naive("time.datetime")?, time.naive("time.datetime")?)))
    }

    fn to_datetime(instant: Instant, offset_minutes: i64) -> Result<Value, VmError> {
        let utc = instant.utc()?;
        // `chrono::Duration::minutes(i64)` panics when the value is
        // outside a roughly `i64::MAX / 60000` window. Use the
        // fallible constructor so a pathological offset surfaces as
        // a clean VmError rather than a builtin panic.
        let offset = chrono::Duration::try_minutes(offset_minutes).ok_or_else(|| {
            VmError::new(format!(
                "time.to_datetime: offset {offset_minutes} minutes out of range"
            ))
        })?;
        // Even a valid chrono::Duration can still push the naive
        // datetime past chrono's ±262143-year range; `NaiveDateTime
        // + Duration` panics on overflow, so use the checked form.
        // (In practice `Instant.epoch_ns` is an i64, so the combined
        // epoch-ns + i32-minute-offset input cannot reach chrono's
        // ±262143-year boundary from Silt user code — we keep the
        // check as defence in depth against future Instant
        // widenings or chrono internal assumption changes.)
        let local = utc.checked_add_signed(offset).ok_or_else(|| {
            VmError::new("time.to_datetime: datetime + offset out of range".into())
        })?;
        Ok(make_datetime(local))
    }

    fn to_instant(datetime: DateTime, offset_minutes: i64) -> Result<Value, VmError> {
        let local = datetime.naive("time.to_instant")?;
        let offset = chrono::Duration::try_minutes(offset_minutes).ok_or_else(|| {
            VmError::new(format!(
                "time.to_instant: offset {offset_minutes} minutes out of range"
            ))
        })?;
        // `NaiveDateTime - Duration` panics on overflow (chrono's
        // valid range is ±262143 years). Use the checked form so a
        // pathological offset/datetime combination surfaces as a
        // clean VmError.
        let utc = local.checked_sub_signed(offset).ok_or_else(|| {
            VmError::new("time.to_instant: datetime - offset out of range".into())
        })?;
        Instant::of_utc(utc)
    }

    // A pattern is text like any other: one that is no pattern of the
    // type (an unknown specifier, one of a time of day for a date, one
    // of a time zone) is `Err(InvalidFormat(why))`, for a format and
    // for its parse alike ([`fits`]).
    fn format(datetime: DateTime, pattern: &str) -> Result<Value, VmError> {
        let datetime = datetime.naive("time.format")?;
        match &*ready(pattern, Use::Format(Of::DateTime)) {
            Ok(ready) => written(
                "time.format",
                datetime.format_with_items(with_century(&ready.items, datetime.year()).iter()),
                pattern,
            ),
            Err(why) => Ok(invalid_format_err(why.clone())),
        }
    }

    fn format_date(date: Date, pattern: &str) -> Result<Value, VmError> {
        let date = date.naive("time.format_date")?;
        match &*ready(pattern, Use::Format(Of::Date)) {
            Ok(ready) => written(
                "time.format_date",
                date.format_with_items(with_century(&ready.items, date.year()).iter()),
                pattern,
            ),
            Err(why) => Ok(invalid_format_err(why.clone())),
        }
    }

    // A parse also needs fields enough for the value ([`enough`]): a
    // pattern without them is `Err(InvalidFormat(why))` whatever the
    // text. `ParseFormat` is a text that does not match a pattern that
    // could give the value.
    fn parse(s: &str, pattern: &str) -> Value {
        let ready = ready(pattern, Use::Parse(Of::DateTime));
        let ready = match &*ready {
            Ok(ready) => ready,
            Err(why) => return invalid_format_err(why.clone()),
        };
        match read_datetime(s, &ready.items) {
            Ok(datetime) if is_leap_second(datetime.time()) => {
                time_out_of_range_err(leap_datetime_message(s))
            }
            Ok(datetime) => ok(make_datetime(datetime)),
            Err(e) => time_parse_err(s, pattern, &ready.items, Of::DateTime, e),
        }
    }

    // The text names an instant by its UTC offset (`%z`, `%:z`, which
    // also read `Z`); a pattern without one is refused as one without
    // enough fields is.
    fn parse_instant(s: &str, pattern: &str) -> Value {
        let ready = ready(pattern, Use::Parse(Of::Instant));
        let ready = match &*ready {
            Ok(ready) => ready,
            Err(why) => return invalid_format_err(why.clone()),
        };
        match read_instant(s, &ready.items) {
            Ok(at) if is_leap_second(at.time()) => {
                time_out_of_range_err(format!("invalid instant '{s}': {LEAP_SECOND}"))
            }
            Ok(at) => match at.timestamp_nanos_opt() {
                Some(ns) => ok(make_instant(ns)),
                None => time_out_of_range_err(format!(
                    "invalid instant '{s}' for '{pattern}': it is out of the range of a time.Instant \
                     (1677-09-21T00:12:43.145224192Z to 2262-04-11T23:47:16.854775807Z)"
                )),
            },
            Err(e) => time_parse_err(s, pattern, &ready.items, Of::Instant, e),
        }
    }

    fn parse_date(s: &str, pattern: &str) -> Value {
        let ready = ready(pattern, Use::Parse(Of::Date));
        let ready = match &*ready {
            Ok(ready) => ready,
            Err(why) => return invalid_format_err(why.clone()),
        };
        // Parse as NaiveDateTime with a dummy time appended, then extract the date.
        let padded = format!("{s}T00:00:00");
        match read_datetime(&padded, &ready.padded) {
            Ok(datetime) => ok(make_date(datetime.date())),
            // Fallback: try direct NaiveDate parse (works on native)
            Err(_) => match read_date(s, &ready.items) {
                Ok(date) => ok(make_date(date)),
                Err(e) => time_parse_err(s, pattern, &ready.items, Of::Date, e),
            },
        }
    }

    fn add_days(date: Date, days: i64) -> Result<Value, VmError> {
        let date = date.naive("time.add_days")?;
        // chrono::Duration::days panics when `days * 86_400_000` overflows
        // i64 milliseconds (i.e. for inputs beyond roughly ±106_751_991 days).
        // We reject such values up front so the panic can never escape
        // the builtin. Further, `NaiveDate::checked_add_signed` returns
        // None for out-of-range dates (chrono's valid range spans ±262_143
        // years).  In both failure modes we produce a clean VmError.
        const MAX_DAYS: i64 = 100_000_000; // safely below chrono's panic threshold
        if days.unsigned_abs() > MAX_DAYS as u64 {
            return Err(VmError::new(format!(
                "time arithmetic overflow: time.add_days days={days} out of range"
            )));
        }
        let delta = chrono::Duration::days(days);
        let result = date.checked_add_signed(delta).ok_or_else(|| {
            VmError::new(format!(
                "time arithmetic overflow: time.add_days result out of range for {date} + {days} days"
            ))
        })?;
        Ok(make_date(result))
    }

    fn add_months(date: Date, months: i64) -> Result<Value, VmError> {
        let date = date.naive("time.add_months")?;
        // Calculate target year and month using checked arithmetic so
        // extreme `months` inputs (e.g. i64::MAX) don't panic in debug
        // builds or silently wrap in release builds.
        let total_months = (date.year() as i64)
            .checked_mul(12)
            .and_then(|y| y.checked_add(date.month() as i64 - 1))
            .and_then(|m| m.checked_add(months))
            .ok_or_else(|| {
                VmError::new(format!(
                    "time arithmetic overflow: time.add_months months={months} out of range"
                ))
            })?;
        let target_year = total_months.div_euclid(12);
        let target_year = i32::try_from(target_year).map_err(|_| {
            VmError::new(format!(
                "time arithmetic overflow: time.add_months target year {target_year} out of i32 range"
            ))
        })?;
        let target_month = (total_months.rem_euclid(12) + 1) as u32;
        // Clamp day to last valid day of target month
        let target_day = date.day().min(days_in(target_year.into(), target_month));
        let result = NaiveDate::from_ymd_opt(target_year, target_month, target_day)
            .ok_or_else(|| {
                VmError::new(format!(
                    "add_months overflow: {target_year}-{target_month}-{target_day}"
                ))
            })?;
        Ok(make_date(result))
    }

    fn add(instant: Instant, duration: Duration) -> Result<Value, VmError> {
        let result = instant.0.checked_add(duration.0).ok_or_else(|| {
            VmError::new("time arithmetic overflow: time.add instant + duration".into())
        })?;
        Ok(make_instant(result))
    }

    fn since(from: Instant, to: Instant) -> Result<Value, VmError> {
        let result = to.0.checked_sub(from.0).ok_or_else(|| {
            VmError::new("time arithmetic overflow: time.since to - from".into())
        })?;
        Ok(make_duration(result))
    }

    fn hours(n: i64) -> Result<Value, VmError> {
        duration_of("time.hours", n, 3_600_000_000_000)
    }

    fn minutes(n: i64) -> Result<Value, VmError> {
        duration_of("time.minutes", n, 60_000_000_000)
    }

    fn seconds(n: i64) -> Result<Value, VmError> {
        duration_of("time.seconds", n, 1_000_000_000)
    }

    fn ms(n: i64) -> Result<Value, VmError> {
        duration_of("time.ms", n, 1_000_000)
    }

    fn micros(n: i64) -> Result<Value, VmError> {
        duration_of("time.micros", n, 1_000)
    }

    fn nanos(n: i64) -> Result<Value, VmError> {
        duration_of("time.nanos", n, 1)
    }

    fn weekday(date: Date) -> Result<Value, VmError> {
        let day = match date.naive("time.weekday")?.weekday() {
            Weekday::Mon => bv::MONDAY,
            Weekday::Tue => bv::TUESDAY,
            Weekday::Wed => bv::WEDNESDAY,
            Weekday::Thu => bv::THURSDAY,
            Weekday::Fri => bv::FRIDAY,
            Weekday::Sat => bv::SATURDAY,
            Weekday::Sun => bv::SUNDAY,
        };
        Ok(Value::variant(day, []))
    }

    fn days_between(from: Date, to: Date) -> Result<i64, VmError> {
        let (from, to) = (from.naive("time.days_between")?, to.naive("time.days_between")?);
        Ok(to.signed_duration_since(from).num_days())
    }

    // Of any year: the calendar's rule is arithmetic. A month outside
    // 1..=12 is refused, as `time.date` refuses each part that is none.
    fn days_in_month(year: i64, month: i64) -> Result<i64, VmError> {
        match month {
            1..=12 => Ok(days_in(year, month as u32) as i64),
            _ => Err(VmError::new(format!(
                "time.days_in_month: month {month} out of range (must be 1..=12)"
            ))),
        }
    }

    fn is_leap_year(year: i64) -> bool {
        leap(year)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::{Step, Vm};

    /// What a parse says of `pattern` before it looks at a text.
    fn reads(pattern: &str, of: Of) -> Result<(), String> {
        fits(pattern, of).and_then(|()| enough(pattern, of))
    }

    /// The value a builtin of the module gives for `args`.
    fn call(builtin: crate::builtins::typed::TypedCall, args: &[Value]) -> Value {
        let mut vm = Vm::new(crate::vm::HostIo::process());
        match vm
            .call_body(builtin, args)
            .expect("the arguments are the builtin's")
        {
            Ok(Step::Done(value)) => value,
            _ => panic!("the builtin gives a value"),
        }
    }

    fn text(s: &str) -> Value {
        Value::string(s)
    }

    /// Whether `result` is `Err(InvalidFormat(_))`.
    fn invalid_format(result: &Value) -> bool {
        let Value::Variant(result) = result else {
            return false;
        };
        result.is(bv::ERR)
            && matches!(result.fields(), [Value::Variant(error)] if error.is(bv::TIME_INVALID_FORMAT))
    }

    /// The text of `result` if it is `Ok` of one.
    fn ok_text(result: &Value) -> Option<String> {
        match result {
            Value::Variant(result) if result.is(bv::OK) => match result.fields() {
                [Value::String(text, _)] => Some(text.to_string()),
                _ => None,
            },
            _ => None,
        }
    }

    /// The specifiers of a date: every value has what they name.
    const OF_A_DATE: [&str; 30] = [
        "%Y", "%C", "%y", "%q", "%m", "%b", "%B", "%h", "%d", "%e", "%a", "%A", "%w", "%u", "%U",
        "%W", "%G", "%g", "%V", "%j", "%D", "%x", "%F", "%v", "%t", "%n", "%%", "%-d", "%_d",
        "%0d",
    ];
    /// The specifiers of a time of day: a `DateTime` has what they
    /// name, a `Date` has not.
    const OF_A_TIME: [&str; 22] = [
        "%H", "%k", "%I", "%l", "%P", "%p", "%M", "%S", "%f", "%.f", "%.3f", "%.6f", "%.9f", "%3f",
        "%6f", "%9f", "%R", "%T", "%X", "%r", "%c", "%s",
    ];
    /// The specifiers of a time zone, `%#z` among them, which chrono
    /// reads and cannot write: no value of silt has one.
    const OF_A_ZONE: [&str; 8] = ["%z", "%:z", "%::z", "%:::z", "%#z", "%Z", "%+", "%:::z %Z"];
    /// What chrono does not know.
    const UNKNOWN: [&str; 7] = ["%Q", "%E", "%O", "%L", "%N", "%J", "%"];

    /// A format and its parse take the same specifiers: for every
    /// specifier chrono knows and some it does not, behind a pattern
    /// with fields enough for the value, both say `InvalidFormat` or
    /// neither does, and a type takes exactly the specifiers of what it
    /// has. No specifier makes chrono's formatter panic (`%3f` for a
    /// date and `%#z` for either type once did).
    #[test]
    fn a_format_and_its_parse_take_the_same_specifiers() {
        let moment = moment().expect("a moment");
        let types: [(
            Of,
            &str,
            Value,
            crate::builtins::typed::TypedCall,
            crate::builtins::typed::TypedCall,
        ); 2] = [
            (
                Of::Date,
                "%Y-%m-%d",
                make_date(moment.date()),
                format_date,
                parse_date,
            ),
            (
                Of::DateTime,
                "%Y-%m-%d %H:%M:%S",
                make_datetime(moment),
                format,
                parse,
            ),
        ];
        for (of, enough, value, format, parse) in types {
            let takes_times = matches!(of, Of::DateTime);
            let groups = [
                (&OF_A_DATE[..], true),
                (&OF_A_TIME[..], takes_times),
                (&OF_A_ZONE[..], false),
                (&UNKNOWN[..], false),
            ];
            for (specifiers, taken) in groups {
                for specifier in specifiers {
                    let pattern = format!("{enough} {specifier}");
                    let formatted = call(format, &[value.clone(), text(&pattern)]);
                    let written = ok_text(&formatted);
                    let read = written.clone().unwrap_or_else(|| "x".to_string());
                    let parsed = call(parse, &[text(&read), text(&pattern)]);
                    let what = format!("'{pattern}' for a {}", of.name());
                    assert_eq!(
                        written.is_some(),
                        taken,
                        "the format of {what}: {formatted}"
                    );
                    assert_eq!(invalid_format(&formatted), !taken, "{what}: {formatted}");
                    assert_eq!(
                        invalid_format(&parsed),
                        !taken,
                        "the parse of {what}: {parsed}"
                    );
                }
            }
        }
    }

    /// The one difference between a format and its parse: a pattern
    /// whose specifiers the type takes, with fields too few to read a
    /// value. The format writes what it is given; the parse says that
    /// no text read by the pattern is the value.
    #[test]
    fn a_pattern_with_too_few_fields_is_written_and_not_read() {
        let moment = moment().expect("a moment");
        let date = make_date(moment.date());
        let datetime = make_datetime(moment);
        for (pattern, written) in [("%Y", "2001"), ("%m.%Y", "02.2001"), ("", "")] {
            let formatted = call(format_date, &[date.clone(), text(pattern)]);
            assert_eq!(ok_text(&formatted).as_deref(), Some(written), "{pattern}");
            let parsed = call(parse_date, &[text(written), text(pattern)]);
            assert!(invalid_format(&parsed), "'{pattern}': {parsed}");
        }
        for (pattern, written) in [("%Y-%m-%d", "2001-02-03"), ("%H:%M", "16:05"), ("", "")] {
            let formatted = call(format, &[datetime.clone(), text(pattern)]);
            assert_eq!(ok_text(&formatted).as_deref(), Some(written), "{pattern}");
            let parsed = call(parse, &[text(written), text(pattern)]);
            assert!(invalid_format(&parsed), "'{pattern}': {parsed}");
        }
    }

    /// A pattern is refused before any text is read exactly when no
    /// text read by it can be the value: for each pattern here that is
    /// let through, a text is given that it reads; for each that is
    /// refused, chrono reads no text of it, whatever it holds.
    #[test]
    fn a_pattern_is_refused_when_no_text_read_by_it_is_the_value() {
        let datetimes = [
            ("%Y-%m-%d %H:%M:%S", "2024-02-29 13:05:09"),
            ("%Y-%m-%dT%H:%M:%S%.f", "2024-02-29T13:05:09.25"),
            ("%Y%m%d%H%M%S", "20240229130509"),
            ("%F %T", "2024-02-29 13:05:09"),
            ("%D %R", "02/29/24 13:05"),
            ("%d/%m/%y %I:%M %p", "29/02/24 01:05 PM"),
            ("%Y-%j %H:%M", "2024-060 13:05"),
            ("%G-W%V-%u %H:%M:%S", "2024-W09-4 13:05:09"),
            ("%s", "1709211909"),
            ("%c", "Thu Feb 29 13:05:09 2024"),
            (
                "on %A, %d %B %Y at %H:%M",
                "on Thursday, 29 February 2024 at 13:05",
            ),
        ];
        for (pattern, text) in datetimes {
            assert_eq!(reads(pattern, Of::DateTime), Ok(()), "{pattern}");
            assert!(
                NaiveDateTime::parse_from_str(text, pattern).is_ok(),
                "{pattern} reads {text}"
            );
        }
        let dates = [
            ("%d.%m.%Y", "29.02.2024"),
            ("%F", "2024-02-29"),
            ("%Y-%j", "2024-060"),
            ("%b %e %Y", "Feb 29 2024"),
            ("%x", "02/29/24"),
            ("%G-W%V-%a", "2024-W09-Thu"),
        ];
        for (pattern, text) in dates {
            assert_eq!(reads(pattern, Of::Date), Ok(()), "{pattern}");
            assert!(
                NaiveDate::parse_from_str(text, pattern).is_ok(),
                "{pattern} reads {text}"
            );
        }
        // No time of day, no date, half a date, a 12-hour clock without
        // its half of the day, a year of two digits' century alone,
        // nothing but text, nothing.
        let not_enough = chrono::format::ParseErrorKind::NotEnough;
        let no_datetime = [
            ("%Y-%m-%d", "2024-02-29", "a time of day"),
            ("%H:%M:%S", "13:05:09", "a date"),
            ("%Y-%m %H:%M", "2024-02 13:05", "a date"),
            ("%Y-%m-%d %I:%M", "2024-02-29 01:05", "a time of day"),
            ("%Y-%m-%d %H", "2024-02-29 13", "a time of day"),
            ("at noon", "at noon", "a date"),
        ];
        for (pattern, text, missing) in no_datetime {
            let why = reads(pattern, Of::DateTime).expect_err(pattern);
            assert!(why.contains(missing) && why.contains(pattern), "{why}");
            let read = NaiveDateTime::parse_from_str(text, pattern);
            assert_eq!(read.map_err(|e| e.kind()), Err(not_enough), "{pattern}");
        }
        for (pattern, text) in [("%Y-%m", "2024-02"), ("%Y", "2024"), ("%C", "20")] {
            let why = reads(pattern, Of::Date).expect_err(pattern);
            assert!(why.contains("a date") && why.contains(pattern), "{why}");
            let read = NaiveDate::parse_from_str(text, pattern);
            assert_eq!(read.map_err(|e| e.kind()), Err(not_enough), "{pattern}");
        }
        for of in [Of::DateTime, Of::Date] {
            let why = reads("", of).expect_err("the empty pattern");
            assert!(why.starts_with("the pattern is empty"), "{why}");
            let why = reads("%Y-%Q", of).expect_err("an unknown specifier");
            assert_eq!(why, "invalid format specifier in '%Y-%Q'");
        }
    }

    /// A pattern is made ready once a use and kept ([`ready`]): what a
    /// format or a parse gives by it is what it gave the first time,
    /// whichever use the pattern was put to before, and after more
    /// patterns than are kept pushed it out.
    #[test]
    fn a_pattern_gives_what_it_gave_the_first_time() {
        let moment = moment().expect("a moment");
        let date = make_date(moment.date());
        let datetime = make_datetime(moment);
        let uses = |pattern: &str| {
            [
                call(format_date, &[date.clone(), text(pattern)]),
                call(format, &[datetime.clone(), text(pattern)]),
                call(parse_date, &[text("2001-02-03"), text(pattern)]),
                call(parse, &[text("2001-02-03 16:05:06"), text(pattern)]),
                call(parse, &[text("not a moment"), text(pattern)]),
                call(
                    parse_instant,
                    &[text("2001-02-03 16:05:06Z"), text(pattern)],
                ),
            ]
        };
        // Written and read; written by a type and not the other; written
        // and too few to read; of no type; read as an Instant alone.
        let patterns = [
            "%Y-%m-%d %H:%M:%S",
            "%Y-%m-%d",
            "%H",
            "%Y",
            "%Y-%Q",
            "",
            "%Y-%m-%d %H:%M:%S%:z",
        ];
        let first: Vec<_> = patterns.iter().map(|pattern| uses(pattern)).collect();
        assert!(ok_text(&first[0][1]).is_some() && invalid_format(&first[0][0]));
        assert!(invalid_format(&first[3][2]) && ok_text(&first[3][0]).is_some());
        assert!(invalid_format(&first[0][5]) && invalid_format(&first[6][3]));
        assert!(matches!(&first[6][5], Value::Variant(v) if v.is(bv::OK)));
        for (pattern, first) in patterns.iter().zip(&first) {
            assert_eq!(&uses(pattern), first, "'{pattern}' a second time");
        }
        for n in 0..PATTERNS_MOST + 10 {
            call(parse, &[text("x"), text(&format!("%Y-%m-%d {n}"))]);
        }
        for (pattern, first) in patterns.iter().zip(&first) {
            assert_eq!(&uses(pattern), first, "'{pattern}' after it was pushed out");
        }
        let kept = PATTERNS.with_borrow(|(seen, order)| (seen.len(), order.len()));
        assert!(kept.0 <= PATTERNS_MOST && kept.0 == kept.1, "{kept:?}");
        // A long pattern gives what it gives, and is not kept.
        let long = format!("%Y-%m-%d {}", "x".repeat(PATTERN_KEPT_LONGEST));
        let once = uses(&long);
        assert_eq!(uses(&long), once, "a long pattern a second time");
        assert!(ok_text(&once[0]).is_some(), "{:?}", once[0]);
        assert!(PATTERNS.with_borrow(|(seen, _)| !seen.contains_key(&long)));
    }

    /// The records the module builds have the fields of their types,
    /// in the types' order (`Value::builtin_record` says so in a debug
    /// build), and are read back as what they were built from.
    #[test]
    fn the_records_of_the_module_have_their_types_fields() {
        let day = NaiveDate::from_ymd_opt(2024, 3, 9).expect("a date");
        let clock = NaiveTime::from_hms_nano_opt(7, 30, 5, 42).expect("a time");
        let date = make_date(day);
        let time = make_time(clock);
        let both = make_datetime(day.and_time(clock));
        assert_eq!(date.to_string(), "2024-03-09");
        assert_eq!(time.to_string(), "07:30:05.000000042");
        assert_eq!(both.to_string(), "2024-03-09T07:30:05.000000042");
        assert_eq!(make_instant(7).to_string(), "Instant { epoch_ns: 7 }");
        assert_eq!(make_duration(1_500_000_000).to_string(), "1.500s");

        let read = Date::take(&date).expect("a Date");
        assert_eq!((read.year, read.month, read.day), (2024, 3, 9));
        let read = Time::take(&time).expect("a Time");
        assert_eq!(
            (read.hour, read.minute, read.second, read.ns),
            (7, 30, 5, 42)
        );
        let Value::Record(record) = &both else {
            panic!("a record");
        };
        assert_eq!(record.fields(), [date, time]);
        // (A record of another type is none of these.)
        assert!(Date::take(&both).is_none());
    }
}
