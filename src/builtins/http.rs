//! The `http.*` builtin functions.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use super::http_error::REDIRECTS_MAX;
use super::typed;
use super::typed::builtins;
use super::typed::{Arg, Bytes, Map, TcpListener, unsound};
use crate::runtime::handle::{Taken, TaskHandle, TcpListenerHandle, TcpStreamHandle};
use crate::runtime::sync::{Arm, Cell, Fired, Wait, Wake};
use crate::typeinfo::{BuiltinVariant, bv, ty};
use crate::url::Url;
use crate::value::Value;
use crate::vm::{Leave, Limit, Step, Vm, VmError};
use parking_lot::Mutex;

// ── HTTP dispatch ───────────────────────────────────────────────────

fn make_http_response(status: u16, headers: crate::value::Map, body: Vec<u8>) -> Value {
    Value::builtin_record(
        ty::RESPONSE,
        [
            ("status", Value::Int(status as i64)),
            ("body", Value::Bytes(Arc::new(body))),
            ("headers", Value::Map(headers)),
        ],
    )
}

fn make_http_request_value(
    method: BuiltinVariant,
    url: Url,
    headers: crate::value::Map,
    body: Vec<u8>,
    peer: &str,
) -> Value {
    Value::builtin_record(
        ty::REQUEST,
        [
            ("method", Value::variant(method, [])),
            ("url", Value::Url(Arc::new(url))),
            ("headers", Value::Map(headers)),
            ("body", Value::Bytes(Arc::new(body))),
            ("peer", Value::string(peer)),
        ],
    )
}

fn extract_http_response(val: &Value) -> Result<(u16, &[u8], &crate::value::Record), VmError> {
    // (What is no `Response` is no value the handler's type has.)
    let fields = match val {
        Value::Record(record) if record.type_id() == ty::RESPONSE => record,
        _ => return Err(unsound("http.serve", "handler")),
    };
    let (Some(given), Some(body)) = (
        fields.get("status").and_then(i64::take),
        fields.get("body").and_then(Bytes::take),
    ) else {
        return Err(unsound("http.serve", "handler"));
    };
    // A status is one of RFC 9110's, 100 to 599, and the one of a
    // response is final: 1xx only announces a response, and a client
    // that got one would wait for the response itself.
    let status = match u16::try_from(given) {
        Ok(status) if (200..=599).contains(&status) => status,
        _ => {
            return Err(VmError::new(format!(
                "Response.status out of range: {given} is not the status of a response (200..=599)"
            )));
        }
    };
    Ok((status, body, fields))
}

/// The body of `response` as the program gets it: the bytes that
/// arrived, unpacked if `packed` (the response says `Content-Encoding:
/// gzip`). `None` for a body of more than `limit` bytes: no more than
/// `limit + 1` bytes of it are read (of a packed body, unpacked).
fn body_within(
    response: &mut ureq::http::Response<ureq::Body>,
    packed: bool,
    limit: usize,
) -> Result<Option<Vec<u8>>, ureq::Error> {
    use std::io::Read;
    // The library's own limit counts the bytes on the wire and is not
    // set (`as_reader` has none): this one counts what the program
    // gets, and is the only one.
    let most = u64::try_from(limit).map_or(u64::MAX, |limit| limit.saturating_add(1));
    let mut body = Vec::new();
    let reader = response.body_mut().as_reader();
    match packed {
        true => Unpacked::new(Wire(reader))
            .take(most)
            .read_to_end(&mut body)?,
        false => reader.take(most).read_to_end(&mut body)?,
    };
    Ok((body.len() <= limit).then_some(body))
}

/// The unpacker of a gzip body over the reader of the transport
/// library ([`Wire`]). A failure of that reader (the connection, a
/// time) is given as it is, as for a body that is not packed; any other
/// is the unpacker's, an [`Unpacking`].
struct Unpacked<R> {
    gz: flate2::read::MultiGzDecoder<Wire<R>>,
    /// The header of the first gzip member has been read.
    begun: bool,
}

impl<R: std::io::Read> Unpacked<R> {
    fn new(wire: Wire<R>) -> Unpacked<R> {
        Unpacked {
            gz: flate2::read::MultiGzDecoder::new(wire),
            begun: false,
        }
    }
}

impl<R: std::io::Read> std::io::Read for Unpacked<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let read = self.gz.read(buf);
        // (The decoder has no header while it reads one: after the
        // first member, the header of a next one.)
        let after = self.begun && self.gz.header().is_none();
        self.begun |= self.gz.header().is_some();
        read.map_err(|e| {
            let kind = e.kind();
            let own = |error| std::io::Error::other(Unpacking { error, after });
            match e.into_inner().map(|inner| inner.downcast::<FromWire>()) {
                Some(Ok(from_wire)) => from_wire.0,
                Some(Err(inner)) => own(std::io::Error::new(kind, inner)),
                None => own(kind.into()),
            }
        })
    }
}

/// The reader of the transport library under the unpacker. Each of its
/// failures is marked ([`FromWire`]), so that it is told apart from the
/// unpacker's own, whatever its kind: a body cut short by the
/// connection and packed bytes that stop short are both
/// `UnexpectedEof`.
struct Wire<R>(R);

impl<R: std::io::Read> std::io::Read for Wire<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0
            .read(buf)
            .map_err(|e| std::io::Error::new(e.kind(), FromWire(e)))
    }
}

/// A failure of the reader under the unpacker ([`Wire`]).
#[derive(Debug)]
struct FromWire(std::io::Error);

impl std::fmt::Display for FromWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for FromWire {}

/// A failure of the packed bytes of a body: they do not unpack, or
/// they stop short in a body that is all there, or (`after`) the bytes
/// after a whole gzip member are no gzip.
#[derive(Debug)]
struct Unpacking {
    error: std::io::Error,
    after: bool,
}

impl std::fmt::Display for Unpacking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.after {
            true => write!(
                f,
                "gzip decompression failed: the bytes after the gzip body are not gzip"
            ),
            false => write!(f, "gzip decompression failed: {}", self.error),
        }
    }
}

impl std::error::Error for Unpacking {}

/// The headers `headers`, of a request or a response, as the map a
/// program gets: the values of a header that came more than once are
/// joined with ", ", in the order they came, as HTTP lets a list be
/// written in one header; those of `Set-Cookie` with a line end.
fn header_map(headers: impl IntoIterator<Item = (String, String)>) -> crate::value::Map {
    use std::collections::btree_map::Entry;
    let mut joined: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in headers {
        match joined.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(value);
            }
            Entry::Occupied(mut entry) => {
                // Set-Cookie is the one header whose values cannot be
                // one list (a cookie's date has a comma in it, RFC 9110
                // 5.3): they are joined by a line end instead.
                let between = match entry.key().eq_ignore_ascii_case("set-cookie") {
                    true => "\n",
                    false => ", ",
                };
                let joined = entry.get_mut();
                joined.push_str(between);
                joined.push_str(&value);
            }
        }
    }
    (joined.into_iter())
        .map(|(name, value)| (Value::string(name), Value::string(value)))
        .collect()
}

/// The `Response` of a response of the transport library, or `None`
/// if its body is larger than a body may be ([`wire::BODY_MAX`]).
/// `head` says that the request was `HEAD`.
pub(crate) fn ureq_response_to_value(
    mut response: ureq::http::Response<ureq::Body>,
    head: bool,
) -> Result<Option<Value>, ureq::Error> {
    let status = response.status().as_u16();
    // The names are in lower case, as the names of a request's
    // headers are (`http::HeaderName` holds them so); a value is text,
    // a byte that is no UTF-8 in it U+FFFD, as of a request's header.
    let headers: Vec<(String, String)> = (response.headers().iter())
        .map(|(name, value)| {
            let value = String::from_utf8_lossy(value.as_bytes());
            (name.as_str().to_string(), value.into_owned())
        })
        .collect();
    // A body is unpacked when its coding, all `Content-Encoding` headers
    // joined, is `gzip`, written exactly so (`gzip, gzip` sent as one
    // header or as two is handed over as it came). The program then
    // gets the content: `content-encoding` and `content-length`, which
    // describe the packed bytes, are not among its headers.
    let codings: Vec<&str> = (headers.iter())
        .filter(|(name, _)| name == "content-encoding")
        .map(|(_, value)| value.as_str())
        .collect();
    let packed = codings == ["gzip"];
    let headers = header_map(headers.into_iter().filter(|(name, _)| {
        !(packed && matches!(name.as_str(), "content-encoding" | "content-length"))
    }));
    // An answer to `HEAD`, and one whose status says so, has no body,
    // whatever its headers say of one (they describe what a `GET`
    // would get): nothing is read, and so nothing is unpacked that is
    // not there.
    let body = match head || !wire::has_body(status) {
        true => Some(Vec::new()),
        false => body_within(&mut response, packed, wire::BODY_MAX)?,
    };
    Ok(body.map(|body| make_http_response(status, headers, body)))
}

/// Scrub URL userinfo (`user:password@`) from an error message.
///
/// `ureq::Error`'s Display impl can include the request URL, and if
/// the caller embedded credentials in the URL (`https://user:tok@h`),
/// those credentials leak into the `Err` string that's handed back
/// to the silt program (F12). Replace with `***` whatever stands after a
/// `//`, of any scheme or of none (`ftp://u:p@h`, `htp://u:p@h`,
/// `//u:p@h`), up to the LAST `@` of that URL (it ends at a space, a tab
/// or a line feed): what the client sends as the user and password is
/// all before the last `@` of the authority, and a password with a raw
/// `/`, `?` or `#` in it ends the authority there, so its rest, and the
/// `@` after it, are in what reads as the path or the query
/// (`http://user:1234/ss@host/`). Such a password cannot be told from an
/// `@` in a path by its shape, so the text before any `@` of a URL is
/// hidden (`https://h/users/@me` is shown `https://***@me`): what is
/// hidden may be more than a password, never less. `scheme://@host`
/// stays as it is. One pass over the text. (A `url.Url` is shown with
/// exactly its user and password hidden: its `Display`. The client
/// sends no user or password in the URL it hands the library, so this
/// is a guard.)
pub fn redact_http_url_userinfo(msg: &str) -> String {
    redact_counting(msg, &mut 0)
}

/// [`redact_http_url_userinfo`], adding to `looked` the bytes it looked
/// at (what a test asks: no more than a few times the text's length).
fn redact_counting(msg: &str, looked: &mut usize) -> String {
    crate::text::hide_url_userinfo_counting(msg, looked)
}

/// The error of an `http` function whose operation has no value of
/// its own: `Timeout` when its deadline passed, `Other` with
/// the reason when it could not run or panicked.
fn http_timeout_err(failure: crate::vm::IoFailure<'_>) -> Value {
    use crate::vm::IoFailure;
    let error = match failure {
        IoFailure::Timeout(_) => Value::variant(bv::HTTP_TIMEOUT, []),
        IoFailure::Panicked(why) | IoFailure::Refused(why) => {
            Value::variant(bv::HTTP_OTHER, [Value::string(why)])
        }
    };
    Value::variant(bv::ERR, [error])
}

/// The `HttpError` of a failure of the transport library, for a
/// request to `url` (as a message shows it).
///
/// The library says what kind of failure it is (the variants of
/// `ureq::Error`, and for one of the socket the kind of the
/// `io::Error`), and that alone decides the variant: no text of a
/// message is looked at. The message is what the variant carries.
///
/// (A URL is a `url.Url`, read and checked before the library sees it:
/// [`do_http_request_on`] refuses one of another scheme as
/// `InvalidUrl`.)
/// - No connection was made (refused, no route, no such host):
///   `Connect(why)`.
/// - One of the request's times passed: `Timeout`.
/// - The other end went away before the response was complete, head
///   or body, packed or not: `ClosedEarly`.
/// - What the server sent is no HTTP (a status line that is none, a
///   chunk length that is no number, a head that is too large, a body
///   that is all there and does not unpack): `InvalidResponse(why)`. The library
///   keeps the kinds of these to itself (`Protocol` holds a type it
///   does not export); the few of them that are about the request and
///   not the response (two `host` headers, a `host` or `authorization`
///   that is no ASCII text) are refused before the request is sent
///   ([`request_hops`]), as `Other`.
/// - TLS: `Tls(why)`. A failed handshake reaches silt as a failure of
///   the socket with invalid data, around an error of the TLS library;
///   on an `https` URL that is `Tls`.
/// - Too many redirects: `TooManyRedirects` (the client follows them
///   itself, [`do_http_request_on`]).
/// - Anything else is `Other(why)`: a header name or value of the
///   program's that is none, any failure of the socket not named above.
fn http_error(error: &ureq::Error, url: &str) -> Value {
    use std::io::ErrorKind;
    use ureq::Error;

    // (Without the library's name of the kind, `io: `, `protocol: `,
    // which the variant says; a TLS reason in the program's words.)
    let text = match error {
        Error::Io(io) => io.to_string(),
        Error::Protocol(protocol) => protocol.to_string(),
        Error::Http(http) => http.to_string(),
        Error::Rustls(tls) => tls.to_string(),
        Error::Other(other) => other.to_string(),
        _ => error.to_string(),
    };
    let why = || vec![Value::string(redact_http_url_userinfo(&text))];
    let tls = || {
        let reason = super::common::tls_reason(&text, "the server");
        Value::variant(
            bv::HTTP_TLS,
            [Value::string(redact_http_url_userinfo(&reason))],
        )
    };
    let https = url
        .get(.."https://".len())
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"));
    let unpacking = match error {
        Error::Io(io) => io.get_ref().and_then(|e| e.downcast_ref::<Unpacking>()),
        _ => None,
    };
    if let Some(unpacking) = unpacking {
        let why = redact_http_url_userinfo(&unpacking.to_string());
        return Value::variant(bv::HTTP_INVALID_RESPONSE, [Value::string(why)]);
    }
    match error {
        Error::Timeout(_) => Value::variant(bv::HTTP_TIMEOUT, []),
        // The name of the host was not found ([`Resolving`]).
        Error::Io(io) if io.get_ref().is_some_and(|e| e.is::<NoSuchHost>()) => {
            Value::variant(bv::HTTP_CONNECT, why())
        }
        Error::Io(io) => match io.kind() {
            ErrorKind::TimedOut | ErrorKind::WouldBlock => Value::variant(bv::HTTP_TIMEOUT, []),
            ErrorKind::ConnectionRefused
            | ErrorKind::AddrNotAvailable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkDown => Value::variant(bv::HTTP_CONNECT, why()),
            ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::NotConnected => Value::variant(bv::HTTP_CLOSED_EARLY, []),
            ErrorKind::InvalidData if https => tls(),
            _ => Value::variant(bv::HTTP_OTHER, why()),
        },
        Error::HostNotFound | Error::ConnectionFailed | Error::ConnectProxyFailed(_) => {
            Value::variant(bv::HTTP_CONNECT, why())
        }
        Error::Protocol(_) | Error::LargeResponseHeader(..) => {
            Value::variant(bv::HTTP_INVALID_RESPONSE, why())
        }
        Error::Tls(_) | Error::Rustls(_) | Error::Pem(_) | Error::TlsRequired => tls(),
        Error::TooManyRedirects => Value::variant(bv::HTTP_TOO_MANY_REDIRECTS, []),
        // (A status is no failure: silt asks the library for it as a
        // response, and the library's error for one is never made.)
        _ => Value::variant(bv::HTTP_OTHER, why()),
    }
}

/// What a request of the transport library came to, as the value of
/// `http.get` and `http.request`: `Ok(Response)`, or `Err(HttpError)`
/// for a failure of the request or of the read of the body
/// ([`http_error`]), and for a body that is larger than a body may be:
/// `InvalidResponse`, as for a head that is too large. `head` says
/// that the request was `HEAD`.
fn finish_http_response(
    result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    url: &str,
    head: bool,
) -> Value {
    match result.and_then(|response| ureq_response_to_value(response, head)) {
        Ok(Some(response)) => Value::variant(bv::OK, [response]),
        Ok(None) => {
            let why = format!("the body is larger than {} bytes", wire::BODY_MAX);
            let error = Value::variant(bv::HTTP_INVALID_RESPONSE, [Value::string(why)]);
            Value::variant(bv::ERR, [error])
        }
        Err(error) => Value::variant(bv::ERR, [http_error(&error, url)]),
    }
}

/// The one client of the program: every `http.get`, `http.request` and
/// `http.request_once` goes through it, so that a connection to a server
/// that is kept after a response (keep-alive) serves the next request to
/// that server. An idle connection is kept for 15 s, at most 3 to one
/// server and 10 in all (ureq's pool). Security: conservative default
/// timeouts so a slow/unreachable peer cannot hang the underlying OS
/// socket indefinitely (HIGH-3). These apply even if the silt task's
/// SILT_IO_TIMEOUT unblocks the VM task, so we don't leak real file
/// descriptors.
fn client() -> &'static ureq::Agent {
    static CLIENT: std::sync::LazyLock<ureq::Agent> = std::sync::LazyLock::new(|| {
        client_with_times(Duration::from_secs(10), Duration::from_secs(60))
    });
    &CLIENT
}

/// The proxies that the environment names for the client, read once, at
/// the first request ([`Proxies::of`]).
fn proxies() -> &'static Proxies {
    static PROXIES: std::sync::LazyLock<Proxies> =
        std::sync::LazyLock::new(|| Proxies::of(|name| std::env::var(name).ok()));
    &PROXIES
}

/// The proxy of each scheme, and the hosts that are reached without
/// one, as curl and Go read them from the environment.
#[derive(Debug, Default)]
struct Proxies {
    http: Option<Picked>,
    https: Option<Picked>,
    direct: Vec<Direct>,
}

/// The proxy of a scheme, as its variable names it.
#[derive(Debug)]
enum Picked {
    Proxy(ureq::Proxy),
    /// What this variable holds is no proxy that the client can go
    /// through, and why ([`SOCKS`], [`NO_PROXY_URL`]): a request that
    /// would go through it is refused, not sent without it.
    Refused(&'static str, &'static str),
}

/// A SOCKS proxy (`socks5://`, `socks4://`, `socks://`): the client
/// speaks no SOCKS.
const SOCKS: &str = "a socks proxy is not supported";

/// No URL of a proxy. (What is wrong with it is not said: the text of
/// it, and so of a fault in it, may be a part of the password.)
const NO_PROXY_URL: &str = "its value is not the URL of a proxy, such as `http://user:password@proxy.example:3128` (a port is a number from 1 to 65535; in a user or password write %40 for `@`, %25 for `%`, %2F for `/`, %3F for `?`, %23 for `#`)";

impl Picked {
    /// The proxy that the variable `name` names with `value`: a URL,
    /// or one without its scheme, which is then `http`, as curl reads
    /// it. It is read by the program's own reader of URLs, and handed to
    /// the client in its normal form: the client alone would take a port
    /// that is no number, or too large, for no port, and send the proxy's
    /// password to port 80.
    fn of(name: &'static str, value: &str) -> Picked {
        let value = match value.contains("://") {
            true => value.to_string(),
            false => format!("http://{value}"),
        };
        let proxy = crate::url::parse(&value)
            .ok()
            .and_then(|url| ureq::Proxy::new(url.as_str()).ok());
        match proxy {
            None => Picked::Refused(name, NO_PROXY_URL),
            Some(proxy) => match proxy.protocol() {
                ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https => Picked::Proxy(proxy),
                _ => Picked::Refused(name, SOCKS),
            },
        }
    }
}

/// An entry of `NO_PROXY`: the hosts it names.
#[derive(Debug, PartialEq)]
enum Direct {
    /// `*`: every host.
    All,
    /// `localhost`, `127.0.0.1`: that host.
    Host(String),
    /// `.example.com` or `*.example.com`: the hosts that end so.
    Ending(String),
    /// `10.` or `10.*`: the hosts that begin so.
    Beginning(String),
}

impl Proxies {
    /// The proxies that the variables `var` gives name. A URL of
    /// `http` goes through the first of `http_proxy`, `HTTP_PROXY`,
    /// `all_proxy` and `ALL_PROXY` that holds a proxy's URL, one of
    /// `https` through the first of `https_proxy`, `HTTPS_PROXY`,
    /// `all_proxy` and `ALL_PROXY`: `ALL_PROXY` is for a scheme whose
    /// own is not set. A variable that is empty is not set; one that holds
    /// no proxy's URL, or names a SOCKS proxy, is taken, and refuses the
    /// requests it would carry ([`Picked::of`]). `no_proxy` (or
    /// `NO_PROXY`) lists the hosts, separated by commas, that are reached
    /// without a proxy.
    fn of(var: impl Fn(&str) -> Option<String>) -> Proxies {
        let set = |name: &str| var(name).filter(|value| !value.trim().is_empty());
        let first = |names: &[&'static str]| {
            (names.iter()).find_map(|name| Some(Picked::of(name, set(name)?.trim())))
        };
        let direct = set("no_proxy").or_else(|| set("NO_PROXY"));
        let direct = direct.unwrap_or_default();
        let direct = direct
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty());
        let direct = direct.map(|entry| {
            let entry = entry.to_ascii_lowercase();
            // An IPv6 address may be written in brackets, as in a URL.
            let entry = match entry.strip_prefix('[').and_then(|e| e.strip_suffix(']')) {
                Some(address) => address.to_string(),
                None => entry,
            };
            if entry == "*" {
                Direct::All
            } else if let Some(ending) = entry.strip_prefix('*') {
                Direct::Ending(ending.to_string())
            } else if entry.starts_with('.') {
                Direct::Ending(entry)
            } else if let Some(beginning) = entry.strip_suffix('*') {
                Direct::Beginning(beginning.to_string())
            } else if entry.ends_with('.') {
                Direct::Beginning(entry)
            } else {
                Direct::Host(entry)
            }
        });
        Proxies {
            http: first(&["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"]),
            https: first(&["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"]),
            direct: direct.collect(),
        }
    }

    /// The proxy that a request to `url` goes through, if any; `Err`,
    /// with the variable and the reason, where that is none the client can
    /// go through.
    fn of_url(&self, url: &Url) -> Result<Option<&ureq::Proxy>, String> {
        let picked = match url.scheme() {
            "http" => self.http.as_ref(),
            "https" => self.https.as_ref(),
            _ => None,
        };
        let Some(picked) = picked else {
            return Ok(None);
        };
        let host = url.host().to_ascii_lowercase();
        let host = host.trim_start_matches('[').trim_end_matches(']');
        let direct = self.direct.iter().any(|entry| match entry {
            Direct::All => true,
            Direct::Host(named) => named == host,
            Direct::Ending(ending) => host.ends_with(ending.as_str()),
            Direct::Beginning(beginning) => host.starts_with(beginning.as_str()),
        });
        match (direct, picked) {
            (true, _) => Ok(None),
            (false, Picked::Proxy(proxy)) => Ok(Some(proxy)),
            (false, Picked::Refused(name, why)) => Err(format!("{name}: {why}")),
        }
    }
}

/// The failure of a request whose proxy is refused (`why`,
/// [`Proxies::of_url`]).
fn proxy_refused(why: String) -> Value {
    Value::variant(
        bv::ERR,
        [Value::variant(bv::HTTP_CONNECT, [Value::string(why)])],
    )
}

/// One call of `http.get`, `http.request` or `http.request_once`: whether
/// it was stopped ([`Call::stop`]), and the attempt it makes now. The
/// call is the one of the thread it runs on ([`in_call`]): the
/// connector and the connections of the client, which ureq calls on that
/// thread, find it there.
#[derive(Default)]
struct Call {
    stopped: AtomicBool,
    now: Mutex<Attempt>,
}

/// One request of a call on the wire: each redirect it follows is one,
/// and so is a request sent again after a kept connection the server had
/// closed ([`send_once`]).
#[derive(Default)]
struct Attempt {
    /// Its number, one of its own in the process (0: none begun).
    id: u64,
    /// The connection it is sent on, once it has one.
    line: Option<Arc<Line>>,
    /// That connection served a request before: it was kept.
    reused: bool,
    /// A byte of the response has come.
    answered: bool,
}

/// The numbers of the attempts ([`Attempt::id`]).
static ATTEMPTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The socket of a connection of the client, as a stop shuts it
/// ([`Shutter`]), and the attempt that uses the connection: a stop of
/// a call shuts only a connection that its own attempt uses, never one
/// that went back to the client and serves another call.
///
/// [`Shutter`]: crate::runtime::handle::Shutter
#[derive(Default)]
struct Line {
    shutter: crate::runtime::handle::Shutter,
    user: Mutex<u64>,
}

thread_local! {
    /// The call that runs on this thread ([`in_call`]).
    static CALL: std::cell::RefCell<Option<Arc<Call>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `run` as the call `call` of this thread, and lets go of the
/// call's connection after it: a stop that comes later ends nothing.
fn in_call<T>(call: &Arc<Call>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<Call>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let before = self.0.take();
            if let Some(call) = CALL.with(|now| now.replace(before)) {
                call.now.lock().line = None;
            }
        }
    }
    let _restore = Restore(CALL.with(|now| now.replace(Some(call.clone()))));
    run()
}

/// Does `act` with the call of this thread, if there is one (a test may
/// use a client of its own without one).
fn with_call<T>(act: impl FnOnce(&Call) -> T) -> Option<T> {
    CALL.with(|now| now.borrow().as_deref().map(act))
}

impl Call {
    /// A new attempt begins: it has no connection yet.
    fn begin(&self) {
        let id = ATTEMPTS.fetch_add(1, Ordering::Relaxed);
        *self.now.lock() = Attempt {
            id,
            ..Attempt::default()
        };
    }

    /// The present attempt uses the connection `line`, which `served`
    /// (the attempt it served last, 0 for none). `NotConnected` if the
    /// call was stopped: the connection is shut then.
    fn enlist(&self, line: &Arc<Line>, served: &mut u64) -> std::io::Result<()> {
        let mut now = self.now.lock();
        if now.id == *served {
            return Ok(());
        }
        now.reused = *served != 0;
        now.answered = false;
        *served = now.id;
        *line.user.lock() = now.id;
        now.line = Some(line.clone());
        if self.stopped.load(Ordering::SeqCst) {
            line.shutter.shut();
            return Err(std::io::ErrorKind::NotConnected.into());
        }
        Ok(())
    }

    /// Whether the present attempt went out on a kept connection that
    /// ended before a byte of the response came: the server had closed
    /// it while it was idle, and the request may be sent again.
    fn met_a_closed_connection(&self) -> bool {
        let now = self.now.lock();
        now.reused && !now.answered && !self.stopped.load(Ordering::SeqCst)
    }

    /// What ends this call when nobody waits for it any more
    /// (`Leave::Closes`): the connection its attempt uses is shut, which
    /// ends a read, a write or a TLS handshake at once, and so is the
    /// socket of its connect; no connect, request or redirect begins after
    /// it. `false` while a connect is under way: whether a shutdown ends
    /// it depends on the system (Linux: it does), and the operation counts
    /// among those that cannot be interrupted until the connect has
    /// returned (at once, on Linux).
    fn stop(self: &Arc<Self>) -> impl FnOnce() -> bool + Send + 'static {
        let call = self.clone();
        move || {
            call.stopped.store(true, Ordering::SeqCst);
            let now = call.now.lock();
            let Some(line) = &now.line else {
                return true;
            };
            let user = line.user.lock();
            let ended = !line.shutter.is_connecting();
            if *user == now.id {
                line.shutter.shut();
            }
            ended
        }
    }
}

/// The TCP connector of the http client: in place of ureq's, it makes the
/// connection with `tcp::connect_shuttered`, so that a request given up
/// while its connect waits is ended there, and hands ureq the connected
/// socket ([`Connected`]). What it does besides is what ureq's (3.5)
/// does: each resolved address in turn with its share of the connect's
/// time ([`connect_each`]), `TCP_NODELAY` as configured. The new
/// connection is the one of the attempt of the thread's call ([`Call`]).
#[derive(Debug)]
struct Connecting;

impl<In: ureq::unversioned::transport::Transport> ureq::unversioned::transport::Connector<In>
    for Connecting
{
    type Out = ureq::unversioned::transport::Either<In, Connected>;

    fn connect(
        &self,
        details: &ureq::unversioned::transport::ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        use ureq::unversioned::transport::Either;
        // A connection made before (a proxy's) is used as it is.
        if chained.is_some() {
            return Ok(chained.map(Either::A));
        }
        let line = Arc::new(Line::default());
        let mut served = 0;
        // (A connect that would begin after the stop does not begin.)
        with_call(|call| call.enlist(&line, &mut served)).transpose()?;
        let stream = connect_each(&details.addrs, details.timeout, |addr, time| {
            super::tcp::connect_shuttered_to(addr, &line.shutter, time)
        })?;
        if details.config.no_delay() {
            stream.set_nodelay(true)?;
        }
        let config = details.config;
        let transport = Connected {
            stream: Arc::new(stream),
            buffers: ureq::unversioned::transport::LazyBuffers::new(
                config.input_buffer_size(),
                config.output_buffer_size(),
            ),
            timeout_read: None,
            timeout_write: None,
            line,
            served,
        };
        Ok(Some(Either::B(transport)))
    }
}

/// The resolved addresses `addrs` tried in turn with `connect`, as
/// ureq's TCP connector tries them: each has a share of the connect's
/// time `timeout`, the first half as much again as the next (with two
/// addresses and 10 s, 6.7 s and 3.3 s; one address has all of it; no
/// share is under 10 ms; after an address that refused, the next has
/// the same share). The next address is tried after a connect
/// that ran out of its share while the connect's time is not over, and
/// after a failure that concerns only that address
/// ([`only_this_address`]); any other failure ends the connect. When
/// every address failed, the last failure is the connect's.
fn connect_each<T>(
    addrs: &[std::net::SocketAddr],
    timeout: ureq::unversioned::transport::NextTimeout,
    mut connect: impl FnMut(std::net::SocketAddr, Option<Duration>) -> std::io::Result<T>,
) -> Result<T, ureq::Error> {
    const LEAST: Duration = Duration::from_millis(10);
    let started = std::time::Instant::now();
    let total_weight = 2.0 * (1.0 - 0.5_f64.powi(addrs.len() as i32));
    let mut weight = 1.0_f64;
    let mut last = None;
    for addr in addrs {
        let share = timeout.not_zero().map(|t| {
            let secs = t.as_secs_f64() * weight / total_weight;
            Duration::from_millis((secs * 1000.0) as u64).max(LEAST)
        });
        match connect(*addr, share) {
            Ok(connected) => return Ok(connected),
            Err(e) if only_this_address(&e) => {
                last = Some(ureq::Error::Io(e));
                continue;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                if started.elapsed() > *timeout.after {
                    return Err(ureq::Error::Timeout(timeout.reason));
                }
                last = Some(ureq::Error::Timeout(ureq::Timeout::Connect));
            }
            Err(e) => return Err(ureq::Error::Io(e)),
        }
        weight /= 2.0;
    }
    Err(last.unwrap_or_else(|| {
        ureq::Error::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "Connection refused",
        ))
    }))
}

