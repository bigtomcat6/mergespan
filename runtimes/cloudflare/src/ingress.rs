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
use crate::internal::{InternalSigner, HEADER_SIGNATURE, HEADER_TIMESTAMP};
use crate::runtime::body::{read_bounded, BodyError, MAX_WEBHOOK_BODY_BYTES};
use mergespan_github::error::WebhookError;
use mergespan_github::webhook::{
    verify_and_parse_webhook, Webhook, WebhookEvent, WebhookPayload, HEADER_DELIVERY, HEADER_EVENT,
    HEADER_SIGNATURE_256,
};
use serde::{Deserialize, Serialize};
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

    let Some(hint) = HintEnvelope::from_webhook(&webhook) else {
        return Response::error("invalid webhook", 400);
    };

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

/// Serialized internal hint posted to the repository Durable Object.
///
/// This is a fixed, versionless v0.1 envelope. It intentionally contains only
/// identifiers and routing metadata: no raw webhook body, signature, secret,
/// token, sender identity, arbitrary header, or URL chosen by the sender.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HintEnvelope {
    /// `X-GitHub-Delivery`, the deduplication key.
    pub delivery_id: String,
    /// Wire event name, for example `pull_request`.
    pub event: String,
    /// Payload action, when the event has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Authoritative numeric repository ID.
    pub repository_id: u64,
    /// Repository owner login from the signed repository object.
    pub repository_owner: String,
    /// Repository name from the signed repository object.
    pub repository_name: String,
    /// Authoritative installation ID.
    pub installation_id: u64,
    /// Event-specific routing metadata.
    pub data: HintData,
}

/// Event-specific hint payload. Every field is a hint to re-read via REST.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HintData {
    /// Pull request activity.
    PullRequest {
        /// Pull request number.
        number: u64,
        /// `open` or `closed`.
        state: String,
        /// Draft flag.
        draft: bool,
        /// Merged flag.
        merged: bool,
        /// Head commit SHA.
        head_sha: String,
        /// Head branch name.
        head_ref: String,
        /// Base commit SHA.
        base_sha: String,
        /// Base branch name.
        base_ref: String,
        /// Source repository ID, when the head still exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_repo_id: Option<u64>,
        /// Target repository ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_repo_id: Option<u64>,
        /// Label names carried by the delivery.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        labels: Vec<String>,
    },
    /// Push to a branch or tag.
    Push {
        /// Full ref name.
        ref_name: String,
        /// SHA before the push.
        before: String,
        /// SHA after the push.
        after: String,
        /// Ref was created.
        created: bool,
        /// Ref was deleted.
        deleted: bool,
        /// Push was forced.
        forced: bool,
        /// Head commit ID, when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_commit_id: Option<String>,
    },
    /// Check run activity.
    CheckRun {
        /// Check run ID.
        id: u64,
        /// Check name.
        name: String,
        /// Exact commit SHA.
        head_sha: String,
        /// Check status.
        status: String,
        /// Check conclusion, when completed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conclusion: Option<String>,
        /// Caller-defined correlation value.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_id: Option<String>,
        /// Producing app ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_id: Option<u64>,
        /// Check suite ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_suite_id: Option<u64>,
        /// Associated pull request numbers.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pull_request_numbers: Vec<u64>,
    },
    /// Check suite activity.
    CheckSuite {
        /// Check suite ID.
        id: u64,
        /// Exact commit SHA.
        head_sha: String,
        /// Head branch, when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_branch: Option<String>,
        /// Check status.
        status: String,
        /// Check conclusion, when completed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conclusion: Option<String>,
        /// Producing app ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app_id: Option<u64>,
        /// Associated pull request numbers.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pull_request_numbers: Vec<u64>,
    },
    /// Workflow run activity.
    WorkflowRun {
        /// Workflow run ID.
        id: u64,
        /// Workflow name.
        name: String,
        /// Exact commit SHA.
        head_sha: String,
        /// Head branch, when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_branch: Option<String>,
        /// Triggering event.
        event: String,
        /// Run status, when present.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<String>,
        /// Run conclusion, when completed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conclusion: Option<String>,
        /// Workflow ID.
        workflow_id: u64,
        /// Attempt number.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_attempt: Option<u64>,
        /// Run number.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_number: Option<u64>,
    },
}

impl HintEnvelope {
    /// Convert a verified delivery into the small internal hint.
    ///
    /// Returns `None` for ping deliveries and for any non-ping delivery that
    /// lacks the signed repository or installation context the DO needs.
    pub fn from_webhook(webhook: &Webhook) -> Option<Self> {
        let repository = webhook.repository.as_ref()?;
        let installation_id = webhook.installation_id?;

        let data = match &webhook.payload {
            WebhookPayload::Ping(_) => return None,
            WebhookPayload::PullRequest(hint) => HintData::PullRequest {
                number: hint.number,
                state: hint.state.clone(),
                draft: hint.draft,
                merged: hint.merged,
                head_sha: hint.head_sha.clone(),
                head_ref: hint.head_ref.clone(),
                base_sha: hint.base_sha.clone(),
                base_ref: hint.base_ref.clone(),
                head_repo_id: hint.head_repo_id,
                base_repo_id: hint.base_repo_id,
                labels: hint.labels.clone(),
            },
            WebhookPayload::Push(hint) => HintData::Push {
                ref_name: hint.ref_name.clone(),
                before: hint.before.clone(),
                after: hint.after.clone(),
                created: hint.created,
                deleted: hint.deleted,
                forced: hint.forced,
                head_commit_id: hint.head_commit_id.clone(),
            },
            WebhookPayload::CheckRun(hint) => HintData::CheckRun {
                id: hint.id,
                name: hint.name.clone(),
                head_sha: hint.head_sha.clone(),
                status: hint.status.as_str().to_owned(),
                conclusion: hint.conclusion.map(|value| value.as_str().to_owned()),
                external_id: hint.external_id.clone(),
                app_id: hint.app_id,
                check_suite_id: hint.check_suite_id,
                pull_request_numbers: hint.pull_request_numbers.clone(),
            },
            WebhookPayload::CheckSuite(hint) => HintData::CheckSuite {
                id: hint.id,
                head_sha: hint.head_sha.clone(),
                head_branch: hint.head_branch.clone(),
                status: hint.status.as_str().to_owned(),
                conclusion: hint.conclusion.map(|value| value.as_str().to_owned()),
                app_id: hint.app_id,
                pull_request_numbers: hint.pull_request_numbers.clone(),
            },
            WebhookPayload::WorkflowRun(hint) => HintData::WorkflowRun {
                id: hint.id,
                name: hint.name.clone(),
                head_sha: hint.head_sha.clone(),
                head_branch: hint.head_branch.clone(),
                event: hint.event.clone(),
                status: hint.status.map(|value| value.as_str().to_owned()),
                conclusion: hint.conclusion.map(|value| value.as_str().to_owned()),
                workflow_id: hint.workflow_id,
                run_attempt: hint.run_attempt,
                run_number: hint.run_number,
            },
        };

        Some(Self {
            delivery_id: webhook.delivery_id.clone(),
            event: webhook.event.as_str().to_owned(),
            action: webhook.action.clone(),
            repository_id: repository.id,
            repository_owner: repository.owner.clone(),
            repository_name: repository.name.clone(),
            installation_id,
            data,
        })
    }
}
