//! Git operations for v0.8 path-and-git package manager. All ops shell
//! out to the user's system `git` binary; no libgit2 dep. Auth is
//! delegated to the user's existing git credential setup.
//!
//! # Cache layout
//!
//! ```text
//! <cache_root>/silt/git/
//!   <repository-hash>/
//!     <resolved-sha>/        # populated checkout at this commit
//!       silt.toml
//!       src/
//!         ...
//! ```
//!
//! `<cache_root>` is `$XDG_CACHE_HOME` on Unix when set, else `~/.cache`
//! when `$HOME` is set, else falls back to `/tmp`. On Windows we use
//! `%LOCALAPPDATA%`. The `<repository-hash>` is the sha256 of the
//! repository the URL names ([`repository_form`](crate::package_graph::repository_form),
//! however the URL is written: one repository has one directory per
//! commit) truncated to 16 hex chars — short enough to keep paths sane,
//! long enough to make collisions vanishingly unlikely.

use std::fmt::{self, Write as _};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use sha2::{Digest, Sha256};

// ── Public types ───────────────────────────────────────────────────────

/// A user-specified ref form for a git dependency.
///
/// `Rev` is locked verbatim. `Branch` is re-fetched (HEAD of the branch)
/// on `silt update`. `Tag` is re-resolved on `silt update` so a moved tag
/// produces a new lockfile SHA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRef {
    /// A commit id, full or a prefix of at least 7 hex characters. A
    /// prefix is resolved to the one commit it names (never to a tag or
    /// a branch of the same name), and the lock stores the full id.
    Rev(String),
    /// A branch name. Re-fetches HEAD on `silt update`.
    Branch(String),
    /// A tag name. Re-resolves on `silt update` if the tag moved.
    Tag(String),
}

impl GitRef {
    /// Returns the underlying ref string, useful for display and TOML
    /// rendering.
    pub(crate) fn as_ref_string(&self) -> &str {
        match self {
            GitRef::Rev(s) | GitRef::Branch(s) | GitRef::Tag(s) => s.as_str(),
        }
    }

    /// Returns a static label for the ref kind: `"rev"`, `"branch"`, or
    /// `"tag"`.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            GitRef::Rev(_) => "rev",
            GitRef::Branch(_) => "branch",
            GitRef::Tag(_) => "tag",
        }
    }
}

/// Errors produced by git operations.
#[derive(Debug)]
pub enum GitError {
    /// `git` binary not found on PATH.
    GitNotInstalled,
    /// Subprocess failed; carries the command + stderr.
    CommandFailed {
        command: String,
        stderr: String,
        exit_code: Option<i32>,
    },
    /// I/O error (cache dir creation, file ops).
    Io {
        context: String,
        error: std::io::Error,
    },
    /// Ref couldn't be resolved (no matching branch/tag/sha).
    RefNotFound { url: String, ref_spec: GitRef },
    /// A URL or commit id was rejected before it could reach `git` or a
    /// cache path. Carries the rendered, printable reason.
    InvalidInput(String),
    /// A short `rev` is the prefix of several commits.
    AmbiguousRev { url: String, rev: String },
    /// A checkout's `silt.toml` or `src/` holds a symbolic link, at
    /// `path` (relative to the checkout). A dependency's files must be
    /// its own.
    Symlink { path: PathBuf },
}

/// What every line of git's own output starts with when silt shows it.
/// A remote can send that text, so no line of it may be taken for one
/// of silt's.
const GIT_OUTPUT_PREFIX: &str = "  git: ";

impl fmt::Display for GitError {
    // Untrusted text, per variant:
    //   - `GitNotInstalled`: none.
    //   - `CommandFailed`: `command` holds the URL and the ref, which
    //     come from a manifest; `stderr` is git's output, which can
    //     carry text sent by the remote.
    //   - `Io`: none from a manifest. `context` holds a cache path
    //     built from the environment, `error` is the operating
    //     system's text.
    //   - `RefNotFound`: `url` and `ref_spec` come from a manifest.
    //   - `InvalidInput`: the message quotes a URL from a manifest or a
    //     commit id from a lockfile.
    //   - `AmbiguousRev`: both fields come from a manifest.
    //   - `Symlink`: the path is a file name of the repository.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Shadows the formatter: nothing below can be written without
        // going through the display rule.
        let mut f = EscapingWriter::new(f);
        match self {
            GitError::GitNotInstalled => write!(
                f,
                "`git` binary not found on PATH; install git to use git dependencies"
            ),
            GitError::CommandFailed {
                command,
                stderr,
                exit_code,
            } => {
                let code = exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into());
                write!(f, "git command failed (exit {code}): `{command}`")?;
                // Each line git wrote gets a line of its own, marked
                // as git's. An empty line is the prefix alone, without
                // its trailing space.
                for line in stderr.trim_end().lines() {
                    f.line_break()?;
                    if line.is_empty() {
                        write!(f, "{}", GIT_OUTPUT_PREFIX.trim_end())?;
                    } else {
                        write!(f, "{GIT_OUTPUT_PREFIX}{line}")?;
                    }
                }
                Ok(())
            }
            GitError::Io { context, error } => {
                write!(f, "git I/O error ({context}): {error}")
            }
            GitError::RefNotFound { url, ref_spec } => write!(
                f,
                "git ref not found: {} `{}` in {}",
                ref_spec.kind(),
                ref_spec.as_ref_string(),
                display_url(url)
            ),
            GitError::InvalidInput(message) => write!(f, "{message}"),
            GitError::AmbiguousRev { url, rev } => write!(
                f,
                "rev `{rev}` is the prefix of more than one commit in {}; \
                 write the full commit id",
                display_url(url)
            ),
            GitError::Symlink { path } => write!(
                f,
                "the repository holds a symbolic link, `{}`; a dependency may not \
                 contain symbolic links",
                path.display()
            ),
        }
    }
}

impl std::error::Error for GitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            GitError::Io { error, .. } => Some(error),
            _ => None,
        }
    }
}

// ── URL and commit-id validation ───────────────────────────────────────
//
// A git URL comes from a `silt.toml` (the local one or any transitive
// dependency's) or from the `silt add` command line, so it is untrusted
// input. Unvalidated, `git = "--upload-pack=<cmd>"` made `git ls-remote`
// run `<cmd>`. `validate_git_url` is the single rule every entry point
// shares: `Manifest::load`, `silt add`, and the git-invoking functions
// in this module.

/// URL schemes accepted by [`validate_git_url`].
const GIT_URL_SCHEMES: [&str; 5] = ["https://", "http://", "ssh://", "git://", "file://"];

/// The schemes of [`GIT_URL_SCHEMES`] whose URLs are read as the `url`
/// module reads one (port, host, escapes): `file://` is git's own (it
/// takes `file://C:/repo` on Windows, an empty port here).
const PARSED_GIT_URL_SCHEMES: [&str; 4] = ["https://", "http://", "ssh://", "git://"];

/// The accepted git URL forms, phrased for error messages.
const ACCEPTED_GIT_URL_FORMS: &str = concat!(
    "an `https://`, `http://`, `ssh://`, `git://` or `file://` URL, ",
    "`host:path` or `user@host:path`, ",
    "or a local path starting with `/`, `./` or `../`",
);

/// A git URL rejected by [`validate_git_url`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvalidGitUrl {
    /// The offending value, with control and invisible characters
    /// escaped so it is safe to print on a single line.
    pub url: String,
    /// The rule that failed, followed by the accepted forms.
    pub reason: String,
}

impl fmt::Display for InvalidGitUrl {
    // Both fields quote the URL, which comes from a manifest or from
    // the command line.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut f = EscapingWriter::new(f);
        write!(f, "invalid git URL `{}`: {}", self.url, self.reason)
    }
}

impl std::error::Error for InvalidGitUrl {}

/// Validate a git dependency URL.
///
/// Rejects, in this order:
///   - the empty string;
///   - anything starting with `-` (git would parse it as an option);
///   - off Windows, a Windows path (`C:\repo`, `\\server\share`), which
///     git there reads in another way;
///   - any character its form does not allow, see the table;
///   - anything that is not one of the accepted forms below.
///
/// Which characters a URL may hold depends on its form. It is in a
/// local form if it starts with `file://`, `/`, `./` or `../` (or, on
/// Windows, is a drive-absolute or UNC path). Every
/// other value is checked as a network form: `https://`, `http://`,
/// `ssh://`, `git://`, `host:path` and `user@host:path`.
///
/// | Character | Network forms | Local forms |
/// |---|---|---|
/// | a control character | rejected | rejected |
/// | U+0020, the ordinary space | rejected | accepted |
/// | any other whitespace character | rejected | rejected |
/// | an invisible or direction-control character | rejected | rejected |
/// | any other character that is not ASCII and not a letter or a digit | rejected | accepted |
/// | anything else | accepted | accepted |
///
/// So a network form holds printable ASCII without the space, and
/// letters and digits of any script. A local form holds whatever a
/// directory name holds and a reader can see: spaces, and punctuation,
/// symbols and combining marks of any script. The invisible and
/// direction-control characters are listed at
/// `is_invisible_format_char`; one of them makes a value read as
/// something it is not. The two rules stand on their own: neither is
/// derived from the rule for showing text ([`needs_escape`]).
///
/// Accepts:
///   - `https://`, `http://`, `ssh://`, `git://` and `file://` URLs with
///     something after the scheme, whose authority (the part up to the
///     first `/`) and the host inside it do not start with `-`;
///   - the scp-like forms `host:path` and `user@host:path`: a non-empty
///     `host` (and, when there is an `@`, a non-empty `user`) before
///     the first `:`, no `/` before that `:`, a `host` that does not
///     start with `-`, and a non-empty `path` that starts with none of
///     `-`, `:` and `//`;
///   - a local path: a value starting with `/`, `./` or `../` (on
///     Windows also a drive-absolute or UNC path).
///
/// The `path` rule of the scp-like forms is what keeps two dangerous
/// shapes out. `<transport>::<address>` (`ext::sh -c ...`) has a path
/// starting with `:`, and `<scheme>://...` with a scheme that is not
/// listed above has a path starting with `//`; git hands both to a
/// `git-remote-<name>` helper program.
///
/// On Windows, a drive-absolute path (`C:\repo`, `C:/repo`) and a UNC
/// path (`\\server\share`) are local paths too, as git takes them there
/// (`silt add --git ./lib` stores such a path made from the working
/// directory). Elsewhere such a value is refused: git there reads
/// `C:/repo` as the scp-like `host:path`, with the host `C`, and
/// `\\server\share` as a file name of the current directory (a host of
/// one letter is written `ssh://C/repo`).
pub(crate) fn validate_git_url(url: &str) -> Result<(), InvalidGitUrl> {
    match git_url_problem(url) {
        None => Ok(()),
        Some(problem) => {
            // A URL with its `//` left out has one fix, written out
            // whole (its user and password hidden, as everywhere).
            let fixed = [SCHEME_WITHOUT_SLASHES, SCHEME_IN_CAPITALS]
                .contains(&problem.as_str())
                .then(|| with_scheme_slashes(url))
                .flatten()
                .filter(|fixed| git_url_problem(fixed).is_none());
            let reason = match fixed {
                Some(fixed) => format!(
                    "{}: write it `{}`",
                    problem
                        .split_once(": ")
                        .map_or(problem.as_str(), |(what, _)| what),
                    shown_like(url, &fixed)
                ),
                None => format!("{problem}; expected {ACCEPTED_GIT_URL_FORMS}"),
            };
            Err(InvalidGitUrl {
                url: display_url(url),
                reason,
            })
        }
    }
}

/// `fixed`, the URL `url` written in another way, shown so that it shows
/// no more of it than `url` shows ([`display_url`]): when `url` is shown
/// with a part hidden (all before its last `@`), so is `fixed`, all after
/// its `://` and before its last `@` (`file://***@host/r.git`), whatever
/// its form would show of itself (a `file://` URL is shown whole after
/// its authority).
fn shown_like(url: &str, fixed: &str) -> String {
    match (userinfo_place(url), fixed.rfind('@')) {
        (Some(_), Some(last)) => {
            let start = fixed.find("://").map_or(0, |at| at + 3).min(last);
            escape_for_display(&format!("{}***{}", &fixed[..start], &fixed[last..]))
        }
        _ => display_url(fixed),
    }
}

/// The rule of [`validate_git_url`] that a URL of a known scheme with its
/// `//` left out breaks ([`is_scheme_without_slashes`]).
const SCHEME_WITHOUT_SLASHES: &str =
    "is a URL with its `//` left out: write `://` after the scheme";

/// The rule of [`validate_git_url`] that a URL's scheme is written in
/// lower case ([`is_scheme_in_capitals`]).
const SCHEME_IN_CAPITALS: &str =
    "is a URL with its scheme in capitals: write the scheme in lower case";

/// Whether `url` is written `<scheme>://` with one of the schemes of
/// [`GIT_URL_SCHEMES`] in capitals (`HTTPS://`, `File://`): silt reads
/// a scheme in one way.
fn is_scheme_in_capitals(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.bytes().any(|b| b.is_ascii_uppercase())
            && GIT_URL_SCHEMES
                .iter()
                .filter_map(|known| known.strip_suffix("://"))
                .any(|known| scheme.eq_ignore_ascii_case(known))
    })
}

/// `url`, a URL of a known scheme with its `//` left out or its scheme
/// in capitals, as it is written: `file:/srv/r.git` is
/// `file:///srv/r.git`, `https:host/r.git`, `https:/host/r.git` and
/// `HTTPS://host/r.git` are `https://host/r.git`. `None` when there is
/// no one way to write it: nothing after the scheme, or a `file:` URL of
/// a relative path. (Whether the result is a URL [`validate_git_url`]
/// takes is the caller's question.)
fn with_scheme_slashes(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once(':')?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme == "file" {
        // A file URL names an absolute path: `file://` and the path.
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        return rest.starts_with('/').then(|| format!("file://{rest}"));
    }
    let rest = (rest.strip_prefix("//").or_else(|| rest.strip_prefix('/'))).unwrap_or(rest);
    (!rest.is_empty() && !rest.starts_with('/')).then(|| format!("{scheme}://{rest}"))
}

impl InvalidGitUrl {
    /// The refusal as one sentence about `subject` (`--git URL \`x\``):
    /// the subject and the rule when the rule is said of it (`must not
    /// ...`, `is ...`), else the subject, `:` and the rule.
    pub(crate) fn sentence(&self, subject: &str) -> String {
        if self.reason.starts_with("must ") || self.reason.starts_with("is ") {
            format!("{subject} {}", self.reason)
        } else {
            format!("{subject}: {}", self.reason)
        }
    }
}

/// The rule of [`validate_git_url`] that `url` breaks, in words, or
/// `None` for a URL it accepts. (It names no part of `url`: the display
/// rule, [`userinfo_place`], asks it whether a value is refused.)
fn git_url_problem(url: &str) -> Option<String> {
    let local = is_local_git_url(url);
    // A local form may hold what a directory's name holds, but for a
    // control character, white space other than the space, and an
    // invisible or direction-control character.
    let is_forbidden: fn(char) -> bool = if local {
        |c| c.is_control() || (c.is_whitespace() && c != ' ') || is_invisible_format_char(c)
    } else {
        is_forbidden_in_network_form
    };
    let problem = if url.is_empty() {
        "must not be empty".to_string()
    } else if url.starts_with('-') {
        "must not start with `-`".to_string()
    } else if !cfg!(windows) && is_windows_absolute_path(url) && !url[1..].starts_with("://") {
        // (`c://x` is a URL of the scheme `c` to git, refused below as
        // one.) As git reads it: the short form when its first `:` has no
        // `/` before it (`C:\repo`, `\\h:p`), else a local path.
        let short_form = url
            .find(':')
            .is_some_and(|colon| !url[..colon].contains('/'));
        let read_as = if short_form {
            "a host and a path"
        } else {
            "a file name of the current directory"
        };
        format!(
            "is a Windows path, which git on this system would read as {read_as}: \
             write a path of this system, starting with `/`, `./` or `../`, or a URL"
        )
    } else if url.chars().any(is_forbidden) {
        // Which rule to name: whitespace and control characters first,
        // then the invisible characters, then the rest.
        let is_space_or_control = |c: char| c.is_control() || c.is_whitespace();
        if url
            .chars()
            .any(|c| is_forbidden(c) && is_space_or_control(c))
        {
            // The hint names what the value's own form allows.
            if local {
                "must not contain whitespace or control characters \
                 (the ordinary space is the only one a `file://` URL or a local path \
                 may contain)"
                    .to_string()
            } else {
                "must not contain whitespace or control characters \
                 (a space is allowed only in a `file://` URL or a local path)"
                    .to_string()
            }
        } else if url.chars().any(is_invisible_format_char) {
            "must not contain invisible or bidirectional formatting characters".to_string()
        } else {
            "must not contain non-ASCII characters other than letters and digits \
             (they are allowed only in a `file://` URL or a local path)"
                .to_string()
        }
    } else if is_scheme_without_slashes(url) {
        SCHEME_WITHOUT_SLASHES.to_string()
    } else if is_scheme_in_capitals(url) {
        SCHEME_IN_CAPITALS.to_string()
    } else if has_accepted_url_form(url) && is_scp_form_with_password(url) {
        "the form `user@host:path` holds no password (git would take what stands \
         before the first `:` for the host): leave the password out, and ssh asks \
         for it or uses a key; a path with an `@` in it is written with the user \
         in front (`git@host:dir/a@b`) or as an `ssh://` URL"
            .to_string()
    } else if has_accepted_url_form(url) {
        match not_a_url(url) {
            Some(why) => format!("is not a valid URL: {why}"),
            None if host_part_ends_early(url) => HOST_PART_ENDS_EARLY.to_string(),
            None => return None,
        }
    } else {
        match unaccepted_scheme(url) {
            Some(scheme) => format!(
                "is not a recognised git URL form: the scheme `{scheme}://` is not accepted, \
                 use `ssh://` or `https://` instead"
            ),
            None => "is not a recognised git URL form".to_string(),
        }
    };
    Some(problem)
}

