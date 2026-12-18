//! Measures of text that more than one part of silt needs: the edit
//! distance behind every "did you mean" hint, the checker's
//! (`typechecker::suggest`) and the command line's (an unknown command
//! of `silt`); and the hiding of a URL's user and password in a text
//! that is shown, by the rule of the http client's errors (a git URL is
//! hidden by the rule of `git::display_url`); the wording of a TOML
//! syntax error; the characters a reader cannot see.

/// The places of `msg` that hold the user and password of a URL, the
/// one rule of what is hidden: whatever stands after a `//`, of any
/// scheme or of none (`https://u:p@h`, `ftp://u:p@h`, `//u:p@h`), up to
/// the LAST `@` of that URL (it ends at a space, a tab or a line feed).
/// The user and password a client sends are before the last `@` of the
/// authority; a password with a raw `/`, `?` or `#` in it ends the
/// authority there, and the rest of it, with its `@`, is in what reads
/// as the path or the query (`http://user:1234/ss@host/`), which no shape
/// tells from an `@` of a path. So the text before any `@` of a URL is
/// hidden, the host too at times (`https://h/users/@me`): more than a
/// password, never less. `scheme://@host` has none. One pass over the
/// text; `looked` gains the bytes looked at (what a test asks: no more
/// than a few times the text's length).
#[cfg(feature = "http")]
fn userinfo_places(msg: &str, looked: &mut usize) -> Vec<std::ops::Range<usize>> {
    let mut places = Vec::new();
    // Where the search for a URL goes on: never back, so each byte is
    // looked at a bounded number of times.
    let mut at = 0;
    while let Some(found) = msg[at..].find("//") {
        *looked += found + 2;
        let host_start = at + found + 2;
        let url = &msg[host_start..];
        let end = url.find([' ', '\t', '\n']).unwrap_or(url.len());
        *looked += 2 * end;
        at = match url[..end].rfind('@') {
            Some(last @ 1..) => {
                places.push(host_start..host_start + last);
                host_start + last
            }
            // (`//@host`: nothing before its one `@`.)
            Some(_) => host_start,
            // No `@` in the rest of this URL: no `//` in it has one.
            None => host_start + end,
        };
    }
    places
}

/// `msg` with the user and password of every URL in it
/// ([`userinfo_places`]) replaced by `***`: what a message of the http
/// client that can quote a URL shows. `https://u:p@h/x` is shown
/// `https://***@h/x`, `https://h/users/@me` `https://***@me`.
#[cfg(all(feature = "http", any(test, feature = "test-hooks")))]
pub(crate) fn hide_url_userinfo(msg: &str) -> String {
    hide_url_userinfo_counting(msg, &mut 0)
}

/// [`hide_url_userinfo`], adding to `looked` the bytes it looked at.
#[cfg(feature = "http")]
pub(crate) fn hide_url_userinfo_counting(msg: &str, looked: &mut usize) -> String {
    let places = userinfo_places(msg, looked);
    let mut out = String::with_capacity(msg.len());
    let mut copied = 0;
    for place in places {
        out.push_str(&msg[copied..place.start]);
        out.push_str("***");
        copied = place.end;
    }
    out.push_str(&msg[copied..]);
    out
}

