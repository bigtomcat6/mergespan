//! Backwards compatibility for the frozen v1 Worker checkpoint used by the
//! Cloudflare smoke. The JSON predates `ci_mode`, so the missing field must
//! still default to `pr_and_queue` when the current engine reads it.

use mergespan_core::CiMode;
use mergespan_engine::coordinator::Coordinator;
use mergespan_engine::orchestration::Snapshot;

const FIXTURE: &str = include_str!("fixtures/upgrade/checkpoint-v1-merge.json");

#[test]
fn frozen_v1_merge_checkpoint_reads_with_the_default_ci_mode() {
    let snapshot: Snapshot =
        serde_json::from_str(FIXTURE).expect("historical Worker checkpoint must parse");
    let state = snapshot
        .coordinator
        .expect("historical Worker checkpoint must contain a coordinator");
    assert_eq!(state.schema, 1);
    assert_eq!(state.config.ci_mode, CiMode::PrAndQueue);
    assert_eq!(state.core.config.ci_mode, CiMode::PrAndQueue);

    let coordinator =
        Coordinator::from_state(state).expect("current engine must read the frozen v1 checkpoint");
    assert_eq!(coordinator.state().config.ci_mode, CiMode::PrAndQueue);
}
