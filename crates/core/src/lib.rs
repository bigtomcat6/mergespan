//! MergeSpan v0.1 core.
//!
//! This crate is a pure, deterministic queue state machine. It has no network,
//! filesystem, clock or async-runtime dependency and compiles for both native
//! tests and `wasm32-unknown-unknown`.
//!
//! Input is always an authoritative observation from the runtime, never a raw
//! webhook. Output is the next [`state::State`] plus the durable
//! [`command::Command`]s that the runtime must execute through its outbox.

#![forbid(unsafe_code)]

pub mod command;
pub mod config;
pub mod event;
pub mod events;
pub mod machine;
pub mod model;
pub mod state;
pub mod status;

pub use command::{
    Action, CheckState, Command, CommandOutcome, CommandSettlement, FailureKind, WorkflowOverlap,
    WorkflowPermissionEvidence,
};
pub use config::{CiMode, Config, ConfigError, ConfigWarning};
pub use event::{Event, ManualControl};
pub use events::{
    DequeueReason, EventDetail, EventKind, EventShas, EventSource, MergeExpectation,
    ObservationActor, QueueEvent, RebuildReason,
};
pub use machine::{SQUASH_REFUSAL_PREFIX, Transition, reduce};
pub use model::{
    BaseCheckFailure, CHECK_NAME, CheckConclusion, CheckObservation, CheckSource, CheckStatus,
    ChecksObservation, CommandId, Generation, HeadActor, MergeReadinessObservation, PrNumber,
    PrState, PullRequestObservation, Seq, Sha, candidate_branch, candidate_branch_pr,
    candidate_sibling_branch, is_candidate_branch,
};
pub use state::{
    ActiveCandidate, CandidatePhase, CleanupRef, MAX_MANUAL_REASON_CHARS, ManualHold, PauseReason,
    PublishedCheck, QueuePause, QueuedPullRequest, State, TrackedPullRequest,
};
pub use status::{
    RemovalEvidence, STATUS_MARKER_PREFIX, STATUS_MARKER_SUFFIX, StatusEvidence, StatusFailure,
    StatusMarker, StatusReason, StatusSnapshot, StatusState, parse_status_marker,
};
