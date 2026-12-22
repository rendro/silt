//! `tcp.*` builtin functions: TCP listeners and streams.
//!
//! The operations that block (`accept`, `connect`, `read`,
//! `read_exact`, `write`) run on the I/O pool and the task waits for
//! their value (`Vm::io`), so the scheduler runs other tasks
//! meanwhile.
//!
//! An operation on a connection or a listener can be made to return
//! when its task stops waiting for it (cancelled, timed out, dropped
//! at the end of the program): the connection is shut down; the accept
//! is woken by a connection of the listener to itself. Its thread then
//! ends instead of blocking for as long as the peer stays silent.
//!
//! A plain connection is read and written at the same time: a task
//! that reads and a task that writes do not wait for each other; a
//! TLS connection is one object behind one lock
//! ([`TcpStreamHandle`]).

use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

use super::common::{READ_AT_ONCE, ok};
use super::typed::{self, Bytes, builtins};
use crate::runtime::handle::{Accepted, TcpListenerHandle, TcpStreamHandle};
use crate::typeinfo::bv;
use crate::value::Value;
use crate::vm::{Leave, Step, Vm, VmError};

/// The error of a `tcp` function whose operation has no value of its
/// own: `Timeout` when its deadline passed, `Other` with the
/// reason when it could not run or panicked.
pub(crate) fn tcp_timeout_err(failure: crate::vm::IoFailure<'_>) -> Value {
    use crate::vm::IoFailure;
    let error = match failure {
        IoFailure::Timeout(_) => Value::variant(bv::TCP_TIMEOUT, []),
        IoFailure::Panicked(why) | IoFailure::Refused(why) => {
            Value::variant(bv::TCP_OTHER, [Value::string(why)])
        }
    };
    Value::variant(bv::ERR, [error])
}

#[cfg(feature = "tcp-tls")]
pub(crate) use tls::{connect_tls, tls_server, tls_server_mtls};

#[cfg(feature = "tcp-tls")]
mod tls {
    //! TLS extension for the tcp module — gated by the `tcp-tls` feature.
    //!
    //! `connect_tls`, `tls_server` and `tls_server_mtls` return regular
    //! `Value::TcpStream` handles. The `Box<dyn ReadWrite>` inside the handle now carries a
    //! `rustls::StreamOwned<...>` instead of a bare `TcpStream`; from the
    //! caller's perspective `tcp.read` / `tcp.write` / `tcp.close` work
    //! identically. This is the payoff of PR 2's trait-object design.

    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::Arc;

    use rustls::pki_types::pem::{self, PemObject};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use rustls::server::WebPkiClientVerifier;
    use rustls::{
        ClientConfig, ClientConnection, ConfigBuilder, RootCertStore, ServerConfig,
        ServerConnection, WantsVerifier,
    };

    use crate::builtins::tls_provider;

    use crate::typeinfo::bv;

    use super::{
        Doing, Leave, Step, TcpStreamHandle, Value, Vm, VmError, err_closed, tcp_io_err,
        tcp_timeout_err,
    };
    use crate::builtins::typed::{self, Bytes, builtins};
    use crate::runtime::handle::{HandOver, ReadWrite, Shutter};

