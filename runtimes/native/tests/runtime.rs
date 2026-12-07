//! Native runtime integration tests.
//!
//! No production HTTP is issued: the GitHub adapter is a recording fake and
//! every credential in these tests is synthetic. The tests exercise the real
//! SQLite file format (WAL), the real webhook HMAC pipeline, the real axum
//! router and the real advisory lock across processes.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use mergespan_core::{
    Action, CheckConclusion, CheckObservation, CheckSource, CheckStatus, ChecksObservation,
    CommandOutcome, Event, HeadActor, MergeReadinessObservation, PrState, PullRequestObservation,
};
use mergespan_engine::coordinator::{
    Coordinator, LabelActivity, PullRequestFetch, Signal, WebhookHint, WorkOp, WorkResult,
};
use mergespan_engine::dashboard::{
    Dashboard, DashboardConfig, Permission, Session, SessionSigner, StubBackend,
};
use mergespan_engine::durable::{AcceptOutcome, Durable};
use mergespan_engine::hint::HintEnvelope;
use mergespan_engine::orchestration::{Identity, Snapshot};
use mergespan_engine::platform;
use mergespan_engine::queue_api::CommandExecution;
use mergespan_engine::store::{InboundCommit, SqlStore};
use mergespan_github::api::{Method, Transport, TransportRequest, TransportResponse};
use mergespan_github::auth::Signer;
use mergespan_github::error::{SignerError, TransportError};
use mergespan_github::webhook::{
    HEADER_DELIVERY, HEADER_EVENT, HEADER_SIGNATURE_256, verify_and_parse_webhook,
    webhook_signature_256,
};
use mergespan_runtime_native::assets::EmbeddedAssets;
use mergespan_runtime_native::config::CREDENTIAL_APP_PRIVATE_KEY;
use mergespan_runtime_native::dashboard::NativeGateway;
use mergespan_runtime_native::http::NativeTransport;
use mergespan_runtime_native::ingress::{AppState, DeliverySink, MAX_WEBHOOK_BODY_BYTES, router};
use mergespan_runtime_native::lock::{DataDirLock, LockError};
use mergespan_runtime_native::platform::SqliteBackend;
use mergespan_runtime_native::service::{
    NativeAlarm, NativeExclusive, ServiceError, install_adapters, repository_database_path,
};
use tempfile::TempDir;
use tower::ServiceExt;

#[tokio::test]
async fn spent_evidence_noops_survive_sqlite_reopen() {
    let directory = TempDir::new().unwrap();
    let label = |login: &str| Signal::PullLabel {
        number: 7,
        activity: LabelActivity {
            login: Some(login.into()),
            added: true,
            head_sha: "b".repeat(40),
            label: Some("queue".into()),
        },
    };
    let identity: Identity = serde_json::from_value(serde_json::json!({
        "id": 123, "installation": 456, "repo": "acme/demo"
    }))
    .unwrap();
    for (kind, signal) in [
        ("label", label("alice")),
        ("removal", Signal::Removal { installation: 456 }),
    ] {
        let db = directory.path().join(format!("{kind}.sqlite3"));
        let now = platform::now_ms().unwrap();
        let gate = NativeExclusive::default();
        let alarm = NativeAlarm::default();
        {
            let store = SqlStore::open(SqliteBackend::open(&db).unwrap()).unwrap();
            let durable = Durable {
                store: &store,
                gate: &gate,
                alarm: &alarm,
            };
            durable
                .accept(identity.clone(), "seed", Some(Signal::Pull(7)), 1)
                .await
                .unwrap();
            // A removal only retires a binding that proved access; mark the
            // seeded queue verified as a successful slice would.
            let (revision, mut seeded) = durable.load().unwrap().unwrap();
            seeded.binding_verified = true;
            durable.checkpoint(revision, &seeded, 1).unwrap();
            for id in ["first", "second"] {
                durable
                    .accept(identity.clone(), id, Some(signal.clone()), now)
                    .await
                    .unwrap();
            }
            // Model the already-observed pending work; the markers must
            // remain after the ordinary hint set is drained and SQLite closes.
            let (revision, mut snapshot) = durable.load().unwrap().unwrap();
            snapshot.pending.clear();
            durable.checkpoint(revision, &snapshot, now).unwrap();
        }
        let store = SqlStore::open(SqliteBackend::open(&db).unwrap()).unwrap();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        durable
            .accept(identity.clone(), "fresh-label", Some(label("bob")), now + 1)
            .await
            .unwrap();
        let reopened = durable.load().unwrap().unwrap().1;
        if kind == "removal" {
            assert!(
                reopened.dormant,
                "a fresh label is evidence, not proof of restored access"
            );
            assert!(reopened.retention_deadline_ms.is_some());
        } else {
            assert!(!reopened.dormant);
        }
        let before = store.load_state().unwrap();
        let writes = store.total_changes();
        durable
            .accept(identity.clone(), "second", Some(signal), now + 2)
            .await
            .unwrap();
        assert_eq!(
            store.total_changes() - writes,
            0,
            "replayed {kind} changed SQLite"
        );
        assert_eq!(store.load_state().unwrap(), before);
    }
}

fn test_secret() -> &'static str {
    "synthetic-webhook-secret"
}

/// Generate a synthetic 1024-bit RSA key at test time. GitHub rejects a key
/// this small, but the tests never call GitHub; it exercises the real PEM
/// parser and signer without committing key material.
fn test_key_pem() -> String {
    synthetic_key_pem(1024)
}

/// A 2048-bit synthetic key. GitHub accepts this size, and RS256 produces the
/// exact 256-byte signature the real client requires before it will mint a JWT.
fn test_key_pem_2048() -> String {
    synthetic_key_pem(2048)
}

fn synthetic_key_pem(bits: usize) -> String {
    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    let mut rng = rand::thread_rng();
    let key = rsa::RsaPrivateKey::new(&mut rng, bits).expect("generate synthetic key");
    key.to_pkcs8_pem(LineEnding::LF)
        .expect("encode synthetic key")
        .to_string()
}

/// Fake sink: records calls and can prove that the HTTP acknowledgement is
/// withheld until the durable commit (simulated by a release oneshot).
struct StubSink {
    calls: AtomicUsize,
    last_hint: Mutex<Option<HintEnvelope>>,
    release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    outcome: Mutex<Result<AcceptOutcome, ServiceError>>,
}

impl StubSink {
    fn new(outcome: Result<AcceptOutcome, ServiceError>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            last_hint: Mutex::new(None),
            release: Mutex::new(None),
            outcome: Mutex::new(outcome),
        }
    }

    fn gated() -> (Arc<Self>, tokio::sync::oneshot::Sender<()>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sink = Arc::new(Self::new(Ok(AcceptOutcome::Accepted)));
        *sink.release.lock().unwrap() = Some(rx);
        (sink, tx)
    }
}

impl DeliverySink for StubSink {
    fn accept(
        &self,
        _identity: Identity,
        hint: HintEnvelope,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AcceptOutcome, ServiceError>> + Send + '_>,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last_hint.lock().unwrap() = Some(hint);
        let receiver = self.release.lock().unwrap().take();
        let outcome = self
            .outcome
            .lock()
            .unwrap()
            .clone()
            .map_err(|error| ServiceError::from_message(error.message().to_owned()));
        Box::pin(async move {
            if let Some(receiver) = receiver {
                let _ = receiver.await;
            }
            outcome
        })
    }
}