/// `name` folded for a comparison that sees no case and no `_`:
/// `my_shape`, `MyShape` and `My_Shape` are one.
pub(crate) fn folded(name: &str) -> String {
    (name.chars())
        .filter(|c| *c != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

/// Whether a reader cannot see the character `c` past the control
/// characters, or cannot tell it from another, so that two texts that
/// differ would look alike: such a character is written as an escape in
/// a quoted string (`\u{3164}`) and in a message of untrusted text, and
/// as `�` in a line of source a diagnostic shows. That is a character
/// that shows nothing or turns the text around (the format characters
/// and the fillers of [`crate::git::is_invisible_format_char`], the line
/// and paragraph separators); a space other than ASCII's (U+00A0,
/// U+1680, U+2000 to U+200A, U+202F, U+205F, U+3000), which looks like
/// one; a private-use character or a noncharacter, which a reader cannot
/// know. A variation selector and the combining grapheme joiner change
/// the character before them, so they count only where there is none
/// (`first`), as Rust's `escape_debug` does.
pub(crate) fn invisible(c: char, first: bool) -> bool {
    let attached = matches!(c, '\u{034F}' | '\u{180B}'..='\u{180D}' | '\u{FE00}'..='\u{FE0F}')
        || matches!(c, '\u{E0100}'..='\u{E01EF}');
    if attached {
        return first;
    }
    let code = c as u32;
    crate::git::is_invisible_format_char(c)
        || matches!(c, '\u{2028}' | '\u{2029}')
        || matches!(
            c,
            '\u{00A0}' | '\u{1680}' | '\u{2000}'
                ..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
        )
        || matches!(code, 0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD)
        || matches!(code, 0xFDD0..=0xFDEF)
        || code & 0xFFFE == 0xFFFE
}

/// The reason of a `toml` syntax error in silt's words, from the
/// crate's message, the one wording of `toml.parse`, `silt.toml` and
/// `silt.lock`: on one line (the crate writes what it expected on a
/// second one: "invalid table header\nduplicate key `a` in document
/// root"), with no reason left empty (a control character in a
/// comment), and a number too large worded as `int.parse` words it.
/// `rest` is the text from where the error is: an empty reason there,
/// with nothing but white space left, is a value missing at the end
/// (`a = `); a string the crate looked for where nothing but white space
/// or a comment is left on the line, a value missing at the end of the
/// line (`a = ⏎`). A line break between backticks is one of a key the
/// crate quotes (`"a\nb" = 1` given twice), not the crate's: it is
/// written `\n`.
pub(crate) fn toml_reason(message: &str, rest: &str) -> String {
    let mut quoted = false;
    let mut message_text = String::with_capacity(message.len());
    for c in message.chars() {
        quoted ^= c == '`';
        match c {
            '\n' if quoted => message_text.push_str("\\n"),
            c => message_text.push(c),
        }
    }
    let lines: Vec<&str> = (message_text.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let line_rest = rest.split('\n').next().unwrap_or("").trim();
    match lines.as_slice() {
        [] if rest.trim().is_empty() => "a value is missing at the end of the text".to_string(),
        ["invalid string", ..] if line_rest.is_empty() || line_rest.starts_with('#') => {
            "a value is missing at the end of the line".to_string()
        }
        [] => "a character that is not allowed here".to_string(),
        ["number too large to fit in target type"] => "number too large".to_string(),
        ["number too small to fit in target type"] => "number too small".to_string(),
        lines => lines.join(": "),
    }
}

/// The edit distance of `a` and `b`, by characters: the fewest
/// insertions, removals, replacements and swaps of two neighbouring
/// characters that make one the other, no character edited twice (a
/// swap, `Shpae` for `Shape`, is one slip). O(n*m) time and O(m)
/// extra space.
pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    (Distance::default().within(&a, &b, usize::MAX)).unwrap_or(usize::MAX)
}

/// The rows an [`edit_distance`] is counted in, kept for the next: a
/// guess counts one to each of thousands of names.
#[derive(Default)]
pub(crate) struct Distance {
    /// The rows of `i - 2`, `i - 1` and `i`.
    rows: [Vec<usize>; 3],
}

impl Distance {
    /// The [`edit_distance`] of `a` and `b` if it is at most `cap`;
    /// else None, told as soon as a row is past it.
    pub(crate) fn within(&mut self, a: &[char], b: &[char], cap: usize) -> Option<usize> {
        let (n, m) = (a.len(), b.len());
        if n.abs_diff(m) > cap {
            return None;
        }
        if n == 0 || m == 0 {
            return Some(n.max(m));
        }
        let [before, prev, curr] = &mut self.rows;
        for row in [&mut *before, &mut *prev, &mut *curr] {
            row.clear();
            row.resize(m + 1, 0);
        }
        for (j, at) in prev.iter_mut().enumerate() {
            *at = j;
        }
        for i in 1..=n {
            curr[0] = i;
            let mut least = i;
            for j in 1..=m {
                let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
                curr[j] = (prev[j] + 1).min(curr[j - 1] + 1).min(prev[j - 1] + cost);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    curr[j] = curr[j].min(before[j - 2] + 1);
                }
                least = least.min(curr[j]);
            }
            // (No later row is less than this one's least: a swap reaches
            // back a row, past a cell this row has at most one under.)
            if least > cap {
                return None;
            }
            std::mem::swap(before, prev);
            std::mem::swap(prev, curr);
        }
        (prev[m] <= cap).then_some(prev[m])
    }
}

#[cfg(test)]
mod tests {
    use super::edit_distance;
    #[cfg(feature = "http")]
    use super::hide_url_userinfo;

    /// The user and password of a URL in a message are `***`.
    #[cfg(feature = "http")]
    #[test]
    fn a_message_hides_the_user_and_password_of_a_url() {
        assert_eq!(
            hide_url_userinfo("x https://MU:MP@h/r y"),
            "x https://***@h/r y"
        );
        assert_eq!(
            hide_url_userinfo("x https://MU:1/MP@h/r y"),
            "x https://***@h/r y"
        );
    }

    #[test]
    fn the_distance_counts_the_edits() {
        assert_eq!(edit_distance("", ""), 0);
        assert_eq!(edit_distance("abc", ""), 3);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("abc", "abc"), 0);
        assert_eq!(edit_distance("pintln", "println"), 1);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        // A swap of two neighbours is one edit; a character is edited
        // once (`ca` to `abc` is three).
        assert_eq!(edit_distance("lenght", "length"), 1);
        assert_eq!(edit_distance("Shpae", "Shape"), 1);
        assert_eq!(edit_distance("ab", "ba"), 1);
        assert_eq!(edit_distance("ca", "abc"), 3);
        // By characters, not bytes.
        assert_eq!(edit_distance("é", "e"), 1);
        assert_eq!(edit_distance("éa", "aé"), 1);
        // The command line's typos.
        assert_eq!(edit_distance("chek", "check"), 1);
        assert_eq!(edit_distance("--verison", "--version"), 1);
    }
}