    builtins! {
        /// Opens a TCP connection then performs the TLS client handshake
        /// using `webpki-roots` for trust anchors. The returned stream
        /// wraps a `rustls::StreamOwned<ClientConnection, TcpStream>`
        /// behind the same `TcpStreamHandle` as plain TCP.
        ///
        /// A connect that nobody waits for any more shuts its socket
        /// down, as a handshake of `tls_server` does: a server that
        /// accepts and never answers holds no thread.
        fn connect_tls(vm, addr: &str, hostname: &str) -> Result<Step, VmError> {
            let (addr, hostname) = (addr.to_string(), hostname.to_string());
            let next_id = vm.next_tcp_id();
            let shutter = Shutter::default();
            let shut = shutter.clone();
            vm.io("tcp", tcp_timeout_err, Leave::closes(move || shut.shut()), move |_| {
                match do_connect_tls(&addr, &hostname, next_id, &shutter) {
                    Ok(handle) => Value::variant(bv::OK, [Value::TcpStream(handle)]),
                    Err(NoTls::Connection(e)) => tcp_io_err(Doing::Connecting, &e),
                    Err(NoTls::Tls(e)) => tls_err(e),
                }
            })
        }

        /// Runs the TLS server handshake on `conn` with the PEM-encoded
        /// cert chain and private key; the stream it returns wraps a
        /// `rustls::StreamOwned<ServerConnection, TcpStream>`. `conn` is
        /// taken ([`TcpStreamHandle::hand_over`]).
        fn tls_server(
            vm,
            conn: typed::TcpStream,
            cert_pem: Bytes,
            key_pem: Bytes,
        ) -> Result<Step, VmError> {
            let (cert_pem, key_pem) = (cert_pem.clone(), key_pem.clone());
            handshake(vm, conn, move || {
                server_config()?
                    .with_no_client_auth()
                    .with_single_cert(parse_cert_chain(&cert_pem)?, parse_private_key(&key_pem)?)
                    .map_err(refused_pair)
            })
        }

        /// Like `tls_server`, but the client must present a certificate
        /// chaining to one of the CAs in `client_ca_pem`
        /// (`rustls::server::WebPkiClientVerifier`): without one, or with
        /// one that does not chain, the handshake fails.
        fn tls_server_mtls(
            vm,
            conn: typed::TcpStream,
            cert_pem: Bytes,
            key_pem: Bytes,
            client_ca_pem: Bytes,
        ) -> Result<Step, VmError> {
            let (cert_pem, key_pem) = (cert_pem.clone(), key_pem.clone());
            let client_ca_pem = client_ca_pem.clone();
            handshake(vm, conn, move || {
                let certs = parse_cert_chain(&cert_pem)?;
                let key = parse_private_key(&key_pem)?;
                let ca_certs = parse_cert_chain(&client_ca_pem)
                    .map_err(|e| format!("client CA bundle: {e}"))?;
                let mut roots = RootCertStore::empty();
                for ca in ca_certs {
                    roots
                        .add(ca)
                        .map_err(|e| format!("client CA trust anchor: {e}"))?;
                }
                // `build()` requires a client certificate
                // (`allow_unauthenticated()` would let anonymous clients
                // in).
                let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), tls_provider())
                    .build()
                    .map_err(|e| format!("client verifier: {e}"))?;
                server_config()?
                    .with_client_cert_verifier(verifier)
                    .with_single_cert(certs, key)
                    .map_err(refused_pair)
            })
        }
    }

    /// The start of a server's config: on [`tls_provider`], with rustls's
    /// default protocol versions.
    fn server_config() -> Result<ConfigBuilder<ServerConfig, WantsVerifier>, String> {
        ServerConfig::builder_with_provider(tls_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("server config: {e}"))
    }

    /// `Err(Tls(why))`.
    fn tls_err(why: impl Into<Arc<str>>) -> Value {
        Value::variant(bv::ERR, [Value::variant(bv::TCP_TLS, [Value::string(why)])])
    }

    /// The step of `tcp.tls_server` and `tcp.tls_server_mtls`: `conn`
    /// is taken, and the server handshake with `config` runs over its
    /// socket on the I/O pool, as one operation that the task waits
    /// for, like a read.
    ///
    /// A handshake that nobody waits for any more (its time was over,
    /// its task was cancelled or dropped with the program) shuts its
    /// connection down, wherever it stood, as a read's does: a client
    /// that connects and sends nothing holds no thread. So does a
    /// handshake that fails: `conn`'s handle still holds the socket,
    /// which dropping the TLS side alone would not close.
    fn handshake(
        vm: &mut Vm,
        conn: &TcpStreamHandle,
        config: impl FnOnce() -> Result<ServerConfig, String> + Send + 'static,
    ) -> Result<Step, VmError> {
        let sock = match conn.hand_over() {
            Ok(sock) => sock,
            Err(HandOver::Closed) => return Ok(Step::Done(err_closed())),
            Err(HandOver::Tls) => {
                return Ok(Step::Done(tls_err("the connection speaks TLS already")));
            }
            Err(HandOver::Io(e)) => return Ok(Step::Done(tcp_io_err(Doing::Using, &e))),
        };
        let socket = match sock.try_clone() {
            Ok(socket) => socket,
            Err(e) => {
                let _ = sock.shutdown(std::net::Shutdown::Both);
                return Ok(Step::Done(tcp_io_err(Doing::Using, &e)));
            }
        };
        let next_id = vm.next_tcp_id();
        let shutter = Shutter::default();
        shutter.set(&sock);
        let shut = shutter.clone();
        let op = vm.io_op(
            tcp_timeout_err,
            Leave::closes(move || shutter.shut()),
            move |_| {
                let wrapped = config().and_then(|config| {
                    let conn = ServerConnection::new(Arc::new(config))
                        .map_err(|e| format!("server connection setup: {e}"))?;
                    TcpStreamHandle::whole(next_id, &socket, &shut, move || {
                        let stream = rustls::StreamOwned::new(conn, NoSigpipe(sock));
                        let mut wrapper = ServerStreamWrapper { inner: stream };
                        // The handshake fails here rather than at the first read.
                        wrapper.complete_io_handshake()?;
                        Ok(Box::new(wrapper) as Box<dyn ReadWrite>)
                    })
                });
                match wrapped {
                    Ok(handle) => Value::variant(bv::OK, [Value::TcpStream(handle)]),
                    Err(why) => {
                        let _ = socket.shutdown(std::net::Shutdown::Both);
                        tls_err(why)
                    }
                }
            },
        );
        vm.io_wait("tcp", op)
    }

    /// Why `tcp.connect_tls` made no connection: none at all, or none
    /// that speaks TLS with the host.
    enum NoTls {
        Connection(std::io::Error),
        Tls(String),
    }

    impl From<String> for NoTls {
        fn from(why: String) -> NoTls {
            NoTls::Tls(why)
        }
    }

    fn do_connect_tls(
        addr: &str,
        hostname: &str,
        next_id: usize,
        shutter: &Shutter,
    ) -> Result<Arc<TcpStreamHandle>, NoTls> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = ClientConfig::builder_with_provider(tls_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("client config: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let server_name = ServerName::try_from(hostname.to_string())
            .map_err(|e| format!("invalid hostname '{hostname}': {e}"))?;
        let conn = ClientConnection::new(Arc::new(config), server_name)
            .map_err(|e| format!("client connection setup: {e}"))?;
        let sock = super::connect_shuttered(addr, shutter).map_err(NoTls::Connection)?;
        // Clone the fd for the shutdown side-channel BEFORE handing the
        // socket to rustls. `StreamOwned` takes the socket by value, and
        // once inside rustls we can no longer reach the raw fd through
        // the trait object. Both handles reference the same OS fd, so a
        // `shutdown(Both)` on the clone is observed by the rustls stream.
        let socket = sock
            .try_clone()
            .map_err(|e| format!("tcp connect {addr}: {e}"))?;
        let whole = TcpStreamHandle::whole(next_id, &socket, shutter, move || {
            let stream = rustls::StreamOwned::new(conn, NoSigpipe(sock));
            let mut wrapper = ClientStreamWrapper { inner: stream };
            // The handshake fails here rather than at the first read.
            wrapper.complete_io_handshake()?;
            Ok(Box::new(wrapper) as Box<dyn ReadWrite>)
        })?;
        Ok(whole)
    }

    fn parse_cert_chain(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, String> {
        let certs: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(pem).collect();
        let certs = certs.map_err(|e| format!("parse cert chain: {}", pem_error(&e)))?;
        if certs.is_empty() {
            return Err("cert PEM contains no certificates".into());
        }
        Ok(certs)
    }

    /// Why a certificate chain and a private key make no server.
    fn refused_pair(e: rustls::Error) -> String {
        match e {
            rustls::Error::InconsistentKeys(_) => "the private key is not that of the first \
                 certificate in the cert PEM: the server's own certificate comes first, \
                 then those that signed it"
                .into(),
            e => format!("server config: {e}"),
        }
    }

    fn parse_private_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, String> {
        // (In a PEM that holds a key, base64 can spell this too.)
        let encrypted = || pem.windows(9).any(|word| word == b"ENCRYPTED");
        PrivateKeyDer::from_pem_slice(pem).map_err(|e| match e {
            _ if encrypted() => "the private key is encrypted: decrypt it first, for example \
                 with `openssl pkey -in key.pem -out plain.pem`"
                .into(),
            pem::Error::NoItemsFound => "key PEM contains no private key".into(),
            e => format!("parse private key: {}", pem_error(&e)),
        })
    }

    /// What a PEM that does not parse is: `section end "PRIVATE KEY"
    /// missing`, `illegal section start: "..."`, or the base64 decoder's
    /// own words (`InvalidCharacter(33)`).
    fn pem_error(e: &pem::Error) -> String {
        match e {
            pem::Error::MissingSectionEnd { end_marker } => {
                format!(
                    "section end {:?} missing",
                    String::from_utf8_lossy(end_marker)
                )
            }
            pem::Error::IllegalSectionStart { line } => {
                format!("illegal section start: {:?}", String::from_utf8_lossy(line))
            }
            pem::Error::Base64Decode(text) => text.clone(),
            other => format!("{other:?}"),
        }
    }

    /// Newtype wrappers so we can implement `Read`/`Write` for both client
    /// and server `StreamOwned` types behind the same trait object. The
    /// inner `StreamOwned` type already implements `Read + Write`, but the
    /// monomorphised type names differ (`ClientConnection` vs
    /// `ServerConnection`), so we wrap rather than carrying a bound through.
    ///
    /// The byte-identical impl bodies for
    /// `ClientStreamWrapper` and `ServerStreamWrapper` (same
    /// `complete_io_handshake`, same Read/Write/ReadWrite forwards) are
    /// emitted from a single `stream_wrapper!` macro arm. Adding a third
    /// connection type (e.g. a future Quic/0-RTT variant) is one
    /// invocation; before this round it was ~50 LOC of copy-paste.
    macro_rules! stream_wrapper {
        ($name:ident, $conn:ty, $peer:literal) => {
            struct $name {
                inner: rustls::StreamOwned<$conn, NoSigpipe>,
            }
            impl $name {
                fn complete_io_handshake(&mut self) -> Result<(), String> {
                    // rustls::StreamOwned negotiates lazily on first
                    // read/write. Force handshake completion now so
                    // connect_tls / tls_server failures are reported
                    // synchronously rather than at the first I/O call.
                    while self.inner.conn.is_handshaking() {
                        self.inner
                            .conn
                            .complete_io(&mut self.inner.sock)
                            .map_err(|e| {
                                let raw = e.to_string();
                                crate::builtins::common::tls_reason(&raw, $peer)
                            })?;
                    }
                    Ok(())
                }
            }
            impl Read for $name {
                fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                    self.inner.read(buf)
                }
            }
            impl Write for $name {
                fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                    self.inner.write(buf)
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    self.inner.flush()
                }
            }
            // Manual `ReadWrite` impl so `tcp.close` on Windows can reach
            // the underlying `TcpStream`'s SOCKET handle for `CancelIoEx`.
            // The blanket impl was removed when `ReadWrite::raw_socket`
            // was added.
            impl ReadWrite for $name {
                fn raw_socket(&self) -> Option<usize> {
                    self.inner.sock.0.raw_socket()
                }

                fn reads_in_parts(&self) -> bool {
                    true
                }

                fn read_buffered(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
                    // What the library has to say first (an alert, a key
                    // update) goes out, as a read of the stream sends it.
                    if self.inner.conn.wants_write() {
                        self.inner.conn.write_tls(&mut self.inner.sock)?;
                    }
                    match self.inner.conn.reader().read(buf) {
                        Ok(read) => Ok(Some(read)),
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
                        Err(e) => Err(e),
                    }
                }

                fn read_socket(&mut self) -> std::io::Result<()> {
                    match self.inner.conn.read_tls(&mut self.inner.sock) {
                        Ok(_) => match self.inner.conn.process_new_packets() {
                            Ok(_) => Ok(()),
                            Err(e) => {
                                // The alert that says why, as the stream does.
                                let _ = self.inner.conn.write_tls(&mut self.inner.sock);
                                Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
                            }
                        },
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(()),
                        Err(e) => Err(e),
                    }
                }

                fn say_end(&mut self) {
                    self.inner.conn.send_close_notify();
                    if self.inner.sock.0.set_nonblocking(true).is_err() {
                        return;
                    }
                    while self.inner.conn.wants_write() {
                        if !matches!(self.inner.conn.write_tls(&mut self.inner.sock), Ok(1..)) {
                            return;
                        }
                    }
                }
            }
        };
    }

    /// The socket under the TLS library. The library writes with
    /// `write_vectored`, which std makes a `writev`: a write to a peer
    /// that has closed or reset the connection then raises SIGPIPE, and
    /// the `silt` command, which sets the signal to its default for
    /// stdout's sake, dies by it (status 141, no message). Here every
    /// write is a `write` of std's socket, a `send` that raises no
    /// signal (MSG_NOSIGNAL on Linux; SO_NOSIGPIPE, set on every socket,
    /// on Apple's systems): the peer's close is an `Err` of the write.
    struct NoSigpipe(TcpStream);

    impl Read for NoSigpipe {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Write for NoSigpipe {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.write(buf)
        }
        // (`write_vectored` is the default: a `write` of the first
        // buffer that is not empty.)
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.flush()
        }
    }

    stream_wrapper!(ClientStreamWrapper, ClientConnection, "the server");
    stream_wrapper!(ServerStreamWrapper, ServerConnection, "the client");

    #[cfg(test)]
    mod tests {
        use super::*;

        /// A certificate and a key that make no server say which of the two
        /// is wrong: a key that is encrypted, one of another certificate (a
        /// chain that starts with the authority's).
        #[test]
        fn a_key_that_is_no_server_s_says_why() {
            let begin = |kind: &str| format!("-----BEGIN {kind}-----\n");
            let encrypted = [
                begin("ENCRYPTED PRIVATE KEY") + "AAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
                begin("RSA PRIVATE KEY")
                    + "Proc-Type: 4,ENCRYPTED\n\nAAAA\n-----END RSA PRIVATE KEY-----\n",
            ];
            for pem in encrypted {
                let why = parse_private_key(pem.as_bytes()).expect_err("encrypted");
                assert!(why.starts_with("the private key is encrypted: "), "{why}");
            }
            assert_eq!(
                parse_private_key(b"").expect_err("empty"),
                "key PEM contains no private key"
            );
            let [one, other] = ["one", "other"].map(|name| {
                rcgen::generate_simple_self_signed([name.to_string()]).expect("a certificate")
            });
            let chain = parse_cert_chain(one.cert.pem().as_bytes()).expect("a chain");
            let key = parse_private_key(other.key_pair.serialize_pem().as_bytes()).expect("a key");
            let config = server_config().expect("a config").with_no_client_auth();
            let why = config.with_single_cert(chain, key).map_err(refused_pair);
            let why = why.expect_err("another certificate's key");
            assert!(
                why.starts_with("the private key is not that of the first"),
                "{why}"
            );
        }
    }
}

