// SPDX-License-Identifier: AGPL-3.0-only
//
// Portable Rust side of the shared ingress webhook vectors. The Node entry
// reads the same file and the same existing `crates/github/tests/fixtures`.
// This test reuses the production parser, hint builder, signal classifier, and
// internal signer. Only the HTTP status/body mapping is mirrored from
// `runtimes/cloudflare/src/ingress.rs`, because the wasm entrypoint cannot be
// linked natively.

use std::collections::BTreeMap;
use std::path::PathBuf;

use mergespan_engine::hint::HintEnvelope;
use mergespan_engine::internal::InternalSigner;
use mergespan_github::error::WebhookError;
use mergespan_github::webhook::{
    verify_and_parse_webhook, verify_webhook_signature, webhook_signature_256, WebhookEvent,
};
use serde::Deserialize;

const MAX_WEBHOOK_BODY_BYTES: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
struct Vectors {
    contract: String,
    secret: String,
    timestamp_ms: u64,
    internal_path: String,
    templates: BTreeMap<String, String>,
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
struct Case {
    name: String,
    event: Option<String>,
    delivery: Option<String>,
    signature: String,
    secret: Option<String>,
    fixture: Option<String>,
    template: Option<String>,
    body: Option<String>,
    body_hex: Option<String>,
    body_fill: Option<usize>,
    content_length: Option<String>,
    #[serde(default)]
    replace: Vec<[String; 2]>,
    #[serde(rename = "do")]
    do_: Option<DoFailure>,
    expected: Expected,
}

#[derive(Debug, Deserialize)]
struct DoFailure {
    status: Option<u16>,
    #[serde(rename = "throw")]
    throws: Option<bool>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Expected {
    status: u16,
    body: String,
    hint_json: Option<String>,
    forward: bool,
    internal_signature: Option<String>,
    object_name: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    status: u16,
    body: String,
    hint_json: Option<String>,
    forward: bool,
    internal_signature: Option<String>,
    object_name: Option<String>,
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn load_vectors() -> Vectors {
    let path = repo_root().join("runtimes/cloudflare-ingress/test/vectors/webhook.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

fn body_for(case: &Case, vectors: &Vectors) -> Vec<u8> {
    if let Some(hex) = &case.body_hex {
        return decode_hex(hex);
    }
    if let Some(length) = case.body_fill {
        return vec![b'x'; length];
    }
    let mut text = if let Some(fixture) = &case.fixture {
        let path = repo_root()
            .join("crates/github/tests/fixtures")
            .join(fixture);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
    } else if let Some(template) = &case.template {
        vectors
            .templates
            .get(template)
            .unwrap_or_else(|| panic!("{}: missing template {template}", case.name))
            .clone()
    } else {
        case.body
            .clone()
            .unwrap_or_else(|| panic!("{}: no body source", case.name))
    };
    for [from, to] in &case.replace {
        let index = text
            .find(from)
            .unwrap_or_else(|| panic!("{}: replacement source not found", case.name));
        text.replace_range(index..index + from.len(), to);
    }
    text.into_bytes()
}

fn decode_hex(hex: &str) -> Vec<u8> {
    assert!(hex.len().is_multiple_of(2), "odd hex body");
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().chunks_exact(2) {
        let high = hex_nibble(pair[0]).expect("hex digit");
        let low = hex_nibble(pair[1]).expect("hex digit");
        bytes.push((high << 4) | low);
    }
    bytes
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn signature_header(case: &Case, secret: &str, body: &[u8]) -> Option<String> {
    match case.signature.as_str() {
        "valid" => Some(webhook_signature_256(secret.as_bytes(), body).expect("valid secret")),
        "uppercase" => Some(
            webhook_signature_256(secret.as_bytes(), body)
                .expect("valid secret")
                .to_ascii_uppercase(),
        ),
        "bad" => Some(
            webhook_signature_256(format!("{secret}-wrong").as_bytes(), body)
                .expect("valid secret"),
        ),
        "malformed" => Some("sha256=00".to_owned()),
        "missing" => None,
        "present_empty" => Some(String::new()),
        other => panic!("{}: unknown signature mode {other}", case.name),
    }
}

fn outcome(case: &Case, vectors: &Vectors) -> Outcome {
    let secret = case.secret.as_deref().unwrap_or(&vectors.secret);
    let body = body_for(case, vectors);
    let signature = signature_header(case, secret, &body);

    // Ordered exactly like the Rust ingress handler: signature presence, event,
    // delivery, secret, bounded body, signature verification, parse.
    let Some(signature) = signature else {
        return failure(401, "missing signature");
    };
    let Some(event) = case.event.as_deref() else {
        return failure(400, "missing event");
    };
    let Some(delivery) = case.delivery.as_deref() else {
        return failure(400, "missing delivery id");
    };
    if secret.is_empty() {
        return failure(500, "server error");
    }
    if let Some(declared) = &case.content_length {
        if let Ok(declared) = declared.trim().parse::<usize>() {
            if declared > MAX_WEBHOOK_BODY_BYTES {
                return failure(413, "payload too large");
            }
        }
    }
    if body.len() > MAX_WEBHOOK_BODY_BYTES {
        return failure(413, "payload too large");
    }
    if verify_webhook_signature(secret.as_bytes(), &body, &signature).is_err() {
        return failure(401, "invalid signature");
    }

    let webhook =
        match verify_and_parse_webhook(secret.as_bytes(), event, delivery, &signature, &body) {
            Ok(webhook) => webhook,
            Err(WebhookError::UnsupportedEvent(_)) => return empty(202),
            Err(WebhookError::InvalidDeliveryId)
            | Err(WebhookError::InvalidPayload(_))
            | Err(WebhookError::MissingField(_))
            | Err(WebhookError::InvalidField(_)) => return failure(400, "invalid webhook"),
            Err(WebhookError::EmptySecret)
            | Err(WebhookError::MissingSignature)
            | Err(WebhookError::MalformedSignature)
            | Err(WebhookError::InvalidSignature) => return failure(401, "invalid signature"),
        };
    if webhook.event == WebhookEvent::Ping {
        return Outcome {
            status: 200,
            body: "pong".to_owned(),
            hint_json: None,
            forward: false,
            internal_signature: None,
            object_name: None,
        };
    }
    let Some(hint) = HintEnvelope::from_webhook(webhook) else {
        return failure(400, "invalid webhook");
    };
    let hint_json = serde_json::to_string(&hint).expect("serialize hint");
    let forward = mergespan_engine::coordinator::Signal::from_hint(&hint).is_some();
    if !forward {
        return Outcome {
            status: 202,
            body: String::new(),
            hint_json: Some(hint_json),
            forward: false,
            internal_signature: None,
            object_name: None,
        };
    }

    let object_name = hint.repository_id.to_string();
    let signer = InternalSigner::for_webhook_secret(secret).expect("valid webhook secret");
    let internal_signature = signer.sign(
        "POST",
        &vectors.internal_path,
        vectors.timestamp_ms,
        hint_json.as_bytes(),
    );
    if case.do_.as_ref().is_some_and(|failure| {
        failure
            .status
            .is_some_and(|status| !(200..300).contains(&status))
            || failure.throws == Some(true)
    }) {
        return Outcome {
            status: 502,
            body: "queue notification failed".to_owned(),
            hint_json: Some(hint_json),
            forward: true,
            internal_signature: Some(internal_signature),
            object_name: Some(object_name),
        };
    }
    Outcome {
        status: 202,
        body: String::new(),
        hint_json: Some(hint_json),
        forward: true,
        internal_signature: Some(internal_signature),
        object_name: Some(object_name),
    }
}

fn empty(status: u16) -> Outcome {
    Outcome {
        status,
        body: String::new(),
        hint_json: None,
        forward: false,
        internal_signature: None,
        object_name: None,
    }
}

fn failure(status: u16, body: &str) -> Outcome {
    Outcome {
        status,
        body: body.to_owned(),
        hint_json: None,
        forward: false,
        internal_signature: None,
        object_name: None,
    }
}

#[test]
fn shared_webhook_vectors_match_rust_contract() {
    let vectors = load_vectors();
    assert_eq!(vectors.contract, "mergespan-cloudflare-ingress-webhook-v1");
    for case in &vectors.cases {
        let actual = outcome(case, &vectors);
        if let Some(hint_json) = &actual.hint_json {
            assert!(
                !hint_json.contains("\"kind\":\"pull_request_label\""),
                "{}: old backend rejects PullRequestLabel",
                case.name
            );
        }
        assert_eq!(actual.status, case.expected.status, "{} status", case.name);
        assert_eq!(actual.body, case.expected.body, "{} body", case.name);
        assert_eq!(
            actual.hint_json, case.expected.hint_json,
            "{} hint",
            case.name
        );
        assert_eq!(
            actual.forward, case.expected.forward,
            "{} forward",
            case.name
        );
        assert_eq!(
            actual.internal_signature, case.expected.internal_signature,
            "{} internal signature",
            case.name
        );
        assert_eq!(
            actual.object_name, case.expected.object_name,
            "{} object name",
            case.name
        );
    }
}

#[test]
fn every_case_has_one_expected_set() {
    let vectors = load_vectors();
    let mut names = std::collections::BTreeSet::new();
    for case in &vectors.cases {
        assert!(
            names.insert(case.name.clone()),
            "duplicate case {}",
            case.name
        );
        assert_ne!(
            case.expected.hint_json.as_deref(),
            Some("GENERATE"),
            "{}",
            case.name
        );
    }
}
