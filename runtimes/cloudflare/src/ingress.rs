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

use crate::config::{DO_NOTIFY_PATH, GITHUB_WEBHOOK_SECRET, REPOSITORY_BINDING};
use crate::coordinator::Signal;
use crate::hint::HintEnvelope;
use crate::internal::{InternalSigner, HEADER_SIGNATURE, HEADER_TIMESTAMP};
use crate::runtime::body::{read_bounded, BodyError, MAX_WEBHOOK_BODY_BYTES};
use mergespan_github::error::WebhookError;
use mergespan_github::webhook::{
    verify_and_parse_webhook, WebhookEvent, HEADER_DELIVERY, HEADER_EVENT, HEADER_SIGNATURE_256,
};
use worker::{wasm_bindgen::JsValue, Env, Headers, Method, Request, RequestInit, Response, Result};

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

    let webhook = match verify_and_parse_webhook(
        secret.as_bytes(),
        &event,
        &delivery_id,
        &signature,
        &body,
    ) {
        Ok(webhook) => webhook,
        Err(
            WebhookError::EmptySecret
            | WebhookError::MissingSignature
            | WebhookError::MalformedSignature
            | WebhookError::InvalidSignature,
        ) => {
            return Response::error("invalid signature", 401);
        }
        Err(WebhookError::UnsupportedEvent(_)) => {
            // Signature was valid; ignore events this version does not model.
            return Ok(Response::empty()?.with_status(202));
        }
        Err(_) => return Response::error("invalid webhook", 400),
    };

    if webhook.event == WebhookEvent::Ping {
        return Response::ok("pong");
    }

    let Some(hint) = HintEnvelope::from_webhook(webhook) else {
        return Response::error("invalid webhook", 400);
    };

    // The Durable Object would acknowledge an ignored hint without persisting
    // anything, so skip that cross-object request. Signature verification and
    // all payload validation above still run first, and the DO re-classifies
    // the hint for defence in depth.
    if Signal::from_hint(&hint).is_none() {
        return Ok(Response::empty()?.with_status(202));
    }

    match notify_queue(env, &hint, &secret).await {
        Ok(true) => Ok(Response::empty()?.with_status(202)),
        // Only a 2xx from the Durable Object counts as persisted. Anything else
        // is surfaced so GitHub can redeliver; the DO deduplicates replays.
        Ok(false) | Err(_) => Response::error("queue notification failed", 502),
    }
}

fn header(req: &Request, name: &str) -> Option<String> {
    req.headers().get(name).ok().flatten()
}

async fn notify_queue(env: &Env, hint: &HintEnvelope, secret: &str) -> Result<bool> {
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
    let now = super::runtime::orchestration::now()?;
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
    let status = response.status_code();
    Ok((200..300).contains(&status))
}