// ── Helpers ────────────────────────────────────────────────────────────

/// What a tcp operation that failed was doing: it says which variant
/// of `TcpError` its failure is.
#[derive(Clone, Copy)]
pub(crate) enum Doing {
    /// `tcp.connect`: no connection was made.
    Connecting,
    /// `tcp.listen`: no listener was bound.
    Binding,
    /// Anything on a connection or a listener that exists.
    Using,
}

/// `Err(TcpError)` of the failure `err` of an operation.
///
/// A deadline that passed is `Timeout` whatever the operation. A
/// connect that fails is `Connect`, a listen that fails `Bind`, each
/// with the system's reason. On a connection that exists, the other
/// end going away is `Closed` however the system reports it (a reset,
/// an abort, a broken pipe, an end of data in the middle of a read),
/// and anything else is `Other`.
pub(crate) fn tcp_io_err(doing: Doing, err: &std::io::Error) -> Value {
    use std::io::ErrorKind;
    let reason = || vec![Value::string(err.to_string())];
    let variant = match (err.kind(), doing) {
        (ErrorKind::TimedOut | ErrorKind::WouldBlock, _) => Value::variant(bv::TCP_TIMEOUT, []),
        (_, Doing::Connecting) => Value::variant(bv::TCP_CONNECT, reason()),
        (_, Doing::Binding) => Value::variant(bv::TCP_BIND, reason()),
        (
            ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::NotConnected
            | ErrorKind::UnexpectedEof,
            Doing::Using,
        ) => Value::variant(bv::TCP_CLOSED, []),
        (_, Doing::Using) => Value::variant(bv::TCP_OTHER, reason()),
    };
    Value::variant(bv::ERR, [variant])
}

