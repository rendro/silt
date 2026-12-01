//! What of the `http` module is built without its cargo feature, as
//! its types are: the texts of `HttpError`.

use crate::value::Value;

/// How many redirects `http.get` and `http.request` follow, as many as
/// ureq would.
pub(crate) const REDIRECTS_MAX: usize = 10;

/// How `HttpError` shows the variant `tag` with `fields`:
/// `None` if they are no variant of it.
pub(crate) fn error_text(tag: &str, fields: &[Value]) -> Option<String> {
    Some(match (tag, fields) {
        ("Connect", [Value::String(m, _)]) => format!("http connect failed: {m}"),
        ("Tls", [Value::String(m, _)]) => format!("http TLS error: {m}"),
        ("Timeout", []) => "http request timed out".to_string(),
        ("InvalidUrl", [Value::String(u, _)]) => format!("http invalid url: {u}"),
        ("InvalidResponse", [Value::String(m, _)]) => {
            format!("http invalid response: {m}")
        }
        ("ClosedEarly", []) => "http connection closed before response completed".to_string(),
        ("TooManyRedirects", []) => {
            format!("http too many redirects: more than {REDIRECTS_MAX}")
        }
        ("Other", [Value::String(m, _)]) => m.to_string(),
        _ => return None,
    })
}