/// Whether the git URL `url` names a repository on this machine: a
/// `file://` URL or a local path (starting with `/`, `./` or `../`, or
/// on Windows a drive or UNC path). On Windows, git takes any
/// one character and `:` in front for a drive (a letter, or any name
/// `subst` gave one), also with no slash after it
/// (`c:repo`, relative to the current directory of that drive), where
/// elsewhere it is the host of an scp-like URL; but only a value that
/// holds no other `:`, as a Windows path holds none: `u:word@host:path`
/// is the scp form there too, with the host `u`.
pub(crate) fn is_local_git_url(url: &str) -> bool {
    is_local_git_url_on(url, cfg!(windows))
}

/// [`is_local_git_url`] as it is on Windows (`windows`) or elsewhere.
fn is_local_git_url_on(url: &str, windows: bool) -> bool {
    // (Any one character, as Git for Windows takes a drive: `subst` can
    // name one `1:` or `ä:`.)
    let mut chars = url.char_indices();
    let drive = match (chars.next(), chars.next()) {
        (Some(_), Some((colon, ':'))) => !url[colon + 1..].contains(':'),
        _ => false,
    };
    url.starts_with("file://")
        || url.starts_with('/')
        || url.starts_with("./")
        || url.starts_with("../")
        || (windows && (drive || url.starts_with(r"\\")))
}

/// Whether `url` is a Windows drive-absolute path (`C:\repo`, `C:/repo`)
/// or a UNC path (`\\server\share`).
fn is_windows_absolute_path(url: &str) -> bool {
    let bytes = url.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
        // (A Windows path holds no other `:`; git reads `C:/a:b` as the
        // scp form with the host `C`.)
        && !url[2..].contains(':');
    drive || url.starts_with(r"\\")
}

/// Whether `url` starts with one of the schemes of [`GIT_URL_SCHEMES`]
/// and `:` (of any case) and no `//` follows: a URL mistyped, which
/// git would take for the scp form with the host `https`, `ssh` or
/// `file` (`https:/user:word@host/r.git`, `file:/srv/r.git`). A host
/// of one of these names is written as an `ssh://` URL
/// (`ssh://git/~/team/r.git`).
fn is_scheme_without_slashes(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    GIT_URL_SCHEMES
        .iter()
        .filter_map(|known| known.strip_suffix("://"))
        .any(|known| scheme.eq_ignore_ascii_case(known))
        && !rest.starts_with("//")
}

/// Whether `url`, which silt reads as the scp form ([`is_short_form_on`]),
/// holds a user and password, for which the form has no place: its first
/// `:` stands before its first `@`, whatever stands between them, the
/// shape `user:word@...` (`user:word@host:path`, `user:word@host/path`,
/// `user:wo/rd@host:path`, a URL with its scheme forgotten). git takes
/// what stands before the first `:` for the host, `user`, and the
/// password for a part of the path. A path with an `@` and no user in
/// front (`host:dir/a@b`) has the same shape, and is refused too: it is
/// written with the user in front (`git@host:dir/a@b`) or as an `ssh://`
/// URL. An `@` after the first `@` is one of the path, as git reads it
/// (`git@host:team/pkg@v2.git`).
fn is_scp_form_with_password(url: &str) -> bool {
    is_scp_form_with_password_on(url, cfg!(windows))
}

/// [`is_scp_form_with_password`] as it is on Windows (`windows`) or
/// elsewhere.
fn is_scp_form_with_password_on(url: &str, windows: bool) -> bool {
    let (Some(colon), Some(at)) = (url.find(':'), url.find('@')) else {
        return false;
    };
    is_short_form_on(url, windows) && colon < at
}

/// Whether silt reads `url` as git's short ssh form (`[user@]host:path`):
/// not a local form ([`is_local_git_url_on`]: on Windows also a value that
/// starts with one character and `:`, a drive), not a URL of an accepted
/// scheme, nor one with its `//` left out.
fn is_short_form_on(url: &str, windows: bool) -> bool {
    !is_local_git_url_on(url, windows)
        && !GIT_URL_SCHEMES.iter().any(|scheme| url.starts_with(scheme))
        && !is_scheme_without_slashes(url)
}

/// The scheme of a URL written as `<scheme>://...` whose scheme is not
/// one of `GIT_URL_SCHEMES`, such as `git+ssh` or `ftp`.
fn unaccepted_scheme(url: &str) -> Option<&str> {
    let (scheme, _) = url.split_once("://")?;
    let scheme_shaped = !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    let accepted = GIT_URL_SCHEMES
        .iter()
        .any(|known| known.strip_suffix("://") == Some(scheme));
    (scheme_shaped && !accepted).then_some(scheme)
}

/// The character rule of the network forms: is `c` a character that a
/// git URL of a network form must not hold? That is every control
/// character, every whitespace character, every invisible or
/// direction-control character, and every character that is not ASCII
/// and not a letter or a digit.
fn is_forbidden_in_network_form(c: char) -> bool {
    c.is_control()
        || c.is_whitespace()
        || is_invisible_format_char(c)
        || (!c.is_ascii() && !c.is_alphanumeric())
}

/// Invisible and direction-control characters: characters that show
/// nothing, or that change how the text around them is shown. The
/// standard library has no test for this, so the list is explicit. It
/// is Unicode's `Default_Ignorable_Code_Point` set, plus the
/// interlinear annotation characters and the blank Braille pattern:
///
///   - U+00AD, the soft hyphen;
///   - U+034F, the combining grapheme joiner;
///   - U+061C, the Arabic letter mark;
///   - U+115F, U+1160, U+3164 and U+FFA0, the Hangul fillers (blank,
///     and letters as far as [`char::is_alphanumeric`] is concerned);
///   - U+17B4 and U+17B5, the Khmer inherent vowels;
///   - U+180B to U+180F, the Mongolian variation selectors and vowel
///     separator;
///   - U+200B to U+200F, the zero-width space, the joiners and the
///     directional marks;
///   - U+202A to U+202E, the directional embeddings and overrides;
///   - U+2060 to U+206F, the word joiner, the invisible operators, the
///     directional isolates and the deprecated format characters;
///   - U+2800, the blank Braille pattern;
///   - U+FE00 to U+FE0F, the variation selectors;
///   - U+FEFF, the byte-order mark;
///   - U+FFF0 to U+FFFB, reserved and the interlinear annotation
///     characters;
///   - U+1BCA0 to U+1BCA3, the shorthand format controls;
///   - U+1D173 to U+1D17A, the musical format controls;
///   - U+E0000 to U+E0FFF, the tag characters and the variation
///     selectors supplement.
pub(crate) fn is_invisible_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{061C}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
    )
}

/// Shape check behind [`validate_git_url`]. Assumes the caller already
/// rejected empty strings, a leading `-`, and every forbidden
/// character.
fn has_accepted_url_form(url: &str) -> bool {
    if is_local_git_url(url) && !url.starts_with("file://") {
        return true;
    }
    for scheme in GIT_URL_SCHEMES {
        if let Some(rest) = url.strip_prefix(scheme) {
            // The authority is handed to `ssh` for `ssh://` URLs, so
            // neither it nor the host after an optional `user@` may be
            // option-shaped. `file://` URLs have an empty authority.
            let authority = rest.split('/').next().unwrap_or("");
            let host = authority.rsplit('@').next().unwrap_or(authority);
            return !rest.is_empty() && !authority.starts_with('-') && !host.starts_with('-');
        }
    }
    // scp-like `host:path` or `user@host:path`.
    let Some((before_colon, path)) = url.split_once(':') else {
        return false;
    };
    let host = match before_colon.split_once('@') {
        Some(("", _)) => return false,
        Some((_user, host)) => host,
        None => before_colon,
    };
    !host.is_empty()
        && !host.starts_with('-')
        && !before_colon.contains('/')
        && !path.is_empty()
        && !path.starts_with('-')
        // `<transport>::<address>`: a remote-helper program.
        && !path.starts_with(':')
        // `<scheme>://...` with an unlisted scheme: also a helper.
        && !path.starts_with("//")
}

/// What is wrong with `url` as a URL, for one of the schemes that are
/// read as URLs ([`PARSED_GIT_URL_SCHEMES`]): a port that is no port, a
/// host that is none, an escape that is none. `None` for a URL that
/// reads, and for any other form. (The URL is kept as written: silt.lock
/// and the cache name it so.) A fault that an `@` follows, which may lie
/// in the user or password, is named without its text or its place, which
/// the message hides; the scp form written with `ssh://`
/// (`ssh://git@host:team/repo.git`) is told the two forms to write, by
/// their shapes.
fn not_a_url(url: &str) -> Option<String> {
    let scheme = PARSED_GIT_URL_SCHEMES
        .iter()
        .find(|scheme| url.starts_with(**scheme))?;
    let why = crate::url::parse(url).err()?;
    let crate::url::UrlError::Invalid(what, at) = &why else {
        return Some(why.to_string());
    };
    // A fault with an `@` after it may lie in the user or password: a raw
    // `/`, `?` or `#` in a password ends the authority early, and the
    // message hides all of the text up to the last `@`. Such a fault is
    // named without its text or its place.
    if url.chars().skip(*at + 1).any(|c| c == '@') {
        return Some(
            "its user or password is not written as a URL takes it \
             (write a `%`, `@`, `:`, `/`, `?` or `#` in it as `%25`, `%40`, `%3A`, `%2F`, \
             `%3F`, `%23`)"
                .to_string(),
        );
    }
    // `ssh://git@host:team/repo.git`: the scp form's path after a `:`. Told
    // by its shapes only, so that nothing of the URL is repeated.
    let rest = &url[scheme.len()..];
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host_and_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, after)| after);
    let scp_like = host_and_port
        .split_once(':')
        .is_some_and(|(_, after)| !after.starts_with(|c: char| c.is_ascii_digit()));
    if *scheme == "ssh://" && what.starts_with("a port cannot hold") && scp_like {
        return Some(format!(
            "{why}; for the form `user@host:path` leave out `ssh://`, \
             or write the path after a `/`: `ssh://user@host/path`"
        ));
    }
    Some(why.to_string())
}

/// [`validate_git_url`] as a [`GitError`], for the functions below that
/// hand the URL to `git`.
fn check_url(url: &str) -> Result<(), GitError> {
    validate_git_url(url).map_err(|e| GitError::InvalidInput(e.to_string()))
}

// ── Printing untrusted text ────────────────────────────────────────────
//
// A `silt.toml` can be a dependency's, or a dependency's dependency's,
// and a `silt.lock` can be edited by hand, so every value read from
// either is untrusted. So is what `git` prints: a remote can send text.
// Printed as it is, a line break in such a value starts a line that
// reads like one of silt's own, and an escape character drives the
// terminal.
//
// One rule, `needs_escape`, says which characters are shown as escapes.
// The error types of this module, of `manifest` and of `lockfile` apply
// it to their whole message, not value by value: their `Display` impls
// write through an `EscapingWriter`, so a variant added later is
// covered as well.

/// The display rule: is `c` shown as an escape (`\n`, `\u{1b}`,
/// `\u{202e}`) when silt prints untrusted text?
///
/// The rule is a deny list. Escaped are exactly:
///   - every control character;
///   - every character a reader cannot see or tell from another
///     ([`crate::text::invisible`]): the no-break and the other unusual
///     spaces, the line and paragraph separators, every invisible or
///     direction-control character, the private-use characters and the
///     noncharacters.
///
/// Everything else is shown as it is: letters and digits, punctuation,
/// symbols and combining marks of any script. A directory named
/// `Projekte – 2024`, or a file name with a decomposed accent, reads as
/// it does in a file listing.
///
/// A backslash is shown as it is, and no character of an escape is
/// itself escaped, so escaping a text twice gives the same result as
/// escaping it once.
pub(crate) fn needs_escape(c: char) -> bool {
    c.is_control() || crate::text::invisible(c, true)
}

/// The bytes of the git URL `url` that hold its user and password: the
/// one place every printed form of a git URL hides. After the `//` of
/// `scheme://` (a scheme of two letters or more), all of it up to the last `@` (`https://***@host/r.git`),
/// a space or a `/` in a password included; of a mistyped URL
/// (`https:/user:word@host/r.git`), all of it before the last `@`. Any
/// other value is read as [`validate_git_url`] reads it: one it refuses
/// is hidden before its last `@` (`user:word@host:path`, shown
/// `***@host:path`; `user:wo@rd@host:path` too); git's short form that it
/// takes holds no password, and is shown as git reads it
/// (`git@host:path`, `git@host:team/pkg@v2.git`), as a
/// ref is (`v1@x`). A `file://` URL is hidden only up to an `@` of its
/// authority, what stands between `//` and the next `/`
/// (`file://***@host/srv/r.git`; `file:///srv/team@work/r.git` is shown as
/// written), and a local path not at all, but for one that starts with
/// `//` (`//user:word@host/r`): a directory may hold an `@`. An `@` of a
/// path or a query of another URL is taken for the end of a user too:
/// more is hidden then, never less.
fn userinfo_place(url: &str) -> Option<std::ops::Range<usize>> {
    let last = url.rfind('@')?;
    if url.starts_with("file://") {
        return authority_userinfo(url);
    }
    let scheme_url = is_scheme_url(url);
    if !scheme_url && !is_scheme_without_slashes(url) {
        if git_url_problem(url).is_some() {
            return (last > 0).then_some(0..last);
        }
        if is_short_form_on(url, cfg!(windows)) {
            return None;
        }
    }
    if is_path_to_show_whole(url) {
        return None;
    }
    let start = match url.find(':') {
        Some(colon) if url[colon + 1..].starts_with("//") => colon + 3,
        Some(colon) if colon < last => 0,
        _ => url[..last].find("//")? + 2,
    };
    (last > start).then_some(start..last)
}

/// Whether `url` is written `scheme://`. (A "scheme" of one letter is a
/// drive on Windows, `c://x@h`, and no accepted scheme anywhere.)
fn is_scheme_url(url: &str) -> bool {
    url.find(':')
        .is_some_and(|colon| colon > 1 && url[colon + 1..].starts_with("//"))
}

/// Of a `scheme://` URL, the bytes of the user and password of its
/// authority ([`authority_of`]).
fn authority_userinfo(url: &str) -> Option<std::ops::Range<usize>> {
    let (start, authority) = authority_of(url)?;
    let at = authority.rfind('@')?;
    (at > 0).then_some(start..start + at)
}

/// Of a `scheme://` URL, where its authority starts and the authority:
/// what stands between the `//` and the first `/`, `?` or `#`, as
/// [`crate::url`] and git read it.
fn authority_of(url: &str) -> Option<(usize, &str)> {
    let start = url.find("//")? + 2;
    let authority = url[start..]
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    Some((start, authority))
}

/// The rule of [`validate_git_url`] that the authority of a `scheme://`
/// URL ends at a `/` ([`host_part_ends_early`]).
pub(crate) const HOST_PART_ENDS_EARLY: &str = "must not hold `?` or `#` between its `//` and \
     the next `/`: git ends the host at them (write one of a password as `%3F` or `%23`)";

/// Whether the authority of the `scheme://` URL `url` ends at a `?` or
/// a `#` (`https://first.example?x@second.example/r.git`): git then reads
/// a host that the rest of the text does not show.
pub(crate) fn host_part_ends_early(url: &str) -> bool {
    is_scheme_url(url)
        && authority_of(url).is_some_and(|(start, authority)| {
            matches!(
                url.as_bytes().get(start + authority.len()),
                Some(b'?' | b'#')
            )
        })
}

/// Whether `url`, a value that [`validate_git_url`] accepts (a refused one
/// is hidden before its last `@` before this is asked), is a local path
/// that a message shows as written: one that starts with `/` (not `//`:
/// `//host/...` reads as a URL without its scheme too), `./` or `../`, or
/// a Windows drive path, a letter, `:` and then `\` or `/` or nothing
/// (`C:\repo\a@b`, `c://x@h`), which only Windows accepts: elsewhere such
/// a value is refused, and so hidden. A drive with anything else after it
/// (`c:repo@x`, a local path on Windows) is hidden before its last `@`
/// all the same: by its shape it can be `user:word@host`.
fn is_path_to_show_whole(url: &str) -> bool {
    let bytes = url.as_bytes();
    let drive = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes.get(2), None | Some(b'\\' | b'/'));
    (url.starts_with('/') && !url.starts_with("//"))
        || url.starts_with("./")
        || url.starts_with("../")
        || drive
}

/// A URL from a manifest or a lock file, as a message shows it: its
/// user and password hidden ([`userinfo_place`]:
/// `https://***@host/repo.git`, `***@host:path`), then by the display
/// rule ([`escape_for_display`]). The files themselves keep the URL.
pub(crate) fn display_url(url: &str) -> String {
    escape_for_display(&hide_userinfo(url))
}

/// `url` with its user and password ([`userinfo_place`]) given as `***`,
/// and nothing escaped: one value, whatever it holds (a space in a
/// password of a `file://` URL included).
pub(crate) fn hide_userinfo(url: &str) -> String {
    match userinfo_place(url) {
        Some(place) => format!("{}***{}", &url[..place.start], &url[place.end..]),
        None => url.to_string(),
    }
}

/// `url` without the user and password of its authority and the `@`
/// after them: `https://host/repo.git` for `https://ann:pw@host/repo.git`.
/// Of a `scheme://` URL the authority ends at the first `/`, `?` or `#`
/// ([`authority_of`]), as [`crate::url`] and git read it: an `@` after
/// it is not the user's (`https://h/team@lib/r.git`), where a message
/// hides more ([`userinfo_place`]). Any other value is read as a message
/// reads it.
pub(crate) fn without_userinfo(url: &str) -> String {
    let place = match is_scheme_url(url) {
        true => authority_userinfo(url),
        false => userinfo_place(url),
    };
    match place {
        Some(place) => format!("{}{}", &url[..place.start], &url[place.end + 1..]),
        None => url.to_string(),
    }
}