/// Whether a connect failed for a reason of the address tried only, so
/// that the next resolved address may still answer, as ureq decides it:
/// the address refused, or the system has no route to it (a host whose
/// first addresses are IPv6 where no IPv6 route is). On Windows, a VPN
/// or firewall that blocks an address family says `WSAEACCES`.
fn only_this_address(e: &std::io::Error) -> bool {
    #[cfg(windows)]
    if e.raw_os_error() == Some(10013) {
        return true;
    }
    matches!(
        e.kind(),
        std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::HostUnreachable
            | std::io::ErrorKind::NetworkUnreachable
            | std::io::ErrorKind::NetworkDown
            | std::io::ErrorKind::AddrNotAvailable
    )
}

/// The name lookup of the http client: its resolver's (ureq's, or a
/// test's), with a lookup that fails marked ([`NoSuchHost`]), so that
/// [`http_error`] makes it `Connect`, as `tcp.connect` does. The system
/// says such a failure in a kind of error that names nothing (on Linux
/// "failed to lookup address information"), and ureq hands it on as it
/// is.
#[derive(Debug)]
struct Resolving<R>(R);

impl<R: ureq::unversioned::resolver::Resolver> ureq::unversioned::resolver::Resolver
    for Resolving<R>
{
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        self.0.resolve(uri, config, timeout).map_err(|e| match e {
            ureq::Error::Io(e) => ureq::Error::Io(std::io::Error::new(e.kind(), NoSuchHost(e))),
            e => e,
        })
    }
}

/// A failure of the name lookup of the http client ([`Resolving`]): its
/// words are the system's.
#[derive(Debug)]
struct NoSuchHost(std::io::Error);

impl std::fmt::Display for NoSuchHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for NoSuchHost {}

/// A connection the http client made itself ([`Connecting`]), as ureq's
/// transport for TCP is: its buffers, the socket, and the read and write
/// timeouts it has (set only when they change). Besides, what a stop
/// shuts ([`Line`]) and the attempt it served last (0: none yet): each
/// read and write, and the check of a kept connection that a call takes
/// from the pool (`is_open`), enlists it in the attempt of the thread's call
/// ([`Call::enlist`]), which so knows the connection it uses and
/// whether that was kept.
struct Connected {
    stream: Arc<std::net::TcpStream>,
    buffers: ureq::unversioned::transport::LazyBuffers,
    timeout_read: Option<Duration>,
    timeout_write: Option<Duration>,
    line: Arc<Line>,
    served: u64,
}

impl std::fmt::Debug for Connected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connected")
            .field("peer", &self.stream.peer_addr().ok())
            .finish()
    }
}

/// The time of one read or write, or its end: an `Err` when none is left.
fn time_of(
    timeout: ureq::unversioned::transport::NextTimeout,
) -> Result<Option<std::time::Duration>, ureq::Error> {
    if timeout.after.is_zero() {
        return Err(ureq::Error::Timeout(timeout.reason));
    }
    Ok(timeout.not_zero().map(|t| *t))
}

/// Gives the socket the timeout `time` with `set`, unless it has it
/// (`had`), as ureq does. macOS may refuse a change of a timeout after
/// the peer closed with request data unread; the answer may still be
/// read, so the read or write says what happened, not the refusal.
fn set_timeout(
    had: &mut Option<Duration>,
    time: Option<Duration>,
    set: impl FnOnce(Option<Duration>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if *had == time {
        return Ok(());
    }
    match set(time) {
        Ok(()) => *had = time,
        Err(e) if cfg!(target_os = "macos") && e.kind() == std::io::ErrorKind::InvalidInput => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

/// An I/O error of the socket, with a timeout as ureq's timeout.
fn io_of(e: std::io::Error, timeout: &ureq::unversioned::transport::NextTimeout) -> ureq::Error {
    match e.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            ureq::Error::Timeout(timeout.reason)
        }
        _ => ureq::Error::Io(e),
    }
}

impl Connected {
    /// Enlists the connection in the attempt of the thread's call.
    fn enlist(&mut self) -> std::io::Result<()> {
        let (line, served) = (&self.line, &mut self.served);
        with_call(|call| call.enlist(line, served)).unwrap_or(Ok(()))
    }
}

impl ureq::unversioned::transport::Transport for Connected {
    fn buffers(&mut self) -> &mut dyn ureq::unversioned::transport::Buffers {
        &mut self.buffers
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<(), ureq::Error> {
        use std::io::Write;
        use ureq::unversioned::transport::Buffers;
        self.enlist()?;
        let timeout = timeout.for_write();
        let stream = &self.stream;
        set_timeout(&mut self.timeout_write, time_of(timeout)?, |t| {
            stream.set_write_timeout(t)
        })?;
        let output = &self.buffers.output()[..amount];
        (&*self.stream)
            .write_all(output)
            .map_err(|e| io_of(e, &timeout))
    }

    fn await_input(
        &mut self,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<bool, ureq::Error> {
        use std::io::Read;
        use ureq::unversioned::transport::Buffers;
        self.enlist()?;
        let timeout = timeout.for_read();
        let time = time_of(timeout)?;
        let stream = &self.stream;
        set_timeout(&mut self.timeout_read, time, |t| stream.set_read_timeout(t))?;
        let input = self.buffers.input_append_buf();
        let started = std::time::Instant::now();
        // A read a signal interrupted is read again within what is left
        // of its time (Linux does not restart it); without a time, the
        // interruption is the read's.
        let read = loop {
            match (&**stream).read(input) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    let Some(time) = time else {
                        break Err(e);
                    };
                    let left = time.saturating_sub(started.elapsed());
                    if left.is_zero() {
                        break Err(std::io::ErrorKind::TimedOut.into());
                    }
                    set_timeout(&mut self.timeout_read, Some(left), |t| {
                        stream.set_read_timeout(t)
                    })?;
                }
                read => break read,
            }
        };
        let read = read.map_err(|e| io_of(e, &timeout))?;
        self.buffers.input_appended(read);
        Ok(read > 0)
    }

    fn is_open(&mut self) -> bool {
        use std::io::Read;
        // ureq asks this of a kept connection when a call takes it from
        // the pool, on that call's thread: the call uses it from now on,
        // so that a stop of the call that used it before shuts nothing
        // of it. (A stopped call gets no connection.)
        if self.enlist().is_err() {
            return false;
        }
        // Nothing may wait to be read on a connection that is kept: a read
        // that would wait says it is open.
        if self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut byte = [0u8; 1];
        let open = matches!(
            (&*self.stream).read(&mut byte),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock
        );
        open && self.stream.set_nonblocking(false).is_ok()
    }
}

/// A client whose times to connect and in all are the given ones. Every
/// request says `user-agent: silt/<version>` and `accept-encoding:
/// gzip`, unless the program sets that header itself: ureq sends the
/// request's header then. Its connector is ureq's default (a CONNECT
/// proxy, TCP, TLS) with its own TCP connector ([`Connecting`]), and its
/// resolver ureq's, with a failed lookup marked ([`Resolving`]).
fn client_with_times(connect: Duration, global: Duration) -> ureq::Agent {
    client_resolving(
        connect,
        global,
        ureq::unversioned::resolver::DefaultResolver::default(),
    )
}

/// A client as [`client_with_times`] makes it, whose host names
/// `resolver` resolves.
fn client_resolving(
    connect: Duration,
    global: Duration,
    resolver: impl ureq::unversioned::resolver::Resolver,
) -> ureq::Agent {
    client_of(connect, global, resolver, ureq::tls::TlsConfig::builder())
}

/// A client as [`client_resolving`] makes it, whose TLS is `tls` on
/// [`tls_provider`](crate::builtins::tls_provider). On top
/// of its connections, which may be TLS, it notes when the answer begins
/// ([`Answering`]).
fn client_of(
    connect: Duration,
    global: Duration,
    resolver: impl ureq::unversioned::resolver::Resolver,
    tls: ureq::tls::TlsConfigBuilder,
) -> ureq::Agent {
    use ureq::unversioned::transport::{ConnectProxyConnector, Connector, RustlsConnector};
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(connect))
        .timeout_global(Some(global))
        .user_agent(format!("silt/{}", crate::VERSION))
        .accept_encoding("gzip")
        .tls_config(
            tls.unversioned_rustls_crypto_provider(crate::builtins::tls_provider())
                .build(),
        )
        // Each request names its own ([`Proxies`]).
        .proxy(None)
        .build();
    let connector =
        ().chain(ConnectProxyConnector::default())
            .chain(Connecting)
            .chain(RustlsConnector::default())
            .chain(Answering);
    ureq::Agent::with_parts(config, connector, Resolving(resolver))
}

/// The top of the connector of the http client: it hands up the
/// connection made below it (TCP, and TLS on it for `https`), noting in
/// the attempt of the thread's call when a byte of the answer comes
/// ([`Answered`]).
#[derive(Debug)]
struct Answering;

impl<In: ureq::unversioned::transport::Transport> ureq::unversioned::transport::Connector<In>
    for Answering
{
    type Out = Answered<In>;

    fn connect(
        &self,
        _details: &ureq::unversioned::transport::ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(Answered))
    }
}

/// A connection of the client as ureq reads the answer from it: what it
/// reads is the answer itself, above TLS. A byte of it that comes says
/// so in the attempt of the thread's call ([`Attempt::answered`]); the
/// records of TLS below it do not (a server that closes a kept
/// connection sends one, `close_notify`, and no answer).
#[derive(Debug)]
struct Answered<T>(T);

