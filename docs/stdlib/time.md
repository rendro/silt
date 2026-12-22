---
title: "time"
section: "Standard Library"
order: 14
---

# time

Dates, times, instants, durations, formatting, parsing, and arithmetic. All values are immutable. Nanosecond precision throughout.

## Types

```silt
type Instant {
  epoch_ns: Int,
} -- point on the UTC timeline (ns since Unix epoch)

type Date {
  year: Int,
  month: Int,
  day: Int,
} -- calendar date, no time or zone

type Time {
  hour: Int,
  minute: Int,
  second: Int,
  ns: Int,
} -- wall clock time, no date or zone

type DateTime {
  date: Date,
  time: Time,
} -- date + time, no zone

type Duration {
  ns: Int,
} -- fixed elapsed time in nanoseconds

type Weekday {
  Monday,
  Tuesday,
  Wednesday,
  Thursday,
  Friday,
  Saturday,
  Sunday,
}
```

`Date`, `Time`, and `DateTime` display as ISO 8601 in string interpolation,
a year before 0 or after 9999 with a sign (`-0043-03-15`, `+12026-01-01`),
a fraction of a second only when the value has one, in groups of three
digits (`12:30:00.250`, `12:30:00.250001`, `12:30:00.250000001`).
`Duration` displays in human-readable form (`2h30m15s`, `500ms`, `42ns`):
every unit from the largest it has down to the smallest it has, zeros
between included (`1h0m5s`, but `1h` and `1h1m`), and what lies below a
whole unit of the last as a fraction of it, in groups of three digits
(`1.500s`, `1m1.500s`, `1.999ms`, `1.000000001s`). Two durations that
differ never display the same.
Comparison operators (`<`, `>`, `==`) work correctly on all time types.

## Errors

`time.date`, `time.time`, `time.parse`, `time.parse_date`,
`time.parse_instant`, `time.format` and `time.format_date` return `Result(T, TimeError)`. The enum is intentionally
small — calendar validation, a text that does not match its pattern and a
pattern that is no format are the structural failure modes:

| Variant | Fields | Meaning |
|---------|--------|---------|
| `ParseFormat(msg)` | `String` | the text did not match a pattern that could have given the value |
| `OutOfRange(msg)` | `String` | field out of valid range (e.g. `month=13`) |
| `InvalidFormat(msg)` | `String` | the pattern is at fault, whatever the value or the text: an unknown specifier, or one the type has nothing for (a time of day for a `Date`, a time zone), in a format and in its parse alike; for a parse also fields that are not enough for the value (no time of day for a `DateTime`, no date, an empty pattern) |

A `TimeError` is shown as its message, so `"{e}"` yields a rendered
string when variant branching isn't needed.

## Summary

| Name | Signature | Description |
|------|-----------|-------------|
| `now` | `() -> time.Instant` | Current UTC time as nanosecond epoch |
| `today` | `() -> time.Date` | Current local date |
| `date` | `(Int, Int, Int) -> Result(time.Date, time.TimeError)` | Validated date from year, month, day |
| `time` | `(Int, Int, Int) -> Result(time.Time, time.TimeError)` | Validated time from hour, min, sec (ns=0) |
| `datetime` | `(time.Date, time.Time) -> time.DateTime` | Combine date and time (infallible) |
| `to_datetime` | `(time.Instant, Int) -> time.DateTime` | Convert instant to local datetime with UTC offset in minutes |
| `to_instant` | `(time.DateTime, Int) -> time.Instant` | Convert local datetime to instant with UTC offset in minutes |
| `format` | `(time.DateTime, String) -> Result(String, time.TimeError)` | Format datetime with strftime pattern |
| `format_date` | `(time.Date, String) -> Result(String, time.TimeError)` | Format date with strftime pattern |
| `parse` | `(String, String) -> Result(time.DateTime, time.TimeError)` | Parse string into datetime with strftime pattern |
| `parse_date` | `(String, String) -> Result(time.Date, time.TimeError)` | Parse string into date with strftime pattern |
| `parse_instant` | `(String, String) -> Result(time.Instant, time.TimeError)` | Parse string with a UTC offset (`%z`, `%:z`, or `Z`) into the instant it names |
| `add_days` | `(time.Date, Int) -> time.Date` | Add/subtract days from a date |
| `add_months` | `(time.Date, Int) -> time.Date` | Add/subtract months, clamping to end-of-month |
| `add` | `(time.Instant, time.Duration) -> time.Instant` | Add duration to an instant |
| `since` | `(time.Instant, time.Instant) -> time.Duration` | Signed duration between two instants (to − from) |
| `hours` | `(Int) -> time.Duration` | Create duration from hours |
| `minutes` | `(Int) -> time.Duration` | Create duration from minutes |
| `seconds` | `(Int) -> time.Duration` | Create duration from seconds |
| `ms` | `(Int) -> time.Duration` | Create duration from milliseconds |
| `micros` | `(Int) -> time.Duration` | Create duration from microseconds |
| `nanos` | `(Int) -> time.Duration` | Create duration from nanoseconds |
| `weekday` | `(time.Date) -> time.Weekday` | Day of the week |
| `days_between` | `(time.Date, time.Date) -> Int` | Signed number of days between two dates |
| `days_in_month` | `(Int, Int) -> Int` | Days in month for given year and month |
| `is_leap_year` | `(Int) -> Bool` | Check if a year is a leap year |
| `sleep` | `(time.Duration) -> ()` | Fiber-aware sleep |


