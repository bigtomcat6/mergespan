//! Upgrade compatibility tests for frozen durable checkpoints.
//!
//! These tests read a checkpoint saved by an older deployment. They are
//! deliberately separate from restart/checkpoint smoke tests: a restart proves
//! that the current process reopens its own state, while this file proves that
//! a later release can still read the earlier storage format (or fails with an
//! explicit schema error instead of silently resetting).
//!
//! The fixture is historical data, not a generated golden file. Do not refresh
//! it when the coordinator changes. If a schema bump makes it unreadable, that
//! is the signal to add a documented migration or to require a backup/restore
//! step in `docs/versions-and-upgrades.md`.

use mergespan_core::CiMode;

use crate::coordinator::{Coordinator, Signal, StateError, SCHEMA_VERSION};
use crate::orchestration::Snapshot;

const FIXTURE: &str = include_str!("../tests/fixtures/upgrade/checkpoint-v1.json");
const CLOUDFLARE_MERGE_FIXTURE: &str =
    include_str!("../../../runtimes/cloudflare/tests/fixtures/upgrade/checkpoint-v1-merge.json");

#[test]
fn historical_v1_checkpoint_reads_and_preserves_pending_work() {
    let snapshot: Snapshot =
        serde_json::from_str(FIXTURE).expect("historical checkpoint fixture must parse");

    // The identity and queued signal are the observable facts a release
    // upgrade must preserve; otherwise a restart would silently forget work.
    assert_eq!(snapshot.identity.id(), 123);
    assert_eq!(snapshot.identity.repo(), "acme/demo");
    assert!(snapshot.pending.contains(&Signal::Pull(7)));
    assert!(!snapshot.dormant);
    assert_eq!(snapshot.dormant_reason, None);
    assert_eq!(snapshot.lifecycle_generation, 0);
    assert!(!snapshot.comment_probe);
    assert_eq!(
        snapshot.retention_deadline_ms, None,
        "a checkpoint from before retention has no pending deletion"
    );

    let state = snapshot
        .coordinator
        .expect("historical checkpoint must contain a coordinator");
    assert_eq!(state.schema, SCHEMA_VERSION);
    assert_eq!(state.repo, "acme/demo");
    assert_eq!(state.idle_rescans, 0);

    let coordinator = Coordinator::from_state(state.clone())
        .expect("the current release must read a v1 checkpoint");
    assert_eq!(coordinator.state(), &state);

    // A read that only succeeds by dropping fields would still be a
    // regression. Round-trip the decoded document and require a stable value.
    let encoded = coordinator
        .encode()
        .expect("decoded historical checkpoint must re-encode");
    let decoded = Coordinator::decode(&encoded).expect("re-encoded checkpoint must decode");
    assert_eq!(decoded.state(), coordinator.state());
}

#[test]
fn historical_checkpoints_without_ci_mode_default_to_pr_and_queue() {
    for fixture in [FIXTURE, CLOUDFLARE_MERGE_FIXTURE] {
        let snapshot: Snapshot =
            serde_json::from_str(fixture).expect("historical checkpoint fixture must parse");
        let state = snapshot
            .coordinator
            .expect("historical checkpoint must contain a coordinator");
        assert_eq!(state.config.ci_mode, CiMode::PrAndQueue);
        assert_eq!(state.core.config.ci_mode, CiMode::PrAndQueue);

        let coordinator =
            Coordinator::from_state(state).expect("the current release must read a v1 checkpoint");
        assert_eq!(coordinator.state().config.ci_mode, CiMode::PrAndQueue);
        assert_eq!(coordinator.state().core.config.ci_mode, CiMode::PrAndQueue);
    }
}

#[test]
fn future_schema_is_rejected_instead_of_being_treated_as_v1() {
    let mut document: serde_json::Value =
        serde_json::from_str(FIXTURE).expect("historical checkpoint fixture must parse");
    document["coordinator"]["schema"] = serde_json::json!(SCHEMA_VERSION + 1);
    let snapshot: Snapshot =
        serde_json::from_value(document).expect("fixture shape must remain a Snapshot");
    let state = snapshot
        .coordinator
        .expect("fixture must contain a coordinator");

    let error = Coordinator::from_state(state).expect_err("future schemas must fail closed");
    match error {
        StateError::Schema { found, expected } => {
            assert_eq!(found, SCHEMA_VERSION + 1);
            assert_eq!(expected, SCHEMA_VERSION);
        }
        other => panic!("expected StateError::Schema, got {other:?}"),
    }
}