impl<T: ureq::unversioned::transport::Transport> ureq::unversioned::transport::Transport
    for Answered<T>
{
    fn buffers(&mut self) -> &mut dyn ureq::unversioned::transport::Buffers {
        self.0.buffers()
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<(), ureq::Error> {
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(
        &mut self,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> Result<bool, ureq::Error> {
        let came = self.0.await_input(timeout)?;
        if came {
            with_call(|call| call.now.lock().answered = true);
        }
        Ok(came)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

/// Test-only: an HTTP GET as `http.get` makes it, with a client of its
/// own.
#[cfg(test)]
fn do_http_get(url: &str) -> Value {
    do_http_request("GET", url, &[], &[])
}

/// Test-only: the Url of `text`, which is one.
#[cfg(test)]
fn url_of(text: &str) -> Url {
    crate::url::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"))
}

/// Test-only: a request as `http.request` makes it, with a client of
/// its own.
#[cfg(test)]
fn do_http_request(
    method_tag: &str,
    url: &str,
    body: &[u8],
    headers: &[(String, String)],
) -> Value {
    let agent = client_with_times(Duration::from_secs(10), Duration::from_secs(60));
    let call = Arc::new(Call::default());
    do_http_request_on(&agent, &call, method_tag, &url_of(url), body, headers, true)
}

/// Perform a synchronous HTTP request with the client `agent` as the
/// call `call`, and return a `Value`. It follows the redirects it gets
/// if `follow` (`http.get`, `http.request`); otherwise a redirect is
/// the response (`http.request_once`).
///
/// The request follows redirects itself, because ureq does not send a
/// body again: a 303 goes on as a GET without a body (a HEAD stays a
/// HEAD) and without the program's `content-type` header, and so does
/// a POST that gets a 301 or 302; any other request goes on with the
/// same method and body. As ureq does, a redirect drops the
/// `authorization`, `proxy-authorization` and `cookie` headers, and the
/// user and password of the URL, which are sent as `authorization`
/// (decoded, [`basic_of_url`]) where the program sets none, never in the
/// URL. A `content-length` header of the program's is not sent: the
/// body's own length is (an empty body of a method that takes none by
/// default has none).
///
/// A stop of `call` ([`Call::stop`], from another thread) ends the
/// request: a read or a write it waits in, a TLS handshake, the next
/// redirect. A connect under way runs on to its end (at most the connect
/// time of [`client`]), and the request ends after it.
fn do_http_request_on(
    agent: &ureq::Agent,
    call: &Arc<Call>,
    method_tag: &str,
    url: &Url,
    body: &[u8],
    headers: &[(String, String)],
    follow: bool,
) -> Value {
    in_call(call, || {
        request_hops(agent, call, method_tag, url, body, headers, follow)
    })
}

/// [`do_http_request_on`] in its call.
fn request_hops(
    agent: &ureq::Agent,
    call: &Call,
    method_tag: &str,
    url: &Url,
    body: &[u8],
    headers: &[(String, String)],
    follow: bool,
) -> Value {
    if !matches!(
        method_tag,
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
    ) {
        return invalid_url(format!("unknown method: {method_tag}"));
    }
    // A header's name is the same in any case: two keys that differ in
    // case alone (`User-Agent`, `user-agent`) are one header given twice,
    // which the program means one value of.
    // A name or a value that the transport cannot send is refused here,
    // before anything is sent, with the header's name (its own error has
    // none) and without the value, which may be a secret.
    let mut names = std::collections::HashSet::new();
    for (key, value) in headers {
        let name = key.to_ascii_lowercase();
        let why = if ureq::http::HeaderName::from_bytes(key.as_bytes()).is_err() {
            format!("{:?} is no name of a header", cut_short(key))
        } else if ureq::http::HeaderValue::from_str(value).is_err() {
            format!(
                "the value of the header {name} cannot be sent: \
                 a header holds printable ASCII characters, spaces and tabs"
            )
        } else if names.contains(&name) {
            format!("the header {name} is given twice")
        } else {
            names.insert(name);
            continue;
        };
        return Value::variant(
            bv::ERR,
            [Value::variant(bv::HTTP_OTHER, [Value::string(why)])],
        );
    }
    let mut method = method_tag;
    let mut url = url.clone();
    let mut body = body;
    // How the body goes and what becomes of the connection are the
    // client's to say: the body is sent whole, with its length.
    let framing = ["content-length", "transfer-encoding", "connection"];
    let mut headers: Vec<(&str, &str)> = headers
        .iter()
        .filter(|(key, _)| !framing.iter().any(|own| key.eq_ignore_ascii_case(own)))
        .map(|(key, val)| (key.as_str(), val.as_str()))
        .collect();
    for _ in 0..=REDIRECTS_MAX {
        // (A Url of another scheme is a valid URL, and no URL of http's.)
        if !matches!(url.scheme(), "http" | "https") {
            return invalid_url(url.to_string());
        }
        // The user and password of the URL, when the program set no
        // `authorization` itself.
        let own = headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("authorization"));
        let basic = match own {
            true => None,
            false => match basic_of_url(&url) {
                Ok(basic) => basic,
                Err(()) => return invalid_url(url.to_string()),
            },
        };
        let mut sent = headers.clone();
        if let Some(basic) = &basic {
            sent.push(("authorization", basic));
        }
        // Without its user and password, which are the authorization
        // above or none, and without its fragment, which is no server's.
        let sent_url = url.with_user("").with_password("").with_fragment("");
        if sent_url.as_str().len() > URL_MAX {
            return invalid_url(cut_short(&url.to_string()));
        }
        // (A proxy that is refused is not gone around: the program's
        // traffic would go where its environment says it must not.)
        let proxy = match proxies().of_url(&sent_url) {
            Ok(proxy) => proxy,
            Err(why) => return proxy_refused(why),
        };
        let result = send_once(agent, call, method, &sent_url, proxy, body, &sent);
        let shown = url.to_string();
        if !follow {
            return finish_http_response(result, &shown, method == "HEAD");
        }
        let Some((status, next)) = result.as_ref().ok().and_then(|r| redirect(r, &url)) else {
            return finish_http_response(result, &shown, method == "HEAD");
        };
        // A redirect gives one place to go: of two, which one it means
        // would be a guess (RFC 9110 10.2.2), as of two lengths. The same
        // place twice is one place, however it is written (`/ok`,
        // `http://host/ok`, `/%6Fk`): the locations are compared where
        // they lead.
        let two_places = |r: &ureq::http::Response<ureq::Body>| {
            let mut places = (r.headers().get_all("location").iter())
                .map(|location| place_of(location.as_bytes(), &url).map(|next| next.to_string()));
            let first = places.next();
            places.any(|place| Some(place) != first)
        };
        if result.as_ref().is_ok_and(two_places) {
            let why = Value::string("a redirect with two locations");
            return Value::variant(bv::ERR, [Value::variant(bv::HTTP_INVALID_RESPONSE, [why])]);
        }
        let next = match next {
            Ok(next) => next,
            Err(location) => return invalid_url(location),
        };
        // A redirect to another scheme is not followed: `file:`, `ftp:`
        // and the like are no URL of http's. Nor is one from `https` to
        // `http`: the headers and the body would go on in clear text,
        // to whoever is on the path. (`http.request_once` lets a program
        // that wants to go there follow it itself.)
        let downgrade = url.scheme() == "https" && next.scheme() == "http";
        if !matches!(next.scheme(), "http" | "https") || downgrade {
            return invalid_url(next.to_string());
        }
        // A 303 goes on without a body, as a GET (a HEAD stays a HEAD);
        // a 301 or 302 so only for a POST (RFC 9110); a 307 or 308
        // keeps the request as it is.
        let bodiless = match status {
            303 => true,
            301 | 302 => method == "POST",
            _ => false,
        };
        if bodiless {
            if method != "HEAD" {
                method = "GET";
            }
            body = &[];
            // (What the body was is no part of a request without one.)
            headers.retain(|(key, _)| !key.eq_ignore_ascii_case("content-type"));
        }
        // The credentials do not go on: to the same host neither.
        headers.retain(|(key, _)| {
            !["authorization", "proxy-authorization", "cookie"]
                .iter()
                .any(|credential| key.eq_ignore_ascii_case(credential))
        });
        // The program's `host` names the host it was given for: a request
        // to another scheme, host or port names its own (as Go and curl
        // send it).
        let origin = |u: &Url| (u.scheme().to_string(), u.host().to_string(), u.port());
        if origin(&next) != origin(&url) {
            headers.retain(|(key, _)| !key.eq_ignore_ascii_case("host"));
        }
        if let Ok(mut response) = result {
            drain(&mut response);
        }
        url = next;
    }
    Value::variant(bv::ERR, [Value::variant(bv::HTTP_TOO_MANY_REDIRECTS, [])])
}

/// Reads the body of a redirect that is followed, when it says it is
/// short (its `content-length` at most 64 KiB), so that its connection
/// is kept for the next request; a body of another length closes it.
fn drain(response: &mut ureq::http::Response<ureq::Body>) {
    let short = response
        .headers()
        .get("content-length")
        .and_then(|length| length.to_str().ok())
        .and_then(|length| length.trim().parse::<u64>().ok())
        .is_some_and(|length| length <= 64 * 1024);
    if short {
        let _ = std::io::copy(&mut response.body_mut().as_reader(), &mut std::io::sink());
    }
}

/// Sends one request of `call` ([`send_request`]) as a new attempt. A
/// request of a method that may be sent twice (GET, HEAD, PUT, DELETE,
/// OPTIONS: idempotent, RFC 9110) that went out on a kept connection
/// which ended before a byte of the response came is sent once more, on
/// a new connection: the server had closed the connection while it was
/// idle, and the client saw it too late. A POST or a PATCH is not: the
/// server may have acted on it before it closed.
fn send_once(
    agent: &ureq::Agent,
    call: &Call,
    method: &str,
    url: &Url,
    proxy: Option<&ureq::Proxy>,
    body: &[u8],
    headers: &[(&str, &str)],
) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    call.begin();
    let send = |new| send_request(agent, method, url.as_str(), proxy, body, headers, new);
    let result = send(false);
    let idempotent = matches!(method, "GET" | "HEAD" | "PUT" | "DELETE" | "OPTIONS");
    match &result {
        Err(e) if idempotent && ended_unanswered(e) && call.met_a_closed_connection() => {
            call.begin();
            send(true)
        }
        _ => result,
    }
}

/// Whether `error` is the end of the connection (it was closed, or
/// reset).
fn ended_unanswered(error: &ureq::Error) -> bool {
    use std::io::ErrorKind;
    matches!(
        error,
        ureq::Error::Io(io) if matches!(
            io.kind(),
            ErrorKind::UnexpectedEof
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
        )
    )
}

/// The longest URL the transport sends: its reader of URLs takes no
/// longer one.
const URL_MAX: usize = 65_534;

/// A text too long to show whole (a URL that is too long to send, as an
/// `InvalidUrl` shows it): its first 200 characters and how long it is.
fn cut_short(shown: &str) -> String {
    match shown.char_indices().nth(200) {
        Some((at, _)) => format!("{}... ({} bytes)", &shown[..at], shown.len()),
        None => shown.to_string(),
    }
}

/// `Err(InvalidUrl(text))`.
fn invalid_url(text: String) -> Value {
    Value::variant(
        bv::ERR,
        [Value::variant(bv::HTTP_INVALID_URL, [Value::string(text)])],
    )
}
/// The `authorization` header of the user and password of `url`:
/// `Basic` with `user:password`, each decoded (RFC 3986 writes a `@`,
/// `:`, `/` or a space in them escaped, RFC 7617 sends them as they
/// are). `Ok(None)` for a URL without them. `Err(())` for a user that
/// has a colon once decoded (`us%3Aer`): RFC 7617 has none in it, and a
/// server would read the user up to it and the rest as the password.
fn basic_of_url(url: &Url) -> Result<Option<String>, ()> {
    use base64::Engine;
    let (user, password) = (url.user(), url.password());
    if user.is_empty() && password.is_empty() {
        return Ok(None);
    }
    if user.contains(':') {
        return Err(());
    }
    Ok(Some(format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )))
}
/// Send one request of `http.request`, following no redirect. Every
/// method sends the body, with its length; an empty body sends
/// nothing, not even a length for the methods that take none by
/// default (GET, DELETE, HEAD, OPTIONS: ureq makes them take one with
/// `force_send_body`). A `new` request takes no kept connection: it
/// makes one (and the kept connections to its server are let go of).
fn send_request(
    agent: &ureq::Agent,
    method: &str,
    url: &str,
    proxy: Option<&ureq::Proxy>,
    body: &[u8],
    headers: &[(&str, &str)],
    new: bool,
) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
    fn headed<B>(
        mut req: ureq::RequestBuilder<B>,
        headers: &[(&str, &str)],
        proxy: Option<&ureq::Proxy>,
        new: bool,
    ) -> ureq::RequestBuilder<B> {
        for (key, val) in headers {
            req = req.header(*key, *val);
        }
        let config = req.config().max_redirects(0).proxy(proxy.cloned());
        match new {
            true => config.max_idle_age(Duration::ZERO).build(),
            false => config.build(),
        }
    }
    let with_body = |req: ureq::RequestBuilder<ureq::typestate::WithBody>| {
        let req = headed(req, headers, proxy, new);
        if body.is_empty() {
            req.send_empty()
        } else {
            req.send(body)
        }
    };
    let without_body = |req: ureq::RequestBuilder<ureq::typestate::WithoutBody>| {
        let req = headed(req, headers, proxy, new);
        if body.is_empty() {
            req.call()
        } else {
            req.force_send_body().send(body)
        }
    };
    match method {
        "POST" => with_body(agent.post(url)),
        "PUT" => with_body(agent.put(url)),
        "PATCH" => with_body(agent.patch(url)),
        "GET" => without_body(agent.get(url)),
        "DELETE" => without_body(agent.delete(url)),
        "HEAD" => without_body(agent.head(url)),
        _ => without_body(agent.options(url)),
    }
}

/// The status of a redirect and where it goes, `url` being where the
/// response came from; `None` for any other response, and for a
/// redirect without a location. A byte of the location that is not
/// printable ASCII (a space, the bytes of `é`, which a URL cannot hold)
/// is escaped first, as browsers and curl do (`%20`, `%C3%A9`); then it
/// is resolved against `url` without its user and password, which are
/// not sent on (`url.resolve`), and without a fragment, which is never
/// sent. A location that does not resolve is `Err` of its text, with what
/// may be a user and password in it hidden.
pub(crate) fn redirect(
    response: &ureq::http::Response<ureq::Body>,
    url: &Url,
) -> Option<(u16, Result<Url, String>)> {
    let status = response.status().as_u16();
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = response.headers().get("location")?;
    Some((status, place_of(location.as_bytes(), url)))
}

/// Where the `location` of a redirect from `url` leads ([`redirect`]).
fn place_of(location: &[u8], url: &Url) -> Result<Url, String> {
    use std::fmt::Write;
    let location = location.trim_ascii();
    let mut text = String::with_capacity(location.len());
    for &byte in location {
        match byte {
            b'!'..=b'~' => text.push(byte as char),
            _ => {
                let _ = write!(text, "%{byte:02X}");
            }
        }
    }
    let base = url.with_user("").with_password("");
    crate::url::resolve(&base, &text)
        .map(|next| next.with_fragment(""))
        .map_err(|_| redact_http_url_userinfo(&text))
}
// ── The server ──────────────────────────────────────────────────────
//
// `http.serve` is a frame of the task that calls it ([`Serve`]): it
// accepts on the listener as `tcp.accept` does, with the same
// operation, and starts a task for each connection ([`Conn`]). That
// task reads a request, calls the handler with it, writes what the
// handler returns, and goes on with the next request of the
// connection. Every accept, read and write is an operation of the I/O
// pool that its task waits for, with a deadline where the server has
// a limit: no thread is the server's, and one that waits for nothing
// costs nothing. The bytes are read and written by `crate::http_wire`,
// where every limit of the server is.

use crate::http_wire as wire;

/// What an `http.serve` and the tasks of its connections share.
struct Server {
    handler: Value,
    /// Whose the tasks of the connections are: whoever serves.
    owner: u64,
    /// How many handlers are being called. (Changed under the lock of
    /// `queue`: a handler that returns hands its place to the request
    /// that waits longest.)
    handlers: AtomicUsize,
    /// The requests that wait for a handler, oldest first: each is
    /// told by its cell that it has one ([`Waiting`]).
    queue: Mutex<std::collections::VecDeque<Arc<Cell<()>>>>,
    /// Who wakes a request that is given a handler.
    scheduler: std::sync::Weak<crate::scheduler::Scheduler>,
    /// The listener was closed: the server takes no connection more, and
    /// ends when the requests in flight have been answered
    /// ([`Server::drain`]).
    draining: AtomicBool,
    /// Completed when the drain begins: a connection that waits for its
    /// next request stops waiting then.
    drain_begun: Arc<Cell<()>>,
    /// Completed when the drain is over: the last connection has ended.
    drained: Arc<Cell<()>>,
    /// How many bytes of bodies the server holds for requests that no
    /// handler has yet ([`wire::BODIES_MAX`]).
    bodies: AtomicUsize,
    /// The tasks of the connections that have not ended; `None` once
    /// the server has ended: no connection goes on then.
    conns: Mutex<Option<HashMap<usize, Arc<TaskHandle>>>>,
    /// What the server shares with the other servers of the program:
    /// the connections they keep open together, and the bytes of
    /// responses that clients have yet to take ([`Budget`]).
    budget: Arc<Budget>,
    /// The flags that stop the task that serves: its cancel and the end
    /// of its deadline. Once one is set the server is stopped
    /// ([`Server::stopped`]), though its frame may not have ended yet.
    stops: Vec<Arc<AtomicBool>>,
}

/// What a request is given when it asks for a handler.
enum Admitted {
    /// A handler: it is called now.
    Called(Called),
    /// A place in the queue: the cell is completed when a handler is
    /// handed to it.
    Queued(Arc<Cell<()>>),
    /// Nothing: the queue is full.
    Full,
}

impl Server {
    /// Whether the server was stopped: its task was, or it has ended. A
    /// stopped server serves no further request on any of its
    /// connections, also before its frame has ended and cancelled their
    /// tasks: a client that keeps a connection to it may send the next
    /// request on it while another server already serves the listener.
    fn stopped(&self) -> bool {
        self.stops.iter().any(|stop| stop.load(Ordering::SeqCst)) || self.conns.lock().is_none()
    }

    /// A handler for a request, if one is free and no request waits
    /// for one; else a place in the queue, if it has one.
    fn admit(self: &Arc<Self>) -> Admitted {
        let mut queue = self.queue.lock();
        // (A request that stopped waiting has left its cell complete.)
        queue.retain(|waiting| waiting.get().is_none());
        if queue.is_empty() && self.handlers.load(Ordering::Acquire) < wire::HANDLERS_MAX {
            self.handlers.fetch_add(1, Ordering::AcqRel);
            return Admitted::Called(Called(self.clone()));
        }
        if queue.len() >= wire::QUEUED_MAX {
            return Admitted::Full;
        }
        let cell = Cell::new();
        queue.push_back(cell.clone());
        Admitted::Queued(cell)
    }

    /// Whether the server drains: its listener was closed.
    fn draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Begin the drain: a connection answers the request it has and
    /// ends, one that waits for a request ends now. `true` if no
    /// connection is left.
    fn drain(&self) -> bool {
        self.draining.store(true, Ordering::SeqCst);
        self.complete(&self.drain_begun);
        let left = self.conns.lock().as_ref().map_or(0, HashMap::len);
        if left == 0 {
            self.complete(&self.drained);
        }
        left == 0
    }

    /// Room for one more connection ([`wire::CONNS_MAX`], of all the
    /// servers of the program together): there is, or one is closed to
    /// make it ([`Budget::close_one_for_room`]) at `now`; the place is
    /// taken in the same step, as the `Opened` of the new connection.
    /// `Err(room)` if there is none, every connection being busy with a
    /// request: `room` is completed when one ends.
    fn room_for_one_more(&self, now: std::time::Instant) -> Result<Opened, Arc<Cell<()>>> {
        let budget = &self.budget;
        if let Some(opened) = Opened::within(budget) {
            return Ok(opened);
        }
        // (Too many of those closed for room have not ended yet: the next
        // one's place comes with its descriptor.)
        if crate::runtime::handle::too_many_uncounted() {
            return Err(self.room_after_a_failed_accept(true, now));
        }
        // The place of the connection closed for room is the new one's.
        // (One that ended meanwhile has given its place back itself.)
        match budget.close_one_for_room(now) {
            Some(true) => return Ok(Opened::given(budget)),
            Some(false) => return Ok(Opened::counted(budget)),
            None => {}
        }
        let mut open = budget.open.lock();
        if open.count < budget.max {
            open.count += 1;
            return Ok(Opened::given(budget));
        }
        Err(self.room_in(&mut open))
    }

    /// The room that the server waits for from now on: completed when a
    /// connection ends. (A server waits for one at a time: a newer one
    /// replaces the one it waited for before.)
    fn room_in(&self, open: &mut Open) -> Arc<Cell<()>> {
        let room = Cell::new();
        let me = std::ptr::from_ref(self) as usize;
        open.waiting.retain(|(server, _, _)| *server != me);
        open.waiting
            .push((me, room.clone(), self.scheduler.clone()));
        room
    }

    /// The room to wait for after an accept that failed. One that found
    /// no descriptor left (`no_descriptor`) is the limit of connections
    /// reached early, by what the process may have open: a connection is
    /// closed to make room, by the same rule. Its place is not handed on
    /// (nobody has come for it): it is given back when the connection
    /// ends and its descriptor with it, which completes the room.
    fn room_after_a_failed_accept(
        &self,
        no_descriptor: bool,
        now: std::time::Instant,
    ) -> Arc<Cell<()>> {
        let room = self.room_in(&mut self.budget.open.lock());
        if no_descriptor {
            self.budget.close_one(now, false);
        }
        room
    }

    /// Complete `cell`, of a request that waits: `false` if it is
    /// complete already.
    fn complete(&self, cell: &Cell<()>) -> bool {
        match self.scheduler.upgrade() {
            Some(scheduler) => cell.complete((), scheduler.wake()).is_ok(),
            None => cell.complete((), &Nobody).is_ok(),
        }
    }
}

/// What the servers of a program share ([`program_budget`]).
///
/// The connections they keep open, together at most `max`
/// ([`wire::CONNS_MAX`], or fewer where the process may have few
/// descriptors, [`conns_max`]): each may have an operation of the I/O
/// pool in flight, so that however many servers the program has, the rest of
/// it keeps its share of the pool. At the limit, a connection that
/// waits for its next request is closed to make room for a new one, of
/// any server.
///
/// The bytes of responses that clients have yet to take, together at
/// most [`wire::UNSENT_MAX`]: a response the system does not take at
/// once waits in the server for its client ([`Unsent`]).
struct Budget {
    max: usize,
    open: Mutex<Open>,
    /// The connections that may be closed to make room for another
    /// ([`Budget::close_one_for_room`], [`Unsent::hold`]).
    marks: Mutex<Marks>,
}

/// The connections open ([`Budget`]).
#[derive(Default)]
struct Open {
    count: usize,
    /// The servers that have as many connections as they may keep, none
    /// of which waits for a request: each with the room it waits for,
    /// completed when a connection ends, and who wakes it.
    waiting: Vec<(
        usize,
        Arc<Cell<()>>,
        std::sync::Weak<crate::scheduler::Scheduler>,
    )>,
}

/// The connections that may be closed to make room ([`Budget`]), each
/// by when it was marked (oldest first), and how many bytes the
/// responses among them that wait for their clients hold together.
#[derive(Default)]
struct Marks {
    all: std::collections::BTreeMap<u64, Marked>,
    /// Where the next is put.
    next: u64,
    unsent: usize,
}

/// A connection that may be closed to make room ([`Marks`]).
struct Marked {
    stream: Arc<TcpStreamHandle>,
    /// The connection's place among those open ([`Opened::handed`]).
    place: Arc<AtomicBool>,
    doing: Doing,
}

/// What a connection that may be closed to make room is doing.
enum Doing {
    /// It waits for its next request, since `since`. `begun`: bytes
    /// of the request were there when the wait began
    /// ([`wire::Reader::begun`]); `heard`: bytes have come since
    /// ([`Reads`]).
    Idle {
        begun: Arc<AtomicBool>,
        heard: Arc<AtomicBool>,
        since: std::time::Instant,
    },
    /// The body of its request comes ([`Coming`]).
    Body(Arc<Progress>),
    /// Its response waits for its client, with as many bytes
    /// ([`Unsent`]).
    Sending(usize, Arc<Progress>),
    /// It was refused, and its client may still send: what comes is
    /// read and dropped ([`Conn::drain`]).
    Refused,
}

impl Marks {
    /// Mark `marked`: where it is put.
    fn insert(&mut self, marked: Marked) -> u64 {
        let key = self.next;
        self.next += 1;
        if let Doing::Sending(bytes, _) = marked.doing {
            self.unsent += bytes;
        }
        self.all.insert(key, marked);
        key
    }

    fn remove(&mut self, key: u64) -> Option<Marked> {
        let marked = self.all.remove(&key)?;
        if let Doing::Sending(bytes, _) = marked.doing {
            self.unsent -= bytes;
        }
        Some(marked)
    }
}

/// How a response that waits for its client goes, or the body of a
/// request that comes from it: when it began to wait, and when the
/// client last took a piece of the response, or sent one of the body
/// ([`SEND_PIECE`]).
struct Progress {
    began: std::time::Instant,
    /// When the client last took or sent a piece, as nanoseconds after
    /// `began` (0 if it has none).
    last: std::sync::atomic::AtomicU64,
    /// The longest it went without a piece, from `began` to its last
    /// one, in nanoseconds.
    gap: std::sync::atomic::AtomicU64,
    /// Of a response: how long its first piece may take, at the room's
    /// end ([`Progress::room_rank`]).
    first_due: Duration,
    /// Of a response: the connection, and how many bytes of what was
    /// written on it the system held when last looked at, where it says
    /// ([`TcpStreamHandle::unsent_bytes`]; `usize::MAX` where not).
    stream: Option<Arc<TcpStreamHandle>>,
    held: AtomicUsize,
    /// Of a body: the bytes of it that have come since its last piece.
    coming: AtomicUsize,
}

impl Progress {
    /// Of a response on `stream` that began to wait at `began`, of
    /// which the system took `taken` bytes at once: its first piece may
    /// take the time a client that reads at [`wire::READ_PACE`] needs
    /// to read them, at most [`wire::ROOM_FIRST_PIECE_SLOW`].
    fn new(began: std::time::Instant, stream: &Arc<TcpStreamHandle>, taken: usize) -> Progress {
        let taken = u64::try_from(taken).unwrap_or(u64::MAX);
        let pace = u64::try_from(wire::READ_PACE).unwrap_or(1);
        let first_due = Duration::from_millis(taken.saturating_mul(1000) / pace)
            .min(wire::ROOM_FIRST_PIECE_SLOW);
        Progress {
            began,
            last: Default::default(),
            gap: Default::default(),
            first_due,
            stream: Some(stream.clone()),
            held: AtomicUsize::new(stream.unsent_bytes().unwrap_or(usize::MAX)),
            coming: Default::default(),
        }
    }

    /// Of the body of a request, that began to come at `began`.
    fn of_body(began: std::time::Instant) -> Progress {
        Progress {
            began,
            last: Default::default(),
            gap: Default::default(),
            first_due: Duration::ZERO,
            stream: None,
            held: AtomicUsize::new(usize::MAX),
            coming: Default::default(),
        }
    }

    /// `bytes` of a body have come: a piece, once [`SEND_PIECE`] of
    /// them have since the last one. (A byte now and then is no piece:
    /// it does not keep a connection that sends its body so.)
    fn came(&self, bytes: usize) {
        if self.coming.fetch_add(bytes, Ordering::Relaxed) + bytes >= SEND_PIECE {
            self.coming.store(0, Ordering::Relaxed);
            self.took(std::time::Instant::now());
        }
    }

    /// Where the system says how much of what was written it still
    /// holds (macOS, where a write that waits returns only once much of
    /// a large queue has gone), less than when last looked at means the
    /// client has taken some since: it is counted as taken now.
    fn look(&self) {
        let Some(held) = self
            .stream
            .as_ref()
            .and_then(|stream| stream.unsent_bytes())
        else {
            return;
        };
        if held < self.held.swap(held, Ordering::Relaxed) {
            self.took(std::time::Instant::now());
        }
    }

    /// The client has taken (or sent) a piece at `at`.
    fn took(&self, at: std::time::Instant) {
        let after = at.saturating_duration_since(self.began).as_nanos();
        // (At least one: 0 is none.)
        let after = u64::try_from(after).unwrap_or(u64::MAX).max(1);
        let before = self.last.fetch_max(after, Ordering::Relaxed);
        self.gap
            .fetch_max(after.saturating_sub(before), Ordering::Relaxed);
    }

    /// Where it stands among those that may be closed to make room,
    /// first first: one that has had no piece since it began to wait, by
    /// when it began (oldest first), before every one that has, by when
    /// it had its last piece (oldest first). A client that reads (or
    /// sends) takes its first piece within a round trip or two: one
    /// that has none yet is not seen to read, whenever it came.
    fn rank(&self) -> (bool, std::time::Instant) {
        self.look();
        match self.last.load(Ordering::Relaxed) {
            0 => (false, self.began),
            last => (true, self.began + Duration::from_nanos(last)),
        }
    }

    /// Where a response stands at `now` among those that may be closed
    /// to make room for another ([`Unsent::hold`]), first first:
    /// - one whose client has taken no piece of it for longer than its
    ///   first piece may take (`first_due`), by when it began;
    /// - then one whose client took pieces but is no longer seen reading,
    ///   by when it began: its last piece is older than a quarter more
    ///   than the longest it went without one (from when it began), at
    ///   least [`wire::FIRST_PIECE_SLOW`] and at most [`wire::SEND_SLOW`].
    ///   A client that reads takes its pieces at its pace, each in about
    ///   the time it took to those before; one that took a window at once
    ///   and stopped, or then one piece more, stops being seen soon after;
    /// - then the rest, by when the client last took a piece (when the
    ///   response began, if none yet).
    ///
    /// So a client that reads nothing goes first once its time for a first
    /// piece is over, or about a second after the pieces its system took
    /// at the start; one seen reading keeps its answer; and a fresh client
    /// goes after those that came before it and are not seen reading. A
    /// client that reads at 30 KB/s with default buffers is not seen
    /// between its pieces, seconds apart: it goes with the second tier,
    /// by when it came, so it keeps its answer while fewer clients that
    /// read nothing come than the room holds answers in about 1.5 s
    /// (those that took no piece) or about 4.5 s (those whose system took
    /// pieces at the start).
    fn room_rank(&self, now: std::time::Instant) -> (u8, std::time::Instant) {
        let (had, last) = self.rank();
        if !had {
            return match now.saturating_duration_since(self.began) > self.first_due {
                true => (0, self.began),
                false => (2, self.began),
            };
        }
        let gap = Duration::from_nanos(self.gap.load(Ordering::Relaxed));
        let seen_for = (gap + gap / 4).clamp(wire::FIRST_PIECE_SLOW, wire::SEND_SLOW);
        match now.saturating_duration_since(last) > seen_for {
            true => (1, self.began),
            false => (2, last),
        }
    }
}

/// Whether what stands at `rank` ([`Progress::rank`]) has gone without
/// a piece for long enough at `now` to be closed for a place: more than
/// [`wire::FIRST_PIECE_SLOW`] since it began, if it has had none; more
/// than [`wire::SEND_SLOW`] since its last piece, if it has.
fn stalled((had, last): (bool, std::time::Instant), now: std::time::Instant) -> bool {
    let grace = match had {
        false => wire::FIRST_PIECE_SLOW,
        true => wire::SEND_SLOW,
    };
    now.saturating_duration_since(last) > grace
}

/// The servers of the program share one [`Budget`].
fn program_budget() -> Arc<Budget> {
    static BUDGET: std::sync::LazyLock<Arc<Budget>> = std::sync::LazyLock::new(|| {
        let limit = crate::runtime::handle::descriptor_limit();
        Arc::new(Budget::new(conns_max(limit)))
    });
    BUDGET.clone()
}

/// How many connections the servers keep open together in a process that
/// may have `descriptors` open: [`wire::CONNS_MAX`], and at most five
/// eighths of them. At most an eighth more is not counted
/// ([`crate::runtime::handle::UNCOUNTED`]). The last quarter is for what the program
/// opens itself: a handler that reads a file does so also while clients
/// hold every connection they can get.
fn conns_max(descriptors: Option<usize>) -> usize {
    descriptors.map_or(wire::CONNS_MAX, |limit| {
        wire::CONNS_MAX.min(limit / 8 * 5).max(1)
    })
}

impl Budget {
    fn new(max: usize) -> Budget {
        Budget {
            max,
            open: Mutex::default(),
            marks: Mutex::default(),
        }
    }

    /// Close a connection to make room for a new one: the one that has
    /// waited longest for its next request and has had none of it,
    /// without a word; else the one that has waited longest for a
    /// request, of those that have had part of one, once it has waited
    /// for more than [`wire::FIRST_PIECE_SLOW`] at `now`, with a 408;
    /// else the one refused longest ago, whose client may still send,
    /// without a word (it has had its answer); else, of the
    /// responses whose clients take nothing of them and the bodies whose
    /// clients send nothing of them, the one that goes first by
    /// [`Progress::rank`], if it has gone without a piece long enough
    /// ([`stalled`]): a response without a word, a body with a 408. Its
    /// task ends as one whose client went away. `None` if no connection is
    /// any of these; `Some(true)` if its place is handed to the new
    /// connection, and `Some(false)` if it had given its place back
    /// already (it ended). (A client that reads its answer takes a piece
    /// of it now and then; one that reads none has taken nothing since
    /// the system's buffers filled. So with a client that sends its
    /// body.)
    fn close_one_for_room(&self, now: std::time::Instant) -> Option<bool> {
        self.close_one(now, true)
    }

    /// [`Budget::close_one_for_room`]; with `hand` false the place is
    /// not handed on: the connection gives it back when it ends, as any
    /// other does.
    fn close_one(&self, now: std::time::Instant, hand: bool) -> Option<bool> {
        let mut marks = self.marks.lock();
        let first = |pick: &dyn Fn(&Doing) -> bool| {
            (marks.all.iter())
                .find(|(_, marked)| pick(&marked.doing))
                .map(|(key, _)| *key)
        };
        let waits = |doing: &Doing| {
            matches!(doing, Doing::Idle { begun, heard, .. }
                if !begun.load(Ordering::SeqCst) && !heard.load(Ordering::SeqCst))
        };
        let slow = |doing: &Doing| {
            matches!(doing, Doing::Idle { since, .. }
                if now.saturating_duration_since(*since) > wire::FIRST_PIECE_SLOW)
        };
        let refused = |doing: &Doing| matches!(doing, Doing::Refused);
        let quiet = || {
            (marks.all.iter())
                .filter_map(|(key, marked)| {
                    let (body, progress) = match &marked.doing {
                        Doing::Sending(_, progress) => (false, progress),
                        Doing::Body(progress) => (true, progress),
                        _ => return None,
                    };
                    let rank = progress.rank();
                    stalled(rank, now).then_some((rank, body, *key))
                })
                .min()
                .map(|(_, body, key)| (key, body))
        };
        // (With a 408, or without a word.)
        let (key, answered) = (first(&waits).map(|key| (key, false)))
            .or_else(|| first(&slow).map(|key| (key, true)))
            .or_else(|| first(&refused).map(|key| (key, false)))
            .or_else(quiet)?;
        let closed = marks.remove(key)?;
        drop(marks);
        // (Counted before the place is given, since the connection's end may
        // take it off at once.)
        let uncounted = &crate::runtime::handle::UNCOUNTED;
        if hand {
            uncounted.fetch_add(1, Ordering::SeqCst);
        }
        let handed = hand && !closed.place.swap(true, Ordering::SeqCst);
        if hand && !handed {
            uncounted.fetch_sub(1, Ordering::SeqCst);
        }
        // (A send fails, as a read does, and the task ends.)
        if answered {
            let _ = closed.stream.write_last_in_turn(&timed_out());
        }
        closed.stream.shut_down();
        Some(handed)
    }
}

/// One connection of a server, open, as the program's [`Budget`]
/// counts it, until this is dropped: when the connection ends. Its place
/// is given back then, unless it was handed to a connection that it was
/// closed to make room for (`handed`, set once by whichever is first).
struct Opened {
    budget: Arc<Budget>,
    handed: Arc<AtomicBool>,
}

impl Opened {
    /// A place, if one is free within the limit.
    fn within(budget: &Arc<Budget>) -> Option<Opened> {
        let mut open = budget.open.lock();
        if open.count >= budget.max {
            return None;
        }
        open.count += 1;
        Some(Opened::given(budget))
    }

    /// A place that is counted already: handed on, or just taken.
    fn given(budget: &Arc<Budget>) -> Opened {
        Opened {
            budget: budget.clone(),
            handed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A place counted now, beyond the limit or not (the one of a
    /// connection that gave its own back as it was closed for room).
    fn counted(budget: &Arc<Budget>) -> Opened {
        budget.open.lock().count += 1;
        Opened::given(budget)
    }

    /// Whether the place was handed on: set to hand it on.
    fn handed(&self) -> Arc<AtomicBool> {
        self.handed.clone()
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        if self.handed.swap(true, Ordering::SeqCst) {
            // (Its place is another connection's now.)
            crate::runtime::handle::UNCOUNTED.fetch_sub(1, Ordering::SeqCst);
            return;
        }
        let waiting = {
            let mut open = self.budget.open.lock();
            open.count = open.count.saturating_sub(1);
            std::mem::take(&mut open.waiting)
        };
        // The servers that wait for room have it.
        for (_, room, scheduler) in waiting {
            let _ = match scheduler.upgrade() {
                Some(scheduler) => room.complete((), scheduler.wake()),
                None => room.complete((), &Nobody),
            };
        }
    }
}

/// How much of a response that waits for its client is written at a
/// time, and about as much as the system holds of it unsent
/// ([`TcpStreamHandle::hold_unsent_at_most`]): each write returns as the
/// client takes what came before it, and so shows its pace
/// ([`Progress`]).
const SEND_PIECE: usize = 16 * 1024;

/// The bytes of a response that its client has yet to take, as the
/// program's [`Budget`] counts them, until this is dropped: when they
/// have been taken, or the connection given up. Its [`Progress`] says
/// when the client last took a piece of them.
struct Unsent {
    _mark: Mark,
    progress: Arc<Progress>,
}

impl Unsent {
    /// Count `bytes` of the response on `stream`, whose connection has
    /// `place` among those open, of which the system took `taken` at
    /// once. Where they do not fit, the connections whose responses go
    /// first by [`Progress::room_rank`] are closed until they do: one
    /// whose client has taken no piece in the time its first may take,
    /// then one whose client is no longer seen reading, the oldest first,
    /// then the one whose client has taken nothing for the longest. A
    /// client that reads its answer at 30 KB/s or more (see
    /// [`wire::SEND_SLOW`]) takes a piece of it now and then and keeps it,
    /// one that reads none goes first, however much the system took of its
    /// answer at the start, and however lately it came. (A response larger
    /// than the room waits alone.)
    fn hold(
        budget: &Arc<Budget>,
        stream: &Arc<TcpStreamHandle>,
        place: Arc<AtomicBool>,
        bytes: usize,
        taken: usize,
    ) -> Unsent {
        Unsent::hold_at(
            budget,
            stream,
            place,
            bytes,
            taken,
            std::time::Instant::now(),
        )
    }

    /// [`Unsent::hold`], at `now`.
    fn hold_at(
        budget: &Arc<Budget>,
        stream: &Arc<TcpStreamHandle>,
        place: Arc<AtomicBool>,
        bytes: usize,
        taken: usize,
        now: std::time::Instant,
    ) -> Unsent {
        let progress = Arc::new(Progress::new(now, stream, taken));
        let mut closed = Vec::new();
        let key = {
            let mut marks = budget.marks.lock();
            while marks.unsent.saturating_add(bytes) > wire::UNSENT_MAX {
                let stalled = (marks.all.iter())
                    .filter_map(|(key, marked)| match &marked.doing {
                        Doing::Sending(_, progress) => Some((progress.room_rank(now), *key)),
                        _ => None,
                    })
                    .min();
                let Some(marked) = stalled.and_then(|(_, key)| marks.remove(key)) else {
                    break;
                };
                closed.push(marked.stream);
            }
            let doing = Doing::Sending(bytes, progress.clone());
            marks.insert(Marked {
                stream: stream.clone(),
                place,
                doing,
            })
        };
        // (Their sends fail, and their tasks end.)
        for stream in closed {
            stream.shut_down();
        }
        Unsent {
            _mark: Mark(budget.clone(), key),
            progress,
        }
    }

    /// Where the pieces the client takes are counted.
    fn progress(&self) -> Arc<Progress> {
        self.progress.clone()
    }
}

/// A connection's entry among those that may be closed to make room
/// ([`Marks`]), until this is dropped: when what it does is over.
struct Mark(Arc<Budget>, u64);

impl Mark {
    /// Mark the connection on `stream`, which has `place` among those
    /// open, as `doing`.
    fn new(
        budget: &Arc<Budget>,
        stream: &Arc<TcpStreamHandle>,
        place: Arc<AtomicBool>,
        doing: Doing,
    ) -> Mark {
        let marked = Marked {
            stream: stream.clone(),
            place,
            doing,
        };
        Mark(budget.clone(), budget.marks.lock().insert(marked))
    }
}

impl Drop for Mark {
    fn drop(&mut self) {
        self.0.marks.lock().remove(self.1);
    }
}

/// A request whose body is coming ([`Doing::Body`]), until this is
/// dropped: when its body has come, or it is given up. Meanwhile the
/// pieces of the body that the connection reads are counted in
/// `arriving` ([`Reads`]).
struct Coming {
    _mark: Mark,
    arriving: Arc<Mutex<Option<Arc<Progress>>>>,
}

impl Coming {
    /// The body of the request on `stream` begins to come now; its
    /// pieces are counted in `arriving`.
    fn new(
        budget: &Arc<Budget>,
        stream: &Arc<TcpStreamHandle>,
        place: Arc<AtomicBool>,
        arriving: &Arc<Mutex<Option<Arc<Progress>>>>,
    ) -> Coming {
        let progress = Arc::new(Progress::of_body(std::time::Instant::now()));
        *arriving.lock() = Some(progress.clone());
        Coming {
            _mark: Mark::new(budget, stream, place, Doing::Body(progress)),
            arriving: arriving.clone(),
        }
    }
}

impl Drop for Coming {
    fn drop(&mut self) {
        *self.arriving.lock() = None;
    }
}

/// Who wakes nobody: the program has ended.
struct Nobody;

impl Wake for Nobody {
    fn wake(&self, _task: crate::runtime::sync::TaskId) {}
}

/// A request that waits for a handler, until it is told whether it has
/// one ([`Waiting::settle`]) or is dropped: then a handler that was
/// handed to it is handed on.
struct Waiting {
    server: Arc<Server>,
    cell: Option<Arc<Cell<()>>>,
}

impl Waiting {
    /// The handler that was handed to the request, if one was: else
    /// the request stops waiting, and none is handed to it after.
    ///
    /// The cell is completed once: by a handler that returns and hands
    /// its place on, or here. Whoever completes it first decides.
    fn settle(&mut self) -> Option<Called> {
        let cell = self.cell.take()?;
        let _queue = self.server.queue.lock();
        match self.server.complete(&cell) {
            // It stops waiting.
            true => None,
            // A handler was handed to it.
            false => Some(Called(self.server.clone())),
        }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        // (A handler handed to it is handed on as it is dropped.)
        drop(self.settle());
    }
}

/// Bytes of bodies that the server holds for a request that no
/// handler has yet, until this is dropped: when the request is handed
/// to its handler, or given up.
struct Held(Arc<Server>, usize);

impl Held {
    /// Count `bytes` more as held, if the server has room for them.
    /// What is counted is noted in `pending`, for who makes the
    /// [`Held`] of it.
    ///
    /// Where there is no room, the body is refused, and what was
    /// counted for it (`pending`) is given back in the same step as the
    /// refusal: a body of another connection that asks a moment later
    /// finds it free. (Given back later, when the refused request's
    /// [`Held`] is dropped, two bodies that meet the limit together could
    /// both be refused, though one alone was beyond it.)
    fn reserve(server: &Server, pending: &AtomicUsize, bytes: usize) -> bool {
        // (Only the reader of this connection changes `pending` now.)
        let mine = pending.load(Ordering::Acquire);
        let mut held = server.bodies.load(Ordering::Acquire);
        let fits = loop {
            let fits = bytes <= wire::BODIES_MAX.saturating_sub(held);
            let next = match fits {
                true => held + bytes,
                false => held.saturating_sub(mine),
            };
            let counted = server.bodies.compare_exchange_weak(
                held,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            match counted {
                Ok(_) => break fits,
                Err(now) => held = now,
            }
        };
        match fits {
            true => pending.fetch_add(bytes, Ordering::AcqRel),
            false => pending.swap(0, Ordering::AcqRel),
        };
        fits
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.bodies.fetch_sub(self.1, Ordering::AcqRel);
    }
}

/// A handler that is being called, until this is dropped: when it has
/// returned or failed, or its task was stopped.
struct Called(Arc<Server>);

impl Drop for Called {
    fn drop(&mut self) {
        // The place goes to the request that waits longest, if one
        // does: the count stays.
        let mut queue = self.0.queue.lock();
        while let Some(waiting) = queue.pop_front() {
            if self.0.complete(&waiting) {
                return;
            }
        }
        self.0.handlers.fetch_sub(1, Ordering::AcqRel);
    }
}

/// How the response to a request is sent.
#[derive(Clone, Copy)]
struct Reply {
    /// The connection is closed after it.
    close: bool,
    /// The connection is kept, and the client (HTTP/1.0) is told.
    keep_alive: bool,
    /// The request was `HEAD`.
    head_only: bool,
}

impl Reply {
    /// The last word on a connection that the server ends.
    const LAST: Reply = Reply {
        close: true,
        keep_alive: false,
        head_only: false,
    };

    fn then(self) -> Then {
        match self.close {
            true => Then::Close,
            false => Then::Next,
        }
    }
}

/// What a connection does when a response has been sent.
#[derive(Clone, Copy)]
enum Then {
    /// Read the next request.
    Next,
    Close,
    /// Close, when the client has stopped sending: after a refusal
    /// (see [`wire::REFUSAL_TIME`]).
    Drain,
}

/// What a connection gave when the server read it for a request.
enum Got {
    /// A request for the handler: the `Request` value, and the count
    /// of its body among those the server holds.
    Request(Value, Reply, Held),
    /// A request of a method that the server does not know: it
    /// answers itself, with a status.
    Answered(u16, Reply),
    /// A request that the server refuses, with a status. The
    /// connection ends with it.
    Refused(u16),
    /// Nothing more: the client closed the connection, or it broke.
    End,
}

impl Got {
    /// Made on the thread that read the request: the value of a
    /// request with a body of megabytes is not built on a worker of
    /// the scheduler.
    /// `held` is what was counted for the request's body: it goes
    /// with a request for the handler, and ends here otherwise. `peer`
    /// is the client's address (`ip:port`).
    fn of(next: wire::Next, held: Held, peer: &str, local: &str) -> Got {
        let request = match next {
            wire::Next::Request(request) => request,
            wire::Next::Refused(status) => return Got::Refused(status),
            wire::Next::End | wire::Next::Broken(_) => return Got::End,
        };
        let reply = Reply {
            close: request.close,
            keep_alive: request.http10 && !request.close,
            head_only: request.method == "HEAD",
        };
        let method = match request.method.as_str() {
            "GET" => bv::GET,
            "POST" => bv::POST,
            "PUT" => bv::PUT,
            "PATCH" => bv::PATCH,
            "DELETE" => bv::DELETE,
            "HEAD" => bv::HEAD,
            "OPTIONS" => bv::OPTIONS,
            _ => return Got::Answered(405, reply),
        };
        // `OPTIONS *` asks the server, not a resource: it answers itself,
        // with the methods it serves. No other request names `*`.
        if request.target == "*" {
            return match method == bv::OPTIONS {
                true => Got::Answered(204, reply),
                false => Got::Answered(400, reply),
            };
        }
        let Some(url) = request_url(&request.target, &request.headers, local) else {
            return Got::Answered(400, reply);
        };
        // A header's name is in lower case, however the client wrote
        // it: a name is not case-sensitive, and a lookup has one
        // spelling to ask for.
        let headers =
            (request.headers.into_iter()).map(|(name, value)| (name.to_ascii_lowercase(), value));
        let headers = header_map(headers);
        // The body is the bytes that arrived.
        Got::Request(
            make_http_request_value(method, url, headers, request.body, peer),
            reply,
            held,
        )
    }
}

/// The URL a request asks for (`Request.url`): `http://`, the host the
/// request names (its `Host`; for an HTTP/1.0 request without one, the
/// address the client reached, `local`) and the target as sent. A target
/// in absolute form (`http://h/x`) is that URL, of `http` only: the server
/// speaks no TLS, so the scheme is always `http`. Its `Host`, when the
/// request has one, must be one the server takes in a request of its own
/// and name the same host and port (the host in any case, port 80 the same
/// as none), so that the URL and the header never name two hosts. `None`
/// when they make no URL, or make one that two readers could take
/// differently: a `#` in the target (no client sends a fragment, and a
/// proxy may read it as part of the path), a `Host` that is more than a
/// host and a port, a target with a user or a password, a target that
/// `url.parse` refuses (an escape that is none, or no UTF-8 text), one of
/// another scheme, one whose host and port are not the `Host`'s. The
/// server answers such a request 400.
pub(crate) fn request_url(target: &str, headers: &[(String, String)], local: &str) -> Option<Url> {
    if target.contains('#') {
        return None;
    }
    let host = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("host"))
        .map(|(_, host)| host.as_str());
    // (A `@`, `/`, `?` or `#` would make another part of the URL of it.)
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-._:[]".contains(&byte);
    let named = |host: &str, target: &str| {
        let taken = !host.is_empty() && host.bytes().all(plain);
        taken
            .then(|| crate::url::parse(&format!("http://{host}{target}")).ok())
            .flatten()
    };
    if !target.starts_with('/') {
        let (scheme, rest) = target.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("http") {
            return None;
        }
        let url = crate::url::parse(&format!("http://{rest}")).ok()?;
        if !url.user().is_empty() || !url.password().is_empty() {
            return None;
        }
        if let Some(host) = host {
            let host = named(host, "/")?;
            if (host.host(), host.port()) != (url.host(), url.port()) {
                return None;
            }
        }
        return Some(url);
    }
    named(host.unwrap_or(local), target)
}

/// The read half of a connection, for the reader of its requests.
/// The second is set when bytes come: the connection was heard from
/// ([`Doing::Idle`]). The third counts them, while a body comes
/// ([`Coming`]).
struct Reads(
    Arc<TcpStreamHandle>,
    Arc<AtomicBool>,
    Arc<Mutex<Option<Arc<Progress>>>>,
);

impl std::io::Read for Reads {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        if n > 0 {
            self.1.store(true, Ordering::SeqCst);
            if let Some(body) = self.2.lock().as_ref() {
                body.came(n);
            }
        }
        Ok(n)
    }
}

/// What a step of a connection's task completes with when the I/O
/// pool cannot run it: the connection is closed then.
fn not_served(_why: crate::vm::IoFailure<'_>) -> Value {
    Value::Unit
}

/// The bytes of a response, sent as `reply` says, with the date of
/// the host's clock.
fn response_bytes(
    vm: &Vm,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    reply: Reply,
) -> Vec<u8> {
    let date = http_date(vm.runtime.io.now());
    let how = wire::Sending {
        date: &date,
        close: reply.close,
        keep_alive: reply.keep_alive,
        head_only: reply.head_only,
    };
    wire::response(status, headers, body, how)
}

/// The time `now` of the runtime's clock as the `Date` header writes it.
fn http_date(now: Duration) -> String {
    i64::try_from(now.as_secs())
        .ok()
        .and_then(|now| chrono::DateTime::from_timestamp(now, 0))
        .map(|now| now.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
        .unwrap_or_default()
}

/// The 408 of a connection whose head has come too slowly, closed to
/// make room for another ([`Budget::close_one_for_room`]). (Its date is
/// the system's: the runtime's clock is not asked here.)
fn timed_out() -> Vec<u8> {
    let headers = [("Content-Type".to_string(), TEXT.to_string())];
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let date = http_date(now.unwrap_or_default());
    let how = wire::Sending {
        date: &date,
        close: true,
        ..wire::Sending::default()
    };
    wire::response(408, &headers, wire::reason(408).as_bytes(), how)
}

/// What the body of a response of the server's own is: a word.
const TEXT: &str = "text/plain; charset=UTF-8";

/// The message of a handler's failure as the one log line of
/// `http.serve` writes it: its line ends as `\n` (and `\r`). The text
/// can be the program's (a panic with data of the request in it), and
/// each log line is one of the server's: a line end in it must not
/// start a line of its own. (The other control characters of a panic's
/// text are escapes already, `VmError::panic`; the report of a failed
/// program keeps a panic's line ends.)
fn log_text(message: &str) -> String {
    message.replace('\r', "\\r").replace('\n', "\\n")
}

/// A response of the server's own: a status, and its reason phrase as
/// its body (a `204` has none).
fn plain_response(vm: &Vm, status: u16, reply: Reply) -> Vec<u8> {
    let mut headers = Vec::new();
    if wire::has_body(status) {
        headers.push(("Content-Type".to_string(), TEXT.to_string()));
    }
    // The methods that are allowed are those of `Method`: what a `405`
    // and the answer to `OPTIONS *` say.
    if matches!(status, 405 | 204) {
        let allowed = "GET, POST, PUT, PATCH, DELETE, HEAD, OPTIONS";
        headers.push(("Allow".to_string(), allowed.to_string()));
    }
    let body = wire::reason(status).as_bytes();
    response_bytes(vm, status, &headers, body, reply)
}

/// The response that the handler returned, or 500 if what it returned
/// is no response. The body is the handler's bytes, and what they are
/// is the handler's to say: no `Content-Type` is added.
fn handler_response(vm: &Vm, returned: &Value, reply: Reply) -> Vec<u8> {
    let given = extract_http_response(returned).and_then(|(status, body, fields)| {
        let mut headers: Vec<(String, String)> = Vec::new();
        // Each name in lower case, with the spelling it was first given.
        let mut seen: HashMap<String, usize> = HashMap::new();
        if let Some(Value::Map(given)) = fields.get("headers") {
            for (name, value) in given.iter() {
                if let (Value::String(name, _), Value::String(value, _)) = (name, value) {
                    // A header's name is the same in any case: two keys
                    // that differ in case alone are one header given
                    // twice, which no client reads alike.
                    let lower = name.to_ascii_lowercase();
                    if let Some(&first) = seen.get(&lower) {
                        return Err(VmError::new(format!(
                            "Response.headers gives the header {lower} twice, as {} and as {name}",
                            headers[first].0
                        )));
                    }
                    seen.insert(lower, headers.len());
                    headers.push((name.to_string(), value.to_string()));
                }
            }
        }
        Ok((status, body, headers))
    });
    match given {
        Ok((status, body, headers)) => response_bytes(vm, status, &headers, body, reply),
        Err(e) => {
            // Security: don't leak VmError contents (call stack, line
            // numbers, internal function names, possibly-sensitive panic
            // payloads) over the HTTP wire (MED-1). Log internally,
            // respond generically.
            vm.runtime.io.err(&format!(
                "http.serve: handler returned malformed Response: {}\n",
                log_text(&e.message)
            ));
            plain_response(vm, 500, reply)
        }
    }
}

/// What a connection that reads a request does when the server begins
/// to drain.
#[derive(Debug, PartialEq, Eq)]
enum OnDrain {
    /// Nothing of a request has come: the connection ends.
    End,
    /// A request has begun to come: it is read on, in the time its head
    /// or its body has left (not a new one), and answered.
    ReadOn,
}

/// [`OnDrain`] for a connection that is reading a body (`in_body`), or
/// whose request's head has `begun`.
fn on_drain(in_body: bool, begun: bool) -> OnDrain {
    match in_body || begun {
        true => OnDrain::ReadOn,
        false => OnDrain::End,
    }
}

/// The task of one connection: read a request, call the handler with
/// it, send what the handler returns, and go on with the next request
/// while the connection is kept.
///
/// What is there to be read, and what the system takes of a response
/// at once, is read and written where the task runs, without waiting
/// ([`TcpStreamHandle::read_now`], [`TcpStreamHandle::write_in_turn`]): a
/// request that has arrived is answered without a thread changing
/// hands. Whatever has to be waited for (a request that has not come,
/// a body, a client that takes its response slowly) is an operation of
/// the I/O pool that the task waits for like for any I/O, with the
/// server's time limit as the deadline of the wait. The handler itself
/// may wait as long as it likes (a long poll) without holding a
/// thread.
struct Conn {
    server: Arc<Server>,
    /// The task's own handle: where its failure is read when the
    /// handler fails.
    handle: Arc<TaskHandle>,
    stream: Arc<TcpStreamHandle>,
    /// The client's address, `ip:port` (`[::1]:port` for IPv6): the
    /// `peer` of each request.
    peer: Arc<str>,
    /// The address the client reached, as `peer` is written: the host of
    /// the `url` of a request that names none (HTTP/1.0).
    local: Arc<str>,
    /// Reads the requests; it holds what was read beyond the end of
    /// one. Locked by the operation that reads.
    reader: Arc<Mutex<wire::Reader<Reads>>>,
    /// Bytes of the request that is being waited for have come, as
    /// the reader says ([`wire::Reader::begun`]).
    begun: Arc<AtomicBool>,
    /// The bytes that the reader has had counted for the body of the
    /// request it is reading ([`Held::reserve`]).
    pending: Arc<AtomicUsize>,
    /// Bytes have come since the wait for the next request began
    /// ([`Reads`]).
    heard: Arc<AtomicBool>,
    /// Where the pieces of a body that comes are counted ([`Reads`]).
    arriving: Arc<Mutex<Option<Arc<Progress>>>>,
    /// The connection's place among those that wait for their next
    /// request, while it waits for one.
    idle: Option<Mark>,
    /// The connection as the program's [`Budget`] counts it: `None`
    /// once another task goes on with it.
    opened: Option<Opened>,
    /// How many requests the task has served since it last gave way
    /// (see [`Conn::TURN`]).
    served: usize,
    state: ConnState,
    /// Another task goes on with the connection (see
    /// [`Conn::go_on_in_a_new_task`]): this one leaves it open.
    handed_on: bool,
}

enum ConnState {
    /// The next request is to be read.
    Next,
    /// A request is being read.
    Reading {
        op: crate::vm::IoOp,
        got: Arc<Mutex<Option<Got>>>,
        /// Its head is there, and its body is being read.
        in_body: bool,
        /// The request's place among those whose bodies are coming,
        /// while its body is being read.
        body: Option<Coming>,
        /// Completed when the head is there and a body follows.
        body_follows: Arc<Cell<()>>,
        /// When the wait for the head, or for the body, is over.
        deadline: Option<Duration>,
    },
    /// The request waits for a handler (see [`wire::QUEUED_MAX`]).
    Queued {
        request: Value,
        reply: Reply,
        held: Held,
        waiting: Waiting,
    },
    /// The handler is being called.
    Calling { reply: Reply, called: Called },
    /// A response is to be sent.
    Answering { bytes: Vec<u8>, then: Then },
    /// A response is being sent: its rest is written by an operation
    /// of the pool that waits for the system, with the lock of the
    /// connection's writes. Nothing else is written on the connection
    /// in this state, by the task or when it is abandoned: a writer
    /// that takes its turn ([`TcpStreamHandle::write_in_turn`]) would
    /// wait behind that operation for as long as the client does not
    /// read, on a thread of the scheduler. Every way out of the state
    /// has the operation done, or ends the connection without another
    /// word.
    Sending {
        op: crate::vm::IoOp,
        then: Then,
        unsent: Unsent,
    },
    /// The server has said its last word, a refusal: what the client
    /// still sends is read and dropped. At the limit of connections, it
    /// is closed to make room.
    Draining(crate::vm::IoOp, Mark),
    /// The frame has returned.
    Ended,
}

/// What a step of a connection's task comes to.
enum Go {
    /// A step of the task's frame: it waits, calls or ends.
    Step(Step),
    /// Nothing to wait for: the state it left is gone on with.
    Again,
}

impl Conn {
    /// The end of the task: the connection is closed when the frame
    /// is dropped.
    const END: Go = Go::Step(Step::Done(Value::Unit));

    /// How many requests a connection serves before its task gives
    /// way to the others. A connection whose requests are there
    /// already (sent without waiting for the answers, or as fast as
    /// they are answered) never has to wait, and a request is few
    /// steps of the VM but a parse and two system calls: counted in
    /// steps like a task that computes, such a connection would hold
    /// its worker for milliseconds. Its turn is counted in requests,
    /// whoever answers them: the handler or the server itself.
    const TURN: usize = 8;

    /// The next request, if it need not be waited for: it is among
    /// the bytes read already, or with those that are there to be
    /// read. `None` if it has to be waited for.
    fn at_hand(&mut self) -> Option<Got> {
        let mut reader = self.reader.try_lock()?;
        // (A body that is among the bytes read is held already:
        // nothing is counted for it.)
        let got = |next| Got::of(next, Held(self.server.clone(), 0), &self.peer, &self.local);
        if let Some(next) = reader.buffered() {
            return Some(got(next));
        }
        let mut read = [0u8; 8 * 1024];
        match self.stream.read_now(&mut read)? {
            // The client has closed the connection.
            0 => Some(Got::End),
            n => {
                reader.feed(&read[..n]);
                reader.buffered().map(got)
            }
        }
    }

    /// Do what a read gave asks for: call the handler, or answer. A
    /// stopped server answers nothing more: the connection is closed,
    /// and the client sends the request again elsewhere if it may.
    fn serve(&mut self, vm: &mut Vm, got: Got) -> Go {
        self.served += 1;
        if self.server.stopped() {
            return Conn::END;
        }
        match got {
            Got::Request(request, reply, held) => match self.server.admit() {
                Admitted::Called(called) => self.call(vm, request, reply, held, called),
                // As many handlers as the server calls at a time are
                // being called: the request waits for one, for a while.
                Admitted::Queued(cell) => {
                    let waiting = Waiting {
                        server: self.server.clone(),
                        cell: Some(cell.clone()),
                    };
                    let wait = Wait::new(vec![Arm::Cell(cell)])
                        .deadline(vm.runtime.io.deadline_after(wire::QUEUED_TIME));
                    self.state = ConnState::Queued {
                        request,
                        reply,
                        held,
                        waiting,
                    };
                    Go::Step(Step::park(wait))
                }
                // And as many requests wait as may.
                Admitted::Full => self.unavailable(vm, reply),
            },
            Got::Answered(status, reply) => {
                let bytes = plain_response(vm, status, reply);
                self.send(vm, bytes, reply.then())
            }
            Got::Refused(status) => {
                let bytes = plain_response(vm, status, Reply::LAST);
                self.send(vm, bytes, Then::Drain)
            }
            // Nothing more comes.
            Got::End => Conn::END,
        }
    }

    /// Call the handler with `request`, with the place `called`.
    fn call(
        &mut self,
        vm: &mut Vm,
        request: Value,
        reply: Reply,
        held: Held,
        called: Called,
    ) -> Go {
        // The body is the handler's now.
        drop(held);
        self.state = ConnState::Calling { reply, called };
        Go::Step(vm.call(self.server.handler.clone(), [request]))
    }

    /// Answer 503: no handler for the request.
    fn unavailable(&mut self, vm: &mut Vm, reply: Reply) -> Go {
        let bytes = plain_response(vm, 503, reply);
        self.send(vm, bytes, reply.then())
    }

    /// Read the next request: the task waits for it.
    ///
    /// The wait has a deadline, [`wire::REQUEST_TIME`] for the head,
    /// and when the reader says that the head is there and a body
    /// follows, a new one for the body ([`wire::TRANSFER_TIME`]). A
    /// deadline that passes ends the task's wait, and with it the
    /// read: the connection is shut down (see `IoOp`'s `Drop`).
    fn read(&mut self, vm: &mut Vm) -> Step {
        // The task waits: its turn is over.
        self.served = 0;
        // It waits for its next request, which may be long: at the
        // limit of connections, one that has waited longest and had
        // nothing of it is closed.
        self.heard.store(false, Ordering::SeqCst);
        let idle = Doing::Idle {
            begun: self.begun.clone(),
            heard: self.heard.clone(),
            since: std::time::Instant::now(),
        };
        self.idle = Some(self.mark(idle));
        let got: Arc<Mutex<Option<Got>>> = Arc::default();
        let body_follows: Arc<Cell<()>> = Cell::new();
        let (reader, stream, stopped) = (
            self.reader.clone(),
            self.stream.clone(),
            self.stream.clone(),
        );
        let (result, announced) = (got.clone(), body_follows.clone());
        let (server, pending) = (self.server.clone(), self.pending.clone());
        let (peer, local) = (self.peer.clone(), self.local.clone());
        let scheduler = vm.scheduler().clone();
        let op = vm.io_op(
            not_served,
            Leave::interrupts(move |_| stopped.shut_down()),
            move |_| {
                let mut before_body = |waits: bool| {
                    let _ = announced.complete((), scheduler.wake());
                    // The interim response is written like everything
                    // that the connection's task writes itself: what
                    // the system takes at once. The task may have its
                    // last word to say meanwhile, and waits for this
                    // write to say it. A client that waits takes these
                    // bytes at once. Where the system takes none of
                    // them (its buffer is full of earlier responses
                    // that the client has not read, or the task has
                    // ended the writes), nothing stands on the
                    // connection and nothing is owed: a server may
                    // leave the interim response out, and the request
                    // is read on. Where it takes a part of them, half
                    // an interim response would stand before whatever
                    // came next: the connection has been shut down
                    // (`write_whole_in_turn`), and the request ends
                    // here.
                    match waits {
                        false => Ok(()),
                        true => match stream.write_whole_in_turn(wire::CONTINUE) {
                            Taken::All | Taken::Nothing => Ok(()),
                            Taken::Part => Err(std::io::Error::other(
                                "the client took a part of the interim response",
                            )),
                        },
                    }
                };
                let next = reader.lock().next(&mut before_body);
                // What the reader had counted for the body.
                let held = Held(server, pending.swap(0, Ordering::AcqRel));
                *result.lock() = Some(Got::of(next, held, &peer, &local));
                Value::Unit
            },
        );
        let deadline = vm.runtime.io.deadline_after(wire::REQUEST_TIME);
        let mut wait = op.wait(vm, Limit::None).deadline(deadline);
        wait.arms.push(Arm::Cell(body_follows.clone()));
        wait.arms.push(Arm::Cell(self.server.drain_begun.clone()));
        self.state = ConnState::Reading {
            op,
            got,
            in_body: false,
            body: None,
            body_follows,
            deadline,
        };
        Step::park(wait)
    }

    /// Send `bytes`, and go on with `then`. What the system takes at
    /// once is written here; if that is not all of it, the task waits
    /// until the client has taken the rest, for at most
    /// [`wire::TRANSFER_TIME`].
    fn send(&mut self, vm: &mut Vm, bytes: Vec<u8>, then: Then) -> Go {
        // Of a large answer, the system holds little that it has not
        // sent: the writes of its pieces return as the client takes
        // what came before, and so show how it reads.
        if bytes.len() > SEND_PIECE {
            let _ = self.stream.hold_unsent_at_most(SEND_PIECE);
        }
        let written = self.stream.write_in_turn(&bytes);
        if written == bytes.len() {
            return self.sent(vm, then);
        }
        // A task that was cancelled meanwhile (the server has ended)
        // waits for nothing more.
        if self.handle.is_cancelled() {
            return Conn::END;
        }
        // The rest waits in the server until the client takes it, and
        // the response with it (the operation holds all of its bytes):
        // with every response that waits so, within the room.
        let unsent = Unsent::hold(
            &self.server.budget,
            &self.stream,
            self.place(),
            bytes.len(),
            written,
        );
        let (stream, stopped, progress) =
            (self.stream.clone(), self.stream.clone(), unsent.progress());
        // Written in pieces, each seen as the client takes it: at the
        // room's end, and at the limit of connections, a client that
        // reads its answer is not the one closed.
        let op = vm.io_op(
            not_served,
            Leave::interrupts(move |_| stopped.shut_down()),
            move |_| {
                for piece in bytes[written..].chunks(SEND_PIECE) {
                    if stream.write_all(piece).is_err() {
                        return Value::Bool(false);
                    }
                    progress.took(std::time::Instant::now());
                }
                Value::Bool(true)
            },
        );
        let wait = op.wait(vm, Limit::Own(wire::TRANSFER_TIME));
        self.state = ConnState::Sending { op, then, unsent };
        Go::Step(Step::park(wait))
    }

    /// A response has been sent.
    fn sent(&mut self, vm: &mut Vm, then: Then) -> Go {
        match then {
            Then::Next => {
                self.state = ConnState::Next;
                Go::Again
            }
            Then::Close => Conn::END,
            Then::Drain => Go::Step(self.drain(vm)),
        }
    }

    /// The server has said its last word on the connection, a refusal,
    /// while the client may still be sending: tell the client that
    /// nothing more comes, and read what it sends until it stops, for
    /// at most [`wire::REFUSAL_TIME`]. Then the connection is closed.
    fn drain(&mut self, vm: &mut Vm) -> Step {
        let (stream, stopped) = (self.stream.clone(), self.stream.clone());
        let op = vm.io_op(
            not_served,
            Leave::interrupts(move |_| stopped.shut_down()),
            move |_| {
                stream.end_writes();
                let mut dropped = [0u8; 8 * 1024];
                while matches!(stream.read(&mut dropped), Ok(n) if n > 0) {}
                Value::Unit
            },
        );
        let wait = op.wait(vm, Limit::Own(wire::REFUSAL_TIME));
        self.state = ConnState::Draining(op, self.mark(Doing::Refused));
        Step::park(wait)
    }

    /// The connection's entry among those that may be closed to make
    /// room, as `doing`.
    fn mark(&self, doing: Doing) -> Mark {
        Mark::new(&self.server.budget, &self.stream, self.place(), doing)
    }

    /// The connection's place among those open ([`Opened::handed`]).
    fn place(&self) -> Arc<AtomicBool> {
        (self.opened.as_ref()).map_or_else(Default::default, Opened::handed)
    }

    /// The handler failed, and its task with it. The request is
    /// answered 500, and the connection is as usable as after any
    /// response: a new task takes it over, sends the answer and goes
    /// on. `false` if there is none (the server has ended, or the
    /// program has).
    fn go_on_in_a_new_task(&mut self, vm: &mut Vm, reply: Reply) -> bool {
        let id = vm.next_task_id();
        let handle = Arc::new(TaskHandle::with_owner(id, self.server.owner));
        {
            let mut conns = self.server.conns.lock();
            let Some(conns) = conns.as_mut() else {
                return false;
            };
            conns.remove(&self.handle.id);
            conns.insert(id, handle.clone());
        }
        let mut child = vm.spawn_child();
        child.spawned = true;
        child.push_native_frame(Box::new(Conn {
            server: self.server.clone(),
            handle: handle.clone(),
            stream: self.stream.clone(),
            peer: self.peer.clone(),
            local: self.local.clone(),
            reader: self.reader.clone(),
            begun: self.begun.clone(),
            pending: self.pending.clone(),
            heard: self.heard.clone(),
            arriving: self.arriving.clone(),
            idle: None,
            opened: self.opened.take(),
            served: 0,
            state: ConnState::Answering {
                bytes: plain_response(vm, 500, reply),
                then: reply.then(),
            },
            handed_on: false,
        }));
        // From here the connection is the new task's, which closes it
        // if it cannot be started.
        self.handed_on = true;
        vm.scheduler().submit(id, child, handle).is_ok()
    }
}

impl Conn {
    /// Go on from the state the task is in. `input` is what the
    /// handler returned, where it was called.
    fn go(&mut self, vm: &mut Vm, input: Value) -> Result<Go, VmError> {
        // A wait for the next request is over, whatever it gave.
        self.idle = None;
        Ok(match std::mem::replace(&mut self.state, ConnState::Ended) {
            // A task that was cancelled, or whose server was stopped,
            // serves no further request.
            ConnState::Next if self.handle.is_cancelled() || self.server.stopped() => Conn::END,
            // The server drains: the request answered was the last one.
            ConnState::Next if self.server.draining() => Conn::END,
            // Its turn is over: the other tasks have theirs before the
            // next request of this connection.
            ConnState::Next if self.served >= Conn::TURN => {
                self.served = 0;
                self.state = ConnState::Next;
                Go::Step(Step::Yield)
            }
            ConnState::Next => match self.at_hand() {
                Some(got) => self.serve(vm, got),
                None => Go::Step(self.read(vm)),
            },
            ConnState::Reading {
                op,
                got,
                in_body,
                body,
                body_follows,
                deadline,
            } => match vm.woken()? {
                // The server drains. A connection that waits for a request
                // ends; one whose request has begun to come reads it on,
                // in the time it had (what is left of the head's, or the
                // body's), and it is answered.
                Fired::Arm(2, _) => match on_drain(in_body, self.begun.load(Ordering::SeqCst)) {
                    OnDrain::End => {
                        drop(op);
                        Conn::END
                    }
                    OnDrain::ReadOn => {
                        let mut wait = op.wait(vm, Limit::None).deadline(deadline);
                        if !in_body {
                            wait.arms.push(Arm::Cell(body_follows.clone()));
                        }
                        self.state = ConnState::Reading {
                            op,
                            got,
                            in_body,
                            body,
                            body_follows,
                            deadline,
                        };
                        Go::Step(Step::park(wait))
                    }
                },
                // The head is there: the body has its own time. At the
                // limit of connections, one whose client sends nothing
                // of it is closed to make room.
                Fired::Arm(1, _) if !in_body => {
                    let deadline = vm.runtime.io.deadline_after(wire::TRANSFER_TIME);
                    let wait = op.wait(vm, Limit::None).deadline(deadline);
                    let body = Coming::new(
                        &self.server.budget,
                        &self.stream,
                        self.place(),
                        &self.arriving,
                    );
                    self.state = ConnState::Reading {
                        op,
                        got,
                        in_body: true,
                        body: Some(body),
                        body_follows,
                        deadline,
                    };
                    Go::Step(Step::park(wait))
                }
                Fired::Arm(..) => {
                    drop((op, body));
                    let got = got.lock().take();
                    match got {
                        Some(got) => self.serve(vm, got),
                        // Nothing could read it.
                        None => Conn::END,
                    }
                }
                // The request did not come in time. A connection that
                // sent nothing of one is closed. A request that had
                // begun is answered, and the read goes on for a moment
                // as after a refusal: its bytes are dropped.
                Fired::Deadline => match in_body || self.begun.load(Ordering::SeqCst) {
                    false => Conn::END,
                    true => {
                        let bytes = plain_response(vm, 408, Reply::LAST);
                        // The last word and the end of the writes are
                        // one turn: after the interim response, if the
                        // reader's thread is writing it, and with
                        // nothing between the two. An interim response
                        // that the reader's thread comes to write
                        // later finds the writes ended and is left
                        // out: the reader reads on, and the client is
                        // heard out.
                        let _ = self.stream.write_last_in_turn(&bytes);
                        let wait = op.wait(vm, Limit::Own(wire::REFUSAL_TIME));
                        self.state = ConnState::Draining(op, self.mark(Doing::Refused));
                        Go::Step(Step::park(wait))
                    }
                },
            },
            // A handler was handed to the request, or its time to wait
            // is over (or both at once: the handler counts).
            ConnState::Queued {
                request,
                reply,
                held,
                mut waiting,
            } => {
                vm.woken()?;
                match waiting.settle() {
                    Some(called) => self.call(vm, request, reply, held, called),
                    None => self.unavailable(vm, reply),
                }
            }
            ConnState::Calling { reply, called } => {
                // The handler has returned.
                drop(called);
                // (A server that drains, or was stopped, closes the
                // connection after it, and tells the client so.)
                let reply = match self.server.draining() || self.server.stopped() {
                    true => Reply {
                        close: true,
                        keep_alive: false,
                        ..reply
                    },
                    false => reply,
                };
                let bytes = handler_response(vm, &input, reply);
                self.send(vm, bytes, reply.then())
            }
            ConnState::Answering { bytes, then } => self.send(vm, bytes, then),
            ConnState::Sending { op, then, unsent } => {
                let sent = matches!(op.outcome(&vm.woken()?), Some(Value::Bool(true)));
                drop((op, unsent));
                match sent {
                    true => self.sent(vm, then),
                    // The client did not take the response.
                    false => Conn::END,
                }
            }
            // The client has stopped sending, or its time is over.
            ConnState::Draining(op, refused) => {
                vm.woken()?;
                drop((op, refused));
                Conn::END
            }
            ConnState::Ended => {
                return Err(VmError::internal(
                    "the task of an HTTP connection was resumed after its end",
                ));
            }
        })
    }
}

impl crate::vm::Native for Conn {
    fn name(&self) -> &str {
        "http.serve"
    }

    fn resume(&mut self, vm: &mut Vm, input: Value) -> Result<Step, VmError> {
        let mut input = Some(input);
        loop {
            match self.go(vm, input.take().unwrap_or(Value::Unit))? {
                Go::Step(step) => return Ok(step),
                Go::Again => {}
            }
        }
    }

    fn abandon(&mut self, vm: &mut Vm) {
        // The task ends in the middle: the handler failed, or the task
        // was stopped with the server, or dropped with the VM. A
        // request that is in flight is answered; nothing here waits
        // for the system, so the answer is what the system takes at
        // once, in its turn behind an interim response that the
        // reader's thread is writing (`write_in_turn`). (A program
        // that fails under `silt run` ends as a process: nothing runs
        // here then, and its connections are just closed.)
        let unavailable = Reply::LAST;
        match std::mem::replace(&mut self.state, ConnState::Ended) {
            ConnState::Calling { reply, called } => {
                drop(called);
                let failure = match self.handle.try_get() {
                    Some(Err(e)) if !self.handle.is_cancelled() => Some(e),
                    _ => None,
                };
                let Some(e) = failure else {
                    let bytes = plain_response(vm, 503, unavailable);
                    let _ = self.stream.write_in_turn(&bytes);
                    return;
                };
                // The failure is read here: it is logged, and not
                // reported as a failure that nothing read. Not a test's
                // `process.exit`: that fails the test, as a failure that
                // nothing read does.
                if !e.exit_in_a_test {
                    self.handle.mark_read();
                    // Security: do NOT include VmError details (call
                    // stack, line numbers, panic payload) in the response
                    // body — that leaks implementation details and
                    // potentially sensitive values across the security
                    // boundary (MED-1). Log to the host's stderr instead.
                    vm.runtime.io.err(&format!(
                        "http.serve: handler error: {}\n",
                        log_text(&e.message)
                    ));
                }
                if !self.go_on_in_a_new_task(vm, reply) && !self.handed_on {
                    let bytes = plain_response(vm, 500, unavailable);
                    let _ = self.stream.write_in_turn(&bytes);
                }
            }
            // The answer that a task took over and could not send.
            ConnState::Answering { bytes, .. } => {
                let _ = self.stream.write_in_turn(&bytes);
            }
            ConnState::Reading { in_body: true, .. } | ConnState::Queued { .. } => {
                let bytes = plain_response(vm, 503, unavailable);
                let _ = self.stream.write_in_turn(&bytes);
            }
            // Nothing is in flight: between requests, or the response
            // is on its way. (Nothing may be written in that case: see
            // `ConnState::Sending`.)
            _ => {}
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if self.handed_on {
            return;
        }
        // An operation in flight first: it is given up with the
        // connection.
        self.state = ConnState::Ended;
        self.idle = None;
        self.stream.shut_down();
        let left = match self.server.conns.lock().as_mut() {
            Some(conns) => {
                conns.remove(&self.handle.id);
                conns.len()
            }
            None => 0,
        };
        // A server that waits for room for a connection has it.
        self.opened = None;
        // The last connection of a server that drains: the drain is over.
        if left == 0 && self.server.draining() {
            self.server.complete(&self.server.drained);
        }
    }
}

/// `http.serve` itself, in the task that called it: accept a
/// connection, start its task, accept the next. It ends when its listener
/// is closed (it returns), or when its task does (cancelled, or dropped at
/// the end of the program), and the connections with it.
struct Serve {
    server: Arc<Server>,
    listener: Arc<TcpListenerHandle>,
    /// This server's mark on the listener.
    token: u64,
    scheduler: std::sync::Weak<crate::scheduler::Scheduler>,
    state: ServeState,
    /// When it was last said on stderr that an accept failed: again
    /// after [`TELL_AGAIN`] at the earliest.
    told: Option<std::time::Instant>,
}

/// How long a server says nothing more of accepts that fail after it has
/// said that one did: a flood of connections that takes every descriptor
/// writes no line for each.
const TELL_AGAIN: Duration = Duration::from_secs(60);

enum ServeState {
    Start,
    /// An accept is in flight: the operation of a `tcp.accept`.
    Accepting(crate::vm::IoOp),
    /// An accept failed, or there is no room for a connection: the next
    /// accept comes when one ends, or after [`wire::ACCEPT_RETRY`].
    Retrying,
    /// The listener was closed: the server waits for the requests in
    /// flight to be answered, then returns.
    Draining,
}

impl Serve {
    /// Start the task of a connection, which has its place among those
    /// open (`opened`).
    fn connection(&mut self, vm: &mut Vm, stream: Arc<TcpStreamHandle>, opened: Opened) {
        let id = vm.next_task_id();
        let handle = Arc::new(TaskHandle::with_owner(id, self.server.owner));
        if let Some(conns) = self.server.conns.lock().as_mut() {
            conns.insert(id, handle.clone());
        }
        let mut child = vm.spawn_child();
        child.spawned = true;
        let pending = Arc::new(AtomicUsize::new(0));
        let heard = Arc::new(AtomicBool::new(false));
        let (server, counted) = (self.server.clone(), pending.clone());
        let arriving = Arc::new(Mutex::new(None));
        let reads = Reads(stream.clone(), heard.clone(), arriving.clone());
        let reader =
            wire::Reader::with_room(reads, move |bytes| Held::reserve(&server, &counted, bytes));
        let begun = reader.begun();
        // (A connection whose address cannot be read, already reset by
        // its client, has an empty one: it reads nothing either.)
        let peer: Arc<str> = match stream.peer_addr() {
            Ok(addr) => super::tcp::canonical(addr).to_string().into(),
            Err(_) => "".into(),
        };
        let local: Arc<str> = match stream.local_addr() {
            Ok(addr) => super::tcp::canonical(addr).to_string().into(),
            Err(_) => "".into(),
        };
        child.push_native_frame(Box::new(Conn {
            peer,
            local,
            server: self.server.clone(),
            handle: handle.clone(),
            reader: Arc::new(Mutex::new(reader)),
            begun,
            pending,
            heard,
            arriving,
            idle: None,
            opened: Some(opened),
            served: 0,
            stream,
            state: ConnState::Next,
            handed_on: false,
        }));
        // A task that cannot be started (the program has as many as it
        // may have) is dropped, and its connection closed.
        let _ = vm.scheduler().submit(id, child, handle);
    }
}

impl Serve {
    /// The server has as many connections as it keeps, and none waits
    /// for a request, or an accept failed: it accepts again when one ends
    /// (`room`), and looks again after [`wire::ACCEPT_RETRY`] (a
    /// connection may have come to wait, or the listener been closed).
    fn wait_for_room(&mut self, vm: &mut Vm, room: Arc<Cell<()>>) -> Step {
        self.state = ServeState::Retrying;
        let wait = Wait::new(vec![Arm::Cell(room)])
            .deadline(vm.runtime.io.deadline_after(wire::ACCEPT_RETRY));
        Step::park(wait)
    }
}

impl crate::vm::Native for Serve {
    fn name(&self) -> &str {
        "http.serve"
    }

    fn resume(&mut self, vm: &mut Vm, _input: Value) -> Result<Step, VmError> {
        match std::mem::replace(&mut self.state, ServeState::Start) {
            ServeState::Start => {}
            ServeState::Retrying => {
                vm.woken()?;
            }
            // Every connection has ended.
            ServeState::Draining => {
                vm.woken()?;
                return Ok(Step::Done(Value::Unit));
            }
            ServeState::Accepting(op) => {
                let fired = vm.woken()?;
                // A server whose task was cancelled takes no connection
                // more, though the task still runs for some steps: the
                // one its accept was given is left with the operation,
                // which hands it back to the listener for the next
                // accept or the next server. The task ends in the wait
                // it begins here.
                if vm.takes_nothing_new() {
                    drop(op);
                    return Ok(Step::park(Vm::no_wait()));
                }
                let accepted = op.outcome(&fired);
                drop(op);
                let stream = match &accepted {
                    Some(Value::Variant(accepted)) if accepted.is(bv::OK) => {
                        match accepted.fields() {
                            [Value::TcpStream(stream)] => Some(stream.clone()),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                let Some(stream) = stream else {
                    // The listener was closed: the server takes no
                    // connection more, and returns when the requests in
                    // flight have been answered. (A task cancelled
                    // meanwhile ends it at once, see `Drop`.)
                    if self.listener.is_closed() {
                        if self.server.drain() {
                            return Ok(Step::Done(Value::Unit));
                        }
                        self.state = ServeState::Draining;
                        let wait = Wait::new(vec![Arm::Cell(self.server.drained.clone())]);
                        return Ok(Step::park(wait));
                    }
                    // No descriptor left, no thread for the accept: the
                    // server stays, and tries again when a connection has
                    // ended, or in a moment.
                    let now = std::time::Instant::now();
                    let told = (self.told)
                        .is_some_and(|told| now.saturating_duration_since(told) < TELL_AGAIN);
                    if !told {
                        let why = match &accepted {
                            Some(Value::Variant(refused)) if refused.fields().len() == 1 => {
                                vm.display_value(&refused.fields()[0])
                            }
                            _ => "no value".to_string(),
                        };
                        vm.runtime.io.err(&format!(
                            "http.serve: cannot accept a connection: {why}; trying again\n"
                        ));
                        self.told = Some(now);
                    }
                    let no_descriptor = self.listener.no_descriptor_left();
                    let room = self.server.room_after_a_failed_accept(no_descriptor, now);
                    return Ok(self.wait_for_room(vm, room));
                };
                // At the limit of connections, with none that waits for
                // a request, the client waits in the listener's queue
                // until one ends.
                let opened = match self.server.room_for_one_more(std::time::Instant::now()) {
                    Ok(opened) => opened,
                    Err(room) => {
                        if let Some(socket) = stream.socket() {
                            self.listener.keep(socket);
                        }
                        return Ok(self.wait_for_room(vm, room));
                    }
                };
                self.connection(vm, stream, opened);
                // The accept took what else was ready with it.
                while let Some(ready) = self.listener.take_kept() {
                    let opened = match self.server.room_for_one_more(std::time::Instant::now()) {
                        Ok(opened) => opened,
                        Err(room) => {
                            self.listener.keep(ready);
                            return Ok(self.wait_for_room(vm, room));
                        }
                    };
                    let ready = TcpStreamHandle::plain(vm.next_tcp_id(), ready);
                    self.connection(vm, ready, opened);
                }
            }
        }
        let op = super::tcp::accept_op(vm, &self.listener, true);
        let wait = op.wait(vm, Limit::None);
        self.state = ServeState::Accepting(op);
        Ok(Step::park(wait))
    }
}

/// The server ends with the frame of its `http.serve`, however that
/// ends: its accept is given up as a `tcp.accept` is, the listener is
/// nobody's again, and the tasks of its connections are cancelled (one
/// with a request in flight answers 503, see [`Conn`]'s `abandon`).
impl Drop for Serve {
    fn drop(&mut self) {
        self.state = ServeState::Start;
        self.listener.served_no_more(self.token);
        let conns = self.server.conns.lock().take();
        if let (Some(conns), Some(scheduler)) = (conns, self.scheduler.upgrade()) {
            for handle in conns.values() {
                scheduler.cancel(handle);
            }
        }
    }
}

/// The headers of a request as the program gave them.
fn header_pairs(headers: Map) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(k, v)| Some((<&str>::take(k)?.to_string(), <&str>::take(v)?.to_string())))
        .collect()
}

/// A `Method` argument: its name (`GET`).
struct Method<'a>(&'a str);

impl<'a> Arg<'a> for Method<'a> {
    fn take(value: &'a Value) -> Option<Self> {
        match value {
            Value::Variant(variant) if variant.fields().is_empty() && variant.of(ty::METHOD) => {
                Some(Method(variant.name()))
            }
            _ => None,
        }
    }
}

builtins! {
    fn get(vm, u: typed::Url) -> Result<Step, VmError> {
        let url = Url::clone(u);
        // A request that nobody waits for any more (cancelled, ended
        // by its deadline) is ended: its client is shut down.
        let call = Arc::new(Call::default());
        vm.io("http", http_timeout_err, Leave::closes(call.stop()), move |_| {
            do_http_request_on(client(), &call, "GET", &url, &[], &[], true)
        })
    }

    fn request(vm, method: Method, u: typed::Url, body: Bytes, headers: Map) -> Result<Step, VmError> {
        let (method, url, body) = (method.0.to_string(), Url::clone(u), body.clone());
        let headers = header_pairs(headers);
        let call = Arc::new(Call::default());
        vm.io("http", http_timeout_err, Leave::closes(call.stop()), move |_| {
            do_http_request_on(client(), &call, &method, &url, &body, &headers, true)
        })
    }

    // One request, whose answer is the response, a redirect too: the
    // program follows a redirect itself if it likes.
    fn request_once(vm, method: Method, u: typed::Url, body: Bytes, headers: Map) -> Result<Step, VmError> {
        let (method, url, body) = (method.0.to_string(), Url::clone(u), body.clone());
        let headers = header_pairs(headers);
        let call = Arc::new(Call::default());
        vm.io("http", http_timeout_err, Leave::closes(call.stop()), move |_| {
            do_http_request_on(client(), &call, &method, &url, &body, &headers, false)
        })
    }

    // Serves HTTP on a listener that `tcp.listen` bound. Which
    // interfaces the server is reached on, and on which port, is what
    // was written there.
    fn serve(vm, listener: TcpListener, handler: &Value) -> Result<Step, VmError> {
        // A closed listener has nothing to serve.
        if listener.is_closed() {
            return Ok(Step::Done(Value::Unit));
        }
        // The listener is this server's alone while it serves: two that
        // accept on one listener would take each other's connections.
        let Some(token) = listener.serve(vm.cancelled.clone()) else {
            return Err(VmError::new(
                "http.serve: the listener is already served by another http.serve".into(),
            ));
        };
        Ok(Step::Run(Box::new(Serve {
            server: Arc::new(Server {
                handler: handler.clone(),
                // The tasks of the connections belong to whoever serves.
                owner: vm.scheduler().current_owner(),
                handlers: AtomicUsize::new(0),
                queue: Mutex::default(),
                scheduler: Arc::downgrade(vm.scheduler()),
                draining: AtomicBool::new(false),
                drain_begun: Cell::new(),
                drained: Cell::new(),
                bodies: AtomicUsize::new(0),
                conns: Mutex::new(Some(HashMap::new())),
                budget: program_budget(),
                stops: vm.cancelled.iter().chain(&vm.over).cloned().collect(),
            }),
            listener: listener.clone(),
            token,
            scheduler: Arc::downgrade(vm.scheduler()),
            state: ServeState::Start,
            told: None,
        })))
    }

}

#[cfg(test)]
mod http_response_tests {
    use super::*;

    fn make_response(status: i64) -> Value {
        Value::builtin_record(
            ty::RESPONSE,
            [
                ("status", Value::Int(status)),
                ("body", Value::Bytes(Arc::new(Vec::new()))),
                ("headers", Value::Map(crate::value::Map::new())),
            ],
        )
    }

    /// The records the module builds have the fields of their types,
    /// in the types' order (`Value::builtin_record` says so in a debug
    /// build), and are shown in that order.
    #[test]
    fn the_records_of_the_module_have_their_types_fields() {
        let headers = || {
            let name = Value::string("accept");
            crate::value::Map::from_iter([(name, Value::string("*/*"))])
        };
        let response = make_http_response(204, headers(), vec![0, 0xff, b'd']);
        assert_eq!(
            response.to_string(),
            "Response { status: 204, body: bytes(00 ff 64, length: 3), headers: #{ \"accept\": \"*/*\" } }"
        );
        let (status, body, record) = extract_http_response(&response).expect("a Response");
        assert_eq!((status, body), (204, &[0, 0xff, b'd'][..]));
        assert_eq!(record.fields()[0], Value::Int(204));

        let url = crate::url::parse("http://h:8080/jobs?n=1").expect("a URL");
        let request =
            make_http_request_value(bv::POST, url, headers(), b"go".to_vec(), "[::1]:5000");
        assert_eq!(
            request.to_string(),
            "Request { method: POST, url: <url:http://h:8080/jobs?n=1>, headers: #{ \"accept\": \"*/*\" }, body: bytes(67 6f, length: 2), peer: \"[::1]:5000\" }"
        );
        let Value::Record(record) = &request else {
            panic!("a record");
        };
        let Some(Value::Url(url)) = record.get("url") else {
            panic!("a url field");
        };
        assert_eq!(url.path(), "/jobs");
        assert!(matches!(&record.fields()[1], Value::Url(_)));
    }

    #[test]
    fn test_response_status_out_of_u16_range_rejected() {
        let val = make_response(99999);
        let err = extract_http_response(&val).unwrap_err();
        assert!(
            err.message.contains("out of range") && err.message.contains("99999"),
            "expected 'out of range' error mentioning 99999, got: {}",
            err.message
        );
    }

    #[test]
    fn test_response_status_negative_rejected() {
        let val = make_response(-1);
        let err = extract_http_response(&val).unwrap_err();
        assert!(
            err.message.contains("out of range"),
            "expected out-of-range error for negative status, got: {}",
            err.message
        );
    }

    #[test]
    fn test_response_status_bounds() {
        for status in [200, 404, 599] {
            let val = make_response(status);
            assert_eq!(extract_http_response(&val).unwrap().0 as i64, status);
        }
        // 1xx is no final status; RFC 9110's statuses end at 599.
        for status in [0, 100, 101, 199, 600, 999, 1000, 65535] {
            let val = make_response(status);
            let err = extract_http_response(&val).unwrap_err();
            assert!(
                err.message.contains("out of range"),
                "{status}: {}",
                err.message
            );
        }
    }
}

#[cfg(test)]
mod serve_tests {
    use super::*;
    use crate::runtime::sync::Outcome;
    use crate::vm::Native;
    use std::time::Instant;

    /// The `url` of a request: `http://`, its `Host` (the address reached
    /// when it names none) and its target, in normal form; a target in
    /// absolute form as it is, of `http` only, with a `Host` of the same
    /// host and port; `None`, which the server answers 400, where they make
    /// no URL or two readers could take them differently.
    #[test]
    fn a_request_s_url_is_its_host_and_target() {
        let host = |h: &str| vec![("Host".to_string(), h.to_string())];
        let url = |target: &str, headers: &[(String, String)]| {
            request_url(target, headers, "127.0.0.1:9").map(|u| u.as_str().to_string())
        };
        let some = |text: &str| Some(text.to_string());
        assert_eq!(
            url("/a/../b?x=1", &host("H:8080")),
            some("http://h:8080/b?x=1")
        );
        assert_eq!(url("/x", &[]), some("http://127.0.0.1:9/x"));
        assert_eq!(url("//x/%7e", &host("h")), some("http://h//x/~"));
        assert_eq!(
            url("/users/a%2Fb", &host("[::1]:80")),
            some("http://[::1]/users/a%2Fb")
        );
        // A target in absolute form is that URL, and its Host names the same
        // host and port: the host in any case, port 80 the same as none. An
        // HTTP/1.0 request may have no Host.
        for (target, headers, want) in [
            (
                "http://other.test/x",
                host("other.test"),
                "http://other.test/x",
            ),
            (
                "HTTP://Other.TEST:80/x?q",
                host("OTHER.test"),
                "http://other.test/x?q",
            ),
            (
                "http://other.test/x",
                host("other.test:80"),
                "http://other.test/x",
            ),
            (
                "http://o.test:8080/x",
                host("O.test:8080"),
                "http://o.test:8080/x",
            ),
            ("http://[::1]/x", host("[::1]:80"), "http://[::1]/x"),
            ("http://o.test/x", vec![], "http://o.test/x"),
        ] {
            assert_eq!(url(target, &headers), some(want), "{target} {headers:?}");
        }
        for (target, headers) in [
            // A fragment, in either form.
            ("/x#top", host("h")),
            ("/x?q=1#top", host("h")),
            ("/x#", host("h")),
            ("http://h/x#top", host("h")),
            // Only http in absolute form.
            ("https://h/x", host("h")),
            ("HTTPS://h:443/x", host("h:443")),
            ("ftp://h/x", host("h")),
            ("ws://h/x", host("h")),
            // A Host of another host or port than the target's, or one the
            // server would not take on its own.
            ("http://other.test/x", host("h.test")),
            ("http://h.test:8080/x", host("h.test")),
            ("http://h.test/x", host("h.test:8080")),
            ("http://h.test/x", host("h.test:")),
            ("http://h.test/x", host("u@h.test")),
            ("http://h.test/x", host("h.test/x")),
            ("http://h.test/x", host("")),
            // A user or password, or a Host or target that is no URL.
            ("http://u:p@other.test/x", host("other.test")),
            ("http://u@other.test/x", vec![]),
            ("/x", host("h.test:")),
            ("/x", host("u@h")),
            ("/x", host("h/y")),
            ("/x", host("h?y")),
            ("/x", host("")),
            ("/x", host("0x7f.1")),
            ("/%zz", host("h")),
            ("/caf%E9", host("h")),
            ("h:80", host("h")),
        ] {
            assert_eq!(url(target, &headers), None, "{target} {headers:?}");
        }
        assert_eq!(request_url("/x", &[], ""), None);
    }

    /// A connection of server A on the server's side, and the client's
    /// end of it.
    pub(super) fn connection_of(vm: &mut Vm, server: &Arc<Server>) -> (Conn, std::net::TcpStream) {
        connection_with(vm, server, |addr| {
            std::net::TcpStream::connect(addr).expect("a connection")
        })
    }

    /// [`connection_of`], the client's end connected by `client`.
    pub(super) fn connection_with(
        vm: &mut Vm,
        server: &Arc<Server>,
        client: impl FnOnce(std::net::SocketAddr) -> std::net::TcpStream,
    ) -> (Conn, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let client = client(listener.local_addr().unwrap());
        let (accepted, _) = listener.accept().expect("accepted");
        let stream = TcpStreamHandle::plain(vm.next_tcp_id(), accepted);
        let pending = Arc::new(AtomicUsize::new(0));
        let heard = Arc::new(AtomicBool::new(false));
        let (held_by, counted) = (server.clone(), pending.clone());
        let arriving = Arc::new(Mutex::new(None));
        let reads = Reads(stream.clone(), heard.clone(), arriving.clone());
        let reader =
            wire::Reader::with_room(reads, move |bytes| Held::reserve(&held_by, &counted, bytes));
        let conn = Conn {
            peer: "127.0.0.1:1".into(),
            local: "127.0.0.1:2".into(),
            server: server.clone(),
            handle: Arc::new(TaskHandle::with_owner(vm.next_task_id(), 0)),
            begun: reader.begun(),
            reader: Arc::new(Mutex::new(reader)),
            pending,
            heard,
            arriving,
            idle: None,
            opened: None,
            served: 0,
            stream,
            state: ConnState::Next,
            handed_on: false,
        };
        (conn, client)
    }

    /// A server whose task's stop flag is `stop`.
    pub(super) fn stoppable(stop: &Arc<AtomicBool>) -> Arc<Server> {
        Arc::new(Server {
            handler: Value::Unit,
            owner: 0,
            handlers: AtomicUsize::new(0),
            queue: Mutex::default(),
            scheduler: std::sync::Weak::new(),
            draining: AtomicBool::new(false),
            drain_begun: Cell::new(),
            drained: Cell::new(),
            bodies: AtomicUsize::new(0),
            conns: Mutex::new(Some(HashMap::new())),
            budget: Arc::new(Budget::new(wire::CONNS_MAX)),
            stops: vec![stop.clone()],
        })
    }

    /// All that the client gets until the connection ends.
    pub(super) fn all_of(mut client: std::net::TcpStream) -> String {
        use std::io::Read;
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("a timeout");
        let mut got = Vec::new();
        let _ = client.read_to_end(&mut got);
        String::from_utf8_lossy(&got).into_owned()
    }

    /// The race of a server stopped while a client keeps a connection to
    /// it, made certain: the task that served (server A) was stopped,
    /// but its frame has not ended, so the task of the connection was
    /// not cancelled; the client's next request comes on the kept
    /// connection, meant for the server that serves the listener now (B).
    /// A's connection answers nothing and is closed: the client sends a
    /// GET again on a new connection, which B accepts. (Before, A's
    /// handler answered it.)
    #[test]
    fn a_stopped_server_answers_no_request_on_a_kept_connection() {
        use std::io::Write;
        let mut vm = Vm::new(crate::HostIo::process());
        let stop = Arc::new(AtomicBool::new(false));
        let server = stoppable(&stop);
        let (mut conn, mut client) = connection_of(&mut vm, &server);
        stop.store(true, Ordering::SeqCst);
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: h\r\n\r\n")
            .expect("the request");
        // The request is there to be read when the task runs.
        std::thread::sleep(Duration::from_millis(100));
        assert!(!conn.handle.is_cancelled());
        let step = conn.resume(&mut vm, Value::Unit);
        assert!(matches!(step, Ok(Step::Done(_))), "the connection went on");
        drop(conn);
        assert_eq!(all_of(client), "", "a stopped server answered");
    }

    /// A request whose handler runs when its server is stopped is
    /// answered, and the answer says `connection: close`: the client
    /// sends nothing more on the connection.
    #[test]
    fn a_request_handled_when_its_server_stops_is_answered_with_connection_close() {
        let mut vm = Vm::new(crate::HostIo::process());
        let stop = Arc::new(AtomicBool::new(false));
        let server = stoppable(&stop);
        let (mut conn, client) = connection_of(&mut vm, &server);
        let Admitted::Called(called) = server.admit() else {
            panic!("a free handler");
        };
        let reply = Reply {
            close: false,
            keep_alive: false,
            head_only: false,
        };
        conn.state = ConnState::Calling { reply, called };
        stop.store(true, Ordering::SeqCst);
        let response = make_http_response(200, header_map(Vec::new()), b"A".to_vec());
        let step = conn.resume(&mut vm, response);
        assert!(matches!(step, Ok(Step::Done(_))), "the connection was kept");
        drop(conn);
        let got = all_of(client).to_ascii_lowercase();
        assert!(got.starts_with("http/1.1 200"), "{got}");
        assert!(got.contains("\r\nconnection: close\r\n"), "{got}");
        assert!(got.ends_with("\r\n\r\na"), "{got}");
    }

    /// A server whose task was cancelled just as its accept was given
    /// a connection takes nothing: the task still runs for some steps,
    /// and a server that took the connection then would start a task
    /// for it and end, and the client would find its connection closed.
    /// The connection stays with the listener, for the next accept or
    /// the next server; no task is started for it.
    #[test]
    fn a_cancelled_server_leaves_an_accepted_connection_to_the_listener() {
        let mut vm = Vm::new(crate::HostIo::process());
        let bound = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let addr = bound.local_addr().expect("its address");
        let listener = Arc::new(TcpListenerHandle::new(0, bound));
        let flag = Arc::new(AtomicBool::new(false));
        let token = listener
            .serve(Some(flag.clone()))
            .expect("nobody serves it");
        // The server's accept is given a client's connection, and is
        // over. (Its value comes before its thread is done with it: a
        // cancel in between leaves the connection to that thread, which
        // gives it to the listener a moment later.)
        let op = super::super::tcp::accept_op(&mut vm, &listener, true);
        let _client = std::net::TcpStream::connect(addr).expect("a connection");
        let limit = Instant::now() + Duration::from_secs(10);
        while !op.finished() {
            assert!(Instant::now() < limit, "the accept did not return");
            std::thread::sleep(Duration::from_millis(1));
        }
        let server = Arc::new(Server {
            handler: Value::Unit,
            owner: 0,
            handlers: AtomicUsize::new(0),
            queue: Mutex::default(),
            scheduler: Arc::downgrade(vm.scheduler()),
            draining: AtomicBool::new(false),
            drain_begun: Cell::new(),
            drained: Cell::new(),
            bodies: AtomicUsize::new(0),
            conns: Mutex::new(Some(HashMap::new())),
            budget: Arc::new(Budget::new(wire::CONNS_MAX)),
            stops: Vec::new(),
        });
        let mut serve = Serve {
            server: server.clone(),
            listener: listener.clone(),
            token,
            scheduler: Arc::downgrade(vm.scheduler()),
            state: ServeState::Accepting(op),
            told: None,
        };
        // The cancel comes before the task runs again.
        flag.store(true, Ordering::SeqCst);
        vm.cancelled = Some(flag);
        vm.woken = Some(Fired::Arm(0, Outcome::Done));
        let step = serve.resume(&mut vm, Value::Unit);
        assert!(matches!(step, Ok(Step::Park(_))), "the server went on");
        let started = server.conns.lock().as_ref().map(HashMap::len);
        assert_eq!(started, Some(0), "a task was started for the connection");
        assert!(
            listener.take_kept().is_some(),
            "the connection is not the listener's"
        );
    }
}

#[cfg(test)]
mod proxy_tests {
    use super::*;
    use std::io::{BufRead, Write};

    fn proxies(vars: &[(&str, &str)]) -> Proxies {
        let vars: HashMap<String, String> = (vars.iter())
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Proxies::of(|name| vars.get(name).cloned())
    }

    /// The proxy a request to `url` goes through, as `host:port`.
    fn through(proxies: &Proxies, url: &str) -> Option<String> {
        match proxies.of_url(&url_of(url)) {
            Ok(proxy) => proxy.map(|proxy| format!("{}:{}", proxy.host(), proxy.port())),
            Err(why) => Some(why),
        }
    }

    /// A SOCKS proxy in the variable picked for a request refuses the
    /// request: the client speaks no SOCKS, and does not go around it,
    /// nor on to a later variable. A host that `NO_PROXY` names is
    /// reached without it.
    #[test]
    fn a_socks_proxy_refuses_the_requests_it_would_carry() {
        let socks = proxies(&[
            ("all_proxy", "socks5://127.0.0.1:1"),
            ("ALL_PROXY", "http://p.test:1"),
            ("HTTPS_PROXY", "socks://s.test:2"),
            ("NO_PROXY", "direct.test"),
        ]);
        assert_eq!(
            through(&socks, "http://a.test/").as_deref(),
            Some("all_proxy: a socks proxy is not supported")
        );
        assert_eq!(
            through(&socks, "https://a.test/").as_deref(),
            Some("HTTPS_PROXY: a socks proxy is not supported")
        );
        assert_eq!(through(&socks, "http://direct.test/"), None);
        let socks4 = proxies(&[("http_proxy", "socks4://127.0.0.1:1")]);
        assert_eq!(
            through(&socks4, "http://a.test/").as_deref(),
            Some("http_proxy: a socks proxy is not supported")
        );
        assert_eq!(through(&socks4, "https://a.test/"), None);
        assert_eq!(
            http_error_tests::failure(&proxy_refused("ALL_PROXY: why".to_string())),
            "Connect(ALL_PROXY: why)"
        );
    }

    /// A variable that holds no proxy's URL refuses the requests it would
    /// carry, a port that is none among them: they go neither to another
    /// port of the proxy (on 0.62.0 to port 80, with the password) nor to
    /// a later variable's proxy nor without one. The error says nothing of
    /// the value. A host that `NO_PROXY` names is reached all the same.
    #[test]
    fn a_value_that_is_no_proxy_s_url_refuses_the_requests_it_would_carry() {
        for value in [
            "http://user:s3cret@h.test:99999",
            "http://user:s3cret@h.test:70000",
            "http://user:s3cret@h.test:x",
            "http://user:s3cret@h.test:0",
            "user:s3cret@h.test:",
            "http://user:s3cret/x@h.test:1",
            "http://user:12345678/x@h.test:1",
            "http://user:s3@cret@h.test:1",
            "http://user:s3%cret@h.test:1",
            "http://",
            "ftp://h.test:1",
        ] {
            let bad = proxies(&[
                ("http_proxy", value),
                ("ALL_PROXY", "http://all.test:1"),
                ("NO_PROXY", "direct.test"),
            ]);
            let refused = format!("http_proxy: {NO_PROXY_URL}");
            assert_eq!(through(&bad, "http://a.test/"), Some(refused), "{value}");
            assert_eq!(through(&bad, "http://direct.test/"), None, "{value}");
            let https = through(&bad, "https://a.test/");
            assert_eq!(https.as_deref(), Some("all.test:1"), "{value}");
        }
        for (value, at) in [
            ("http://h.test:3128", "h.test:3128"),
            ("http://h.test:3128/", "h.test:3128"),
            ("HTTP://H.test", "h.test:80"),
            ("https://h.test", "h.test:443"),
            ("h.test:3128", "h.test:3128"),
            ("h.test", "h.test:80"),
            ("http://[::1]:3128", "[::1]:3128"),
        ] {
            let good = proxies(&[("http_proxy", value)]);
            let through = through(&good, "http://a.test/");
            assert_eq!(through.as_deref(), Some(at), "{value}");
        }
        // The text says how the characters that end a user or password are
        // written: so written, each reaches the proxy as itself.
        for sign in ["@", "%", "/", "?", "#"] {
            let (_, forms) =
                (NO_PROXY_URL.split_once("in a user or password write ")).expect("the forms");
            let form = (forms.split(", "))
                .filter_map(|form| form.split_once(" for "))
                .find_map(|(written, of)| of.contains(sign).then_some(written))
                .expect("the text names its form");
            let value = format!("http://us{form}er:p{form}w@h.test:3128");
            let named = proxies(&[("http_proxy", &value)]);
            let Ok(Some(proxy)) = named.of_url(&url_of("http://a.test/")) else {
                panic!("no proxy: {value}");
            };
            let (user, password) = (format!("us{sign}er"), format!("p{sign}w"));
            assert_eq!(proxy.username(), Some(&*user), "{value}");
            assert_eq!(proxy.password(), Some(&*password), "{value}");
        }
    }

    /// An IPv6 address in `NO_PROXY` is the same written bare or in
    /// brackets, as a URL writes it.
    #[test]
    fn an_ipv6_address_in_no_proxy_may_be_in_brackets() {
        for no_proxy in ["::1", "[::1]", "x.test, [::1] "] {
            let direct = proxies(&[("ALL_PROXY", "http://p.test:1"), ("NO_PROXY", no_proxy)]);
            assert_eq!(through(&direct, "http://[::1]:8/"), None, "{no_proxy}");
            assert!(
                through(&direct, "http://[2001:db8::1]:8/").is_some(),
                "{no_proxy}"
            );
        }
    }

    /// The proxy of a request is picked by its URL's scheme, as curl
    /// does: `http_proxy` or `HTTP_PROXY` for `http`, `https_proxy` or
    /// `HTTPS_PROXY` for `https`, `all_proxy` or `ALL_PROXY` where the
    /// scheme's own is not set (empty is not set); a host that `no_proxy`
    /// or `NO_PROXY` names goes without.
    #[test]
    fn the_proxy_is_picked_by_the_scheme_as_curl_does() {
        let none = proxies(&[]);
        assert_eq!(through(&none, "http://a.test/"), None);
        assert_eq!(through(&none, "https://a.test/"), None);
        let https_only = proxies(&[("HTTPS_PROXY", "http://s.test:3128")]);
        assert_eq!(through(&https_only, "http://a.test/"), None);
        assert_eq!(
            through(&https_only, "https://a.test/").as_deref(),
            Some("s.test:3128")
        );
        let http_only = proxies(&[("http_proxy", "http://h.test:8080")]);
        assert_eq!(
            through(&http_only, "http://a.test/").as_deref(),
            Some("h.test:8080")
        );
        assert_eq!(through(&http_only, "https://a.test/"), None);
        let all = proxies(&[
            ("ALL_PROXY", "http://all.test:1"),
            ("HTTP_PROXY", "http://h.test:2"),
        ]);
        assert_eq!(through(&all, "http://a.test/").as_deref(), Some("h.test:2"));
        assert_eq!(
            through(&all, "https://a.test/").as_deref(),
            Some("all.test:1")
        );
        // The lower case first; an empty one is not set.
        let cased = proxies(&[
            ("https_proxy", "http://lower.test:1"),
            ("HTTPS_PROXY", "http://upper.test:2"),
            ("http_proxy", ""),
            ("HTTP_PROXY", " "),
            ("all_proxy", "http://all.test:3"),
        ]);
        assert_eq!(
            through(&cased, "https://a.test/").as_deref(),
            Some("lower.test:1")
        );
        assert_eq!(
            through(&cased, "http://a.test/").as_deref(),
            Some("all.test:3")
        );
        // The hosts that go without.
        let direct = proxies(&[
            ("ALL_PROXY", "http://p.test:1"),
            (
                "NO_PROXY",
                "localhost, .internal.test,*.corp.test,10.*,192.168.,::1",
            ),
        ]);
        for (url, proxied) in [
            ("http://localhost:9/", false),
            ("http://LOCALHOST/", false),
            ("http://x.internal.test/", false),
            ("http://internal.test/", true),
            ("https://a.b.corp.test/", false),
            ("http://10.0.0.1/", false),
            ("http://192.168.1.1/", false),
            ("http://[::1]:8/", false),
            ("http://localhost.test/", true),
            ("http://11.0.0.1/", true),
        ] {
            assert_eq!(through(&direct, url).is_some(), proxied, "{url}");
        }
        let lower_first = proxies(&[
            ("ALL_PROXY", "http://p.test:1"),
            ("no_proxy", "a.test"),
            ("NO_PROXY", "*"),
        ]);
        assert_eq!(through(&lower_first, "http://a.test/"), None);
        assert!(through(&lower_first, "http://b.test/").is_some());
        assert_eq!(
            through(
                &proxies(&[("ALL_PROXY", "http://p.test:1"), ("NO_PROXY", "*")]),
                "http://b.test/"
            ),
            None
        );
    }

    /// A request with a proxy goes to it, as a tunnel; one without goes to
    /// its host. (The client itself reads no proxy of its own.)
    #[test]
    fn a_request_goes_through_the_proxy_it_is_given() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let at = listener.local_addr().expect("its address");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let saw = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut line = String::new();
                let _ = std::io::BufReader::new(&stream).read_line(&mut line);
                saw.lock().push(line.trim_end().to_string());
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                );
            }
        });
        let agent = client_with_times(Duration::from_secs(5), Duration::from_secs(10));
        let proxy = ureq::Proxy::new(&format!("http://{at}")).expect("a proxy");
        let url = "http://silt-target.test:81/x";
        let _ = send_request(&agent, "GET", url, Some(&proxy), &[], &[], true);
        assert_eq!(*seen.lock(), ["CONNECT silt-target.test:81 HTTP/1.1"]);
        let direct = format!("http://{at}/y");
        let got = send_request(&agent, "GET", &direct, None, &[], &[], true);
        assert!(got.is_ok(), "{got:?}");
        assert_eq!(
            seen.lock().get(1).map(String::as_str),
            Some("GET /y HTTP/1.1")
        );
    }
}