## `time.now`

```
time.now() -> time.Instant
```

Returns the current UTC time as nanoseconds since the Unix epoch (1970-01-01T00:00:00Z).

```silt
import time

fn main() {
  let t = time.now()
  println(t.epoch_ns) -- e.g. 1775501213453369259
}
```


## `time.today`

```
time.today() -> time.Date
```

Returns the current date in the system's local timezone.

```silt
import time

fn main() {
  println(time.today()) -- e.g. 2026-04-06
}
```


## `time.date`

```
time.date(year: Int, month: Int, day: Int) -> Result(time.Date, time.TimeError)
```

Creates a validated `Date`. Returns `Err(OutOfRange(msg))` for every
part that makes no date, a negative one or one too large for any date
included.

```silt
import time

fn main() {
  println(time.date(2024, 3, 15)) -- Ok(2024-03-15)
  println(time.date(2024, 2, 29)) -- Ok(2024-02-29)  (leap year)
  println(time.date(2024, 13, 1)) -- Err(time out of range: invalid date: 2024-13-1)
}
```


## `time.time`

```
time.time(hour: Int, min: Int, sec: Int) -> Result(time.Time, time.TimeError)
```

Creates a validated `Time` with `ns` set to 0. Returns `Err(OutOfRange(msg))`
for every part that makes no time of day, a negative one included.

```silt
import time

fn main() {
  println(time.time(14, 30, 0)) -- Ok(14:30:00)
  println(time.time(25, 0, 0)) -- Err(time out of range: invalid time: 25:0:0)
}
```


## `time.datetime`

```
time.datetime(date: time.Date, time: time.Time) -> time.DateTime
```

Combines a `Date` and `Time` into a `DateTime`. Infallible since both inputs are already validated.

```silt
import time

fn main() -> Result((), time.TimeError) {
  let d = time.date(2024, 6, 15)?
  let t = time.time(9, 30, 0)?
  println(time.datetime(d, t)) -- 2024-06-15T09:30:00
  Ok(())
}
```


## `time.to_datetime`

```
time.to_datetime(instant: time.Instant, offset_minutes: Int) -> time.DateTime
```

Converts an `Instant` to a `DateTime` by applying a UTC offset in minutes.
An offset that takes the `DateTime` past the dates silt holds is a runtime
error, `time.to_datetime: datetime + offset out of range`.

```silt
import time

fn main() {
  let now = time.now()
  let tokyo = now |> time.to_datetime(540) -- UTC+9:00
  let india = now |> time.to_datetime(330) -- UTC+5:30
  println(tokyo)
  println(india)
}
```


## `time.to_instant`

```
time.to_instant(datetime: time.DateTime, offset_minutes: Int) -> time.Instant
```

Converts a local `DateTime` to an `Instant` by subtracting the UTC offset.

```silt
import time

fn main() -> Result((), time.TimeError) {
  let dt = time.datetime(time.date(2024, 1, 1)?, time.time(0, 0, 0)?)
  let instant = time.to_instant(dt, 0)
  println(instant.epoch_ns)
  Ok(())
}
```


## `time.format`

```
time.format(datetime: time.DateTime, pattern: String) -> Result(String, time.TimeError)
```

Formats a `DateTime` using a strftime pattern. The pattern may hold every
specifier of a date or of a time of day (`%Y %m %d %H %M %S %f %A %a %B %b`
and `%%` among them): whatever a `DateTime` has a value for.
A pattern is text like any other: one that is no pattern of a `DateTime`
(an unknown specifier such as `%Q`, or a time zone specifier such as `%z`: a
`DateTime` has no time zone) is `Err(InvalidFormat(why))`, not a failure of
the program. `time.parse` refuses the same patterns.

