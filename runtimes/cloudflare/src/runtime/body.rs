//! Bounded request-body reader.
//!
//! Checking `Content-Length` alone is not enough: a chunked request can omit
//! it. The stream is consumed incrementally and rejected as soon as the limit
//! is crossed, so an attacker cannot force the Worker to buffer an unbounded
//! body before the check.

use futures_util::StreamExt;
use std::fmt;
use worker::Request;

pub const MAX_WEBHOOK_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_INTERNAL_BODY_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyError {
    TooLarge { limit: usize },
    Read,
}

impl fmt::Display for BodyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { limit } => write!(f, "request body exceeds the {limit}-byte limit"),
            Self::Read => f.write_str("request body could not be read"),
        }
    }
}

impl std::error::Error for BodyError {}

pub async fn read_bounded(request: &mut Request, limit: usize) -> Result<Vec<u8>, BodyError> {
    if let Ok(Some(value)) = request.headers().get("content-length") {
        if let Ok(declared) = value.trim().parse::<usize>() {
            if declared > limit {
                return Err(BodyError::TooLarge { limit });
            }
        }
    }

    if request.inner().body().is_none() {
        return Ok(Vec::new());
    }

    let mut stream = Box::pin(request.stream().map_err(|_| BodyError::Read)?);
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyError::Read)?;
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(BodyError::TooLarge { limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