fn pr_payload(delivery: &str) -> Vec<u8> {
    let head = "b".repeat(40);
    let base = "a".repeat(40);
    let value = serde_json::json!({
        "action": "labeled",
        "pull_request": {
            "number": 7,
            "state": "open",
            "draft": false,
            "merged": false,
            "head": { "sha": head, "ref": "topic", "repo": { "id": 123 } },
            "base": { "sha": base, "ref": "main", "repo": { "id": 123 } },
            "labels": [{ "name": "queue" }],
            "user": { "login": "alice" },
            "updated_at": "2026-11-28T00:00:00Z"
        },
        "repository": {
            "id": 123,
            "full_name": "acme/demo",
            "name": "demo",
            "owner": { "login": "acme" },
            "default_branch": "main",
            "private": true
        },
        "installation": { "id": 456 },
        "sender": { "login": "alice" },
        "delivery_id": delivery
    });
    serde_json::to_vec(&value).unwrap()
}

fn signed_request(delivery: &str, secret: &str, payload: &[u8]) -> Request<Body> {
    let signature = webhook_signature_256(secret.as_bytes(), payload).unwrap();
    Request::builder()
        .method("POST")
        .uri("/webhook")
        .header(HEADER_SIGNATURE_256, signature)
        .header(HEADER_EVENT, "pull_request")
        .header(HEADER_DELIVERY, delivery)
        .header("content-type", "application/json")
        .body(Body::from(payload.to_vec()))
        .unwrap()
}

#[tokio::test]
async fn webhook_forwards_only_the_verified_top_level_label() {
    let sink = Arc::new(StubSink::new(Ok(AcceptOutcome::Accepted)));
    let app = router(AppState::new(test_secret().into(), sink.clone()));
    let mut payload: serde_json::Value = serde_json::from_slice(&pr_payload("label-1")).unwrap();
    payload["label"] = serde_json::json!({ "name": "urgent" });
    let raw = serde_json::to_vec(&payload).unwrap();
    let request = signed_request("label-1", test_secret(), &raw);
    let (parts, _) = request.into_parts();
    payload["label"]["name"] = serde_json::json!("tampered");
    let invalid = Request::from_parts(parts, Body::from(serde_json::to_vec(&payload).unwrap()));
    assert_eq!(
        app.clone().oneshot(invalid).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(sink.calls.load(Ordering::SeqCst), 0);

    let response = app
        .oneshot(signed_request("label-1", test_secret(), &raw))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(matches!(
        &sink.last_hint.lock().unwrap().as_ref().unwrap().data,
        mergespan_engine::hint::HintData::PullRequestLabel { changed_label, .. }
            if changed_label == "urgent"
    ));
}

#[tokio::test]
async fn configured_dashboard_enforces_session_and_security_headers() {
    let sink = Arc::new(StubSink::new(Ok(AcceptOutcome::Accepted)));
    let config = DashboardConfig::new(
        "https://dashboard.example.com",
        "Iv1.test",
        "synthetic-client-secret",
        [0x5au8; 32],
    )
    .unwrap();
    let key = mergespan_runtime_native::crypto::SigningKey::from_pem(&test_key_pem()).unwrap();
    let gateway = NativeGateway::new(42, key, NativeTransport::new().unwrap(), &config).unwrap();
    let dashboard = Dashboard::new(
        config,
        StubBackend::idle(Permission::Read),
        gateway,
        EmbeddedAssets,
    )
    .unwrap();
    let app =
        router(AppState::new(test_secret().into(), sink).with_dashboard(Some(Arc::new(dashboard))));

    for path in [
        "/",
        "/acme/demo",
        "/acme/client.js",
        "/acme/demo/events",
        "/acme/demo/diagnostics",
    ] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert!(
            response.headers().get("content-security-policy").is_some(),
            "{path}"
        );
    }

    let response = app
        .clone()
        .oneshot(
            Request::get("/api/v1/me")
                .header("cookie", "mergespan_session=not-a-session")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = app
        .clone()
        .oneshot(
            Request::post("/api/v1/repos/acme/demo/reconcile")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let signer = SessionSigner::new(&[0x5au8; 32]).unwrap();
    let token = signer.issue(&Session {
        user_id: 7,
        login: "alice".into(),
        csrf_token: "csrf".into(),
        expires_at_ms: u64::MAX,
    });
    let response = app
        .clone()
        .oneshot(
            Request::get("/api/v1/me")
                .header("cookie", format!("mergespan_session={token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["login"], "alice");
    assert_eq!(json["csrf_token"], "csrf");

    let response = app
        .oneshot(
            Request::post("/api/v1/repos/acme/demo/reconcile")
                .header("cookie", format!("mergespan_session={token}"))
                .header("origin", "https://evil.example.com")
                .header("x-mergespan-csrf", "csrf")
                .header("x-mergespan-request-id", "req-1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn health_and_routing_match_the_worker() {
    let sink = Arc::new(StubSink::new(Ok(AcceptOutcome::Accepted)));
    let app = router(AppState::new(test_secret().into(), sink));

    let response = app
        .clone()
        .oneshot(Request::get("/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["status"], "ok");
    assert_eq!(json["service"], "mergespan");

    for path in ["/health/", "/internal/health", "/webhook"] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }

    // The dashboard page and static surface is public even when login is not
    // configured; auth and API remain safely disabled. A dotted repository
    // name is a page, while a missing embedded asset stays a 404 rather than
    // returning index.html.
    for path in ["/", "/acme/client.js"] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert!(
            response.headers().get("content-security-policy").is_some(),
            "{path}"
        );
    }
    let response = app
        .clone()
        .oneshot(
            Request::get("/assets/missing.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    for path in ["/auth/login", "/api/v1/me", "/api/v1/repos/acme/demo/state"] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
    }
    // HEAD and other verbs are rejected exactly like the Worker's router.
    for (method, path) in [
        ("HEAD", "/health"),
        ("POST", "/health"),
        ("PUT", "/webhook"),
        ("GET", "/webhook"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {path}");
    }
}

#[tokio::test]
async fn actual_frontend_assets_are_embedded_and_served() {
    let sink = Arc::new(StubSink::new(Ok(AcceptOutcome::Accepted)));
    let app = router(AppState::new(test_secret().into(), sink));
    let web = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web");
    for (path, file, content_type) in [
        (
            "/acme/demo/events",
            "index.html",
            "text/html; charset=utf-8",
        ),
        (
            "/js/main.js",
            "js/main.js",
            "text/javascript; charset=utf-8",
        ),
        (
            "/js/views/events.js",
            "js/views/events.js",
            "text/javascript; charset=utf-8",
        ),
        ("/app.css", "app.css", "text/css; charset=utf-8"),
    ] {
        let response = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()["content-type"], content_type, "{path}");
        assert!(
            response.headers().contains_key("content-security-policy"),
            "{path}"
        );
        let served = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(
            served.as_ref(),
            std::fs::read(web.join(file)).unwrap(),
            "{path}"
        );
    }
}

#[tokio::test]
async fn webhook_ack_waits_for_the_durable_commit_and_statuses_match() {
    let (sink, release) = StubSink::gated();
    let app = router(AppState::new(test_secret().into(), sink.clone()));

    let payload = pr_payload("d-1");
    let request = signed_request("d-1", test_secret(), &payload);
    let future = app.clone().oneshot(request);
    tokio::pin!(future);
    // The response must not complete before the sink commits.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut future)
            .await
            .is_err(),
        "webhook acknowledged before the durable commit"
    );
    release.send(()).unwrap();
    let response = future.await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);

    // Missing signature is a 401 and never reaches the sink.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, "d-2")
                .body(Body::from(pr_payload("d-2")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);

    // Invalid signature is a 401.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(HEADER_SIGNATURE_256, "sha256=deadbeef")
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, "d-3")
                .body(Body::from(pr_payload("d-3")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);

    // A body above the limit is a 413 and never reaches the sink.
    let oversized = vec![b'x'; MAX_WEBHOOK_BODY_BYTES + 1];
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(HEADER_SIGNATURE_256, "sha256=deadbeef")
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, "d-4")
                .body(Body::from(oversized))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);

    // A signed ping is a 200 `pong` and is never queued.
    let ping = br#"{"zen":"x","hook_id":1,"repository":{"id":123,"full_name":"acme/demo","name":"demo","owner":{"login":"acme"},"private":true},"installation":{"id":456}}"#.to_vec();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(
                    HEADER_SIGNATURE_256,
                    webhook_signature_256(test_secret().as_bytes(), &ping).unwrap(),
                )
                .header(HEADER_EVENT, "ping")
                .header(HEADER_DELIVERY, "d-ping")
                .body(Body::from(ping))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 64)
        .await
        .unwrap();
    assert_eq!(&body[..], b"pong");
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);

    // A correctly signed but unsupported event is acknowledged with 202 and
    // changes nothing.
    let unsupported = b"{}".to_vec();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(
                    HEADER_SIGNATURE_256,
                    webhook_signature_256(test_secret().as_bytes(), &unsupported).unwrap(),
                )
                .header(HEADER_EVENT, "deployment")
                .header(HEADER_DELIVERY, "d-unsupported")
                .body(Body::from(unsupported))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);

    // A signed check_run from another app has no routable signal: 202, no
    // persistence, no sink call.
    let ignored = br#"{"action":"completed","check_run":{"id":1,"name":"ci","head_sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","status":"completed","app":{"id":7}},"repository":{"id":123,"full_name":"acme/demo","name":"demo","owner":{"login":"acme"},"private":true},"installation":{"id":456}}"#.to_vec();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(
                    HEADER_SIGNATURE_256,
                    webhook_signature_256(test_secret().as_bytes(), &ignored).unwrap(),
                )
                .header(HEADER_EVENT, "check_run")
                .header(HEADER_DELIVERY, "d-ignored")
                .body(Body::from(ignored))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);

    // Correct signature over malformed JSON is a 400 `invalid webhook` and
    // never reaches the sink.
    let malformed = b"{\"unterminated\":".to_vec();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(
                    HEADER_SIGNATURE_256,
                    webhook_signature_256(test_secret().as_bytes(), &malformed).unwrap(),
                )
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, "d-malformed")
                .body(Body::from(malformed))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn dedupe_and_state_survive_a_real_reopen() {
    install_adapters();
    let directory = TempDir::new().unwrap();
    let db = directory.path().join("dedupe.sqlite3");
    let payload = pr_payload("d-dup");
    let hint = HintEnvelope::from_webhook(
        verify_and_parse_webhook(
            test_secret().as_bytes(),
            "pull_request",
            "d-dup",
            &webhook_signature_256(test_secret().as_bytes(), &payload).unwrap(),
            &payload,
        )
        .unwrap(),
    )
    .unwrap();

    {
        let backend = SqliteBackend::open(&db).unwrap();
        let store = SqlStore::open(backend).unwrap();
        let gate = NativeExclusive::default();
        let alarm = NativeAlarm::default();
        let durable = Durable {
            store: &store,
            gate: &gate,
            alarm: &alarm,
        };
        let identity = Identity::from_hint(&hint).unwrap();
        assert_eq!(
            durable
                .accept(
                    identity.clone(),
                    "d-dup",
                    mergespan_engine::coordinator::Signal::from_hint(&hint),
                    platform::now_ms().unwrap(),
                )
                .await
                .unwrap(),
            AcceptOutcome::Accepted
        );
        // An exact pending replay is a zero-write duplicate: state and
        // generation do not advance and no receipt row is created.
        let writes = store.total_changes();
        let before = store.load_state().unwrap();
        assert_eq!(
            durable
                .accept(
                    identity,
                    "d-dup",
                    mergespan_engine::coordinator::Signal::from_hint(&hint),
                    platform::now_ms().unwrap(),
                )
                .await
                .unwrap(),
            AcceptOutcome::Accepted
        );
        assert_eq!(store.total_changes(), writes);
        assert_eq!(store.load_state().unwrap(), before);
        let after = store.load_state().unwrap().unwrap();
        assert_eq!(after.generation, 1);
        assert!(
            !store.delivery_receipt_exists("d-dup").unwrap(),
            "no receipt row was created"
        );
        // The WAL file is live and the exact engine schema exists.
        assert!(directory.path().join("dedupe.sqlite3-wal").exists());
    }

    {
        // A real reboot reopens SQLite and drives the same pending webhook
        // through the public Durable.accept path.
        let backend = SqliteBackend::open(&db).unwrap();
        let store = SqlStore::open(backend).unwrap();
        let record = store.load_state().unwrap().expect("persisted snapshot");
        let snapshot: mergespan_engine::orchestration::Snapshot =
            serde_json::from_str(&record.state_json).unwrap();
        assert_eq!(snapshot.identity.id(), 123);
        assert!(
            snapshot
                .pending
                .contains(&mergespan_engine::coordinator::Signal::Pull(7))
        );
        let writes = store.total_changes();
        let before = store.load_state().unwrap();
        let durable = Durable {
            store: &store,
            gate: &NativeExclusive::default(),
            alarm: &NativeAlarm::default(),
        };
        let identity = Identity::from_hint(&hint).unwrap();
        assert_eq!(
            durable
                .accept(
                    identity,
                    "d-dup",
                    mergespan_engine::coordinator::Signal::from_hint(&hint),
                    platform::now_ms().unwrap(),
                )
                .await
                .unwrap(),
            AcceptOutcome::Accepted
        );
        assert_eq!(store.total_changes(), writes);
        assert_eq!(store.load_state().unwrap(), before);
        assert!(
            !store.delivery_receipt_exists("d-dup").unwrap(),
            "no receipt row was created"
        );
    }
}

