//! Events accepted by the pure reducer.
//!
//! Events carry authoritative observations, never raw webhook payloads. The
//! runtime verifies and deduplicates webhook deliveries, then performs the
//! GitHub reads needed to produce these snapshots. `seq` values are
//! runtime-assigned and must be persisted across restarts; the reducer drops
//! non-increasing observations. Duplicate command settlements are harmless
//! because settled command ids are forgotten.

use serde::{Deserialize, Serialize};

use crate::command::CommandSettlement;
use crate::events::ObservationActor;
use crate::model::{ChecksObservation, MergeReadinessObservation, PullRequestObservation};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// Authoritative PR snapshot.
    PullRequestObserved(PullRequestObservation),
    /// Authoritative PR snapshot plus who caused the delivery. Used when the
    /// runtime can attribute a label change to a verified webhook sender; the
    /// reducer otherwise treats it exactly like [`Event::PullRequestObserved`].
    PullRequestObservedFrom(PullRequestObservation, ObservationActor),
    /// Authoritative check snapshot for a candidate generation.
    ChecksObserved(ChecksObservation),
    /// Response to a `VerifyMergeReadiness` read.
    MergeReadinessObserved(MergeReadinessObservation),
    /// Durable command acknowledgement.
    CommandSettled(CommandSettlement),
    /// Runtime alarm/timer tick.
    Timer { now_ms: u64 },
    /// Operator action after a paused queue has been investigated.
    ResumeQueue,
}
