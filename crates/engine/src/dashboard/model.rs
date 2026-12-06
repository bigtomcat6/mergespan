// SPDX-License-Identifier: AGPL-3.0-only
//! Serializable dashboard view models (section 3 of the implementation spec).
//!
//! These types are the exact JSON contract shared with task B. They are
//! deliberately plain data: all permission and state semantics live in the
//! backend or the service layer.

use serde::{Deserialize, Serialize};

use mergespan_core::ConfigWarning;

use super::policy::Permission;

/// Repository queue status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Idle,
    Paused,
}

/// One row of the repository picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoSummary {
    pub owner: String,
    pub repo: String,
    pub base: String,
    pub status: Status,
    #[serde(with = "permission_serde")]
    pub permission: Permission,
}

impl Permission {
    /// Serialize a permission using the contract's lowercase names.
    pub fn to_json(self) -> &'static str {
        self.as_str()
    }
}

/// Serializer adapter so `Permission` appears as `"read"` / `"write"` /
/// `"admin"` rather than an externally tagged enum.
mod permission_serde {
    use super::*;

    pub fn serialize<S>(value: &Permission, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(value.as_str())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Permission, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Permission::from_json(&value).ok_or_else(|| serde::de::Error::custom("invalid permission"))
    }
}

impl Permission {
    /// Parse a permission from its JSON representation.
    pub fn from_json(value: &str) -> Option<Self> {
        match value {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }
}

/// The pause payload inside [`StateView`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PausedView {
    pub reason: String,
    pub pr: Option<u64>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<ExpectedActual>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual: Option<ExpectedActual>,
}

/// Independent manual hold shown alongside the safety pause.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualHoldView {
    pub reason: String,
    pub actor: String,
    pub at_ms: u64,
}

/// Expected/actual parent and tree pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedActual {
    pub parent: String,
    pub tree: String,
}

/// The active candidate inside [`StateView`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveView {
    pub pr: u64,
    pub title: String,
    pub author: String,
    pub urgent: bool,
    pub generation: u64,
    pub phase: String,
    pub validation_started_at_ms: Option<u64>,
    pub timeout_minutes: u64,
    pub branch: String,
    pub a: Option<String>,
    pub b: String,
    pub c: Option<String>,
    pub checks: Vec<CheckView>,
}

/// One required check inside [`ActiveView`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckView {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub started_at_ms: Option<u64>,
    pub completed_at_ms: Option<u64>,
    pub details_url: Option<String>,
}

/// One queued pull request inside [`StateView`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub position: u64,
    pub pr: u64,
    pub title: String,
    pub author: String,
    pub urgent: bool,
    pub interrupted: bool,
    pub enqueued_at_ms: u64,
}

/// The full state view returned by `GET /api/v1/repos/{o}/{r}/state`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateView {
    pub status: Status,
    #[serde(with = "permission_serde")]
    pub permission: Permission,
    pub last_reconcile_at_ms: Option<u64>,
    pub next_reconcile_at_ms: Option<u64>,
    pub paused: Option<PausedView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual_pause: Option<ManualHoldView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze: Option<ManualHoldView>,
    pub active: Option<ActiveView>,
    pub queue: Vec<QueueEntry>,
    /// Open labelled pull requests observed as ineligible. Read-model only;
    /// never a membership source and never an inventory of the base branch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked: Vec<BlockedEntry>,
    /// Why the repository is sleeping. Omitted while awake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dormant_reason: Option<String>,
}

/// One observed but ineligible open pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedEntry {
    pub pr: u64,
    pub title: String,
    pub author: String,
    pub reasons: Vec<String>,
    pub observed_at_ms: Option<u64>,
}

impl StateView {
    /// The empty idle view used when an installed repository has no snapshot.
    pub fn idle(permission: Permission) -> Self {
        Self {
            status: Status::Idle,
            permission,
            last_reconcile_at_ms: None,
            next_reconcile_at_ms: None,
            paused: None,
            manual_pause: None,
            freeze: None,
            active: None,
            queue: Vec::new(),
            blocked: Vec::new(),
            dormant_reason: None,
        }
    }
}