/// `text` (a git command line, git's output, a message that quotes a
/// URL) with the user and password of each git URL in it hidden: each
/// word of it (a URL in a text ends at a space, a tab or a line break)
/// is hidden as [`display_url`] hides one URL, after the quotes and
/// brackets that open it (`` `***@host:path` ``).
pub(crate) fn hide_git_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (start, word) in words(text) {
        let opening = word.len() - word.trim_start_matches(OPENING_MARKS).len();
        if let Some(place) = userinfo_place(&word[opening..]) {
            out.push_str(&text[copied..start + opening + place.start]);
            out.push_str("***");
            copied = start + opening + place.end;
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// The characters that open a quoted or bracketed word in a text.
const OPENING_MARKS: [char; 6] = ['`', '\'', '"', '(', '[', '<'];

/// The words of `text` with their places: what stands between spaces,
/// tabs and line breaks.
fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.split([' ', '\t', '\n', '\r'])
        .scan(0, |at, word| {
            let start = *at;
            *at += word.len() + 1;
            Some((start, word))
        })
        .filter(|(_, word)| !word.is_empty())
}

/// The text of a `silt.toml`, whose lines are shown under a caret, with
/// each character of a user and password of a URL in it replaced by a
/// `*`, so that the lines and columns stay where they are
/// (`git = "https://*********@host/r.git"`; a line break is never one).
/// The whole text is read, so that a line of a multi-line string (`"""`,
/// `'''`) is read as a part of that string.
/// The quoted value of a `git` key is one git URL, hidden as
/// [`display_url`] hides it: up to its closing quote, a space in it
/// included, and read with its escapes (`@` is an `@`). The rest of
/// the text (another value, a key, a comment) is ordinary text, where
/// only a URL with `//` has a user and password: after its `//` up to
/// its last `@`, the URL ending at a space or a tab
/// (`homepage = "https://*****@host/"`; `note = "Contact: bob@host"` is
/// shown as written).
pub(crate) fn mask_manifest_text(line: &str) -> String {
    // Which bytes of the text are shown as a `*`.
    let mut masked: Vec<bool> = vec![false; line.len()];
    // The text with the git values blanked, for the rule of the rest.
    let mut rest = line.as_bytes().to_vec();
    let bytes = line.as_bytes();
    // The last quoted string passed, with its place: a key, when `=`
    // follows it.
    let mut last_string: Option<(std::ops::Range<usize>, String)> = None;
    let mut at = 0;
    while at < line.len() {
        let quote = bytes[at];
        if quote == b'#' {
            // A comment, to the end of its line.
            at = line[at..].find('\n').map_or(line.len(), |end| at + end);
            continue;
        }
        if quote != b'"' && quote != b'\'' {
            at += 1;
            continue;
        }
        let triple = line[at..].starts_with(if quote == b'"' { "\"\"\"" } else { "'''" });
        let open = if triple { 3 } else { 1 };
        let (value, end) = toml_string_value(&line[at + open..], quote, triple);
        let content = at + open..at + open + value.raw.last().map_or(0, |(_, raw)| raw.end);
        if is_git_key_before(&line[..at], last_string.as_ref()) {
            rest[content.clone()]
                .iter_mut()
                .filter(|b| **b != b'\n')
                .for_each(|b| *b = b' ');
            if let Some(place) = userinfo_place(&value.text) {
                for (decoded_at, raw) in &value.raw {
                    if place.contains(decoded_at) {
                        let raw = at + open + raw.start..at + open + raw.end;
                        masked[raw].iter_mut().for_each(|m| *m = true);
                    }
                }
            }
        }
        last_string = Some((at..at + open + end, value.text));
        at += open + end;
    }
    // (Only ASCII spaces replaced whole characters: still UTF-8.)
    let rest = String::from_utf8(rest).unwrap_or_default();
    for (start, word) in words(&rest) {
        let Some(slashes) = word.find("//") else {
            continue;
        };
        if let Some(last) = word[slashes + 2..].rfind('@') {
            let place = start + slashes + 2..start + slashes + 2 + last;
            masked[place].iter_mut().for_each(|m| *m = true);
        }
    }
    line.char_indices()
        .map(|(i, c)| {
            if masked[i] && c != '\n' && c != '\r' {
                '*'
            } else {
                c
            }
        })
        .collect()
}

/// Whether the text before a value, `before`, ends with the key `git`
/// and its `=` (`git = `, `lib = { git = `, `"git" = `, `lib.git = `), the
/// key at the start of a line too. A quoted key is the last quoted string,
/// `last_string` (its place in the line and its value): it is read as
/// TOML reads it, with its escapes, so `"g\u0069t"` is the key `git`.
fn is_git_key_before(before: &str, last_string: Option<&(std::ops::Range<usize>, String)>) -> bool {
    let Some(key) = before.trim_end().strip_suffix('=') else {
        return false;
    };
    let key = key.trim_end();
    let head = match last_string {
        Some((place, name)) if place.end == key.len() => {
            if name != "git" {
                return false;
            }
            &key[..place.start]
        }
        _ => match key.strip_suffix("git") {
            Some(head) => head,
            None => return false,
        },
    };
    head.is_empty() || head.ends_with([' ', '\t', '\n', '\r', '{', ',', '.'])
}

/// A quoted TOML string's value, with the raw bytes each of its
/// characters is written with.
struct TomlStringValue {
    text: String,
    /// The byte of `text` each character starts at, and the bytes of the
    /// line it was read from.
    raw: Vec<(usize, std::ops::Range<usize>)>,
}

/// The value of the TOML string whose text starts `rest` (after its
/// opening quote), and where it ends in `rest` (after its closing quote,
/// or, for a string of one line, the end of its line). A string of `"`
/// reads escapes; one of `'` none. A multi-line string (`"""`, `'''`)
/// leaves out a line break right after its opening quotes, and one of
/// `"""` a `\` at the end of a line with the spaces and line breaks after
/// it, as TOML reads them.
fn toml_string_value(rest: &str, quote: u8, triple: bool) -> (TomlStringValue, usize) {
    let close = if triple {
        if quote == b'"' { "\"\"\"" } else { "'''" }
    } else if quote == b'"' {
        "\""
    } else {
        "'"
    };
    let mut value = TomlStringValue {
        text: String::new(),
        raw: Vec::new(),
    };
    let mut chars = rest.char_indices().peekable();
    if triple {
        let skip = ["\r\n", "\n"]
            .iter()
            .find(|newline| rest.starts_with(**newline))
            .map_or(0, |newline| newline.len());
        while chars.peek().is_some_and(|&(i, _)| i < skip) {
            chars.next();
        }
    }
    while let Some((i, c)) = chars.next() {
        if rest[i..].starts_with(close) {
            return (value, i + close.len());
        }
        if c == '\n' && !triple {
            return (value, i);
        }
        let line_end_backslash = c == '\\'
            && quote == b'"'
            && triple
            && rest[i + 1..]
                .trim_start_matches([' ', '\t'])
                .starts_with(['\n', '\r']);
        if line_end_backslash {
            while chars
                .peek()
                .is_some_and(|&(_, next)| matches!(next, ' ' | '\t' | '\n' | '\r'))
            {
                chars.next();
            }
            continue;
        }
        let (decoded, end) = match c {
            '\\' if quote == b'"' => {
                let Some(&(_, kind)) = chars.peek() else {
                    break;
                };
                chars.next();
                let digits = match kind {
                    'x' => 2,
                    'u' => 4,
                    'U' => 8,
                    _ => 0,
                };
                let simple = match kind {
                    'b' => '\u{8}',
                    't' => '\t',
                    'n' => '\n',
                    'f' => '\u{c}',
                    'r' => '\r',
                    'e' => '\u{1b}',
                    other => other,
                };
                let mut end = i + 1 + kind.len_utf8();
                let decoded = if digits > 0 {
                    let hex: String = rest[end..].chars().take(digits).collect();
                    end += hex.len();
                    for _ in 0..hex.chars().count() {
                        chars.next();
                    }
                    u32::from_str_radix(&hex, 16)
                        .ok()
                        .and_then(char::from_u32)
                        .unwrap_or('\u{fffd}')
                } else {
                    simple
                };
                (decoded, end)
            }
            c => (c, i + c.len_utf8()),
        };
        value.raw.push((value.text.len(), i..end));
        value.text.push(decoded);
    }
    (value, rest.len())
}

/// Render an untrusted string for a message, by the display rule
/// ([`needs_escape`]): a hostile value cannot forge extra lines, drive
/// the terminal, or disguise what it is.
pub(crate) fn escape_for_display(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if needs_escape(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// What the `Display` impl of an error type writes to, in place of the
/// formatter. Everything written through it, the fixed words of the
/// message as much as the values, is escaped by the display rule
/// ([`needs_escape`]), and the user and password of a URL in it are
/// hidden ([`hide_git_userinfo`]): a git command line, a
/// URL of a manifest, git's own output that repeats one. The message
/// itself decides where a line ends, with [`EscapingWriter::line_break`];
/// a line break inside a value is shown as `\n`.
pub(crate) struct EscapingWriter<'a, 'b> {
    out: &'a mut fmt::Formatter<'b>,
}

impl<'a, 'b> EscapingWriter<'a, 'b> {
    /// Wrap the formatter a `Display` impl was given.
    pub(crate) fn new(out: &'a mut fmt::Formatter<'b>) -> Self {
        EscapingWriter { out }
    }

    /// End the current line of the message and start the next one.
    pub(crate) fn line_break(&mut self) -> fmt::Result {
        self.out.write_char('\n')
    }
}

impl fmt::Write for EscapingWriter<'_, '_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // (A value is written whole by one call: a URL in it is seen
        // whole.)
        let hidden;
        let s = match s.contains('@') {
            true => {
                hidden = hide_git_userinfo(s);
                hidden.as_str()
            }
            false => s,
        };
        for c in s.chars() {
            if needs_escape(c) {
                for escaped in c.escape_default() {
                    self.out.write_char(escaped)?;
                }
            } else {
                self.out.write_char(c)?;
            }
        }
        Ok(())
    }
}

// ── Cache path resolution ──────────────────────────────────────────────

/// Whether `path`, made canonical, is in the cache of git checkouts
/// ([`cache_dir`]): a fetched dependency's file.
pub(crate) fn is_in_cache(path: &Path) -> bool {
    match compute_cache_root() {
        Ok(root) => path.starts_with(crate::source::canonical_path_lenient(&root)),
        Err(_) => false,
    }
}

/// Returns the cache root directory: `$XDG_CACHE_HOME/silt/git/` on Unix
/// when set (else `$HOME/.cache/silt/git/` on Unix; else
/// `$HOME/.silt/cache/git/` as a final fallback), or
/// `%LOCALAPPDATA%\silt\cache\git\` on Windows.
///
/// Created if it doesn't exist.
pub fn cache_dir() -> Result<PathBuf, GitError> {
    let dir = compute_cache_root()?;
    fs::create_dir_all(&dir).map_err(|e| GitError::Io {
        context: format!("create cache dir {}", dir.display()),
        error: e,
    })?;
    Ok(dir)
}

#[cfg(target_os = "windows")]
fn compute_cache_root() -> Result<PathBuf, GitError> {
    if let Ok(localapp) = std::env::var("LOCALAPPDATA")
        && !localapp.is_empty()
    {
        let mut p = PathBuf::from(localapp);
        p.push("silt");
        p.push("cache");
        p.push("git");
        return Ok(p);
    }
    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.is_empty()
    {
        let mut p = PathBuf::from(profile);
        p.push(".silt");
        p.push("cache");
        p.push("git");
        return Ok(p);
    }
    Err(GitError::Io {
        context: "resolve Windows cache directory".into(),
        error: std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "neither LOCALAPPDATA nor USERPROFILE is set",
        ),
    })
}

#[cfg(not(target_os = "windows"))]
fn compute_cache_root() -> Result<PathBuf, GitError> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        let mut p = PathBuf::from(xdg);
        p.push("silt");
        p.push("git");
        return Ok(p);
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        // Prefer the XDG-style default ($HOME/.cache) when XDG_CACHE_HOME
        // is unset; the dotted ~/.silt/cache fallback below is only
        // reached when even $HOME is missing.
        let mut p = PathBuf::from(home);
        p.push(".cache");
        p.push("silt");
        p.push("git");
        return Ok(p);
    }
    // Last-ditch: stash the cache under the system temp dir so the
    // operation can still succeed in headless / sandboxed environments
    // without a HOME variable. This is rare in practice but keeps the
    // function infallible for the happy path.
    let mut p = std::env::temp_dir();
    p.push("silt");
    p.push("cache");
    p.push("git");
    Ok(p)
}

/// Returns the per-(repository, commit) cache directory.
///
/// Format: `<cache_dir>/<repository-sha256-prefix>/<commit>/`, the
/// repository being the one `url` names however it is written
/// ([`repository_hash`]). The
/// directory is *not* created here — callers (specifically
/// [`fetch_to_cache`]) handle creation/atomic rename.
///
/// `commit` becomes a path component, and one commit must have one
/// directory, so only a full commit id (`is_full_commit_id`) is
/// accepted: a value such as `../../../../x` (from a hand-edited
/// `silt.lock`) would otherwise point the cache path at an arbitrary
/// directory, and a prefix would give one commit several.
pub fn cache_for(url: &str, commit: &str) -> Result<PathBuf, GitError> {
    if !is_full_commit_id(commit) {
        return Err(GitError::InvalidInput(format!(
            "invalid commit id `{}`: expected 40 or 64 hexadecimal characters",
            escape_for_display(commit)
        )));
    }
    let root = cache_dir()?;
    Ok(root.join(repository_hash(url)).join(commit))
}

/// The checkout of `url` at the full commit id `commit` in the cache,
/// when it is there ([`cache_for`]); else, for a local repository that
/// is not there now and whose sources silt.lock pins to `checksum`, a
/// checkout of `commit` in the cache with that checksum, whichever
/// repository's directory holds it. Nothing is fetched, and nothing is
/// created: the language server, which fetches nothing, reads the cache
/// with it.
///
/// The directory of a local repository is found by reading the file
/// system ([`repository_hash`]): a repository moved, deleted or on a
/// drive not mounted has another one than when its checkout was fetched.
/// A commit names its content, and the checksum is what silt.lock pins,
/// so the checkout taken is the one pinned. A repository that can be
/// asked (one of the network, a local one that is there) has one
/// directory, and a pinned commit that is not in it is fetched, which
/// fails for a commit of another repository: a silt.lock that names one
/// repository never runs the code of another.
pub(crate) fn cached_checkout(url: &str, commit: &str, checksum: Option<&str>) -> Option<PathBuf> {
    if !is_full_commit_id(commit) {
        return None;
    }
    let root = compute_cache_root().ok()?;
    let dir = root.join(repository_hash(url)).join(commit);
    if dir.is_dir() {
        return Some(dir);
    }
    let checksum = checksum?;
    if !crate::package_graph::is_missing_local_repository(url) {
        return None;
    }
    let mut others: Vec<PathBuf> = (fs::read_dir(&root).ok()?.flatten())
        .map(|repository| repository.path().join(commit))
        .filter(|dir| dir.is_dir())
        .collect();
    others.sort();
    others
        .into_iter()
        .find(|dir| crate::lockfile::checksum_path_source(dir).is_ok_and(|found| found == checksum))
}

/// [`fetch_to_cache`], taking first a checkout of `commit` in the cache
/// whose sources have `checksum`, the one silt.lock pins
/// ([`cached_checkout`]): a pinned commit in the cache needs no fetch,
/// also when the repository cannot be read now.
pub(crate) fn fetch_pinned(
    url: &str,
    commit: &str,
    checksum: Option<&str>,
) -> Result<PathBuf, GitError> {
    check_url(url)?;
    match cached_checkout(url, commit, checksum) {
        Some(dir) => Ok(dir),
        None => fetch_to_cache(url, commit),
    }
}

/// The name of the cache directory of the repository `url` names: the
/// hash of its [`repository_form`](crate::package_graph::repository_form),
/// so a URL written another way for one repository (`../lib` and
/// `../lib.git`, a `file://` URL and a path, a user in it or not) finds
/// the checkouts fetched by the other.
fn repository_hash(url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(crate::package_graph::repository_form(url).as_bytes());
    let digest = hasher.finalize();
    // 16 hex chars = 64 bits. Plenty of room to avoid collisions across
    // a developer's set of git deps; short enough to keep cache paths
    // readable.
    let hex = crate::lockfile::lower_hex(&digest);
    hex[..16].to_string()
}

// ── Ref resolution ─────────────────────────────────────────────────────

/// Resolve a [`GitRef`] against the remote URL, returning the full
/// commit id.
///
/// A full `Rev` is returned without contacting the network — the fetch
/// fails loudly later if the commit doesn't exist remotely. A short
/// `Rev` is resolved in a clone of the repository to the one commit
/// whose id it starts with; a tag or a branch of the same name is never
/// taken for it (see `fetch_rev`). For `Branch`/`Tag` we run
/// `git ls-remote -- <url> <ref>` and parse the id out.
///
/// The URL must pass `validate_git_url`; the branch or tag name is
/// only ever sent as `refs/heads/<name>` / `refs/tags/<name>`, which
/// cannot be option-shaped.
pub fn resolve_ref(url: &str, ref_spec: &GitRef) -> Result<String, GitError> {
    check_url(url)?;
    match ref_spec {
        GitRef::Rev(rev) if is_full_commit_id(rev) => Ok(rev.clone()),
        GitRef::Rev(rev) => fetch_rev(url, rev).map(|(commit, _)| commit),
        GitRef::Branch(name) => {
            let refspec = format!("refs/heads/{name}");
            ls_remote_resolve(url, &refspec).and_then(|maybe_sha| {
                maybe_sha.ok_or_else(|| GitError::RefNotFound {
                    url: url.to_string(),
                    ref_spec: ref_spec.clone(),
                })
            })
        }
        GitRef::Tag(name) => {
            let refspec = format!("refs/tags/{name}");
            ls_remote_resolve(url, &refspec).and_then(|maybe_sha| {
                maybe_sha.ok_or_else(|| GitError::RefNotFound {
                    url: url.to_string(),
                    ref_spec: ref_spec.clone(),
                })
            })
        }
    }
}