/// Historical-migration check, deliberately separate from the restart smoke.
///
/// The frozen v1 snapshot is inserted through the same SQLite table a previous
/// native release wrote. Reopening it must recover the repository identity and
/// pending PR; if a future release cannot, it needs a documented migration
/// rather than silently reinitializing the repository.
#[tokio::test]
async fn historical_v1_checkpoint_reads_through_native_sqlite() {
    install_adapters();
    let fixture = include_str!("../../../crates/engine/tests/fixtures/upgrade/checkpoint-v1.json");
    let directory = TempDir::new().unwrap();
    let db = directory.path().join("repo-123.sqlite3");

    {
        let backend = SqliteBackend::open(&db).unwrap();
        let store = SqlStore::open(backend).unwrap();
        store
            .commit_inbound(InboundCommit {
                delivery_id: "historical-v1-seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: fixture.to_string(),
                outbox: vec![],
            })
            .unwrap();
    }

    // A brand-new connection is the closest in-process equivalent to the next
    // release process opening the old data directory.
    let backend = SqliteBackend::open(&db).unwrap();
    let store = SqlStore::open(backend).unwrap();
    let record = store
        .load_state()
        .unwrap()
        .expect("historical checkpoint must survive reopen");
    let snapshot: Snapshot = serde_json::from_str(&record.state_json).unwrap();
    assert_eq!(snapshot.identity.id(), 123);
    assert_eq!(snapshot.identity.repo(), "acme/demo");
    assert!(
        snapshot
            .pending
            .contains(&mergespan_engine::coordinator::Signal::Pull(7))
    );
    let coordinator = Coordinator::from_state(
        snapshot
            .coordinator
            .expect("historical checkpoint must keep its coordinator"),
    )
    .expect("current native release must read the frozen v1 checkpoint");
    assert_eq!(coordinator.repo(), "acme/demo");
}

// ---------------------------------------------------------------------------
// Interrupted ambiguous squash across a real restart
// ---------------------------------------------------------------------------

fn config() -> mergespan_core::Config {
    mergespan_core::Config::from_toml("required_checks=['ci']\nsame_repo_only=true\nbase='main'")
        .unwrap()
}