#[cfg(test)]
mod bodies_room_tests {
    use super::serve_tests::connection_of;
    use super::*;
    use crate::runtime::sync::Outcome;
    use crate::vm::Native;
    use std::io::Write;
    use std::time::Instant;

    /// Wait until the server holds `bytes` of bodies.
    fn holds(server: &Server, bytes: usize) {
        let limit = Instant::now() + Duration::from_secs(10);
        while server.bodies.load(Ordering::SeqCst) != bytes {
            let now = server.bodies.load(Ordering::SeqCst);
            assert!(
                Instant::now() < limit,
                "the server holds {now}, not {bytes}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A body that does not fit gives back what was counted for it as it
    /// is refused, in the same step: not when its request is dropped.
    #[test]
    fn a_refused_body_gives_its_room_back_as_it_is_refused() {
        let server = super::serve_tests::stoppable(&Arc::new(AtomicBool::new(false)));
        let pending = AtomicUsize::new(0);
        assert!(Held::reserve(&server, &pending, 4));
        server
            .bodies
            .fetch_add(wire::BODIES_MAX - 5, Ordering::SeqCst);
        assert!(Held::reserve(&server, &pending, 1));
        assert_eq!(server.bodies.load(Ordering::SeqCst), wire::BODIES_MAX);
        assert!(!Held::reserve(&server, &pending, 1));
        assert_eq!(pending.load(Ordering::SeqCst), 0);
        assert_eq!(server.bodies.load(Ordering::SeqCst), wire::BODIES_MAX - 5);
        // The request's Held, made of what is pending, gives back nothing more.
        drop(Held(server.clone(), pending.swap(0, Ordering::SeqCst)));
        assert_eq!(server.bodies.load(Ordering::SeqCst), wire::BODIES_MAX - 5);
    }

    /// A body takes room for exactly the bytes of it that have come; the
    /// room comes back, all of it, when its client leaves in the middle
    /// of it, and when it is handed to its handler.
    #[test]
    fn the_room_of_a_body_comes_back_when_its_client_leaves_and_when_it_is_handed_over() {
        let mut vm = Vm::new(crate::HostIo::process());
        let server = super::serve_tests::stoppable(&Arc::new(AtomicBool::new(false)));
        let head = b"POST / HTTP/1.1\r\nHost: h\r\nContent-Length: 10\r\n\r\n";
        // A client that leaves after 4 bytes of its 10.
        let (mut leaves, mut client) = connection_of(&mut vm, &server);
        assert!(matches!(
            leaves.resume(&mut vm, Value::Unit),
            Ok(Step::Park(_))
        ));
        client.write_all(head).expect("the head");
        client.write_all(b"abcd").expect("a part of the body");
        holds(&server, 4);
        drop(client);
        holds(&server, 0);
        drop(leaves);
        // A body that is handed to its handler.
        let (mut handed, mut client) = connection_of(&mut vm, &server);
        assert!(matches!(
            handed.resume(&mut vm, Value::Unit),
            Ok(Step::Park(_))
        ));
        client.write_all(head).expect("the head");
        client.write_all(b"abc").expect("a part of the body");
        holds(&server, 3);
        client.write_all(b"defghij").expect("the rest");
        holds(&server, 10);
        let limit = Instant::now() + Duration::from_secs(10);
        while !matches!(&handed.state, ConnState::Reading { got, .. } if got.lock().is_some()) {
            assert!(Instant::now() < limit, "the request was not read");
            std::thread::sleep(Duration::from_millis(1));
        }
        // (The handler is no function: what its call comes to is not the
        // point, the body is the handler's once it is called.)
        vm.woken = Some(Fired::Arm(0, Outcome::Done));
        let _ = handed.resume(&mut vm, Value::Unit);
        assert_eq!(server.bodies.load(Ordering::SeqCst), 0);
        drop((handed, client));
    }
}

#[cfg(test)]
mod conns_max_tests {
    use super::serve_tests::{all_of, connection_of};
    use super::*;
    use crate::runtime::sync::Outcome;
    use crate::vm::Native;
    use std::time::Instant;

    /// A server that keeps at most `max` connections open.
    fn keeping(vm: &Vm, max: usize) -> Arc<Server> {
        Arc::new(Server {
            handler: Value::Unit,
            owner: 0,
            handlers: AtomicUsize::new(0),
            queue: Mutex::default(),
            scheduler: Arc::downgrade(vm.scheduler()),
            draining: AtomicBool::new(false),
            drain_begun: Cell::new(),
            drained: Cell::new(),
            bodies: AtomicUsize::new(0),
            conns: Mutex::new(Some(HashMap::new())),
            budget: Arc::new(Budget::new(max)),
            stops: Vec::new(),
        })
    }

    /// `conn` counts among the server's open connections.
    fn opened(server: &Server, conn: &mut Conn) {
        conn.opened = Some(Opened::counted(&server.budget));
        let mut conns = server.conns.lock();
        conns
            .as_mut()
            .expect("a server")
            .insert(conn.handle.id, conn.handle.clone());
    }

    /// At the limit of connections, the one that has waited longest
    /// for its next request, and had nothing of it, is closed to make
    /// room; one whose client has begun to send its request is not.
    /// With none that waits, there is no room until a connection ends,
    /// and then the server is told.
    #[test]
    fn at_the_limit_the_connection_that_waited_longest_for_a_request_is_closed() {
        use std::io::Write;
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 3);
        let (mut old, old_client) = connection_of(&mut vm, &server);
        let (mut begun, mut begun_client) = connection_of(&mut vm, &server);
        let (mut new, _new_client) = connection_of(&mut vm, &server);
        for conn in [&mut begun, &mut old, &mut new] {
            opened(&server, conn);
        }
        // The first to wait has begun its request; the second waits
        // longest of those that sent nothing.
        for conn in [&mut begun, &mut old, &mut new] {
            let step = conn.resume(&mut vm, Value::Unit);
            assert!(matches!(step, Ok(Step::Park(_))), "it did not wait");
        }
        begun_client.write_all(b"GE").expect("a part of a request");
        let limit = Instant::now() + Duration::from_secs(10);
        while !begun.heard.load(Ordering::SeqCst) {
            assert!(Instant::now() < limit, "the bytes did not come");
            std::thread::sleep(Duration::from_millis(1));
        }
        let first = place(server.room_for_one_more(Instant::now()));
        assert_eq!(all_of(old_client), "", "the oldest waiting was not closed");
        assert!(!begun.stream.is_closed() && !new.stream.is_closed());
        // The newer one that waits is next.
        let second = place(server.room_for_one_more(Instant::now()));
        assert!(new.stream.is_closed() && !begun.stream.is_closed());
        // None waits: no room, until a connection ends. (The two closed
        // for room have handed their places on: their ends free none.)
        let Err(room) = server.room_for_one_more(Instant::now()) else {
            panic!("room without a connection that waits");
        };
        assert!(room.get().is_none());
        drop((old, new));
        assert!(room.get().is_none(), "a place handed on was given back");
        assert_eq!(server.budget.open.lock().count, 3);
        drop(first);
        assert!(room.get().is_some(), "the end of a connection was not told");
        let third = server.room_for_one_more(Instant::now());
        assert!(third.is_ok());
        drop((begun, second, third));
        assert_eq!(server.budget.open.lock().count, 0);
    }

    /// The place that room was made for.
    fn place(room: Result<Opened, Arc<Cell<()>>>) -> Opened {
        match room {
            Ok(opened) => opened,
            Err(_) => panic!("no room was made"),
        }
    }

    /// Two servers that share the program's budget of connections.
    fn sharing(vm: &Vm, max: usize) -> (Arc<Server>, Arc<Server>) {
        let budget = Arc::new(Budget::new(max));
        let one = |budget: &Arc<Budget>| {
            let server = keeping(vm, max);
            let mut server = Arc::into_inner(server).expect("one owner");
            server.budget = budget.clone();
            Arc::new(server)
        };
        (one(&budget), one(&budget))
    }

    /// The servers of a program keep their connections within one
    /// limit together: at it, a new connection of one closes the
    /// connection of another that has waited longest for a request.
    #[test]
    fn the_limit_of_connections_is_one_for_all_servers() {
        let mut vm = Vm::new(crate::HostIo::process());
        let (a, b) = sharing(&vm, 2);
        let (mut idle, idle_client) = connection_of(&mut vm, &a);
        let (mut busy, _busy_client) = connection_of(&mut vm, &b);
        opened(&a, &mut idle);
        opened(&b, &mut busy);
        let step = idle.resume(&mut vm, Value::Unit);
        assert!(matches!(step, Ok(Step::Park(_))), "it did not wait");
        // b has one connection, a the other: b has no room of its own.
        let taken = place(b.room_for_one_more(Instant::now()));
        assert_eq!(
            all_of(idle_client),
            "",
            "a's waiting connection was not closed"
        );
        let Err(room) = a.room_for_one_more(Instant::now()) else {
            panic!("room beyond the limit");
        };
        drop(busy);
        assert!(
            room.get().is_some(),
            "the end of b's connection was not told to a"
        );
        drop((idle, taken));
    }

    /// The limit holds exactly: a place is taken in the same step as
    /// the room for it is found, so two servers that accept at once do
    /// not both find the last one.
    #[test]
    fn the_last_place_is_taken_once() {
        let vm = Vm::new(crate::HostIo::process());
        let (a, b) = sharing(&vm, 1);
        let place = place(a.room_for_one_more(Instant::now()));
        assert!(
            b.room_for_one_more(Instant::now()).is_err(),
            "the place was taken twice"
        );
        assert_eq!(a.budget.open.lock().count, 1);
        drop(place);
        assert!(b.room_for_one_more(Instant::now()).is_ok());
        assert_eq!(a.budget.open.lock().count, 0);
    }

    /// At the limit, with no connection that waits for a request and
    /// has had nothing of it, the one that has waited longest of those
    /// that have had part of one is answered 408 and closed to make room,
    /// once it has waited for more than `wire::FIRST_PIECE_SLOW`: a
    /// client that trickles its head holds no connection for long.
    #[test]
    fn at_the_limit_a_head_that_trickles_is_answered_408_and_closed() {
        use std::io::Write;
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 1);
        let (mut slow, mut slow_client) = connection_of(&mut vm, &server);
        opened(&server, &mut slow);
        let began = Instant::now();
        let step = slow.resume(&mut vm, Value::Unit);
        assert!(matches!(step, Ok(Step::Park(_))), "it did not wait");
        slow_client.write_all(b"GE").expect("a part of a request");
        let limit = Instant::now() + Duration::from_secs(10);
        while !slow.heard.load(Ordering::SeqCst) {
            assert!(Instant::now() < limit, "the bytes did not come");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            server
                .room_for_one_more(began + Duration::from_millis(500))
                .is_err(),
            "a head that has come for half a second is closed"
        );
        assert!(!slow.stream.is_closed());
        let late = began + wire::FIRST_PIECE_SLOW + Duration::from_secs(1);
        assert!(server.room_for_one_more(late).is_ok(), "no room was made");
        let answer = all_of(slow_client);
        assert!(
            answer.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
            "{answer}"
        );
        assert!(answer.contains("Connection: close\r\n"), "{answer}");
        drop(slow);
    }

    /// At the limit of connections, with none that waits for a request
    /// or trickles its head, a connection refused, whose client may still
    /// send, is closed at once to make room: it has had its answer. A
    /// flood of clients that are refused holds no connection for the
    /// time the server reads what they still send. Its place is the new
    /// one's.
    #[test]
    fn at_the_limit_a_connection_refused_is_closed_at_once() {
        use std::io::Write;
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 1);
        let (mut refused, mut client) = connection_of(&mut vm, &server);
        opened(&server, &mut refused);
        let step = refused.resume(&mut vm, Value::Unit);
        assert!(matches!(step, Ok(Step::Park(_))), "it did not wait");
        client.write_all(b"GE").expect("a part of a request");
        let limit = Instant::now() + Duration::from_secs(10);
        while !refused.heard.load(Ordering::SeqCst) {
            assert!(Instant::now() < limit, "the bytes did not come");
            std::thread::sleep(Duration::from_millis(1));
        }
        // Its time is over: it is answered 408, and what its client
        // still sends is read and dropped.
        vm.woken = Some(Fired::Deadline);
        let step = refused.resume(&mut vm, Value::Unit);
        assert!(matches!(step, Ok(Step::Park(_))), "it did not wait");
        assert!(matches!(refused.state, ConnState::Draining(..)));
        let made = server.room_for_one_more(Instant::now());
        assert!(made.is_ok(), "no room was made");
        assert!(server.budget.marks.lock().all.is_empty());
        let answer = all_of(client);
        assert!(
            answer.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
            "{answer}"
        );
        // Its place was handed on: the new connection's, counted once.
        assert_eq!(server.budget.open.lock().count, 1);
        drop((refused, made));
        assert_eq!(server.budget.open.lock().count, 0);
    }