/// The most that one read of what a peer sends may take: a call of
/// `tcp.read_exact`, a line of `stream.tcp_lines` (10,000,000 bytes, as an
/// http body). What comes from the network is limited, so that a peer
/// does not decide how much memory the program takes; a file and stdin
/// are not.
pub(crate) const READ_MAX: usize = crate::value::MAX_COLLECTION_LEN;

/// Build `Err(Other(msg))` for string-form failures (TLS stringly
/// errors from the rustls code path; ad-hoc arg/validation failures).
fn err(s: impl Into<Arc<str>>) -> Value {
    Value::variant(bv::ERR, [Value::variant(bv::TCP_OTHER, [Value::string(s)])])
}

/// Build `Err(Closed)`.
fn err_closed() -> Value {
    Value::variant(bv::ERR, [Value::variant(bv::TCP_CLOSED, [])])
}

/// What an accept on a listener that an `http.serve` has to itself
/// says.
const SERVED: &str = "the listener is served by http.serve";

/// The error of an accept on a listener that an `http.serve` has to
/// itself.
fn served(listener: &TcpListenerHandle) -> Option<Value> {
    listener.is_served().then(|| err(SERVED))
}

/// An accept on `listener`, on the I/O pool: the operation of
/// `tcp.accept`, and of each accept of `http.serve`. Its value is
/// `Ok(TcpStream)` or `Err(TcpError)`. It is given up when its waiter
/// goes ([`TcpListenerHandle::stop`]). `server` says that it is the
/// accept of the `http.serve` that has the listener: it also takes the
/// other connections that are ready, for the server to take from the
/// listener ([`TcpListenerHandle::take_kept`]); any other accept ends
/// with an error when a server takes the listener.
pub(crate) fn accept_op(
    vm: &mut Vm,
    listener: &Arc<TcpListenerHandle>,
    server: bool,
) -> crate::vm::IoOp {
    let next_id = vm.next_tcp_id();
    let (accepting, stopping, listener) = (listener.clone(), listener.clone(), listener.clone());
    let leave = Leave::Returns {
        // An accept that has claimed its connection is on its way
        // back.
        interrupt: Some(Box::new(move |wanted| {
            if !wanted.claimed() {
                stopping.stop(wanted)
            }
        })),
        // A connection that came just as the task stopped waiting (it
        // was cancelled, its deadline passed) reached no task: only the
        // operation's value holds it. It is a client's, and goes to the
        // next accept.
        give_back: Some(Box::new(move |value| {
            if let Value::Variant(variant) = value
                && variant.is(bv::OK)
                && let [Value::TcpStream(conn)] = variant.fields()
                && let Some(socket) = conn.socket()
            {
                listener.keep(socket);
            }
        })),
    };
    vm.io_op(tcp_timeout_err, leave, move |wanted| {
        match accepting.accept(wanted, server) {
            Ok(Accepted::Conn(stream)) => Value::variant(
                bv::OK,
                [Value::TcpStream(TcpStreamHandle::plain(next_id, stream))],
            ),
            // Given up: nobody reads the value, or a task that was
            // cancelled, or whose time is over, in the steps it has
            // left.
            Ok(Accepted::GivenUp) => err_closed(),
            // A server took the listener while the accept waited.
            Ok(Accepted::Served) => err(SERVED),
            Ok(Accepted::Closed) => err_closed(),
            Err(e) => tcp_io_err(Doing::Using, &e),
        }
    })
}

