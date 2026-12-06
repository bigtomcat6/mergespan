//! HTTPS-only GitHub transport for the native runtime.
//!
//! Exactly one destination is permitted: `https://api.github.com`. Requests
//! never follow redirects, never use an environment proxy, and never accept a
//! caller-supplied host. TLS verification is always on; there is deliberately
//! no CLI or environment switch to disable it.
//!
//! Response bodies are capped at 2 MiB and every request is bounded by a
//! wall-clock timeout. Retries belong to the durable outbox, not this layer.

use std::time::Duration;

use mergespan_github::api::{Method, Transport, TransportRequest, TransportResponse};
use mergespan_github::error::TransportError;
use url::Url;

/// Fixed GitHub API host.
const API_HOST: &str = "api.github.com";
/// Hard cap on a response body (2 MiB), matching the Worker.
pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// Hard cap on a request body (2 MiB).
pub const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;
/// Whole-request timeout.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// TCP/TLS connect timeout.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Reqwest-backed transport. Rate-limit accounting and retries are applied by
/// the engine's `Budgeted` decorator.
#[derive(Clone)]
pub struct NativeTransport {
    client: reqwest::Client,
}

impl NativeTransport {
    /// Build the production client. TLS verification and the webpki root store
    /// are non-negotiable here.
    pub fn new() -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            .use_rustls_tls()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            // The durable outbox owns retries. Disable the HTTP/2 transport's
            // implicit retry (and any future default) so one call can never
            // bill more than one send under the shared slice cap.
            .retry(reqwest::retry::never())
            .timeout(REQUEST_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .map_err(|_| TransportError::new("GitHub transport initialization failed"))?;
        Ok(Self { client })
    }
}

impl Transport for NativeTransport {
    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError> {
        if request.follow_redirects {
            return Err(TransportError::new("redirects are not permitted"));
        }
        validate_destination(&request.url)?;
        if request
            .body
            .as_ref()
            .is_some_and(|b| b.len() > MAX_REQUEST_BYTES)
        {
            return Err(TransportError::new("GitHub request body exceeds the limit"));
        }

        self.send_validated(request).await
    }
}

impl NativeTransport {
    async fn send_validated(
        &self,
        request: TransportRequest,
    ) -> Result<TransportResponse, TransportError> {
        let method = match request.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Put => reqwest::Method::PUT,
            Method::Patch => reqwest::Method::PATCH,
            Method::Delete => reqwest::Method::DELETE,
        };
        let mut builder = self.client.request(method, &request.url);
        for (name, value) in &request.headers {
            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| TransportError::new("invalid GitHub request header"))?;
            let value = reqwest::header::HeaderValue::from_str(value)
                .map_err(|_| TransportError::new("invalid GitHub request header"))?;
            builder = builder.header(name, value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }

        let timeout = request
            .timeout_ms
            .map(Duration::from_millis)
            .map_or(REQUEST_TIMEOUT, |timeout| timeout.min(REQUEST_TIMEOUT));
        let response = builder.timeout(timeout).send().await.map_err(|error| {
            if error.is_timeout() {
                TransportError::new("GitHub transport timed out")
            } else {
                TransportError::new("GitHub transport failed")
            }
        })?;

        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_ascii_lowercase(), value.to_owned()))
            })
            .collect();

        if response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<usize>().ok())
            .is_some_and(|declared| declared > MAX_RESPONSE_BYTES)
        {
            return Err(TransportError::new(
                "GitHub response body exceeds the limit",
            ));
        }

        let body = read_bounded(response).await?;
        Ok(TransportResponse {
            status,
            headers,
            body,
        })
    }
}

async fn read_bounded(response: reqwest::Response) -> Result<Vec<u8>, TransportError> {
    let mut response = response;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        if error.is_timeout() {
            TransportError::new("GitHub response body timed out")
        } else {
            TransportError::new("GitHub response body read failed")
        }
    })? {
        if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(TransportError::new(
                "GitHub response body exceeds the limit",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Only the exact GitHub API origin is permitted. This also rejects embedded
/// credentials, non-default ports, fragments and non-HTTPS schemes.
fn validate_destination(raw: &str) -> Result<(), TransportError> {
    let url = Url::parse(raw).map_err(|_| TransportError::new("invalid GitHub URL"))?;
    if url.scheme() != "https"
        || url.host_str() != Some(API_HOST)
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(TransportError::new("GitHub destination is not permitted"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_github_https_origin_is_allowed() {
        assert!(validate_destination("https://api.github.com/repos/o/r").is_ok());
        assert!(validate_destination("https://api.github.com:443/x").is_ok());
        assert!(validate_destination("http://api.github.com/x").is_err());
        assert!(validate_destination("https://uploads.github.com/x").is_err());
        assert!(validate_destination("https://api.github.com.evil/x").is_err());
        assert!(validate_destination("https://user:pw@api.github.com/x").is_err());
        assert!(validate_destination("https://api.github.com:8443/x").is_err());
        assert!(validate_destination("https://api.github.com/x#frag").is_err());
        assert!(validate_destination("not a url").is_err());
    }

    #[test]
    fn body_limits_are_fixed() {
        assert_eq!(MAX_RESPONSE_BYTES, 2 * 1024 * 1024);
        assert_eq!(MAX_REQUEST_BYTES, 2 * 1024 * 1024);
    }

    #[tokio::test]
    async fn request_timeout_covers_stalled_response_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert_ne!(socket.read(&mut request).await.unwrap(), 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nx")
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let transport = NativeTransport {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
        };
        let request = TransportRequest {
            method: Method::Get,
            url: format!("http://{addr}/"),
            headers: vec![],
            body: None,
            follow_redirects: false,
            observe_only: true,
            timeout_ms: Some(250),
        };
        let result =
            tokio::time::timeout(Duration::from_secs(2), transport.send_validated(request)).await;
        server.abort();
        let Err(error) = result.expect("request deadline did not cover the stalled body") else {
            panic!("incomplete response unexpectedly succeeded");
        };
        assert_eq!(error.to_string(), "GitHub response body timed out");
    }
}