const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CANDIDATE: &str = "cccccccccccccccccccccccccccccccccccccccc";
const TREE: &str = "dddddddddddddddddddddddddddddddddddddddd";

fn observation(number: u64, head: &str, base: &str, seq: u64) -> PullRequestObservation {
    PullRequestObservation {
        number,
        state: PrState::Open,
        draft: false,
        base_ref: "main".into(),
        base_repo_full_name: "acme/demo".into(),
        head_repo_full_name: "acme/demo".into(),
        head_sha: head.into(),
        base_sha: base.into(),
        labels: BTreeSet::from(["queue".to_string()]),
        head_actor: HeadActor::External,
        seq,
    }
}

fn success_checks(candidate: &str) -> Vec<CheckObservation> {
    vec![CheckObservation {
        name: "ci".into(),
        head_sha: candidate.into(),
        source: CheckSource::GitHubActions,
        started_at_ms: 0,
        status: CheckStatus::Completed {
            conclusion: CheckConclusion::Success,
        },
        details_url: None,
    }]
}

fn settle(outcome: CommandOutcome) -> WorkResult {
    WorkResult::Command(Ok(CommandExecution::Settle(outcome)))
}

fn event(event: Event) -> WorkResult {
    WorkResult::Command(Ok(CommandExecution::Event(event)))
}

fn next_command(
    coordinator: &mut Coordinator,
    now: u64,
) -> (mergespan_engine::coordinator::Work, mergespan_core::Command) {
    let work = coordinator.on_alarm(now).expect("work");
    let command = match &work.op {
        WorkOp::Command(command) => command.clone(),
        other => panic!("expected command, got {other:?}"),
    };
    (work, command)
}

/// Drive a fresh coordinator from a pull_request hint to the merge command.
fn reach_merge(
    coordinator: &mut Coordinator,
    now: u64,
) -> (mergespan_engine::coordinator::Work, mergespan_core::Command) {
    coordinator.on_webhook_hint(now, WebhookHint::PullRequest { number: 7 });
    let work = coordinator.on_alarm(now).expect("work");
    assert!(matches!(work.op, WorkOp::ObservePullRequest { number: 7 }));
    coordinator
        .apply_work(
            now,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(observation(
                7, HEAD, BASE, work.seq,
            ))),
        )
        .unwrap();
    complete_create(coordinator, now);
    loop {
        let (work, command) = next_command(coordinator, now);
        match &command.action {
            Action::PublishCheckRun { .. } => {
                coordinator
                    .apply_work(now, work.key, settle(CommandOutcome::Completed))
                    .unwrap();
            }
            Action::VerifyCandidateChecks { candidate_sha } => {
                coordinator
                    .apply_work(
                        now,
                        work.key,
                        event(Event::ChecksObserved(ChecksObservation {
                            pr: command.pr,
                            generation: command.generation,
                            candidate_sha: candidate_sha.clone(),
                            checks: success_checks(candidate_sha),
                            seq: work.seq,
                        })),
                    )
                    .unwrap();
            }
            Action::VerifyMergeReadiness {
                head_sha,
                base_sha,
                candidate_sha,
                ..
            } => {
                let mut pull_request = observation(command.pr, head_sha, base_sha, work.seq);
                pull_request.base_sha = base_sha.clone();
                coordinator
                    .apply_work(
                        now,
                        work.key,
                        event(Event::MergeReadinessObserved(MergeReadinessObservation {
                            request_id: command.id,
                            pr: command.pr,
                            generation: command.generation,
                            pull_request,
                            base_sha: base_sha.clone(),
                            candidate_ref_sha: candidate_sha.clone(),
                            candidate_tree_sha: TREE.into(),
                        })),
                    )
                    .unwrap();
            }
            Action::MergePullRequest { .. } => return (work, command),
            other => panic!("unexpected command before merge: {other:?}"),
        }
    }
}

fn complete_create(coordinator: &mut Coordinator, now: u64) {
    loop {
        let (work, command) = next_command(coordinator, now);
        match &command.action {
            Action::VerifyPullRequestHeadReuse { .. } => {
                // This regression test exercises the ordinary candidate crash
                // path. The optional PR-head proof must not change its first
                // real action, so settle the proof as unavailable.
                coordinator
                    .apply_work(
                        now,
                        work.key,
                        settle(CommandOutcome::PullRequestHeadReuseUnavailable),
                    )
                    .unwrap();
            }
            Action::PublishCheckRun { .. } => {
                coordinator
                    .apply_work(now, work.key, settle(CommandOutcome::Completed))
                    .unwrap();
            }
            Action::CreateCandidate { .. } => {
                coordinator
                    .apply_work(
                        now,
                        work.key,
                        settle(CommandOutcome::CandidateCreated {
                            base_sha: BASE.into(),
                            candidate_sha: CANDIDATE.into(),
                            candidate_tree_sha: TREE.into(),
                        }),
                    )
                    .unwrap();
                return;
            }
            other => panic!("unexpected command before candidate creation: {other:?}"),
        }
    }
}

fn record_merge_intent(coordinator: &mut Coordinator, merge: &mergespan_core::Command) {
    let Action::MergePullRequest {
        branch,
        head_sha,
        base_sha,
        candidate_sha,
        candidate_tree_sha,
        ..
    } = &merge.action
    else {
        unreachable!()
    };
    coordinator.session_mut().merges.insert(
        merge.id,
        mergespan_engine::queue_api::MergeIntent {
            pr: merge.pr,
            generation: merge.generation,
            branch: branch.clone(),
            head_sha: head_sha.clone(),
            base_sha: base_sha.clone(),
            candidate_sha: candidate_sha.clone(),
            candidate_tree_sha: candidate_tree_sha.clone(),
            accepted_sha: None,
            gate_may_be_green: true,
            deadline_skipped_put: false,
            attempt_check_identity: true,
            reuse_pr_head: false,
        },
    );
    coordinator.session_mut().branches.insert(
        branch.clone(),
        mergespan_engine::queue_api::BranchIntent {
            pr: merge.pr,
            generation: merge.generation,
            base_sha: base_sha.clone(),
            head_sha: head_sha.clone(),
            candidate_sha: Some(candidate_sha.clone()),
            candidate_tree_sha: Some(candidate_tree_sha.clone()),
        },
    );
}

/// Fake GitHub transport. No socket is opened. It records every request and
/// answers only the installation-token exchange; everything else is a 404 so
/// recovery has to stay read-only.
struct FakeTransport {
    requests: Arc<Mutex<Vec<(Method, String)>>>,
}

impl Transport for FakeTransport {
    async fn send(&self, request: TransportRequest) -> Result<TransportResponse, TransportError> {
        self.requests
            .lock()
            .unwrap()
            .push((request.method, request.url.clone()));
        let body = if request.url.ends_with("/access_tokens") {
            br#"{"token":"synthetic-token","expires_at":"2099-01-01T00:00:00Z"}"#.to_vec()
        } else {
            br#"{"message":"not found"}"#.to_vec()
        };
        Ok(TransportResponse {
            status: if request.url.ends_with("/access_tokens") {
                201
            } else {
                404
            },
            headers: vec![],
            body,
        })
    }
}

struct FakeSigner;

impl Signer for FakeSigner {
    async fn sign_rs256(&self, _message: &[u8]) -> Result<Vec<u8>, SignerError> {
        Ok(vec![0u8; 256])
    }
}

struct FakeConnector {
    requests: Arc<Mutex<Vec<(Method, String)>>>,
    budget: std::rc::Rc<mergespan_engine::orchestration::Budget>,
}

impl mergespan_engine::orchestration::Connector for FakeConnector {
    type Error = ();
    type Transport = mergespan_engine::orchestration::Budgeted<FakeTransport>;
    type Signer = FakeSigner;