/// Event kind discriminant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Enqueued,
    Urgent,
    CandidateCreated,
    CandidateRebuilt,
    Interrupted,
    ChecksPassed,
    Verified,
    Merged,
    Dequeued,
    Paused,
    Resumed,
    ReconcileRequested,
    /// P1 comment/command intent. Read-only here; producing it belongs to the
    /// write-side event owner.
    CommandRequested,
    /// P1 optional manual pause/resume controls.
    ManualPaused,
    ManualResumed,
    /// P1 optional freeze controls.
    Frozen,
    Unfrozen,
    /// The queue followed a verified repository rename. Read-only here; the
    /// durable event owner records it.
    RepositoryRenamed,
}

impl EventKind {
    /// Stable lowercase name used by the event query and JSON contract.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Enqueued => "enqueued",
            Self::Urgent => "urgent",
            Self::CandidateCreated => "candidate_created",
            Self::CandidateRebuilt => "candidate_rebuilt",
            Self::Interrupted => "interrupted",
            Self::ChecksPassed => "checks_passed",
            Self::Verified => "verified",
            Self::Merged => "merged",
            Self::Dequeued => "dequeued",
            Self::Paused => "paused",
            Self::Resumed => "resumed",
            Self::ReconcileRequested => "reconcile_requested",
            Self::CommandRequested => "command_requested",
            Self::ManualPaused => "manual_paused",
            Self::ManualResumed => "manual_resumed",
            Self::Frozen => "frozen",
            Self::Unfrozen => "unfrozen",
            Self::RepositoryRenamed => "repository_renamed",
        }
    }

    /// Parse a kind name from a query filter.
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "enqueued" => Self::Enqueued,
            "urgent" => Self::Urgent,
            "candidate_created" => Self::CandidateCreated,
            "candidate_rebuilt" => Self::CandidateRebuilt,
            "interrupted" => Self::Interrupted,
            "checks_passed" => Self::ChecksPassed,
            "verified" => Self::Verified,
            "merged" => Self::Merged,
            "dequeued" => Self::Dequeued,
            "paused" => Self::Paused,
            "resumed" => Self::Resumed,
            "reconcile_requested" => Self::ReconcileRequested,
            "command_requested" => Self::CommandRequested,
            "manual_paused" => Self::ManualPaused,
            "manual_resumed" => Self::ManualResumed,
            "frozen" => Self::Frozen,
            "unfrozen" => Self::Unfrozen,
            "repository_renamed" => Self::RepositoryRenamed,
            _ => return None,
        })
    }
}

/// Provenance of an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    System,
    Label,
    Panel,
    /// P1 comment command provenance.
    Comment,
}

/// The four SHAs associated with an event. Absent values are omitted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventShas {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub b: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub s: Option<String>,
}

/// One event row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventView {
    pub id: String,
    pub at_ms: u64,
    pub kind: EventKind,
    pub pr: Option<u64>,
    pub generation: Option<u64>,
    pub source: EventSource,
    pub actor: Option<String>,
    pub request_id: Option<String>,
    pub shas: EventShas,
    #[serde(default)]
    pub detail: serde_json::Value,
    /// Cached PR title. Additive to §3; omitted when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Cached PR author. Additive to §3; omitted when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Server-derived result label, when stored evidence provides one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

/// One webhook delivery row in the diagnostics view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryView {
    pub at_ms: u64,
    pub delivery_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    pub action: Option<String>,
    pub result: String,
}

/// One pending outbox row in the diagnostics view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxView {
    pub kind: String,
    pub pr: Option<u64>,
    pub attempts: u32,
    pub available_at_ms: u64,
    pub last_error: Option<String>,
}

/// Reconciliation counters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileView {
    pub last_at_ms: Option<u64>,
    pub last_result: Option<String>,
    pub next_at_ms: Option<u64>,
}

/// Snapshot counters.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotView {
    pub generation: u64,
    pub pending_cleanup: u64,
}

