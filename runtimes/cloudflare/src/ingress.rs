//! Public HTTP ingress and the internal hint contract.
//!
//! This module is the only GitHub-facing code in the Worker. It verifies the
//! webhook HMAC over the exact raw body and converts a valid delivery into a
//! small, non-authoritative hint for the repository Durable Object. It never
//! talks to GitHub, never stores state, and never forwards the raw payload,
//! signature, webhook secret, tokens, or arbitrary request headers.
//!
//! Deliveries are handed to the Durable Object bound as `REPOSITORY`, one object
//! per numeric repository ID. Deduplication by `delivery_id` belongs to the
//! Durable Object because only its storage survives concurrent deliveries.

#[cfg(target_arch = "wasm32")]
use crate::config::{DO_NOTIFY_PATH, GITHUB_WEBHOOK_SECRET, REPOSITORY_BINDING};
use crate::coordinator::Signal;
use crate::hint::HintEnvelope;
#[cfg(target_arch = "wasm32")]
use crate::internal::{InternalSigner, HEADER_SIGNATURE, HEADER_TIMESTAMP};
#[cfg(target_arch = "wasm32")]
use crate::owners::AllowedOwners;
#[cfg(target_arch = "wasm32")]
use crate::runtime::body::{read_bounded, BodyError, MAX_WEBHOOK_BODY_BYTES};
use mergespan_github::error::WebhookError;
use mergespan_github::webhook::{verify_and_parse_webhook, WebhookEvent};
#[cfg(target_arch = "wasm32")]
use mergespan_github::webhook::{HEADER_DELIVERY, HEADER_EVENT, HEADER_SIGNATURE_256};
#[cfg(target_arch = "wasm32")]
use worker::{wasm_bindgen::JsValue, Env, Headers, Method, Request, RequestInit, Response, Result};

#[derive(Debug, PartialEq, Eq)]
pub enum Unrouted {
    Ping,
    /// A signed event the ingress models but does not handle; no hint exists.
    Unsupported,
    /// A valid delivery with no routable signal. The fully enriched hint is
    /// boxed so the error stays small, and portable tests can assert the
    /// production wire shape even though the HTTP handler discards it with a
    /// 202.
    Ignore(Box<HintEnvelope>),
    /// A signed installation event whose explicit repository list was empty.
    IgnoreEmpty,
    InvalidSignature,
    InvalidWebhook,
}

/// Decode, enrich, and filter a verified webhook delivery using the exact
/// production pipeline shared by the wasm ingress handler and portable tests.
///
/// This is the single source of truth for turning raw signed bytes into a
/// routable `HintEnvelope`. It runs HMAC verification, parses the payload,
/// applies `with_verified_label` over the same verified body, and rejects
/// deliveries whose `Signal::from_hint` is `None`. Tests and the HTTP handler
/// must call this helper rather than reassembling the steps manually, so any
/// future change to the contract is reflected in both paths at once.
pub fn verified_hint(
    secret: &[u8],
    event: &str,
    delivery_id: &str,
    signature: &str,
    body: &[u8],
) -> std::result::Result<HintEnvelope, Unrouted> {
    let mut hints = verified_hints(secret, event, delivery_id, signature, body)?;
    if hints.is_empty() {
        return Err(Unrouted::IgnoreEmpty);
    }
    let hint = hints.remove(0);
    if Signal::from_hint(&hint).is_none() {
        return Err(Unrouted::Ignore(Box::new(hint)));
    }
    Ok(hint)
}

/// Expand one verified delivery to every repository it explicitly names.
///
/// A normal event yields at most one routable hint. An installation deletion
/// or repository removal yields one per repository in the signed payload;
/// an empty list yields no hint and therefore no Durable Object call.
pub fn verified_hints(
    secret: &[u8],
    event: &str,
    delivery_id: &str,
    signature: &str,
    body: &[u8],
) -> std::result::Result<Vec<HintEnvelope>, Unrouted> {
    let webhook =
        verify_and_parse_webhook(secret, event, delivery_id, signature, body).map_err(|error| {
            match error {
                WebhookError::EmptySecret
                | WebhookError::MissingSignature
                | WebhookError::MalformedSignature
                | WebhookError::InvalidSignature => Unrouted::InvalidSignature,
                WebhookError::UnsupportedEvent(_) => Unrouted::Unsupported,
                _ => Unrouted::InvalidWebhook,
            }
        })?;
    if webhook.event == WebhookEvent::Ping {
        return Err(Unrouted::Ping);
    }
    let hints: Vec<HintEnvelope> = HintEnvelope::from_webhook_all(webhook)
        .into_iter()
        .map(|hint| hint.with_verified_label(body))
        .collect();
    Ok(hints)
}