/// How many connections that wait to be accepted a listener's queue
/// holds: what Linux allows by default (`net.core.somaxconn`), where
/// the 128 of `TcpListener::bind` are soon passed by a burst of
/// clients. The system caps the number at its own limit; a client
/// beyond the queue is refused on Windows, and on Linux and macOS is
/// left to try again, a second or more later each time. On Windows the
/// number is given as `SOMAXCONN_HINT(4096)`, which the system takes
/// as it is (within 200 and 65535); a plain number is capped at a
/// limit of its own there.
const BACKLOG: i32 = if cfg!(windows) { -4096 } else { 4096 };

/// Bind a listener to `addr` (as `TcpListener::bind` does: each
/// address it names in turn, the address reused on Unix), with a queue
/// of [`BACKLOG`] connections. (A listening socket's queue is the one
/// it was first given on Windows, whatever it is asked later: the
/// socket is made here, not by `TcpListener::bind`.)
pub(crate) fn bind(addr: &str) -> std::io::Result<TcpListener> {
    let mut last = None;
    for addr in addresses(addr)? {
        match bind_to(addr) {
            Ok(listener) => return Ok(listener),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "could not resolve to any addresses",
        )
    }))
}

/// The addresses that `addr` names, `host:port`. One the system cannot
/// read as such (no port, a port out of range) is refused with the text
/// as it was given and the form it takes.
fn addresses(addr: &str) -> std::io::Result<std::vec::IntoIter<std::net::SocketAddr>> {
    use std::net::ToSocketAddrs;
    addr.to_socket_addrs().map_err(|e| match e.kind() {
        std::io::ErrorKind::InvalidInput => {
            // (std's text of a port that is there but no port.)
            let hint = match e.to_string() == "invalid port value" {
                true => "a port is a whole number from 0 to 65535",
                false => "expected host:port, such as 127.0.0.1:8080",
            };
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{e} `{addr}` ({hint})"),
            )
        }
        _ => e,
    })
}