    /// The bytes of responses that wait for their clients are held
    /// within one room: one that does not fit closes the connections
    /// whose responses have waited longest, until it does. One larger
    /// than the room waits alone.
    #[test]
    fn responses_that_wait_for_their_clients_are_held_within_a_room() {
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 8);
        let budget = &server.budget;
        let held = || budget.marks.lock().unsent;
        let (first, _c1) = connection_of(&mut vm, &server);
        let (second, _c2) = connection_of(&mut vm, &server);
        let (third, _c3) = connection_of(&mut vm, &server);
        let a = Unsent::hold(budget, &first.stream, no_place(), wire::UNSENT_MAX / 2, 0);
        let b = Unsent::hold(budget, &second.stream, no_place(), wire::UNSENT_MAX / 2, 0);
        assert_eq!(held(), wire::UNSENT_MAX);
        assert!(!first.stream.is_closed() && !second.stream.is_closed());
        let c = Unsent::hold(budget, &third.stream, no_place(), 10, 0);
        assert!(first.stream.is_closed(), "the oldest was not closed");
        assert!(!second.stream.is_closed() && !third.stream.is_closed());
        assert_eq!(held(), wire::UNSENT_MAX / 2 + 10);
        drop(a);
        assert_eq!(
            held(),
            wire::UNSENT_MAX / 2 + 10,
            "a closed one counts twice"
        );
        let (fourth, _c4) = connection_of(&mut vm, &server);
        let d = Unsent::hold(budget, &fourth.stream, no_place(), wire::UNSENT_MAX + 1, 0);
        assert!(second.stream.is_closed() && third.stream.is_closed());
        assert!(!fourth.stream.is_closed());
        assert_eq!(held(), wire::UNSENT_MAX + 1);
        drop((b, c, d));
        assert_eq!(held(), 0);
        drop((first, second, third, fourth));
    }

    /// A place among the connections open, for a response held in a
    /// test.
    fn no_place() -> Arc<AtomicBool> {
        Arc::default()
    }

    /// Of the responses that wait, the one whose client has taken
    /// nothing for the longest is closed to make room, not the oldest,
    /// nor the one that has taken least: a client that reads its answer
    /// steadily keeps it while ones that read nothing come, though the
    /// system took more of theirs at the start (a large window).
    #[test]
    fn a_client_that_takes_its_response_keeps_it_when_room_is_made() {
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 8);
        let budget = &server.budget;
        let (reading, _c1) = connection_of(&mut vm, &server);
        let (idle, _c2) = connection_of(&mut vm, &server);
        let (late, _c3) = connection_of(&mut vm, &server);
        let a = Unsent::hold(budget, &reading.stream, no_place(), wire::UNSENT_MAX / 2, 0);
        let b = Unsent::hold(budget, &idle.stream, no_place(), wire::UNSENT_MAX / 2, 0);
        let began = a.progress().began;
        // The one that reads nothing took sixty pieces at once, then
        // stopped; the reader takes one now and then.
        for piece in 0..60 {
            b.progress().took(began + Duration::from_millis(piece));
        }
        for second in 1..4 {
            a.progress().took(began + Duration::from_secs(second));
        }
        let c = Unsent::hold(budget, &late.stream, no_place(), 10, 0);
        assert!(
            idle.stream.is_closed(),
            "the one that took nothing for longest was not closed"
        );
        assert!(!reading.stream.is_closed(), "the one that reads was closed");
        assert!(!late.stream.is_closed());
        drop((a, b, c));
        assert_eq!(budget.marks.lock().unsent, 0);
        drop((reading, idle, late));
    }

    /// A client that reads its answer steadily at a modest rate, with
    /// the buffers its system gives it, is seen taking pieces of it well
    /// within `wire::SEND_SLOW`, from the start: it is never the one
    /// closed for a place. (Before, the system held megabytes of the
    /// answer and let the next piece go only once half of them were
    /// taken: 10 s at this rate.) Linux only: on macOS and Windows the
    /// pace of a client is not measured.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_client_that_reads_steadily_with_its_default_buffers_is_seen_taking() {
        use std::io::Read;
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 2);
        let (mut conn, mut client) = connection_of(&mut vm, &server);
        opened(&server, &mut conn);
        let _ = conn.send(&mut vm, vec![b'a'; 8 * 1024 * 1024], Then::Close);
        let ConnState::Sending { unsent, .. } = &conn.state else {
            // (The system took all of it at once: nothing waits, and
            // nothing is to be seen.)
            return;
        };
        let progress = unsent.progress();
        // About 100 KB/s: 10 KiB every 100 ms.
        let reading = Duration::from_secs(4);
        let reader = std::thread::spawn(move || {
            client
                .set_read_timeout(Some(Duration::from_secs(20)))
                .expect("a read timeout");
            let (began, mut buf) = (Instant::now(), vec![0; 10 * 1024]);
            while began.elapsed() < reading {
                let read = client.read(&mut buf).expect("a part of the answer");
                assert!(read > 0, "the answer ended");
                std::thread::sleep(Duration::from_millis(100));
            }
            client
        });
        let (began, mut longest) = (Instant::now(), Duration::ZERO);
        while began.elapsed() < reading {
            longest = longest.max(Instant::now().saturating_duration_since(progress.rank().1));
            std::thread::sleep(Duration::from_millis(20));
        }
        let client = reader.join().expect("the reader");
        assert!(
            longest < wire::SEND_SLOW / 2,
            "the reader took nothing for {longest:?}"
        );
        drop((conn, client));
    }

    /// At the limit of connections, with none that waits for a request
    /// or trickles its head, the one whose client has taken nothing of
    /// its response for the longest is closed to make room, once that is
    /// more than `wire::SEND_SLOW`: a client that reads none of a large
    /// answer holds no connection for long. Its place is the new one's.
    #[test]
    fn at_the_limit_a_client_that_takes_nothing_of_its_response_is_closed() {
        use std::io::Read;
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 2);
        // A client that reads nothing, with a small window: the system
        // holds little for it.
        let (mut stalled, _stalled_client) =
            super::serve_tests::connection_with(&mut vm, &server, |addr| {
                let socket =
                    socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
                        .expect("a socket");
                socket.set_recv_buffer_size(4096).expect("a small window");
                socket.connect(&addr.into()).expect("a connection");
                socket.into()
            });
        // The reader's window is bounded too: a system that grows the
        // buffers of a connection as data comes (macOS) would otherwise
        // take a large answer whole, as the reader's system drains it.
        let (mut reading, mut reading_client) =
            super::serve_tests::connection_with(&mut vm, &server, |addr| {
                let socket =
                    socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
                        .expect("a socket");
                socket
                    .set_recv_buffer_size(64 * 1024)
                    .expect("a bounded window");
                socket.connect(&addr.into()).expect("a connection");
                socket.into()
            });
        opened(&server, &mut stalled);
        opened(&server, &mut reading);
        // What the system holds of each connection is full (a system
        // may take a large write whole, once): the answers wait.
        for conn in [&stalled, &reading] {
            let chunk = vec![b'f'; 64 * 1024];
            let mut filled = 0;
            loop {
                let took = conn.stream.write_in_turn(&chunk);
                if took == 0 {
                    break;
                }
                filled += took;
                assert!(filled < 1 << 30, "the system takes all that is written");
            }
        }
        // Larger than the most a system holds of a connection that
        // grows its buffers (4 MiB on macOS).
        let answer = vec![b'a'; 8 * 1024 * 1024];
        for conn in [&mut stalled, &mut reading] {
            let _ = conn.send(&mut vm, answer.clone(), Then::Close);
            assert!(
                matches!(conn.state, ConnState::Sending { .. }),
                "the answer did not wait"
            );
        }
        let waiting = || {
            let marks = server.budget.marks.lock();
            (marks.all.values())
                .filter(|marked| matches!(marked.doing, Doing::Sending(..)))
                .count()
        };
        assert_eq!(waiting(), 2);
        assert!(
            server.room_for_one_more(Instant::now()).is_err(),
            "a client that has taken nothing for a moment was closed"
        );
        // The reader takes pieces of its answer; the other cannot.
        let progress = |conn: &Conn| match &conn.state {
            ConnState::Sending { unsent, .. } => unsent.progress(),
            _ => panic!("the answer does not wait"),
        };
        let taking = progress(&reading);
        reading_client
            .set_read_timeout(Some(Duration::from_secs(20)))
            .expect("a read timeout");
        let mut piece = vec![0; SEND_PIECE];
        while !taking.rank().0 {
            let read = reading_client.read(&mut piece).expect("a piece");
            assert!(read > 0, "the answer ended unseen");
        }
        let late = Instant::now() + wire::SEND_SLOW + Duration::from_secs(1);
        let made = server.room_for_one_more(late);
        assert!(made.is_ok(), "no room was made");
        assert!(
            stalled.stream.is_closed(),
            "the one that takes nothing was kept"
        );
        assert!(!reading.stream.is_closed(), "the one that reads was closed");
        assert_eq!(waiting(), 1);
        // Its place was handed on: the new connection's, counted once.
        assert_eq!(server.budget.open.lock().count, 2);
        drop((stalled, made));
        assert_eq!(server.budget.open.lock().count, 1);
        drop((reading, reading_client));
    }

    /// An accept that found no descriptor left closes the connection that
    /// the rule of the limit names, though the limit of connections is not
    /// reached; one that failed otherwise closes none. The place of the
    /// connection closed stays its own until it ends: that gives it back
    /// once, and completes the room the server waits for.
    #[test]
    fn an_accept_without_a_descriptor_closes_a_connection_that_waits() {
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 8);
        let (mut older, _c1) = connection_of(&mut vm, &server);
        let (mut newer, _c2) = connection_of(&mut vm, &server);
        for conn in [&mut older, &mut newer] {
            opened(&server, conn);
            let step = conn.resume(&mut vm, Value::Unit);
            assert!(matches!(step, Ok(Step::Park(_))), "it did not wait");
        }
        let count = || server.budget.open.lock().count;
        assert_eq!(count(), 2);
        let other = server.room_after_a_failed_accept(false, Instant::now());
        assert!(!older.stream.is_closed() && !newer.stream.is_closed());
        let room = server.room_after_a_failed_accept(true, Instant::now());
        assert!(older.stream.is_closed(), "no room was made");
        assert!(!newer.stream.is_closed(), "the newer one was closed too");
        assert_eq!(count(), 2, "the place was given back before the descriptor");
        assert!(room.get().is_none(), "the room was there too early");
        drop(older);
        assert_eq!(count(), 1);
        assert!(room.get().is_some(), "the server was not told of the room");
        assert!(other.get().is_none(), "the older wait was kept");
        drop(newer);
        assert_eq!(count(), 0);
    }

    /// The servers keep a quarter of the descriptors that the process may
    /// have for the program.
    #[test]
    fn a_process_with_few_descriptors_keeps_some_for_the_program() {
        assert_eq!(conns_max(None), wire::CONNS_MAX);
        assert_eq!(conns_max(Some(usize::MAX)), wire::CONNS_MAX);
        assert_eq!(conns_max(Some(10_240)), wire::CONNS_MAX);
        assert_eq!(conns_max(Some(1024)), 640);
        assert_eq!(conns_max(Some(64)), 40);
        assert_eq!(conns_max(Some(0)), 1);
    }

    /// Wait until the head of the request that `conn` reads is there and
    /// a body follows, and go on with the body, as the task does.
    fn body_comes(vm: &mut Vm, conn: &mut Conn) {
        let ConnState::Reading { body_follows, .. } = &conn.state else {
            panic!("no request is being read");
        };
        let body_follows = body_follows.clone();
        let limit = Instant::now() + Duration::from_secs(10);
        while body_follows.get().is_none() {
            assert!(Instant::now() < limit, "the head did not come");
            std::thread::sleep(Duration::from_millis(1));
        }
        vm.woken = Some(Fired::Arm(1, Outcome::Done));
        let step = conn.resume(vm, Value::Unit);
        assert!(matches!(step, Ok(Step::Park(_))), "it did not wait");
        assert!(
            matches!(conn.state, ConnState::Reading { in_body: true, .. }),
            "the body is not being read"
        );
    }

    /// At the limit of connections, with none that waits for a request
    /// or trickles its head, a request whose body comes no further is
    /// answered 408 and closed to make room: once it has had no piece of
    /// its body for more than `wire::FIRST_PIECE_SLOW` since the head,
    /// or none for more than `wire::SEND_SLOW` since its last piece. A
    /// client that announces a body, sends two bytes of it and then
    /// nothing holds no connection for long; one that sends its body
    /// keeps it. Its place is the new one's.
    #[test]
    fn at_the_limit_a_body_that_comes_no_further_is_answered_408_and_closed() {
        use std::io::Write;
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 1);
        let (mut slow, mut slow_client) = connection_of(&mut vm, &server);
        opened(&server, &mut slow);
        let step = slow.resume(&mut vm, Value::Unit);
        assert!(matches!(step, Ok(Step::Park(_))), "it did not wait");
        slow_client
            .write_all(b"POST / HTTP/1.1\r\nHost: h\r\nContent-Length: 100000\r\n\r\nab")
            .expect("a head and a part of a body");
        body_comes(&mut vm, &mut slow);
        let body =
            (server.budget.marks.lock().all.values()).find_map(|marked| match &marked.doing {
                Doing::Body(progress) => Some(progress.clone()),
                _ => None,
            });
        let Some(progress) = body else {
            panic!("the body is not counted among those that come");
        };
        let began = progress.began;
        assert!(
            server
                .room_for_one_more(began + Duration::from_millis(500))
                .is_err(),
            "a body was closed in its first moment"
        );
        // A piece of the body comes: the connection is kept past the
        // first second.
        slow_client
            .write_all(&vec![b'b'; SEND_PIECE])
            .expect("a piece of the body");
        let limit = Instant::now() + Duration::from_secs(10);
        while !progress.rank().0 {
            assert!(Instant::now() < limit, "the piece was not seen");
            std::thread::sleep(Duration::from_millis(1));
        }
        let last = progress.rank().1;
        assert!(
            server
                .room_for_one_more(last + Duration::from_secs(2))
                .is_err(),
            "a body that comes was closed"
        );
        assert!(!slow.stream.is_closed());
        let late = last + wire::SEND_SLOW + Duration::from_secs(1);
        let made = server.room_for_one_more(late);
        assert!(made.is_ok(), "no room was made");
        assert!(server.budget.marks.lock().all.is_empty());
        let answer = all_of(slow_client);
        assert!(
            answer.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
            "{answer}"
        );
        assert!(answer.contains("Connection: close\r\n"), "{answer}");
        // Its place was handed on: the new connection's, counted once.
        assert_eq!(server.budget.open.lock().count, 1);
        drop((slow, made));
        assert_eq!(server.budget.open.lock().count, 0);
    }

    /// Responses whose clients take nothing and bodies whose clients
    /// send nothing are closed for room by one ranking: those that have
    /// had no piece yet, oldest first, once that is more than
    /// `wire::FIRST_PIECE_SLOW`; then one that has had pieces, once its
    /// last is more than `wire::SEND_SLOW` ago. A flood of clients that
    /// read nothing frees each place after a second, not five.
    #[test]
    fn at_the_limit_one_that_has_had_no_piece_is_closed_after_a_second() {
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 8);
        let budget = &server.budget;
        let (fresh, _c1) = connection_of(&mut vm, &server);
        let (sending, _c2) = connection_of(&mut vm, &server);
        let (taking, _c3) = connection_of(&mut vm, &server);
        let a = Unsent::hold(budget, &fresh.stream, no_place(), 10, 0);
        let oldest = a.progress().began;
        let arriving = Arc::default();
        let body = Coming::new(budget, &sending.stream, no_place(), &arriving);
        let b = Unsent::hold(budget, &taking.stream, no_place(), 10, 0);
        let began = b.progress().began;
        b.progress().took(began + Duration::from_millis(1));
        let closed = |conns: [&Conn; 3]| conns.map(|conn| conn.stream.is_closed());
        let all = || [&fresh, &sending, &taking];
        assert_eq!(
            budget.close_one_for_room(oldest + Duration::from_millis(900)),
            None
        );
        let soon = began + Duration::from_secs(2);
        assert_eq!(budget.close_one_for_room(soon), Some(true));
        assert_eq!(
            closed(all()),
            [true, false, false],
            "not the oldest without a piece"
        );
        assert_eq!(budget.close_one_for_room(soon), Some(true));
        assert_eq!(closed(all()), [true, true, false], "the body was kept");
        assert_eq!(
            budget.close_one_for_room(soon),
            None,
            "one that has taken a piece was closed within its time"
        );
        let late = began + wire::SEND_SLOW + Duration::from_secs(1);
        assert_eq!(budget.close_one_for_room(late), Some(true));
        assert_eq!(closed(all()), [true, true, true]);
        drop((a, body, b));
        assert_eq!(budget.marks.lock().unsent, 0);
        assert!(budget.marks.lock().all.is_empty() && arriving.lock().is_none());
        drop((fresh, sending, taking));
    }

    /// At the room's end, a client that has taken a piece of its answer
    /// keeps it while clients come that read nothing of theirs: one that
    /// has taken no piece yet goes first, though it came after the
    /// reader's last piece. (Before, it counted as having taken one as it
    /// came, and ten a second cut a reader of 30 KB/s.)
    #[test]
    fn at_the_room_s_end_a_fresh_client_that_reads_nothing_goes_before_a_reader() {
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 8);
        let budget = &server.budget;
        let (reading, _c1) = connection_of(&mut vm, &server);
        let (fresh, _c2) = connection_of(&mut vm, &server);
        let (late, _c3) = connection_of(&mut vm, &server);
        let a = Unsent::hold(budget, &reading.stream, no_place(), wire::UNSENT_MAX / 2, 0);
        let began = a.progress().began;
        a.progress().took(began + Duration::from_secs(2));
        std::thread::sleep(Duration::from_millis(5));
        let b = Unsent::hold(budget, &fresh.stream, no_place(), wire::UNSENT_MAX / 2, 0);
        let c = Unsent::hold(budget, &late.stream, no_place(), 10, 0);
        assert!(
            fresh.stream.is_closed(),
            "the one that took nothing was kept"
        );
        assert!(!reading.stream.is_closed(), "the one that reads was closed");
        assert!(!late.stream.is_closed());
        drop((a, b, c));
        assert_eq!(budget.marks.lock().unsent, 0);
        drop((reading, fresh, late));
    }

    /// At the room's end: a client that has taken no piece in the time
    /// its first may take (what its system took at once, read at
    /// `wire::READ_PACE`, at most `wire::ROOM_FIRST_PIECE_SLOW`) goes
    /// first; then one no longer seen reading (its last piece older than
    /// a quarter more than the longest it went without one, at least a
    /// second), by when it came; then the rest by their last piece. One
    /// whose system took a large window at once (pieces at its start),
    /// and one more piece 1.3 s later, is not seen two seconds after that:
    /// it goes before fresh clients that came after it, after one that
    /// took its window only. A reader fast from its start, and one of
    /// 30 KB/s with default buffers (pieces at 1.15 s and 1.35 s, then
    /// seconds apart), keep their answers while clients that read nothing
    /// come. (Before, a client with any piece went after every one with
    /// none, and clients that took a window at once cut readers that came
    /// after them.)
    #[test]
    fn at_the_room_s_end_what_a_client_took_at_its_start_does_not_keep_it() {
        let mut vm = Vm::new(crate::HostIo::process());
        let server = keeping(&vm, 16);
        let budget = &server.budget;
        let conns: Vec<_> = (0..9).map(|_| connection_of(&mut vm, &server)).collect();
        let stream = |i: usize| &conns[i].0.stream;
        let closed = || {
            (0..9)
                .filter(|i| stream(*i).is_closed())
                .collect::<Vec<_>>()
        };
        let quarter = wire::UNSENT_MAX / 4;
        // What the system of a client with default buffers takes at once.
        let buffers = 145_000;
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut held = Vec::new();
        let mut hold = |i: usize, ms: u64| {
            let unsent = Unsent::hold_at(budget, stream(i), no_place(), quarter, buffers, at(ms));
            let progress = unsent.progress();
            held.push(unsent);
            progress
        };
        // 0 takes its window at once and stops; 1 takes its window and
        // one piece more at 1.3 s.
        let window = hold(0, 0);
        let late = hold(1, 100);
        for piece in 0..60 {
            window.took(at(piece));
            late.took(at(100 + piece));
        }
        late.took(at(1400));
        // 2 reads fast from its start, a piece every 0.1 s.
        let fast = hold(2, 3000);
        let pieces = |fast: &Progress, until: u64| {
            for ms in (3100..=until).step_by(100) {
                fast.took(at(ms));
            }
        };
        pieces(&fast, 3500);
        // 3 reads at 30 KB/s; 4 and 5 come with it and read nothing.
        let reader = hold(3, 3500);
        assert_eq!(closed(), [0usize; 0], "the room was not full");
        hold(4, 3500);
        assert_eq!(closed(), [0], "not the one that took its window only");
        hold(5, 3500);
        assert_eq!(
            closed(),
            [0, 1],
            "not the one that took one piece more, two seconds before"
        );
        // The reader's pieces; 6, 7 and 8 come, and read nothing.
        for ms in [4650, 4850] {
            reader.took(at(ms));
        }
        pieces(&fast, 5500);
        hold(6, 5500);
        assert_eq!(closed(), [0, 1, 4], "not the one that took no piece");
        for ms in [5710, 5910] {
            reader.took(at(ms));
        }
        pieces(&fast, 7500);
        hold(7, 7500);
        assert_eq!(closed(), [0, 1, 4, 5]);
        pieces(&fast, 8000);
        hold(8, 8000);
        assert_eq!(closed(), [0, 1, 4, 5, 6], "a reader was closed");
        drop(held);
        assert_eq!(budget.marks.lock().unsent, 0);
        drop(conns);
    }

    /// A server at its limit of connections, none of which waits for a
    /// request, leaves a client it accepts to the listener, for the
    /// accept after a connection has ended: it starts no task for it,
    /// and waits.
    #[test]
    fn at_the_limit_a_client_is_left_to_the_listener() {
        let mut vm = Vm::new(crate::HostIo::process());
        let bound = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let addr = bound.local_addr().expect("its address");
        let listener = Arc::new(TcpListenerHandle::new(0, bound));
        let token = listener.serve(None).expect("nobody serves it");
        let op = super::super::tcp::accept_op(&mut vm, &listener, true);
        let _client = std::net::TcpStream::connect(addr).expect("a connection");
        let limit = Instant::now() + Duration::from_secs(10);
        while !op.finished() {
            assert!(Instant::now() < limit, "the accept did not return");
            std::thread::sleep(Duration::from_millis(1));
        }
        let server = keeping(&vm, 1);
        let (mut busy, _busy_client) = connection_of(&mut vm, &server);
        opened(&server, &mut busy);
        let mut serve = Serve {
            server: server.clone(),
            listener: listener.clone(),
            token,
            scheduler: Arc::downgrade(vm.scheduler()),
            state: ServeState::Accepting(op),
            told: None,
        };
        vm.woken = Some(Fired::Arm(0, Outcome::Done));
        let step = serve.resume(&mut vm, Value::Unit);
        assert!(matches!(step, Ok(Step::Park(_))), "the server went on");
        assert!(matches!(serve.state, ServeState::Retrying));
        let open = server.conns.lock().as_ref().map(HashMap::len);
        assert_eq!(open, Some(1), "a task was started for the client");
        assert!(
            !server.budget.open.lock().waiting.is_empty(),
            "the server waits for nothing"
        );
        assert!(
            listener.take_kept().is_some(),
            "the client is not the listener's"
        );
        drop(busy);
        assert!(server.budget.open.lock().waiting.is_empty());
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    /// When the server begins to drain, a connection that has nothing of
    /// a request ends, and one whose request has begun reads it on: in
    /// the time it had (the wait keeps its deadline, `Reading`'s
    /// `deadline`), so a head that trickles still gets its 408 when
    /// the head's time is over, not a body's time later.
    #[test]
    fn a_drain_ends_an_idle_connection_and_reads_a_begun_request_on() {
        assert_eq!(on_drain(false, false), OnDrain::End);
        assert_eq!(on_drain(false, true), OnDrain::ReadOn);
        assert_eq!(on_drain(true, true), OnDrain::ReadOn);
    }

    fn server() -> Arc<Server> {
        Arc::new(Server {
            handler: Value::Unit,
            owner: 0,
            handlers: AtomicUsize::new(0),
            queue: Mutex::default(),
            scheduler: std::sync::Weak::new(),
            draining: AtomicBool::new(false),
            drain_begun: Cell::new(),
            drained: Cell::new(),
            bodies: AtomicUsize::new(0),
            conns: Mutex::new(Some(HashMap::new())),
            budget: Arc::new(Budget::new(wire::CONNS_MAX)),
            stops: Vec::new(),
        })
    }

    fn waiting(server: &Arc<Server>, admitted: Admitted) -> (Arc<Cell<()>>, Waiting) {
        let Admitted::Queued(cell) = admitted else {
            panic!("a place in the queue");
        };
        let waiting = Waiting {
            server: server.clone(),
            cell: Some(cell.clone()),
        };
        (cell, waiting)
    }

    /// The handlers a server calls at a time are taken first, then the
    /// places of its queue; a request beyond both is refused. A handler
    /// that returns is handed to the request that waits longest, which
    /// has it when it settles; one that stopped waiting is passed over,
    /// and a request that is dropped with a handler hands it on. With
    /// nobody waiting, the handler is free again.
    #[test]
    fn a_request_beyond_the_handlers_waits_in_order_and_one_beyond_the_queue_is_refused() {
        let server = server();
        let mut called: Vec<Called> = (0..wire::HANDLERS_MAX)
            .map(|_| match server.admit() {
                Admitted::Called(called) => called,
                _ => panic!("a free handler"),
            })
            .collect();
        let mut queued: Vec<(Arc<Cell<()>>, Waiting)> = (0..wire::QUEUED_MAX)
            .map(|_| waiting(&server, server.admit()))
            .collect();
        assert!(matches!(server.admit(), Admitted::Full), "a full queue");
        // The oldest is handed the handler that returns; the count stays.
        drop(called.pop());
        assert!(queued[0].0.get().is_some() && queued[1].0.get().is_none());
        assert_eq!(server.handlers.load(Ordering::SeqCst), wire::HANDLERS_MAX);
        let (_, mut first) = queued.remove(0);
        let handed = first.settle().expect("the handler was handed to it");
        // The next stops waiting (its time is over): passed over.
        let (_, mut gave_up) = queued.remove(0);
        assert!(gave_up.settle().is_none(), "it had no handler");
        drop(handed);
        assert!(
            queued[0].0.get().is_some(),
            "the one after it has the handler"
        );
        // Dropped with the handler: it hands it on.
        let (_, dropped) = queued.remove(0);
        drop(dropped);
        assert!(queued[0].0.get().is_some(), "handed on");
        // A request that comes now waits behind the others: a newcomer
        // does not jump the queue. The handler goes down the line as
        // the ones before it are dropped, and reaches it.
        let newcomer = waiting(&server, server.admit());
        drop(queued);
        assert!(
            newcomer.0.get().is_some(),
            "the newcomer has the handler last"
        );
        // Nobody waits: a handler that returns is free again.
        let before = server.handlers.load(Ordering::SeqCst);
        drop(newcomer);
        drop(called.pop());
        assert_eq!(server.handlers.load(Ordering::SeqCst), before - 2);
        assert!(matches!(server.admit(), Admitted::Called(_)));
    }
}