```silt
import time

fn main() -> Result((), time.TimeError) {
  let dt = time.datetime(time.date(2024, 12, 25)?, time.time(18, 0, 0)?)
  println(time.format(dt, "%A, %B %d, %Y at %H:%M")?)
  -- Wednesday, December 25, 2024 at 18:00
  println(time.format(dt, "%Q"))
  -- Err(time format error: invalid format specifier in '%Q')
  Ok(())
}
```


## `time.format_date`

```
time.format_date(date: time.Date, pattern: String) -> Result(String, time.TimeError)
```

Formats a `Date` using strftime patterns. A pattern that is no pattern of a
date is `Err(InvalidFormat(why))`: an unknown specifier, or one of a time of
day (`%H`) or a time zone, which a date has not. `time.parse_date` refuses the
same patterns.

```silt
import time

fn main() -> Result((), time.TimeError) {
  let d = time.date(2024, 6, 15)?
  println(time.format_date(d, "%d/%m/%Y")?) -- 15/06/2024
  Ok(())
}
```


## `time.parse`

```
time.parse(s: String, pattern: String) -> Result(time.DateTime, time.TimeError)
```

Parses a string into a `DateTime` using a strftime pattern.

A pattern that `time.format` refuses, `time.parse` refuses too: an unknown
specifier, or one of a time zone (`%z`), is `Err(InvalidFormat(why))`; no
offset is read and dropped (`time.parse_instant` reads a text with an
offset). The pattern also has to give a date and a time
of day. One that cannot, whatever the text, is `Err(InvalidFormat(why))`: a
pattern without a time of day (`"%Y-%m-%d"`: use `time.parse_date`),
without a date, with a 12-hour clock and no `%p`, or an empty one. That
is decided from the pattern alone. A text that does not match a pattern
that could give a `DateTime` is `Err(ParseFormat(msg))`, and one that
matches with a field that is no such day or time `Err(OutOfRange(msg))`. The
message names the text and the pattern, and says why: the field that is out
of range, what was expected at which byte, the text left over behind the
pattern, or the day that does not exist:
`time.parse("2025-01-05 25:00", "%Y-%m-%d %H:%M")` is
`Err(OutOfRange("invalid datetime '2025-01-05 25:00' for '%Y-%m-%d %H:%M': the hour is out of range"))`,
and `time.parse("abc", "%Y-%m-%d %H:%M")` is
`Err(ParseFormat("invalid datetime 'abc' for '%Y-%m-%d %H:%M': expected the year at byte 0"))`.
A second 60, a leap second, is out of range too:
`time.parse("2016-12-31 23:59:60", "%Y-%m-%d %H:%M:%S")` is
`Err(OutOfRange("invalid datetime '2016-12-31 23:59:60': a leap second (second 60) is not read"))`.

A numeric field also reads fewer digits than it writes: `%m`, `%d`, `%H`,
`%M` and `%S` take one digit as well as two (`"2025-1-5"` by `"%Y-%m-%d"`
is 2025-01-05), and `%Y` takes a year of fewer than four digits. `%y`, a year
of two digits, reads `00` to `69` as 2000 to 2069 and `70` to `99` as 1970 to
1999.

The fraction of a second has four specifiers. Each reads the digits as the
digits after a decimal point (`5` is half a second, `123` is 123
milliseconds; digits past the ninth are cut), and they differ in the point
and in how many digits they write and read:

| Specifier | Writes | Reads |
|-----------|--------|-------|
| `%f` | nine digits, no point (`500000000`) | one digit or more, no point |
| `%.f` | a point and three, six or nine digits, as many as the value needs (`.500`), and nothing for a whole second | a point and its digits, or nothing |
| `%3f` (`%6f`, `%9f`) | three (six, nine) digits, no point (`500`) | exactly that many digits |
| `%.3f` (`%.6f`, `%.9f`) | a point and three (six, nine) digits (`.500`) | a point and exactly that many digits |

So `"23:59:59.5"` by `"%H:%M:%S.%f"` is half a second past 23:59:59, and a
time written by a pattern reads back by the same pattern.

```silt
import time

fn main() {
  let dt = time.parse("2024-07-04 12:00:00", "%Y-%m-%d %H:%M:%S")
  println(dt) -- Ok(2024-07-04T12:00:00)
  let half = time.parse("2024-07-04 12:00:00.5", "%Y-%m-%d %H:%M:%S.%f")
  println(half) -- Ok(2024-07-04T12:00:00.500)
}
```