/// [`bind`] to the one address `addr`.
fn bind_to(addr: std::net::SocketAddr) -> std::io::Result<TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    socket.listen(BACKLOG)?;
    Ok(socket.into())
}

/// `addr` as the address of a peer is written: an IPv4 client of a
/// dual-stack listener (`[::]`) by its IPv4 address (`127.0.0.1:5000`),
/// not the IPv6 form the system gives it (`[::ffff:127.0.0.1]:5000`).
/// `tcp.peer_addr` and `http.serve`'s `Request.peer` write it so.
pub(crate) fn canonical(addr: std::net::SocketAddr) -> std::net::SocketAddr {
    std::net::SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// Connect to `addr` (as `TcpStream::connect` does: each address it
/// names in turn) so that `shutter` can end the connect: each socket is
/// made and given to the shutter before it connects, and a shut of it
/// shuts it down. On Linux that ends a connect that waits for its peer,
/// so a task that stops waiting for `tcp.connect` or `tcp.connect_tls`
/// (cancelled, ended by its deadline) leaves no thread behind. Whether
/// other systems end the connect so is not known: there, and on Linux
/// too until the connect has returned, the operation counts among those
/// that cannot be interrupted ([`Shutter::connecting`]), whose number is
/// bounded. (The name lookup before it cannot be interrupted: it ends
/// by the system's own time.)
///
/// [`Shutter::connecting`]: crate::runtime::handle::Shutter::connecting
pub(crate) fn connect_shuttered(
    addr: &str,
    shutter: &crate::runtime::handle::Shutter,
) -> std::io::Result<TcpStream> {
    let mut last = None;
    for addr in addresses(addr)? {
        match connect_shuttered_to(addr, shutter, None) {
            Ok(stream) => return Ok(stream),
            Err(e) if e.kind() == std::io::ErrorKind::NotConnected && shutter.is_shut() => {
                return Err(e);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "could not resolve to any addresses",
        )
    }))
}

/// [`connect_shuttered`] to the one address `addr`, within `time` if
/// one is given (`TimedOut` after it). `NotConnected` when the shutter
/// was shut.
pub(crate) fn connect_shuttered_to(
    addr: std::net::SocketAddr,
    shutter: &crate::runtime::handle::Shutter,
    time: Option<std::time::Duration>,
) -> std::io::Result<TcpStream> {
    let given_up = || std::io::Error::from(std::io::ErrorKind::NotConnected);
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(addr),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    let stream = TcpStream::from(socket);
    // Nobody waits for the connect any more: it ends here.
    if !shutter.connecting(&stream) {
        return Err(given_up());
    }
    let socket = socket2::Socket::from(stream);
    let connected = match time {
        Some(time) => socket.connect_timeout(&addr.into(), time),
        None => socket.connect(&addr.into()),
    };
    shutter.connected();
    if shutter.is_shut() {
        return Err(given_up());
    }
    connected.map(|()| socket.into())
}

/// What makes an operation on `stream` return when nobody waits for
/// it any more: the connection is shut down.
fn stopper(stream: &Arc<TcpStreamHandle>) -> impl FnOnce() -> bool + Send + 'static {
    let stream = stream.clone();
    move || {
        stream.shut_down();
        true
    }
}

/// The step of a read or a write on `stream`: `op` runs on the I/O
/// pool, and the task waits for its value.
///
/// A wait that ends without that value ends the connection: its
/// time was over (`SILT_IO_TIMEOUT`), its task was cancelled (so by
/// a `task.deadline` that passed, whose function is a task), or
/// dropped with the program. The connection is shut down then,
/// wherever the operation stood: it was queued, it ran (the shutdown
/// makes it return, and its thread end), or its value had come and
/// nobody took it (what a read took is gone with it). What a timeout
/// leaves of a connection does not depend on the moment at which it
/// came.
fn on_connection(
    vm: &mut Vm,
    stream: &Arc<TcpStreamHandle>,
    op: impl FnOnce() -> Value + Send + 'static,
) -> Result<Step, VmError> {
    let unheard = stopper(stream);
    // A close() that races with an operation in flight surfaces that
    // operation's own result. Only a call on a connection that was
    // closed before is rejected here.
    if stream.is_closed() {
        return Ok(Step::Done(err_closed()));
    }
    let op = vm.io_op(tcp_timeout_err, Leave::closes(unheard), move |_| op());
    vm.io_wait("tcp", op)
}

// ── The functions ──────────────────────────────────────────────────────

