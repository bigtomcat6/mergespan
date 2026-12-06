//! Small HTTPS fetch helper for the Workers runtime.
//!
//! It deliberately does not retry: the durable outbox owns retries and backoff.
//! It does provide the boundaries the platform needs:
//!
//! * HTTPS only,
//! * bounded manual redirects with method/body rewriting and credential
//!   stripping on cross-origin hops,
//! * bounded response bodies,
//! * rate-limit information surfaced as a typed error instead of an opaque
//!   status code,
//! * typed transport/error results that never include request credentials.

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use std::fmt;
use url::Url;

/// Default number of redirects followed by [`FetchClient`].
pub const DEFAULT_MAX_REDIRECTS: u8 = 3;
/// Default maximum response body size (2 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const ERROR_BODY_SNIPPET_CHARS: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self {
            method: HttpMethod::Get,
            url: url.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    pub fn post_json(url: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            method: HttpMethod::Post,
            url: url.into(),
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: Some(body.into().into_bytes()),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn text(&self) -> Result<&str, HttpError> {
        std::str::from_utf8(&self.body).map_err(|_| HttpError::InvalidUtf8)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RateLimit {
    pub limit: Option<u64>,
    pub remaining: Option<u64>,
    pub reset_epoch_s: Option<u64>,
    pub retry_after_s: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FetchPolicy {
    pub max_redirects: u8,
    pub max_response_bytes: usize,
}

impl Default for FetchPolicy {
    fn default() -> Self {
        Self {
            max_redirects: DEFAULT_MAX_REDIRECTS,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpError {
    InvalidUrl,
    InsecureScheme,
    TooManyRedirects,
    RedirectWithoutLocation,
    InvalidLocation,
    BodyTooLarge {
        limit: usize,
    },
    InvalidUtf8,
    InvalidHeader,
    RateLimited {
        retry_after_s: Option<u64>,
        reset_epoch_s: Option<u64>,
    },
    Status {
        status: u16,
        body: String,
    },
    /// The runtime aborted a fetch that exceeded its wall-clock bound.
    Timeout,
    Transport,
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl => f.write_str("invalid URL"),
            Self::InsecureScheme => f.write_str("only HTTPS URLs are allowed"),
            Self::TooManyRedirects => f.write_str("too many redirects"),
            Self::RedirectWithoutLocation => f.write_str("redirect response has no Location"),
            Self::InvalidLocation => f.write_str("redirect Location is invalid"),
            Self::BodyTooLarge { limit } => {
                write!(f, "response body exceeds the {limit}-byte limit")
            }
            Self::InvalidUtf8 => f.write_str("response body is not valid UTF-8"),
            Self::InvalidHeader => f.write_str("invalid HTTP header"),
            Self::RateLimited { .. } => f.write_str("upstream rate limit reached"),
            Self::Status { status, .. } => write!(f, "upstream returned status {status}"),
            Self::Timeout => f.write_str("upstream request timed out"),
            Self::Transport => f.write_str("HTTP transport failed"),
        }
    }
}

impl std::error::Error for HttpError {}

/// Stateless fetch client. Rate-limit state is not held here; callers persist
/// retry decisions in the outbox.
#[derive(Clone, Debug, Default)]
pub struct FetchClient {
    policy: FetchPolicy,
}

impl FetchClient {
    pub fn new(policy: FetchPolicy) -> Self {
        Self { policy }
    }

    #[cfg(target_arch = "wasm32")]
    pub async fn send(&self, mut request: HttpRequest) -> Result<HttpResponse, HttpError> {
        self.send_with_timeout(&mut request, None).await
    }

    #[cfg(target_arch = "wasm32")]
    async fn send_with_timeout(
        &self,
        request: &mut HttpRequest,
        timeout: Option<std::time::Duration>,
    ) -> Result<HttpResponse, HttpError> {
        let mut redirects = 0u8;
        loop {
            let url = parse_https_url(&request.url)?;
            let mut response = send_once(request, timeout).await?;
            let status = response.status_code();

            if is_redirect_status(status) {
                if redirects >= self.policy.max_redirects {
                    return Err(HttpError::TooManyRedirects);
                }
                let location = response
                    .headers()
                    .get("location")
                    .map_err(|_| HttpError::InvalidHeader)?
                    .ok_or(HttpError::RedirectWithoutLocation)?;
                let next = url
                    .join(&location)
                    .map_err(|_| HttpError::InvalidLocation)?;
                if next.scheme() != "https" {
                    return Err(HttpError::InsecureScheme);
                }
                let same_origin = url.origin() == next.origin();
                let (method, body) = redirected_request(&request.method, status, &request.body);
                let mut headers = request.headers.clone();
                if !same_origin {
                    headers.retain(|(name, _)| !is_sensitive_header(name));
                }
                *request = HttpRequest {
                    method,
                    url: next.to_string(),
                    headers,
                    body,
                };
                redirects = redirects.saturating_add(1);
                continue;
            }

            let headers = collect_headers(&response);
            let body = read_bounded_body(&mut response, self.policy.max_response_bytes).await?;
            let rate = rate_limit_from_headers(&headers);

            if status == 429 || (status == 403 && rate.remaining == Some(0)) {
                return Err(HttpError::RateLimited {
                    retry_after_s: rate.retry_after_s,
                    reset_epoch_s: rate.reset_epoch_s,
                });
            }
            if !(200..300).contains(&status) {
                return Err(HttpError::Status {
                    status,
                    body: bounded_snippet(&body),
                });
            }

            return Ok(HttpResponse {
                status,
                headers,
                body,
            });
        }
    }
}

fn parse_https_url(raw: &str) -> Result<Url, HttpError> {
    let url = Url::parse(raw).map_err(|_| HttpError::InvalidUrl)?;
    if url.scheme() != "https" {
        return Err(HttpError::InsecureScheme);
    }
    if url.host_str().is_none() {
        return Err(HttpError::InvalidUrl);
    }
    Ok(url)
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn redirected_request(
    method: &HttpMethod,
    status: u16,
    body: &Option<Vec<u8>>,
) -> (HttpMethod, Option<Vec<u8>>) {
    let switch_to_get = status == 303
        || (matches!(status, 301 | 302) && !matches!(method, HttpMethod::Get | HttpMethod::Head));
    if switch_to_get {
        (HttpMethod::Get, None)
    } else {
        (*method, body.clone())
    }
}

fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "cookie2"
    )
}

fn rate_limit_from_headers(headers: &[(String, String)]) -> RateLimit {
    let get = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    RateLimit {
        limit: get("x-ratelimit-limit").and_then(parse_u64),
        remaining: get("x-ratelimit-remaining").and_then(parse_u64),
        reset_epoch_s: get("x-ratelimit-reset").and_then(parse_u64),
        retry_after_s: get("retry-after").and_then(parse_retry_after),
    }
}

fn parse_u64(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

/// GitHub sends `Retry-After` as seconds. HTTP-date form is ignored rather than
/// guessed; the durable retry policy can still apply its own backoff.
fn parse_retry_after(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

fn bounded_snippet(body: &[u8]) -> String {
    String::from_utf8_lossy(body)
        .chars()
        .take(ERROR_BODY_SNIPPET_CHARS)
        .collect()
}

#[cfg(target_arch = "wasm32")]
async fn send_once(
    request: &HttpRequest,
    timeout: Option<std::time::Duration>,
) -> Result<worker::Response, HttpError> {
    use worker::{Headers, Method, Request, RequestInit, RequestRedirect};

    let mut init = RequestInit::new();
    init.method = match request.method {
        HttpMethod::Get => Method::Get,
        HttpMethod::Post => Method::Post,
        HttpMethod::Put => Method::Put,
        HttpMethod::Patch => Method::Patch,
        HttpMethod::Delete => Method::Delete,
        HttpMethod::Head => Method::Head,
    };
    init.redirect = RequestRedirect::Manual;

    let headers = Headers::new();
    for (name, value) in &request.headers {
        headers
            .set(name, value)
            .map_err(|_| HttpError::InvalidHeader)?;
    }
    init.headers = headers;

    if let Some(body) = &request.body {
        let bytes = js_sys::Uint8Array::new_with_length(body.len() as u32);
        bytes.copy_from(body);
        init.body = Some(bytes.into());
    }

    let req = Request::new_with_init(&request.url, &init).map_err(|_| HttpError::InvalidUrl)?;
    let fetch = worker::Fetch::Request(req);
    let Some(timeout) = timeout else {
        return fetch.send().await.map_err(|_| HttpError::Transport);
    };

    // Workers `fetch` has no built-in timeout. Abort it explicitly so an
    // advisory read cannot hold a command open indefinitely.
    let controller = worker::AbortController::default();
    let signal = controller.signal();
    let request = fetch.send_with_signal(&signal);
    futures_util::pin_mut!(request);
    let timer = worker::Delay::from(timeout);
    futures_util::pin_mut!(timer);
    match futures_util::future::select(request, timer).await {
        futures_util::future::Either::Left((response, _)) => {
            response.map_err(|_| HttpError::Transport)
        }
        futures_util::future::Either::Right(((), _)) => {
            controller.abort();
            Err(HttpError::Timeout)
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn collect_headers(response: &worker::Response) -> Vec<(String, String)> {
    response
        .headers()
        .entries()
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect()
}

#[cfg(target_arch = "wasm32")]
async fn read_bounded_body(
    response: &mut worker::Response,
    limit: usize,
) -> Result<Vec<u8>, HttpError> {
    if let Ok(Some(value)) = response.headers().get("content-length") {
        if let Ok(declared) = value.trim().parse::<usize>() {
            if declared > limit {
                return Err(HttpError::BodyTooLarge { limit });
            }
        }
    }
    let body = response.bytes().await.map_err(|_| HttpError::Transport)?;
    if body.len() > limit {
        return Err(HttpError::BodyTooLarge { limit });
    }
    Ok(body)
}

// Preserve status and rate-limit headers for the GitHub adapter; never follow
// redirects or expose a JS exception containing request data.
#[cfg(target_arch = "wasm32")]
pub async fn github_once(
    request: &HttpRequest,
    timeout: Option<std::time::Duration>,
) -> Result<HttpResponse, HttpError> {
    if !request.url.starts_with("https://api.github.com/") {
        return Err(HttpError::InvalidUrl);
    }
    let mut response = send_once(request, timeout).await?;
    Ok(HttpResponse {
        status: response.status_code(),
        headers: collect_headers(&response),
        body: read_bounded_body(&mut response, DEFAULT_MAX_RESPONSE_BYTES).await?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_rewrites_methods_like_fetch() {
        assert_eq!(
            redirected_request(&HttpMethod::Post, 303, &Some(vec![1])),
            (HttpMethod::Get, None)
        );
        assert_eq!(
            redirected_request(&HttpMethod::Post, 301, &Some(vec![1])),
            (HttpMethod::Get, None)
        );
        assert_eq!(
            redirected_request(&HttpMethod::Post, 302, &Some(vec![1])),
            (HttpMethod::Get, None)
        );
        assert_eq!(
            redirected_request(&HttpMethod::Post, 307, &Some(vec![1])),
            (HttpMethod::Post, Some(vec![1]))
        );
        assert_eq!(
            redirected_request(&HttpMethod::Put, 308, &Some(vec![2])),
            (HttpMethod::Put, Some(vec![2]))
        );
        assert_eq!(
            redirected_request(&HttpMethod::Get, 302, &None),
            (HttpMethod::Get, None)
        );
        assert_eq!(
            redirected_request(&HttpMethod::Head, 303, &None),
            (HttpMethod::Get, None)
        );
    }

    #[test]
    fn only_https_and_relative_redirects_are_accepted() {
        assert_eq!(
            parse_https_url("http://api.github.com").unwrap_err(),
            HttpError::InsecureScheme
        );
        assert_eq!(
            parse_https_url("not a url").unwrap_err(),
            HttpError::InvalidUrl
        );
        let base = parse_https_url("https://api.github.com/repos/x").unwrap();
        assert_eq!(
            base.join("/login/oauth/access_token").unwrap().as_str(),
            "https://api.github.com/login/oauth/access_token"
        );
        assert_eq!(
            parse_https_url("https://api.github.com")
                .unwrap()
                .host_str(),
            Some("api.github.com")
        );
    }

    #[test]
    fn sensitive_headers_are_stripped_cross_origin() {
        assert!(is_sensitive_header("Authorization"));
        assert!(is_sensitive_header("COOKIE"));
        assert!(is_sensitive_header("proxy-authorization"));
        assert!(!is_sensitive_header("accept"));
        assert!(!is_sensitive_header("x-github-api-version"));
        let url = Url::parse("https://api.github.com/a").unwrap();
        let other = Url::parse("https://uploads.github.com/b").unwrap();
        assert_ne!(url.origin(), other.origin());
    }

    #[test]
    fn rate_limit_headers_are_parsed() {
        let rate = rate_limit_from_headers(&[
            ("x-ratelimit-limit".to_string(), "5000".to_string()),
            ("x-ratelimit-remaining".to_string(), "0".to_string()),
            ("x-ratelimit-reset".to_string(), "1700000000".to_string()),
            ("Retry-After".to_string(), "120".to_string()),
        ]);
        assert_eq!(
            rate,
            RateLimit {
                limit: Some(5000),
                remaining: Some(0),
                reset_epoch_s: Some(1_700_000_000),
                retry_after_s: Some(120),
            }
        );
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        assert_eq!(parse_u64(" nope "), None);
    }

    #[test]
    fn error_snippet_is_bounded() {
        let body = vec![b'x'; ERROR_BODY_SNIPPET_CHARS + 100];
        assert_eq!(
            bounded_snippet(&body).chars().count(),
            ERROR_BODY_SNIPPET_CHARS
        );
    }

    #[test]
    fn request_helpers_are_https_neutral_but_typed() {
        let request = HttpRequest::post_json("https://api.github.com/x", "{}")
            .with_header("authorization", "Bearer token");
        assert_eq!(request.method, HttpMethod::Post);
        assert_eq!(request.body.as_deref(), Some(b"{}".as_slice()));
        assert!(request
            .headers
            .iter()
            .any(|(key, _)| key == "authorization"));
    }
}