/// What each failure of a request is sorted as, with the failures made
/// on the loopback interface: a port nobody listens on, URLs that are
/// none, a server that goes away, one that sends no HTTP, one that
/// never answers, one that speaks no TLS.
#[cfg(test)]
mod http_error_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    /// A client whose times are `ms`, so that a test of a timeout does
    /// not wait for the times of `http.get`.
    fn agent(ms: u64) -> ureq::Agent {
        client_with_times(Duration::from_millis(ms), Duration::from_millis(ms))
    }

    /// The URL of a server that takes one connection, reads what the
    /// client sends first, and does `act` with the connection.
    pub(super) fn server(act: impl FnOnce(TcpStream) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
        let addr = listener.local_addr().expect("its address");
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.read(&mut [0u8; 1024]);
                act(stream);
            }
        });
        format!("http://{addr}/")
    }

    /// The variant of the error in `value` and what it carries:
    /// `InvalidUrl(not a url)`, `ClosedEarly`.
    pub(super) fn failure(value: &Value) -> String {
        let named = [
            (bv::HTTP_CONNECT, "Connect"),
            (bv::HTTP_TLS, "Tls"),
            (bv::HTTP_TIMEOUT, "Timeout"),
            (bv::HTTP_INVALID_URL, "InvalidUrl"),
            (bv::HTTP_INVALID_RESPONSE, "InvalidResponse"),
            (bv::HTTP_CLOSED_EARLY, "ClosedEarly"),
            (bv::HTTP_TOO_MANY_REDIRECTS, "TooManyRedirects"),
            (bv::HTTP_OTHER, "Other"),
        ];
        let Value::Variant(result) = value else {
            return format!("no Result: {value}");
        };
        let [Value::Variant(error)] = result.fields() else {
            return format!("no error: {value}");
        };
        if !result.is(bv::ERR) {
            return format!("no error: {value}");
        }
        let name = named.iter().find(|(which, _)| error.is(*which));
        let name = name.map_or("no HttpError", |(_, name)| name);
        match error.fields() {
            [] => name.to_string(),
            fields => {
                let fields: Vec<String> = fields.iter().map(Value::to_string).collect();
                format!("{name}({})", fields.join(", "))
            }
        }
    }

    fn get(url: &str, ms: u64) -> String {
        failure(&finish_http_response(agent(ms).get(url).call(), url, false))
    }

    /// A Url of another scheme than `http` and `https` is a valid URL and no
    /// URL of http's: `InvalidUrl`, with its user and password hidden.
    #[test]
    fn a_url_of_another_scheme_is_invalid_url() {
        for (url, expected) in [
            ("ftp://127.0.0.1/file", "InvalidUrl(ftp://127.0.0.1/file)"),
            ("file:///etc/hosts", "InvalidUrl(file:///etc/hosts)"),
            (
                "ftp://user:secret@127.0.0.1/x",
                "InvalidUrl(ftp://***@127.0.0.1/x)",
            ),
        ] {
            assert_eq!(failure(&do_http_get(url)), expected);
            assert_eq!(
                failure(&do_http_request("POST", url, b"body", &[])),
                expected
            );
        }
    }

    /// A URL longer than the transport takes (65,534 bytes) is
    /// `InvalidUrl`, and nothing is asked: nothing listens at port 9.
    #[test]
    fn a_url_past_the_transport_s_limit_is_invalid_url() {
        let long = format!("http://user:secret@127.0.0.1:9/{}", "a".repeat(65_534));
        let got = failure(&do_http_get(&long));
        // (Cut short: its first 200 characters, and its length as shown.)
        let shown = format!("http://***@127.0.0.1:9/{}", "a".repeat(65_534));
        let want = format!("InvalidUrl({}... ({} bytes))", &shown[..200], shown.len());
        assert_eq!(got, want);
        let just = format!("http://127.0.0.1:9/{}", "a".repeat(65_534 - 19));
        assert_eq!(just.len(), 65_534);
        let got = failure(&do_http_get(&just));
        assert!(got.starts_with("Connect("), "{got}");
    }

    /// A host whose name is not found is `Connect`, as for `tcp.connect`
    /// ("no such host", http.md), not `Other`. (`.invalid` is never found,
    /// RFC 6761.)
    #[test]
    fn a_host_that_is_not_found_is_connect() {
        let failed = failure(&do_http_get("http://no-such-host.invalid/"));
        assert!(failed.starts_with("Connect("), "{failed}");
    }

    /// What a server that answers 200 got as the head of the request to
    /// `url` with `headers`: the url is a template, `{}` for the server's
    /// `host:port`.
    fn head_sent(url: &str, headers: &[(String, String)]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
        let addr = listener.local_addr().expect("its address");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
                let _ = tx.send(String::from_utf8_lossy(&head).into_owned());
            }
        });
        let url = url.replace("{}", &addr.to_string());
        let done = do_http_request("GET", &url, &[], headers);
        assert!(failure(&done).starts_with("no error"), "{}", failure(&done));
        rx.recv_timeout(Duration::from_secs(10)).expect("the head")
    }

    /// The client's own headers are its own: a `Transfer-Encoding` and a
    /// `Connection` among the program's are not sent (a `chunked` made
    /// the request chunked, and a `Connection` went through), as a
    /// `Content-Length` is not. A `Host` of the program's is sent.
    #[test]
    fn the_framing_headers_of_the_program_are_not_sent() {
        let own = [
            ("Transfer-Encoding".to_string(), "chunked".to_string()),
            ("Connection".to_string(), "keep-alive".to_string()),
            ("Content-Length".to_string(), "99".to_string()),
        ];
        let head = head_sent("http://{}/x", &own);
        let lower = head.to_ascii_lowercase();
        assert!(!lower.contains("transfer-encoding"), "{head}");
        assert!(!lower.contains("connection: keep-alive"), "{head}");
        assert!(!lower.contains("content-length: 99"), "{head}");
        let host = [("Host".to_string(), "example.test".to_string())];
        let head = head_sent("http://{}/x", &host);
        let lower = head.to_ascii_lowercase();
        assert!(lower.contains("host: example.test\r\n"), "{head}");
        assert_eq!(lower.matches("host:").count(), 1, "{head}");
    }

    /// A path and a query that are no ASCII go out escaped: the Url holds
    /// them so (they went out raw: `GET /h\xc3\xa9llo`).
    #[test]
    fn a_path_that_is_no_ascii_is_sent_percent_encoded() {
        let head = head_sent("http://{}/h\u{e9}llo?q=\u{fc}", &[]);
        assert!(
            head.starts_with("GET /h%C3%A9llo?q=%C3%BC HTTP/1.1\r\n"),
            "{head}"
        );
    }

    /// The fragment of a Url is not sent, and the path goes out in its
    /// normal form: without dot segments.
    #[test]
    fn the_fragment_is_not_sent_and_the_path_is_normal() {
        let head = head_sent("http://{}/a/./b/../c?x=1#top", &[]);
        assert!(head.starts_with("GET /a/c?x=1 HTTP/1.1\r\n"), "{head}");
    }

    /// A user with a colon once decoded (`us%3Aer`) is refused before
    /// anything is sent: it was sent as `us:er:pw`, which a server reads
    /// as the user `us`. A URL whose user and password are both empty
    /// (`http://@host/`) sends no `authorization` (it sent `Basic Og==`).
    #[test]
    fn a_colon_in_the_user_is_refused_and_no_user_sends_nothing() {
        for url in ["http://@{}/x", "http://:@{}/x"] {
            let head = head_sent(url, &[]);
            assert!(!head.contains("uthorization"), "{url}: {head}");
        }
        // (No connection is made: nothing listens at port 9.)
        let done = do_http_request("GET", "http://us%3Aer:pw@127.0.0.1:9/x", &[], &[]);
        assert_eq!(failure(&done), "InvalidUrl(http://***@127.0.0.1:9/x)");
        // A password may have one.
        let head = head_sent("http://user:p%3Aw@{}/x", &[]);
        assert!(head.contains("authorization: Basic "), "{head}");
    }

    /// The user and password of a URL are sent as `Basic`, each
    /// percent-decoded first: `al%40ice:p%3Aw%2Fd%21%20x` is the user
    /// `al@ice` with the password `p:w/d! x` (they were sent encoded, and
    /// a server read another password). An `authorization` of the
    /// program's is sent instead.
    #[test]
    fn the_user_and_password_of_a_url_are_sent_decoded() {
        use base64::Engine;
        let basic = |pair: &str| {
            format!(
                "authorization: Basic {}\r\n",
                base64::engine::general_purpose::STANDARD.encode(pair)
            )
        };
        let head = head_sent("http://al%40ice:p%3Aw%2Fd%21%20x@{}/x", &[]);
        assert!(head.contains(&basic("al@ice:p:w/d! x")), "{head}");
        let head = head_sent("http://caf%C3%A9@{}/x", &[]);
        assert!(head.contains(&basic("café:")), "{head}");
        let own = [("Authorization".to_string(), "Bearer t".to_string())];
        let head = head_sent("http://user:pw@{}/x", &own);
        assert!(head.contains("authorization: Bearer t\r\n"), "{head}");
        assert_eq!(head.matches("uthorization").count(), 1, "{head}");
    }

    /// The redaction of credentials looks at each byte of a text a
    /// bounded number of times, however many URLs begin in it: 1 MB of
    /// `http://` or of `https://a@` (each search for the next scheme went
    /// over the rest of the text, and such a text did not end in two
    /// minutes).
    #[test]
    fn the_redaction_of_credentials_is_one_pass() {
        for piece in ["http://", "https://a@", "HTTP://", "httpx"] {
            let text = piece.repeat(1_000_000 / piece.len());
            let mut looked = 0;
            let out = redact_counting(&text, &mut looked);
            assert!(
                looked <= 4 * text.len(),
                "{piece}: {looked} for {}",
                text.len()
            );
            if piece == "https://a@" {
                assert!(!out.contains("a@"), "{piece}: the user is hidden");
            }
        }
    }

    #[test]
    fn a_port_nobody_listens_on_is_connect() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
        let url = format!("http://{}/", listener.local_addr().expect("its address"));
        drop(listener);
        let got = failure(&do_http_get(&url));
        assert!(got.starts_with("Connect("), "{got}");
        // (In silt's words: without the library's `io: `.)
        assert!(!got.contains("io: "), "{got}");
    }

    #[test]
    fn a_server_that_goes_away_is_closed_early() {
        // Before any answer, in the middle of the head, in the middle
        // of the body.
        assert_eq!(get(&server(drop), 5000), "ClosedEarly");
        let half_a_head = server(|mut stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Le");
        });
        assert_eq!(get(&half_a_head, 5000), "ClosedEarly");
        let half_a_body = server(|mut stream| {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc");
        });
        assert_eq!(get(&half_a_body, 5000), "ClosedEarly");
    }

    #[test]
    fn a_server_that_sends_no_http_is_invalid_response() {
        let no_status_line = server(|mut stream| {
            let _ = stream.write_all(b"garbage\r\n\r\n");
        });
        let got = get(&no_status_line, 5000);
        assert!(got.starts_with("InvalidResponse("), "{got}");
        let no_chunk_length = server(|mut stream| {
            let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nabc";
            let _ = stream.write_all(head);
        });
        let got = get(&no_chunk_length, 5000);
        assert!(got.starts_with("InvalidResponse("), "{got}");
    }

    #[test]
    fn a_server_that_never_answers_is_timeout() {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let silent = server(move |stream| {
            // Until the client has given up.
            let _ = wait.recv();
            drop(stream);
        });
        assert_eq!(get(&silent, 150), "Timeout");
        drop(done);
    }

    #[test]
    fn a_server_that_speaks_no_tls_is_tls() {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let plain = server(move |mut stream| {
            let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
            let _ = wait.recv();
        });
        let got = get(&plain.replace("http://", "https://"), 5000);
        assert_eq!(got, "Tls(what the server sent is not TLS)");
        drop(done);
    }

    #[test]
    fn a_header_of_the_program_that_is_none_is_other() {
        let url = "http://127.0.0.1:9/";
        let headers = [("a name".to_string(), "x".to_string())];
        let got = failure(&do_http_request("POST", url, b"body", &headers));
        assert!(got.starts_with("Other("), "{got}");
        let headers = [("name".to_string(), "a\nb".to_string())];
        let got = failure(&do_http_request("GET", url, b"", &headers));
        assert!(got.starts_with("Other("), "{got}");
    }
}

