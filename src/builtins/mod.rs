//! Builtin function modules for the Silt VM.
//!
//! Each submodule implements a family of builtin functions (e.g. `string.*`,
//! `list.*`) and exposes a single `call` entry point that the main VM dispatch
//! delegates to.

pub(crate) mod applicative;
pub(crate) mod bytes;
pub(crate) mod collections;
pub(crate) mod common;
pub(crate) mod concurrency;
pub(crate) mod core;
pub(crate) mod crypto;
pub(crate) mod csv;
pub(crate) mod data;
pub(crate) mod decode;
pub(crate) mod guard;
#[cfg(feature = "http")]
pub mod http;
pub(crate) mod http_error;
pub(crate) mod io;
pub(crate) mod json;
pub(crate) mod numeric;
#[cfg(feature = "postgres")]
pub mod postgres;
pub(crate) mod prelude;
pub(crate) mod process;
pub(crate) mod regex;
pub mod registry;
pub(crate) mod stdin;
pub(crate) mod stream;
pub(crate) mod string;
#[cfg(feature = "tcp")]
pub(crate) mod tcp;
pub(crate) mod time;
pub(crate) mod toml;
pub(crate) mod typed;
pub(crate) mod url;
pub(crate) mod uuid;

/// The crypto of every TLS connection silt makes or takes
/// (`tcp.connect_tls`, `tcp.tls_server`, `tcp.tls_server_mtls`, the
/// http client): rustls's `ring`. The one place silt names it; each
/// TLS config is built on it, and no process-wide default is installed.
/// One `Arc` for the process: the http client pools its connections by
/// the provider's identity.
///
/// rustls deprecates `ring`'s provider (it has no post-quantum key
/// exchange); the one that has, `aws-lc-rs`, would bring a C build
/// (cmake) into every build of silt.
///
/// The key exchange groups are named here, X25519 first, so that no
/// update of rustls moves them: a client of silt sends its key share for
/// X25519, as common clients do. (A server of silt picks by rustls's own
/// ranking whatever their order: P-384 over X25519.)
#[cfg(any(feature = "http", feature = "tcp-tls"))]
pub fn tls_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
    use std::sync::{Arc, LazyLock};
    #[allow(deprecated)]
    static PROVIDER: LazyLock<Arc<rustls::crypto::CryptoProvider>> = LazyLock::new(|| {
        Arc::new(rustls::crypto::CryptoProvider {
            kx_groups: vec![X25519, SECP256R1, SECP384R1],
            ..rustls::crypto::ring::default_provider()
        })
    });
    PROVIDER.clone()
}

/// The text of a variant of a builtin error enum, as it is shown
/// (`"{e}"`, the `error:` line of a `main` that returns it). `None` if
/// the variant is of no builtin error enum that is built (a program's
/// own enum is shown as any variant is).
///
/// The enum is found by its type's id (`Registry::error_module`), and
/// its module says what each variant reads as (`error:` of `module!`).
pub(crate) fn error_text(error: &crate::value::Variant) -> Option<String> {
    let text = registry::registry().error_module(error.type_id())?.text?;
    text(error.name(), error.fields())
}
