//! Error types.
//!
//! Every error shown to a user is built from a short, control-character-free
//! summary. Request headers and bodies are never attached to errors, and API
//! error messages have the active credential redacted before they are stored.

use std::fmt;

/// Maximum number of characters kept from a server-provided error message.
const MAX_DETAIL_CHARS: usize = 512;

/// Failure returned by a [`crate::api::Transport`] implementation.
///
/// Implementations must not include request headers or credentials in the
/// message. The client redacts its own active credential as a second line of
/// defence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportError {
    message: String,
}

impl TransportError {
    /// Create a transport failure from a short, non-secret description.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: sanitize_message(&message.into()),
        }
    }

    /// The sanitized description.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TransportError {}

/// Failure returned by a [`crate::auth::Signer`] implementation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignerError {
    message: String,
}

impl SignerError {
    /// Create a signing failure from a short, non-secret description.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: sanitize_message(&message.into()),
        }
    }

    /// The sanitized description.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SignerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SignerError {}

/// Coarse classification of a GitHub REST error response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiErrorKind {
    /// HTTP 401.
    Unauthorized,
    /// HTTP 403 that is not a rate limit.
    Forbidden,
    /// HTTP 404.
    NotFound,
    /// HTTP 409.
    Conflict,
    /// HTTP 422.
    Unprocessable,
    /// HTTP 429, or a 403 exhausted rate limit.
    RateLimited,
    /// HTTP 5xx.
    Server,
    /// Any other non-success status.
    Unknown,
}

impl ApiErrorKind {
    /// Stable lowercase name, suitable for logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::Unprocessable => "unprocessable",
            Self::RateLimited => "rate_limited",
            Self::Server => "server",
            Self::Unknown => "unknown",
        }
    }
}

/// A non-success response from the GitHub REST API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    /// HTTP status code.
    pub status: u16,
    /// Coarse classification.
    pub kind: ApiErrorKind,
    /// Sanitized, credential-redacted error message from GitHub.
    pub message: String,
    /// GitHub documentation URL, when it is a GitHub documentation host.
    pub documentation_url: Option<String>,
    /// Value of the `retry-after` response header, when present.
    pub retry_after_seconds: Option<u64>,
    /// Value of the `x-ratelimit-reset` response header, when present.
    pub rate_limit_reset: Option<String>,
}

impl ApiError {
    /// The HTTP status code.
    pub const fn status(&self) -> u16 {
        self.status
    }

    /// Whether this error is a rate limit.
    pub const fn is_rate_limited(&self) -> bool {
        matches!(self.kind, ApiErrorKind::RateLimited)
    }

    /// Whether this error is a conflict (for example a changed head or a merge
    /// conflict).
    pub const fn is_conflict(&self) -> bool {
        matches!(self.kind, ApiErrorKind::Conflict)
    }

    /// Whether this error is a not-found response.
    pub const fn is_not_found(&self) -> bool {
        matches!(self.kind, ApiErrorKind::NotFound)
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "GitHub API error {} ({}): {}",
            self.status,
            self.kind.as_str(),
            self.message
        )?;
        if let Some(url) = &self.documentation_url {
            write!(formatter, " [{url}]")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

/// Failures produced by this crate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// A request could not be built safely.
    InvalidRequest(String),
    /// The transport failed before an HTTP response was available.
    Transport(TransportError),
    /// A successful response body was not valid JSON, or did not have the
    /// expected shape.
    Serialization(String),
    /// GitHub returned a non-success HTTP status.
    Api(ApiError),
    /// GitHub returned a redirect that was refused. The client only follows
    /// same-origin redirects for documented GET routes that explicitly opt in;
    /// everything else is refused so `Authorization` never crosses origins.
    RedirectRefused {
        /// Redirect status code.
        status: u16,
    },
    /// A successful response did not contain the body or field the operation
    /// requires.
    UnexpectedResponse(String),
    /// More than one possible authoritative result was found. Callers must
    /// resolve the ambiguity; guessing is unsafe.
    Ambiguous(String),
    /// Pagination could not be completed safely. The partial result is
    /// discarded.
    Incomplete(String),
    /// RS256 signing failed.
    Signing(SignerError),
    /// The merge endpoint answered successfully but did not report a merge.
    MergeNotPerformed(String),
}

impl Error {
    /// The HTTP status, when this error came from an HTTP response.
    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::Api(error) => Some(error.status),
            Self::RedirectRefused { status } => Some(*status),
            _ => None,
        }
    }

    /// Whether this is a 404 response.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Api(error) if error.is_not_found())
    }

    /// Whether this is a conflict response.
    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Api(error) if error.is_conflict())
    }

    /// Whether this is a rate-limit response.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Self::Api(error) if error.is_rate_limited())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(message) => write!(formatter, "invalid request: {message}"),
            Self::Transport(error) => write!(formatter, "transport error: {error}"),
            Self::Serialization(message) => {
                write!(formatter, "invalid GitHub response: {message}")
            }
            Self::Api(error) => error.fmt(formatter),
            Self::RedirectRefused { status } => write!(
                formatter,
                "GitHub API returned redirect {status}; redirects are not followed"
            ),
            Self::UnexpectedResponse(message) => {
                write!(formatter, "unexpected GitHub response: {message}")
            }
            Self::Ambiguous(message) => write!(formatter, "ambiguous GitHub state: {message}"),
            Self::Incomplete(message) => write!(formatter, "incomplete GitHub response: {message}"),
            Self::Signing(error) => write!(formatter, "RS256 signing failed: {error}"),
            Self::MergeNotPerformed(message) => {
                write!(formatter, "pull request was not merged: {message}")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(error) => Some(error),
            Self::Signing(error) => Some(error),
            Self::Api(error) => Some(error),
            _ => None,
        }
    }
}