/// What the client makes of the body of a response: the bytes that
/// arrived, unpacked if the response says that they are packed, and
/// never more of them than a body may have.
#[cfg(test)]
mod http_body_tests {
    use super::http_error_tests::{failure, server};
    use super::*;
    use std::io::Write;

    /// `pieces` times `piece`, packed as `Content-Encoding: gzip` says.
    fn packed(pieces: usize, piece: &[u8]) -> Vec<u8> {
        let level = flate2::Compression::fast();
        let mut packer = flate2::write::GzEncoder::new(Vec::new(), level);
        for _ in 0..pieces {
            packer.write_all(piece).expect("packed");
        }
        packer.finish().expect("packed")
    }

    /// The URL of a server that answers one request with `body`, which
    /// it says is packed.
    fn says_packed(body: Vec<u8>) -> String {
        server(move |mut stream| {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            // (A client that has read enough goes away.)
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        })
    }

    /// The body and the names of the headers of the `Response` in
    /// `value`.
    fn response(value: &Value) -> (Vec<u8>, Vec<String>) {
        let Value::Variant(result) = value else {
            panic!("no Result: {value}");
        };
        let [Value::Record(record)] = result.fields() else {
            panic!("no response: {value}");
        };
        let (Some(Value::Bytes(body)), Some(Value::Map(headers))) =
            (record.get("body"), record.get("headers"))
        else {
            panic!("no Response: {value}");
        };
        let names = headers.keys().map(Value::to_string).collect();
        (body.to_vec(), names)
    }

    #[test]
    fn a_packed_body_arrives_unpacked_and_exact() {
        let every_byte: Vec<u8> = (0..=255).collect();
        let (body, headers) = response(&do_http_get(&says_packed(packed(1, &every_byte))));
        assert_eq!(body, every_byte);
        // What described the packed bytes describes nothing the
        // program has.
        assert_eq!(headers, Vec::<String>::new());
    }

    #[test]
    fn the_limit_counts_what_a_packed_body_unpacks_to() {
        let mib = vec![0u8; 1024 * 1024];
        // At the limit: all of it.
        let tenth = vec![0u8; wire::BODY_MAX / 10];
        let at = packed(10, &tenth);
        let (body, _) = response(&do_http_get(&says_packed(at)));
        assert_eq!(body.len(), wire::BODY_MAX);
        // One byte more, and 128 MiB, in an answer that is small on
        // the wire: refused, however little arrived.
        let mut one_over = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        one_over
            .write_all(&vec![0u8; wire::BODY_MAX + 1])
            .expect("packed");
        for over in [one_over.finish().expect("packed"), packed(128, &mib)] {
            assert!(over.len() < 1024 * 1024, "{} bytes on the wire", over.len());
            assert_eq!(
                failure(&do_http_get(&says_packed(over))),
                "InvalidResponse(the body is larger than 10000000 bytes)"
            );
        }
    }

    #[test]
    fn a_body_that_says_packed_and_is_not_is_invalid_response() {
        let got = failure(&do_http_get(&says_packed(b"plain bytes".to_vec())));
        assert!(got.starts_with("InvalidResponse("), "{got}");
        // Packed bytes that stop short of their end.
        let mut cut = packed(1, &[7u8; 4096]);
        cut.truncate(cut.len() / 2);
        let got = failure(&do_http_get(&says_packed(cut)));
        assert!(got.starts_with("InvalidResponse("), "{got}");
    }

    /// The URL of a server that answers one request with `message`
    /// and closes.
    fn says(message: Vec<u8>) -> String {
        server(move |mut stream| {
            let _ = stream.write_all(&message);
        })
    }

    #[test]
    fn a_packed_body_whose_connection_ends_is_closed_early() {
        let whole = packed(1, &[7u8; 4096]);
        let half = &whole[..whole.len() / 2];
        // Half of what the length announces, and half of a chunk.
        let length = format!("Content-Length: {}\r\n\r\n", whole.len());
        let chunk = format!("Transfer-Encoding: chunked\r\n\r\n{:x}\r\n", whole.len());
        for framing in [length, chunk] {
            let mut message =
                format!("HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n{framing}").into_bytes();
            message.extend_from_slice(half);
            assert_eq!(failure(&do_http_get(&says(message))), "ClosedEarly");
        }
        // The same half as the whole of a body is a body that does not
        // unpack: nothing went away.
        let got = failure(&do_http_get(&says_packed(half.to_vec())));
        assert!(got.starts_with("InvalidResponse("), "{got}");
    }

    /// A redirect with two locations is refused, not followed to one
    /// of them; with one, the same one twice, or two of another status,
    /// it is not.
    #[test]
    fn a_redirect_with_two_locations_is_an_invalid_response() {
        let two = b"HTTP/1.1 302 Found\r\nLocation: /first\r\nLocation: /second\r\n\
                    Content-Length: 0\r\n\r\n";
        let got = failure(&do_http_request("GET", &says(two.to_vec()), b"", &[]));
        assert_eq!(got, "InvalidResponse(a redirect with two locations)");
        let three = b"HTTP/1.1 302 Found\r\nLocation: /first\r\nLocation: /first\r\n\
                      Location: /second\r\nContent-Length: 0\r\n\r\n";
        let got = failure(&do_http_request("GET", &says(three.to_vec()), b"", &[]));
        assert_eq!(got, "InvalidResponse(a redirect with two locations)");
        let there = says(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec());
        let same = format!(
            "HTTP/1.1 302 Found\r\nLocation: {there}\r\nLocation: {there}\r\n\
             Content-Length: 0\r\n\r\n"
        );
        let (body, _) = response(&do_http_request("GET", &says(same.into_bytes()), b"", &[]));
        assert_eq!(
            body,
            b"ok".to_vec(),
            "the same place twice was not followed"
        );
        let not_a_redirect = b"HTTP/1.1 200 OK\r\nLocation: /first\r\nLocation: /second\r\n\
                               Content-Length: 2\r\n\r\nok";
        let (body, _) = response(&do_http_request(
            "GET",
            &says(not_a_redirect.to_vec()),
            b"",
            &[],
        ));
        assert_eq!(body, b"ok".to_vec());
    }