/// The diagnostics view returned by `GET .../diagnostics`.
///
/// `version` and `commit` are the running build's identity, filled by the
/// service from compile-time metadata so an uninitialized repository reports
/// them too.
///
/// `ignored_fields` lists any top-level settings from `.github/mergespan.toml`
/// that were ignored (for example unknown keys or typos). Each entry contains
/// the key name and an optional suggestion for a close known key. They do not
/// change queue policy; they are evidence only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticsView {
    pub deliveries: Vec<DeliveryView>,
    pub outbox: Vec<OutboxView>,
    pub reconcile: ReconcileView,
    pub snapshot: SnapshotView,
    /// Current queue state. Empty on older backend responses.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub commit: String,
    /// Confirmed repository-default drift from the backend. Omitted when
    /// absent or on old payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch_drift: Option<serde_json::Value>,
    /// Why the repository is sleeping. Omitted while awake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dormant_reason: Option<String>,
    /// Approximate write rows by hour. Omitted on old payloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_budget: Option<serde_json::Value>,
    /// Ignored top-level configuration settings with optional suggestions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_fields: Vec<ConfigWarning>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_json_round_trip() {
        let value = serde_json::to_string(&Permission::Admin).unwrap();
        assert_eq!(value, "\"admin\"");
        let parsed: Permission = serde_json::from_str(&value).unwrap();
        assert_eq!(parsed, Permission::Admin);
    }

    #[test]
    fn state_view_permission_uses_string_form() {
        let view = StateView::idle(Permission::Write);
        let value = serde_json::to_value(&view).unwrap();
        assert_eq!(value["permission"], "write");
        assert_eq!(value["status"], "idle");
        assert!(value["active"].is_null());
    }

    #[test]
    fn diagnostics_view_accepts_backend_payload_without_build_identity() {
        let mut value = serde_json::to_value(DiagnosticsView::default()).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("version");
        object.remove("commit");
        let parsed: DiagnosticsView = serde_json::from_value(value).unwrap();
        assert!(parsed.version.is_empty());
        assert!(parsed.commit.is_empty());
    }

    #[test]
    fn dormant_reason_is_optional_in_state_and_diagnostics_payloads() {
        let idle = StateView::idle(Permission::Write);
        assert!(idle.dormant_reason.is_none());
        assert!(!serde_json::to_string(&idle).unwrap().contains("dormant"));

        let mut value = serde_json::to_value(&idle).unwrap();
        value["dormant_reason"] = serde_json::json!("removed");
        let parsed: StateView = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.dormant_reason.as_deref(), Some("removed"));

        let mut value = serde_json::to_value(DiagnosticsView::default()).unwrap();
        value["dormant_reason"] = serde_json::json!("not_installed");
        let parsed: DiagnosticsView = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.dormant_reason.as_deref(), Some("not_installed"));
    }

    #[test]
    fn diagnostics_ignored_fields_are_optional_and_keep_suggestions() {
        let mut view = DiagnosticsView::default();
        assert!(!serde_json::to_string(&view)
            .unwrap()
            .contains("ignored_fields"));
        view.ignored_fields = vec![ConfigWarning {
            field: "requird_checks".into(),
            suggestion: Some("required_checks".into()),
        }];
        let value = serde_json::to_value(&view).unwrap();
        assert_eq!(value["ignored_fields"][0]["field"], "requird_checks");
        assert_eq!(value["ignored_fields"][0]["suggestion"], "required_checks");
        let parsed: DiagnosticsView = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, view);
    }

    #[test]
    fn event_kind_parse_accepts_contract_names() {
        assert_eq!(
            EventKind::parse("candidate_created"),
            Some(EventKind::CandidateCreated)
        );
        assert_eq!(
            EventKind::parse("repository_renamed"),
            Some(EventKind::RepositoryRenamed)
        );
        assert_eq!(EventKind::parse("nope"), None);
    }

    #[test]
    fn event_view_decodes_a_repository_renamed_row() {
        let value = serde_json::json!({
            "id": "1",
            "at_ms": 1_700_000_000_000u64,
            "kind": "repository_renamed",
            "pr": null,
            "generation": null,
            "source": "system",
            "actor": null,
            "request_id": null,
            "shas": {},
            "detail": {"type": "repository_renamed", "from": "acme/old", "to": "acme/new"}
        });
        let event: EventView = serde_json::from_value(value).unwrap();
        assert_eq!(event.kind, EventKind::RepositoryRenamed);
        assert_eq!(event.detail["from"], "acme/old");
        assert_eq!(
            serde_json::to_value(&event).unwrap()["kind"],
            "repository_renamed"
        );
    }
}