## `time.parse_date`

```
time.parse_date(s: String, pattern: String) -> Result(time.Date, time.TimeError)
```

Parses a string into a `Date` using a strftime pattern. A pattern that
`time.format_date` refuses, `time.parse_date` refuses too: one with a
specifier of a time of day (`"%Y-%m-%d %H:%M"`: use `time.parse`, no time is
read and dropped) or of a time zone is `Err(InvalidFormat(why))`. So is a
pattern whose fields do not make a date (`"%m.%Y"`, an empty one), whatever
the text, as in `time.parse`. Its errors name the text as `time.parse`'s do:
`time.parse_date("2025-02-30", "%Y-%m-%d")` is
`Err(OutOfRange("invalid date '2025-02-30' for '%Y-%m-%d': the day is out of range: February 2025 has 28 days"))`.

```silt
import time

fn main() {
  let d = time.parse_date("2024-07-04", "%Y-%m-%d")
  println(d) -- Ok(2024-07-04)
}
```


## `time.parse_instant`

```
time.parse_instant(s: String, pattern: String) -> Result(time.Instant, time.TimeError)
```

Parses a string that names an instant by its UTC offset, such as
`2026-11-01T08:00:00+02:00` or `2026-11-01T06:00:00Z` in a JSON log, into
that `Instant`. The pattern has a date, a time of day and an offset, and
every offset also reads `Z` (or `z`) for UTC:

| Specifier | Reads |
|-----------|-------|
| `%z` | `+0200`, and `+02:00` |
| `%:z` | `+02:00`, and `+0200` |
| `%::z` | `+02:00:00`, with seconds |
| `%:::z` | `+02`, and `+0200` or `+02:00` |
| `%#z` | any of `+02`, `+0200` and `+02:00` (a specifier for reading only) |

`%z` and `%:z` want hours and minutes: `+02` by them is
`Err(ParseFormat(...))` that says so (`the UTC offset at byte 19 needs hours
and minutes (+hh:mm or +hhmm)`). `%+` reads an RFC 3339 date and time
whole (`2026-11-01T08:00:00+05:30`, `Z` for UTC, a space for the `T`), and
also one whose offset is written without its colon (`+0530`), with spaces
before the offset or several for the `T`, or with a lower-case `t` and `z`;
seconds are written, and the offset has hours and minutes. `%s` (seconds since the
epoch, `-1` for the second before it) names an instant without an offset.
`time.to_datetime(i, 0)` gives the UTC date and time of the instant.

```silt
import time

fn main() {
  println(time.parse_instant("2026-11-01T08:00:00+05:30", "%+")) -- Ok(Instant { epoch_ns: 1793500200000000000 })
  println(time.parse_instant("2026-11-01T08:00:00+0530", "%+")) -- Ok(Instant { epoch_ns: 1793500200000000000 })
  println(time.parse_instant("2026-11-01 02:30:00Z", "%+")) -- Ok(Instant { epoch_ns: 1793500200000000000 })
}
```

A pattern without an offset is `Err(InvalidFormat(why))` whatever the
text, as a pattern without a time of day is for `time.parse`:
`time.parse_instant(s, "%Y-%m-%dT%H:%M:%S")` is
`Err(InvalidFormat("the fields of '%Y-%m-%dT%H:%M:%S' do not make a UTC offset (%z or %:z): no text read by it is a time.Instant"))`.
So is a time zone's name (`%Z`): it is not read, since the name of a zone
is no offset. Otherwise the errors are those of `time.parse`, naming an
`instant`: a text that does not match is `Err(ParseFormat(msg))`
(`expected the UTC offset at byte 19, the end of the text`), and a field,
an offset of 24 hours or more, a leap second or an instant outside what an
`Instant` holds (1677-09-21T00:12:43.145224192Z to
2262-04-11T23:47:16.854775807Z) is `Err(OutOfRange(msg))`.

```silt
import time

fn main() {
  let pattern = "%Y-%m-%dT%H:%M:%S%:z"
  match time.parse_instant("2026-11-01T08:00:00+02:00", pattern) {
    Ok(at) -> println(time.to_datetime(at, 0)) -- 2026-11-01T06:00:00
    Err(e) -> println("{e}")
  }
  let utc = time.parse_instant("2026-11-01T06:00:00Z", pattern)
  println(utc == time.parse_instant("2026-11-01T08:00:00+02:00", pattern)) -- true
}
```


## `time.add_days`

