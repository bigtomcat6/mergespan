//! Verified webhook delivery -> internal Durable Object hint.
//!
//! This module is deliberately free of Workers types so the wire shape and the
//! routing decision can be tested natively. The Worker verifies the GitHub HMAC
//! before constructing a hint, and the Durable Object re-checks every field it
//! uses; nothing here is authoritative state.
//!
//! The envelope is a fixed, versionless v0.1 contract. It intentionally
//! contains only identifiers and routing metadata: no raw webhook body,
//! signature, secret, token, arbitrary header, or URL chosen by the sender.
//! Label activity carries the signed sender login for event attribution only.

use mergespan_core::config::DEFAULT_BASE;
use mergespan_github::model::GITHUB_ACTIONS_APP_ID;
use mergespan_github::webhook::{verify_and_parse_webhook, Webhook, WebhookPayload};
use serde::{Deserialize, Serialize};
use std::hint::black_box;

use crate::coordinator::Signal;
use crate::internal::InternalSigner;

/// Hard cap on Durable Object calls made for one installation removal. The
/// bound keeps a hostile or huge installation from turning one webhook into an
/// unbounded fan-out; the delivered hints carry `truncated: true`.
pub const MAX_INSTALLATION_FANOUT: usize = 100;

/// Serialized internal hint posted to the repository Durable Object.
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
    /// Advisory repository default branch from the verified delivery, when
    /// present and valid. It only decides which branch push wakes a
    /// reconciliation; every queue decision still reads REST.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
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
        /// Verified sender login, retained only for `labeled`/`unlabeled`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender_login: Option<String>,
    },
    /// Label activity with the exact top-level label from the verified body.
    PullRequestLabel {
        number: u64,
        head_sha: String,
        changed_label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sender_login: Option<String>,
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
    /// Parsed issue-comment command. No raw body or unknown text is carried.
    IssueComment {
        number: u64,
        comment_id: u64,
        user_login: String,
        user_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mention: Option<String>,
        command: String,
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
    /// One repository left the installation. The envelope's repository and
    /// installation IDs decide whether the removal matches the stored binding.
    Removal {
        /// More repositories were named than the ingress fan-out bound; only
        /// the first [`MAX_INSTALLATION_FANOUT`] were routed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
}

impl HintEnvelope {
    /// Enrich a hint with the top-level `label.name` from the same bytes that
    /// passed webhook verification. Never call this on unverified bytes.
    /// Old or incomplete payloads keep their original, unattributed shape.
    pub fn with_verified_label(mut self, verified_body: &[u8]) -> Self {
        #[derive(Deserialize)]
        struct Payload {
            label: Label,
        }
        #[derive(Deserialize)]
        struct Label {
            name: String,
        }
        if self.event == "pull_request"
            && matches!(self.action.as_deref(), Some("labeled" | "unlabeled"))
        {
            if let HintData::PullRequest {
                number,
                head_sha,
                sender_login,
                ..
            } = &self.data
            {
                if let Ok(payload) = serde_json::from_slice::<Payload>(verified_body) {
                    if !payload.label.name.trim().is_empty() {
                        self.data = HintData::PullRequestLabel {
                            number: *number,
                            head_sha: head_sha.clone(),
                            changed_label: payload.label.name,
                            sender_login: sender_login.clone(),
                        };
                    }
                }
            }
        }
        self
    }

    /// Convert a verified delivery into the small internal hint.
    ///
    /// Consumes the parsed webhook so its strings move into the envelope instead
    /// of being cloned. Returns `None` for ping deliveries and for any non-ping
    /// delivery that lacks the signed repository or installation context the DO
    /// needs.
    pub fn from_webhook(webhook: Webhook) -> Option<Self> {
        let mut hints = Self::from_webhook_all(webhook);
        if hints.len() == 1 {
            hints.pop()
        } else {
            None
        }
    }

    /// Expand one verified delivery into one hint per repository. Ordinary
    /// events always produce exactly one hint; an installation removal
    /// produces one per explicit repository in the signed payload and none
    /// when the payload listed no repositories.
    pub fn from_webhook_all(webhook: Webhook) -> Vec<Self> {
        if matches!(
            &webhook.payload,
            WebhookPayload::Installation(_) | WebhookPayload::InstallationRepositories(_)
        ) {
            let Some(installation_id) = webhook.installation_id else {
                return Vec::new();
            };
            let truncated = webhook.removals.len() > MAX_INSTALLATION_FANOUT;
            return webhook
                .removals
                .into_iter()
                .take(MAX_INSTALLATION_FANOUT)
                .map(|repository| Self {
                    // The same delivery legitimately fans out. A per-repository
                    // suffix keeps the DO receipt idempotent per object.
                    delivery_id: format!("{}:{}", webhook.delivery_id, repository.id),
                    event: webhook.event.as_str().to_owned(),
                    action: webhook.action.clone(),
                    repository_id: repository.id,
                    repository_owner: repository.owner,
                    repository_name: repository.name,
                    installation_id,
                    default_branch: None,
                    data: HintData::Removal { truncated },
                })
                .collect();
        }
        let Some(repository) = webhook.repository.clone() else {
            return Vec::new();
        };
        let Some(installation_id) = webhook.installation_id else {
            return Vec::new();
        };
        // The sender is useful only for label activity. It is still a hint:
        // the actor is attributed to the next authoritative pull-request read,
        // never used for a decision.
        let sender_login = if matches!(webhook.action.as_deref(), Some("labeled" | "unlabeled")) {
            webhook.sender_login
        } else {
            None
        };

        // Only a branch push needs the default branch to decide whether it is
        // a base-branch wake. Tags, candidate/topic branches and queue events
        // never route from this advisory value.
        let default_branch = if matches!(webhook.payload, WebhookPayload::Push(_)) {
            repository.default_branch.clone()
        } else {
            None
        };

        let data = match webhook.payload {
            WebhookPayload::Ping(_) => return Vec::new(),
            WebhookPayload::PullRequest(hint) => HintData::PullRequest {
                number: hint.number,
                state: hint.state,
                draft: hint.draft,
                merged: hint.merged,
                head_sha: hint.head_sha,
                head_ref: hint.head_ref,
                base_sha: hint.base_sha,
                base_ref: hint.base_ref,
                head_repo_id: hint.head_repo_id,
                base_repo_id: hint.base_repo_id,
                labels: hint.labels,
                sender_login,
            },
            WebhookPayload::Push(hint) => HintData::Push {
                ref_name: hint.ref_name,
                before: hint.before,
                after: hint.after,
                created: hint.created,
                deleted: hint.deleted,
                forced: hint.forced,
                head_commit_id: hint.head_commit_id,
            },
            WebhookPayload::CheckRun(hint) => HintData::CheckRun {
                id: hint.id,
                name: hint.name,
                head_sha: hint.head_sha,
                status: hint.status.as_str().to_owned(),
                conclusion: hint.conclusion.map(|value| value.as_str().to_owned()),
                external_id: hint.external_id,
                app_id: hint.app_id,
                check_suite_id: hint.check_suite_id,
                pull_request_numbers: hint.pull_request_numbers,
            },
            WebhookPayload::CheckSuite(hint) => HintData::CheckSuite {
                id: hint.id,
                head_sha: hint.head_sha,
                head_branch: hint.head_branch,
                status: hint.status.as_str().to_owned(),
                conclusion: hint.conclusion.map(|value| value.as_str().to_owned()),
                app_id: hint.app_id,
                pull_request_numbers: hint.pull_request_numbers,
            },
            WebhookPayload::IssueComment(hint) => {
                let bot = hint
                    .user_type
                    .as_deref()
                    .is_some_and(|kind| kind.eq_ignore_ascii_case("bot"))
                    || hint.user_login.to_ascii_lowercase().ends_with("[bot]");
                HintData::IssueComment {
                    number: hint.number,
                    comment_id: hint.comment_id,
                    user_login: hint.user_login,
                    user_id: hint.user_id,
                    // The compact hint carries only the parsed mention and
                    // command. Non-PR/bot deliveries keep no routable mention.
                    mention: if hint.is_pull_request && !bot {
                        hint.mention
                    } else {
                        None
                    },
                    command: hint.command,
                }
            }
            WebhookPayload::WorkflowRun(hint) => HintData::WorkflowRun {
                id: hint.id,
                name: hint.name,
                head_sha: hint.head_sha,
                head_branch: hint.head_branch,
                event: hint.event,
                status: hint.status.map(|value| value.as_str().to_owned()),
                conclusion: hint.conclusion.map(|value| value.as_str().to_owned()),
                workflow_id: hint.workflow_id,
                run_attempt: hint.run_attempt,
                run_number: hint.run_number,
            },
            // Handled before this match; keeping the arms makes a future
            // payload addition fail to compile instead of silently dropping.
            WebhookPayload::Installation(_) | WebhookPayload::InstallationRepositories(_) => {
                return Vec::new()
            }
        };

        vec![Self {
            delivery_id: webhook.delivery_id,
            event: webhook.event.as_str().to_owned(),
            action: webhook.action,
            repository_id: repository.id,
            repository_owner: repository.owner,
            repository_name: repository.name,
            installation_id,
            default_branch,
            data,
        }]
    }
}

/// A branch name is trusted for routing only when it is a plausible ref path.
///
/// The webhook parser already validates `repository.default_branch`, but an
/// internal hint may have been written by an older ingress. An invalid value
/// disables the advisory match instead of becoming a routing decision.
fn advisory_default_branch(branch: Option<&str>) -> Option<&str> {
    branch.filter(|branch| {
        !branch.is_empty()
            && branch.len() <= 255
            && !branch.starts_with('/')
            && !branch.ends_with('/')
            && !branch.contains("//")
            && !branch.contains(['\0', '\n', '\r'])
            && branch
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..")
    })
}

impl Signal {
    /// Classify a verified hint. This is the single source of truth shared by
    /// the Worker (to skip deliveries the DO would ignore) and the Durable
    /// Object (to decide what to persist).
    ///
    /// The payload's labels, heads, and draft flags are deliberately absent:
    /// the coordinator must read current state.
    pub fn from_hint(hint: &HintEnvelope) -> Option<Self> {
        match &hint.data {
            HintData::PullRequest { number, .. } | HintData::PullRequestLabel { number, .. }
                if *number != 0 =>
            {
                Some(Self::Pull(*number))
            }
            HintData::Push { ref_name, .. }
                if ref_name.strip_prefix("refs/heads/")
                    == Some(
                        advisory_default_branch(hint.default_branch.as_deref())
                            .unwrap_or(DEFAULT_BASE),
                    ) =>
            {
                Some(Self::Reconcile)
            }
            HintData::CheckRun {
                head_sha,
                app_id: Some(GITHUB_ACTIONS_APP_ID),
                ..
            }
            | HintData::CheckSuite {
                head_sha,
                app_id: Some(GITHUB_ACTIONS_APP_ID),
                ..
            }
            | HintData::WorkflowRun { head_sha, .. } => Some(Self::Checks(head_sha.clone())),
            HintData::Removal { .. } => Some(Self::Removal {
                installation: hint.installation_id,
            }),
            HintData::IssueComment {
                number,
                comment_id,
                user_login,
                user_id,
                mention,
                command,
            } if hint.action.as_deref() == Some("created")
                && *number != 0
                && *comment_id != 0
                && *user_id != 0
                && !user_login.is_empty()
                && mention.as_deref().is_some_and(|slug| !slug.is_empty())
                && command != "invalid" =>
            {
                Some(Self::Comment(crate::coordinator::CommentCommand {
                    comment_id: *comment_id,
                    number: *number,
                    login: user_login.clone(),
                    user_id: *user_id,
                    mention: mention.clone().unwrap_or_default(),
                    command: command.clone(),
                }))
            }
            _ => None,
        }
    }
}

/// Startup warmup for the synchronous webhook pipeline.
///
/// The first request on a new isolate otherwise pays the cost of lazily
/// compiling the HMAC, JSON parser, hint builder, and serializer. That cost is
/// visible in `wrangler tail` as a first-delivery CPU outlier even though the
/// startup CPU budget is reported separately. Running one tiny signed delivery
/// per modeled event at module start moves that compilation into startup CPU,
/// which is bounded independently from the per-request CPU budget.
///
/// The payloads are fixed constants with a fixed non-secret key. No binding,
/// secret, network call, storage, or logging is involved.
pub fn warm_webhook_path() -> bool {
    let mut ok = warm_one("push", WARM_PUSH, WARM_PUSH_SIGNATURE);
    ok &= warm_one(
        "pull_request",
        WARM_PULL_REQUEST,
        WARM_PULL_REQUEST_SIGNATURE,
    );
    ok &= warm_one("check_run", WARM_CHECK_RUN, WARM_CHECK_RUN_SIGNATURE);
    ok &= warm_one("check_suite", WARM_CHECK_SUITE, WARM_CHECK_SUITE_SIGNATURE);
    ok &= warm_one(
        "workflow_run",
        WARM_WORKFLOW_RUN,
        WARM_WORKFLOW_RUN_SIGNATURE,
    );
    ok &= warm_one(
        "issue_comment",
        WARM_ISSUE_COMMENT,
        WARM_ISSUE_COMMENT_SIGNATURE,
    );
    // The internal hint signer is used only on the notify path.
    if let Some(signer) = InternalSigner::for_webhook_secret("warmup-not-a-secret") {
        black_box(signer.sign("POST", "/warmup", 0, b"{}"));
    } else {
        ok = false;
    }
    ok
}

fn warm_one(event: &str, body: &str, signature: &str) -> bool {
    let Ok(webhook) = verify_and_parse_webhook(
        WARM_SECRET,
        event,
        "warmup-delivery",
        signature,
        body.as_bytes(),
    ) else {
        return false;
    };
    let Some(hint) = HintEnvelope::from_webhook(webhook) else {
        return false;
    };
    black_box(Signal::from_hint(&hint));
    let Ok(json) = serde_json::to_string(&hint) else {
        return false;
    };
    black_box(json.len());
    true
}

const WARM_SECRET: &[u8] = b"warmup-not-a-secret";

const WARM_PUSH_SIGNATURE: &str =
    "sha256=97a65e816f033cb3a143dea7fd24fa6d1cefbe7912bb0785fbca7ebdf80ca75b";
const WARM_PULL_REQUEST_SIGNATURE: &str =
    "sha256=a19b4631a5fd347700974c0f03e70c8d623e1769716ee160e35c87c8d3d33683";
const WARM_CHECK_RUN_SIGNATURE: &str =
    "sha256=9cf4bfe373a1d64970ffaa62382f5773c2b9ae1d2912d2009d3a698c3ec3b549";
const WARM_CHECK_SUITE_SIGNATURE: &str =
    "sha256=56bc05a22f224dd881b19af7d359fb21a92e632ce43e437fad1c1a2de8ea9166";
const WARM_WORKFLOW_RUN_SIGNATURE: &str =
    "sha256=5c47143f92ff32385a89a39b82534aa130ed634368ecc53291fe272f5ea420ce";
const WARM_ISSUE_COMMENT_SIGNATURE: &str =
    "sha256=73fb032618fa4a5552d55bd91349d403067b7b746dcca5bbe0110511530e2e1b";

const WARM_PUSH: &str = r#"{"ref":"refs/heads/main","before":"0000000000000000000000000000000000000000","after":"1111111111111111111111111111111111111111","head_commit":{"id":"1111111111111111111111111111111111111111"},"repository":{"id":1,"full_name":"warmup/repo","name":"repo","owner":{"login":"warmup"},"default_branch":"main","private":true},"installation":{"id":1},"sender":{"login":"warmup"}}"#;

const WARM_PULL_REQUEST: &str = r#"{"action":"labeled","number":1,"pull_request":{"number":1,"state":"open","draft":false,"merged":false,"head":{"sha":"1111111111111111111111111111111111111111","ref":"warmup","repo":{"id":1}},"base":{"sha":"0000000000000000000000000000000000000000","ref":"main","repo":{"id":1}},"labels":[{"name":"warmup"}]},"repository":{"id":1,"full_name":"warmup/repo","name":"repo","owner":{"login":"warmup"},"default_branch":"main","private":true},"installation":{"id":1},"sender":{"login":"warmup"}}"#;

const WARM_CHECK_RUN: &str = r#"{"action":"completed","check_run":{"id":1,"name":"warmup","head_sha":"1111111111111111111111111111111111111111","status":"completed","conclusion":"success","app":{"id":15368,"slug":"github-actions"},"check_suite":{"id":1},"pull_requests":[{"number":1}]},"repository":{"id":1,"full_name":"warmup/repo","name":"repo","owner":{"login":"warmup"},"default_branch":"main","private":true},"installation":{"id":1},"sender":{"login":"warmup"}}"#;

const WARM_CHECK_SUITE: &str = r#"{"action":"completed","check_suite":{"id":1,"head_sha":"1111111111111111111111111111111111111111","head_branch":"warmup","status":"completed","conclusion":"success","app":{"id":15368,"slug":"github-actions"},"pull_requests":[{"number":1}]},"repository":{"id":1,"full_name":"warmup/repo","name":"repo","owner":{"login":"warmup"},"default_branch":"main","private":true},"installation":{"id":1},"sender":{"login":"warmup"}}"#;

const WARM_ISSUE_COMMENT: &str = r#"{"action":"created","issue":{"number":1,"pull_request":{}},"comment":{"id":1,"body":"@warmup help","user":{"login":"warmup","id":1,"type":"User"}},"repository":{"id":1,"full_name":"warmup/repo","name":"repo","owner":{"login":"warmup"},"default_branch":"main","private":true},"installation":{"id":1},"sender":{"login":"warmup"}}"#;

const WARM_WORKFLOW_RUN: &str = r#"{"action":"completed","workflow_run":{"id":1,"name":"warmup","head_sha":"1111111111111111111111111111111111111111","head_branch":"warmup","event":"push","status":"completed","conclusion":"success","workflow_id":1,"run_attempt":1,"run_number":1,"path":".github/workflows/warmup.yml"},"repository":{"id":1,"full_name":"warmup/repo","name":"repo","owner":{"login":"warmup"},"default_branch":"main","private":true},"installation":{"id":1},"sender":{"login":"warmup"}}"#;

#[cfg(test)]
mod tests {
    use super::*;
    use mergespan_github::webhook::parse_webhook;

    const PR: &str =
        include_str!("../../../crates/github/tests/fixtures/pull_request_labeled.json");
    const PUSH: &str = include_str!("../../../crates/github/tests/fixtures/push_candidate.json");
    const CHECK_RUN: &str =
        include_str!("../../../crates/github/tests/fixtures/check_run_completed.json");
    const CHECK_SUITE: &str =
        include_str!("../../../crates/github/tests/fixtures/check_suite_completed.json");
    const WORKFLOW_RUN: &str =
        include_str!("../../../crates/github/tests/fixtures/workflow_run_completed.json");
    const PING: &str = include_str!("../../../crates/github/tests/fixtures/ping.json");
    const COMMENT: &str =
        include_str!("../../../crates/github/tests/fixtures/issue_comment_created.json");
    const COMMENT_BOT: &str =
        include_str!("../../../crates/github/tests/fixtures/issue_comment_bot.json");
    const COMMENT_EDITED: &str =
        include_str!("../../../crates/github/tests/fixtures/issue_comment_edited.json");
    const COMMENT_OFF_PR: &str =
        include_str!("../../../crates/github/tests/fixtures/issue_comment_off_pr.json");

    fn parse_hint(event: &str, body: &str) -> HintEnvelope {
        let webhook = parse_webhook(event, "delivery-hint", body.as_bytes()).unwrap();
        HintEnvelope::from_webhook(webhook).unwrap()
    }

    #[test]
    fn startup_warmup_parses_every_modeled_event() {
        assert!(super::warm_webhook_path());
    }

    #[test]
    fn issue_comment_routes_only_directed_created_human_commands() {
        let hint = parse_hint("issue_comment", COMMENT);
        let wire = serde_json::to_string(&hint).unwrap();
        assert!(wire.contains("\"kind\":\"issue_comment\""));
        assert!(!wire.contains("second line is ignored"));
        assert!(matches!(
            Signal::from_hint(&hint),
            Some(Signal::Comment(command))
                if command.comment_id == 99001
                    && command.number == 42
                    && command.login == "alice"
                    && command.user_id == 9001
                    && command.command == "queue"
        ));
        for ignored in [COMMENT_BOT, COMMENT_EDITED, COMMENT_OFF_PR] {
            let hint = parse_hint("issue_comment", ignored);
            assert!(Signal::from_hint(&hint).is_none());
        }
    }

    #[test]
    fn consuming_builder_preserves_the_wire_envelope() {
        let hint = parse_hint("push", PUSH);
        assert_eq!(hint.delivery_id, "delivery-hint");
        assert_eq!(hint.event, "push");
        assert_eq!(hint.action, None);
        assert_eq!(hint.repository_id, 123);
        assert_eq!(hint.repository_owner, "acme");
        assert_eq!(hint.repository_name, "demo");
        assert_eq!(hint.installation_id, 456);
        let HintData::Push {
            ref_name,
            before,
            after,
            created,
            deleted,
            forced,
            head_commit_id,
        } = &hint.data
        else {
            panic!("wrong hint");
        };
        assert_eq!(ref_name, "refs/heads/mergespan/queue/42");
        assert_eq!(before, "0000000000000000000000000000000000000000");
        assert_eq!(after, "cccccccccccccccccccccccccccccccccccccccc");
        assert!(created);
        assert!(!deleted);
        assert!(!forced);
        assert_eq!(
            head_commit_id.as_deref(),
            Some("cccccccccccccccccccccccccccccccccccccccc")
        );

        let json = serde_json::to_string(&hint).unwrap();
        assert!(json.contains("\"kind\":\"push\""));
        let round_trip: HintEnvelope = serde_json::from_str(&json).unwrap();
        assert_eq!(round_trip, hint);
    }

    #[test]
    fn pull_request_hints_route_by_number() {
        let hint = parse_hint("pull_request", PR);
        assert_eq!(hint.action.as_deref(), Some("labeled"));
        assert_eq!(Signal::from_hint(&hint), Some(Signal::Pull(42)));
        let HintData::PullRequest { sender_login, .. } = &hint.data else {
            panic!("wrong hint");
        };
        assert_eq!(sender_login.as_deref(), Some("alice"));
    }

    #[test]
    fn verified_label_uses_only_the_top_level_exact_label() {
        let mut payload: serde_json::Value = serde_json::from_str(PR).unwrap();
        payload.as_object_mut().unwrap().remove("label");
        let old = serde_json::to_string(&payload).unwrap();
        assert_eq!(
            parse_hint("pull_request", &old).with_verified_label(old.as_bytes()),
            parse_hint("pull_request", &old)
        );
        payload["label"] = serde_json::json!({"name": "docs"});
        let typed = serde_json::to_string(&payload).unwrap();
        let hint = parse_hint("pull_request", &typed).with_verified_label(typed.as_bytes());
        let wire = serde_json::to_string(&hint).unwrap();
        assert_eq!(serde_json::from_str::<HintEnvelope>(&wire).unwrap(), hint);
        assert_eq!(Signal::from_hint(&hint), Some(Signal::Pull(42)));
        assert!(
            matches!(hint.data, HintData::PullRequestLabel { changed_label, sender_login: Some(login), .. } if changed_label == "docs" && login == "alice")
        );
    }

    #[test]
    fn sender_login_is_kept_only_for_label_actions() {
        let mut value: serde_json::Value = serde_json::from_str(PR).unwrap();
        value["action"] = serde_json::json!("synchronize");
        let synchronized = parse_hint("pull_request", &serde_json::to_string(&value).unwrap());
        let HintData::PullRequest { sender_login, .. } = &synchronized.data else {
            panic!("wrong hint");
        };
        assert_eq!(sender_login, &None);

        value["action"] = serde_json::json!("unlabeled");
        let unlabeled = parse_hint("pull_request", &serde_json::to_string(&value).unwrap());
        let HintData::PullRequest { sender_login, .. } = &unlabeled.data else {
            panic!("wrong hint");
        };
        assert_eq!(sender_login.as_deref(), Some("alice"));
    }

    #[test]
    fn pull_request_hint_without_sender_defaults_to_none() {
        let mut value: serde_json::Value = serde_json::from_str(PR).unwrap();
        value.as_object_mut().unwrap().remove("sender");
        let hint = parse_hint("pull_request", &serde_json::to_string(&value).unwrap());
        let HintData::PullRequest { sender_login, .. } = &hint.data else {
            panic!("wrong hint");
        };
        assert_eq!(sender_login, &None);

        // An old envelope written before sender_login existed still loads.
        let mut wire = serde_json::to_value(parse_hint("pull_request", PR)).unwrap();
        wire["data"].as_object_mut().unwrap().remove("sender_login");
        let old: HintEnvelope = serde_json::from_value(wire).unwrap();
        let HintData::PullRequest { sender_login, .. } = &old.data else {
            panic!("wrong hint");
        };
        assert_eq!(sender_login, &None);
    }

    #[test]
    fn only_the_base_branch_push_reconciles() {
        let hint = parse_hint("push", PUSH);
        assert_eq!(
            Signal::from_hint(&hint),
            None,
            "candidate queue pushes are not a reconciling base move"
        );

        let mut value: serde_json::Value = serde_json::from_str(PUSH).unwrap();
        value["ref"] = serde_json::json!("refs/heads/mergespan/queue/42-r3");
        let sibling = parse_hint("push", &serde_json::to_string(&value).unwrap());
        assert_eq!(
            Signal::from_hint(&sibling),
            None,
            "a recovery sibling push is not a reconciling base move"
        );

        let mut value: serde_json::Value = serde_json::from_str(PUSH).unwrap();
        value["ref"] = serde_json::json!("refs/heads/main");
        let base = parse_hint("push", &serde_json::to_string(&value).unwrap());
        assert_eq!(Signal::from_hint(&base), Some(Signal::Reconcile));

        value["ref"] = serde_json::json!("refs/heads/not-main");
        let other = parse_hint("push", &serde_json::to_string(&value).unwrap());
        assert_eq!(Signal::from_hint(&other), None);

        value["ref"] = serde_json::json!("refs/tags/main");
        let tag = parse_hint("push", &serde_json::to_string(&value).unwrap());
        assert_eq!(Signal::from_hint(&tag), None);

        // A non-main repository default routes its own branch push, and the
        // old `main` name is no longer a reconcile wake.
        value["ref"] = serde_json::json!("refs/heads/trunk");
        value["repository"]["default_branch"] = serde_json::json!("trunk");
        let trunk = parse_hint("push", &serde_json::to_string(&value).unwrap());
        assert_eq!(Signal::from_hint(&trunk), Some(Signal::Reconcile));
        value["ref"] = serde_json::json!("refs/heads/main");
        let old_main = parse_hint("push", &serde_json::to_string(&value).unwrap());
        assert_eq!(Signal::from_hint(&old_main), None);

        // An invalid advisory default disables the match instead of routing.
        let invalid = HintEnvelope {
            delivery_id: "invalid".into(),
            event: "push".into(),
            action: None,
            repository_id: 123,
            repository_owner: "acme".into(),
            repository_name: "demo".into(),
            installation_id: 456,
            default_branch: Some("bad//name".into()),
            data: HintData::Push {
                ref_name: "refs/heads/bad//name".into(),
                before: "0".repeat(40),
                after: "1".repeat(40),
                created: true,
                deleted: false,
                forced: false,
                head_commit_id: None,
            },
        };
        assert_eq!(Signal::from_hint(&invalid), None);

        // Old envelopes without the advisory field keep the legacy `main`
        // routing.
        let mut legacy = serde_json::to_value(&base).unwrap();
        legacy.as_object_mut().unwrap().remove("default_branch");
        let legacy: HintEnvelope = serde_json::from_value(legacy).unwrap();
        assert_eq!(Signal::from_hint(&legacy), Some(Signal::Reconcile));
    }

    #[test]
    fn only_github_actions_check_events_route_by_sha() {
        let run = parse_hint("check_run", CHECK_RUN);
        assert_eq!(Signal::from_hint(&run), None);

        let mut value: serde_json::Value = serde_json::from_str(CHECK_RUN).unwrap();
        value["check_run"]["app"]["id"] = serde_json::json!(15368);
        let actions_run = parse_hint("check_run", &serde_json::to_string(&value).unwrap());
        assert_eq!(
            Signal::from_hint(&actions_run),
            Some(Signal::Checks(
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned()
            ))
        );

        let suite = parse_hint("check_suite", CHECK_SUITE);
        assert_eq!(
            Signal::from_hint(&suite),
            Some(Signal::Checks(
                "cccccccccccccccccccccccccccccccccccccccc".to_owned()
            ))
        );

        let run = parse_hint("workflow_run", WORKFLOW_RUN);
        assert_eq!(
            Signal::from_hint(&run),
            Some(Signal::Checks(
                "cccccccccccccccccccccccccccccccccccccccc".to_owned()
            ))
        );
    }

    #[test]
    fn installation_removals_expand_only_explicit_removed_repositories() {
        let body = serde_json::json!({
            "action": "deleted",
            "installation": {"id": 456},
            "sender": {"login": "alice"},
            "repositories": [
                {"id": 123, "full_name": "acme/demo", "name": "demo", "owner": {"login": "acme"}},
                {"id": 124, "full_name": "acme/other", "name": "other", "owner": {"login": "acme"}}
            ]
        });
        let webhook = parse_webhook(
            "installation",
            "delivery-install",
            &serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let hints = HintEnvelope::from_webhook_all(webhook);
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].delivery_id, "delivery-install:123");
        assert_eq!(hints[0].repository_id, 123);
        assert_eq!(hints[0].data, HintData::Removal { truncated: false });
        assert_eq!(
            Signal::from_hint(&hints[0]),
            Some(Signal::Removal { installation: 456 })
        );

        let body = serde_json::json!({
            "action": "removed",
            "installation": {"id": 456},
            "sender": {"login": "alice"},
            "repositories_added": [
                {"id": 200, "full_name": "acme/new", "name": "new", "owner": {"login": "acme"}}
            ],
            "repositories_removed": [
                {"id": 123, "full_name": "acme/demo", "name": "demo", "owner": {"login": "acme"}}
            ]
        });
        let webhook = parse_webhook(
            "installation_repositories",
            "delivery-repos",
            &serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        let hints = HintEnvelope::from_webhook_all(webhook);
        assert_eq!(hints.len(), 1);
        assert_eq!(hints[0].repository_id, 123);
        assert_eq!(hints[0].event, "installation_repositories");

        // Empty lists and non-removal actions produce no hint at all.
        for (event, body) in [
            (
                "installation",
                serde_json::json!({
                    "action": "deleted",
                    "installation": {"id": 456},
                    "sender": {"login": "alice"}
                }),
            ),
            (
                "installation",
                serde_json::json!({
                    "action": "created",
                    "installation": {"id": 456},
                    "sender": {"login": "alice"},
                    "repositories": [
                        {"id": 123, "full_name": "acme/demo", "name": "demo", "owner": {"login": "acme"}}
                    ]
                }),
            ),
            (
                "installation_repositories",
                serde_json::json!({
                    "action": "added",
                    "installation": {"id": 456},
                    "sender": {"login": "alice"},
                    "repositories_added": [
                        {"id": 123, "full_name": "acme/demo", "name": "demo", "owner": {"login": "acme"}}
                    ],
                    "repositories_removed": []
                }),
            ),
        ] {
            let webhook =
                parse_webhook(event, "delivery-empty", &serde_json::to_vec(&body).unwrap())
                    .unwrap();
            assert!(
                HintEnvelope::from_webhook_all(webhook).is_empty(),
                "{event} must not create a binding or removal hint"
            );
        }
    }

    #[test]
    fn ping_and_missing_context_build_no_hint() {
        let webhook = parse_webhook("ping", "delivery-ping", PING.as_bytes()).unwrap();
        assert_eq!(HintEnvelope::from_webhook(webhook), None);

        let mut webhook = parse_webhook("push", "delivery-no-install", PUSH.as_bytes()).unwrap();
        webhook.installation_id = None;
        assert_eq!(HintEnvelope::from_webhook(webhook), None);

        let mut webhook = parse_webhook("push", "delivery-no-repo", PUSH.as_bytes()).unwrap();
        webhook.repository = None;
        assert_eq!(HintEnvelope::from_webhook(webhook), None);
    }
}
