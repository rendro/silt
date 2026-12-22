//! The builtin modules, one `module!` each: the rows in the order of
//! the module's summary table.
//!
//! A function row is `f(signature, summary, body)`: the body is the
//! function of that name among the module's typed bodies
//! (`crate::builtins::typed`); with `.feature("name")` it needs a
//! cargo feature beyond its module's. A constant is `k("name: Type",
//! summary, value)`.

use super::{Decoding, Module, RowSpec, build_module, f, k, module, shown};
use crate::builtins::collections::{list, map, set};
#[cfg(feature = "http")]
use crate::builtins::http;
use crate::builtins::numeric::{self, float, int, math};
#[cfg(feature = "postgres")]
use crate::builtins::postgres;
use crate::builtins::prelude;
#[cfg(feature = "tcp")]
use crate::builtins::tcp;
use crate::builtins::{
    applicative, bytes, concurrency, core, crypto, csv, http_error, io, json, process, regex,
    stream, string, time, toml, url, uuid,
};

/// The functions of the prelude: called by their bare names, each
/// shows its argument as `Display` says.
pub(super) fn prelude() -> Vec<RowSpec> {
    vec![
        f(
            "fn print(value: a) -> () where a: Display",
            "Print a value without trailing newline",
            prelude::print,
        ),
        f(
            "fn println(value: a) -> () where a: Display",
            "Print a value with trailing newline",
            prelude::println,
        ),
        f(
            "fn panic(message: a) -> Never where a: Display",
            "Crash with an error message",
            prelude::panic,
        ),
    ]
}

/// The methods of the built-in impls that no module has as a function,
/// each a row of its type (`List.map2`): the impls' other methods are
/// module functions (`list.map`).
#[rustfmt::skip]
pub(super) fn impls() -> Vec<(&'static str, Vec<RowSpec>)> {
    vec![
        ("Int", vec![
            f("fn from_int(n: Int) -> Int", "The Int itself", numeric::number::int::from_int),
        ]),
        ("Float", vec![
            f("fn from_int(n: Int) -> Float", "The Float nearest the Int", numeric::number::float::from_int),
        ]),
        ("List", vec![
            f("fn pure(x: a) -> List(a)", "The list of the one value", applicative::list::pure),
            f("fn map2(xs: List(a), ys: List(b), f: Fn(a, b) -> c) -> List(c)", "f of every pair: each element of xs with each of ys", applicative::list::map2),
        ]),
        ("Option", vec![
            f("fn pure(x: a) -> Option(a)", "Some of the value", applicative::option::pure),
            f("fn map2(xs: Option(a), ys: Option(b), f: Fn(a, b) -> c) -> Option(c)", "f of both values, or the first None", applicative::option::map2),
        ]),
        ("Result", vec![
            f("fn pure(x: a) -> Result(a, e)", "Ok of the value", applicative::result::pure),
            f("fn map2(xs: Result(a, e), ys: Result(b, e), f: Fn(a, b) -> c) -> Result(c, e)", "f of both values, or the first Err", applicative::result::map2),
        ]),
    ]
}