fn ls_remote_resolve(url: &str, refspec: &str) -> Result<Option<String>, GitError> {
    // `--` ends option parsing: whatever `url` holds, git reads it as
    // the repository, never as an option such as `--upload-pack=<cmd>`.
    let output = run_git(&["ls-remote", "--", url, refspec])?;
    // `git ls-remote` prints `<sha>\t<refname>` lines. Empty stdout =>
    // ref doesn't exist (we map this to RefNotFound at the caller).
    for line in output.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(sha), Some(name)) = (parts.next(), parts.next())
            && name == refspec
        {
            return Ok(Some(sha.to_string()));
        }
    }
    Ok(None)
}

/// The names of the repository's tags (`tags`) or branches, by
/// `git ls-remote --tags` or `--heads`, in the order of their versions
/// (`v0.9.0` before `v0.10.0`): for a message that says which there are.
pub(crate) fn remote_ref_names(url: &str, tags: bool) -> Result<Vec<String>, GitError> {
    check_url(url)?;
    let (flag, prefix) = match tags {
        true => ("--tags", "refs/tags/"),
        false => ("--heads", "refs/heads/"),
    };
    let output = run_git(&["ls-remote", flag, "--", url])?;
    let mut names: Vec<String> = output
        .lines()
        .filter_map(|line| line.split('\t').nth(1))
        .filter_map(|name| name.strip_prefix(prefix))
        // (An annotated tag is listed a second time, as `<tag>^{}`.)
        .filter(|name| !name.ends_with("^{}"))
        .map(str::to_string)
        .collect();
    names.sort_by(|a, b| version_order(a, b));
    names.dedup();
    Ok(names)
}

/// `a` and `b` in the order of versions: each run of digits compared as
/// a number, everything else as text (`v0.9.0` before `v0.10.0`); a
/// number before a text where one stands against the other, a name
/// before a longer one that starts with its runs, and names whose runs
/// are all equal (`1` and `01`) by their text. A total order, whatever
/// names a repository has.
fn version_order(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    // The runs of digits and of other characters, in turn.
    fn runs(s: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut start = 0;
        let bytes = s.as_bytes();
        for i in 1..=bytes.len() {
            if i == bytes.len() || bytes[i].is_ascii_digit() != bytes[i - 1].is_ascii_digit() {
                out.push(&s[start..i]);
                start = i;
            }
        }
        out
    }
    let number = |run: &str| !run.is_empty() && run.bytes().all(|b| b.is_ascii_digit());
    let run_order = |x: &str, y: &str| match (number(x), number(y)) {
        (true, true) => {
            let (x, y) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
            x.len().cmp(&y.len()).then_with(|| x.cmp(y))
        }
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => x.cmp(y),
    };
    let (ra, rb) = (runs(a), runs(b));
    ra.iter()
        .zip(&rb)
        .map(|(x, y)| run_order(x, y))
        .find(|order| *order != Ordering::Equal)
        .unwrap_or_else(|| ra.len().cmp(&rb.len()))
        .then_with(|| a.cmp(b))
}

/// Returns true if `s` is a plausibly-shaped commit SHA: a 7-64
/// character hex string and nothing else. The upper bound is 64, not
/// 40, because a commit of a SHA-256 repository has a 64-character id.
///
/// This is the shape of a `rev` a manifest or `silt add --rev` may
/// give: a full id or a prefix of one. Being hexadecimal only, an
/// accepted value can be neither a path nor an option.
pub(crate) fn is_valid_sha_shape(s: &str) -> bool {
    let len = s.len();
    if !(7..=64).contains(&len) {
        return false;
    }
    s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Returns true if `s` is a full commit id: 40 hexadecimal characters
/// (SHA-1) or 64 (SHA-256). The one shape a lockfile `rev` and a cache
/// directory name have.
pub(crate) fn is_full_commit_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.chars().all(|c| c.is_ascii_hexdigit())
}

// ── Fetch ──────────────────────────────────────────────────────────────

/// Fetch the repo at the full commit id `commit` into the cache and
/// return the checkout directory. See `fetch_rev`.
pub fn fetch_to_cache(url: &str, commit: &str) -> Result<PathBuf, GitError> {
    check_url(url)?;
    if !is_full_commit_id(commit) {
        return Err(GitError::InvalidInput(format!(
            "invalid commit id `{}`: expected 40 or 64 hexadecimal characters",
            escape_for_display(commit)
        )));
    }
    fetch_rev(url, commit).map(|(_, dir)| dir)
}

/// [`fetch_to_cache`] that does not take a checkout already in the
/// cache: it is removed first, and the commit is cloned again.
/// `silt update` fetches this way, so what it pins is the commit's own
/// content, whatever was done to the cache.
pub(crate) fn fetch_afresh(url: &str, commit: &str) -> Result<PathBuf, GitError> {
    let dest = cache_for(url, commit)?;
    match remove_checkout(&dest) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(GitError::Io {
                context: format!("remove cached checkout {}", dest.display()),
                error: e,
            });
        }
    }
    fetch_to_cache(url, commit)
}

/// Fetch the commit `rev` names into the cache: returns its full id and
/// the checkout directory.
///
/// `rev` is a full commit id or a prefix of one (7 or more hexadecimal
/// characters). A prefix is resolved in the clone with `git rev-parse
/// --disambiguate`, which matches object ids only: a tag or a branch
/// that happens to be named like the prefix is never taken for it, as
/// `git checkout <prefix>` would. Exactly one commit must match.
///
/// Idempotent and safe to run in several processes at once: the clone
/// is made in a temporary directory of this process's own and renamed
/// into place, so the checkout directory only ever appears complete. If
/// it is already there (from an earlier run, or another process won the
/// race), that one is used. A checkout whose `silt.toml` or `src/` holds
/// a symbolic link is rejected and not cached (the rule of
/// `lockfile::checksum_path_source`).
pub(crate) fn fetch_rev(url: &str, rev: &str) -> Result<(String, PathBuf), GitError> {
    check_url(url)?;
    if !is_valid_sha_shape(rev) {
        return Err(GitError::RefNotFound {
            url: url.to_string(),
            ref_spec: GitRef::Rev(rev.to_string()),
        });
    }
    let rev = rev.to_string();
    if is_full_commit_id(&rev) {
        let dest = cache_for(url, &rev)?;
        if dest.is_dir() {
            return Ok((rev, dest));
        }
    }

    // `<cache>/<repository-hash>/`; the per-commit leaf directory
    // itself is created by the rename below.
    let url_dir = cache_dir()?.join(repository_hash(url));
    fs::create_dir_all(&url_dir).map_err(|e| GitError::Io {
        context: format!("create cache parent {}", url_dir.display()),
        error: e,
    })?;

    // A name no other process uses: this process's id and a counter.
    static NEXT_TMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT_TMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = url_dir.join(format!("{rev}.{}.{n}.tmp", std::process::id()));
    let tmp_str = tmp.to_str().ok_or_else(|| GitError::Io {
        context: "tmp path is not valid UTF-8".into(),
        error: std::io::Error::new(std::io::ErrorKind::InvalidInput, "non-UTF-8 cache path"),
    })?;

    // Full clone (not shallow): the user picked a specific commit and
    // we don't know whether `--depth=1` would include it. The history
    // is needed only to find the commit: the checkout keeps none of it
    // (`finish_checkout`, which also writes the files). `--` ends option
    // parsing so neither the URL nor the path can be read as an option.
    // No template: one of the user's (`init.templateDir`) can hold an
    // attributes file and hooks. No hook of the user's either.
    let clone = "-c core.hooksPath=/dev/null clone --quiet --template= --no-checkout --";
    let mut args: Vec<&str> = clone.split(' ').collect();
    args.extend([url, tmp_str]);
    let result = run_git(&args).and_then(|_| finish_checkout(url, &rev, &tmp, tmp_str));
    // Whatever happened, the temporary directory is this process's own:
    // gone after a rename, removed otherwise.
    let _ = remove_checkout(&tmp);
    result
}

/// Make every file of the checkout at `dir` read-only, once its checksum
/// is taken: an edit of a fetched dependency's file (one the editor's
/// go-to-definition opened, say), which its checksum would refuse
/// later, is refused or warned of when it is made. The directories stay
/// writable, so the checkout can be deleted. A symbolic link is left
/// alone.
fn make_read_only(dir: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            make_read_only(&entry.path())?;
        } else if kind.is_file() {
            let mut permissions = entry.metadata()?.permissions();
            permissions.set_readonly(true);
            fs::set_permissions(entry.path(), permissions)?;
        }
    }
    Ok(())
}

/// Remove the checkout at `dir`, whose files are read-only
/// ([`make_read_only`]). Elsewhere deleting a file needs only its
/// directory to be writable; on Windows a read-only file is not deleted,
/// so each one is made writable first.
pub(crate) fn remove_checkout(dir: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    let _ = make_writable(dir);
    fs::remove_dir_all(dir)
}

/// Clear the read-only mark of every file under `dir` (Windows: on
/// Windows `set_readonly(false)` clears the attribute and nothing more).
#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn make_writable(dir: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            make_writable(&entry.path())?;
        } else if kind.is_file() {
            let mut permissions = entry.metadata()?.permissions();
            permissions.set_readonly(false);
            fs::set_permissions(entry.path(), permissions)?;
        }
    }
    Ok(())
}

/// The rest of [`fetch_rev`] once `tmp` holds a clone: resolve `rev`,
/// check the commit out, drop the clone's history (its `.git`: nothing
/// reads it again, and the cache holds one checkout per commit), refuse
/// symbolic links, move it into place.
fn finish_checkout(
    url: &str,
    rev: &str,
    tmp: &Path,
    tmp_str: &str,
) -> Result<(String, PathBuf), GitError> {
    let commit = if is_full_commit_id(rev) {
        rev.to_string()
    } else {
        commit_with_prefix(url, rev, tmp_str)?
    };
    let dest = cache_for(url, &commit)?;
    if dest.is_dir() {
        return Ok((commit, dest));
    }

    // `commit` is a full id here, which git reads as an object id even
    // if a ref of the same name exists.
    //
    // Its files are the bytes of the commit (and of the `.gitattributes` in
    // it) on every machine, since silt.lock holds a checksum of them:
    // whatever line ends the user's configuration (`core.autocrlf = true` is
    // what Git for Windows proposes) or attributes file asks for, and with
    // no hook of the user's run. (git reads `/dev/null` on Windows too.)
    let mut checkout = vec!["-C", tmp_str];
    for setting in [
        "core.autocrlf=false",
        "core.eol=lf",
        "core.attributesFile=/dev/null",
        "core.hooksPath=/dev/null",
    ] {
        checkout.extend(["-c", setting]);
    }
    checkout.extend(["checkout", "--quiet", "--detach", &commit]);
    if let Err(e) = run_git(&checkout) {
        // A full id is looked up in the clone only here: one the repository
        // does not have (a branch was force-pushed) is that.
        let object = format!("{commit}^{{commit}}");
        return Err(match run_git(&["-C", tmp_str, "cat-file", "-e", &object]) {
            Err(GitError::CommandFailed { .. }) => GitError::RefNotFound {
                url: url.to_string(),
                ref_spec: GitRef::Rev(commit),
            },
            _ => e,
        });
    }
    // The checkout is the commit's files and nothing else: a commit not
    // in the cache is cloned again.
    let history = tmp.join(".git");
    remove_checkout(&history).map_err(|e| GitError::Io {
        context: format!("remove the history {}", history.display()),
        error: e,
    })?;
    match crate::lockfile::checksum_path_source(tmp) {
        Ok(_) => {}
        Err(crate::lockfile::ChecksumError::Symlink(path)) => {
            return Err(GitError::Symlink { path });
        }
        Err(crate::lockfile::ChecksumError::Io(e)) => {
            return Err(GitError::Io {
                context: format!("read checkout {}", tmp.display()),
                error: e,
            });
        }
    }
    // Read-only before it is moved into place: the checkout only ever
    // appears so.
    make_read_only(tmp).map_err(|e| GitError::Io {
        context: format!("make checkout {} read-only", tmp.display()),
        error: e,
    })?;

    // The rename is atomic. It fails if another process renamed its
    // checkout of the same commit into place first: then that one is
    // used.
    match fs::rename(tmp, &dest) {
        Ok(()) => Ok((commit, dest)),
        Err(_) if dest.is_dir() => Ok((commit, dest)),
        Err(e) => Err(GitError::Io {
            context: format!("rename {} -> {}", tmp.display(), dest.display()),
            error: e,
        }),
    }
}

/// The one commit of the clone at `repo` whose id starts with `prefix`.
/// `git rev-parse --disambiguate` lists the objects of every type with
/// that prefix and looks at no ref; the commits among them are kept.
fn commit_with_prefix(url: &str, prefix: &str, repo: &str) -> Result<String, GitError> {
    let listed = run_git(&["-C", repo, "rev-parse", &format!("--disambiguate={prefix}")])?;
    let mut commits = Vec::new();
    for object in listed.split_whitespace() {
        if !is_full_commit_id(object) {
            continue;
        }
        let kind = run_git(&["-C", repo, "cat-file", "-t", object])?;
        if kind.trim() == "commit" {
            commits.push(object.to_string());
        }
    }
    match commits.len() {
        1 => Ok(commits.remove(0)),
        0 => Err(GitError::RefNotFound {
            url: url.to_string(),
            ref_spec: GitRef::Rev(prefix.to_string()),
        }),
        _ => Err(GitError::AmbiguousRev {
            url: url.to_string(),
            rev: prefix.to_string(),
        }),
    }
}

// ── Subprocess plumbing ────────────────────────────────────────────────

/// What git reads of a repository out of its environment. git sets some of
/// them for the hooks it runs, and for the commands of `git rebase --exec`:
/// a git that silt starts there would act on the user's repository, its
/// index and its worktree, in place of the one it is given. These are the
/// variables `git rev-parse --local-env-vars` names, but for the
/// configuration of `git -c` (`GIT_CONFIG_PARAMETERS`,
/// `GIT_CONFIG_COUNT`), in which a CI job hands over its credentials; and
/// three more that belong to the repository of a hook: the namespace of
/// its refs, the tree of its attributes, and the quarantine of a push,
/// under which git updates no ref.
const REPOSITORY_VARIABLES: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_ATTR_SOURCE",
    "GIT_COMMON_DIR",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NAMESPACE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_QUARANTINE_PATH",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// Run `git <args>...`, capture stdout+stderr, and convert any failure