#[cfg(target_arch = "wasm32")]
pub async fn handle_webhook(req: &mut Request, env: &Env) -> Result<Response> {
    let Some(signature) = header(req, HEADER_SIGNATURE_256) else {
        return Response::error("missing signature", 401);
    };
    let Some(event) = header(req, HEADER_EVENT) else {
        return Response::error("missing event", 400);
    };
    let Some(delivery_id) = header(req, HEADER_DELIVERY) else {
        return Response::error("missing delivery id", 400);
    };

    let secret = env
        .secret(GITHUB_WEBHOOK_SECRET)
        .map(|value| value.to_string())
        .unwrap_or_default();
    if secret.is_empty() {
        // Configuration failure: keep the response free of binding details.
        return Response::error("server error", 500);
    }

    // Content-Length may be missing or forged; stop as soon as the actual
    // stream crosses the cap instead of buffering an unbounded body.
    let body = match read_bounded(req, MAX_WEBHOOK_BODY_BYTES).await {
        Ok(body) => body,
        Err(BodyError::TooLarge { .. }) => return Response::error("payload too large", 413),
        Err(BodyError::Read) => return Response::error("invalid request", 400),
    };

    let hints = match verified_hints(secret.as_bytes(), &event, &delivery_id, &signature, &body) {
        Ok(hints) => hints,
        Err(Unrouted::InvalidSignature) => return Response::error("invalid signature", 401),
        Err(Unrouted::InvalidWebhook) => return Response::error("invalid webhook", 400),
        Err(Unrouted::Ping) => return Response::ok("pong"),
        Err(Unrouted::Unsupported) | Err(Unrouted::Ignore(_)) | Err(Unrouted::IgnoreEmpty) => {
            return Ok(Response::empty()?.with_status(202));
        }
    };
    if hints.is_empty() {
        return Ok(Response::empty()?.with_status(202));
    }

    let owners = AllowedOwners::from_env(env);
    for hint in &hints {
        // An unroutable hint, or one for an account this deployment does not
        // serve, must not spend a DO subrequest or create a queue.
        let Some(signal) = Signal::from_hint(hint) else {
            continue;
        };
        if !owners.admits(&signal, hint) {
            continue;
        }
        match notify_queue(env, hint, &secret).await {
            Ok(200..=299) => {}
            Ok(403) => return Response::error("identity mismatch", 403),
            Ok(503) => {
                return Response::error("queue temporarily unavailable; redeliver the webhook", 503)
            }
            // Only a 2xx from the Durable Object counts as persisted. Anything
            // else is surfaced so GitHub can redeliver; the DO deduplicates
            // replays and each repository object has its own receipt.
            Ok(_) | Err(_) => return Response::error("queue notification failed", 502),
        }
    }
    Ok(Response::empty()?.with_status(202))
}

#[cfg(target_arch = "wasm32")]
fn header(req: &Request, name: &str) -> Option<String> {
    req.headers().get(name).ok().flatten()
}

#[cfg(target_arch = "wasm32")]
async fn notify_queue(env: &Env, hint: &HintEnvelope, secret: &str) -> Result<u16> {
    let namespace = env.durable_object(REPOSITORY_BINDING)?;
    // One Durable Object per repository: the numeric repository ID is the
    // stable, unique name. The ID text is the same on every delivery.
    let object_id = namespace.id_from_name(&hint.repository_id.to_string())?;
    let stub = object_id.get_stub()?;

    let body = serde_json::to_string(hint).map_err(worker::Error::SerdeJsonError)?;
    let headers = Headers::new();
    headers.set("content-type", "application/json")?;
    let signer = InternalSigner::for_webhook_secret(secret)
        .ok_or_else(|| worker::Error::RustError("unavailable internal auth".into()))?;
    let now = crate::runtime::now()?;
    headers.set(HEADER_TIMESTAMP, &now.to_string())?;
    headers.set(
        HEADER_SIGNATURE,
        &signer.sign("POST", DO_NOTIFY_PATH, now, body.as_bytes()),
    )?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(JsValue::from_str(&body)));
    let request = Request::new_with_init(&format!("https://internal{DO_NOTIFY_PATH}"), &init)?;

    let response = stub.fetch_with_request(request).await?;
    Ok(response.status_code())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hint::HintData;
    use mergespan_github::webhook::webhook_signature_256;

    const SECRET: &[u8] = b"fake webhook key";

    #[test]
    fn signed_notify_carries_only_the_verified_top_level_label() {
        let mut body = serde_json::json!({
            "action": "unlabeled",
            "label": { "name": "urgent" },
            "pull_request": {
                "number": 7, "state": "open", "draft": false, "merged": false,
                "head": { "sha": "b".repeat(40), "ref": "topic", "repo": { "id": 42 } },
                "base": { "sha": "a".repeat(40), "ref": "main", "repo": { "id": 42 } },
                "labels": [{ "name": "queue" }], "user": { "login": "alice" }
            },
            "repository": { "id": 42, "full_name": "acme/demo", "name": "demo",
                            "owner": { "login": "acme" }, "default_branch": "main" },
            "installation": { "id": 2 }, "sender": { "login": "bob" }
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let signature = webhook_signature_256(SECRET, &raw).unwrap();
        let hint = verified_hint(SECRET, "pull_request", "d-1", &signature, &raw).unwrap();
        let wire = serde_json::to_vec(&hint).unwrap();
        let relayed: HintEnvelope = serde_json::from_slice(&wire).unwrap();
        assert!(
            matches!(relayed.data, HintData::PullRequestLabel { changed_label, sender_login, .. }
            if changed_label == "urgent" && sender_login.as_deref() == Some("bob"))
        );

        body["label"]["name"] = serde_json::json!("tampered");
        let tampered = serde_json::to_vec(&body).unwrap();
        assert!(matches!(
            verified_hint(SECRET, "pull_request", "d-1", &signature, &tampered),
            Err(Unrouted::InvalidSignature)
        ));

        let ignored = br#"{"action":"completed","check_run":{"id":1,"name":"ci","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","status":"completed","app":{"id":7}},"repository":{"id":42,"full_name":"acme/demo","name":"demo","owner":{"login":"acme"}},"installation":{"id":2}}"#;
        let signature = webhook_signature_256(SECRET, ignored).unwrap();
        assert!(matches!(
            verified_hint(SECRET, "check_run", "d-2", &signature, ignored),
            Err(Unrouted::Ignore(_))
        ));
    }
}