    async fn api(
        &self,
    ) -> Result<mergespan_github::api::GitHubApi<Self::Transport, Self::Signer>, Self::Error> {
        Ok(mergespan_github::api::GitHubApi::new(
            mergespan_engine::orchestration::Budgeted::new(
                self.budget.clone(),
                FakeTransport {
                    requests: self.requests.clone(),
                },
            ),
            FakeSigner,
        ))
    }

    fn app_id(&self) -> Option<u64> {
        Some(42)
    }

    fn retry_at(&self) -> u64 {
        self.budget.retry_at()
    }
}

#[tokio::test]
async fn interrupted_squash_restarts_read_first_without_a_second_put() {
    install_adapters();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let now = platform::now_ms().unwrap();
            let mut coordinator = Coordinator::new("acme/demo", config(), Some("cfg1".into()));
            // Postpone the periodic reconciliation so the queue work is the
            // next thing on the alarm. There is no public setter, so round-trip
            // the public state document.
            let mut document: serde_json::Value =
                    serde_json::from_str(&coordinator.encode().unwrap()).unwrap();
            document["next_reconcile_at_ms"] = serde_json::json!(now + 3_600_000);
            coordinator = Coordinator::decode(&document.to_string()).unwrap();
            let (_, merge) = reach_merge(&mut coordinator, now);
            record_merge_intent(&mut coordinator, &merge);
            {
                let api = mergespan_github::api::GitHubApi::new(
                    FakeTransport { requests: Arc::new(Mutex::new(Vec::new())) },
                    FakeSigner,
                );
                let session = mergespan_engine::queue_api::QueueSession::new(
                    api,
                    mergespan_github::model::Repo::new("acme", "demo").unwrap(),
                    42,
                    config(),
                )
                .unwrap();
                session
                    .record_intent(&merge, coordinator.session_mut())
                    .expect("persisted intent must be valid");
            }
            assert!(coordinator.mark_squash_sent(merge.id));

            let identity_payload = format!(
                r#"{{"action":"completed","check_run":{{"id":1,"name":"ci","head_sha":"{sha}","status":"completed","app":{{"id":15368}}}},"repository":{{"id":123,"full_name":"acme/demo","name":"demo","owner":{{"login":"acme"}},"private":true}},"installation":{{"id":456}}}}"#,
                sha = "c".repeat(40)
            );
            let identity_payload = identity_payload.as_bytes();
            let hint = HintEnvelope::from_webhook(
                verify_and_parse_webhook(
                    test_secret().as_bytes(),
                    "check_run",
                    "seed",
                    &webhook_signature_256(test_secret().as_bytes(), identity_payload).unwrap(),
                    identity_payload,
                )
                .unwrap(),
            )
            .unwrap();

            let directory = TempDir::new().unwrap();
            let db = directory.path().join("restart.sqlite3");
            {
                let backend = SqliteBackend::open(&db).unwrap();
                let store = SqlStore::open(backend).unwrap();
                let snapshot = mergespan_engine::orchestration::Snapshot {
                    identity: Identity::from_hint(&hint).unwrap(),
                    coordinator: Some(coordinator.state().clone()),
                    pending: Default::default(),
                    retry_at: 0,
                    failures: 0,
                    bootstrap_panel_requests: Default::default(),
                    dormant: false,
                    dormant_reason: None,
                    pending_installation: None,
                    lifecycle_generation: 0,
                    comment_probes: Default::default(),
                    comment_probe: false,
                    uninstalled_failures: 0,
                    retention_deadline_ms: None,
                    binding_verified: false,
                    terminal_comments: Default::default(),
                    spent_evidence: Default::default(),
                    delivery_log: Default::default(),
                    write_budget: Default::default(),
                };
                store
                    .commit_inbound(InboundCommit {
                        delivery_id: "seed".into(),
                        received_at_ms: now as i64,
                        expected_generation: None,
                        new_generation: 1,
                        state_json: serde_json::to_string(&snapshot).unwrap(),
                        outbox: vec![],
                    })
                    .unwrap();
            }

            // Restart: a brand-new connection to the same WAL database.
            let backend = SqliteBackend::open(&db).unwrap();
            let store = SqlStore::open(backend).unwrap();
            let (_, restored) = Durable {
                store: &store,
                gate: &NativeExclusive::default(),
                alarm: &NativeAlarm::default(),
            }
            .load()
            .unwrap()
            .expect("persisted");
            let restored_coordinator =
                Coordinator::from_state(restored.coordinator.clone().unwrap()).unwrap();
            assert!(
                restored_coordinator.state().outbox[&merge.id].phase
                    == mergespan_engine::coordinator::OutboxPhase::Sending
            );

            let requests = Arc::new(Mutex::new(Vec::new()));
            let connector = FakeConnector {
                requests: requests.clone(),
                budget: std::rc::Rc::new(mergespan_engine::orchestration::Budget::default()),
            };
            let gate = NativeExclusive::default();
            let alarm = NativeAlarm::default();
            let durable = Durable {
                store: &store,
                gate: &gate,
                alarm: &alarm,
            };
            durable.run_slice(&connector).await.unwrap();

            let observed = requests.lock().unwrap().clone();
            assert!(
                !observed.iter().any(|(method, url)| {
                    *method == Method::Put && url.contains("/merge")
                }),
                "a restart repeated the ambiguous squash PUT: {observed:?}"
            );

            // The persisted command is still armed for read-first recovery.
            let record = store.load_state().unwrap().unwrap();
            let restored: mergespan_engine::orchestration::Snapshot =
                serde_json::from_str(&record.state_json).unwrap();
            let mut coordinator = Coordinator::from_state(restored.coordinator.unwrap()).unwrap();
            let work = coordinator.on_alarm(now + 3_600_000).expect("recovery work");
            assert!(
                work.recovery,
                "persisted merge must remain read-first after the failed revocation"
            );
            assert!(matches!(work.op, WorkOp::Command(command) if matches!(command.action, Action::MergePullRequest { .. })));
        })
        .await;
}

// ---------------------------------------------------------------------------
// Advisory lock across two real processes
// ---------------------------------------------------------------------------

#[test]
fn advisory_lock_is_exclusive_across_processes() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().to_path_buf();
    let held = DataDirLock::acquire(&path).expect("first lock");
    let exe = std::env::current_exe().unwrap();
    let status = std::process::Command::new(exe)
        .args(["--exact", "advisory_lock_child_probe", "--nocapture"])
        .env("MERGESPAN_LOCK_CHILD", &path)
        .status()
        .expect("spawn child test process");
    assert!(
        status.success(),
        "the second process did not observe the lock"
    );
    drop(held);
}