#[rustfmt::skip]
pub(super) fn modules() -> Vec<Module> {
    vec![
        module! {
            name: "io",
            page: "io-fs.md",
            types: "\
                pub type IoError { NotFound(String), FolderNotFound(String), PermissionDenied(String), AlreadyExists(String), InvalidInput(String), Interrupted, UnexpectedEof, WriteZero, Other(String) }\n\
            ",
            error: "IoError" => |tag, fields| shown(tag, fields, &[
                ("NotFound", "file not found: {0}"),
                ("FolderNotFound", "folder not found: {0}"),
                ("PermissionDenied", "permission denied: {0}"),
                ("AlreadyExists", "already exists: {0}"),
                ("InvalidInput", "invalid input: {0}"),
                ("Interrupted", "operation interrupted"),
                ("UnexpectedEof", "unexpected end of file"),
                ("WriteZero", "zero-byte write"),
                ("Other", "{0}"),
            ]),
            rows: [
                f("fn args() -> List(String)", "Command-line arguments", io::args),
                f("fn eprint(value: a) -> () where a: Display", "Print a value to stderr without trailing newline", io::eprint),
                f("fn eprintln(value: a) -> () where a: Display", "Print a value to stderr with trailing newline", io::eprintln),
                f("fn inspect(x: a) -> String", "Debug representation of any value", io::inspect),
                f("fn read_bytes(path: String) -> Result(Bytes, IoError)", "Read entire file as bytes", io::read_bytes),
                f("fn read_file(path: String) -> Result(String, IoError)", "Read entire file as string", io::read_file),
                f("fn read_line() -> Result(Option(String), IoError)", "Read one line from stdin, or None at its end", io::read_line),
                f("fn read_stdin() -> Result(String, IoError)", "Read all of stdin as a string", io::read_stdin),
                f("fn read_stdin_bytes() -> Result(Bytes, IoError)", "Read all of stdin as bytes", io::read_stdin_bytes),
                f("fn stdin_is_terminal() -> Bool", "True when stdin is a terminal, false for a file or a pipe", io::stdin_is_terminal),
                f("fn write_bytes(path: String, contents: Bytes) -> Result((), IoError)", "Write bytes to file", io::write_bytes),
                f("fn write_file(path: String, contents: String) -> Result((), IoError)", "Write string to file", io::write_file),
            ],
        },
        module! {
            name: "string",
            page: "string.md",
            rows: [
                f("fn char_code(s: String) -> Option(Int)", "Unicode code point of the first character, or None for an empty string", string::char_code),
                f("fn chars(s: String) -> List(String)", "Split string into single-character strings", string::chars),
                f("fn contains(s: String, sub: String) -> Bool", "Check if substring exists", string::contains),
                f("fn ends_with(s: String, suffix: String) -> Bool", "Check suffix", string::ends_with),
                f("fn from(x: a) -> String where a: Display", "Convert any value to its display string", string::from),
                f("fn from_char_code(code: Int) -> Option(String)", "Character of a Unicode code point, or None if it is none", string::from_char_code),
                f("fn index_of(s: String, needle: String) -> Option(Int)", "Character index of first occurrence", string::index_of),
                f("fn byte_length(s: String) -> Int", "Length in bytes", string::byte_length),
                f("fn is_alnum(s: String) -> Bool", "All chars are alphanumeric", string::is_alnum),
                f("fn is_alpha(s: String) -> Bool", "All chars are alphabetic", string::is_alpha),
                f("fn is_digit(s: String) -> Bool", "All chars are ASCII digits", string::is_digit),
                f("fn is_empty(s: String) -> Bool", "String has zero length", string::is_empty),
                f("fn is_lower(s: String) -> Bool", "All chars are lowercase", string::is_lower),
                f("fn is_upper(s: String) -> Bool", "All chars are uppercase", string::is_upper),
                f("fn is_whitespace(s: String) -> Bool", "All chars are whitespace", string::is_whitespace),
                f("fn join(xs: List(String), sep: String) -> String", "Join list with separator", string::join),
                f("fn last_index_of(s: String, needle: String) -> Option(Int)", "Character index of last occurrence", string::last_index_of),
                f("fn length(s: String) -> Int", "Length in characters", string::length),
                f("fn left(x: a, width: Int) -> String where a: Display", "The value as Display shows it, padded with spaces on the right to width", string::left),
                f("fn lines(s: String) -> List(String)", "The lines, without their `\\n` or `\\r\\n` (no empty final element)", string::lines),
                f("fn pad_left(s: String, width: Int, pad: String) -> String", "Pad to width on the left", string::pad_left),
                f("fn pad_right(s: String, width: Int, pad: String) -> String", "Pad to width on the right", string::pad_right),
                f("fn repeat(s: String, n: Int) -> String", "Repeat string n times", string::repeat),
                f("fn replace(s: String, from: String, to: String) -> String", "Replace all occurrences", string::replace),
                f("fn right(x: a, width: Int) -> String where a: Display", "The value as Display shows it, padded with spaces on the left to width", string::right),
                f("fn slice(s: String, start: Int, end: Int) -> String", "Substring by character indices", string::slice),
                f("fn split(s: String, separator: String) -> List(String)", "Split on separator", string::split),
                f("fn split_at(s: String, idx: Int) -> Option((String, String))", "Split into two strings at a character index, or None past the end", string::split_at),
                f("fn split_once(s: String, separator: String) -> Option((String, String))", "Split at the first separator into the text before and after it, or None if it is not there", string::split_once),
                f("fn starts_with(s: String, prefix: String) -> Bool", "Check prefix", string::starts_with),
                f("fn starts_with_at(s: String, offset: Int, prefix: String) -> Bool", "Check prefix at a given character offset", string::starts_with_at),
                f("fn strip_prefix(s: String, prefix: String) -> Option(String)", "The rest after the prefix, or None if s does not start with it", string::strip_prefix),
                f("fn strip_suffix(s: String, suffix: String) -> Option(String)", "The rest before the suffix, or None if s does not end with it", string::strip_suffix),
                f("fn to_lower(s: String) -> String", "Convert to lowercase", string::to_lower),
                f("fn to_upper(s: String) -> String", "Convert to uppercase", string::to_upper),
                f("fn trim(s: String) -> String", "Remove leading and trailing whitespace", string::trim),
                f("fn trim_end(s: String) -> String", "Remove trailing whitespace", string::trim_end),
                f("fn trim_start(s: String) -> String", "Remove leading whitespace", string::trim_start),
            ],
        },
        module! {
            name: "int",
            page: "int-float.md",
            types: "\
                pub type IntError { Empty, InvalidDigit(Int), Overflow, Underflow }\n\
            ",
            error: "IntError" => |tag, fields| shown(tag, fields, &[
                ("Empty", "no digits"),
                ("InvalidDigit", "invalid digit at byte {0}"),
                ("Overflow", "number too large"),
                ("Underflow", "number too small"),
            ]),
            rows: [
                f("fn abs(n: Int) -> Int", "Absolute value", int::abs),
                f("fn bit_and(a: Int, b: Int) -> Int", "The bits set in both", int::bit_and),
                f("fn bit_or(a: Int, b: Int) -> Int", "The bits set in either", int::bit_or),
                f("fn bit_xor(a: Int, b: Int) -> Int", "The bits set in one but not both", int::bit_xor),
                f("fn checked_add(a: Int, b: Int) -> Option(Int)", "`a + b`, or None where the sum is no Int", int::checked_add),
                f("fn checked_div(a: Int, b: Int) -> Option(Int)", "`a / b` rounded down, or None for a division by zero or a quotient that is no Int", int::checked_div),
                f("fn checked_mul(a: Int, b: Int) -> Option(Int)", "`a * b`, or None where the product is no Int", int::checked_mul),
                f("fn checked_rem(a: Int, b: Int) -> Option(Int)", "`a % b` with the sign of `b`, or None for a division by zero", int::checked_rem),
                f("fn checked_sub(a: Int, b: Int) -> Option(Int)", "`a - b`, or None where the difference is no Int", int::checked_sub),
                f("fn clamp(x: Int, lo: Int, hi: Int) -> Int", "Clamp value to `[lo, hi]`", int::clamp),
                f("fn max(a: Int, b: Int) -> Int", "Larger of two values", int::max),
                f("fn min(a: Int, b: Int) -> Int", "Smaller of two values", int::min),
                f("fn parse(s: String) -> Result(Int, IntError)", "Parse string to integer", int::parse),
                f("fn parse_radix(s: String, radix: Int) -> Result(Int, IntError)", "Parse string to integer in a radix from 2 to 36", int::parse_radix),
                f("fn pow(base: Int, exponent: Int) -> Int", "Power; overflow is a runtime error", int::pow),
                f("fn shift_left(n: Int, count: Int) -> Int", "Bits moved up by count; bits past the top are gone", int::shift_left),
                f("fn shift_right(n: Int, count: Int) -> Int", "Bits moved down by count, the sign kept", int::shift_right),
                f("fn to_radix(n: Int, radix: Int) -> String", "Text of the integer in a radix from 2 to 36", int::to_radix),
                k("max_value: Int", "Largest Int (`9223372036854775807`)", i64::MAX),
                k("min_value: Int", "Smallest Int (`-9223372036854775808`)", i64::MIN),
            ],
        },
        module! {
            name: "float",
            page: "int-float.md",
            types: "\
                pub type FloatError { Empty, InvalidDigit(Int), Overflow, Underflow, NotFinite }\n\
            ",
            error: "FloatError" => |tag, fields| shown(tag, fields, &[
                ("NotFinite", "not a finite number"),
                ("Empty", "no digits"),
                ("InvalidDigit", "invalid digit at byte {0}"),
                ("Overflow", "number out of range: above float.max_value"),
                ("Underflow", "number out of range: below float.min_value"),
            ]),
            rows: [
                f("fn abs(f: Float) -> Float", "Absolute value", float::abs),
                f("fn ceil(f: Float) -> Float", "Round up to nearest integer (as Float)", float::ceil),
                f("fn clamp(x: Float, lo: Float, hi: Float) -> Float", "Clamp value to `[lo, hi]`", float::clamp),
                f("fn floor(f: Float) -> Float", "Round down to nearest integer (as Float)", float::floor),
                f("fn format(f: Float, decimals: Int) -> String", "Decimal text with that many decimal places", float::format),
                f("fn max(a: Float, b: Float) -> Float", "Larger of two values", float::max),
                f("fn min(a: Float, b: Float) -> Float", "Smaller of two values", float::min),
                f("fn parse(s: String) -> Result(Float, FloatError)", "Parse string to float", float::parse),
                f("fn round(f: Float) -> Float", "Round to nearest integer (as Float)", float::round),
                f("fn to_int(f: Float) -> Int", "Truncate to integer", float::to_int),
                k("max_value: Float", "Maximum finite value (`1.7976931348623157e+308`)", f64::MAX),
                k("min_value: Float", "Minimum finite value (`-1.7976931348623157e+308`)", f64::MIN),
                k("epsilon: Float", "Machine epsilon (`2.220446049250313e-16`)", f64::EPSILON),
                k("min_positive: Float", "Smallest positive normal (`2.2250738585072014e-308`)", f64::MIN_POSITIVE),
            ],
        },
        module! {
            name: "list",
            page: "list.md",
            rows: [
                f("fn all(xs: List(a), f: Fn(a) -> Bool) -> Bool", "True if predicate holds for every element", list::all),
                f("fn any(xs: List(a), f: Fn(a) -> Bool) -> Bool", "True if predicate holds for at least one element", list::any),
                f("fn append(xs: List(a), elem: a) -> List(a)", "Add an element to the end", list::append).in_place(),
                f("fn chunks(xs: List(a), n: Int) -> List(List(a))", "Group elements into lists of `n`", list::chunks),
                f("fn concat(xs: List(a), ys: List(a)) -> List(a)", "Concatenate two lists", list::concat),
                f("fn contains(xs: List(a), elem: a) -> Bool where a: Equal", "Check if element is in list", list::contains),
                f("fn drop(xs: List(a), n: Int) -> List(a)", "Remove first n elements", list::drop),
                f("fn drop_while(xs: List(a), f: Fn(a) -> Bool) -> List(a)", "Skip elements until `f` first rejects one", list::drop_while),
                f("fn each(xs: List(a), f: Fn(a) -> ()) -> ()", "Call function for each element (side effects)", list::each),
                f("fn enumerate(xs: List(a)) -> List((Int, a))", "Pair each element with its index", list::enumerate),
                f("fn filter(xs: List(a), f: Fn(a) -> Bool) -> List(a)", "Keep elements matching predicate", list::filter),
                f("fn filter_map(xs: List(a), f: Fn(a) -> Option(b)) -> List(b)", "Filter and transform in one pass", list::filter_map),
                f("fn find(xs: List(a), f: Fn(a) -> Bool) -> Option(a)", "First element matching predicate", list::find),
                f("fn find_map(xs: List(a), f: Fn(a) -> Option(b)) -> Option(b)", "The first Some that f returns; f is not called after it", list::find_map),
                f("fn first(xs: List(a)) -> Option(a)", "First element, or None", list::first),
                f("fn flat_map(xs: List(a), f: Fn(a) -> List(b)) -> List(b)", "Map then flatten", list::flat_map),
                f("fn flatten(xs: List(List(a))) -> List(a)", "Flatten one level of nesting", list::flatten),
                f("fn fold(xs: List(a), init: b, f: Fn(b, a) -> b) -> b", "Reduce to a single value", list::fold),
                f("fn fold_until(xs: List(a), init: b, f: Fn(b, a) -> Step(b)) -> b", "Fold with early termination", list::fold_until),
                f("fn get(xs: List(a), i: Int) -> Option(a)", "Element at index, or None", list::get),
                f("fn group_by(xs: List(a), f: Fn(a) -> b) -> Map(b, List(a)) where b: Hash", "Group elements by key function", list::group_by),
                f("fn index_of(xs: List(a), target: a) -> Option(Int) where a: Equal", "Index of first matching element, or None", list::index_of),
                f("fn intersperse(xs: List(a), sep: a) -> List(a)", "Insert separator between elements", list::intersperse),
                f("fn is_empty(xs: List(a)) -> Bool", "True if the list has no elements", list::is_empty),
                f("fn last(xs: List(a)) -> Option(a)", "Last element, or None", list::last),
                f("fn length(xs: List(a)) -> Int", "Number of elements", list::length),
                f("fn map(xs: List(a), f: Fn(a) -> b) -> List(b)", "Transform each element", list::map),
                f("fn max_by(xs: List(a), key: Fn(a) -> b) -> Option(a) where b: Compare", "Element with largest key, or None", list::max_by),
                f("fn min_by(xs: List(a), key: Fn(a) -> b) -> Option(a) where b: Compare", "Element with smallest key, or None", list::min_by),
                f("fn prepend(xs: List(a), elem: a) -> List(a)", "Add an element to the front", list::prepend).in_place(),
                f("fn product(xs: List(a)) -> a where a: Number", "Product of a list of numbers (`a.from_int(1)` on empty)", list::product),
                f("fn remove_at(xs: List(a), index: Int) -> Option(List(a))", "The list without the element at index, or None if there is none", list::remove_at),
                f("fn reverse(xs: List(a)) -> List(a)", "Reverse element order", list::reverse),
                f("fn scan(xs: List(a), init: b, f: Fn(b, a) -> b) -> List(b)", "Running fold: the accumulator after each element", list::scan),
                f("fn sequence(xs: List(m(a))) -> m(List(a)) where m: Applicative", "One Applicative value of the list of the values: the first failure, if there is one", list::sequence),
                f("fn set(xs: List(a), index: Int, value: a) -> Option(List(a))", "The list with the element at index replaced, or None if there is none", list::set).in_place(),
                f("fn sort(xs: List(a)) -> List(a) where a: Compare", "Sort in natural order", list::sort),
                f("fn sort_by(xs: List(a), key: Fn(a) -> b) -> List(a) where b: Compare", "Sort by key function", list::sort_by),
                f("fn sort_with(xs: List(a), cmp: Fn(a, a) -> Int) -> List(a)", "Sort with a comparison function (below 0: less, 0: equal, above 0: greater); stable", list::sort_with),
                f("fn sum(xs: List(a)) -> a where a: Number", "Sum of a list of numbers (`a.from_int(0)` on empty)", list::sum),
                f("fn tail(xs: List(a)) -> List(a)", "All elements except the first", list::tail),
                f("fn take(xs: List(a), n: Int) -> List(a)", "Keep first n elements", list::take),
                f("fn take_while(xs: List(a), f: Fn(a) -> Bool) -> List(a)", "Elements until `f` first rejects one", list::take_while),
                f("fn traverse(xs: List(a), f: Fn(a) -> m(b)) -> m(List(b)) where m: Applicative", "Call f on every element, then one Applicative value of the list of the results: the first failure, if there is one", list::traverse),
                f("fn try_each(xs: List(a), f: Fn(a) -> Result((), e)) -> Result((), e)", "Call f on each element in order up to the first Err, which is the result; else Ok(())", list::try_each),
                f("fn try_each_option(xs: List(a), f: Fn(a) -> Option(())) -> Option(())", "Call f on each element in order up to the first None, which is the result; else Some(())", list::try_each_option),
                f("fn unfold(seed: a, f: Fn(a) -> Option((b, a))) -> List(b)", "Build a list from a seed", list::unfold),
                f("fn unique(xs: List(a)) -> List(a) where a: Equal", "Remove duplicates, preserving first occurrence", list::unique),
                f("fn unique_by(xs: List(a), key: Fn(a) -> b) -> List(a) where b: Hash", "Keep the first element of each key", list::unique_by),
                f("fn zip(xs: List(a), ys: List(b)) -> List((a, b))", "Pair elements from two lists", list::zip),
            ],
        },
        module! {
            name: "map",
            page: "map.md",
            rows: [
                f("fn all(m: Map(a, b), f: Fn(a, b) -> Bool) -> Bool", "True if predicate holds for every entry", map::all),
                f("fn any(m: Map(a, b), f: Fn(a, b) -> Bool) -> Bool", "True if predicate holds for at least one entry", map::any),
                f("fn contains(m: Map(a, b), key: a) -> Bool where a: Hash", "Check if key exists", map::contains),
                f("fn each(m: Map(a, b), f: Fn(a, b) -> ()) -> ()", "Iterate over all entries", map::each),
                f("fn entries(m: Map(a, b)) -> List((a, b))", "All key-value pairs as tuples", map::entries),
                f("fn filter(m: Map(a, b), f: Fn(a, b) -> Bool) -> Map(a, b)", "Keep entries matching predicate", map::filter),
                f("fn first(m: Map(a, b)) -> Option((a, b))", "The entry of the least key", map::first),
                f("fn fold(m: Map(a, b), init: c, f: Fn(c, a, b) -> c) -> c", "Reduce to a single value", map::fold),
                f("fn from_entries(entries: List((a, b))) -> Map(a, b) where a: Hash", "Build map from tuple list", map::from_entries),
                f("fn get(m: Map(a, b), k: a) -> Option(b) where a: Hash", "Look up value by key", map::get),
                f("fn is_empty(m: Map(a, b)) -> Bool", "True if the map has no entries", map::is_empty),
                f("fn keys(m: Map(a, b)) -> List(a)", "All keys as a list", map::keys),
                f("fn last(m: Map(a, b)) -> Option((a, b))", "The entry of the greatest key", map::last),
                f("fn length(m: Map(a, b)) -> Int", "Number of entries", map::length),
                f("fn map(m: Map(a, b), f: Fn(a, b) -> (c, d)) -> Map(c, d) where c: Hash", "Transform all entries", map::map),
                f("fn merge(m1: Map(a, b), m2: Map(a, b)) -> Map(a, b) where a: Hash", "Merge two maps (right wins)", map::merge),
                f("fn remove(m: Map(a, b), key: a) -> Map(a, b) where a: Hash", "Remove a key", map::remove),
                f("fn set(m: Map(a, b), k: a, v: b) -> Map(a, b) where a: Hash", "Insert or update a key", map::set).in_place(),
                f("fn update(m: Map(a, b), key: a, default: b, f: Fn(b) -> b) -> Map(a, b) where a: Hash", "Apply `f` to the existing value, or to `default` when the key is absent, and insert the result", map::update).in_place(),
                f("fn values(m: Map(a, b)) -> List(b)", "All values as a list", map::values),
            ],
        },
        module! {
            name: "result",
            page: "result-option.md",
            rows: [
                f("fn flat_map(r: Result(a, b), f: Fn(a) -> Result(c, b)) -> Result(c, b)", "Chain fallible operations", core::result::flat_map),
                f("fn flatten(r: Result(Result(a, b), b)) -> Result(a, b)", "Remove one nesting level", core::result::flatten),
                f("fn is_err(r: Result(a, b)) -> Bool", "True if Err", core::result::is_err),
                f("fn is_ok(r: Result(a, b)) -> Bool", "True if Ok", core::result::is_ok),
                f("fn map(r: Result(a, b), f: Fn(a) -> c) -> Result(c, b)", "Transform the success value", core::result::map),
                f("fn map_err(r: Result(a, b), f: Fn(b) -> c) -> Result(a, c)", "Transform the error", core::result::map_err),
                f("fn to_option(r: Result(a, b)) -> Option(a)", "Some of the success value, None for an error", core::result::to_option),
                f("fn unwrap_or(r: Result(a, b), default: a) -> a", "Extract value or use default", core::result::unwrap_or),
            ],
        },
        module! {
            name: "option",
            page: "result-option.md",
            rows: [
                f("fn flat_map(opt: Option(a), f: Fn(a) -> Option(b)) -> Option(b)", "Chain optional operations", core::option::flat_map),
                f("fn flatten(opt: Option(Option(a))) -> Option(a)", "Remove one nesting level", core::option::flatten),
                f("fn is_none(opt: Option(a)) -> Bool", "True if None", core::option::is_none),
                f("fn is_some(opt: Option(a)) -> Bool", "True if Some", core::option::is_some),
                f("fn map(opt: Option(a), f: Fn(a) -> b) -> Option(b)", "Transform the inner value", core::option::map),
                f("fn to_result(opt: Option(a), error: b) -> Result(a, b)", "Convert to Result with error value", core::option::to_result),
                f("fn unwrap_or(opt: Option(a), default: a) -> a", "Extract value or use default", core::option::unwrap_or),
            ],
        },
        module! {
            name: "test",
            page: "test.md",
            rows: [
                f("fn assert(condition: Bool) -> ()", "Assert a condition is true", core::test::assert),
                f("fn assert_approx(a: Float, b: Float, tolerance: Float) -> ()", "Assert two floats differ by at most the tolerance", core::test::assert_approx),
                f("fn assert_eq(left: a, right: a) -> () where a: Equal + Display", "Assert two values are equal", core::test::assert_eq),
                f("fn assert_ne(left: a, right: a) -> () where a: Equal + Display", "Assert two values are not equal", core::test::assert_ne),
            ],
        },
        module! {
            name: "channel",
            page: "channel-task.md",
            types: "\
                pub type ChannelResult(a) { Message(a), Empty, Closed }\n\
                pub type ChannelOp(a) { Recv(Channel(a)), Send(Channel(a), a) }\n\
                pub type Selected(a) { Received(Channel(a), Option(a)), Sent(Channel(a)) }\n\
            ",
            derives: [("ChannelOp", &[]), ("Selected", &["Equal"])],
            rows: [
                f("fn close(ch: Channel(a)) -> ()", "Close the channel", concurrency::channel::close),
                f("fn each(ch: Channel(a), f: Fn(a) -> ()) -> ()", "Call a function with each message until the channel closes", concurrency::channel::each),
                f("fn fold_until(ch: Channel(a), init: b, f: Fn(b, a) -> Step(b)) -> b", "Fold the messages until a step gives `Stop` or the channel closes; leaves the channel open", concurrency::channel::fold_until),
                f("fn new(capacity: Int) -> Channel(a)", "Create a channel (0 = rendezvous, N = buffered)", concurrency::channel::new),
                f("fn receive(ch: Channel(a)) -> Option(a)", "Blocking receive: `None` once the channel is closed and empty", concurrency::channel::receive),
                f("fn receive_timeout(ch: Channel(a), dur: Duration) -> ChannelResult(a)", "Receive, waiting no longer than a duration", concurrency::channel::receive_timeout),
                f("fn select(ops: List(ChannelOp(a))) -> Selected(a)", "Wait on multiple channels (each op is `Recv(ch)` or `Send(ch, v)`)", concurrency::channel::select),
                f("fn send(ch: Channel(a), value: a) -> ()", "Blocking send", concurrency::channel::send),
                f("fn timeout(dur: Duration) -> Channel(a)", "Create a channel that closes after a duration", concurrency::channel::timeout),
                f("fn try_receive(ch: Channel(a)) -> ChannelResult(a)", "Non-blocking receive", concurrency::channel::try_receive),
                f("fn try_send(ch: Channel(a), value: a) -> Bool", "Non-blocking send", concurrency::channel::try_send),
            ],
        },
        module! {
            name: "task",
            page: "channel-task.md",
            types: "\
                pub type RuntimeError { message: String, location: String, trace: List(String) }\n\
            ",
            rows: [
                f("fn background(helpers: List(Fn() -> ()), body: Fn() -> a) -> a", "Run helper functions while the body runs, stop them when it returns, and give its value", concurrency::task::background),
                f("fn deadline(limit: Duration, work: Fn() -> a) -> Option(a)", "Run a function, and end it when the duration has passed: Some of its value, or None", concurrency::task::deadline),
                f("fn each(work: Channel(a), at_once: Int, f: Fn(a) -> ()) -> ()", "Call a function on each value of a channel, at most at_once calls at a time, until the channel is closed and empty", concurrency::task::each),
                f("fn first_ok(works: List(Fn() -> Result(a, e))) -> Result(a, List(e))", "Run functions at the same time, give the first Ok and stop the others, or every Err in order", concurrency::task::first_ok),
                f("fn guard(work: Fn() -> a) -> Result(a, RuntimeError)", "Run a function, and give a runtime error it raises as an `Err`", concurrency::task::guard),
                f("fn join(pieces: List(Fn() -> ())) -> ()", "Run functions at the same time, and return when all of them have returned", concurrency::task::join),
                f("fn map(xs: List(a), at_once: Int, f: Fn(a) -> b) -> List(b)", "Call a function on each item of a list, at most at_once calls at a time, and give the values in the list's order", concurrency::task::map),
            ],
        },
        module! {
            name: "regex",
            page: "regex.md",
            types: "\
                pub type RegexError { InvalidPattern(String, Int), TooBig }\n\
            ",
            opaque: [("Regex", 0)],
            error: "RegexError" => |tag, fields| shown(tag, fields, &[
                ("InvalidPattern", "invalid regex pattern at position {1}: {0}"),
                ("TooBig", "the pattern is longer than 16 KiB, or compiles to more than 4 MiB"),
            ]),
            rows: [
                f("fn captures(text: String, re: Regex) -> Option(List(String))", "Capture groups from first match", regex::captures),
                f("fn captures_all(text: String, re: Regex) -> List(List(String))", "Capture groups from all matches", regex::captures_all),
                f("fn captures_named(text: String, re: Regex) -> Option(Map(String, String))", "Named capture groups from first match", regex::captures_named),
                f("fn compile(pattern: String) -> Result(Regex, RegexError)", "Check a pattern and compile it, once", regex::compile),
                f("fn escape(text: String) -> String", "The text as a pattern that matches it and nothing else", regex::escape),
                f("fn find(text: String, re: Regex) -> Option(String)", "First match", regex::find),
                f("fn find_all(text: String, re: Regex) -> List(String)", "All matches", regex::find_all),
                f("fn find_all_at(text: String, re: Regex) -> List((Int, Int))", "Where each match is: (start, end) in characters", regex::find_all_at),
                f("fn find_at(text: String, re: Regex) -> Option((Int, Int))", "Where the first match is: (start, end) in characters", regex::find_at),
                f("fn is_match(text: String, re: Regex) -> Bool", "Test if pattern matches", regex::is_match),
                f("fn replace(text: String, re: Regex, replacement: String) -> String", "Replace all matches", regex::replace),
                f("fn replace_first(text: String, re: Regex, replacement: String) -> String", "Replace first match", regex::replace_first),
                f("fn replace_with(text: String, re: Regex, f: Fn(String) -> String) -> String", "Replace all with callback", regex::replace_with),
                f("fn split(text: String, re: Regex) -> List(String)", "Split on pattern", regex::split),
            ],
        },
        module! {
            name: "json",
            page: "json.md",
            types: "\
                pub type JsonError { Syntax(String, Int, Int, Int), TypeMismatch(String, String, Int, Int, Int), MissingField(String, Int, Int, Int), Other(String, Int, Int, Int) }\n\
                pub type Value { Null, Bool(Bool), Int(Int), Float(Float), String(String), Array(List(Value)), Object(Map(String, Value)) }\n\
            ",
            traits: "\
                pub trait Encode { fn encode(self) -> Value }\n\
                pub trait Decode { fn decode(value: Value) -> Result(Self, JsonError) }\n\
            ",
            error: "JsonError" => |tag, fields| crate::builtins::decode::error_text("json", tag, fields),
            rows: [
                f("fn decode(value: Value, type a) -> Result(a, JsonError) where a: Decode", "Decode a json.Value into a typed value", json::decode).decodes(Decoding::JSON),
                f("fn encode(value: a) -> Value where a: Encode", "Encode a value as a json.Value", json::encode),
                f("fn parse(s: String, type a) -> Result(a, JsonError) where a: Decode", "Parse a JSON document into a value of the type", json::parse).decodes(Decoding::JSON),
                f("fn parse_with(s: String, keys: Map(String, String), type a) -> Result(a, JsonError) where a: Decode", "As `json.parse`, each field the map names (by its path, `a.b`) read from the key the map gives for it", json::parse_with).decodes(Decoding::JSON),
                f("fn pretty(value: a) -> String where a: Encode", "Pretty-print value as JSON", json::pretty),
                f("fn stringify(value: a) -> String where a: Encode", "Serialize value as compact JSON", json::stringify),
            ],
        },
        module! {
            name: "toml",
            page: "toml.md",
            types: "\
                pub type TomlError { Syntax(String, Int, Int, Int), TypeMismatch(String, String, Int, Int, Int), MissingField(String, Int, Int, Int), Other(String, Int, Int, Int), UnknownField(String, List(String), Int, Int, Int) }\n\
            ",
            error: "TomlError" => |tag, fields| crate::builtins::decode::error_text("toml", tag, fields),
            rows: [
                f("fn parse(s: String, type a) -> Result(a, TomlError) where a: json.Decode", "Parse a TOML document (top-level table) into a record, an enum that has a variant with fields, a `json.Value` or a type with a `json.Decode` impl", toml::parse).decodes(Decoding::TOML_RECORD),
                f("fn parse_list(s: String, type a) -> Result(List(a), TomlError) where a: json.Decode", "Parse the one array of a document (such as a `[[items]]` section) into a list", toml::parse_list).decodes(Decoding::TOML),
                f("fn parse_map(s: String, type a) -> Result(Map(String, a), TomlError) where a: json.Decode", "Parse a top-level table into a map", toml::parse_map).decodes(Decoding::TOML),
                f("fn parse_with(s: String, keys: Map(String, String), type a) -> Result(a, TomlError) where a: json.Decode", "As `toml.parse`, each field the map names (by its path, `a.b`) read from the key the map gives for it", toml::parse_with).decodes(Decoding::TOML_RECORD),
                f("fn pretty(value: a) -> Result(String, TomlError) where a: json.Encode", "Pretty-print a value as TOML", toml::pretty),
                f("fn stringify(value: a) -> Result(String, TomlError) where a: json.Encode", "Serialize a value as TOML", toml::stringify),
            ],
        },
        module! {
            name: "set",
            page: "set.md",
            rows: [
                f("fn all(s: Set(a), f: Fn(a) -> Bool) -> Bool", "True if predicate holds for every element", set::all),
                f("fn any(s: Set(a), f: Fn(a) -> Bool) -> Bool", "True if predicate holds for at least one element", set::any),
                f("fn contains(s: Set(a), elem: a) -> Bool where a: Hash", "Check membership", set::contains),
                f("fn difference(a: Set(a), b: Set(a)) -> Set(a)", "Elements in first but not second", set::difference),
                f("fn each(s: Set(a), f: Fn(a) -> ()) -> ()", "Iterate over all elements", set::each),
                f("fn filter(s: Set(a), f: Fn(a) -> Bool) -> Set(a)", "Keep elements matching predicate", set::filter),
                f("fn first(s: Set(a)) -> Option(a)", "The least element", set::first),
                f("fn fold(s: Set(a), init: b, f: Fn(b, a) -> b) -> b", "Reduce to a single value", set::fold),
                f("fn from_list(xs: List(a)) -> Set(a) where a: Hash", "Create set from list", set::from_list),
                f("fn insert(s: Set(a), elem: a) -> Set(a) where a: Hash", "Add an element", set::insert).in_place(),
                f("fn intersection(a: Set(a), b: Set(a)) -> Set(a)", "Elements in both sets", set::intersection),
                f("fn is_empty(s: Set(a)) -> Bool", "True if the set has no elements", set::is_empty),
                f("fn is_subset(a: Set(a), b: Set(a)) -> Bool", "True if first is subset of second", set::is_subset),
                f("fn last(s: Set(a)) -> Option(a)", "The greatest element", set::last),
                f("fn length(s: Set(a)) -> Int", "Number of elements", set::length),
                f("fn map(s: Set(a), f: Fn(a) -> b) -> Set(b) where b: Hash", "Transform each element", set::map),
                f("fn remove(s: Set(a), elem: a) -> Set(a) where a: Hash", "Remove an element", set::remove),
                f("fn symmetric_difference(a: Set(a), b: Set(a)) -> Set(a)", "Elements in exactly one of the two sets", set::symmetric_difference),
                f("fn to_list(s: Set(a)) -> List(a)", "Convert set to sorted list", set::to_list),
                f("fn union(a: Set(a), b: Set(a)) -> Set(a)", "Combine all elements", set::union),
            ],
        },
        module! {
            name: "math",
            page: "math.md",
            rows: [
                f("fn acos(x: Float) -> Float", "Arccosine (radians)", math::acos),
                f("fn asin(x: Float) -> Float", "Arcsine (radians)", math::asin),
                f("fn atan(x: Float) -> Float", "Arctangent (radians)", math::atan),
                f("fn atan2(y: Float, x: Float) -> Float", "Two-argument arctangent", math::atan2),
                f("fn cos(x: Float) -> Float", "Cosine", math::cos),
                k("e: Float", "Euler's number (2.71828...)", std::f64::consts::E),
                f("fn exp(x: Float) -> Float", "Exponential (e^x)", math::exp),
                f("fn log(x: Float) -> Float", "Natural logarithm (ln)", math::log),
                f("fn log10(x: Float) -> Float", "Base-10 logarithm", math::log10),
                k("pi: Float", "Pi (3.14159...)", std::f64::consts::PI),
                f("fn pow(base: Float, exponent: Float) -> Float", "Exponentiation", math::pow),
                f("fn random() -> Float", "Random float in [0.0, 1.0)", math::random),
                f("fn random_int(lo: Int, hi: Int) -> Int", "Random integer in [lo, hi]", math::random_int),
                f("fn sin(x: Float) -> Float", "Sine", math::sin),
                f("fn sqrt(x: Float) -> Float", "Square root", math::sqrt),
                f("fn tan(x: Float) -> Float", "Tangent", math::tan),
            ],
        },
        module! {
            name: "time",
            page: "time.md",
            types: "\
                pub type Instant { epoch_ns: Int }\n\
                pub type Date { year: Int, month: Int, day: Int }\n\
                pub type Time { hour: Int, minute: Int, second: Int, ns: Int }\n\
                pub type DateTime { date: Date, time: Time }\n\
                pub type Duration { ns: Int }\n\
                pub type Weekday { Monday, Tuesday, Wednesday, Thursday, Friday, Saturday, Sunday }\n\
                pub type TimeError { ParseFormat(String), OutOfRange(String), InvalidFormat(String) }\n\
            ",
            error: "TimeError" => |tag, fields| shown(tag, fields, &[
                ("ParseFormat", "time parse error: {0}"),
                ("OutOfRange", "time out of range: {0}"),
                ("InvalidFormat", "time format error: {0}"),
            ]),
            rows: [
                f("fn now() -> Instant", "Current UTC time as nanosecond epoch", time::now),
                f("fn today() -> Date", "Current local date", time::today),
                f("fn date(year: Int, month: Int, day: Int) -> Result(Date, TimeError)", "Validated date from year, month, day", time::date),
                f("fn time(hour: Int, min: Int, sec: Int) -> Result(Time, TimeError)", "Validated time from hour, min, sec (ns=0)", time::time),
                f("fn datetime(date: Date, time: Time) -> DateTime", "Combine date and time (infallible)", time::datetime),
                f("fn to_datetime(instant: Instant, offset_minutes: Int) -> DateTime", "Convert instant to local datetime with UTC offset in minutes", time::to_datetime),
                f("fn to_instant(datetime: DateTime, offset_minutes: Int) -> Instant", "Convert local datetime to instant with UTC offset in minutes", time::to_instant),
                f("fn format(datetime: DateTime, pattern: String) -> Result(String, TimeError)", "Format datetime with strftime pattern", time::format),
                f("fn format_date(date: Date, pattern: String) -> Result(String, TimeError)", "Format date with strftime pattern", time::format_date),
                f("fn parse(s: String, pattern: String) -> Result(DateTime, TimeError)", "Parse string into datetime with strftime pattern", time::parse),
                f("fn parse_date(s: String, pattern: String) -> Result(Date, TimeError)", "Parse string into date with strftime pattern", time::parse_date),
                f("fn parse_instant(s: String, pattern: String) -> Result(Instant, TimeError)", "Parse string with a UTC offset (`%z`, `%:z`, or `Z`) into the instant it names", time::parse_instant),
                f("fn add_days(date: Date, days: Int) -> Date", "Add/subtract days from a date", time::add_days),
                f("fn add_months(date: Date, months: Int) -> Date", "Add/subtract months, clamping to end-of-month", time::add_months),
                f("fn add(instant: Instant, duration: Duration) -> Instant", "Add duration to an instant", time::add),
                f("fn since(from: Instant, to: Instant) -> Duration", "Signed duration between two instants (to − from)", time::since),
                f("fn hours(n: Int) -> Duration", "Create duration from hours", time::hours),
                f("fn minutes(n: Int) -> Duration", "Create duration from minutes", time::minutes),
                f("fn seconds(n: Int) -> Duration", "Create duration from seconds", time::seconds),
                f("fn ms(n: Int) -> Duration", "Create duration from milliseconds", time::ms),
                f("fn micros(n: Int) -> Duration", "Create duration from microseconds", time::micros),
                f("fn nanos(n: Int) -> Duration", "Create duration from nanoseconds", time::nanos),
                f("fn weekday(date: Date) -> Weekday", "Day of the week", time::weekday),
                f("fn days_between(from: Date, to: Date) -> Int", "Signed number of days between two dates", time::days_between),
                f("fn days_in_month(year: Int, month: Int) -> Int", "Days in month for given year and month", time::days_in_month),
                f("fn is_leap_year(year: Int) -> Bool", "Check if a year is a leap year", time::is_leap_year),
                f("fn sleep(duration: Duration) -> ()", "Fiber-aware sleep", time::sleep),
            ],
        },
        module! {
            name: "http",
            page: "http.md",
            types: "\
                pub type Method { GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS }\n\
                pub type Response { status: Int, body: Bytes, headers: Map(String, String) }\n\
                pub type Request { method: Method, url: Url, headers: Map(String, String), body: Bytes, peer: String }\n\
                pub type HttpError { Connect(String), Tls(String), Timeout, InvalidUrl(String), InvalidResponse(String), ClosedEarly, TooManyRedirects, Other(String) }\n\
            ",
            derives: [("Response", &["Equal", "Hash", "Display"]), ("Request", &["Equal", "Hash", "Display"])],
            error: "HttpError" => http_error::error_text,
            rows: [
                f("fn get(u: Url) -> Result(Response, HttpError)", "HTTP GET request", http::get).feature("http"),
                f("fn request(method: Method, u: Url, body: Bytes, headers: Map(String, String)) -> Result(Response, HttpError)", "HTTP request with method, URL, body, headers", http::request).feature("http"),
                f("fn request_once(method: Method, u: Url, body: Bytes, headers: Map(String, String)) -> Result(Response, HttpError)", "One HTTP request, whose redirect is the response, not followed", http::request_once).feature("http"),
                f("fn serve(listener: TcpListener, handler: Fn(Request) -> Response) -> ()", "Serve HTTP on a listener made with `tcp.listen`, a task per connection", http::serve).feature("http"),
            ],
        },
        module! {
            name: "fs",
            page: "io-fs.md",
            types: "\
                pub type FileStat { size: Int, is_file: Bool, is_dir: Bool, is_symlink: Bool, modified: Option(DateTime), readonly: Bool, mode: Int, accessed: Option(DateTime), created: Option(DateTime) }\n\
            ",
            rows: [
                f("fn copy(from: String, to: String) -> Result((), IoError)", "Copy a file", io::fs::copy),
                f("fn exists(path: String) -> Bool", "Check if path exists", io::fs::exists),
                f("fn glob(pattern: String) -> Result(List(String), IoError)", "Match paths by glob pattern", io::fs::glob),
                f("fn is_dir(path: String) -> Bool", "Check if path is a directory", io::fs::is_dir),
                f("fn is_file(path: String) -> Bool", "Check if path is a file", io::fs::is_file),
                f("fn is_symlink(path: String) -> Bool", "Check if path is a symlink (without following)", io::fs::is_symlink),
                f("fn list_dir(path: String) -> Result(List(String), IoError)", "List entries in a directory", io::fs::list_dir),
                f("fn mkdir(path: String) -> Result((), IoError)", "Create a directory (and parents)", io::fs::mkdir),
                f("fn read_link(path: String) -> Result(String, IoError)", "Read a symlink's target (without following)", io::fs::read_link),
                f("fn remove(path: String) -> Result((), IoError)", "Remove a file or empty directory", io::fs::remove),
                f("fn remove_all(path: String) -> Result((), IoError)", "Remove a file, or a directory and everything in it", io::fs::remove_all),
                f("fn rename(from: String, to: String) -> Result((), IoError)", "Rename / move a file or directory", io::fs::rename),
                f("fn stat(path: String) -> Result(FileStat, IoError)", "Fetch filesystem metadata for a path", io::fs::stat),
                f("fn walk(root: String) -> Result(List(String), IoError)", "Recursively list all paths under a directory", io::fs::walk),
            ],
        },
        module! {
            name: "env",
            page: "io-fs.md",
            rows: [
                f("fn get(key: String) -> Option(String)", "Read an environment variable", io::env::get),
                f("fn set(key: String, value: String) -> ()", "Set an environment variable", io::env::set),
                f("fn remove(name: String) -> ()", "Unset an environment variable (idempotent)", io::env::remove),
                f("fn vars() -> List((String, String))", "Snapshot every environment variable", io::env::vars),
            ],
        },
        module! {
            name: "postgres",
            feature: "postgres",
            page: "postgres.md",
            types: "\
                pub type PostgresError { Connect(String), Tls(String), AuthFailed(String), Query(String, String), TypeMismatch(String, String, String), NoSuchColumn(String), Closed, Timeout, TxnAborted, CommitUnknown, Other(String) }\n\
                pub type Notification { channel: String, payload: String, pid: Int }\n\
            ",
            opaque: [("PgPool", 0), ("PgTx", 0), ("PgCursor", 1)],
            error: "PostgresError" => postgres::error_text,
            rows: [
                f("fn connect(url: String) -> Result(PgPool, PostgresError)", "Open a connection pool from a `postgresql://` URL (uses r2d2 defaults)", postgres::connect),
                f("fn connect_with(url: String, opts: Map(String, Int)) -> Result(PgPool, PostgresError)", "Like `connect` with a tunable options bag (see [Connect options](#connect-options))", postgres::connect_with),
                f("fn query(conn: a, sql: String, params: p, type r) -> Result(List(r), PostgresError)", "Run a statement and decode its rows into a record type (or json.Value)", postgres::query).connection().statement().decodes(Decoding::POSTGRES),
                f("fn execute(conn: a, sql: String, params: p) -> Result(Int, PostgresError)", "Run a statement and return the number of rows it affected", postgres::execute).connection().statement(),
                f("fn transact(pool: PgPool, f: Fn(PgTx) -> Result(a, PostgresError)) -> Result(a, PostgresError)", "Pin a single connection for a transaction; callback runs inside BEGIN/COMMIT", postgres::transact),
                f("fn close(pool: PgPool) -> ()", "Drop the pool; a later statement on it is `Err(Closed)`", postgres::close),
                f("fn stream(conn: a, sql: String, params: p, type r) -> Result(Channel(Result(r, PostgresError)), PostgresError)", "Stream decoded rows through a bounded channel (backpressured)", postgres::stream).connection().statement().decodes(Decoding::POSTGRES),
                f("fn cursor(tx: PgTx, sql: String, params: p, batch_size: Int, type r) -> Result(PgCursor(r), PostgresError)", "Declare a server-side cursor with batch size", postgres::cursor).statement().decodes(Decoding::POSTGRES),
                f("fn cursor_next(cursor: PgCursor(r)) -> Result(List(r), PostgresError)", "Fetch the next batch of decoded rows from a cursor", postgres::cursor_next),
                f("fn cursor_close(cursor: PgCursor(r)) -> Result((), PostgresError)", "Release a cursor and its underlying connection", postgres::cursor_close),
                f("fn listen(pool: PgPool, channel: String) -> Result(Channel(Result(Notification, PostgresError)), PostgresError)", "LISTEN on a channel; delivers async notifications", postgres::listen),
                f("fn notify(conn: a, channel: String, payload: String) -> Result((), PostgresError)", "NOTIFY a channel with a payload", postgres::notify).connection(),
            ],
        },
        module! {
            name: "bytes",
            page: "bytes.md",
            types: "\
                pub type BytesError { InvalidUtf8(Int), InvalidHex(String), InvalidBase64(String), ByteOutOfRange(Int) }\n\
            ",
            error: "BytesError" => |tag, fields| shown(tag, fields, &[
                ("InvalidUtf8", "invalid UTF-8 at byte {0}"),
                ("InvalidHex", "invalid hex: {0}"),
                ("InvalidBase64", "invalid base64: {0}"),
                ("ByteOutOfRange", "byte value out of range (expected 0..=255): {0}"),
            ]),
            rows: [
                f("fn concat(a: Bytes, b: Bytes) -> Bytes", "Concatenate two byte sequences", bytes::concat),
                f("fn concat_all(parts: List(Bytes)) -> Bytes", "Concatenate every element of a list", bytes::concat_all),
                f("fn contains(b: Bytes, needle: Bytes) -> Bool", "True if `needle` appears in `b`", bytes::contains),
                f("fn empty() -> Bytes", "Zero-length byte sequence", bytes::empty),
                f("fn ends_with(b: Bytes, suffix: Bytes) -> Bool", "True if `b` ends with `suffix`", bytes::ends_with),
                f("fn from_base64(s: String) -> Result(Bytes, BytesError)", "Decode base64 string", bytes::from_base64),
                f("fn from_hex(s: String) -> Result(Bytes, BytesError)", "Decode hex string (case-insensitive)", bytes::from_hex),
                f("fn from_list(xs: List(Int)) -> Result(Bytes, BytesError)", "Build from a list of byte values (0..=255)", bytes::from_list),
                f("fn from_string(s: String) -> Bytes", "UTF-8 encode a string", bytes::from_string),
                f("fn get(b: Bytes, i: Int) -> Option(Int)", "The byte at index, or None", bytes::get),
                f("fn index_of(b: Bytes, needle: Bytes) -> Option(Int)", "First offset at which `needle` appears", bytes::index_of),
                f("fn is_empty(b: Bytes) -> Bool", "True if there are no bytes", bytes::is_empty),
                f("fn length(b: Bytes) -> Int", "Number of bytes", bytes::length),
                f("fn slice(b: Bytes, start: Int, end: Int) -> Bytes", "The bytes from `start` up to `end`, both cut to the bytes there are", bytes::slice),
                f("fn split(b: Bytes, sep: Bytes) -> List(Bytes)", "Split on every occurrence of `sep` (an empty `sep` splits into the single bytes)", bytes::split),
                f("fn starts_with(b: Bytes, prefix: Bytes) -> Bool", "True if `b` begins with `prefix`", bytes::starts_with),
                f("fn to_base64(b: Bytes) -> String", "Encode as base64", bytes::to_base64),
                f("fn to_hex(b: Bytes) -> String", "Encode as lowercase hex", bytes::to_hex),
                f("fn to_list(b: Bytes) -> List(Int)", "Materialize as a list of byte values", bytes::to_list),
                f("fn to_string(b: Bytes) -> Result(String, BytesError)", "UTF-8 decode (errors on invalid UTF-8)", bytes::to_string),
                f("fn to_string_lossy(b: Bytes) -> String", "UTF-8 decode, each invalid sequence as U+FFFD", bytes::to_string_lossy),
            ],
        },
        module! {
            name: "crypto",
            page: "crypto.md",
            types: "\
                pub type CryptoError { InvalidLength(Int), Other(String) }\n\
            ",
            error: "CryptoError" => crypto::error_text,
            rows: [
                f("fn sha256(data: Bytes) -> Bytes", "SHA-256 digest (32 bytes)", crypto::sha256),
                f("fn sha512(data: Bytes) -> Bytes", "SHA-512 digest (64 bytes)", crypto::sha512),
                f("fn md5(data: Bytes) -> Bytes", "MD5 digest (16 bytes) — **legacy / non-security use only**", crypto::md5),
                f("fn blake2b(data: Bytes) -> Bytes", "BLAKE2b-512 digest (64 bytes), RFC 7693", crypto::blake2b),
                f("fn hmac_sha256(key: Bytes, msg: Bytes) -> Bytes", "HMAC-SHA256 over `(key, msg)` (32 bytes)", crypto::hmac_sha256),
                f("fn hmac_sha512(key: Bytes, msg: Bytes) -> Bytes", "HMAC-SHA512 over `(key, msg)` (64 bytes)", crypto::hmac_sha512),
                f("fn random_bytes(n: Int) -> Result(Bytes, CryptoError)", "OS CSPRNG, `0..=1_048_576` bytes", crypto::random_bytes),
                f("fn constant_time_eq(a: Bytes, b: Bytes) -> Bool", "Timing-safe comparison (lengths leak)", crypto::constant_time_eq),
            ],
        },
        module! {
            name: "url",
            page: "url.md",
            types: "\
                pub type UrlError { Invalid(String, Int), InvalidPart(String) }\n\
            ",
            opaque: [("Url", 0)],
            error: "UrlError" => |tag, fields| shown(tag, fields, &[
                ("Invalid", "{0}, at {1}"),
                ("InvalidPart", "{0}"),
            ]),
            rows: [
                f("fn parse(text: String) -> Result(Url, UrlError)", "Read a URL, in its normal form", url::parse),
                f("fn resolve(base: Url, reference: String) -> Result(Url, UrlError)", "The URL a reference (`../x`, `?q`, `//h/x`) names on the page `base`", url::resolve),
                f("fn to_string(u: Url) -> String", "The whole text, user and password included", url::to_string),
                f("fn scheme(u: Url) -> String", "The scheme: `https`", url::scheme),
                f("fn user(u: Url) -> String", "The user, decoded; `\"\"` for none", url::user),
                f("fn password(u: Url) -> String", "The password, decoded; `\"\"` for none", url::password),
                f("fn host(u: Url) -> String", "The host: a name, an IPv4 address, `[::1]`, or `\"\"`", url::host),
                f("fn port(u: Url) -> Option(Int)", "The port; `None` when not written or the scheme's own", url::port),
                f("fn path(u: Url) -> String", "The path as it stands in the URL, escaped", url::path),
                f("fn segments(u: Url) -> List(String)", "The path's segments, decoded", url::segments),
                f("fn query(u: Url) -> List((String, String))", "The query's pairs, decoded (`+` is a space)", url::query),
                f("fn query_text(u: Url) -> String", "The query as it stands in the URL, escaped, without `?`", url::query_text),
                f("fn fragment(u: Url) -> String", "The fragment, decoded; `\"\"` for none", url::fragment),
                f("fn with_scheme(u: Url, scheme: String) -> Result(Url, UrlError)", "The URL with another scheme", url::with_scheme),
                f("fn with_user(u: Url, user: String) -> Url", "The URL with another user, escaped; `\"\"` removes it", url::with_user),
                f("fn with_password(u: Url, password: String) -> Url", "The URL with another password, escaped; `\"\"` removes it", url::with_password),
                f("fn with_host(u: Url, host: String) -> Result(Url, UrlError)", "The URL with another host", url::with_host),
                f("fn with_port(u: Url, port: Option(Int)) -> Result(Url, UrlError)", "The URL with another port; `None` for the scheme's own", url::with_port),
                f("fn with_segments(u: Url, segments: List(String)) -> Result(Url, UrlError)", "The URL with the path of these segments, escaped", url::with_segments),
                f("fn add_segments(u: Url, segments: List(String)) -> Result(Url, UrlError)", "The URL with these segments, escaped, after its path", url::add_segments),
                f("fn with_query(u: Url, pairs: List((String, String))) -> Url", "The URL with the query of these pairs, escaped; `[]` removes it", url::with_query),
                f("fn with_fragment(u: Url, fragment: String) -> Url", "The URL with another fragment, escaped; `\"\"` removes it", url::with_fragment),
                f("fn escape(text: String) -> String", "Escape every byte but `A-Z a-z 0-9 - . _ ~` as `%HH`", url::escape),
                f("fn unescape(text: String) -> Result(String, UrlError)", "Decode the `%HH` escapes of a text", url::unescape),
                f("fn encode_form(pairs: List((String, String))) -> String", "Build an `application/x-www-form-urlencoded` body", url::encode_form),
                f("fn decode_form(body: String) -> Result(List((String, String)), UrlError)", "Read an `application/x-www-form-urlencoded` body into pairs", url::decode_form),
            ],
        },
        module! {
            name: "tcp",
            feature: "tcp",
            page: "tcp.md",
            types: "\
                pub type TcpError { Connect(String), Bind(String), Tls(String), Closed, Timeout, Other(String) }\n\
            ",
            opaque: [("TcpListener", 0), ("TcpStream", 0)],
            error: "TcpError" => |tag, fields| shown(tag, fields, &[
                ("Connect", "tcp connect failed: {0}"),
                ("Bind", "tcp listen failed: {0}"),
                ("Tls", "tcp TLS error: {0}"),
                ("Closed", "tcp connection or listener closed"),
                ("Timeout", "tcp operation timed out"),
                ("Other", "{0}"),
            ]),
            rows: [
                f("fn accept(listener: TcpListener) -> Result(TcpStream, TcpError)", "Wait for an incoming connection (cooperative I/O)", tcp::accept),
                f("fn close(stream: TcpStream) -> ()", "Shut the connection down: operations in flight on it return, later ones give `Err(Closed)`", tcp::close),
                f("fn close_listener(listener: TcpListener) -> ()", "Stop listening: later connects are refused, a waiting accept gives `Err(Closed)`, `http.serve` on it answers what is in flight and returns", tcp::close_listener),
                f("fn connect(addr: String) -> Result(TcpStream, TcpError)", "Open a TCP connection to `host:port` (cooperative I/O)", tcp::connect),
                f("fn listen(addr: String) -> Result(TcpListener, TcpError)", "Bind a TCP listener to `host:port`", tcp::listen),
                f("fn local_port(listener: TcpListener) -> Int", "The port the listener is bound to: the one the system chose for port `0`", tcp::local_port),
                f("fn peer_addr(stream: TcpStream) -> Result(String, TcpError)", "The address of the other end, as `ip:port`", tcp::peer_addr),
                f("fn read(stream: TcpStream, max: Int) -> Result(Bytes, TcpError)", "Read up to `max` bytes (cooperative)", tcp::read),
                f("fn read_exact(stream: TcpStream, n: Int) -> Result(Bytes, TcpError)", "Read exactly `n` bytes (cooperative; loops)", tcp::read_exact),
                f("fn set_nodelay(stream: TcpStream, on: Bool) -> Result((), TcpError)", "Send small writes at once (`true`) instead of gathering them (Nagle's algorithm, the default)", tcp::set_nodelay),
                f("fn write(stream: TcpStream, data: Bytes) -> Result((), TcpError)", "Write the entire buffer and flush (cooperative)", tcp::write),
                f("fn connect_tls(addr: String, hostname: String) -> Result(TcpStream, TcpError)", "Open a TCP connection then complete the TLS client handshake against `hostname`", tcp::connect_tls).feature("tcp-tls"),
                f("fn tls_server(conn: TcpStream, cert_pem: Bytes, key_pem: Bytes) -> Result(TcpStream, TcpError)", "Run the TLS server handshake on an accepted connection with the PEM cert chain + key; `conn` is taken (cooperative I/O)", tcp::tls_server).feature("tcp-tls"),
                f("fn tls_server_mtls(conn: TcpStream, cert_pem: Bytes, key_pem: Bytes, client_ca_pem: Bytes) -> Result(TcpStream, TcpError)", "Like `tls_server`, but the client must present a cert chaining to the CA PEM bundle (mutual TLS)", tcp::tls_server_mtls).feature("tcp-tls"),
            ],
        },
        module! {
            name: "stream",
            page: "stream.md",
            rows: [
                f("fn from_list(xs: List(a)) -> Channel(a)", "Emit list elements then close", stream::from_list),
                f("fn from_range(lo: Int, hi: Int) -> Channel(Int)", "Emit `lo..=hi` then close", stream::from_range),
                f("fn repeat(x: a) -> Channel(a)", "Infinite — pair with `take`", stream::repeat),
                f("fn unfold(seed: a, f: Fn(a) -> Option((b, a))) -> Channel(b)", "Generator (closes on `None`)", stream::unfold),
                f("fn from_fn(feed: Fn(Channel(a)) -> ()) -> Channel(a)", "Emit what `feed` sends on its channel; close when it returns", stream::from_fn),
                f("fn file_chunks(path: String, size: Int) -> Channel(Result(Bytes, IoError))", "Read file in chunks", stream::file_chunks),
                f("fn file_lines(path: String) -> Channel(Result(String, IoError))", "Read file line-by-line", stream::file_lines),
                f("fn stdin_lines() -> Channel(Result(String, IoError))", "Read stdin line-by-line", stream::stdin_lines),
                f("fn tcp_chunks(stream: TcpStream, size: Int) -> Channel(Result(Bytes, TcpError))", "Read TCP in chunks", stream::tcp_chunks).feature("tcp"),
                f("fn tcp_lines(stream: TcpStream) -> Channel(Result(String, TcpError))", "Read TCP line-by-line", stream::tcp_lines).feature("tcp"),
                f("fn map(ch: Channel(a), f: Fn(a) -> b) -> Channel(b)", "Apply `f` to each element", stream::map),
                f("fn filter(ch: Channel(a), pred: Fn(a) -> Bool) -> Channel(a)", "Keep the elements `pred` accepts", stream::filter),
                f("fn flat_map(ch: Channel(a), f: Fn(a) -> List(b)) -> Channel(b)", "Emit each element of `f(x)`", stream::flat_map),
                f("fn take(ch: Channel(a), n: Int) -> Channel(a)", "The first `n` elements", stream::take),
                f("fn drop(ch: Channel(a), n: Int) -> Channel(a)", "Skip the first `n` elements", stream::drop),
                f("fn take_while(ch: Channel(a), pred: Fn(a) -> Bool) -> Channel(a)", "Elements until `pred` first rejects one", stream::take_while),
                f("fn drop_while(ch: Channel(a), pred: Fn(a) -> Bool) -> Channel(a)", "Skip elements until `pred` first rejects one", stream::drop_while),
                f("fn chunks(ch: Channel(a), n: Int) -> Channel(List(a))", "Group elements into lists of `n`", stream::chunks),
                f("fn scan(ch: Channel(a), init: b, f: Fn(b, a) -> b) -> Channel(b)", "Running fold: emit each accumulator", stream::scan),
                f("fn enumerate(ch: Channel(a)) -> Channel((Int, a))", "Pair each element with its index, from 0", stream::enumerate),
                f("fn dedup(ch: Channel(a)) -> Channel(a) where a: Equal", "Drop consecutive duplicates", stream::dedup),
                f("fn buffered(ch: Channel(a), n: Int) -> Channel(a)", "Read up to `n` values ahead of the reader", stream::buffered),
                f("fn merge(chs: List(Channel(a))) -> Channel(a)", "Interleave several streams as elements arrive", stream::merge),
                f("fn concat(chs: List(Channel(a))) -> Channel(a)", "One stream after another", stream::concat),
                f("fn zip(a: Channel(a), b: Channel(b)) -> Channel((a, b))", "Pair elements of two streams", stream::zip),
                f("fn collect(ch: Channel(a)) -> List(a)", "Drain into a list", stream::collect),
                f("fn fold(ch: Channel(a), init: b, f: Fn(b, a) -> b) -> b", "Reduce to a single value", stream::fold),
                f("fn fold_until(ch: Channel(a), init: b, f: Fn(b, a) -> Step(b)) -> b", "Fold until a step gives `Stop` or the stream ends; a `Stop` stops the stream", stream::fold_until),
                f("fn length(ch: Channel(a)) -> Int", "Number of elements", stream::length),
                f("fn first(ch: Channel(a)) -> Option(a)", "The first element, or `None`", stream::first),
                f("fn last(ch: Channel(a)) -> Option(a)", "The last element, or `None`", stream::last),
                f("fn write_to_file(ch: Channel(Bytes), path: String) -> Result((), IoError)", "Write each chunk to a file", stream::write_to_file),
                f("fn write_to_tcp(ch: Channel(Bytes), stream: TcpStream) -> Result((), TcpError)", "Write each chunk to a TCP stream", stream::write_to_tcp).feature("tcp"),
            ],
        },
        module! {
            name: "uuid",
            page: "uuid.md",
            types: "\
                pub type UuidError { Invalid(String) }\n\
            ",
            error: "UuidError" => |tag, fields| shown(tag, fields, &[
                ("Invalid", "invalid uuid: {0}"),
            ]),
            rows: [
                f("fn v4() -> String", "Random UUID (version 4, CSPRNG-backed)", uuid::v4),
                f("fn v7() -> String", "Time-ordered UUID (version 7, RFC 9562)", uuid::v7),
                f("fn parse(s: String) -> Result(String, UuidError)", "Validate + canonicalize any-version UUID", uuid::parse),
                f("fn nil() -> String", "The all-zero UUID sentinel", uuid::nil),
                f("fn is_valid(s: String) -> Bool", "Predicate form of `parse`", uuid::is_valid),
            ],
        },
        module! {
            name: "process",
            page: "process.md",
            types: "\
                pub type Signal { Interrupt, Terminate }\n\
            ",
            rows: [
                f("fn exit(code: Int) -> Never", "End the program with an exit code", process::exit),
                f("fn stop_signals() -> Channel(Signal)", "A channel that the first SIGINT or SIGTERM is sent into, instead of ending the process", process::stop_signals),
            ],
        },
        module! {
            name: "csv",
            page: "csv.md",
            types: "\
                pub type CsvError { Syntax(String, Int), TypeMismatch(String, String), MissingField(String), Other(String) }\n\
            ",
            error: "CsvError" => |tag, fields| shown(tag, fields, &[
                ("Syntax", "csv syntax error at byte {1}: {0}"),
                ("TypeMismatch", "csv type mismatch: expected {0}, got {1}"),
                ("MissingField", "csv missing field: {0}"),
                ("Other", "{0}"),
            ]),
            rows: [
                f("fn parse(text: String, type a) -> Result(List(a), CsvError)", "Every row of a text with a header as a record of the type, its fields by their columns' names", csv::parse).decodes(Decoding::CSV),
                f("fn join_line(fields: List(String)) -> String", "The fields as one line: a field with a comma, a quote or a line break quoted, its quotes doubled", csv::join_line),
                f("fn parse_with(text: String, columns: Map(String, String), type a) -> Result(List(a), CsvError)", "As `csv.parse`, each field the map names read from the column the map gives for it", csv::parse_with).decodes(Decoding::CSV),
                f("fn split_line(line: String) -> Result(List(String), CsvError)", "The fields of one line: quoted fields and `\"\"` escapes as RFC 4180 writes them", csv::split_line),
                f("fn stringify(rows: List(a)) -> String", "A header of the field names, then a line for each record: the text `csv.parse` reads back", csv::stringify).writes(Decoding::CSV),
            ],
        },
    ]
}