    /// Locations that lead to one place, written in other ways (one
    /// relative, one with the address, one with an escape of a letter),
    /// are one place: the redirect is followed. (Before, only the same
    /// bytes twice were.)
    #[test]
    fn a_redirect_with_one_place_written_three_ways_is_followed() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let addr = listener.local_addr().expect("its address");
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: /ok\r\nLocation: http://{addr}/ok\r\n\
             Location: /%6Fk\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        );
        let ok = b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok";
        std::thread::spawn(move || {
            for answer in [redirect.into_bytes(), ok.to_vec()] {
                if let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.read(&mut [0u8; 1024]);
                    let _ = stream.write_all(&answer);
                }
            }
        });
        let got = do_http_request("GET", &format!("http://{addr}/"), b"", &[]);
        let (body, _) = response(&got);
        assert_eq!(body, b"ok".to_vec(), "the one place was not followed");
    }

    /// A response whose `Content-Length` headers disagree is refused,
    /// packed or not, as one whose length is no number: which of them
    /// frames its body would be a guess (RFC 9112 6.3). The same length
    /// twice is one length (RFC 9110 8.6).
    #[test]
    fn content_lengths_that_disagree_are_an_invalid_response() {
        let says_lengths = |lengths: &str, method: &str| {
            let message = format!("HTTP/1.1 200 OK\r\n{lengths}\r\n\r\nabc").into_bytes();
            do_http_request(method, &says(message), b"", &[])
        };
        let disagree = "InvalidResponse(conflicting content-length headers)";
        let no_number = "InvalidResponse(content-length header not a number)";
        for (lengths, expected) in [
            ("Content-Length: 2\r\nContent-Length: 3", disagree),
            ("Content-Length: 2\r\nContent-Length: 2, 3", disagree),
            ("Content-Length: 2, 3", disagree),
            ("Content-Length: 2\r\nContent-Length: x", no_number),
        ] {
            for method in ["GET", "HEAD"] {
                let got = failure(&says_lengths(lengths, method));
                assert_eq!(got, expected, "{lengths} {method}");
            }
        }
        for lengths in [
            "Content-Length: 2\r\nContent-Length: 2",
            "Content-Length: 2, 2",
        ] {
            let (body, names) = response(&says_lengths(lengths, "GET"));
            let names = (body, names);
            assert_eq!(names, (b"ab".to_vec(), vec!["content-length".to_string()]));
        }
        // A packed body: the lengths are not in what the library hands
        // on, and are looked at all the same.
        let body = packed(1, b"abc");
        let mut message = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\
             Content-Length: {}\r\n\r\n",
            body.len(),
            body.len() + 1
        )
        .into_bytes();
        message.extend_from_slice(&body);
        message.push(b'x');
        assert_eq!(failure(&do_http_get(&says(message))), disagree);
        // A chunked body is framed by its chunks, and one length beside
        // them is not looked at; two that disagree are refused all the
        // same, as the RFC lets a recipient refuse a message with both.
        let chunked = |lengths: &str| {
            let message = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n{lengths}\r\n\r\n\
                 3\r\nabc\r\n0\r\n\r\n"
            );
            do_http_get(&says(message.into_bytes()))
        };
        assert_eq!(response(&chunked("Content-Length: 2")).0, b"abc");
        let got = failure(&chunked("Content-Length: 2\r\nContent-Length: 3"));
        assert_eq!(got, disagree);
    }

    /// An answer that has no body by its nature has none, whatever it
    /// says of one: a server that packs what it answers to `GET` says
    /// so in these too. The library takes the two headers that
    /// describe a packed body out of every answer that says gzip.
    #[test]
    fn an_answer_without_a_body_is_read_as_none() {
        let headers = "Content-Encoding: gzip\r\nContent-Length: 1234\r\nETag: x\r\n\r\n";
        for status in ["204 No Content", "304 Not Modified"] {
            let message = format!("HTTP/1.1 {status}\r\n{headers}").into_bytes();
            let (body, names) = response(&do_http_get(&says(message)));
            assert_eq!(
                (body.len(), names),
                (0, vec!["etag".to_string()]),
                "{status}"
            );
        }
        let message = format!("HTTP/1.1 200 OK\r\n{headers}").into_bytes();
        let (body, names) = response(&do_http_request("HEAD", &says(message), b"", &[]));
        assert_eq!((body.len(), names), (0, vec!["etag".to_string()]));
        // Not packed, the length of what a `GET` would get stays.
        let message = b"HTTP/1.1 200 OK\r\nContent-Length: 1234\r\n\r\n".to_vec();
        let (body, names) = response(&do_http_request("HEAD", &says(message), b"", &[]));
        assert_eq!((body.len(), names), (0, vec!["content-length".to_string()]));
    }

    /// A status that has a body, a body of no bytes, and the word that
    /// it is packed: no bytes are no packed body. (The library keeps
    /// the length on the wire to itself once an answer says gzip, so
    /// this is not told from a packed body that stops short.)
    #[test]
    fn no_bytes_that_say_packed_are_invalid_response() {
        let got = failure(&do_http_get(&says_packed(Vec::new())));
        assert!(got.starts_with("InvalidResponse("), "{got}");
    }

    /// Where the redirect of `status` to `location` from `base` goes.
    fn redirected(base: &str, status: u16, location: &[u8]) -> Option<Result<String, String>> {
        let response = ureq::http::Response::builder()
            .status(status)
            .header("location", location)
            .body(ureq::Body::builder().data(Vec::new()))
            .expect("a response");
        let (code, next) = redirect(&response, &url_of(base))?;
        assert_eq!(code, status);
        Some(next.map(|next| next.as_str().to_string()))
    }

    /// A redirect's location is resolved against the URL that answered
    /// as RFC 3986 says (`url.resolve`), without a fragment, and without
    /// the user and password of the URL that answered.
    #[test]
    fn a_location_is_resolved_against_the_url_that_answered() {
        let base = "http://a.test:8/p/q?x=1";
        for (location, resolved) in [
            ("https://b.test/y", "https://b.test/y"),
            ("//b.test:9/y?z", "http://b.test:9/y?z"),
            ("/y", "http://a.test:8/y"),
            ("?y=2", "http://a.test:8/p/q?y=2"),
            ("r", "http://a.test:8/p/r"),
            ("../r", "http://a.test:8/r"),
            ("", "http://a.test:8/p/q?x=1"),
            ("#f", "http://a.test:8/p/q?x=1"),
            ("?y=2#f", "http://a.test:8/p/q?y=2"),
            ("r#f", "http://a.test:8/p/r"),
            ("https://b.test/y#f", "https://b.test/y"),
            (
                "echo?next=/../../etc",
                "http://a.test:8/p/echo?next=/../../etc",
            ),
            ("../r?a=./b/../c", "http://a.test:8/r?a=./b/../c"),
            ("/x/../y?z=/..", "http://a.test:8/y?z=/.."),
            (".", "http://a.test:8/p/"),
            ("..", "http://a.test:8/"),
            ("./", "http://a.test:8/p/"),
            ("s/..", "http://a.test:8/p/"),
            ("../../../r", "http://a.test:8/r"),
            ("http://b.test/./x/../y?q=/..", "http://b.test/y?q=/.."),
            ("//b.test:9/a/./b/../c", "http://b.test:9/a/c"),
            ("https://b.test/a/..", "https://b.test/"),
            ("https://b.test/a/b?c=/../d", "https://b.test/a/b?c=/../d"),
            ("/h\u{e9} x", "http://a.test:8/h%C3%A9%20x"),
        ] {
            let got = redirected(base, 302, location.as_bytes());
            assert_eq!(got, Some(Ok(resolved.to_string())), "{location}");
        }
        // The user and password of the URL that answered do not go on; a
        // location's own do.
        let with_user = "http://u:p@a.test/p/q";
        assert_eq!(
            redirected(with_user, 301, b"r"),
            Some(Ok("http://a.test/p/r".to_string()))
        );
        assert_eq!(
            redirected(with_user, 301, b"http://v:w@b.test/"),
            Some(Ok("http://v:w@b.test/".to_string()))
        );
        // A location that does not resolve is its text, a user and
        // password in it hidden; a Latin-1 byte is no UTF-8 text.
        assert_eq!(
            redirected(base, 302, b"http://u:secret@h:99999/"),
            Some(Err("http://***@h:99999/".to_string()))
        );
        assert_eq!(
            redirected(base, 302, b"mailto:a@b"),
            Some(Err("mailto:a@b".to_string()))
        );
        assert_eq!(
            redirected(base, 302, b"/caf\xe9"),
            Some(Err("/caf%E9".to_string()))
        );
        assert_eq!(redirected(base, 200, b"/x"), None);
    }
}

/// The `user-agent` a request of silt's client sends.
#[cfg(test)]
mod user_agent_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// The `user-agent` lines of the request that `ask` makes of a
    /// server on the loopback interface, which answers `200` with no
    /// body.
    fn sent(ask: impl FnOnce(&str) -> Value) -> Vec<String> {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
        let addr = listener.local_addr().expect("its address");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut head = [0u8; 4096];
                let n = stream.read(&mut head).unwrap_or(0);
                let _ = tx.send(String::from_utf8_lossy(&head[..n]).into_owned());
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
        });
        ask(&format!("http://{addr}/"));
        let head = rx.recv().expect("the request");
        head.lines()
            .filter(|line| line.to_ascii_lowercase().starts_with("user-agent:"))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn every_request_says_silt_and_its_version() {
        let ours = format!("user-agent: silt/{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(sent(do_http_get), vec![ours.clone()]);
        assert_eq!(
            sent(|url| do_http_request("POST", url, b"body", &[])),
            vec![ours]
        );
    }

    #[test]
    fn a_user_agent_the_program_sets_is_sent_instead() {
        for name in ["user-agent", "User-Agent"] {
            let headers = [(name.to_string(), "probe/1".to_string())];
            let got = sent(|url| do_http_request("GET", url, b"", &headers));
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(got[0].ends_with(": probe/1"), "{got:?}");
        }
    }
}

/// The http client's connector tries the resolved addresses of a host as
/// ureq's own TCP connector does (it made the connection before the
/// client made it itself, so that a stop ends a connect that waits).
#[cfg(test)]
mod connect_each_tests {
    use super::*;
    use std::io::ErrorKind;
    use std::net::SocketAddr;

    fn connect_time(ms: u64) -> ureq::unversioned::transport::NextTimeout {
        ureq::unversioned::transport::NextTimeout {
            after: Duration::from_millis(ms).into(),
            reason: ureq::Timeout::Connect,
            per_read: None,
            per_write: None,
        }
    }

    fn addrs(n: u16) -> Vec<SocketAddr> {
        (1..=n)
            .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
            .collect()
    }

    /// Each address has a share of the connect's time, the first half as
    /// much again as the next: all of it for one address, 6.7 s and 3.3 s
    /// of 10 s for two; 5.3, 2.7, 1.3 and 0.7 s for four. An address that
    /// refused at once used none of its share: the next has the same.
    #[test]
    fn each_address_has_its_share_of_the_connect_time() {
        let shares = |n: u16, ms: u64, failure: ErrorKind| {
            let mut given = Vec::new();
            let _ = connect_each(&addrs(n), connect_time(ms), |_, share| {
                given.push(share.map(|s| s.as_millis()));
                Err::<(), _>(failure.into())
            });
            given
        };
        let timed_out = ErrorKind::TimedOut;
        assert_eq!(shares(1, 10_000, timed_out), [Some(10_000)]);
        assert_eq!(shares(2, 10_000, timed_out), [Some(6_666), Some(3_333)]);
        assert_eq!(
            shares(4, 10_000, timed_out),
            [Some(5_333), Some(2_666), Some(1_333), Some(666)]
        );
        let refused = ErrorKind::ConnectionRefused;
        assert_eq!(shares(2, 10_000, refused), [Some(6_666), Some(6_666)]);
        // No share is under 10 ms.
        assert_eq!(shares(2, 3, refused), [Some(10), Some(10)]);
    }

    /// The next address is tried after a connect that ran out of its
    /// share, and after a failure of that address only (refused, no
    /// route, no network); any other failure ends the connect, and so does
    /// a connect that ran out of the whole time.
    #[test]
    fn the_next_address_is_tried_after_a_failure_of_one_address() {
        let tried = |failure: ErrorKind, ms: u64| {
            let mut tried = Vec::new();
            let got = connect_each(&addrs(2), connect_time(ms), |addr, _| {
                tried.push(addr.port());
                match addr.port() {
                    1 => Err(failure.into()),
                    _ => Ok(addr.port()),
                }
            });
            (tried, got.ok())
        };
        for failure in [
            ErrorKind::TimedOut,
            ErrorKind::ConnectionRefused,
            ErrorKind::HostUnreachable,
            ErrorKind::NetworkUnreachable,
            ErrorKind::NetworkDown,
            ErrorKind::AddrNotAvailable,
        ] {
            assert_eq!(tried(failure, 10_000), (vec![1, 2], Some(2)), "{failure:?}");
        }
        assert_eq!(tried(ErrorKind::PermissionDenied, 10_000), (vec![1], None));
        // A first address that took the whole time: the connect timed out.
        let got = connect_each(&addrs(2), connect_time(1), |addr, _| match addr.port() {
            1 => {
                std::thread::sleep(Duration::from_millis(5));
                Err(ErrorKind::TimedOut.into())
            }
            _ => Ok(()),
        });
        assert!(
            matches!(got, Err(ureq::Error::Timeout(ureq::Timeout::Connect))),
            "{got:?}"
        );
        // Every address failed: the last failure is the connect's.
        let got = connect_each(&addrs(2), connect_time(10_000), |addr, _| {
            Err::<(), _>(match addr.port() {
                1 => ErrorKind::ConnectionRefused.into(),
                _ => std::io::Error::new(ErrorKind::NetworkUnreachable, "the last"),
            })
        });
        assert!(
            matches!(&got, Err(ureq::Error::Io(e)) if e.to_string() == "the last"),
            "{got:?}"
        );
    }

    /// Resolves every host name to the given addresses, in order. (For
    /// the test below, which runs on Linux only.)
    #[derive(Debug)]
    #[cfg(target_os = "linux")]
    struct Resolves(Vec<SocketAddr>);

    #[cfg(target_os = "linux")]
    impl ureq::unversioned::resolver::Resolver for Resolves {
        fn resolve(
            &self,
            _: &ureq::http::Uri,
            _: &ureq::config::Config,
            _: ureq::unversioned::transport::NextTimeout,
        ) -> Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
            let mut addrs = self.empty();
            for addr in &self.0 {
                addrs.push(*addr);
            }
            Ok(addrs)
        }
    }

    /// A host name whose first address does not answer (a listener whose
    /// queue is full: a connect to it waits) and whose second does is
    /// reached through the second, within the connect time: the first
    /// has two thirds of it. (Before, the first took all of it, and the
    /// request timed out.)
    #[test]
    #[cfg(target_os = "linux")]
    fn a_host_whose_first_address_does_not_answer_is_reached_through_the_next() {
        use std::io::{Read, Write};
        let full = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
            .expect("a socket");
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        full.bind(&any.into()).expect("bound");
        full.listen(0).expect("listening");
        let dead = full.local_addr().unwrap().as_socket().unwrap();
        let mut held = Vec::new();
        let waits = (0..64).any(|_| {
            match std::net::TcpStream::connect_timeout(&dead, Duration::from_millis(200)) {
                Ok(conn) => {
                    held.push(conn);
                    false
                }
                Err(e) => matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock),
            }
        });
        assert!(waits, "a connect to the full queue waits");
        let live = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
        let live_addr = live.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut conn, _)) = live.accept() {
                let _ = conn.read(&mut [0u8; 1024]);
                let _ = conn.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
            }
        });
        let client = client_resolving(
            Duration::from_millis(1500),
            Duration::from_secs(20),
            Resolves(vec![dead, live_addr]),
        );
        let started = std::time::Instant::now();
        let got = client.get("http://two.test/").call();
        let took = started.elapsed();
        let mut response = got.expect("the second address answers");
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.body_mut().read_to_string().expect("the body"),
            "ok"
        );
        // The first address had its share, 1 s of the 1.5 s.
        assert!(took >= Duration::from_millis(900), "{took:?}");
        drop(held);
    }
}

/// The client keeps a connection that the server keeps, and sends the
/// next request to that server on it; a kept connection that the server
/// closed is given up for a new one, and a request that went out on it
/// unanswered is sent once more. Every server here is a thread on the
/// loopback interface that does with each connection what its script
/// says.
#[cfg(test)]
mod keep_alive_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};

    /// What a server does with one request of a connection.
    #[derive(Clone, Copy)]
    enum Reply {
        /// Answers `200` with this body, and keeps the connection.
        Answer(&'static str),
        /// Answers, and closes the connection without saying so.
        AnswerAndClose(&'static str),
        /// Reads the request and closes the connection without a word.
        Close,
        /// Reads the request and answers nothing for 30 s.
        Hold,
    }

    /// A server whose `n`th connection does with its requests what the
    /// `n`th script says (one past the scripts is closed at once), and
    /// the request lines that each connection got.
    struct Server {
        url: String,
        got: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl Server {
        fn new(scripts: Vec<Vec<Reply>>) -> Server {
            let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
            let url = format!("http://{}/", listener.local_addr().expect("its address"));
            let got: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
            let seen = got.clone();
            std::thread::spawn(move || {
                for (n, stream) in listener.incoming().enumerate() {
                    let Ok(stream) = stream else { return };
                    seen.lock().push(Vec::new());
                    let script = scripts.get(n).cloned().unwrap_or_default();
                    let seen = seen.clone();
                    std::thread::spawn(move || serve(stream, &script, n, &seen));
                }
            });
            Server { url, got }
        }

        /// How many connections the server took.
        fn connections(&self) -> usize {
            self.got.lock().len()
        }

        /// The request lines that each connection got.
        fn requests(&self) -> Vec<Vec<String>> {
            self.got.lock().clone()
        }
    }

    fn serve(mut stream: TcpStream, script: &[Reply], n: usize, seen: &Mutex<Vec<Vec<String>>>) {
        for reply in script {
            let Some(line) = read_request(&mut stream) else {
                return;
            };
            seen.lock()[n].push(line);
            let answer = |body: &str| {
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )
            };
            match *reply {
                Reply::Answer(body) => {
                    let _ = stream.write_all(answer(body).as_bytes());
                }
                Reply::AnswerAndClose(body) => {
                    let _ = stream.write_all(answer(body).as_bytes());
                    return;
                }
                Reply::Close => return,
                Reply::Hold => {
                    std::thread::sleep(Duration::from_secs(30));
                    return;
                }
            }
        }
    }

    /// The request line of the next request of `stream`, read whole with
    /// its body (of a `content-length`); `None` at the end of the
    /// connection.
    fn read_request(stream: &mut TcpStream) -> Option<String> {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return None,
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).ok()?;
        head.lines().next().map(str::to_string)
    }

    /// A client of its own, as the program's is.
    fn agent() -> ureq::Agent {
        client_with_times(Duration::from_secs(5), Duration::from_secs(10))
    }

    /// What `method` of `url` with `body` comes to, as a call of its
    /// own of `agent`.
    fn ask(agent: &ureq::Agent, call: &Arc<Call>, method: &str, url: &str, body: &[u8]) -> String {
        let got = do_http_request_on(agent, call, method, &url_of(url), body, &[], true);
        answered(&got)
    }

    /// The body of the response in `got`, or the failure.
    fn answered(got: &Value) -> String {
        match got {
            Value::Variant(result) if result.is(bv::OK) => match result.fields() {
                [response] => match extract_http_response(response) {
                    Ok((_, body, _)) => String::from_utf8_lossy(body).into_owned(),
                    Err(e) => format!("no response: {e:?}"),
                },
                _ => format!("no response: {got}"),
            },
            _ => http_error_tests::failure(got),
        }
    }

    fn get(agent: &ureq::Agent, url: &str) -> String {
        ask(agent, &Arc::new(Call::default()), "GET", url, &[])
    }

    #[test]
    fn requests_to_one_server_go_on_one_connection() {
        let server = Server::new(vec![vec![Reply::Answer("ok"); 6]]);
        let agent = agent();
        let call = || Arc::new(Call::default());
        for _ in 0..3 {
            assert_eq!(get(&agent, &server.url), "ok");
        }
        assert_eq!(ask(&agent, &call(), "POST", &server.url, b"abc"), "ok");
        assert_eq!(ask(&agent, &call(), "PUT", &server.url, b""), "ok");
        let once = do_http_request_on(
            &agent,
            &call(),
            "GET",
            &url_of(&server.url),
            &[],
            &[],
            false,
        );
        assert_eq!(answered(&once), "ok");
        assert_eq!(server.connections(), 1, "{:?}", server.requests());
    }

    /// A server that closes a kept connection while it is idle (here
    /// after one answer, without saying so): the next request sees it
    /// closed and goes on a new one.
    #[test]
    fn a_kept_connection_the_server_closed_while_idle_is_given_up() {
        let server = Server::new(vec![
            vec![Reply::AnswerAndClose("one")],
            vec![Reply::Answer("two")],
        ]);
        let agent = agent();
        assert_eq!(get(&agent, &server.url), "one");
        // The server's close has arrived.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(get(&agent, &server.url), "two");
        assert_eq!(server.connections(), 2);
    }

    /// A server that closes a kept connection just as the next request
    /// goes out on it, before a byte of the answer: a request of a method
    /// that may be sent twice is sent once more, on a new connection.
    #[test]
    fn a_request_that_meets_a_kept_connection_closed_is_sent_again_on_a_new_one() {
        for method in ["GET", "PUT", "DELETE", "OPTIONS"] {
            let server = Server::new(vec![
                vec![Reply::Answer("one"), Reply::Close],
                vec![Reply::Answer("two")],
            ]);
            let agent = agent();
            let call = || Arc::new(Call::default());
            assert_eq!(ask(&agent, &call(), method, &server.url, b"abc"), "one");
            assert_eq!(ask(&agent, &call(), method, &server.url, b"abc"), "two");
            let line = format!("{method} / HTTP/1.1");
            assert_eq!(
                server.requests(),
                vec![vec![line.clone(), line.clone()], vec![line]],
                "{method}"
            );
        }
    }

    /// A POST or a PATCH that meets a kept connection closed so is not
    /// sent again: the server may have acted on it. It is `ClosedEarly`.
    #[test]
    fn a_post_or_patch_that_meets_a_kept_connection_closed_is_closed_early() {
        for method in ["POST", "PATCH"] {
            let server = Server::new(vec![
                vec![Reply::Answer("one"), Reply::Close],
                vec![Reply::Answer("two")],
            ]);
            let agent = agent();
            let call = || Arc::new(Call::default());
            assert_eq!(ask(&agent, &call(), method, &server.url, b"abc"), "one");
            assert_eq!(
                ask(&agent, &call(), method, &server.url, b"abc"),
                "ClosedEarly"
            );
            std::thread::sleep(Duration::from_millis(100));
            let line = format!("{method} / HTTP/1.1");
            assert_eq!(
                server.requests(),
                vec![vec![line.clone(), line]],
                "{method}"
            );
        }
    }

    /// The same over TLS: a server that closes a kept connection as the
    /// next request goes out sends `close_notify` before it closes, a
    /// record of TLS and no byte of the answer, so the request is sent
    /// once more as over plain http. The client takes the server's
    /// self-signed certificate (verification off, in this test only).
    #[test]
    #[cfg(feature = "tcp-tls")]
    fn a_kept_https_connection_closed_with_close_notify_is_sent_again() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("a certificate");
        let chain = vec![CertificateDer::from(cert.cert.der().to_vec())];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(crate::builtins::tls_provider())
                .with_safe_default_protocol_versions()
                .expect("the protocol versions")
                .with_no_client_auth()
                .with_single_cert(chain, key)
                .expect("a server config"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
        let url = format!("https://{}/", listener.local_addr().expect("its address"));
        let got: Arc<Mutex<Vec<usize>>> = Arc::default();
        let seen = got.clone();
        std::thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let Ok(stream) = stream else { return };
                let conn = rustls::ServerConnection::new(config.clone()).expect("a connection");
                let mut tls = rustls::StreamOwned::new(conn, stream);
                seen.lock().push(0);
                // The first connection answers one request and closes
                // with close_notify when the second has come; the next
                // answers.
                let replies: &[Option<&str>] = match n {
                    0 => &[Some("one"), None],
                    _ => &[Some("two")],
                };
                for reply in replies {
                    if read_tls_request(&mut tls).is_none() {
                        break;
                    }
                    seen.lock()[n] += 1;
                    match reply {
                        Some(body) => {
                            let answer = format!(
                                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = tls.write_all(answer.as_bytes());
                            let _ = tls.flush();
                        }
                        None => {
                            tls.conn.send_close_notify();
                            let _ = tls.flush();
                            break;
                        }
                    }
                }
            }
        });
        let tls = ureq::tls::TlsConfig::builder().disable_verification(true);
        let agent = client_of(
            Duration::from_secs(5),
            Duration::from_secs(10),
            ureq::unversioned::resolver::DefaultResolver::default(),
            tls,
        );
        assert_eq!(get(&agent, &url), "one");
        assert_eq!(get(&agent, &url), "two");
        assert_eq!(*got.lock(), vec![2, 1]);
    }

    /// A redirect from `https` to `http` is not followed: the call is
    /// `Err(InvalidUrl(location))`, and the plain server gets nothing,
    /// neither the body nor the program's headers. (A redirect from
    /// `https` to `https` is followed.)
    #[test]
    #[cfg(feature = "tcp-tls")]
    fn a_redirect_from_https_to_http_is_not_followed() {
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("a certificate");
        let chain = vec![CertificateDer::from(cert.cert.der().to_vec())];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));
        let config = Arc::new(
            rustls::ServerConfig::builder_with_provider(crate::builtins::tls_provider())
                .with_safe_default_protocol_versions()
                .expect("the protocol versions")
                .with_no_client_auth()
                .with_single_cert(chain, key)
                .expect("a server config"),
        );
        let plain = Server::new(vec![vec![Reply::Answer("plain")]]);
        let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
        let url = format!("https://{}/", listener.local_addr().expect("its address"));
        let (to_plain, to_tls) = (format!("{}x", plain.url), format!("{url}done"));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let conn = rustls::ServerConnection::new(config.clone()).expect("a connection");
                let mut tls = rustls::StreamOwned::new(conn, stream);
                // The request to /done is answered; any other is sent on:
                // /plain to the plain server, else to /done.
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match tls.read(&mut byte) {
                        Ok(1) => head.push(byte[0]),
                        _ => break,
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                // (The body is read: a connection closed with it unread
                // could be reset before the answer reaches the client.)
                let length = head.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    let named = name.eq_ignore_ascii_case("content-length");
                    named.then(|| value.trim().parse::<usize>().ok()).flatten()
                });
                let mut body = vec![0u8; length.unwrap_or(0)];
                let _ = tls.read_exact(&mut body);
                let answer = match head.split(' ').nth(1) {
                    Some("/done") => {
                        "HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\ndone"
                            .to_string()
                    }
                    Some("/plain") => format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nlocation: {to_plain}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    ),
                    _ => format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nlocation: {to_tls}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    ),
                };
                let _ = tls.write_all(answer.as_bytes());
                let _ = tls.flush();
            }
        });
        let tls = ureq::tls::TlsConfig::builder().disable_verification(true);
        let agent = client_of(
            Duration::from_secs(5),
            Duration::from_secs(10),
            ureq::unversioned::resolver::DefaultResolver::default(),
            tls,
        );
        let call = Arc::new(Call::default());
        let headers = [("x-api-key".to_string(), "k".to_string())];
        let post = |path: &str| {
            let to = url_of(&format!("{url}{path}"));
            do_http_request_on(&agent, &call, "POST", &to, b"secret", &headers, true)
        };
        assert_eq!(
            http_error_tests::failure(&post("plain")),
            format!("InvalidUrl({}x)", plain.url)
        );
        assert_eq!(plain.connections(), 0, "the plain server was reached");
        assert_eq!(answered(&post("other")), "done");
    }

    /// The head of the next request of `tls`; `None` at its end.
    #[cfg(feature = "tcp-tls")]
    fn read_tls_request(tls: &mut impl Read) -> Option<()> {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match tls.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return None,
            }
        }
        Some(())
    }

    /// The request is sent again once: a new connection that ends
    /// unanswered too is the failure.
    #[test]
    fn a_request_is_sent_again_once_only() {
        let server = Server::new(vec![
            vec![Reply::Answer("one"), Reply::Close],
            vec![Reply::Close],
            vec![Reply::Answer("three")],
        ]);
        let agent = agent();
        assert_eq!(get(&agent, &server.url), "one");
        assert_eq!(get(&agent, &server.url), "ClosedEarly");
        assert_eq!(server.connections(), 2);
    }

    /// A new connection that ends before its answer is not sent again:
    /// only a kept one may have been closed while it was idle.
    #[test]
    fn a_request_on_a_new_connection_is_not_sent_again() {
        let server = Server::new(vec![vec![Reply::Close], vec![Reply::Answer("two")]]);
        assert_eq!(get(&agent(), &server.url), "ClosedEarly");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(server.connections(), 1);
    }

    /// A stop of a call ends its request on a kept connection at once,
    /// and the client goes on with a new connection.
    #[test]
    fn a_stop_ends_a_request_on_a_kept_connection() {
        let server = Server::new(vec![
            vec![Reply::Answer("one"), Reply::Hold],
            vec![Reply::Answer("three")],
        ]);
        let agent = agent();
        assert_eq!(get(&agent, &server.url), "one");
        let call = Arc::new(Call::default());
        let stop = call.stop();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stop()
        });
        let started = std::time::Instant::now();
        let got = ask(&agent, &call, "GET", &server.url, &[]);
        assert!(started.elapsed() < Duration::from_secs(4), "{got}");
        assert!(
            stopper.join().expect("the stop"),
            "the stop ended the request"
        );
        assert_ne!(got, "one");
        assert_eq!(get(&agent, &server.url), "three");
    }

    /// A call that takes a kept connection from the pool uses it from that
    /// moment: a stop of the call that used it before, coming while that
    /// call still names it, shuts nothing of it. Here the connection is
    /// checked out by call B (ureq's check, `is_open`) before it writes,
    /// and A's stop comes in between.
    #[test]
    fn a_connection_taken_from_the_pool_is_the_taker_s_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
        let near = TcpStream::connect(listener.local_addr().unwrap()).expect("a connection");
        let (_far, _) = listener.accept().expect("accepted");
        let mut conn = Connected {
            stream: Arc::new(near),
            buffers: ureq::unversioned::transport::LazyBuffers::new(1024, 1024),
            timeout_read: None,
            timeout_write: None,
            line: Arc::new(Line::default()),
            served: 0,
        };
        let (a, b) = (Arc::new(Call::default()), Arc::new(Call::default()));
        in_call(&a, || {
            a.begin();
            conn.enlist().expect("A uses the connection");
            // A's request is done; B takes the connection from the pool.
            in_call(&b, || {
                b.begin();
                assert!(
                    ureq::unversioned::transport::Transport::is_open(&mut conn),
                    "open"
                );
            });
            assert_eq!(*conn.line.user.lock(), b.now.lock().id, "B uses it");
            // A's stop, while A still names the connection.
            assert!(a.stop()());
        });
        assert!(!conn.line.shutter.is_shut(), "A's stop shut B's connection");
    }

    /// The same through the client: call A's request is done and its
    /// connection back in the pool while A still names it; call B takes
    /// it for a request that the server answers after a while; A's stop
    /// in that while leaves B its answer.
    #[test]
    fn a_stop_of_one_call_leaves_the_next_call_its_connection() {
        let server = Server::new(vec![vec![Reply::Answer("one"), Reply::Answer("two")]]);
        let agent = Arc::new(agent());
        let a = Arc::new(Call::default());
        in_call(&a, || {
            let got = request_hops(&agent, &a, "GET", &url_of(&server.url), &[], &[], true);
            assert_eq!(answered(&got), "one");
            let (agent, url) = (agent.clone(), server.url.clone());
            let b = std::thread::spawn(move || get(&agent, &url));
            std::thread::sleep(Duration::from_millis(100));
            a.stop()();
            assert_eq!(b.join().expect("B"), "two");
        });
        assert_eq!(server.connections(), 1);
    }

    /// A stop that comes after its call has ended (nobody took the value)
    /// does not shut the connection, which went back to the client and
    /// serves the next call.
    #[test]
    fn a_stop_after_its_call_leaves_the_connection_to_the_next() {
        let server = Server::new(vec![vec![Reply::Answer("one"), Reply::Answer("two")]]);
        let agent = agent();
        let call = Arc::new(Call::default());
        assert_eq!(ask(&agent, &call, "GET", &server.url, &[]), "one");
        assert!(call.stop()());
        assert_eq!(get(&agent, &server.url), "two");
        assert_eq!(server.connections(), 1);
    }
}