builtins! {
    // ── Without waiting ────────────────────────────────────────────────

    fn listen(vm, addr: &str) -> Value {
        let id = vm.next_tcp_id();
        match bind(addr) {
            Ok(listener) => ok(Value::TcpListener(Arc::new(TcpListenerHandle::new(id, listener)))),
            Err(e) => tcp_io_err(Doing::Binding, &e),
        }
    }

    fn local_port(listener: typed::TcpListener) -> Result<i64, VmError> {
        match listener.local_addr() {
            Ok(addr) => Ok(i64::from(addr.port())),
            Err(e) => Err(VmError::new(format!(
                "tcp.local_port: the listener has no address: {e}"
            ))),
        }
    }

    fn close(stream: typed::TcpStream) {
        stream.close();
    }

    // Later connects are refused, a waiting accept (an `http.serve`'s
    // too) returns `Err(Closed)`; a second close does nothing.
    fn close_listener(listener: typed::TcpListener) {
        listener.close();
    }

    fn peer_addr(stream: typed::TcpStream) -> Value {
        if stream.is_closed() {
            return err_closed();
        }
        match stream.peer_addr() {
            Ok(addr) => ok(Value::string(canonical(addr).to_string())),
            Err(e) => tcp_io_err(Doing::Using, &e),
        }
    }

    fn set_nodelay(stream: typed::TcpStream, on: bool) -> Value {
        if stream.is_closed() {
            return err_closed();
        }
        match stream.set_nodelay(on) {
            Ok(()) => ok(Value::Unit),
            Err(e) => tcp_io_err(Doing::Using, &e),
        }
    }

    // ── Cooperative I/O ────────────────────────────────────────────────

    fn accept(vm, listener: typed::TcpListener) -> Result<Step, VmError> {
        if listener.is_closed() {
            return Ok(Step::Done(err_closed()));
        }
        if let Some(served) = served(listener) {
            return Ok(Step::Done(served));
        }
        let op = accept_op(vm, listener, false);
        vm.io_wait("tcp", op)
    }

    // A connect that nobody waits for any more (cancelled, ended by its
    // deadline) is ended: its socket is shut down.
    fn connect(vm, addr: &str) -> Result<Step, VmError> {
        let addr = addr.to_string();
        let next_id = vm.next_tcp_id();
        let shutter = crate::runtime::handle::Shutter::default();
        let shut = shutter.clone();
        vm.io("tcp", tcp_timeout_err, Leave::closes(move || shut.shut()), move |_| {
            match connect_shuttered(&addr, &shutter) {
                Ok(stream) => Value::variant(
                    bv::OK,
                    [Value::TcpStream(TcpStreamHandle::plain(next_id, stream))],
                ),
                Err(e) => tcp_io_err(Doing::Connecting, &e),
            }
        })
    }

    fn read(vm, stream: typed::TcpStream, max: i64) -> Result<Step, VmError> {
        let Ok(max @ 1..) = usize::try_from(max) else {
            return Err(VmError::new("tcp.read: max must be positive".into()));
        };
        let stream = stream.clone();
        on_connection(vm, &stream.clone(), move || {
            // One read takes no more than this at once, whatever was
            // asked for: the buffer is for what can arrive, not for
            // the number.
            let mut buf = vec![0u8; max.min(READ_AT_ONCE)];
            match stream.read(&mut buf) {
                Ok(n) => {
                    buf.truncate(n);
                    Value::variant(bv::OK, [Value::Bytes(Arc::new(buf))])
                }
                Err(e) => {
                    // If the stream was closed (locally) while/before this
                    // read, surface as EOF rather than the platform-specific
                    // cancellation error (Windows: WSACancelBlockingCall /
                    // WSA_OPERATION_ABORTED from CancelIoEx in close()).
                    if stream.is_closed() {
                        Value::variant(bv::OK, [Value::Bytes(Arc::new(Vec::new()))])
                    } else {
                        tcp_io_err(Doing::Using, &e)
                    }
                }
            }
        })
    }

    // At most READ_MAX bytes: a length the peer sent cannot make the
    // program wait for, and hold, more than that.
    fn read_exact(vm, stream: typed::TcpStream, n: i64) -> Result<Step, VmError> {
        let Ok(n @ 1..) = usize::try_from(n) else {
            return Err(VmError::new("tcp.read_exact: n must be positive".into()));
        };
        if n > READ_MAX {
            return Ok(Step::Done(err(format!(
                "tcp.read_exact: {n} bytes is more than the {READ_MAX} one read may take"
            ))));
        }
        let stream = stream.clone();
        on_connection(vm, &stream.clone(), move || {
            match stream.read_exact(n) {
                Ok(buf) => Value::variant(bv::OK, [Value::Bytes(Arc::new(buf))]),
                Err(e) => tcp_io_err(Doing::Using, &e),
            }
        })
    }

    fn write(vm, stream: typed::TcpStream, data: Bytes) -> Result<Step, VmError> {
        let (stream, buf) = (stream.clone(), data.clone());
        on_connection(vm, &stream.clone(), move || {
            match stream.write_all(&buf) {
                Ok(()) => Value::variant(bv::OK, [Value::Unit]),
                Err(e) => tcp_io_err(Doing::Using, &e),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    /// The variant of `Err(TcpError)` that `tcp_io_err` makes.
    fn variant(doing: Doing, kind: ErrorKind) -> String {
        let Value::Variant(result) = tcp_io_err(doing, &Error::from(kind)) else {
            panic!("an Err");
        };
        assert!(result.is(bv::ERR));
        match result.fields() {
            [Value::Variant(error)] => error.name().to_string(),
            other => panic!("one TcpError, not {other:?}"),
        }
    }

    /// A peer's address is written as itself: an IPv4 client of a
    /// dual-stack listener by its IPv4 address.
    #[test]
    fn a_peer_s_address_is_its_canonical_form() {
        let shown = |s: &str| canonical(s.parse().expect("an address")).to_string();
        assert_eq!(shown("[::ffff:127.0.0.1]:5000"), "127.0.0.1:5000");
        assert_eq!(shown("[::1]:5000"), "[::1]:5000");
        assert_eq!(shown("10.0.0.2:80"), "10.0.0.2:80");
    }

    /// The other end going away is `Closed` on a connection, however the
    /// system reports it: a reset read is no failed connect.
    #[test]
    fn a_connection_the_other_end_dropped_is_closed() {
        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::BrokenPipe,
            ErrorKind::NotConnected,
            ErrorKind::UnexpectedEof,
        ] {
            assert_eq!(variant(Doing::Using, kind), "Closed", "{kind:?}");
        }
        assert_eq!(variant(Doing::Using, ErrorKind::PermissionDenied), "Other");
    }

    /// A connect that fails is `Connect` and a listen that fails `Bind`,
    /// whatever the reason; a deadline that passed is `Timeout` for
    /// every operation.
    #[test]
    fn a_failure_is_named_after_the_operation() {
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionReset,
            ErrorKind::AddrNotAvailable,
            ErrorKind::InvalidInput,
        ] {
            assert_eq!(variant(Doing::Connecting, kind), "Connect", "{kind:?}");
        }
        for kind in [
            ErrorKind::AddrInUse,
            ErrorKind::AddrNotAvailable,
            ErrorKind::PermissionDenied,
        ] {
            assert_eq!(variant(Doing::Binding, kind), "Bind", "{kind:?}");
        }
        for doing in [Doing::Connecting, Doing::Binding, Doing::Using] {
            assert_eq!(variant(doing, ErrorKind::TimedOut), "Timeout");
            assert_eq!(variant(doing, ErrorKind::WouldBlock), "Timeout");
        }
    }

    /// A listener holds a burst of connections that nobody has
    /// accepted yet, beyond the 128 of `TcpListener::bind`: each
    /// connect is made at once, not refused (Windows) or left to try
    /// again (Linux). (On macOS the system caps the queue at 128 by
    /// default: the test is not its own.)
    #[test]
    #[cfg(any(target_os = "linux", windows))]
    fn a_listener_holds_a_burst_beyond_128_connections() {
        use std::time::Duration;
        #[cfg(target_os = "linux")]
        {
            // The system's cap, where a machine has lowered it.
            let cap = std::fs::read_to_string("/proc/sys/net/core/somaxconn")
                .ok()
                .and_then(|text| text.trim().parse::<usize>().ok());
            if cap.is_some_and(|cap| cap < 300) {
                return;
            }
        }
        let listener = bind("127.0.0.1:0").expect("a listener");
        let addr = listener.local_addr().expect("its address");
        let held: Vec<TcpStream> = (0..300)
            .map(|n| {
                TcpStream::connect_timeout(&addr, Duration::from_secs(5))
                    .unwrap_or_else(|e| panic!("connect {n} of 300: {e}"))
            })
            .collect();
        assert_eq!(held.len(), 300);
    }

    /// A connect that waits for its peer ends when its shutter is shut
    /// (Linux): the connect of `tcp.connect` that nobody waits for any
    /// more frees its thread. (It waited for the system's own time, two
    /// minutes, for a peer that does not answer.) While it waits, the
    /// shut says that it did not end the operation: the operation counts
    /// among those that cannot be interrupted until the connect returns.
    /// (Where the system refuses a connect to a full queue instead of
    /// letting it wait, as Windows does, there is no such connect to
    /// make: the test is Linux's.)
    #[test]
    #[cfg(target_os = "linux")]
    fn a_shut_ends_a_connect_that_waits_for_its_peer() {
        use std::net::SocketAddr;
        use std::time::Duration;
        // A listener whose queue is full, so the system does not answer a
        // further connect: it waits. The queue is filled with connects
        // that are never accepted, until one of them waits.
        let listener = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)
            .expect("a socket");
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        listener.bind(&any.into()).expect("bound");
        listener.listen(0).expect("listening");
        let addr = listener.local_addr().unwrap().as_socket().unwrap();
        let mut held = Vec::new();
        let full =
            (0..64).any(
                |_| match TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
                    Ok(conn) => {
                        held.push(conn);
                        false
                    }
                    Err(e) => e.kind() == ErrorKind::TimedOut || e.kind() == ErrorKind::WouldBlock,
                },
            );
        assert!(full, "a connect to the full queue waits");
        let shutter = crate::runtime::handle::Shutter::default();
        let (done, result) = std::sync::mpsc::channel();
        let connecting = shutter.clone();
        std::thread::spawn(move || {
            let _ = done.send(connect_shuttered(&addr.to_string(), &connecting));
        });
        // While it waits, or before: either way it ends. (If the shut
        // came before the connect began, it is not counted as ended
        // either: the socket was given to the shutter first.)
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !shutter.shut(),
            "a shut while the connect waits ends nothing yet"
        );
        let connected = result
            .recv_timeout(Duration::from_secs(30))
            .expect("the connect ended when its shutter was shut");
        assert_eq!(
            connected.map(drop).map_err(|e| e.kind()),
            Err(ErrorKind::NotConnected)
        );
        drop(held);
    }
}
