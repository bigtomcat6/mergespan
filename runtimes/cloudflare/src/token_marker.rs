//! Success-only evidence of an accepted App token exchange, even on an alarm
//! with no command-level log records.

use mergespan_github::{model::InstallationToken, Method, PageInfo, TransportResponse};

const ENDPOINT_PREFIX: &str = "https://api.github.com/app/installations/";
const ENDPOINT_SUFFIX: &str = "/access_tokens";

/// True only for the exact App installation-token endpoint:
/// `POST https://api.github.com/app/installations/<digits>/access_tokens`.
/// No query or fragment is accepted, so the match cannot be widened by a
/// sender-controlled URL.
pub(crate) fn is_token_exchange(method: Method, url: &str) -> bool {
    if method != Method::Post {
        return false;
    }
    let Some(rest) = url.strip_prefix(ENDPOINT_PREFIX) else {
        return false;
    };
    let Some(id) = rest.strip_suffix(ENDPOINT_SUFFIX) else {
        return false;
    };
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())
}

/// Returns only a fixed line for a token-endpoint response the client accepts.
pub(crate) fn marker(response: &TransportResponse) -> Option<&'static str> {
    // The shared driver owns connect() and does not expose its result here.
    // Use the same response type and Link parser as create_installation_token.
    if !(200..300).contains(&response.status) {
        return None;
    }
    let token = serde_json::from_slice::<InstallationToken>(&response.body).ok()?;
    PageInfo::from_headers(&response.headers, 1).ok()?;
    (!token.token.is_empty()).then_some(r#"{"event":"installation_token","result":"ok"}"#)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mergespan_github::{
        CreateInstallationTokenRequest, GitHubApi, Signer, SignerError, Transport, TransportError,
        TransportRequest,
    };
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    struct StubTransport(TransportResponse);

    impl Transport for StubTransport {
        async fn send(&self, _: TransportRequest) -> Result<TransportResponse, TransportError> {
            Ok(self.0.clone())
        }
    }

    struct StubSigner;

    impl Signer for StubSigner {
        async fn sign_rs256(&self, _: &[u8]) -> Result<Vec<u8>, SignerError> {
            Ok(vec![0; 256])
        }
    }

    fn client_accepts(response: &TransportResponse) -> bool {
        let api = GitHubApi::new(StubTransport(response.clone()), StubSigner);
        let scope = CreateInstallationTokenRequest {
            repository_ids: Some(vec![123]),
            ..Default::default()
        };
        let mut exchange =
            std::pin::pin!(api.create_installation_token(42, 456, &scope, 1_800_000_000));
        match exchange
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(result) => result.is_ok(),
            Poll::Pending => panic!("stubbed exchange should not wait on I/O"),
        }
    }

    const VALID_TOKEN: &str = r#"{"token":"ghs_synthetic_value","expires_at":"2030-01-01T00:00:00Z","permissions":{"checks":"write"},"repository_selection":"selected"}"#;

    #[test]
    fn emits_only_fixed_marker_for_responses_accepted_by_github_client() {
        for (label, status, link, body, accepted) in [
            ("valid token", 201, "", VALID_TOKEN, true),
            (
                "defaulted fields",
                200,
                "",
                r#"{"token":"ghs_synthetic_value"}"#,
                true,
            ),
            (
                "null expiry",
                201,
                "",
                r#"{"token":"ghs_synthetic_value","expires_at":null}"#,
                false,
            ),
            (
                "null permissions",
                201,
                "",
                r#"{"token":"ghs_synthetic_value","permissions":null}"#,
                false,
            ),
            (
                "null repository selection",
                201,
                "",
                r#"{"token":"ghs_synthetic_value","repository_selection":null}"#,
                false,
            ),
            ("empty token", 201, "", r#"{"token":""}"#, false),
            (
                "bad pagination",
                201,
                "<https://example.invalid/?page=2>; rel=\"next\"",
                VALID_TOKEN,
                false,
            ),
            ("unauthorized", 401, "", VALID_TOKEN, false),
        ] {
            let response = TransportResponse {
                status,
                headers: vec![
                    ("link".into(), link.into()),
                    ("x-test-header".into(), "synthetic_header_data".into()),
                ],
                body: body.as_bytes().to_vec(),
            };
            assert_eq!(
                client_accepts(&response),
                accepted,
                "{label}: actual exchange"
            );
            assert_eq!(
                marker(&response),
                accepted.then_some(r#"{"event":"installation_token","result":"ok"}"#),
                "{label}: marker",
            );
        }
    }

    #[test]
    fn only_the_exact_post_token_endpoint_matches() {
        assert!(is_token_exchange(
            Method::Post,
            "https://api.github.com/app/installations/123/access_tokens"
        ));
        assert!(!is_token_exchange(
            Method::Get,
            "https://api.github.com/app/installations/123/access_tokens"
        ));
        assert!(!is_token_exchange(
            Method::Post,
            "https://api.github.com/app/installations/12x/access_tokens"
        ));
        assert!(!is_token_exchange(
            Method::Post,
            "https://api.github.com/app/installations/123/access_tokens?x=1"
        ));
        assert!(!is_token_exchange(
            Method::Post,
            "https://api.github.com/app/installations//access_tokens"
        ));
        assert!(!is_token_exchange(
            Method::Post,
            "https://evil.example/app/installations/123/access_tokens"
        ));
        assert!(!is_token_exchange(
            Method::Post,
            "https://api.github.com/repos/acme/demo/access_tokens"
        ));
    }
}
