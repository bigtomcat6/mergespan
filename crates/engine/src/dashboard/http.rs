// SPDX-License-Identifier: AGPL-3.0-only
//! Runtime-neutral HTTP request and response values.
//!
//! The engine never depends on `axum`, `worker` or any other server crate.
//! A runtime converts its native request into [`Request`], calls
//! [`crate::dashboard::Dashboard::handle`], and converts the returned
//! [`Response`] back into its own type.
//!
//! Header names are compared case-insensitively even though adapters are
//! expected to lowercase them. Header values are limited in size by the
//! adapters; the engine only enforces the small dashboard limits it needs.

/// Maximum accepted dashboard request body (64 KiB).
pub const MAX_DASHBOARD_BODY_BYTES: usize = 64 * 1024;
/// Maximum accepted cookie header (8 KiB).
pub const MAX_COOKIE_BYTES: usize = 8 * 1024;

/// A parsed HTTP request.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub method: String,
    /// Request path only, still percent-encoded.
    pub path: String,
    /// Raw query string without `?`.
    pub query: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// Build a request with no body. A `?` in the path is split into the
    /// query string, which keeps test and adapter construction unambiguous.
    pub fn new(method: impl Into<String>, path: impl Into<String>) -> Self {
        let path = path.into();
        let (path, query) = match path.split_once('?') {
            Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
            None => (path, None),
        };
        Self {
            method: method.into(),
            path,
            query,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Append a header. Adapters lowercase names; this also accepts any case.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .push((name.into().to_ascii_lowercase(), value.into()));
        self
    }

    /// Set or replace a header (used by tests and adapters that normalise
    /// duplicate headers).
    pub fn set_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name = name.into().to_ascii_lowercase();
        self.headers.retain(|(candidate, _)| *candidate != name);
        self.headers.push((name, value.into()));
    }

    /// First value of a header, case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Read one cookie value.
    ///
    /// A duplicate cookie name is rejected: an attacker must not be able to
    /// choose which of two values the server trusts. A malformed header is
    /// treated as no cookie for read routes and as an authentication failure
    /// for protected routes.
    pub fn cookie(&self, name: &str) -> Result<Option<&str>, CookieError> {
        let mut found: Option<&str> = None;
        for header in self
            .headers
            .iter()
            .filter(|(candidate, _)| candidate.eq_ignore_ascii_case("cookie"))
        {
            if header.1.len() > MAX_COOKIE_BYTES {
                return Err(CookieError::TooLarge);
            }
            for part in header.1.split(';') {
                let Some((key, value)) = part.trim().split_once('=') else {
                    continue;
                };
                if key.trim() == name {
                    let value = value.trim();
                    if found.is_some() {
                        return Err(CookieError::Duplicate);
                    }
                    found = Some(value);
                }
            }
        }
        Ok(found)
    }

    /// Parse the query string into decoded key/value pairs.
    pub fn query_pairs(&self) -> Result<Vec<(String, String)>, RequestError> {
        let Some(query) = &self.query else {
            return Ok(Vec::new());
        };
        if query.len() > 4096 {
            return Err(RequestError::QueryTooLong);
        }
        let mut pairs = Vec::new();
        for part in query.split('&') {
            if part.is_empty() {
                continue;
            }
            let (key, value) = match part.split_once('=') {
                Some((key, value)) => (key, value),
                None => (part, ""),
            };
            pairs.push((percent_decode_query(key)?, percent_decode_query(value)?));
        }
        Ok(pairs)
    }

    /// First decoded value for a query key.
    pub fn query_param(&self, name: &str) -> Result<Option<String>, RequestError> {
        Ok(self
            .query_pairs()?
            .into_iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value))
    }
}

/// Cookie parsing failures. The caller decides whether this is "absent" or
/// "unauthenticated"; it is never treated as a valid identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CookieError {
    TooLarge,
    Duplicate,
}

/// Request parsing failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestError {
    QueryTooLong,
    InvalidPercentEncoding,
    TooLarge,
    InvalidHeader,
    /// A query parameter is present but violates the endpoint contract.
    InvalidQuery,
}