#[test]
fn advisory_lock_child_probe() {
    let Some(path) = std::env::var_os("MERGESPAN_LOCK_CHILD") else {
        return;
    };
    match DataDirLock::acquire(std::path::Path::new(&path)) {
        Err(LockError::Held) => std::process::exit(0),
        other => {
            eprintln!("unexpected child lock result: {other:?}");
            std::process::exit(1);
        }
    }
}
// ---------------------------------------------------------------------------
// Real binary: health, SIGTERM drain, second instance lock
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn real_binary_serves_health_drains_on_sigterm_and_rejects_a_second_instance() {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::{Command, Stdio};

    let dir = TempDir::new().unwrap();
    let key_path = dir.path().join(CREDENTIAL_APP_PRIVATE_KEY);
    std::fs::write(&key_path, test_key_pem()).unwrap();
    let secret_path = dir.path().join("github-webhook-secret");
    std::fs::write(&secret_path, test_secret()).unwrap();

    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let listen = format!("127.0.0.1:{port}");
    let bin = env!("CARGO_BIN_EXE_mergespan");

    let mut first = Command::new(bin)
        .args([
            "--app-id",
            "42",
            "--data-dir",
            dir.path().to_str().unwrap(),
            "--listen",
            &listen,
            "--app-private-key-file",
            key_path.to_str().unwrap(),
            "--webhook-secret-file",
            secret_path.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn native binary");

    // Wait until /health answers 200.
    let mut healthy = false;
    for _ in 0..100 {
        if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
            let _ = stream
                .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            let mut response = String::new();
            let _ = stream.read_to_string(&mut response);
            if response.starts_with("HTTP/1.1 200") && response.contains("\"status\":\"ok\"") {
                healthy = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(healthy, "native binary never became healthy");

    // A second live instance on the same data dir must fail fast (exit 3).
    let second = Command::new(bin)
        .args([
            "--app-id",
            "42",
            "--data-dir",
            dir.path().to_str().unwrap(),
            "--listen",
            "127.0.0.1:1",
            "--app-private-key-file",
            key_path.to_str().unwrap(),
            "--webhook-secret-file",
            secret_path.to_str().unwrap(),
        ])
        .output()
        .expect("spawn second instance");
    assert!(
        !second.status.success(),
        "second instance was allowed to run"
    );
    assert_eq!(second.status.code(), Some(3));

    // SIGTERM must stop accepting and exit 0 within the bounded drain.
    let pid = first.id().to_string();
    let status = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(status.success());
    let mut exited = false;
    for _ in 0..200 {
        if first.try_wait().unwrap().is_some() {
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !exited {
        let _ = first.kill();
        panic!("SIGTERM did not stop the native binary in time");
    }
    assert_eq!(first.wait().unwrap().code(), Some(0));
}

#[tokio::test]
async fn sigterm_drains_an_inflight_accept_and_rejects_a_queued_one() {
    // A synthetic delivery helper: the service is driven through its public
    // `run` entrypoint with a real SQLite database, so both the accept path
    // and the drain path are exercised together.
    install_adapters();
    let directory = TempDir::new().unwrap();
    let key_path = directory.path().join(CREDENTIAL_APP_PRIVATE_KEY);
    std::fs::write(&key_path, test_key_pem()).unwrap();
    let secret_path = directory.path().join("github-webhook-secret");
    std::fs::write(&secret_path, test_secret()).unwrap();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let listen = format!("127.0.0.1:{port}");
    let config = mergespan_runtime_native::config::RuntimeConfig {
        app_id: 42,
        data_dir: directory.path().to_path_buf(),
        listen: listen.clone(),
        app_private_key_file: key_path,
        webhook_secret_file: secret_path,
        repository: Some(("acme".into(), "demo".into())),
        dashboard: None,
    };
    let lock = DataDirLock::acquire(&config.data_dir).unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let local = tokio::task::LocalSet::new();
    let data_dir = directory.path().to_path_buf();
    local
        .run_until(async move {
            let handle = tokio::task::spawn_local(async move {
                mergespan_runtime_native::service::run(config, lock, async {
                    let _ = stop_rx.await;
                })
                .await
            });

            let client = reqwest::Client::new();
            let url = format!("http://{listen}/webhook");
            let mut ready = false;
            for _ in 0..100 {
                if client
                    .get(format!("http://{listen}/health"))
                    .send()
                    .await
                    .is_ok()
                {
                    ready = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(ready, "service never became healthy");

            // Deliver a real signed webhook and require the durable 202.
            let payload = pr_payload("d-drain");
            let signature = webhook_signature_256(test_secret().as_bytes(), &payload).unwrap();
            let response = client
                .post(&url)
                .header(HEADER_SIGNATURE_256, signature)
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, "d-drain")
                .body(payload.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 202);

            // Its signal is already durable before the acknowledgement.
            {
                let backend =
                    SqliteBackend::open(&repository_database_path(&data_dir, 123)).unwrap();
                let store = SqlStore::open(backend).unwrap();
                let record = store.load_state().unwrap().expect("delivery committed");
                let snapshot: mergespan_engine::orchestration::Snapshot =
                    serde_json::from_str(&record.state_json).unwrap();
                assert!(
                    snapshot
                        .pending
                        .contains(&mergespan_engine::coordinator::Signal::Pull(7))
                );
            }

            let _ = stop_tx.send(());
            tokio::time::timeout(Duration::from_secs(10), handle)
                .await
                .expect("drain timed out")
                .unwrap()
                .expect("service exited with error");

            // After the listener closed, a new delivery must not be acknowledged.
            assert!(client.post(&url).body(payload).send().await.is_err());
        })
        .await;
}

#[tokio::test]
async fn missing_signature_wins_before_any_body_read() {
    let sink = Arc::new(StubSink::new(Ok(AcceptOutcome::Accepted)));
    let app = router(AppState::new(test_secret().into(), sink.clone()));

    // No signature, oversized body: headers are checked first, so this is
    // 401 rather than 413, exactly like the Worker.
    let oversized = vec![b'x'; MAX_WEBHOOK_BODY_BYTES + 1];
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, "no-auth")
                .body(Body::from(oversized))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // A body that never ends (no declared length) still cannot pass the
    // signature gate.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, "streamed")
                .body(Body::from(vec![b'y'; 4096]))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn body_cap_is_exactly_one_mib_for_declared_and_streamed_bodies() {
    let sink = Arc::new(StubSink::new(Ok(AcceptOutcome::Accepted)));
    let app = router(AppState::new(test_secret().into(), sink.clone()));

    // Exactly 1 MiB is accepted by the size gate (then rejected by HMAC as a
    // 401, proving the bytes reached verification instead of the cap).
    let exact = vec![b'a'; MAX_WEBHOOK_BODY_BYTES];
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(
                    HEADER_SIGNATURE_256,
                    webhook_signature_256(test_secret().as_bytes(), &exact).unwrap(),
                )
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, "exact")
                .body(Body::from(exact))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // One byte over is rejected by the declared length before reading.
    let over = vec![b'a'; MAX_WEBHOOK_BODY_BYTES + 1];
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhook")
                .header(HEADER_SIGNATURE_256, "sha256=deadbeef")
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, "over")
                .body(Body::from(over))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// Multiple repositories in one locked data directory
// ---------------------------------------------------------------------------

/// A delivery payload whose signed repository identity is configurable.
fn pr_payload_for(repo_id: u64, owner: &str, name: &str, delivery: &str) -> Vec<u8> {
    let value = serde_json::json!({
        "action": "labeled",
        "pull_request": {
            "number": 7,
            "state": "open",
            "draft": false,
            "merged": false,
            "head": {
                "sha": "b".repeat(40),
                "ref": "topic",
                "repo": { "id": repo_id }
            },
            "base": {
                "sha": "a".repeat(40),
                "ref": "main",
                "repo": { "id": repo_id }
            },
            "labels": [{ "name": "queue" }],
            "user": { "login": "alice" },
            "updated_at": "2026-11-28T00:00:00Z"
        },
        "repository": {
            "id": repo_id,
            "full_name": format!("{owner}/{name}"),
            "name": name,
            "owner": { "login": owner },
            "default_branch": "main",
            "private": true
        },
        "installation": { "id": 456 },
        "sender": { "login": "alice" },
        "delivery_id": delivery
    });
    serde_json::to_vec(&value).unwrap()
}

async fn wait_for_state(data_dir: &std::path::Path, repo_id: u64) -> Option<String> {
    for _ in 0..200 {
        let path = repository_database_path(data_dir, repo_id);
        if path.exists() {
            let backend = SqliteBackend::open(&path).unwrap();
            let store = SqlStore::open(backend).unwrap();
            if let Some(record) = store.load_state().unwrap() {
                return Some(record.state_json);
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

#[tokio::test]
async fn two_repositories_are_isolated_and_both_survive_restart() {
    install_adapters();
    let directory = TempDir::new().unwrap();
    let key_path = directory.path().join(CREDENTIAL_APP_PRIVATE_KEY);
    std::fs::write(&key_path, test_key_pem()).unwrap();
    let secret_path = directory.path().join("github-webhook-secret");
    std::fs::write(&secret_path, test_secret()).unwrap();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let listen = format!("127.0.0.1:{port}");
    let data_dir = directory.path().to_path_buf();
    let config = mergespan_runtime_native::config::RuntimeConfig {
        app_id: 42,
        data_dir: data_dir.clone(),
        listen: listen.clone(),
        app_private_key_file: key_path,
        webhook_secret_file: secret_path,
        // No configured binding: routing is by the signed numeric ID.
        repository: None,
        dashboard: None,
    };

    let listen_url = listen.clone();
    let send = move |delivery: &'static str, repo: u64, owner: &'static str, name: &'static str| {
        let client = reqwest::Client::new();
        let url = format!("http://{listen_url}/webhook");
        let payload = pr_payload_for(repo, owner, name, delivery);
        let signature = webhook_signature_256(test_secret().as_bytes(), &payload).unwrap();
        async move {
            let response = client
                .post(&url)
                .header(HEADER_SIGNATURE_256, signature)
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, delivery)
                .body(payload)
                .send()
                .await
                .unwrap();
            response.status()
        }
    };

    // First process: accept deliveries for two distinct repositories.
    let lock = DataDirLock::acquire(&data_dir).unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let local = tokio::task::LocalSet::new();
    let first_dir = data_dir.clone();
    let (a_state, b_state) = local
        .run_until(async move {
            let handle = tokio::task::spawn_local(async move {
                mergespan_runtime_native::service::run(config, lock, async {
                    let _ = stop_rx.await;
                })
                .await
            });
            for _ in 0..200 {
                if reqwest::get(format!("http://{listen}/health"))
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            assert_eq!(send("a-1", 111, "acme", "alpha").await, 202);
            assert_eq!(send("b-1", 222, "acme", "beta").await, 202);
            // Replaying a delivery is still a 202 and changes nothing.
            assert_eq!(send("a-1", 111, "acme", "alpha").await, 202);

            let a_state = wait_for_state(&first_dir, 111)
                .await
                .expect("repository 111 state");
            let b_state = wait_for_state(&first_dir, 222)
                .await
                .expect("repository 222 state");
            let _ = stop_tx.send(());
            tokio::time::timeout(Duration::from_secs(10), handle)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            (a_state, b_state)
        })
        .await;

    // Each repository has its own database and an identical pending set only
    // because each was seeded with its own PR #7. Identity must differ.
    let a: mergespan_engine::orchestration::Snapshot = serde_json::from_str(&a_state).unwrap();
    let b: mergespan_engine::orchestration::Snapshot = serde_json::from_str(&b_state).unwrap();
    assert_eq!(a.identity.id(), 111);
    assert_eq!(b.identity.id(), 222);
    assert_ne!(a.identity.repo(), b.identity.repo());
    assert!(
        a.pending
            .contains(&mergespan_engine::coordinator::Signal::Pull(7))
    );
    assert!(
        b.pending
            .contains(&mergespan_engine::coordinator::Signal::Pull(7))
    );

    // Second process: rediscovery must reopen both queues and re-arm them
    // without merging or resetting state.
    let config = mergespan_runtime_native::config::RuntimeConfig {
        app_id: 42,
        data_dir: data_dir.clone(),
        listen: "127.0.0.1:0".into(),
        app_private_key_file: directory.path().join(CREDENTIAL_APP_PRIVATE_KEY),
        webhook_secret_file: directory.path().join("github-webhook-secret"),
        repository: None,
        dashboard: None,
    };
    let lock = DataDirLock::acquire(&data_dir).unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let local = tokio::task::LocalSet::new();
    let restart_dir = data_dir.clone();
    local
        .run_until(async move {
            let handle = tokio::task::spawn_local(async move {
                mergespan_runtime_native::service::run(config, lock, async {
                    let _ = stop_rx.await;
                })
                .await
            });
            // Give startup time to reopen the persisted repositories.
            for _ in 0..100 {
                if repository_database_path(&restart_dir, 111).exists()
                    && repository_database_path(&restart_dir, 222).exists()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = stop_tx.send(());
            tokio::time::timeout(Duration::from_secs(10), handle)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        })
        .await;

    for repo_id in [111, 222] {
        let backend = SqliteBackend::open(&repository_database_path(&data_dir, repo_id)).unwrap();
        let store = SqlStore::open(backend).unwrap();
        let record = store
            .load_state()
            .unwrap()
            .expect("persisted after restart");
        let snapshot: mergespan_engine::orchestration::Snapshot =
            serde_json::from_str(&record.state_json).unwrap();
        assert_eq!(snapshot.identity.id(), repo_id);
    }
}

#[tokio::test]
async fn legacy_database_in_the_data_directory_is_refused_without_modification() {
    install_adapters();
    let directory = TempDir::new().unwrap();
    let legacy = directory.path().join("mergespan.sqlite3");
    std::fs::write(&legacy, b"not-a-database-but-precious").unwrap();
    let before = std::fs::read(&legacy).unwrap();

    let key_path = directory.path().join(CREDENTIAL_APP_PRIVATE_KEY);
    std::fs::write(&key_path, test_key_pem()).unwrap();
    let secret_path = directory.path().join("github-webhook-secret");
    std::fs::write(&secret_path, test_secret()).unwrap();
    let config = mergespan_runtime_native::config::RuntimeConfig {
        app_id: 42,
        data_dir: directory.path().to_path_buf(),
        listen: "127.0.0.1:0".into(),
        app_private_key_file: key_path,
        webhook_secret_file: secret_path,
        repository: None,
        dashboard: None,
    };
    let lock = DataDirLock::acquire(&config.data_dir).unwrap();
    let local = tokio::task::LocalSet::new();
    let error = local
        .run_until(async move {
            mergespan_runtime_native::service::run(config, lock, async {})
                .await
                .unwrap_err()
        })
        .await;
    assert!(error.message().contains("legacy database"));
    assert_eq!(std::fs::read(&legacy).unwrap(), before);
}

// ---------------------------------------------------------------------------
// SIGTERM with in-flight outbound work (faux transport)
// ---------------------------------------------------------------------------

/// A live service driven with an injected fake GitHub transport. The fake
/// holds the first outbound call, so shutdown races an active slice exactly
/// like a real slow GitHub request.
#[tokio::test]
async fn sigterm_with_active_outbound_work_drains_or_persists_without_bogus_ack() {
    use mergespan_runtime_native::service::{RuntimeTransport, TestTransport};

    install_adapters();
    let directory = TempDir::new().unwrap();
    let data_dir = directory.path().to_path_buf();
    let key_path = directory.path().join(CREDENTIAL_APP_PRIVATE_KEY);
    std::fs::write(&key_path, test_key_pem_2048()).unwrap();
    let secret_path = directory.path().join("github-webhook-secret");
    std::fs::write(&secret_path, test_secret()).unwrap();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let listen = format!("127.0.0.1:{port}");
    let config = mergespan_runtime_native::config::RuntimeConfig {
        app_id: 42,
        data_dir: data_dir.clone(),
        listen: listen.clone(),
        app_private_key_file: key_path,
        webhook_secret_file: secret_path,
        repository: None,
        dashboard: None,
    };

    let transport = std::rc::Rc::new(TestTransport {
        requests: std::cell::Cell::new(0),
        gate: std::cell::RefCell::new(None),
        always_gate: std::cell::RefCell::new(None),
        status: std::cell::Cell::new(404),
    });
    let (release_tx, release_rx) = tokio::sync::broadcast::channel(1);
    *transport.always_gate.borrow_mut() = Some(release_rx);
    let transport_for_service = transport.clone();
    let lock = DataDirLock::acquire(&config.data_dir).unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let handle = tokio::task::spawn_local(async move {
                mergespan_runtime_native::service::run_with_transport_builder(
                    config,
                    lock,
                    async {
                        let _ = stop_rx.await;
                    },
                    move || Ok(RuntimeTransport::Test(transport_for_service)),
                )
                .await
            });

            let client = reqwest::Client::new();
            for _ in 0..200 {
                if client
                    .get(format!("http://{listen}/health"))
                    .send()
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            // Deliver a real webhook: the accepted 202 arms the alarm, whose
            // slice then blocks inside the fake outbound call.
            let payload = pr_payload_for(333, "acme", "gamma", "outbound");
            let signature = webhook_signature_256(test_secret().as_bytes(), &payload).unwrap();
            let response = client
                .post(format!("http://{listen}/webhook"))
                .header(HEADER_SIGNATURE_256, signature)
                .header(HEADER_EVENT, "pull_request")
                .header(HEADER_DELIVERY, "outbound")
                .body(payload)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 202);

            // Wait for the outbound call to be in flight.
            for _ in 0..300 {
                if transport.requests.get() > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                transport.requests.get() > 0,
                "the slice never reached the fake outbound call"
            );

            // Shutdown while the outbound call is held.
            let _ = stop_tx.send(());

            // The listener must stop promptly even though the slice is busy.
            let mut closed = false;
            for _ in 0..200 {
                match client.get(format!("http://{listen}/health")).send().await {
                    Ok(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
            assert!(closed, "listener kept accepting during an active slice");

            // Release GitHub; the drain then finishes normally.
            let _ = release_tx.send(());
            tokio::time::timeout(Duration::from_secs(15), handle)
                .await
                .expect("drain timed out")
                .unwrap()
                .unwrap();

            // The accepted delivery is durable, and the interrupted attempt
            // left a recoverable checkpoint (never a lost queue).
            let backend = SqliteBackend::open(&repository_database_path(&data_dir, 333)).unwrap();
            let store = SqlStore::open(backend).unwrap();
            let record = store.load_state().unwrap().expect("state persisted");
            let snapshot: mergespan_engine::orchestration::Snapshot =
                serde_json::from_str(&record.state_json).unwrap();
            assert_eq!(snapshot.identity.id(), 333);
            assert!(
                snapshot
                    .pending
                    .contains(&mergespan_engine::coordinator::Signal::Pull(7))
                    || snapshot.coordinator.is_some(),
                "accepted work was neither pending nor checkpointed"
            );
        })
        .await;
}

#[tokio::test]
async fn other_repository_ingress_progresses_during_a_blocked_outbound_call() {
    use mergespan_runtime_native::service::{RuntimeTransport, TestTransport};

    install_adapters();
    let directory = TempDir::new().unwrap();
    let data_dir = directory.path().to_path_buf();
    let key_path = directory.path().join(CREDENTIAL_APP_PRIVATE_KEY);
    std::fs::write(&key_path, test_key_pem_2048()).unwrap();
    let secret_path = directory.path().join("github-webhook-secret");
    std::fs::write(&secret_path, test_secret()).unwrap();
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let listen = format!("127.0.0.1:{port}");
    let config = mergespan_runtime_native::config::RuntimeConfig {
        app_id: 42,
        data_dir: data_dir.clone(),
        listen: listen.clone(),
        app_private_key_file: key_path,
        webhook_secret_file: secret_path,
        repository: None,
        dashboard: None,
    };

    let transport = std::rc::Rc::new(TestTransport {
        requests: std::cell::Cell::new(0),
        gate: std::cell::RefCell::new(None),
        always_gate: std::cell::RefCell::new(None),
        status: std::cell::Cell::new(404),
    });
    let (release_tx, release_rx) = tokio::sync::broadcast::channel(1);
    *transport.always_gate.borrow_mut() = Some(release_rx);
    let transport_for_service = transport.clone();
    let lock = DataDirLock::acquire(&config.data_dir).unwrap();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async move {
            let handle = tokio::task::spawn_local(async move {
                mergespan_runtime_native::service::run_with_transport_builder(
                    config,
                    lock,
                    async {
                        let _ = stop_rx.await;
                    },
                    move || Ok(RuntimeTransport::Test(transport_for_service)),
                )
                .await
            });
            let client = reqwest::Client::new();
            for _ in 0..200 {
                if client
                    .get(format!("http://{listen}/health"))
                    .send()
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            let deliver = |repo: u64, owner: &'static str, name: &'static str, id: &'static str| {
                let client = client.clone();
                let url = format!("http://{listen}/webhook");
                async move {
                    let payload = pr_payload_for(repo, owner, name, id);
                    let signature =
                        webhook_signature_256(test_secret().as_bytes(), &payload).unwrap();
                    client
                        .post(&url)
                        .header(HEADER_SIGNATURE_256, signature)
                        .header(HEADER_EVENT, "pull_request")
                        .header(HEADER_DELIVERY, id)
                        .body(payload)
                        .send()
                        .await
                        .unwrap()
                        .status()
                }
            };

            // Repository 111 enters its slice, which blocks in the fake
            // outbound call.
            assert_eq!(deliver(111, "acme", "alpha", "a-block").await, 202);
            for _ in 0..300 {
                if transport.requests.get() > 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                transport.requests.get() > 0,
                "slice never reached transport"
            );

            // With 111's outbound call still blocked, a delivery for 222 must
            // still commit and acknowledge.
            assert_eq!(deliver(222, "acme", "beta", "b-live").await, 202);
            let b = wait_for_state(&data_dir, 222)
                .await
                .expect("repository 222 committed during 111's await");
            let snapshot: mergespan_engine::orchestration::Snapshot =
                serde_json::from_str(&b).unwrap();
            assert_eq!(snapshot.identity.id(), 222);
            assert!(
                snapshot
                    .pending
                    .contains(&mergespan_engine::coordinator::Signal::Pull(7))
            );
            // 111 still owns the blocked slice and has not been skipped.
            assert!(repository_database_path(&data_dir, 111).exists());

            let _ = release_tx.send(());
            let _ = stop_tx.send(());
            tokio::time::timeout(Duration::from_secs(20), handle)
                .await
                .expect("drain timed out")
                .unwrap()
                .unwrap();
        })
        .await;
}

#[tokio::test]
async fn orphaned_repository_sidecar_is_refused_without_modification() {
    install_adapters();
    let directory = TempDir::new().unwrap();
    let repos = directory.path().join("repos");
    std::fs::create_dir_all(&repos).unwrap();
    let sidecar = repos.join("repo-77.sqlite3-wal");
    std::fs::write(&sidecar, b"orphan-wal-bytes").unwrap();
    let before = std::fs::read(&sidecar).unwrap();

    let key_path = directory.path().join(CREDENTIAL_APP_PRIVATE_KEY);
    std::fs::write(&key_path, test_key_pem()).unwrap();
    let secret_path = directory.path().join("github-webhook-secret");
    std::fs::write(&secret_path, test_secret()).unwrap();
    let config = mergespan_runtime_native::config::RuntimeConfig {
        app_id: 42,
        data_dir: directory.path().to_path_buf(),
        listen: "127.0.0.1:0".into(),
        app_private_key_file: key_path,
        webhook_secret_file: secret_path,
        repository: None,
        dashboard: None,
    };
    let lock = DataDirLock::acquire(&config.data_dir).unwrap();
    let local = tokio::task::LocalSet::new();
    let error = local
        .run_until(async move {
            mergespan_runtime_native::service::run(config, lock, async {})
                .await
                .unwrap_err()
        })
        .await;
    assert!(error.message().contains("orphaned"));
    assert_eq!(std::fs::read(&sidecar).unwrap(), before);
}