```
time.add_days(date: time.Date, days: Int) -> time.Date
```

Adds (or subtracts, if negative) days from a date.

```silt
import time

fn main() -> Result((), time.TimeError) {
  let d = time.date(2024, 1, 1)?
  println(d |> time.add_days(90)) -- 2024-03-31
  println(d |> time.add_days(-1)) -- 2023-12-31
  Ok(())
}
```


## `time.add_months`

```
time.add_months(date: time.Date, months: Int) -> time.Date
```

Adds (or subtracts) months from a date. Clamps to the last valid day of the target month.

```silt
import time

fn main() -> Result((), time.TimeError) {
  let d = time.date(2024, 1, 31)?
  println(d |> time.add_months(1)) -- 2024-02-29 (leap year, clamped)
  println(d |> time.add_months(2)) -- 2024-03-31
  Ok(())
}
```


## `time.add`

```
time.add(instant: time.Instant, duration: time.Duration) -> time.Instant
```

Adds a duration to an instant.

```silt
import time

fn main() {
  let t = time.now()
  let later = t |> time.add(time.hours(2))
  println(time.since(t, later)) -- 2h
}
```


## `time.since`

```
time.since(from: time.Instant, to: time.Instant) -> time.Duration
```

Returns the signed duration from `from` to `to` (computed as `to.epoch_ns − from.epoch_ns`).

```silt
import time

fn main() {
  let start = time.now()
  time.sleep(time.ms(100))
  let elapsed = time.since(start, time.now())
  println(elapsed) -- e.g. 100.304408ms
}
```


## `time.hours`, `time.minutes`, `time.seconds`, `time.ms`, `time.micros`, `time.nanos`

```
time.hours(n: Int) -> time.Duration
time.minutes(n: Int) -> time.Duration
time.seconds(n: Int) -> time.Duration
time.ms(n: Int) -> time.Duration
time.micros(n: Int) -> time.Duration
time.nanos(n: Int) -> time.Duration
```

Duration constructor functions. All units return a `Duration` with
nanosecond precision; they differ only in the multiplier applied to
their `Int` argument. `time.nanos` is the raw form (no multiplication).
Overflowing the `Int` range (`i64::MAX` nanoseconds ≈ 292 years) is
surfaced as a runtime error rather than a silent wrap.

```silt
import time

fn main() {
  println(time.hours(1)) -- 1h
  println(time.minutes(30)) -- 30m
  println(time.seconds(5)) -- 5s
  println(time.ms(500)) -- 500ms
  println(time.micros(250)) -- 250us
  println(time.nanos(42)) -- 42ns
}
```


## `time.weekday`

```
time.weekday(date: time.Date) -> time.Weekday
```

Returns the day of the week. Pattern-match on the result for exhaustive handling.

```silt
import time

fn main() {
  let day = time.today() |> time.weekday
  match day {
    time.Monday -> println("start of the week")
    time.Friday -> println("almost weekend")
    time.Saturday | time.Sunday -> println("weekend!")
    _ -> println("midweek")
  }
}
```


## `time.days_between`

```
time.days_between(from: time.Date, to: time.Date) -> Int
```

Returns the signed number of days between two dates.

```silt
import time

fn main() -> Result((), time.TimeError) {
  let a = time.date(2024, 1, 1)?
  let b = time.date(2024, 12, 31)?
  println(time.days_between(a, b)) -- 365
  Ok(())
}
```


## `time.days_in_month`

```
time.days_in_month(year: Int, month: Int) -> Int
```

Returns the number of days in the given month of any year. A month
outside `1..=12` is a runtime error.

```silt
import time

fn main() {
  println(time.days_in_month(2024, 2)) -- 29 (leap year)
  println(time.days_in_month(2023, 2)) -- 28
}
```


## `time.is_leap_year`

```
time.is_leap_year(year: Int) -> Bool
```

Returns true if the year is a leap year, by the Gregorian rule, for any
year.

```silt
import time

fn main() {
  println(time.is_leap_year(2024)) -- true
  println(time.is_leap_year(1900)) -- false (divisible by 100)
  println(time.is_leap_year(2000)) -- true (divisible by 400)
}
```


## `time.sleep`

```
time.sleep(duration: time.Duration) -> ()
```

Blocks the current task for the given duration. Other tasks continue running.
A duration of zero or less returns at once.

```silt
import time

fn main() {
  let before = time.now()
  time.sleep(time.ms(100))
  let elapsed = time.since(before, time.now())
  println(elapsed) -- e.g. 100.304408ms
}
```