/// An HTTP response with lowercase header names.
#[derive(Clone, Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// Build a response and apply the dashboard's security headers.
    pub fn new(status: u16, content_type: Option<&'static str>, body: impl Into<Vec<u8>>) -> Self {
        let mut response = Self {
            status,
            headers: security_headers(),
            body: body.into(),
        };
        if let Some(content_type) = content_type {
            response
                .headers
                .push(("content-type".into(), content_type.into()));
        }
        response
    }

    /// JSON response. `content_type` includes the charset used by the API.
    pub fn json(status: u16, value: impl serde::Serialize) -> Self {
        let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
        Self::new(status, Some("application/json"), body)
    }

    /// HTML response.
    pub fn html(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self::new(status, Some("text/html; charset=utf-8"), body)
    }

    /// Empty response with a status only.
    pub fn empty(status: u16) -> Self {
        Self::new(status, None, Vec::new())
    }

    /// Redirect response. The `Location` is always an absolute URL built from
    /// the configured origin or GitHub's fixed authorize endpoint.
    pub fn redirect(location: String) -> Self {
        let mut response = Self::new(302, Some("text/plain; charset=utf-8"), b"");
        response.set_header("location", location);
        response.set_header("cache-control", "no-store");
        response
    }

    /// Set or replace a header.
    pub fn set_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name = name.into().to_ascii_lowercase();
        self.headers.retain(|(candidate, _)| *candidate != name);
        self.headers.push((name, value.into()));
    }

    /// Append a header without replacing existing values (for `Set-Cookie`).
    pub fn push_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.headers
            .push((name.into().to_ascii_lowercase(), value.into()));
    }

    /// Case-insensitive header lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// The three headers required by section 6 of the implementation spec.
pub fn security_headers() -> Vec<(String, String)> {
    vec![
        (
            "content-security-policy".into(),
            "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
                .into(),
        ),
        ("x-content-type-options".into(), "nosniff".into()),
        ("referrer-policy".into(), "same-origin".into()),
    ]
}

/// Apply the security headers to an already-built response (used by runtimes
/// for their own static or error responses).
pub fn apply_security_headers(response: &mut Response) {
    for (name, value) in security_headers() {
        if response.header(&name).is_none() {
            response.headers.push((name, value));
        }
    }
}

/// Percent-encode one query component (RFC 3986 unreserved characters only).
pub fn percent_encode_query(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Decode one query component. `+` means space; `%XX` must be valid UTF-8.
pub fn percent_decode_query(input: &str) -> Result<String, RequestError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = hex(bytes.get(index + 1).copied())?;
                let low = hex(bytes.get(index + 2).copied())?;
                out.push((high << 4) | low);
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| RequestError::InvalidPercentEncoding)
}

/// Decode a path segment. Unlike a query component, `+` is literal and an
/// encoded `/` is rejected: GitHub owners and repository names never contain a
/// slash, and accepting one would change the route shape.
pub fn percent_decode_path(input: &str) -> Result<String, RequestError> {
    let decoded = percent_decode_query(input)?;
    if decoded.contains('/') {
        return Err(RequestError::InvalidPercentEncoding);
    }
    Ok(decoded)
}

fn hex(byte: Option<u8>) -> Result<u8, RequestError> {
    match byte {
        Some(b'0'..=b'9') => Ok(byte.unwrap() - b'0'),
        Some(b'a'..=b'f') => Ok(byte.unwrap() - b'a' + 10),
        Some(b'A'..=b'F') => Ok(byte.unwrap() - b'A' + 10),
        _ => Err(RequestError::InvalidPercentEncoding),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_decoding() {
        let request = Request::new("GET", "/api/v1/repos/o/r/events")
            .with_header("Cookie", "a=1; mergespan_session=abc.def")
            .with_header("X-Test", "one");
        assert_eq!(request.header("x-test"), Some("one"));
        assert_eq!(
            request.cookie("mergespan_session").unwrap(),
            Some("abc.def")
        );
        let request = Request::new("GET", "/").with_header("Cookie", "a=1; a=2");
        assert_eq!(request.cookie("a").unwrap_err(), CookieError::Duplicate);
    }

    #[test]
    fn query_parameters_decode_plus_and_percent() {
        let request = Request::new("GET", "/")
            .with_header("Cookie", "")
            .with_header("Cookie", "");
        let request = Request {
            query: Some("q=a+b%2Fc&limit=10".into()),
            ..request
        };
        assert_eq!(
            request.query_pairs().unwrap(),
            vec![
                ("q".to_owned(), "a b/c".to_owned()),
                ("limit".to_owned(), "10".to_owned())
            ]
        );
    }

    #[test]
    fn path_rejects_encoded_slash() {
        assert_eq!(
            percent_decode_path("a%2Fb").unwrap_err(),
            RequestError::InvalidPercentEncoding
        );
    }

    #[test]
    fn security_headers_are_present() {
        let response = Response::json(401, serde_json::json!({"error": "x"}));
        assert!(response.header("content-security-policy").is_some());
        assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(response.header("referrer-policy"), Some("same-origin"));
    }
}