impl From<TransportError> for Error {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<SignerError> for Error {
    fn from(error: SignerError) -> Self {
        Self::Signing(error)
    }
}

/// Failures while verifying or parsing a webhook delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebhookError {
    /// The configured webhook secret is empty.
    EmptySecret,
    /// The `X-Hub-Signature-256` header is missing.
    MissingSignature,
    /// The `X-Hub-Signature-256` header is not `sha256=<64 hex characters>`.
    MalformedSignature,
    /// The HMAC did not match the raw payload.
    InvalidSignature,
    /// The event header is not one this crate models.
    UnsupportedEvent(String),
    /// The delivery ID is missing or unusable as a deduplication key.
    InvalidDeliveryId,
    /// The body is not valid JSON for the declared event.
    InvalidPayload(String),
    /// A required field is missing from the payload.
    MissingField(&'static str),
    /// A field in the payload has an invalid value.
    InvalidField(&'static str),
}

impl fmt::Display for WebhookError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySecret => formatter.write_str("webhook secret is empty"),
            Self::MissingSignature => formatter.write_str("missing X-Hub-Signature-256 header"),
            Self::MalformedSignature => formatter.write_str("malformed X-Hub-Signature-256 header"),
            Self::InvalidSignature => formatter.write_str("webhook signature does not match"),
            Self::UnsupportedEvent(event) => {
                write!(formatter, "unsupported webhook event: {event}")
            }
            Self::InvalidDeliveryId => formatter.write_str("invalid X-GitHub-Delivery header"),
            Self::InvalidPayload(message) => {
                write!(formatter, "invalid webhook payload: {message}")
            }
            Self::MissingField(field) => {
                write!(formatter, "webhook payload is missing `{field}`")
            }
            Self::InvalidField(field) => {
                write!(formatter, "webhook payload has an invalid `{field}`")
            }
        }
    }
}

impl std::error::Error for WebhookError {}

/// Shorten and flatten a server-provided message, optionally removing a secret.
pub(crate) fn sanitize_message_with_secret(input: &str, secret: Option<&str>) -> String {
    let mut text = input.to_owned();
    if let Some(secret) = secret.filter(|secret| !secret.is_empty() && text.contains(*secret)) {
        text = text.replace(secret, "***");
    }
    sanitize_message(&text)
}

/// Shorten and flatten a server-provided message.
pub(crate) fn sanitize_message(input: &str) -> String {
    let mut output = String::with_capacity(input.len().min(MAX_DETAIL_CHARS));
    let mut chars = 0_usize;
    let mut previous_space = false;
    let mut truncated = false;

    for character in input.chars() {
        if chars >= MAX_DETAIL_CHARS {
            truncated = true;
            break;
        }
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if character == ' ' {
            if previous_space {
                continue;
            }
            previous_space = true;
        } else {
            previous_space = false;
        }
        output.push(character);
        chars += 1;
    }

    let trimmed = output.trim();
    if truncated {
        format!("{trimmed}...")
    } else {
        trimmed.to_owned()
    }
}