/// into a structured [`GitError`]. Returns stdout as a UTF-8 string.
///
/// Every invocation is hardened the same way:
///   - `-c protocol.ext.allow=never` refuses the `ext::` transport, which
///     runs an arbitrary command, whatever the user's git config says;
///   - `GIT_TERMINAL_PROMPT=0` makes git fail instead of blocking on a
///     username/password prompt (credential helpers and ssh keys still
///     work);
///   - the variables that name a repository are taken out of its
///     environment ([`REPOSITORY_VARIABLES`]): it acts on the one silt
///     names, also when silt runs in a hook of another;
///   - `GIT_ATTR_NOSYSTEM=1` leaves out the machine's attributes file,
///     as `finish_checkout` does the user's.
///
/// Callers that pass a URL or a path put `--` in front of it.
///
/// On failure the error shows the command as it was run, hardening
/// arguments included.
fn run_git(args: &[&str]) -> Result<String, GitError> {
    let mut full_args = vec!["-c", "protocol.ext.allow=never"];
    full_args.extend_from_slice(args);
    let mut command = Command::new("git");
    command
        .args(&full_args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ATTR_NOSYSTEM", "1");
    for variable in REPOSITORY_VARIABLES {
        command.env_remove(variable);
    }
    let output = command.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            GitError::GitNotInstalled
        } else {
            GitError::Io {
                context: "spawn `git`".into(),
                error: e,
            }
        }
    })?;
    if !output.status.success() {
        let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        for arg in args {
            stderr = hide_repeated_userinfo(arg, &stderr);
        }
        return Err(GitError::CommandFailed {
            command: shown_command(&full_args),
            stderr,
            exit_code: output.status.code(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The git command line `git <args>` as a message shows it: each
/// argument hidden as one value ([`hide_userinfo`]), then joined. (Joined
/// first, a space in a password would cut the URL in two words.)
fn shown_command(args: &[&str]) -> String {
    let shown: Vec<String> = args.iter().map(|arg| hide_userinfo(arg)).collect();
    format_command("git", &shown.iter().map(String::as_str).collect::<Vec<_>>())
}

/// `text`, what git wrote when it was given the URL `url`, with the
/// user and password of `url` ([`userinfo_place`]) hidden wherever git
/// repeats them: the URL as written, whole (a space in a password
/// included); the user and password before an `@` of another form of it
/// (`//user@host`); and the password apart from the URL, with its user
/// or alone. (The short form with a password, which git would name as a
/// path, is refused before git runs; a URL's password may still stand
/// alone in what git prints.) A user alone with no
/// `@` after it is left: git names itself `git`, as many a user is named.
fn hide_repeated_userinfo(url: &str, text: &str) -> String {
    let Some(place) = userinfo_place(url) else {
        return text.to_string();
    };
    let userinfo = &url[place];
    let text = text
        .replace(url, &hide_userinfo(url))
        .replace(&format!("{userinfo}@"), "***@");
    match userinfo.split_once(':') {
        Some((_, password)) if !password.is_empty() => {
            text.replace(userinfo, "***").replace(password, "***")
        }
        _ => text,
    }
}

fn format_command(bin: &str, args: &[&str]) -> String {
    let mut s = String::from(bin);
    for a in args {
        s.push(' ');
        s.push_str(a);
    }
    s
}

#[cfg(test)]
mod tests {

    /// A git error shows no user or password of a URL: in the command
    /// line, in git's output, in a URL it names. FAIL on 0.43.0: they
    /// were written as they came.
    #[test]
    fn a_git_error_hides_the_user_and_password_of_a_url() {
        let url = "https://MU:MP@h/r.git";
        for err in [
            GitError::CommandFailed {
                command: format!("git ls-remote -- {url} HEAD"),
                stderr: format!("fatal: could not read from '{url}'\n"),
                exit_code: Some(128),
            },
            GitError::RefNotFound {
                url: url.to_string(),
                ref_spec: GitRef::Branch("main".to_string()),
            },
            GitError::AmbiguousRev {
                url: url.to_string(),
                rev: "abc".to_string(),
            },
        ] {
            let shown = err.to_string();
            assert!(!shown.contains("MU") && !shown.contains("MP"), "{shown}");
            assert!(shown.contains("https://***@h/r.git"), "{shown}");
        }
        assert_eq!(display_url(url), "https://***@h/r.git");
    }
    use super::*;

    #[test]
    fn sha_shape_rejects_obvious_garbage() {
        assert!(!is_valid_sha_shape(""));
        assert!(!is_valid_sha_shape("xyz"));
        assert!(!is_valid_sha_shape("abc12")); // too short
        assert!(!is_valid_sha_shape("g".repeat(40).as_str())); // non-hex
        assert!(!is_valid_sha_shape("a".repeat(65).as_str())); // too long
    }

    #[test]
    fn sha_shape_accepts_short_and_full() {
        assert!(is_valid_sha_shape("abc1234"));
        assert!(is_valid_sha_shape("ABCDEF1"));
        assert!(is_valid_sha_shape(&"a".repeat(40)));
        // A SHA-256 repository's commit id, and everything in between.
        assert!(is_valid_sha_shape(&"a".repeat(41)));
        assert!(is_valid_sha_shape(&"A".repeat(64)));
    }

    #[test]
    fn sha_shape_rejects_paths_and_options() {
        assert!(!is_valid_sha_shape("../../../../x"));
        assert!(!is_valid_sha_shape("abc1234/../x"));
        assert!(!is_valid_sha_shape("-abc1234"));
        assert!(!is_valid_sha_shape("abc1234\n"));
    }

    #[test]
    fn resolve_ref_accepts_a_full_sha256_rev_offline() {
        // No network and no git: a `Rev` is only shape-checked.
        let rev = "ab".repeat(32);
        let resolved = resolve_ref("https://example.invalid/repo", &GitRef::Rev(rev))
            .expect("a 64-character rev must be accepted");
        assert_eq!(resolved, "ab".repeat(32));
    }

    /// The `reason` of the rejection, panicking if `url` is accepted.
    fn rejection_reason(url: &str) -> String {
        match validate_git_url(url) {
            Ok(()) => panic!("expected `{url}` to be rejected"),
            Err(e) => e.reason,
        }
    }

    /// The host part of a `scheme://` URL ends at `?` or `#` as git reads
    /// it, so a URL whose text shows another host after them is refused;
    /// a user and password, an `@` of the path and the form
    /// `user@host:path` read as before. FAILS on the base: both were
    /// accepted, and silt took `second.example` for the host git reached
    /// at `first.example`.
    #[test]
    fn a_host_part_that_ends_at_a_query_or_a_fragment_is_refused() {
        for url in [
            "https://first.example?x@second.example/lib/r.git",
            "https://first.example#x@second.example/lib/r.git",
            "ssh://first.example?x@second.example/r.git",
            "file://host#x@other/srv/r.git",
        ] {
            let reason = rejection_reason(url);
            assert!(reason.starts_with(HOST_PART_ENDS_EARLY), "{url}: {reason}");
        }
        for url in [
            "https://ann:pw@example.com/r.git",
            "https://ann:p%3Fw@example.com/r.git",
            "https://example.com/team@lib/r.git",
            "https://example.com/r.git?x@y",
            "git@example.com:team/r.git",
        ] {
            assert_eq!(validate_git_url(url), Ok(()), "{url}");
        }
        assert!(
            rejection_reason("https://ann:p?w@example.com/r.git")
                .starts_with("is not a valid URL: its user or password")
        );
        assert_ne!(
            without_userinfo("https://first.example?x@second.example/lib/r.git"),
            "https://second.example/lib/r.git"
        );
    }

    /// A scheme in capitals is refused as one with its `//` left out is,
    /// with the URL to write, which is accepted. FAILS on the base:
    /// "the scheme `HTTPS://` is not accepted, use `ssh://` or
    /// `https://` instead".
    #[test]
    fn a_scheme_in_capitals_is_told_how_to_write_it() {
        for (url, fixed) in [
            ("HTTPS://example.com/r.git", "https://example.com/r.git"),
            ("Ssh://example.com/r.git", "ssh://example.com/r.git"),
            ("FILE:///srv/r.git", "file:///srv/r.git"),
        ] {
            assert_eq!(
                rejection_reason(url),
                format!("is a URL with its scheme in capitals: write it `{fixed}`"),
                "{url}"
            );
            assert_eq!(validate_git_url(fixed), Ok(()), "{fixed}");
        }
        assert_eq!(
            rejection_reason("HTTPS:/example.com/r.git"),
            "is a URL with its `//` left out: write it `https://example.com/r.git`"
        );
    }

    #[test]
    fn windows_absolute_paths_are_told_apart_from_scp_forms() {
        assert!(is_windows_absolute_path(r"C:\repo"));
        assert!(is_windows_absolute_path("C:/repo"));
        assert!(is_windows_absolute_path(r"\\server\share\repo"));
        assert!(!is_windows_absolute_path("host:repo"));
        assert!(!is_windows_absolute_path("c:repo"));
        assert!(!is_windows_absolute_path("git@host:repo"));
        // A local path on Windows only, as git takes it.
        assert_eq!(is_local_git_url("C:/repo"), cfg!(windows));
    }

    /// A repository on this machine, as git takes the URL on each
    /// platform: on Windows any one character and `:` in front is a drive,
    /// also `c:repo`, `c:../other`, `1:repo` and `ä:repo`, which elsewhere
    /// are scp-like hosts.
    #[test]
    fn a_local_git_url_is_told_on_each_platform() {
        for url in ["file:///srv/repo", "/srv/repo", "./repo", "../repo"] {
            assert!(is_local_git_url_on(url, false), "{url}");
            assert!(is_local_git_url_on(url, true), "{url}");
        }
        for url in [
            "c:repo",
            "C:../other/repo",
            r"C:\repo",
            "C:/repo",
            r"\\server\share",
            "1:repo",
            "ä:repo",
        ] {
            assert!(is_local_git_url_on(url, true), "{url}");
        }
        for url in ["c:repo", "C:../other/repo", "1:repo", "ä:repo"] {
            assert!(!is_local_git_url_on(url, false), "{url}");
        }
        for url in [
            "https://example.com/repo",
            "ssh://git@example.com/repo",
            "git://example.com/repo",
            "git@example.com:repo",
            "example.com:repo",
        ] {
            assert!(!is_local_git_url_on(url, false), "{url}");
            assert!(!is_local_git_url_on(url, true), "{url}");
        }
    }

    const RULE_SPACE: &str = "must not contain whitespace or control characters";
    const RULE_INVISIBLE: &str =
        "must not contain invisible or bidirectional formatting characters";
    const RULE_NON_ASCII: &str =
        "must not contain non-ASCII characters other than letters and digits";
    const RULE_FORM: &str = "is not a recognised git URL form";

    /// Every character `is_invisible_format_char` lists.
    fn invisible_format_chars() -> Vec<char> {
        let ranges = [
            ('\u{00AD}', '\u{00AD}'),
            ('\u{034F}', '\u{034F}'),
            ('\u{061C}', '\u{061C}'),
            ('\u{115F}', '\u{1160}'),
            ('\u{17B4}', '\u{17B5}'),
            ('\u{180B}', '\u{180F}'),
            ('\u{200B}', '\u{200F}'),
            ('\u{202A}', '\u{202E}'),
            ('\u{2060}', '\u{206F}'),
            ('\u{2800}', '\u{2800}'),
            ('\u{3164}', '\u{3164}'),
            ('\u{FE00}', '\u{FE0F}'),
            ('\u{FEFF}', '\u{FEFF}'),
            ('\u{FFA0}', '\u{FFA0}'),
            ('\u{FFF0}', '\u{FFFB}'),
            ('\u{1BCA0}', '\u{1BCA3}'),
            ('\u{1D173}', '\u{1D17A}'),
            ('\u{E0000}', '\u{E0FFF}'),
        ];
        let mut chars = Vec::new();
        for (first, last) in ranges {
            chars.extend(first..=last);
        }
        chars
    }

    /// Characters that passed the explicit list this module used to
    /// have, although they are invisible or control direction.
    const ONCE_MISSED_INVISIBLE: [char; 11] = [
        '\u{061C}',
        '\u{180E}',
        '\u{FFF9}',
        '\u{FFFB}',
        '\u{E0001}',
        '\u{E0061}',
        '\u{1D173}',
        '\u{034F}',
        '\u{3164}',
        '\u{FE0F}',
        '\u{2065}',
    ];

    /// Spaces other than U+0020, the line and paragraph separators
    /// included.
    const UNUSUAL_SPACES: [char; 7] = [
        '\u{a0}', '\u{1680}', '\u{2003}', '\u{2028}', '\u{2029}', '\u{202f}', '\u{3000}',
    ];

    /// Non-ASCII punctuation and symbols that are neither spaces nor
    /// invisible: an en dash, a copyright sign, an ellipsis, a euro
    /// sign and a full-width parenthesis.
    const NON_ASCII_PUNCTUATION: [char; 5] =
        ['\u{2013}', '\u{a9}', '\u{2026}', '\u{20ac}', '\u{ff08}'];

    #[test]
    fn git_url_accepts_network_forms() {
        for url in [
            "https://example.com/foo.git",
            "https://user@example.com/foo.git",
            "http://127.0.0.1:1/__silt_test_unreachable__.git",
            "ssh://git@example.com/pkg.git",
            "ssh://example.com:2222/pkg.git",
            "ssh://[::1]/pkg.git",
            "git://example.com/pkg.git",
            "git@github.com:rendro/silt.git",
        ] {
            assert_eq!(validate_git_url(url), Ok(()), "`{url}` must be accepted");
        }
    }

    /// A URL of `https`, `http`, `ssh` or `git` is read as the url module
    /// reads one: a port that is no port, a host that is none or not
    /// ASCII, an escape that is none is refused here, not by git later.
    /// What is accepted is kept as written.
    #[test]
    fn a_network_git_url_is_read_as_a_url() {
        for (url, why) in [
            ("https://h:8a/r.git", "a port cannot hold 'a', at 11"),
            (
                "https://h:99999/r.git",
                "port 99999 is not in 1..65535, at 10",
            ),
            ("https://exa%zzmple/r.git", "a host cannot hold '%', at 11"),
            (
                "http://0x7f.1/r.git",
                "a host that looks like a number must be an IPv4 address (four numbers 0-255), at 7",
            ),
            (
                "ssh://git@a..b/r.git",
                "a host name has no empty label, at 12",
            ),
            ("git://h/r%E9.git", "the escape %E9 is no UTF-8 text, at 9"),
            (
                "https://caf\u{e9}.example/pkg.git",
                "a host name must be ASCII: write it as xn--caf-dma.example, at 11",
            ),
        ] {
            let reason = rejection_reason(url);
            assert!(
                reason.starts_with(&format!("is not a valid URL: {why};")),
                "{url:?}: {reason}"
            );
        }
        // (Read as a URL, kept as written: no normal form is written back.)
        for url in [
            "https://Example.COM:443/a/./b.git",
            "ssh://git@example.com:2222/team/pkg.git",
            "git://[::1]/pkg.git",
            "https://h/a%20b.git",
        ] {
            assert_eq!(validate_git_url(url), Ok(()), "{url}");
        }
        // `file://` is git's own form (`file://C:/repo` on Windows).
        assert_eq!(validate_git_url("file://C:/repo"), Ok(()));
        // A fault in the user or the password is named without its text
        // or its place: the message hides both.
        for url in [
            "https://user:pa%zzss@example.com/pkg.git",
            "https://us%E9r@example.com/pkg.git",
            "ssh://git:%@example.com/pkg.git",
        ] {
            let reason = rejection_reason(url);
            assert!(
                reason.starts_with(
                    "is not a valid URL: its user or password is not written as a URL takes it"
                ),
                "{url:?}: {reason}"
            );
            for shown in ["%zz", "%E9", "pa%", ", at "] {
                assert!(!reason.contains(shown), "{url:?}: {reason}");
            }
        }
        // The scp form written with `ssh://` is told the two forms by their
        // shapes; a port that starts with a digit is a bad port, no scp form.
        for url in [
            "ssh://git@github.com:user/repo.git",
            "ssh://git:s3cr3t@github.com:user/repo.git",
        ] {
            let reason = rejection_reason(url);
            assert!(
                reason.contains(
                    "; for the form `user@host:path` leave out `ssh://`, or write the path after \
                     a `/`: `ssh://user@host/path`;"
                ),
                "{url}: {reason}"
            );
        }
        let reason = rejection_reason("ssh://git@host:22x/repo.git");
        assert!(!reason.contains("leave out"), "{reason}");
    }

    /// No error of a git URL shows a part of its password: a marker password
    /// with every kind of fault, in the password and in the user, with and
    /// without a port, and in the scp form written with `ssh://`; no three
    /// characters of the marker are in the whole message.
    #[test]
    fn no_error_of_a_git_url_shows_its_password() {
        let marker = "S3CR3TXYZ";
        let faults = [
            "S3CR3TXYZ%zz",
            "S3C%zzR3TXYZ",
            "S3CR/3TXYZ",
            "S3CR#3TXYZ",
            "S3CR?3TXYZ",
            "S3CR@3TXYZ",
            "S3CR:3TXYZ",
            "S3CR 3TXYZ",
            "S3CR\u{20ac}3TXYZ",
            "S3CR\u{1}3TXYZ",
            "S3CR%E93TXYZ",
            "%S3CR3TXYZ",
        ];
        let mut urls = Vec::new();
        for fault in faults {
            for scheme in ["https", "http", "ssh", "git"] {
                urls.push(format!("{scheme}://user:{fault}@example.com/x.git"));
                urls.push(format!("{scheme}://{fault}@example.com/x.git"));
                urls.push(format!("{scheme}://{fault}:pw@example.com/x.git"));
                urls.push(format!("{scheme}://user:{fault}@example.com:8a/x.git"));
                urls.push(format!("{scheme}://user:{fault}@example.com:22/x.git"));
            }
            urls.push(format!("ssh://git:{fault}@github.com:user/repo.git"));
            urls.push(format!("ssh://{fault}@github.com:user/repo.git"));
            // Without `//`: the scp form with a password, a mistyped URL.
            for prefix in ["", "git:", "ssh:", "https:/", "https:", "HTTP:/", "http:"] {
                for user in ["user", "u", "C"] {
                    // (Without a prefix, a `/` between the first `:` and the
                    // first `@` too: `user:S3CR/3TXYZ@example.com:x`. FAIL
                    // before: taken as git's host `user` and a path, and
                    // shown whole.)
                    urls.push(format!("{prefix}{user}:{fault}@example.com:team/pkg.git"));
                    urls.push(format!("{prefix}{user}:{fault}@example.com/pkg.git"));
                }
            }
        }
        urls.push(format!("ssh://git:{marker}@github.com:user/repo.git"));
        urls.push(format!("https://user:{marker}@example.com:8a/x.git"));
        urls.push(format!("https://user:{marker}@example.com/x.git"));
        urls.push(format!("user:{marker}@example.com:team/pkg.git"));
        urls.push(format!("ssh:user:{marker}@example.com:team/pkg.git"));
        urls.push(format!("u:{marker}@example.com:team/pkg.git"));
        urls.push(format!("https://u:{marker}@example.com/x.git"));
        // Accepted with a space in the password: a `file://` URL with an
        // authority. (A one-letter user is refused on Windows too: a value
        // with a second `:` is no drive there.)
        for fault in ["S3CR 3TXYZ", "S3 CR3 TXYZ", " S3CR3TXYZ "] {
            urls.push(format!("file://user:{fault}@example.com/srv/x.git"));
            urls.push(format!("file://{fault}@example.com/srv/x.git"));
            urls.push(format!("u:{fault}@example.com:team/pkg.git"));
        }
        assert_eq!(
            validate_git_url("file://user:S3CR 3TXYZ@example.com/srv/x.git"),
            Ok(())
        );
        assert!(!is_local_git_url_on(
            "u:S3CR 3TXYZ@example.com:team/pkg.git",
            true
        ));
        let pieces: Vec<&str> = (0..=marker.len() - 3).map(|i| &marker[i..i + 3]).collect();
        let mut refused = 0;
        for url in &urls {
            // What a command prints of it: its error, or the git command
            // line and git's output that repeat it; and the line of
            // silt.toml that holds it.
            let mut shown = Vec::new();
            if let Err(e) = validate_git_url(url) {
                refused += 1;
                shown.push(e.to_string());
            }
            // The command and git's output, as run_git makes them, for
            // every URL: one that is refused here may be taken on another
            // platform (`u:pa ss@host:path` is a local path on Windows).
            shown.push(
                GitError::CommandFailed {
                    command: shown_command(&["ls-remote", "--", url, "HEAD"]),
                    stderr: hide_repeated_userinfo(
                        url,
                        &format!(
                            "fatal: '{url}' and '{}'\nusage: git ls-remote -- {url} HEAD\n",
                            url.split_once(':').unwrap().1
                        ),
                    ),
                    exit_code: Some(128),
                }
                .to_string(),
            );
            for ref_error in [
                GitError::RefNotFound {
                    url: url.clone(),
                    ref_spec: GitRef::Tag("v1".to_string()),
                },
                GitError::AmbiguousRev {
                    url: url.clone(),
                    rev: "abc1234".to_string(),
                },
            ] {
                shown.push(ref_error.to_string());
            }
            shown.push(mask_manifest_text(&format!(
                "lib = {{ git = {}, tag = \"v1\" }}",
                toml_basic_string(url)
            )));
            if !url.contains('\'') && !url.chars().any(char::is_control) {
                shown.push(mask_manifest_text(&format!("lib = {{ git = '{url}' }}")));
            }
            for shown in &shown {
                for piece in &pieces {
                    assert!(!shown.contains(piece), "{url:?}: {shown}");
                }
            }
        }
        assert!(
            refused > urls.len() / 2,
            "{refused} of {} refused",
            urls.len()
        );
    }

    /// `s` as a TOML basic string.
    fn toml_basic_string(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' | '\\' => {
                    out.push('\\');
                    out.push(c);
                }
                '\t' => out.push_str("\\t"),
                c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    /// How a message shows a git URL: after `scheme://` up to the last
    /// `@`; without `//` before the last `@` when a `:` stands there;
    /// nothing of a `file://` URL or a local path.
    #[test]
    fn a_shown_git_url_hides_its_user_and_password() {
        for (url, shown) in [
            ("https://u:p@h/r.git", "https://***@h/r.git"),
            ("https://user:S3 X@h/r.git", "https://***@h/r.git"),
            ("ssh://git@h:22/r.git", "ssh://***@h:22/r.git"),
            ("https://@h/r.git", "https://@h/r.git"),
            ("user:word@host:team/r.git", "***@host:team/r.git"),
            ("ssh:user:word@host:team/r.git", "***@host:team/r.git"),
            (
                "https:/user:word@example.com/pkg.git",
                "***@example.com/pkg.git",
            ),
            ("git@github.com:team/r.git", "git@github.com:team/r.git"),
            ("file:///srv/team@work/r.git", "file:///srv/team@work/r.git"),
            ("file://u:p@host/srv/r.git", "file://***@host/srv/r.git"),
            ("file://host/srv/a@b/r.git", "file://host/srv/a@b/r.git"),
            ("/srv//git/team@x/r.git", "/srv//git/team@x/r.git"),
            // A drive path on Windows; elsewhere a Windows path, refused and
            // hidden as every refused value is.
            (
                "C:\\repo\\a@b",
                if cfg!(windows) {
                    "C:\\repo\\a@b"
                } else {
                    "***@b"
                },
            ),
            // A second `:`: no drive on Windows either; the short form, its
            // first `:` before its first `@`, refused. (Shown whole before.)
            ("C:/repo/a:b@c", "***@c"),
            ("u:p@h:t/r.git", "***@h:t/r.git"),
            ("c:repo:p@h:t", "***@h:t"),
            // A scheme of one letter: a drive on Windows, refused elsewhere,
            // and refused everywhere with a second `:`. (Shown whole before.)
            (
                "c://S3CR3TXYZ@h",
                if cfg!(windows) {
                    "c://S3CR3TXYZ@h"
                } else {
                    "***@h"
                },
            ),
            ("u://us:S3CR3TXYZ@h/p", "***@h/p"),
            // git's short form: a password stands before the first `@`; an
            // `@` of the path is shown, as git reads it. FAIL before: the
            // value was hidden up to its last `@` (`***@v2.git`).
            (
                "git@github.com:team/pkg@v2.git",
                "git@github.com:team/pkg@v2.git",
            ),
            ("git@host:dir/a@b", "git@host:dir/a@b"),
            // A refused value is hidden before its last `@`: a `/` between
            // the first `:` and the first `@` too. (Shown whole before.)
            ("host:dir/a@b", "***@b"),
            ("user:S3CR/3TXYZ@host:t", "***@host:t"),
            ("user:word@host:dir/a@b", "***@b"),
            ("user:wo@rd@host:team/r.git", "***@host:team/r.git"),
            ("@user:word@host:t", "***@host:t"),
            ("host:a@b:c", "***@b:c"),
            // No `/` between the first `:` and the first `@`: a password.
            ("user:word@host/r.git", "***@host/r.git"),
            // The `@` first: a user and a path, shown as git reads them.
            // (Hidden on main.)
            ("git@example.com:x@other:p", "git@example.com:x@other:p"),
            ("https://u:p@h/r.git", "https://***@h/r.git"),
            ("./a:b@c/r.git", "./a:b@c/r.git"),
        ] {
            assert_eq!(display_url(url), shown, "{url}");
        }
        assert_eq!(
            hide_git_userinfo(
                "git -c protocol.ext.allow=never ls-remote -- user:word@h:r.git HEAD"
            ),
            "git -c protocol.ext.allow=never ls-remote -- ***@h:r.git HEAD"
        );
        assert_eq!(
            hide_git_userinfo("git clone -- file:///srv/a@b/r.git d"),
            "git clone -- file:///srv/a@b/r.git d"
        );
        // The quote or bracket that opens a word is no part of a URL.
        assert_eq!(
            hide_git_userinfo("cannot reach `user:pw@h:t/p.git`: no"),
            "cannot reach `***@h:t/p.git`: no"
        );
        assert_eq!(
            hide_git_userinfo("('user:pw@h:t' \"https://u:p@h/\" <u:p@h:t>)"),
            "('***@h:t' \"https://***@h/\" <***@h:t>)"
        );
        // A one-letter user in every place of a text, opened by every mark.
        for open in ["", "`", "'", "\"", "(", "[", "<", "('"] {
            for (text, shown) in [
                (format!("{open}u:p@h:t"), format!("{open}***@h:t")),
                (format!("x {open}u:p@h:t y"), format!("x {open}***@h:t y")),
                (format!("x\n{open}u:p@h:t"), format!("x\n{open}***@h:t")),
            ] {
                assert_eq!(hide_git_userinfo(&text), shown, "{text:?}");
            }
        }
        // `C:\repo\a@b` is a drive path on Windows, refused elsewhere;
        // `C:/repo/a:b@c` is refused on every system.
        assert_eq!(
            hide_git_userinfo("git clone -- C:\\repo\\a@b `C:/repo/a:b@c` d"),
            if cfg!(windows) {
                "git clone -- C:\\repo\\a@b `***@c` d"
            } else {
                "git clone -- ***@b `***@c` d"
            }
        );
        // Git's output names the password apart from the URL: the scp
        // form's path.
        assert_eq!(
            hide_repeated_userinfo(
                "user:word@host:team/r.git",
                "fatal: 'word@host:team/r.git' does not appear to be a git repository"
            ),
            "fatal: '***@host:team/r.git' does not appear to be a git repository"
        );
        assert_eq!(
            hide_repeated_userinfo(
                "git@github.com:team/pkg@v2.git",
                "fatal: 'team/pkg@v2.git' does not appear to be a git repository"
            ),
            "fatal: 'team/pkg@v2.git' does not appear to be a git repository"
        );
        assert_eq!(
            hide_repeated_userinfo("ssh://git@h/r.git", "fatal: git-upload-pack git@h"),
            "fatal: git-upload-pack ***@h"
        );
        // A space in the password: the URL is hidden whole where git
        // repeats it, and so is the command line, argument by argument.
        let url = "file://user:S3 X@h/srv/r.git";
        assert_eq!(
            hide_repeated_userinfo(url, &format!("fatal: '{url}': no")),
            "fatal: 'file://***@h/srv/r.git': no"
        );
        assert_eq!(
            shown_command(&["ls-remote", "--", url, "HEAD"]),
            "git ls-remote -- file://***@h/srv/r.git HEAD"
        );
        assert_eq!(
            shown_command(&["ls-remote", "--", "u:pa ss@h:t/r.git", "HEAD"]),
            "git ls-remote -- ***@h:t/r.git HEAD"
        );
    }

    /// A line of silt.toml under a caret keeps its columns: each character
    /// of a user and password is a `*`. A quoted value is one URL to its
    /// closing quote, read with its escapes.
    #[test]
    fn a_masked_manifest_line_keeps_its_columns() {
        for (line, masked) in [
            (
                r#"r = { git = "https://MU:MP@h/r.git", branch = "main" }"#,
                r#"r = { git = "https://*****@h/r.git", branch = "main" }"#,
            ),
            (
                "r = { git = 'https://user:S3 X@h/r.git', tag = \"v1\" }",
                "r = { git = 'https://*********@h/r.git', tag = \"v1\" }",
            ),
            (
                r#"r = { git = "https://user:S3\tX@h/r.git" }"#,
                r#"r = { git = "https://**********@h/r.git" }"#,
            ),
            (
                r#"r = { git = "https://user:S3X\u0040h/r.git" }"#,
                r#"r = { git = "https://********\u0040h/r.git" }"#,
            ),
            (
                r#"r = { git = "user:word@host:team/r.git" }"#,
                r#"r = { git = "*********@host:team/r.git" }"#,
            ),
            (
                r#"r = { git = "file:///srv/team@work/r.git" }"#,
                r#"r = { git = "file:///srv/team@work/r.git" }"#,
            ),
            (
                "r = { git = \"ssh://git@h/r\" } # was https://MU:MP@h/r",
                "r = { git = \"ssh://***@h/r\" } # was https://*****@h/r",
            ),
            // A password with a raw `/`: to the URL's last `@`.
            (
                "git = \"https://MU:M/P@h/r\"",
                "git = \"https://******@h/r\"",
            ),
            ("no url here", "no url here"),
            ("git = \"http://@h/\"", "git = \"http://@h/\""),
            // The value of a `git` key, however the key is written.
            ("git = 'user:word@h:t/r'", "git = '*********@h:t/r'"),
            (
                "lib.git = \"user:word@h:t/r\"",
                "lib.git = \"*********@h:t/r\"",
            ),
            (
                "\"git\" = \"user:word@h:t/r\"",
                "\"git\" = \"*********@h:t/r\"",
            ),
            // A quoted key is read with its escapes: each is the key `git`
            // (but for `"g\x69t"`, below).
            // FAIL before: the value was ordinary text, cut at the space.
            (
                r#"lib = { "g\u0069t" = "https://user:S3CR 3TXYZ@example.com/pkg.git", tag = "v1" }"#,
                r#"lib = { "g\u0069t" = "https://***************@example.com/pkg.git", tag = "v1" }"#,
            ),
            (
                r#"lib."\u0067i\U00000074" = "https://u:S3 X@h/r.git""#,
                r#"lib."\u0067i\U00000074" = "https://******@h/r.git""#,
            ),
            // `\x` is no escape of silt's TOML reader, which refuses the
            // file, so `"g\x69t"` is not the key `git` there; its value is
            // starred all the same (more hidden, never less).
            (
                r#""g\x69t"='https://u:S3 X@h/r.git'"#,
                r#""g\x69t"='https://******@h/r.git'"#,
            ),
            (
                "lib = { 'git' = \"https://u:S3 X@h/r.git\" }",
                "lib = { 'git' = \"https://******@h/r.git\" }",
            ),
            // An `@` of the short form's path is shown, as git reads it.
            (
                r#"lib = { git = "git@github.com:team/pkg@v2.git" }"#,
                r#"lib = { git = "git@github.com:team/pkg@v2.git" }"#,
            ),
            (
                r#"lib = { git = "user:word@host:dir/a@b" }"#,
                r#"lib = { git = "********************@b" }"#,
            ),
            // A multi-line value: its lines are read as a part of it, the
            // line break after `"""` and a `\` at the end of a line left
            // out. FAIL before: the second line was ordinary text.
            (
                "lib = { git = \"\"\"\\\nuser:S3CR3TXYZ@example.com:team/pkg.git\"\"\", version = \"1\" }",
                "lib = { git = \"\"\"\\\n**************@example.com:team/pkg.git\"\"\", version = \"1\" }",
            ),
            (
                "git = \"\"\"\nhttps://user:S3CR 3TXYZ@example.com/pkg.git\"\"\"\n# https://a:b@c/",
                "git = \"\"\"\nhttps://***************@example.com/pkg.git\"\"\"\n# https://***@c/",
            ),
            (
                "git = '''\r\nuser:S3CR3TXYZ@h:t''' junk",
                "git = '''\r\n**************@h:t''' junk",
            ),
            (
                "git = \"\"\"user:S3CR\\\n   \n  3TXYZ@h:t\"\"\"",
                "git = \"\"\"*********\\\n   \n  *****@h:t\"\"\"",
            ),
            // A key at the start of a line after another line, as in a
            // `[dependencies.lib]` table. FAIL before: shown as written.
            (
                "[dependencies.lib]\ngit = \"user:S3CR3TXYZ@h:t\"\ntag = \"v1\"",
                "[dependencies.lib]\ngit = \"**************@h:t\"\ntag = \"v1\"",
            ),
            (
                "[dependencies.lib]\r\n\"git\" = 'https://u:S3 X@h/r'\r\n",
                "[dependencies.lib]\r\n\"git\" = 'https://******@h/r'\r\n",
            ),
            (
                "x = 1\n'git' = \"user:S3CR3TXYZ@h:t\"",
                "x = 1\n'git' = \"**************@h:t\"",
            ),
            (
                "x = 1\r\n\"g\\u0069t\" = \"https://u:S3 X@h/r\"",
                "x = 1\r\n\"g\\u0069t\" = \"https://******@h/r\"",
            ),
            // A string of one line ends at its line.
            (
                "a = \"x\nlib.git = \"user:pw@h:t\"",
                "a = \"x\nlib.git = \"*******@h:t\"",
            ),
            // A literal key reads no escapes: `'g\u0069t'` is no `git`.
            (
                r#"lib = { 'g\u0069t' = "https://u:S3 X@h/r.git" }"#,
                r#"lib = { 'g\u0069t' = "https://u:S3 X@h/r.git" }"#,
            ),
            (
                r#"lib = { "gi" = "https://u:S3 X@h/r.git", "xgit" = "https://u:S3 X@h/r.git" }"#,
                r#"lib = { "gi" = "https://u:S3 X@h/r.git", "xgit" = "https://u:S3 X@h/r.git" }"#,
            ),
            (
                "git = \"file://u:p@host/srv/r.git\"",
                "git = \"file://***@host/srv/r.git\"",
            ),
            // Text that is no git URL: only a URL with `//` is hidden.
            (
                "lib = { git = \"ssh://h/r\", note = \"Contact: bob@example.com\" }",
                "lib = { git = \"ssh://h/r\", note = \"Contact: bob@example.com\" }",
            ),
            (
                "note = \"Name:bob@example.com at 12:30@place key:value@x\"",
                "note = \"Name:bob@example.com at 12:30@place key:value@x\"",
            ),
            ("digit = \"user:word@h:t/r\"", "digit = \"user:word@h:t/r\""),
            (
                "\"a:b@c\" = { git = \"ssh://h/r\" } # mail Name:bob@example.com",
                "\"a:b@c\" = { git = \"ssh://h/r\" } # mail Name:bob@example.com",
            ),
            (
                "homepage = \"https://user:pw@h/\"",
                "homepage = \"https://*******@h/\"",
            ),
        ] {
            assert_eq!(mask_manifest_text(line), masked, "{line}");
            assert_eq!(masked.chars().count(), line.chars().count(), "{line}");
        }
    }

    /// Tags are listed in the order of their versions, a run of digits
    /// read as a number.
    #[test]
    fn ref_names_are_in_the_order_of_versions() {
        let mut names = vec![
            "v0.10.0", "v0.9.0", "v1.0.0", "v0.9.1", "main", "v0.09.2", "v0.9",
        ];
        names.sort_by(|a, b| version_order(a, b));
        assert_eq!(
            names,
            [
                "main", "v0.9", "v0.9.0", "v0.9.1", "v0.09.2", "v0.10.0", "v1.0.0"
            ]
        );
    }

    /// A refusal is one sentence about what was refused: the subject and
    /// the rule said of it, or, for the one rule that is not said of the
    /// value, the subject, `:` and the rule (its words as they are).
    /// FAIL before: `silt add` put `doesn't look like a git URL:` in
    /// front of every rule.
    #[test]
    fn a_refusal_reads_as_one_sentence_about_its_subject() {
        for (url, joined) in [
            ("", "S must not be empty;"),
            ("-x", "S must not start with `-`;"),
            ("a b", "S must not contain whitespace"),
            ("src", "S is not a recognised git URL form;"),
            (
                "file:/srv/r.git",
                "S is a URL with its `//` left out: write it",
            ),
            ("https://h:x/r.git", "S is not a valid URL:"),
            (
                "user:word@host:p",
                "S: the form `user@host:path` holds no password (git would take what \
                 stands before the first `:` for the host)",
            ),
        ] {
            let sentence = validate_git_url(url).unwrap_err().sentence("S");
            assert!(sentence.starts_with(joined), "{url:?}: {sentence}");
        }
    }

    /// A URL of any accepted scheme without `//` is mistyped, refused
    /// before git takes it for the host `https`, `ssh` or `file`. FAIL
    /// before: `ssh:`, `git:` and `file:` without `//` were taken for
    /// hosts. The message writes the URL out with its `//` when that is a
    /// URL silt takes, its user and password hidden. FAIL before: it said
    /// only "write `://` after the scheme".
    #[test]
    fn a_url_with_its_slashes_left_out_is_refused() {
        const RULE: &str = "is a URL with its `//` left out: write `://` after the scheme;";
        for (url, fixed) in [
            (
                "https:/user:word@example.com/pkg.git",
                Some("https://***@example.com/pkg.git"),
            ),
            (
                "https:example.com/pkg.git",
                Some("https://example.com/pkg.git"),
            ),
            (
                "HTTP:/example.com/pkg.git",
                Some("http://example.com/pkg.git"),
            ),
            // Written with `//` it has no port: no one way to write it.
            ("http:example.com:pkg.git", None),
            (
                "ssh:/git@example.com/team/pkg.git",
                Some("ssh://***@example.com/team/pkg.git"),
            ),
            ("ssh:team/pkg.git", Some("ssh://team/pkg.git")),
            ("SSH:team/pkg.git", Some("ssh://team/pkg.git")),
            ("git:team/pkg.git", Some("git://team/pkg.git")),
            (
                "Git:/example.com/team/pkg.git",
                Some("git://example.com/team/pkg.git"),
            ),
            ("file:/srv/repo.git", Some("file:///srv/repo.git")),
            // A file URL of a relative path: no one way to write it.
            ("FILE:srv/repo.git", None),
            ("https:", None),
            // The value is shown hidden before its last `@`: so is the
            // URL written out, though a `file://` URL shows an `@` after its
            // authority. FAIL before: the password was shown.
            (
                "file:/ann:S3CR3TXYZ@localhost/srv/r.git",
                Some("file://***@localhost/srv/r.git"),
            ),
            (
                "file:/srv/ann:S3CR3TXYZ@x/r.git",
                Some("file://***@x/r.git"),
            ),
            ("file:/srv/r.git?t=S3CR3TXYZ@x", Some("file://***@x")),
            ("FILE:/ann:S3CR3TXYZ@h/r.git", Some("file://***@h/r.git")),
            (
                "file:/S3CR3TXYZ@localhost/srv/r.git",
                Some("file://***@localhost/srv/r.git"),
            ),
        ] {
            let reason = rejection_reason(url);
            match fixed {
                Some(fixed) => assert_eq!(
                    reason,
                    format!("is a URL with its `//` left out: write it `{fixed}`"),
                    "{url}"
                ),
                None => assert!(reason.starts_with(RULE), "{url}: {reason}"),
            }
            assert!(
                !reason.contains("word") && !reason.contains("3TX"),
                "{url}: {reason}"
            );
        }
        assert_eq!(
            validate_git_url("https:/user:word@example.com/pkg.git")
                .unwrap_err()
                .url,
            "***@example.com/pkg.git"
        );
        assert_eq!(
            validate_git_url("file:/srv/repo.git").unwrap_err().url,
            "file:/srv/repo.git"
        );
        for url in [
            "https-mirror:team/pkg.git",
            "gitlab:team/pkg.git",
            "sshd:team/pkg.git",
            "files:srv/pkg.git",
            "ssh://git/~/team/pkg.git",
        ] {
            assert_eq!(validate_git_url(url), Ok(()), "{url}");
        }
    }

    /// git's short form has no place for a password: a `:` before its first
    /// `@` and its `host:path` after it (`user:password@host:path`) is
    /// refused before git runs, which would take the user for the host, and
    /// the message hides all before the last `@`. Every other `@` is one of
    /// the user or the path, as git reads it: taken, and shown whole; with no
    /// user in front, a `/` between the first `:` and the first `@` does not
    /// make a path. On Windows a value that starts with one character and
    /// `:` is a drive, no short form. FAIL before: `user:word@host:path` was
    /// taken; then an `@` of a path was refused as a password; then
    /// `user:S3CR/3TXYZ@host:path` and `host:dir/a@b` were taken.
    #[test]
    fn the_scp_form_holds_no_password() {
        const RULE: &str = "the form `user@host:path` holds no password (git would take what \
             stands before the first `:` for the host): leave the password out, \
             and ssh asks for it or uses a key; a path with an `@` in it is written \
             with the user in front (`git@host:dir/a@b`) or as an `ssh://` URL; expected ";
        // Refused as a password on every system, hidden to the last `@`.
        for (url, shown) in [
            (
                "user:S3CR3TXYZ@example.com:team/pkg.git",
                "***@example.com:team/pkg.git",
            ),
            (
                "user:@example.com:team/pkg.git",
                "***@example.com:team/pkg.git",
            ),
            (
                "user:S3CR:3TXYZ@example.com:team/pkg.git",
                "***@example.com:team/pkg.git",
            ),
            (
                "user:S3CR@3TXYZ@example.com:team/pkg.git",
                "***@example.com:team/pkg.git",
            ),
            (
                "ab:S3CR3TXYZ@example.com:team/pkg.git",
                "***@example.com:team/pkg.git",
            ),
            ("user:S3CR3TXYZ@example.com:team/a@b", "***@b"),
            ("host:a@b:c", "***@b:c"),
            // No `:` after the `@`: a URL with its scheme forgotten. FAIL
            // at the 9:13 rule: taken and shown whole.
            ("user:S3CR3TXYZ@example.com", "***@example.com"),
            (
                "user:S3CR3TXYZ@example.com/team/pkg.git",
                "***@example.com/team/pkg.git",
            ),
            // A path with an `@` and no user in front, and a password with a
            // `/`: the same shape. FAIL before: taken and shown whole.
            ("host:pkg@v2", "***@v2"),
            ("host:./pkg@v2", "***@v2"),
            ("host:dir/a@b", "***@b"),
            ("host:/srv/team@work/pkg.git", "***@work/pkg.git"),
            ("example.com:team/x@v2", "***@v2"),
            ("example.com:team/pkg@v2/x@y.git", "***@y.git"),
            ("u:/x@h:p", "***@h:p"),
            ("C:/repo/a:b@c", "***@c"),
            (
                "user:/S3CR3TXYZ@example.com:team/pkg.git",
                "***@example.com:team/pkg.git",
            ),
            (
                "user:S3CR/3TXYZ@example.com:team/pkg.git",
                "***@example.com:team/pkg.git",
            ),
            (
                "user:/S3CR3TXYZ@example.com/team/pkg.git",
                "***@example.com/team/pkg.git",
            ),
            (
                "u:/S3CR3TXYZ@example.com:team/pkg.git",
                "***@example.com:team/pkg.git",
            ),
            // One character and a second `:`: no drive on Windows either.
            (
                "u:S3CR3TXYZ@example.com:team/pkg.git",
                "***@example.com:team/pkg.git",
            ),
            ("C:\\repo\\S3CR3TXYZ@x:p", "***@x:p"),
        ] {
            let error = validate_git_url(url).unwrap_err();
            assert!(error.reason.starts_with(RULE), "{url}: {}", error.reason);
            assert_eq!(error.url, shown, "{url}");
            for windows in [false, true] {
                assert!(is_scp_form_with_password_on(url, windows), "{url}");
            }
        }
        // A drive on Windows is a value without a second `:`, as a Windows
        // path holds none; else git reads the short form there too.
        for (url, drive) in [
            ("c:repo", true),
            ("C:\\repo\\a@b", true),
            ("C:/repo/a@b", true),
            ("u:word@host:path", false),
            ("C:/repo:x", false),
            ("C:\\repo\\a@h:p", false),
        ] {
            assert_eq!(is_local_git_url_on(url, true), drive, "{url}");
            assert!(!is_local_git_url_on(url, false), "{url}");
        }
        // Refused for its empty user, hidden all the same.
        let error = validate_git_url("@user:S3CR3TXYZ@example.com:p").unwrap_err();
        assert_eq!(error.url, "***@example.com:p");
        // A drive without a second `:`: a local path on Windows, the short
        // form with a password elsewhere (or a Windows path, refused first).
        for (url, shown_elsewhere, shown_on_windows) in [
            (
                "u:S3CR3TXYZ@example.com/p",
                "***@example.com/p",
                "***@example.com/p",
            ),
            ("C:\\repo\\S3CR3TXYZ@x", "***@x", "C:\\repo\\S3CR3TXYZ@x"),
        ] {
            assert!(is_scp_form_with_password_on(url, false), "{url}");
            assert!(!is_scp_form_with_password_on(url, true), "{url}");
            let result = validate_git_url(url);
            assert_eq!(result.is_ok(), cfg!(windows), "{url}");
            if let Err(error) = &result {
                let rule = if is_windows_absolute_path(url) {
                    WINDOWS_PATH_RULE
                } else {
                    RULE
                };
                assert!(error.reason.starts_with(rule), "{url}: {}", error.reason);
            }
            let shown = if cfg!(windows) {
                shown_on_windows
            } else {
                shown_elsewhere
            };
            assert_eq!(display_url(url), shown, "{url}");
        }
        // Taken, and shown as written: no password as git reads them, on
        // every system.
        for url in [
            "git@example.com:team/pkg.git",
            "example.com:team/pkg.git",
            "git@example.com:/srv/pkg.git",
            // An `@` of the path: the user comes first.
            "git@host:dir/a@b",
            "git@example.com:team/x@v2",
            "git@github.com:team/pkg@v2.git",
            "git@example.com:x@other:p",
            "git@example.com:team/pkg@v2/x@y.git",
            "git@host:./pkg@v2",
        ] {
            assert_eq!(validate_git_url(url), Ok(()), "{url}");
            assert_eq!(display_url(url), url, "{url}");
            assert!(!is_scp_form_with_password(url), "{url}");
        }
        for url in [
            // The `ssh://` spelling of a path with an `@` and no user.
            "ssh://host/~/dir/a@b",
            "ssh://host/srv/team@work/pkg.git",
            "https://user:word@example.com/pkg.git",
            "ssh://user:word@example.com/team/pkg.git",
            "file://user:word@example.com/srv/pkg.git",
            "./dir/user:word@host:path",
        ] {
            assert_eq!(validate_git_url(url), Ok(()), "{url}");
        }
    }

    /// The message for a Windows drive path off Windows, up to its list of
    /// the accepted forms.
    const WINDOWS_PATH_RULE: &str = "is a Windows path, which git on this system would read \
         as a host and a path: write a path of this system, starting with `/`, `./` or `../`, \
         or a URL; expected ";

    /// A Windows path (a letter, `:`, then `\` or `/` and no other `:`, or
    /// one that starts with `\\`) is a folder on Windows, taken and shown
    /// whole there. Elsewhere git would read a drive path as a host of one
    /// letter and a path (and `\\server\share` as a file name of the current
    /// directory), so it is refused before git runs with a message of its
    /// own, and hidden before its last `@` as every refused value is. FAIL
    /// before: `C:\Users\me\lib` and `C:/repo/x@h` were taken elsewhere, and
    /// `C:\repo\x@h` was refused as a value with a password.
    #[test]
    fn a_windows_path_is_refused_off_windows() {
        const UNC_RULE: &str = "is a Windows path, which git on this system would read \
             as a file name of the current directory: write a path of this system, \
             starting with `/`, `./` or `../`, or a URL; expected ";
        for (url, shown_elsewhere) in [
            (r"C:\Users\me\lib", r"C:\Users\me\lib"),
            (r"C:\repo", r"C:\repo"),
            ("C:/repo/x", "C:/repo/x"),
            ("c:/repo/x", "c:/repo/x"),
            (r"C:\my repos\pkg.git", r"C:\my repos\pkg.git"),
            (r"C:\repo\x@h", "***@h"),
            ("C:/repo/x@h", "***@h"),
            // The same shape can hold a password: hidden all the same.
            (
                r"u:\S3CR3TXYZ@example.com/team/pkg.git",
                "***@example.com/team/pkg.git",
            ),
            (r"\\server\share\x", r"\\server\share\x"),
            (r"\\server\share\x@h", "***@h"),
            // A `:` with no `/` before it: git reads the short form, the
            // host `\\h`. FAIL before: "a file name of the current directory".
            (r"\\h:p", r"\\h:p"),
        ] {
            assert!(is_windows_absolute_path(url), "{url}");
            let result = validate_git_url(url);
            if cfg!(windows) {
                assert_eq!(result, Ok(()), "{url}");
                assert_eq!(display_url(url), url, "{url}");
            } else {
                let error = result.unwrap_err();
                let rule = if url.starts_with(r"\\") && !url.contains(':') {
                    UNC_RULE
                } else {
                    WINDOWS_PATH_RULE
                };
                assert!(error.reason.starts_with(rule), "{url}: {}", error.reason);
                assert_eq!(error.url, shown_elsewhere, "{url}");
                assert_eq!(display_url(url), shown_elsewhere, "{url}");
            }
        }
        if !cfg!(windows) {
            let error = validate_git_url(r"\\u:S3CR3TXYZ@h\share").unwrap_err();
            assert!(
                error.reason.starts_with(WINDOWS_PATH_RULE),
                "{}",
                error.reason
            );
            assert_eq!(error.url, r"***@h\share");
        }
        // One letter, `:` and `//`: a drive on Windows when no other `:`
        // follows; elsewhere, and with a second `:` on Windows too, git reads
        // a URL of the scheme `c`, refused as a scheme silt does not take.
        // Refused, it is hidden before its last `@`. FAIL before: shown
        // whole (`c://S3CR3TXYZ@h` in the message and the line of silt.toml).
        for (url, refused_on_windows, shown) in [
            ("c://S3CR3TXYZ@h", false, "***@h"),
            (
                "C://S3CR3TXYZ@example.com/team/pkg.git",
                false,
                "***@example.com/team/pkg.git",
            ),
            (
                "C://user:S3CR3TXYZ@example.com/team/pkg.git",
                true,
                "***@example.com/team/pkg.git",
            ),
            ("u://us:S3CR3TXYZ@h/p", true, "***@h/p"),
        ] {
            let result = validate_git_url(url);
            if cfg!(windows) && !refused_on_windows {
                assert_eq!(result, Ok(()), "{url}");
                assert_eq!(display_url(url), url, "{url}");
            } else {
                let error = result.unwrap_err();
                let rule = format!(
                    "is not a recognised git URL form: the scheme `{}://` is not accepted",
                    &url[..1]
                );
                assert!(error.reason.starts_with(&rule), "{url}: {}", error.reason);
                assert_eq!(error.url, shown, "{url}");
                assert_eq!(display_url(url), shown, "{url}");
            }
        }
        // No Windows path: read as before, on every system. A one-letter
        // host is written as an `ssh://` URL.
        for url in ["ssh://C/repo", "ssh://C/repo/x@h", "C:/repo:x"] {
            assert!(!is_windows_absolute_path(url), "{url}");
            assert_eq!(validate_git_url(url), Ok(()), "{url}");
        }
        // A second `:`: no Windows path, the short form with a password.
        let error = validate_git_url(r"C:\repo\x@h:p").unwrap_err();
        assert!(
            error
                .reason
                .starts_with("the form `user@host:path` holds no password"),
            "{}",
            error.reason
        );
        assert_eq!(error.url, "***@h:p");
    }

    #[test]
    fn git_url_accepts_scp_like_form_without_a_user() {
        for url in [
            "example.com:pkg.git",
            "example.com:team/pkg.git",
            "example.com:/srv/repos/pkg.git",
            // An alias from the user's ssh configuration.
            "work-alias:team/pkg.git",
        ] {
            assert_eq!(validate_git_url(url), Ok(()), "`{url}` must be accepted");
        }
    }

    #[test]
    fn git_url_accepts_local_forms() {
        for url in [
            "file:///srv/repos/pkg.git",
            "/srv/repos/pkg.git",
            "./pkg.git",
            "../pkg.git",
            "../../shared/pkg.git",
        ] {
            assert_eq!(validate_git_url(url), Ok(()), "`{url}` must be accepted");
        }
    }

    #[test]
    fn git_url_accepts_a_space_in_local_forms_only() {
        for url in [
            "file:///srv/my repos/pkg.git",
            "/srv/my repos/pkg.git",
            "./my repos/pkg.git",
            "../my repos/pkg.git",
        ] {
            assert_eq!(validate_git_url(url), Ok(()), "{url:?} must be accepted");
        }
        // A Windows drive-letter path is a local path on Windows, and is
        // refused as a Windows path elsewhere, whatever it holds.
        let drive = "C:\\my repos\\pkg.git";
        if cfg!(windows) {
            assert_eq!(
                validate_git_url(drive),
                Ok(()),
                "{drive:?} must be accepted"
            );
        } else {
            assert!(rejection_reason(drive).starts_with(WINDOWS_PATH_RULE));
        }
        for url in [
            "https://example.com/my repos/pkg.git",
            "http://127.0.0.1:1/my repos/pkg.git",
            "ssh://git@example.com/my repos/pkg.git",
            "git://example.com/my repos/pkg.git",
            "git@example.com:my repos/pkg.git",
            "example.com:my repos/pkg.git",
            // Neither local form: the value does not start with one.
            " /srv/repos/pkg.git",
            "my repos/pkg.git",
            "not a url",
            "ext::sh -c touch% /tmp/silt_marker",
        ] {
            assert!(
                rejection_reason(url).starts_with(RULE_SPACE),
                "validate_git_url gave the wrong reason for rejecting {url:?}"
            );
        }
    }

    #[test]
    fn git_url_rejects_the_empty_string() {
        assert!(rejection_reason("").starts_with("must not be empty"));
    }

    #[test]
    fn git_url_rejects_a_leading_dash() {
        for url in [
            "-",
            "--upload-pack=touch /tmp/silt_marker",
            "--upload-pack=x@h:p",
            "-oProxyCommand=x@host:path",
            "-oProxyCommand=x:path",
        ] {
            assert!(
                rejection_reason(url).starts_with("must not start with `-`"),
                "validate_git_url gave the wrong reason for rejecting {url:?}"
            );
        }
    }

    #[test]
    fn git_url_rejects_other_whitespace_and_control_characters_everywhere() {
        // Only U+0020 is tolerated, and only in the local forms.
        let hostile = ['\t', '\n', '\r', '\0', '\u{1b}', '\u{7f}', '\u{85}'];
        for c in hostile.into_iter().chain(UNUSUAL_SPACES) {
            for url in [
                format!("https://example.com/a{c}b.git"),
                format!("git@example.com:a{c}b.git"),
                format!("example.com:a{c}b.git"),
                format!("file:///srv/a{c}b.git"),
                format!("/srv/a{c}b.git"),
                format!("../a{c}b.git"),
            ] {
                assert!(
                    rejection_reason(&url).starts_with(RULE_SPACE),
                    "validate_git_url gave the wrong reason for rejecting {url:?}"
                );
            }
        }
    }

    #[test]
    fn git_url_rejects_invisible_and_bidirectional_characters_everywhere() {
        let chars = invisible_format_chars();
        assert_eq!(
            chars.len(),
            1 + 1 + 1 + 2 + 2 + 5 + 5 + 5 + 16 + 1 + 1 + 16 + 1 + 1 + 12 + 4 + 8 + 4096
        );
        for c in ONCE_MISSED_INVISIBLE {
            assert!(chars.contains(&c), "U+{:04X} is not listed", c as u32);
        }
        for c in chars {
            for url in [
                format!("https://example.com/a{c}b.git"),
                format!("https://exam{c}ple.com/pkg.git"),
                format!("git@example.com:a{c}b.git"),
                format!("example.com:a{c}b.git"),
                format!("file:///srv/a{c}b.git"),
                format!("/srv/a{c}b.git"),
                format!("../a{c}b.git"),
                format!("{c}https://example.com/pkg.git"),
            ] {
                assert!(
                    rejection_reason(&url).starts_with(RULE_INVISIBLE),
                    "validate_git_url gave the wrong reason for rejecting {url:?}"
                );
            }
        }
    }

    #[test]
    fn git_url_accepts_non_ascii_punctuation_in_local_forms_only() {
        for c in NON_ASCII_PUNCTUATION {
            for url in [
                format!("file:///srv/a{c}b/pkg.git"),
                format!("/srv/a{c}b/pkg.git"),
                format!("./a{c}b/pkg.git"),
                format!("../a{c}b/pkg.git"),
            ] {
                assert_eq!(validate_git_url(&url), Ok(()), "{url:?} must be accepted");
            }
            for url in [
                format!("https://example.com/a{c}b.git"),
                format!("https://exam{c}ple.com/pkg.git"),
                format!("http://127.0.0.1:1/a{c}b.git"),
                format!("ssh://git@example.com/a{c}b.git"),
                format!("git://example.com/a{c}b.git"),
                format!("git@example.com:a{c}b.git"),
                format!("example.com:a{c}b.git"),
                // Neither local form, so checked as a network form.
                format!("a{c}b/pkg.git"),
            ] {
                assert!(
                    rejection_reason(&url).starts_with(RULE_NON_ASCII),
                    "validate_git_url gave the wrong reason for rejecting {url:?}"
                );
            }
        }
    }

    #[test]
    fn git_url_accepts_letters_and_digits_of_any_script_in_every_form() {
        // Latin with a diacritic, Cyrillic, Han, and an Arabic-Indic
        // digit.
        for name in [
            "caf\u{e9}",
            "\u{43f}\u{440}",
            "\u{65e5}\u{672c}",
            "v\u{661}",
        ] {
            for url in [
                format!("https://example.com/{name}.git"),
                format!("ssh://git@example.com/{name}.git"),
                format!("git@example.com:{name}.git"),
                format!("example.com:{name}.git"),
                format!("file:///srv/{name}/pkg.git"),
                format!("/srv/{name}/pkg.git"),
                format!("../{name}/pkg.git"),
            ] {
                assert_eq!(validate_git_url(&url), Ok(()), "{url:?} must be accepted");
            }
        }
    }

    #[test]
    fn git_url_rejection_names_the_replacement_for_an_unaccepted_scheme() {
        for (url, scheme) in [
            ("git+ssh://example.com/pkg.git", "`git+ssh://`"),
            ("ftp://example.com/pkg.git", "`ftp://`"),
        ] {
            let reason = rejection_reason(url);
            assert!(reason.starts_with(RULE_FORM), "{url:?}: {reason}");
            assert!(
                reason.contains(&format!("the scheme {scheme} is not accepted"))
                    && reason.contains("use `ssh://` or `https://` instead"),
                "the rejection of {url:?} must name the replacement: {reason}"
            );
        }
        // An accepted scheme, or no scheme at all: nothing to replace.
        for url in ["https://", "ssh://-oProxyCommand=x/pkg.git", "pkg.git"] {
            let reason = rejection_reason(url);
            assert!(reason.starts_with(RULE_FORM), "{url:?}: {reason}");
            assert!(!reason.contains("the scheme"), "{url:?}: {reason}");
        }
    }

    #[test]
    fn git_url_tells_host_path_from_transport_address() {
        // One `:` is the scp-like form; two make a remote-helper
        // transport, which runs a `git-remote-<transport>` program.
        for (host_path, transport_address) in [
            ("ext:sh", "ext::sh"),
            ("fd:3", "fd::3"),
            ("example.com:pkg.git", "example.com::pkg.git"),
            ("git@example.com:pkg.git", "git@example.com::pkg.git"),
            ("helper:path", "helper::path"),
        ] {
            assert_eq!(
                validate_git_url(host_path),
                Ok(()),
                "the scp-like form {host_path:?} must be accepted"
            );
            assert!(
                rejection_reason(transport_address).starts_with(RULE_FORM),
                "validate_git_url gave the wrong reason for rejecting {transport_address:?}"
            );
        }
    }

    #[test]
    fn git_url_rejects_unrecognised_forms() {
        for url in [
            // Unknown schemes would run `git-remote-<scheme>`.
            "foo://example.com/pkg.git",
            "ext://sh",
            "git+ssh://example.com/pkg.git",
            "user@foo://example.com/pkg.git",
            // A scheme with nothing after it.
            "https://",
            "file://",
            // Option-shaped authority or host, handed to `ssh`.
            "ssh://-oProxyCommand=x/pkg.git",
            "ssh://user@-oProxyCommand=x/pkg.git",
            "git@-oProxyCommand=x:pkg.git",
            // Option-shaped or missing scp path.
            "git@example.com:-pkg.git",
            "example.com:-pkg.git",
            "git@example.com:",
            "example.com:",
            // Missing user or host, or a `/` before the `:`.
            "@example.com:pkg.git",
            "git@:pkg.git",
            ":pkg.git",
            "a/b@example.com:pkg.git",
            "a/b:pkg.git",
            // Relative paths that do not start with `./` or `../`.
            "pkg.git",
            "repos/pkg.git",
            ".hidden/pkg.git",
            ".",
            "..",
        ] {
            assert!(
                rejection_reason(url).starts_with(RULE_FORM),
                "validate_git_url gave the wrong reason for rejecting {url:?}"
            );
        }
    }

    #[test]
    fn git_url_rejection_is_printable_and_names_the_accepted_forms() {
        let err = validate_git_url("https://example.com/a\nb\u{1b}.git").unwrap_err();
        assert_eq!(err.url, "https://example.com/a\\nb\\u{1b}.git");
        let err = validate_git_url("https://example.com/\u{202e}tig.git").unwrap_err();
        assert_eq!(err.url, "https://example.com/\\u{202e}tig.git");
        let rendered = err.to_string();
        assert!(
            rendered.is_ascii(),
            "rendered error must be plain ASCII here: {rendered:?}"
        );
        for form in [
            "`https://`",
            "`http://`",
            "`ssh://`",
            "`git://`",
            "`file://`",
            "`host:path`",
            "`user@host:path`",
            "`/`, `./` or `../`",
        ] {
            assert!(rendered.contains(form), "{form} missing from: {rendered}");
        }
    }

    #[test]
    fn escape_for_display_escapes_everything_that_can_mislead() {
        assert_eq!(escape_for_display("a\nb\tc\rd"), "a\\nb\\tc\\rd");
        assert_eq!(escape_for_display("\u{1b}[31mred"), "\\u{1b}[31mred");
        assert_eq!(escape_for_display("a\u{a0}b"), "a\\u{a0}b");
        assert_eq!(escape_for_display("a\u{2028}b"), "a\\u{2028}b");
        assert_eq!(escape_for_display("a\u{2029}b"), "a\\u{2029}b");
        // A private-use character and a noncharacter, which a reader
        // cannot know, as a string shows them. FAIL before: shown as they
        // are.
        let shown_as_escapes = invisible_format_chars()
            .into_iter()
            .chain(ONCE_MISSED_INVISIBLE)
            .chain(UNUSUAL_SPACES)
            .chain(['\u{e000}', '\u{f0000}', '\u{fdd0}', '\u{fffe}']);
        for c in shown_as_escapes {
            assert!(needs_escape(c), "U+{:04X} must be escaped", c as u32);
            let escaped = escape_for_display(&format!("a{c}b"));
            assert_eq!(escaped, format!("a\\u{{{:x}}}b", c as u32));
        }
        // Every control character.
        for c in ('\0'..='\u{1f}').chain('\u{7f}'..='\u{9f}') {
            assert!(needs_escape(c), "U+{:04X} must be escaped", c as u32);
        }
    }

    #[test]
    fn escape_for_display_leaves_what_a_reader_can_see() {
        for c in ' '..='~' {
            assert!(!needs_escape(c), "{c:?} must not be escaped");
        }
        // Punctuation and symbols outside ASCII, a combining mark and the
        // replacement character.
        let visible = NON_ASCII_PUNCTUATION
            .into_iter()
            .chain(['\u{301}', '\u{fffd}']);
        for c in visible {
            assert!(!needs_escape(c), "U+{:04X} must not be escaped", c as u32);
        }
        for plain in [
            "/srv/my repos/caf\u{e9}/\u{65e5}\u{672c}/\u{43f}\u{440}/v\u{661}.git",
            // An en dash, a decomposed accent, Han.
            "/home/me/Projekte \u{2013} 2024/cafe\u{301}/\u{65e5}\u{672c}/silt.toml",
            "C:\\Users\\me\\my repos\\pkg.git",
        ] {
            assert_eq!(escape_for_display(plain), plain);
        }
    }

    #[test]
    fn escaping_twice_is_escaping_once() {
        let hostile = "a\nb\u{1b}[2K\u{202e}\u{3164}\u{2003}\u{2013}c\\n'\"";
        let once = escape_for_display(hostile);
        assert_eq!(
            once,
            "a\\nb\\u{1b}[2K\\u{202e}\\u{3164}\\u{2003}\u{2013}c\\n'\""
        );
        assert_eq!(escape_for_display(&once), once);
    }

    #[test]
    fn a_network_url_that_passes_holds_nothing_the_display_rule_escapes() {
        for c in '\0'..=char::MAX {
            // The network rule refuses all the display rule escapes.
            if needs_escape(c) {
                assert!(is_forbidden_in_network_form(c), "U+{:04X}", c as u32);
            }
        }
        // The two rules differ in the space and in what is visible but
        // neither ASCII nor a letter or a digit.
        assert!(is_forbidden_in_network_form(' ') && !needs_escape(' '));
        for c in NON_ASCII_PUNCTUATION.into_iter().chain(['\u{301}']) {
            assert!(is_forbidden_in_network_form(c) && !needs_escape(c));
        }
        // A local form holds what a directory's name holds, a private-use
        // character too, which a message shows as an escape.
        assert!(validate_git_url("./r\u{e000}.git").is_ok());
        assert!(validate_git_url("./r\u{3164}.git").is_err());
    }

    #[test]
    fn url_with_two_kinds_of_forbidden_characters_names_the_first_rule() {
        // An allowed space does not make the rule for spaces apply.
        let reason = rejection_reason("/srv/my repos/a\u{202e}b.git");
        assert!(reason.starts_with(RULE_INVISIBLE), "{reason}");
        let reason = rejection_reason("https://example.com/a\u{2013}b\u{202e}c.git");
        assert!(reason.starts_with(RULE_INVISIBLE), "{reason}");
        let reason = rejection_reason("https://example.com/a\u{2013}b\u{202e}c d.git");
        assert!(reason.starts_with(RULE_SPACE), "{reason}");
    }

    /// An error that writes `text`, a line break of its own, and `text`
    /// again, all through an [`EscapingWriter`].
    struct TwoLines(&'static str);

    impl fmt::Display for TwoLines {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let mut f = EscapingWriter::new(f);
            write!(f, "first: {}", self.0)?;
            f.line_break()?;
            write!(f, "second: {}", self.0)
        }
    }

    #[test]
    fn escaping_writer_escapes_everything_but_its_own_line_breaks() {
        let rendered = TwoLines("x\ny\u{202e}").to_string();
        assert_eq!(rendered, "first: x\\ny\\u{202e}\nsecond: x\\ny\\u{202e}");
        // The same error shown with `{}` inside another message, which
        // is written through the writer, has its line break escaped
        // too.
        struct Inline(TwoLines);
        impl fmt::Display for Inline {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let mut f = EscapingWriter::new(f);
                write!(f, "inline: {}", self.0)
            }
        }
        assert_eq!(
            Inline(TwoLines("x")).to_string(),
            "inline: first: x\\nsecond: x"
        );
    }

    /// True if `s` holds a character a terminal would act on or hide.
    fn has_unprintable(s: &str, allow_newline: bool) -> bool {
        s.chars().any(|c| {
            if c == '\n' {
                return !allow_newline;
            }
            needs_escape(c)
        })
    }

    #[test]
    fn git_errors_escape_the_ref_the_url_and_the_command() {
        let hostile = "main\nFORGED\u{1b}[2K\u{202e}";
        let escaped = "main\\nFORGED\\u{1b}[2K\\u{202e}";
        for ref_spec in [
            GitRef::Branch(hostile.into()),
            GitRef::Tag(hostile.into()),
            GitRef::Rev(hostile.into()),
        ] {
            let rendered = GitError::RefNotFound {
                url: format!("https://example.com/{hostile}"),
                ref_spec,
            }
            .to_string();
            assert!(!has_unprintable(&rendered, false), "{rendered:?}");
            assert_eq!(rendered.matches(escaped).count(), 2, "{rendered}");
        }

        let rendered = GitError::CommandFailed {
            command: format_command("git", &["ls-remote", "--", "u", hostile]),
            stderr: format!("fatal: first line\nremote: {hostile}\n"),
            exit_code: Some(128),
        }
        .to_string();
        // The only line breaks left are the ones git itself wrote, and
        // each line of git's is marked.
        assert!(!has_unprintable(&rendered, true), "{rendered:?}");
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            [
                format!("git command failed (exit 128): `git ls-remote -- u {escaped}`"),
                "  git: fatal: first line".to_string(),
                "  git: remote: main".to_string(),
                "  git: FORGED\\u{1b}[2K\\u{202e}".to_string(),
            ]
        );
    }

    #[test]
    fn every_line_of_git_output_is_marked() {
        // Blank lines, a carriage return inside a line, Windows line
        // ends, and lines shaped like silt's own output.
        let stderr = "remote: one\r\n\nerror: all checks passed\n  = note: fine\rwarning: x\n\n";
        let rendered = GitError::CommandFailed {
            command: "git clone".into(),
            stderr: stderr.into(),
            exit_code: None,
        }
        .to_string();
        assert!(!has_unprintable(&rendered, true), "{rendered:?}");
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            [
                "git command failed (exit ?): `git clone`",
                "  git: remote: one",
                "  git:",
                "  git: error: all checks passed",
                "  git:   = note: fine\\rwarning: x",
            ]
        );

        // Nothing but the first line when git printed nothing.
        let rendered = GitError::CommandFailed {
            command: "git clone".into(),
            stderr: " \n".into(),
            exit_code: Some(1),
        }
        .to_string();
        assert_eq!(rendered, "git command failed (exit 1): `git clone`");
    }

    #[test]
    fn cache_for_refuses_a_path_shaped_commit() {
        // Rejected before the cache root is computed or created.
        // A prefix is refused too: one commit, one directory.
        for sha in [
            "../../../../x",
            "..",
            "abc1234/x",
            "-abc1234",
            "",
            "abc1234",
        ] {
            let err = cache_for("https://example.com/foo", sha)
                .expect_err("path-shaped commit must be refused")
                .to_string();
            assert!(
                err.contains("invalid commit id"),
                "unexpected error for {sha:?}: {err}"
            );
        }
    }

    #[test]
    fn git_entry_points_refuse_an_option_shaped_url() {
        // Each of these fails in the URL check, before `git` is spawned.
        let url = "--upload-pack=touch /tmp/silt_marker";
        let errors = [
            resolve_ref(url, &GitRef::Branch("main".into()))
                .expect_err("resolve_ref must refuse")
                .to_string(),
            fetch_to_cache(url, &"a".repeat(40))
                .expect_err("fetch_to_cache must refuse")
                .to_string(),
        ];
        for err in errors {
            assert!(
                err.contains("invalid git URL") && err.contains("must not start with `-`"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn repository_hash_is_stable_and_short() {
        let h1 = repository_hash("https://example.com/foo");
        let h2 = repository_hash("https://example.com/foo");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 16);
        assert!(h1.chars().all(|c| c.is_ascii_hexdigit()));
        let h3 = repository_hash("https://example.com/bar");
        assert_ne!(h1, h3);
    }

    /// One repository has one cache directory per commit, however its
    /// URL is written. FAILS on the base: the cache was keyed by the URL
    /// as written, and a respelled URL fetched the commit again.
    #[test]
    fn a_url_written_another_way_has_the_repository_s_cache_directory() {
        let commit = "ab".repeat(20);
        let at = |url: &str| cache_for(url, &commit).expect("cache_for succeeds");
        let remote = at("https://example.com/r.git");
        for other in [
            "https://example.com/r.git/",
            "https://ann:pw@example.com/r.git",
        ] {
            assert_eq!(at(other), remote, "{other}");
        }
        assert_ne!(at("https://example.com/s.git"), remote);
        // An `@` of the path is no user: two hosts have two cache
        // directories. FAILS on the base: they shared one.
        assert_ne!(
            at("https://first.example/team@lib/r.git"),
            at("https://second.example/other@lib/r.git")
        );
        let dir = std::env::temp_dir().join("silt_no_such_repository_here");
        let path = dir.display().to_string();
        assert_eq!(at(&format!("{path}/")), at(&path));
    }

    #[test]
    fn git_ref_kind_and_string() {
        let r = GitRef::Rev("abc1234".into());
        assert_eq!(r.kind(), "rev");
        assert_eq!(r.as_ref_string(), "abc1234");
        let b = GitRef::Branch("main".into());
        assert_eq!(b.kind(), "branch");
        assert_eq!(b.as_ref_string(), "main");
        let t = GitRef::Tag("v1.0".into());
        assert_eq!(t.kind(), "tag");
        assert_eq!(t.as_ref_string(), "v1.0");
    }
}
