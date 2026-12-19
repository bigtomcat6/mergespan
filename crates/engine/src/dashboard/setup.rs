// SPDX-License-Identifier: AGPL-3.0-only
//! Read-only setup evidence for the diagnostics page.
//!
//! Setup checks are split into two halves:
//!
//! * the repository Durable Object answers local facts from durable state and
//!   `delivery_attempts` (no network call);
//! * the runtime's GitHub gateway reads the App, repository configuration,
//!   branch rules/ rulesets and recent Actions check evidence with the existing
//!   App credentials.
//!
//! Nothing here changes settings or requests a new permission. Missing rights
//! produce `restricted`/`unknown`, never a false green.

use std::collections::{BTreeMap, BTreeSet};

use mergespan_core::{candidate_branch_pr, CiMode, Config, ConfigWarning, CHECK_NAME};
use mergespan_github::api::{ApiRequest, GitHubApi, Transport, MAX_PAGINATION_PAGES};
use mergespan_github::auth::{Auth, Signer};
use mergespan_github::checks::infer_required_checks;
use mergespan_github::model::{BranchRule, CreateInstallationTokenRequest, Repo};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::coordinator::{ConfigSource, CoordinatorState};
use crate::read_model::RepoStateView;
use crate::store::{SqlExecutor, SqlStore, SqlValue, StoreError};

/// Read-only setup check states.
pub const PASSED: &str = "passed";
pub const FAILED: &str = "failed";
pub const UNKNOWN: &str = "unknown";
pub const RESTRICTED: &str = "restricted";
pub const NOT_ENABLED: &str = "not_enabled";

/// One setup check row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupCheck {
    /// Stable check id, used as a DOM hook and test assertion.
    pub id: String,
    pub label: String,
    pub status: String,
    pub detail: String,
    /// What a maintainer can do when this is not green.
    pub remediation: String,
    /// Ignored top-level configuration settings, when this check is the
    /// repository configuration check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ConfigWarning>,
}

impl SetupCheck {
    pub fn new(
        id: &str,
        label: &str,
        status: &str,
        detail: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            status: status.into(),
            detail: detail.into(),
            remediation: remediation.into(),
            warnings: Vec::new(),
        }
    }

    /// Attach warnings when this is the repository configuration check.
    pub fn with_warnings(mut self, warnings: Vec<ConfigWarning>) -> Self {
        self.warnings = warnings;
        self
    }
}

/// Active repository-default drift, when the coordinator holds the queue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriftView {
    pub bound: String,
    pub current: String,
    pub at_ms: u64,
}

/// Durable facts the GitHub gateway needs to evaluate remote checks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupContext {
    /// Effective base branch from loaded configuration, when known.
    pub base: Option<String>,
    /// Exact required check names from loaded configuration.
    pub required_checks: Vec<String>,
    /// Recent candidate SHAs retained in event history (newest first).
    pub candidate_shas: Vec<String>,
    /// Local checks already evaluated by the repository Durable Object.
    pub checks: Vec<SetupCheck>,
    /// Confirmed repository-default drift, when active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift: Option<DriftView>,
}

/// Complete setup view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupView {
    pub checked_at_ms: u64,
    /// True when the answer came from the short-lived service cache.
    pub cached: bool,
    /// `not_enabled` for confirmed missing base config; otherwise `failed`,
    /// `unknown`, `restricted`, or `passed` in that order of precedence.
    pub summary: String,
    pub checks: Vec<SetupCheck>,
}

/// How long a setup answer is reused.
pub const SETUP_CACHE_MS: u64 = 5 * 60 * 1000;

/// Remote checks used when a gateway cannot gather evidence. This is explicit
/// unknown, never a pass.
pub fn unavailable_remote() -> Vec<SetupCheck> {
    vec![
        SetupCheck::new(
            "app_permissions",
            "App permissions",
            UNKNOWN,
            "Actual App permissions were not gathered.",
            "Recheck after the GitHub gateway is available.",
        ),
        SetupCheck::new(
            "repository_config",
            "Base configuration",
            UNKNOWN,
            "The base configuration was not gathered.",
            "Recheck after the GitHub gateway is available.",
        ),
    ]
}

/// Combine setup evidence, omitting unrelated checks when setup hasn't started.
pub fn combine(
    checked_at_ms: u64,
    cached: bool,
    mut remote: Vec<SetupCheck>,
    local: Vec<SetupCheck>,
) -> SetupView {
    if let Some(config) = remote
        .iter()
        .find(|check| check.id == "repository_config" && check.status == NOT_ENABLED)
    {
        return SetupView {
            checked_at_ms,
            cached,
            summary: NOT_ENABLED.into(),
            checks: vec![config.clone()],
        };
    }
    remote.extend(local);
    let summary = if remote.iter().any(|check| check.status == FAILED) {
        FAILED
    } else if remote
        .iter()
        .any(|check| !matches!(check.status.as_str(), PASSED | RESTRICTED))
    {
        UNKNOWN
    } else if remote.iter().any(|check| check.status == RESTRICTED) {
        RESTRICTED
    } else {
        PASSED
    };
    SetupView {
        checked_at_ms,
        cached,
        summary: summary.into(),
        checks: remote,
    }
}

/// Delivery health from the legacy `delivery_attempts` table.
///
/// The current write-budget runtime does not append a row per delivery (or per
/// ignored duplicate); doing so cost a write for every irrelevant webhook.
/// Only pre-upgrade rows remain, so an empty table is unknown, never green.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryHealth {
    pub detail: String,
    pub attempts: u64,
    pub failures: u64,
}

pub fn delivery_health<B: SqlExecutor>(
    store: &SqlStore<B>,
    now_ms: u64,
) -> Result<DeliveryHealth, StoreError> {
    let day_ago = now_ms.saturating_sub(24 * 60 * 60 * 1000) as i64;
    let rows = store.backend().query(
        "SELECT COUNT(*), \
                SUM(CASE WHEN result NOT IN ('processed','duplicate','ignored') THEN 1 ELSE 0 END) \
         FROM delivery_attempts WHERE at_ms >= ?",
        &[SqlValue::Integer(day_ago)],
    )?;
    let attempts = rows
        .first()
        .map(|row| row.integer(0).unwrap_or(0))
        .unwrap_or(0);
    let failures = rows
        .first()
        .map(|row| row.optional_integer(1).unwrap_or(None).unwrap_or(0))
        .unwrap_or(0);
    let latest = store.backend().query(
        "SELECT at_ms, result FROM delivery_attempts ORDER BY id DESC LIMIT 1",
        &[],
    )?;
    let last = latest.first().and_then(|row| {
        Some((
            row.integer(0).ok()?,
            row.optional_text(1).ok().flatten()?.to_owned(),
        ))
    });
    Ok(DeliveryHealth {
        detail: match last {
            Some((at, result)) => format!(
                "{attempts} legacy attempts in the last 24h, {failures} failed/ignored; last result `{result}` at {at} ms. New deliveries are not copied into delivery_attempts (zero-write duplicates); use queue events for current activity."
            ),
            None => "No delivery attempts are recorded. The current runtime does not write delivery_attempts for new or ignored webhooks, so this is unknown rather than proof that deliveries are healthy; use queue events for current activity.".into(),
        },
        attempts: attempts as u64,
        failures: failures as u64,
    })
}

/// Recent candidate SHAs from the append-only event log.
pub fn recent_candidate_shas<B: SqlExecutor>(
    store: &SqlStore<B>,
    limit: usize,
) -> Result<Vec<String>, StoreError> {
    let rows = store.backend().query(
        "SELECT c FROM queue_events WHERE kind = 'candidate_created' AND c IS NOT NULL \
         ORDER BY id DESC LIMIT ?",
        &[SqlValue::Integer(limit.clamp(1, 10) as i64)],
    )?;
    let mut shas = Vec::new();
    for row in rows {
        let Some(sha) = row.optional_text(0)? else {
            continue;
        };
        if crate::queue_api::is_commit_sha(sha) && !shas.iter().any(|s| s == sha) {
            shas.push(sha.to_owned());
        }
    }
    Ok(shas)
}

/// Local checks derived from the persisted snapshot, raw state and delivery
/// health. `raw_state` is inspected for P1's optional manual controls only; no
/// P1 field is required and a missing field means unset.
pub fn local_checks(
    snapshot: Option<&CoordinatorState>,
    state: Option<&RepoStateView>,
    raw_state: Option<&str>,
    delivery: &DeliveryHealth,
    now_ms: u64,
) -> Vec<SetupCheck> {
    let mut checks = Vec::new();

    let (config_status, config_detail, config_remediation) = match snapshot {
        Some(state) if state.config_source == ConfigSource::Inferred => (
            PASSED,
            format!(
                "Inferred configuration (no .github/mergespan.toml at the base commit): base `{}`, \
                 {} required check(s) from active branch rules, same_repo_only={}, \
                 ci_mode={} (default for an absent file).",
                state.config.base,
                state.config.required_checks.len(),
                state.config.same_repo_only,
                state.config.ci_mode
            ),
            "Add .github/mergespan.toml to pin these values. An existing file always wins.",
        ),
        Some(state) => (
            PASSED,
            format!(
                "Loaded configuration: base `{}`, {} required check(s), same_repo_only={}, \
                 ci_mode={}.",
                state.config.base,
                state.config.required_checks.len(),
                state.config.same_repo_only,
                state.config.ci_mode
            ),
            "No action needed.",
        ),
        None => (
            UNKNOWN,
            "No durable snapshot exists yet; the effective configuration is unknown.".to_owned(),
            "Reconcile once so the effective base configuration is read by MergeSpan.",
        ),
    };
    checks.push(SetupCheck::new(
        "config_loaded",
        "Configuration loaded by the queue",
        config_status,
        config_detail,
        config_remediation,
    ));

    checks.push(SetupCheck::new(
        "delivery_health",
        "Webhook delivery attempts",
        if delivery.attempts == 0 {
            UNKNOWN
        } else if delivery.failures > 0 {
            FAILED
        } else {
            PASSED
        },
        &delivery.detail,
        "Check the App webhook URL and Recent Deliveries. MergeSpan never stores payloads or secrets here.",
    ));

    let manuals = manual_controls(raw_state);
    let manual_detail = if manuals.is_empty() {
        "No manual pause or freeze flag is set (P1 fields absent means unset).".to_owned()
    } else {
        format!("Manual control flag(s) set: {}.", manuals.join(", "))
    };
    let manual_remediation = if manuals.is_empty() {
        "No action needed."
    } else {
        "Clear the manual pause/freeze through the P1 control once the investigation is complete; it is independent of a safety pause."
    };
    checks.push(SetupCheck::new(
        "manual_controls",
        "Manual pause/freeze controls",
        if manuals.is_empty() { PASSED } else { FAILED },
        manual_detail,
        manual_remediation,
    ));

    let safety = state.and_then(|view| view.paused.as_ref());
    let manual_pause = safety.is_some_and(|pause| {
        matches!(
            pause.reason.as_str(),
            "manual_pause" | "manual_control" | "freeze" | "frozen"
        )
    });
    checks.push(SetupCheck::new(
        "safety_pause",
        "Safety pause",
        if safety.is_none() || manual_pause {
            PASSED
        } else {
            FAILED
        },
        match safety {
            Some(pause) if manual_pause => format!(
                "A manual control is active ({}). This is not a MergeSpan safety pause.",
                pause.reason
            ),
            Some(pause) => format!(
                "Queue is paused by MergeSpan safety logic: {} — {}.",
                pause.reason, pause.message
            ),
            None => "Queue is not paused by MergeSpan safety logic.".into(),
        },
        if manual_pause {
            "Release the P1 manual control once the investigation is complete; safety checks remain clean."
        } else {
            "Read the pause reason and expected/actual evidence, then resolve it. A safety pause is not a manual control."
        },
    ));

    let stuck = state.and_then(|view| {
        let active = view.active.as_ref()?;
        let started = active.validation_started_at_ms?;
        let limit = active.timeout_minutes.saturating_mul(60_000);
        (now_ms.saturating_sub(started) > limit).then_some(active)
    });
    checks.push(SetupCheck::new(
        "stuck_candidate",
        "Active candidate",
        if stuck.is_some() { FAILED } else { PASSED },
        match stuck {
            Some(active) => format!(
                "Candidate for PR #{} has exceeded its {} minute validation timeout.",
                active.pr, active.timeout_minutes
            ),
            None => "No candidate is past its validation timeout.".into(),
        },
        "Inspect the candidate SHA and checks; let the timeout path dequeue it or reconcile after the underlying failure is fixed.",
    ));

    checks
}

/// P1 owns these fields. Absent means unset; a truthy value (or any non-empty
/// control object) is visible as a manual control. Safety pause is never read
/// from here.
fn manual_controls(raw_state: Option<&str>) -> Vec<&'static str> {
    let Some(raw) = raw_state else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    // The persisted value is the whole Snapshot; P1's coordinator fields live
    // under `coordinator`. Accept top-level fields too for forward/backward
    // compatibility. A missing container means unset.
    let coordinator = value.get("coordinator");
    let core = coordinator.and_then(|coordinator| coordinator.get("core"));
    let root_core = value.get("core");
    let mut containers = vec![&value];
    if let Some(coordinator) = coordinator {
        containers.push(coordinator);
        if let Some(core) = core {
            containers.push(core);
        }
    }
    if let Some(core) = root_core {
        containers.push(core);
    }
    for container in containers {
        for key in ["manual_pause", "freeze"] {
            if truthy(container.get(key)) && !found.contains(&key) {
                found.push(key);
            }
        }
        if let Some(control) = container
            .get("manual_controls")
            .or_else(|| container.get("manual_control"))
            .and_then(Value::as_object)
        {
            for key in ["pause", "paused", "freeze", "frozen"] {
                if truthy(control.get(key)) {
                    if !found.contains(&"manual_control") {
                        found.push("manual_control");
                    }
                    break;
                }
            }
        }
    }
    found
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(true)) => true,
        Some(Value::Number(number)) => number.as_i64().is_some_and(|value| value != 0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Object(object)) => !object.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        _ => false,
    }
}

/// Evaluate remote setup checks with one existing GitHub App credential.
///
/// The helper never logs or returns GitHub response bodies. Every failure is
/// collapsed into a static `unknown`/`restricted` explanation.
pub async fn remote_checks<T, S>(
    api: &GitHubApi<T, S>,
    app_id: u64,
    grant: &super::gateway::RepoGrant,
    context: &SetupContext,
    now_unix: u64,
) -> Vec<SetupCheck>
where
    T: Transport,
    S: Signer,
{
    let mut checks = Vec::new();
    let jwt = match api.create_app_jwt(app_id, now_unix).await {
        Ok(jwt) => jwt,
        Err(_) => {
            checks.extend(cannot_verify_app());
            return checks;
        }
    };
    let app = api
        .send::<AppInfo>(
            ApiRequest::get("/app").expect("static path"),
            &Auth::app_jwt(jwt),
        )
        .await
        .ok()
        .map(|response| response.body);

    checks.push(app_permissions(app.as_ref(), app_id));
    checks.push(app_events(app.as_ref()));

    let Some(repo) = Repo::new(&grant.repo.owner, &grant.repo.repo).ok() else {
        checks.push(SetupCheck::new(
            "repository_config",
            "Base configuration",
            UNKNOWN,
            "The repository identity is invalid.",
            "Reload the repository page.",
        ));
        return checks;
    };
    let token = match api
        .create_installation_token(
            app_id,
            grant.installation_id,
            &CreateInstallationTokenRequest {
                repositories: None,
                repository_ids: Some(vec![grant.repository_id]),
                permissions: None,
            },
            now_unix,
        )
        .await
    {
        Ok(token) => token,
        Err(_) => {
            checks.push(SetupCheck::new(
                "repository_config",
                "Base configuration",
                UNKNOWN,
                "An installation token could not be minted, so repository evidence is unknown.",
                "Confirm the App installation is healthy and has its existing repository permissions.",
            ));
            checks.push(SetupCheck::new(
                "queue_branch_rules",
                "Candidate branch rules",
                RESTRICTED,
                "Rulesets could not be read; the bypass list requires repository Administration read, which MergeSpan does not request.",
                "A repository administrator can confirm mergespan/queue/** only permits the MergeSpan App. Do not grant MergeSpan Administration.",
            ));
            checks.push(SetupCheck::new(
                "base_bypass",
                "Base ruleset bypass list",
                RESTRICTED,
                "The bypass list requires repository Administration read; MergeSpan does not request it.",
                "A repository administrator can confirm main has no human bypass actors. Do not grant MergeSpan Administration.",
            ));
            checks.push(SetupCheck::new(
                "required_checks_observed",
                "Required checks observed in GitHub Actions",
                UNKNOWN,
                "An installation token could not be minted, so recent check evidence is unknown.",
                "Confirm the App installation and its existing repository permissions, then recheck.",
            ));
            checks.push(SetupCheck::new(
                "base_rules",
                "Base branch rules",
                UNKNOWN,
                "An installation token could not be minted, so base branch rules are unknown.",
                "Confirm the App installation and its existing repository permissions, then recheck.",
            ));
            return checks;
        }
    };
    let auth = Auth::installation_token(token.token.expose());
    let repo_body = api
        .send::<RepositoryInfo>(
            ApiRequest::get(format!("/repos/{}/{}", repo.owner(), repo.name()))
                .expect("validated repository path"),
            &auth,
        )
        .await
        .ok()
        .map(|response| response.body);

    // The queue is bound to its configured base. With no bound base, an
    // implicit base is only the repository's verified actual default; if that
    // metadata is unavailable, do not guess `main`.
    let repo_default = repo_body
        .as_ref()
        .and_then(|body| body.default_branch.as_deref());
    let base_branch = match (context.base.as_deref(), repo_default) {
        (Some(bound), _) => bound,
        (None, Some(default)) => default,
        (None, None) => {
            checks.push(SetupCheck::new(
                "repository_config",
                "Base configuration",
                UNKNOWN,
                "The repository default branch could not be verified. MergeSpan does not guess `main`, and an explicit TOML base must still match the verified default.",
                "Confirm the App can read repository metadata, then recheck when the GitHub API is reachable.",
            ));
            return checks;
        }
    };

    // A bound base that no longer matches the repository's actual default is
    // drift, even if the old branch still exists. Report both names and never
    // rebind in place.
    let drift_failure = context
        .drift
        .as_ref()
        .map(|drift| {
            SetupCheck::new(
                "repository_config",
                "Base configuration",
                FAILED,
                format!(
                    "Default branch drift: this queue is bound to `{}`, but the repository default branch is `{}`.",
                    drift.bound, drift.current
                ),
                format!(
                    "Restore the repository default branch to `{}`. MergeSpan retries every minute and never rebinds; if you intend to move the queue, create one bound to `{}`.",
                    drift.bound, drift.current
                ),
            )
        })
        .or_else(|| match (context.base.as_deref(), repo_default) {
            (Some(bound), Some(actual)) if bound != actual => Some(SetupCheck::new(
                "repository_config",
                "Base configuration",
                FAILED,
                format!(
                    "This queue is bound to base `{bound}`, but the repository default branch is `{actual}`."
                ),
                format!(
                    "Restore the repository default branch to `{bound}`. MergeSpan retries every minute and never rebinds; if you intend to move the queue, create one bound to `{actual}`."
                ),
            )),
            _ => None,
        });

    let base_head = match ApiRequest::get(branch_path(&repo, base_branch)) {
        Ok(request) => match api.send::<BranchInfo>(request, &auth).await {
            Ok(response) => Ok(response.body.commit.map(|commit| commit.sha)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error.status()),
        },
        Err(_) => Err(None),
    };
    let (base_sha, head_failure) = match base_head {
        Ok(Some(sha)) => (Some(sha), None),
        Ok(None) => {
            let detail = match repo_default {
                Some(default) if default != base_branch => format!(
                    "MergeSpan is bound to base `{base_branch}`, but that branch does not                      exist; the repository default branch is `{default}`."
                ),
                _ => format!("Base branch `{base_branch}` does not exist."),
            };
            (
                None,
                Some(SetupCheck::new(
                    "repository_config",
                    "Base configuration",
                    FAILED,
                    detail,
                    format!(
                        "Create the `{base_branch}` base branch with .github/mergespan.toml or \
                         active rules; a running queue does not retarget its boot base."
                    ),
                )),
            )
        }
        Err(status) => (
            None,
            Some(SetupCheck::new(
                "repository_config",
                "Base configuration",
                UNKNOWN,
                match status {
                    Some(status) => {
                        format!("Base branch `{base_branch}` could not be read (HTTP {status}).")
                    }
                    None => format!("Base branch `{base_branch}` could not be read."),
                },
                "Confirm the repository is accessible to the App, then recheck.",
            )),
        ),
    };
    // An active drift or bound/actual mismatch is the authoritative failure
    // even when the old bound branch is still readable.
    let base_failure = drift_failure.or(head_failure);

    // A missing file is no longer "not enabled": a contents 404 must first be
    // proven against the exact commit's tree, then the branch's effective rules
    // are used to infer the documented defaults and actual required checks.
    let mut inferred_rules: Option<Vec<Rule>> = None;
    let mut inference_failure: Option<String> = None;
    let mut absence_unknown: Option<String> = None;
    let remote_config = match base_sha.as_deref() {
        Some(commit) => match api
            .get_file_bytes(&repo, ".github/mergespan.toml", Some(commit), &auth)
            .await
        {
            Ok(bytes) => Some(ConfigOutcome::parse(&bytes, base_branch)),
            Err(error) if error.is_not_found() && repo_body.is_some() => {
                match api
                    .prove_path_absent_at_commit(
                        &repo,
                        commit,
                        &[".github", "mergespan.toml"],
                        &auth,
                    )
                    .await
                {
                    Ok(true) => match fetch_effective_rules(api, &repo, &auth, base_branch).await {
                        Ok(rules) => {
                            let inferred = infer_required_checks(&rules, CHECK_NAME);
                            inferred_rules = Some(rules);
                            match inferred {
                                Ok(required_checks) => {
                                    Some(ConfigOutcome::inferred(base_branch, required_checks))
                                }
                                Err(error) => {
                                    inference_failure = Some(error.to_string());
                                    None
                                }
                            }
                        }
                        Err(status) => {
                            inference_failure = Some(match status {
                                Some(status) => {
                                    format!("branch rules could not be read (HTTP {status})")
                                }
                                None => "branch rules could not be read".into(),
                            });
                            None
                        }
                    },
                    Ok(false) => {
                        inference_failure =
                            Some("the configuration path exists but is not a regular file".into());
                        None
                    }
                    Err(error)
                        if error.is_not_found() || error.status().is_some_and(|s| s >= 500) =>
                    {
                        absence_unknown = Some(match error.status() {
                            Some(status) => {
                                format!("the exact commit tree could not be read (HTTP {status})")
                            }
                            None => "the exact commit tree could not be read".into(),
                        });
                        None
                    }
                    Err(error) => {
                        inference_failure = Some(format!(
                            "the exact commit tree could not prove the file absent: {error}"
                        ));
                        None
                    }
                }
            }
            Err(_) => None,
        },
        None => None,
    };
    if let Some(check) = base_failure {
        checks.push(check);
    } else if let Some(reason) = absence_unknown {
        checks.push(absence_unproven_check(base_branch, &reason));
    } else if let Some(reason) = inference_failure {
        checks.push(inference_failed_check(&reason));
    } else {
        checks.push(config_check(remote_config.as_ref()));
    }

    let required_checks = remote_config
        .as_ref()
        .filter(|config| config.valid)
        .map(|config| config.config.required_checks.clone())
        .filter(|checks| !checks.is_empty())
        .unwrap_or_else(|| context.required_checks.clone());
    checks.push(
        required_checks_check(
            api,
            &repo,
            &auth,
            &required_checks,
            context,
            Some(base_branch),
        )
        .await,
    );

    let branch_rules = match inferred_rules {
        Some(rules) => Some(rules),
        None => fetch_effective_rules(api, &repo, &auth, base_branch)
            .await
            .ok(),
    };
    checks.push(base_rules_check(
        branch_rules.as_deref(),
        repo_body.as_ref().and_then(|body| body.allow_squash_merge),
        app_id,
    ));
    if remote_config
        .as_ref()
        .is_some_and(|config| config.valid && config.config.ci_mode == CiMode::QueueOnly)
    {
        if let Some(rules) = branch_rules.as_deref() {
            if !rules.is_empty() {
                checks.push(queue_only_ci_check(rules));
            }
        }
    }

    let rulesets = api
        .paginate::<Vec<RulesetSummary>, _, _>(
            ApiRequest::get(format!("/repos/{}/{}/rulesets", repo.owner(), repo.name()))
                .expect("validated repository path")
                .with_query("includes_parents", "true")
                .expect("static query")
                .with_query("per_page", "100")
                .expect("static query"),
            &auth,
            MAX_PAGINATION_PAGES,
            |page| page,
        )
        .await;
    match rulesets {
        Ok(response) => {
            let mut details = Vec::new();
            let mut gaps = RulesetGaps::default();
            // The list response carries no conditions/rules/bypass_actors, so
            // every active branch ruleset is a plausible match and needs one
            // detail read. Disabled and tag rulesets cannot apply.
            for ruleset in response
                .iter()
                .filter(|ruleset| ruleset.target == "branch" && ruleset.enforcement == "active")
            {
                match api
                    .send::<RulesetDetail>(
                        ApiRequest::get(format!(
                            "/repos/{}/{}/rulesets/{}",
                            repo.owner(),
                            repo.name(),
                            ruleset.id
                        ))
                        .expect("validated ruleset path"),
                        &auth,
                    )
                    .await
                {
                    Ok(response) => {
                        if fetched_conditions(ruleset, &response.body).is_none() {
                            gaps.record_missing_conditions();
                        }
                        details.push((ruleset.clone(), response.body));
                    }
                    Err(error) => gaps.record_error(error.status()),
                }
            }
            let default_branch = repo_body
                .as_ref()
                .and_then(|body| body.default_branch.as_deref());
            checks.push(queue_rules_check(&details, &gaps, app_id, default_branch));
            checks.push(base_bypass_check(
                &details,
                &gaps,
                Some(base_branch),
                default_branch,
                branch_rules.as_deref(),
            ));
        }
        Err(error) => {
            let denied = matches!(error.status(), Some(403 | 404));
            checks.push(SetupCheck::new(
                "queue_branch_rules",
                "Candidate branch rules",
                if denied { RESTRICTED } else { UNKNOWN },
                if denied {
                    "Rulesets and their bypass list require repository Administration read, which MergeSpan does not request. Candidate branch restrictions are unknown, not green."
                } else {
                    "Rulesets could not be read because of an upstream error. Candidate branch restrictions are unknown, not green."
                },
                if denied {
                    "A repository administrator can confirm mergespan/queue/** only permits the MergeSpan App. Do not grant MergeSpan Administration."
                } else {
                    "Recheck when the GitHub API is reachable."
                },
            ));
            checks.push(SetupCheck::new(
                "base_bypass",
                "Base ruleset bypass list",
                if denied { RESTRICTED } else { UNKNOWN },
                if denied {
                    "The bypass list requires repository Administration read, which MergeSpan does not request."
                } else {
                    "The ruleset bypass list could not be read because of an upstream error."
                },
                if denied {
                    "A repository administrator can confirm main has no human bypass actors. Do not grant MergeSpan Administration."
                } else {
                    "Recheck when the GitHub API is reachable."
                },
            ));
        }
    }
    checks
}

fn cannot_verify_app() -> Vec<SetupCheck> {
    vec![
        SetupCheck::new(
            "app_permissions",
            "App permissions",
            UNKNOWN,
            "GET /app could not be verified; no permission is assumed.",
            "Confirm GITHUB_APP_ID and the App private key remain configured, then recheck.",
        ),
        SetupCheck::new(
            "app_events",
            "App event subscriptions",
            UNKNOWN,
            "GET /app could not be verified; the event subscription is unknown.",
            "Confirm the App is reachable, then recheck. MergeSpan never changes App settings.",
        ),
    ]
}

fn app_permissions(app: Option<&AppInfo>, app_id: u64) -> SetupCheck {
    let Some(app) = app else {
        return SetupCheck::new(
            "app_permissions",
            "App permissions",
            UNKNOWN,
            "GET /app failed; actual App permissions are unknown.",
            "Confirm GITHUB_APP_ID and the App private key, then recheck.",
        );
    };
    if app.id != app_id {
        return SetupCheck::new(
            "app_permissions",
            "App permissions",
            FAILED,
            "GET /app returned a different App ID than GITHUB_APP_ID.",
            "Point GITHUB_APP_ID at the installed MergeSpan App.",
        );
    }
    let expected = [
        ("contents", "write"),
        ("pull_requests", "write"),
        ("issues", "write"),
        ("checks", "write"),
        ("actions", "write"),
        ("metadata", "read"),
    ];
    let missing: Vec<&str> = expected
        .iter()
        .filter(|(permission, level)| {
            app.permissions
                .get(*permission)
                .map(|actual| level_ok(actual, level))
                != Some(true)
        })
        .map(|(permission, _)| *permission)
        .collect();
    if missing.is_empty() {
        SetupCheck::new(
            "app_permissions",
            "App permissions",
            PASSED,
            "App has the existing Contents, Pull requests, Issues, Checks and Actions write permissions plus Metadata read; no Administration permission.",
            "No action needed.",
        )
    } else {
        SetupCheck::new(
            "app_permissions",
            "App permissions",
            FAILED,
            format!(
                "App permission mismatch for: {}. MergeSpan does not request new permissions.",
                missing.join(", ")
            ),
            "Restore the App's documented permissions manually. Do not add Administration, Members or organization permissions.",
        )
    }
}

fn level_ok(actual: &str, expected: &str) -> bool {
    match expected {
        "read" => matches!(actual, "read" | "write" | "admin"),
        _ => actual == "write" || actual == "admin",
    }
}

fn app_events(app: Option<&AppInfo>) -> SetupCheck {
    let Some(app) = app else {
        return SetupCheck::new(
            "app_events",
            "App event subscriptions",
            UNKNOWN,
            "GET /app failed; the event subscription is unknown.",
            "Confirm GITHUB_APP_ID and the App private key, then recheck.",
        );
    };
    let expected = [
        "push",
        "pull_request",
        "check_run",
        "check_suite",
        "workflow_run",
        "issue_comment",
    ];
    let actual: BTreeSet<&str> = app.events.iter().map(String::as_str).collect();
    let missing: Vec<&str> = expected
        .iter()
        .filter(|event| !actual.contains(**event))
        .copied()
        .collect();
    if missing.is_empty() {
        SetupCheck::new(
            "app_events",
            "App event subscriptions",
            PASSED,
            "The App subscribes to push, pull_request, check_run, check_suite, workflow_run and issue_comment.",
            "No action needed.",
        )
    } else {
        SetupCheck::new(
            "app_events",
            "App event subscriptions",
            FAILED,
            format!("Missing App event subscription(s): {}.", missing.join(", ")),
            "Add the documented event subscriptions in the App settings. This page does not change them.",
        )
    }
}

#[derive(Clone, Debug)]
struct ConfigOutcome {
    valid: bool,
    inferred: bool,
    config: Config,
    warnings: Vec<ConfigWarning>,
    reason: String,
}

impl ConfigOutcome {
    fn parse(bytes: &[u8], base: &str) -> Self {
        let Ok(source) = std::str::from_utf8(bytes) else {
            return Self {
                valid: false,
                inferred: false,
                config: fallback_config(),
                warnings: Vec::new(),
                reason: "configuration is not UTF-8".into(),
            };
        };
        match Config::from_toml_with_default_base_and_warnings(source, base) {
            Ok((config, warnings)) if config.base != base => Self {
                valid: false,
                inferred: false,
                reason: format!(
                    "declared base `{}` does not match the required base `{base}`",
                    config.base
                ),
                config,
                warnings,
            },
            Ok((config, warnings)) => Self {
                valid: true,
                inferred: false,
                config,
                warnings,
                reason: String::new(),
            },
            Err(error) => Self {
                valid: false,
                inferred: false,
                config: fallback_config(),
                warnings: Config::warnings_from_toml(source),
                reason: format!("{}", error),
            },
        }
    }

    fn inferred(branch: &str, required_checks: Vec<String>) -> Self {
        Self {
            valid: true,
            inferred: true,
            config: Config::inferred(branch, required_checks),
            warnings: Vec::new(),
            reason: String::new(),
        }
    }
}

fn ignored_setting_notice(warnings: &[ConfigWarning]) -> String {
    if warnings.is_empty() {
        return String::new();
    }
    let messages: Vec<String> = warnings.iter().map(ConfigWarning::message).collect();
    format!(
        " Ignored unknown setting(s): {}. They do not change queue policy.",
        messages.join(", ")
    )
}

fn fallback_config() -> Config {
    Config {
        base: "main".into(),
        queue_label: "queue".into(),
        urgent_label: "urgent".into(),
        required_checks: Vec::new(),
        timeout_minutes: 60,
        same_repo_only: false,
        ci_mode: CiMode::PrAndQueue,
    }
}

fn config_check(config: Option<&ConfigOutcome>) -> SetupCheck {
    let check = match config {
        None => SetupCheck::new(
            "repository_config",
            "Base configuration",
            UNKNOWN,
            "The base branch or .github/mergespan.toml could not be read; configuration is unknown.",
            "Confirm the repository is accessible to the App and a base branch is known. A confirmed file absence is inferred from branch rules.",
        ),
        Some(config) if !config.valid => SetupCheck::new(
            "repository_config",
            "Base configuration",
            FAILED,
            format!(
                ".github/mergespan.toml on the base branch cannot be used: {}.{}",
                config.reason,
                ignored_setting_notice(&config.warnings)
            ),
            "Fix the TOML using the mergeSpan README schema, including same_repo_only = true, then merge it to the base branch.",
        )
        .with_warnings(config.warnings.clone()),
        Some(config) if !config.config.same_repo_only => SetupCheck::new(
            "repository_config",
            "Base configuration",
            FAILED,
            format!(
                "same_repo_only is {} on base `{}`; MergeSpan requires true.{}",
                config.config.same_repo_only,
                config.config.base,
                ignored_setting_notice(&config.warnings)
            ),
            "Set same_repo_only = true in .github/mergespan.toml on the base branch.",
        )
        .with_warnings(config.warnings.clone()),
        Some(config) if config.inferred => SetupCheck::new(
            "repository_config",
            "Base configuration",
            PASSED,
            format!(
                ".github/mergespan.toml is absent; inferred base `{}` from active branch rules \
                 (rulesets applying to the base branch) with {} required check(s): {}; \
                 ci_mode={} (default for an absent file).",
                config.config.base,
                config.config.required_checks.len(),
                config.config.required_checks.join(", "),
                config.config.ci_mode
            ),
            "Optional: add .github/mergespan.toml to pin these values. An existing file always wins.",
        ),
        Some(config) => SetupCheck::new(
            "repository_config",
            "Base configuration",
            PASSED,
            format!(
                "Base `{}` configuration is valid: {} required check(s), same_repo_only=true, \
                 ci_mode={}.{}",
                config.config.base,
                config.config.required_checks.len(),
                config.config.ci_mode,
                ignored_setting_notice(&config.warnings)
            ),
            "No action needed.",
        )
        .with_warnings(config.warnings.clone()),
    };
    check
}

fn absence_unproven_check(base_branch: &str, reason: &str) -> SetupCheck {
    SetupCheck::new(
        "repository_config",
        "Base configuration",
        UNKNOWN,
        format!(
            ".github/mergespan.toml was not found at the exact `{base_branch}` commit, but its \
             absence could not be proven: {reason}"
        ),
        "Confirm the base commit is accessible to the App and retry. MergeSpan does not infer \
         from an unconfirmed absence.",
    )
}

fn inference_failed_check(reason: &str) -> SetupCheck {
    SetupCheck::new(
        "repository_config",
        "Base configuration",
        FAILED,
        format!(
            ".github/mergespan.toml is absent and the effective configuration could not be \
             inferred from the base branch's GitHub rules: {reason}."
        ),
        "Add an active branch ruleset requiring at least one GitHub Actions check for the base \
         branch, or add a valid .github/mergespan.toml with required_checks.",
    )
}

async fn required_checks_check<T, S>(
    api: &GitHubApi<T, S>,
    repo: &Repo,
    auth: &Auth,
    required: &[String],
    context: &SetupContext,
    base: Option<&str>,
) -> SetupCheck
where
    T: Transport,
    S: Signer,
{
    if required.is_empty() {
        return SetupCheck::new(
            "required_checks_observed",
            "Required checks observed in GitHub Actions",
            UNKNOWN,
            "No validated required_checks list is available, so recent check evidence cannot be compared.",
            "Fix the base configuration first.",
        );
    }
    let mut observed = BTreeSet::new();
    let mut evidence = false;
    let mut main_sha = None;
    if let Some(base) = base {
        if let Ok(request) = ApiRequest::get(branch_path(repo, base)) {
            if let Ok(response) = api.send::<BranchInfo>(request, auth).await {
                main_sha = response.body.commit.map(|commit| commit.sha);
            }
        }
    }
    let mut shas: Vec<String> = context.candidate_shas.iter().take(5).cloned().collect();
    if let Some(sha) = main_sha {
        shas.push(sha);
    }
    for sha in shas {
        if let Ok(runs) = api.list_actions_check_runs(repo, &sha, auth).await {
            evidence = true;
            observed.extend(runs.runs.into_iter().map(|run| run.name));
        }
    }
    if !evidence {
        return SetupCheck::new(
            "required_checks_observed",
            "Required checks observed in GitHub Actions",
            UNKNOWN,
            "No recent candidate or base check-run evidence is available; this is unknown, not green.",
            "Run the verification workflow on a candidate or the base branch, then recheck.",
        );
    }
    let missing: Vec<&str> = required
        .iter()
        .filter(|name| !observed.contains(name.as_str()))
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        SetupCheck::new(
            "required_checks_observed",
            "Required checks observed in GitHub Actions",
            PASSED,
            format!(
                "All {} required check name(s) were observed recently on a candidate or the base branch.",
                required.len()
            ),
            "No action needed.",
        )
    } else {
        SetupCheck::new(
            "required_checks_observed",
            "Required checks observed in GitHub Actions",
            FAILED,
            format!(
                "{} of {} required check name(s) have no recent candidate/base evidence.",
                missing.len(),
                required.len()
            ),
            "Confirm the verification workflow runs on pushes to mergespan/queue/** and uses the exact check names in required_checks.",
        )
    }
}

#[derive(Clone, Debug, Deserialize)]
struct AppInfo {
    id: u64,
    #[serde(default)]
    permissions: BTreeMap<String, String>,
    #[serde(default)]
    events: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct RepositoryInfo {
    #[serde(default)]
    default_branch: Option<String>,
    #[serde(default)]
    allow_squash_merge: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
struct BranchInfo {
    #[serde(default)]
    commit: Option<BranchCommit>,
}

#[derive(Clone, Debug, Deserialize)]
struct BranchCommit {
    sha: String,
}

type Rule = BranchRule;

#[derive(Clone, Debug, Deserialize)]
struct RulesetSummary {
    id: u64,
    #[serde(default)]
    target: String,
    #[serde(default)]
    enforcement: String,
    #[serde(default)]
    conditions: Option<RulesetConditions>,
}

#[derive(Clone, Debug, Deserialize)]
struct RulesetConditions {
    #[serde(default)]
    ref_name: Option<RefName>,
}

#[derive(Clone, Debug, Deserialize)]
struct RefName {
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct RulesetDetail {
    /// The list endpoint may omit conditions; the detail endpoint is the
    /// authoritative source for which refs the ruleset applies to.
    #[serde(default)]
    conditions: Option<RulesetConditions>,
    /// GitHub omits this field when the caller cannot see the bypass list.
    /// `None` is not the same as an explicit empty list.
    #[serde(default)]
    bypass_actors: Option<Vec<BypassActor>>,
    rules: Vec<Rule>,
}

/// Evidence that a potentially applicable active branch ruleset could not be
/// fully read. This blocks `passed` and (for queue rules) `failed` because an
/// unread ruleset could still match the branch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RulesetGaps {
    restricted: bool,
    unknown: bool,
}

/// How a ruleset's ref conditions cover the numeric candidate refs under
/// `refs/heads/mergespan/queue/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueueCoverage {
    /// Every actual `mergespan/queue/<PR number>` ref is covered.
    All,
    /// Some numeric candidate refs are covered, but the scope is incomplete.
    Some,
    /// No numeric candidate ref is covered.
    None,
    /// The patterns cannot be proven to cover or exclude numeric candidates.
    Unknown,
}

impl RulesetGaps {
    fn record_error(&mut self, status: Option<u16>) {
        if matches!(status, Some(403 | 404)) {
            self.restricted = true;
        } else {
            self.unknown = true;
        }
    }

    fn record_missing_conditions(&mut self) {
        self.unknown = true;
    }

    fn status(self) -> Option<&'static str> {
        if self.restricted {
            Some(RESTRICTED)
        } else if self.unknown {
            Some(UNKNOWN)
        } else {
            None
        }
    }

    fn remediation(self) -> &'static str {
        if self.restricted {
            "A repository administrator can confirm the ruleset without granting MergeSpan Administration."
        } else {
            "Recheck when the GitHub API is reachable."
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct BypassActor {
    #[serde(default)]
    actor_id: Option<u64>,
    #[serde(default)]
    actor_type: String,
    #[serde(default)]
    bypass_mode: String,
}

fn base_rules_check(rules: Option<&[Rule]>, squash: Option<bool>, app_id: u64) -> SetupCheck {
    let mut missing = Vec::new();
    let mut squash_unknown = false;
    if squash == Some(false) {
        missing.push("enable squash merges in repository settings");
    }
    let mut pull_requests = rules
        .into_iter()
        .flatten()
        .filter(|rule| rule.kind == "pull_request")
        .peekable();
    let has_pull_request = pull_requests.peek().is_some();
    // The branch endpoint includes inherited rules; every applicable rule must allow squash.
    let mut squash_denied = false;
    for rule in pull_requests {
        match rule
            .parameters
            .get("allowed_merge_methods")
            .and_then(Value::as_array)
        {
            Some(methods) if methods.iter().all(Value::is_string) => {
                squash_denied |= !methods
                    .iter()
                    .any(|method| method.as_str() == Some("squash"));
            }
            _ => squash_unknown = true,
        }
    }
    if squash_denied {
        missing.push("allow squash in every applicable pull_request.allowed_merge_methods");
    }
    if let (Some(rules), Some(_)) = (rules, squash) {
        if !has_pull_request {
            missing.push("require a pull request");
        }
        // Rulesets layer: every applicable required_status_checks rule
        // contributes. Reading only the first would miss MergeSpan's gate or a
        // strict policy added by another active ruleset.
        let mut has_mergespan = false;
        let mut foreign_mergespan = false;
        let mut strict = false;
        for rule in rules
            .iter()
            .filter(|rule| rule.kind == "required_status_checks")
        {
            if let Some(checks) = rule
                .parameters
                .get("required_status_checks")
                .and_then(Value::as_array)
            {
                for check in checks {
                    if check.get("context").and_then(Value::as_str) != Some("mergespan") {
                        continue;
                    }
                    if check.get("integration_id").and_then(Value::as_u64) == Some(app_id) {
                        has_mergespan = true;
                    } else {
                        foreign_mergespan = true;
                    }
                }
            }
            strict |= rule
                .parameters
                .get("strict_required_status_checks_policy")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        }
        if !has_mergespan || foreign_mergespan {
            missing.push("require status check `mergespan` from this App");
        }
        if strict {
            missing.push("turn off strict required up-to-date");
        }
    }
    if !missing.is_empty() {
        SetupCheck::new(
            "base_rules",
            "Base branch rules",
            FAILED,
            format!("Base rules do not satisfy: {}.", missing.join("; ")),
            "Apply the README's base ruleset: PR required, mergespan check from this App, strict off, squash allowed by pull_request.allowed_merge_methods.",
        )
    } else if rules.is_none() {
        SetupCheck::new(
            "base_rules",
            "Base branch rules",
            UNKNOWN,
            "Base branch rules could not be read; the rules are unknown.",
            "Confirm the App can read the repository and its base branch rules.",
        )
    } else if squash.is_none() {
        SetupCheck::new(
            "base_rules",
            "Base branch rules",
            UNKNOWN,
            "Repository merge settings could not be read, so squash availability is unknown.",
            "Confirm the App can read the repository, then recheck.",
        )
    } else if squash_unknown {
        SetupCheck::new(
            "base_rules",
            "Base branch rules",
            UNKNOWN,
            "Squash availability is unknown because allowed_merge_methods was missing or invalid on an applicable pull_request rule.",
            "Read allowed_merge_methods on every applicable pull_request rule, or confirm squash manually. Do not treat a partial rule as green.",
        )
    } else {
        SetupCheck::new(
            "base_rules",
            "Base branch rules",
            PASSED,
            "Base requires a pull request, pins `mergespan` to this App, is non-strict and allows squash.",
            "No action needed.",
        )
    }
}

/// Queue-only CI mode requires the base branch to require no status check
/// other than `mergespan`. Candidate CI runs from .github/mergespan.toml and is
/// not checked against source-PR check provenance here.
fn queue_only_ci_check(rules: &[Rule]) -> SetupCheck {
    let mut extra = BTreeSet::new();
    for rule in rules.iter().filter(|r| r.kind == "required_status_checks") {
        if let Some(checks) = rule
            .parameters
            .get("required_status_checks")
            .and_then(Value::as_array)
        {
            for check in checks {
                if let Some(context) = check.get("context").and_then(Value::as_str) {
                    if context != "mergespan" {
                        extra.insert(context.to_owned());
                    }
                }
            }
        }
    }
    if extra.is_empty() {
        return SetupCheck::new(
            "queue_only_required_checks",
            "Queue-only CI required checks",
            PASSED,
            "ci_mode is `queue_only`; the base branch requires no status check other than `mergespan`.",
            "No action needed.",
        );
    }
    let names = extra.clone().into_iter().collect::<Vec<_>>().join(", ");
    SetupCheck::new(
        "queue_only_required_checks",
        "Queue-only CI required checks",
        FAILED,
        format!(
            "ci_mode is `queue_only`, but the base branch requires {} status check(s) other than `mergespan`: {}.",
            extra.len(),
            names
        ),
        format!(
            "In queue_only ci_mode, the base branch must require only the `mergespan` status check. Remove the additional check(s) ({names}). Keep candidate checks in .github/mergespan.toml required_checks and keep strict_required_status_checks_policy off.",
        ),
    )
}

fn queue_rules_check(
    details: &[(RulesetSummary, RulesetDetail)],
    gaps: &RulesetGaps,
    app_id: u64,
    default_branch: Option<&str>,
) -> SetupCheck {
    let mut gaps = *gaps;
    let mut baseline = false;
    let mut possible_baseline = false;
    let mut whole_family = false;
    let mut partial = false;
    let mut blockers = Vec::new();
    for (summary, detail) in details {
        if summary.target != "branch" || summary.enforcement != "active" {
            continue;
        }
        let coverage = fetched_queue_coverage(summary, detail, default_branch);
        if coverage == QueueCoverage::None || detail.rules.is_empty() {
            continue;
        }
        whole_family |= coverage == QueueCoverage::All;
        partial |= coverage == QueueCoverage::Some;
        let Some(actors) = &detail.bypass_actors else {
            gaps.restricted = true;
            continue;
        };
        let is_app = |actor: &BypassActor| {
            actor.actor_type == "Integration" && actor.actor_id == Some(app_id)
        };
        let app_can_bypass = actors
            .iter()
            .any(|actor| is_app(actor) && actor.bypass_mode == "always");
        if !app_can_bypass {
            if coverage == QueueCoverage::Unknown
                || actors
                    .iter()
                    .any(|actor| is_app(actor) && actor.bypass_mode.is_empty())
            {
                gaps.unknown = true;
            } else {
                blockers.push(summary.id.to_string());
            }
            continue;
        }
        if actors.iter().all(is_app)
            && ["creation", "update", "deletion"]
                .iter()
                .all(|kind| detail.rules.iter().any(|rule| rule.kind == *kind))
        {
            match coverage {
                QueueCoverage::All => baseline = true,
                QueueCoverage::Unknown => possible_baseline = true,
                _ => {}
            }
        }
    }
    gaps.unknown |= !baseline && possible_baseline;
    if !blockers.is_empty() {
        SetupCheck::new(
            "queue_branch_rules",
            "Candidate branch rules",
            FAILED,
            format!("Active rulesets {} restrict numeric candidate refs without an always bypass for the MergeSpan App.", blockers.join(", ")),
            "Check every ruleset covering candidate refs, not just the `mergespan/queue/**` ruleset.",
        )
    } else if let Some(status) = gaps.status() {
        SetupCheck::new(
            "queue_branch_rules",
            "Candidate branch rules",
            status,
            "An active branch ruleset could affect numeric candidate refs, but its rules, ref coverage or App bypass could not be verified.",
            gaps.remediation(),
        )
    } else if !baseline {
        SetupCheck::new(
            "queue_branch_rules",
            "Candidate branch rules",
            FAILED,
            if whole_family {
                "No ruleset covering every numeric candidate ref restricts creation, update and deletion to the MergeSpan App alone."
            } else if partial {
                "An active branch ruleset does not cover every numeric mergespan/queue/<PR number> ref; its conditions are too narrow or exclude a candidate ref."
            } else {
                "No active branch ruleset covers numeric mergespan/queue/<PR number> refs."
            },
            "Use `refs/heads/mergespan/queue/**` to restrict creation, update and deletion to the MergeSpan App.",
        )
    } else {
        SetupCheck::new(
            "queue_branch_rules",
            "Candidate branch rules",
            PASSED,
            "An active mergespan/queue/** ruleset restricts creation, update and deletion to the MergeSpan App.",
            "No action needed.",
        )
    }
}

fn base_bypass_check(
    details: &[(RulesetSummary, RulesetDetail)],
    gaps: &RulesetGaps,
    base: Option<&str>,
    default_branch: Option<&str>,
    branch_rules: Option<&[Rule]>,
) -> SetupCheck {
    let Some(base) = base else {
        return SetupCheck::new(
            "base_bypass",
            "Base ruleset bypass list",
            UNKNOWN,
            "Base branch is unknown, so no ruleset bypass list can be matched.",
            "Fix the base configuration first.",
        );
    };
    let mut gaps = *gaps;
    let mut matched = Vec::new();
    for (summary, detail) in details {
        if summary.target != "branch" || summary.enforcement != "active" {
            continue;
        }
        match fetched_conditions(summary, detail)
            .and_then(|conditions| conditions_match(conditions, base, default_branch))
        {
            Some(true) => matched.push(detail),
            None => gaps.unknown = true,
            Some(false) => {}
        }
    }
    if matched.is_empty() {
        if let Some(status) = gaps.status() {
            return SetupCheck::new(
                "base_bypass",
                "Base ruleset bypass list",
                status,
                "An active branch ruleset could not be read or its ref scope could not be resolved, so a base ruleset match and its bypass list cannot be ruled out.",
                gaps.remediation(),
            );
        }
        return SetupCheck::new(
            "base_bypass",
            "Base ruleset bypass list",
            FAILED,
            if branch_rules.is_some_and(|rules| !rules.is_empty()) {
                "Base branch rules are visible but no active repository ruleset matches the base branch, so its bypass list cannot be proven empty."
            } else {
                "No active repository ruleset matches the base branch, so a proven empty bypass list is unavailable."
            },
            "Create or restore the documented base ruleset with no bypass actors.",
        );
    }
    let mut restricted = false;
    let mut bypasses = 0usize;
    let mut human = false;
    for detail in &matched {
        match &detail.bypass_actors {
            None => restricted = true,
            Some(actors) => {
                bypasses += actors.len();
                human |= actors
                    .iter()
                    .any(|bypass| bypass.actor_type != "Integration");
            }
        }
    }
    if bypasses > 0 {
        return SetupCheck::new(
            "base_bypass",
            "Base ruleset bypass list",
            FAILED,
            if human {
                "A bypass actor (including a human actor) is present on the base branch ruleset."
            } else {
                "An App bypass actor is present on the base branch ruleset."
            },
            "Remove every bypass actor from the base ruleset; the documented base policy has no bypass actors.",
        );
    }
    if restricted {
        return SetupCheck::new(
            "base_bypass",
            "Base ruleset bypass list",
            RESTRICTED,
            "The matching base ruleset omitted bypass_actors, so a proven empty list is unavailable.",
            "A repository administrator can confirm the bypass list without granting MergeSpan Administration.",
        );
    }
    if let Some(status) = gaps.status() {
        return SetupCheck::new(
            "base_bypass",
            "Base ruleset bypass list",
            status,
            "The matching base ruleset has no bypass actors, but another active branch ruleset could not be read or matched conclusively.",
            gaps.remediation(),
        );
    }
    SetupCheck::new(
        "base_bypass",
        "Base ruleset bypass list",
        PASSED,
        "No bypass actor is present on the matching base ruleset.",
        "No action needed.",
    )
}

fn fetched_conditions<'a>(
    summary: &'a RulesetSummary,
    detail: &'a RulesetDetail,
) -> Option<&'a RulesetConditions> {
    detail.conditions.as_ref().or(summary.conditions.as_ref())
}

fn fetched_queue_coverage(
    summary: &RulesetSummary,
    detail: &RulesetDetail,
    default_branch: Option<&str>,
) -> QueueCoverage {
    fetched_conditions(summary, detail)
        .map(|conditions| queue_coverage(conditions, default_branch))
        .unwrap_or(QueueCoverage::Unknown)
}

fn queue_coverage(conditions: &RulesetConditions, default_branch: Option<&str>) -> QueueCoverage {
    let Some(ref_name) = conditions.ref_name.as_ref() else {
        return QueueCoverage::Unknown;
    };
    let included = patterns_queue_coverage(&ref_name.include, default_branch);
    let excluded = patterns_queue_coverage(&ref_name.exclude, default_branch);
    match included {
        _ if excluded == QueueCoverage::All => QueueCoverage::None,
        QueueCoverage::None => QueueCoverage::None,
        QueueCoverage::Unknown => QueueCoverage::Unknown,
        QueueCoverage::All => match excluded {
            QueueCoverage::None => QueueCoverage::All,
            QueueCoverage::Some => QueueCoverage::Some,
            QueueCoverage::All => QueueCoverage::None,
            QueueCoverage::Unknown => QueueCoverage::Unknown,
        },
        // A partial exclusion may remove every candidate in a partial include.
        QueueCoverage::Some => match excluded {
            QueueCoverage::None => QueueCoverage::Some,
            _ => QueueCoverage::Unknown,
        },
    }
}

fn patterns_queue_coverage(patterns: &[String], default_branch: Option<&str>) -> QueueCoverage {
    let mut partial = false;
    let mut unknown = false;
    for pattern in patterns {
        match queue_pattern_coverage(pattern, default_branch) {
            QueueCoverage::All => return QueueCoverage::All,
            QueueCoverage::Some => partial = true,
            QueueCoverage::Unknown => unknown = true,
            QueueCoverage::None => {}
        }
    }
    if unknown {
        QueueCoverage::Unknown
    } else if partial {
        QueueCoverage::Some
    } else {
        QueueCoverage::None
    }
}

fn queue_pattern_coverage(pattern: &str, default_branch: Option<&str>) -> QueueCoverage {
    const HEADS: &str = "refs/heads/";
    const QUEUE: &str = "mergespan/queue";

    if pattern == "~ALL" {
        return QueueCoverage::All;
    }
    if pattern == "~DEFAULT_BRANCH" {
        return match default_branch {
            None => QueueCoverage::Unknown,
            Some(branch) if candidate_branch_pr(branch).is_some() => QueueCoverage::Some,
            Some(_) => QueueCoverage::None,
        };
    }
    let Some(branch_pattern) = pattern.strip_prefix(HEADS) else {
        return if pattern.starts_with("refs/tags/")
            || (pattern.starts_with("refs/") && !has_glob(pattern))
        {
            QueueCoverage::None
        } else {
            QueueCoverage::Unknown
        };
    };

    if let Some(prefix) = pattern.strip_suffix("/**") {
        if has_glob(prefix) {
            return QueueCoverage::Unknown;
        }
        // GitHub uses FNM_PATHNAME. A terminal `/**` only matches one
        // component; it does not cross the slash before the PR number.
        if prefix.strip_prefix(HEADS) == Some(QUEUE) {
            return QueueCoverage::All;
        }
        return QueueCoverage::None;
    }

    if let Some(tail) = branch_pattern.strip_prefix("mergespan/queue/") {
        if tail == "*" {
            return QueueCoverage::All;
        }
        // A literal deterministic or `-r<nonce>` recovery ref covers only
        // candidate refs it names, so it is partial coverage.
        if candidate_branch_pr(&format!("mergespan/queue/{tail}")).is_some() {
            return QueueCoverage::Some;
        }
        if has_glob(tail) {
            return QueueCoverage::Unknown;
        }
        return QueueCoverage::None;
    }
    if branch_pattern == QUEUE {
        return QueueCoverage::None;
    }
    if has_glob(branch_pattern) {
        return QueueCoverage::Unknown;
    }
    QueueCoverage::None
}

fn has_glob(value: &str) -> bool {
    value.chars().any(|ch| matches!(ch, '*' | '?' | '[' | ']'))
}

fn conditions_match(
    conditions: &RulesetConditions,
    branch: &str,
    default_branch: Option<&str>,
) -> Option<bool> {
    let ref_name = conditions.ref_name.as_ref()?;
    let full = format!("refs/heads/{branch}");
    let matches_any = |patterns: &[String]| {
        let mut result = Some(false);
        for pattern in patterns {
            match pattern_matches(pattern, &full, default_branch) {
                Some(true) => return Some(true),
                None => result = None,
                Some(false) => {}
            }
        }
        result
    };
    match (
        matches_any(&ref_name.include),
        matches_any(&ref_name.exclude),
    ) {
        (Some(false), _) | (_, Some(true)) => Some(false),
        (Some(true), Some(false)) => Some(true),
        _ => None,
    }
}

fn pattern_matches(pattern: &str, branch: &str, default_branch: Option<&str>) -> Option<bool> {
    if pattern == "~ALL" {
        return Some(true);
    }
    if pattern == "~DEFAULT_BRANCH" {
        return default_branch.map(|default| branch == format!("refs/heads/{default}"));
    }
    if let Some(prefix) = pattern
        .strip_suffix("/**")
        .filter(|prefix| !has_glob(prefix))
    {
        return Some(
            branch
                .strip_prefix(prefix)
                .and_then(|tail| tail.strip_prefix('/'))
                .is_some_and(|tail| !tail.contains('/')),
        );
    }
    (!has_glob(pattern)).then_some(pattern == branch)
}

async fn fetch_effective_rules<T, S>(
    api: &GitHubApi<T, S>,
    repo: &Repo,
    auth: &Auth,
    branch: &str,
) -> Result<Vec<Rule>, Option<u16>>
where
    T: Transport,
    S: Signer,
{
    let request = ApiRequest::get(rules_branch_path(repo, branch)).map_err(|_| None)?;
    api.paginate(request, auth, MAX_PAGINATION_PAGES, |page: Vec<Rule>| page)
        .await
        .map_err(|error| error.status())
}

fn rules_branch_path(repo: &Repo, branch: &str) -> String {
    format!(
        "/repos/{}/{}/rules/branches/{}",
        repo.owner(),
        repo.name(),
        encode(branch)
    )
}

fn branch_path(repo: &Repo, branch: &str) -> String {
    format!(
        "/repos/{}/{}/branches/{}",
        repo.owner(),
        repo.name(),
        encode(branch)
    )
}

fn encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_candidate_shas_keep_sha1_and_sha256_commit_ids() {
        use mergespan_core::{EventDetail, EventKind, EventShas, QueueEvent};
        let store = SqlStore::open(rusqlite::Connection::open_in_memory().unwrap()).unwrap();
        store
            .commit_inbound(crate::store::InboundCommit {
                delivery_id: "seed".into(),
                received_at_ms: 1,
                expected_generation: None,
                new_generation: 1,
                state_json: "{}".into(),
                outbox: vec![],
            })
            .unwrap();
        let sha1 = "a".repeat(40);
        let sha256 = "b".repeat(64);
        let candidate = |c: &str| {
            QueueEvent::system(
                EventKind::CandidateCreated,
                Some(7),
                Some(1),
                EventShas {
                    c: Some(c.to_owned()),
                    ..EventShas::default()
                },
                EventDetail::CandidateCreated {
                    base_sha: c.to_owned(),
                    head_sha: c.to_owned(),
                    candidate_sha: c.to_owned(),
                    candidate_tree_sha: c.to_owned(),
                },
            )
        };
        let events = [candidate(&sha1), candidate(&sha256), candidate("not-a-sha")];
        let rows = crate::events::rows_for(&events, 100).unwrap();
        store
            .checkpoint_with_events(
                crate::store::StateRecord {
                    generation: 2,
                    state_json: "{}".into(),
                    updated_at_ms: 200,
                },
                &rows,
            )
            .unwrap();
        assert_eq!(
            recent_candidate_shas(&store, 5).unwrap(),
            vec![sha256, sha1],
            "newest first; malformed IDs dropped"
        );
    }

    #[test]
    fn summary_prefers_failure_then_unknown_then_restricted_then_pass() {
        for (remote, local, expected) in [
            ("passed", "passed", "passed"),
            ("passed", "restricted", "restricted"),
            ("restricted", "restricted", "restricted"),
            ("restricted", "unknown", "unknown"),
            ("unknown", "failed", "failed"),
            ("restricted", "failed", "failed"),
        ] {
            let remote = SetupCheck::new("remote", "Remote", remote, "", "");
            let local = SetupCheck::new("local", "Local", local, "", "");
            assert_eq!(
                combine(1, false, vec![remote], vec![local]).summary,
                expected
            );
        }
    }

    #[test]
    fn manual_controls_are_additive_and_safety_pause_is_separate() {
        assert!(manual_controls(Some(r#"{}"#)).is_empty());
        assert_eq!(
            manual_controls(Some(r#"{"manual_pause":true}"#)),
            vec!["manual_pause"]
        );
        assert_eq!(
            manual_controls(Some(r#"{"freeze":{"until":1}}"#)),
            vec!["freeze"]
        );
        assert_eq!(
            manual_controls(Some(r#"{"manual_control":{"paused":true}}"#)),
            vec!["manual_control"]
        );
        assert_eq!(
            manual_controls(Some(r#"{"coordinator":{"manual_pause":true}}"#)),
            vec!["manual_pause"]
        );
        assert_eq!(
            manual_controls(Some(
                r#"{"coordinator":{"manual_controls":{"freeze":true}}}"#
            )),
            vec!["manual_control"]
        );
    }

    #[test]
    fn ruleset_patterns_match_the_documented_scope() {
        for (pattern, branch, default, expected) in [
            (
                "refs/heads/mergespan/queue/**",
                "mergespan/queue/17",
                None,
                Some(true),
            ),
            ("refs/heads/main", "main", None, Some(true)),
            ("refs/heads/main", "main-2", None, Some(false)),
            ("~ALL", "anything", None, Some(true)),
            ("~DEFAULT_BRANCH", "main", Some("main"), Some(true)),
            ("~DEFAULT_BRANCH", "main", Some("trunk"), Some(false)),
            ("~DEFAULT_BRANCH", "main", None, None),
        ] {
            assert_eq!(
                pattern_matches(pattern, &format!("refs/heads/{branch}"), default),
                expected
            );
        }
    }

    fn app(permissions: &[(&str, &str)], events: &[&str]) -> AppInfo {
        AppInfo {
            id: 42,
            permissions: permissions
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            events: events.iter().map(|event| (*event).to_owned()).collect(),
        }
    }

    #[test]
    fn app_permissions_and_events_include_issue_comment_and_fail_closed() {
        let good = app(
            &[
                ("contents", "write"),
                ("pull_requests", "write"),
                ("issues", "write"),
                ("checks", "write"),
                ("actions", "write"),
                ("metadata", "read"),
            ],
            &[
                "push",
                "pull_request",
                "check_run",
                "check_suite",
                "workflow_run",
                "issue_comment",
            ],
        );
        assert_eq!(app_permissions(Some(&good), 42).status, PASSED);
        assert_eq!(app_events(Some(&good)).status, PASSED);

        let wrong_app = app_permissions(Some(&good), 43);
        assert_eq!(wrong_app.status, FAILED);
        assert!(wrong_app.detail.contains("different App ID"));

        let mut missing = good.clone();
        missing.permissions.remove("checks");
        assert_eq!(app_permissions(Some(&missing), 42).status, FAILED);
        missing.events.retain(|event| event != "issue_comment");
        let missing_event = app_events(Some(&missing));
        assert_eq!(missing_event.status, FAILED);
        assert!(missing_event.detail.contains("issue_comment"));

        assert_eq!(app_permissions(None, 42).status, UNKNOWN);
        assert_eq!(app_events(None).status, UNKNOWN);
    }

    #[test]
    fn base_rules_require_pr_pinned_check_non_strict_and_squash() {
        let rule = |kind: &str, parameters: Value| Rule {
            kind: kind.into(),
            parameters,
        };
        let good = vec![
            rule(
                "pull_request",
                serde_json::json!({"allowed_merge_methods": ["squash"]}),
            ),
            rule(
                "required_status_checks",
                serde_json::json!({
                    "required_status_checks": [{"context": "mergespan", "integration_id": 42}],
                    "strict_required_status_checks_policy": false
                }),
            ),
        ];
        assert_eq!(base_rules_check(Some(&good), Some(true), 42).status, PASSED);
        assert_eq!(
            base_rules_check(Some(&good), Some(false), 42).status,
            FAILED
        );
        assert_eq!(base_rules_check(Some(&good), Some(true), 7).status, FAILED);
        let strict = vec![
            good[0].clone(),
            rule(
                "required_status_checks",
                serde_json::json!({
                    "required_status_checks": [{"context": "mergespan", "integration_id": 42}],
                    "strict_required_status_checks_policy": true
                }),
            ),
        ];
        assert!(base_rules_check(Some(&strict), Some(true), 42)
            .detail
            .contains("strict"));
        let no_pr = vec![good[1].clone()];
        assert!(base_rules_check(Some(&no_pr), Some(true), 42)
            .detail
            .contains("pull request"));
        let unknown_squash = vec![rule("pull_request", serde_json::json!({})), good[1].clone()];
        assert_eq!(
            base_rules_check(Some(&unknown_squash), Some(true), 42).status,
            UNKNOWN
        );
        let merge_methods_only = vec![
            rule("pull_request", serde_json::json!({})),
            rule(
                "merge_methods",
                serde_json::json!({"allowed_merge_methods": ["squash"]}),
            ),
            good[1].clone(),
        ];
        assert_eq!(
            base_rules_check(Some(&merge_methods_only), Some(true), 42).status,
            UNKNOWN,
            "a synthetic merge_methods rule must not prove the pull_request rule"
        );
        assert_eq!(base_rules_check(None, Some(true), 42).status, UNKNOWN);
    }

    #[test]
    fn base_rules_read_every_layered_required_status_checks_rule() {
        let rule = |kind: &str, parameters: Value| Rule {
            kind: kind.into(),
            parameters,
        };
        let pull = rule(
            "pull_request",
            serde_json::json!({"allowed_merge_methods": ["squash"]}),
        );
        let gate_only = rule(
            "required_status_checks",
            serde_json::json!({
                "required_status_checks": [{"context": "mergespan", "integration_id": 42}],
                "strict_required_status_checks_policy": false
            }),
        );
        let other_strict = rule(
            "required_status_checks",
            serde_json::json!({
                "required_status_checks": [{"context": "ci", "integration_id": 15368}],
                "strict_required_status_checks_policy": true
            }),
        );
        let check = base_rules_check(Some(&[pull, gate_only, other_strict]), Some(true), 42);
        assert_eq!(check.status, FAILED);
        assert!(check.detail.contains("strict"), "{}", check.detail);

        let gate_in_second_rule = rule(
            "required_status_checks",
            serde_json::json!({
                "required_status_checks": [{"context": "mergespan", "integration_id": 42}]
            }),
        );
        let first_without_gate = rule(
            "required_status_checks",
            serde_json::json!({
                "required_status_checks": [{"context": "ci", "integration_id": 15368}]
            }),
        );
        assert_eq!(
            base_rules_check(
                Some(&[
                    rule(
                        "pull_request",
                        serde_json::json!({"allowed_merge_methods": ["squash"]})
                    ),
                    first_without_gate,
                    gate_in_second_rule.clone()
                ]),
                Some(true),
                42
            )
            .status,
            PASSED
        );

        let foreign_gate = rule(
            "required_status_checks",
            serde_json::json!({
                "required_status_checks": [{"context": "mergespan", "integration_id": 7}]
            }),
        );
        assert_eq!(
            base_rules_check(
                Some(&[
                    rule(
                        "pull_request",
                        serde_json::json!({"allowed_merge_methods": ["squash"]})
                    ),
                    gate_in_second_rule.clone(),
                    foreign_gate
                ]),
                Some(true),
                42
            )
            .status,
            FAILED,
            "every layered mergespan context must belong to this App"
        );
    }

    #[test]
    fn base_squash_requires_every_applicable_pull_request_rule_to_allow_it() {
        let status_rule = Rule {
            kind: "required_status_checks".into(),
            parameters: serde_json::json!({
                "required_status_checks": [{"context": "mergespan", "integration_id": 42}],
                "strict_required_status_checks_policy": false
            }),
        };
        let allow = serde_json::json!({"allowed_merge_methods": ["squash", "rebase"]});
        let deny = serde_json::json!({"allowed_merge_methods": ["merge"]});
        let absent = serde_json::json!({});
        let malformed = serde_json::json!({"allowed_merge_methods": [null]});
        for (left, right, repo_squash, expected) in [
            (&allow, &deny, Some(true), FAILED),
            (&allow, &absent, Some(true), UNKNOWN),
            (&allow, &malformed, Some(true), UNKNOWN),
            (&absent, &deny, Some(true), FAILED),
            (&allow, &allow, Some(true), PASSED),
            (&allow, &allow, None, UNKNOWN),
            (&allow, &deny, None, FAILED),
            (&allow, &absent, Some(false), FAILED),
        ] {
            for parameters in [[left, right], [right, left]] {
                let rules = [
                    Rule {
                        kind: "pull_request".into(),
                        parameters: parameters[0].clone(),
                    },
                    Rule {
                        kind: "pull_request".into(),
                        parameters: parameters[1].clone(),
                    },
                    status_rule.clone(),
                ];
                let check = base_rules_check(Some(&rules), repo_squash, 42);
                assert_eq!(check.status, expected, "{parameters:?}, {repo_squash:?}");
                if expected == FAILED {
                    assert!(check.detail.contains("squash"), "{}", check.detail);
                }
            }
        }
        assert_eq!(base_rules_check(None, Some(false), 42).status, FAILED);
    }

    #[test]
    fn queue_only_rules_flag_every_required_status_other_than_mergespan() {
        let rule = |kind: &str, parameters: Value| Rule {
            kind: kind.into(),
            parameters,
        };
        let only_mergespan = vec![rule(
            "required_status_checks",
            serde_json::json!({
                "required_status_checks": [
                    {"context": "mergespan", "integration_id": 42},
                    {"context": "mergespan", "integration_id": 42}
                ],
                "strict_required_status_checks_policy": false
            }),
        )];
        let good = queue_only_ci_check(&only_mergespan);
        assert_eq!(good.status, PASSED, "{}", good.detail);
        assert!(good.detail.contains("queue_only"));
        assert!(good.detail.contains("mergespan"));

        let with_extras = vec![
            rule(
                "required_status_checks",
                serde_json::json!({
                    "required_status_checks": [
                        {"context": "mergespan", "integration_id": 42},
                        {"context": "build", "integration_id": 15368},
                        {"context": "test (ubuntu)", "integration_id": 15368}
                    ],
                    "strict_required_status_checks_policy": false
                }),
            ),
            rule(
                "required_status_checks",
                serde_json::json!({
                    "required_status_checks": [
                        {"context": "lint", "integration_id": 15368}
                    ],
                    "strict_required_status_checks_policy": false
                }),
            ),
        ];
        let bad = queue_only_ci_check(&with_extras);
        assert_eq!(bad.status, FAILED, "{}", bad.detail);
        for name in ["build", "test (ubuntu)", "lint"] {
            assert!(bad.detail.contains(name), "{}", bad.detail);
            assert!(bad.remediation.contains(name), "{}", bad.remediation);
        }
        assert!(!bad.detail.contains("mergespan,"), "{}", bad.detail);
        assert!(bad.remediation.contains("required_checks"));
        assert!(bad
            .remediation
            .contains("strict_required_status_checks_policy off"));
        assert!(bad.remediation.contains("only"));
    }

    const QUEUE_ONLY_CONFIG: &str =
        "required_checks = [\"verify / fast\"]\nci_mode = \"queue_only\"\nsame_repo_only = true\n";

    #[test]
    fn queue_only_setup_warns_about_extra_base_required_checks() {
        let checks = run_setup_checks(FakeTransport {
            config_content: Some(encode_config(QUEUE_ONLY_CONFIG)),
            inferred_check: Some("verify / fast"),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, PASSED, "{}", config.detail);
        assert!(
            config.detail.contains("ci_mode=queue_only"),
            "{}",
            config.detail
        );
        assert_eq!(
            check_status(&checks, "base_rules"),
            PASSED,
            "queue_only must not change base_rules_check"
        );
        let warning = checks
            .iter()
            .find(|check| check.id == "queue_only_required_checks")
            .expect("queue_only mode must evaluate extra base rules");
        assert_eq!(warning.status, FAILED, "{}", warning.detail);
        assert!(
            warning.detail.contains("verify / fast"),
            "{}",
            warning.detail
        );
        assert!(
            warning
                .remediation
                .contains(".github/mergespan.toml required_checks"),
            "{}",
            warning.remediation
        );
        assert!(
            warning
                .remediation
                .contains("strict_required_status_checks_policy off"),
            "{}",
            warning.remediation
        );
    }

    #[test]
    fn queue_only_setup_accepts_a_mergespan_only_base_ruleset() {
        let checks = run_setup_checks(FakeTransport {
            config_content: Some(encode_config(QUEUE_ONLY_CONFIG)),
            ..Default::default()
        });
        assert_eq!(
            check_status(&checks, "base_rules"),
            PASSED,
            "the default fake ruleset is valid"
        );
        let check = checks
            .iter()
            .find(|check| check.id == "queue_only_required_checks")
            .expect("queue_only mode must evaluate base rules");
        assert_eq!(check.status, PASSED, "{}", check.detail);
        assert!(check.detail.contains("mergespan"));
        assert_eq!(check.remediation, "No action needed.");
    }

    #[test]
    fn pr_and_queue_setup_does_not_flag_extra_base_required_checks() {
        let checks = run_setup_checks(FakeTransport {
            inferred_check: Some("verify / fast"),
            ..Default::default()
        });
        assert_eq!(check_status(&checks, "base_rules"), PASSED);
        assert!(
            !checks
                .iter()
                .any(|check| check.id == "queue_only_required_checks"),
            "pr_and_queue must not add the queue-only check"
        );
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert!(
            config.detail.contains("ci_mode=pr_and_queue"),
            "{}",
            config.detail
        );
    }

    #[test]
    fn invalid_ci_mode_is_rendered_in_the_setup_diagnostic() {
        let checks = run_setup_checks(FakeTransport {
            config_content: Some(encode_config(
                "required_checks = [\"verify / fast\"]\nci_mode = \"queue-only\"\n",
            )),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, FAILED, "{}", config.detail);
        for expected in ["ci_mode", "queue-only", "pr_and_queue", "queue_only"] {
            assert!(config.detail.contains(expected), "{}", config.detail);
        }
    }

    #[test]
    fn unknown_settings_are_reported_without_failing_the_setup_check() {
        let checks = run_setup_checks(FakeTransport {
            config_content: Some(encode_config(
                "required_checks = [\"verify / fast\"]\n\
                 same_repo_only = true\n\
                 requird_checks = [\"lint\"]\n\
                 future_option = true\n",
            )),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, PASSED, "{}", config.detail);
        assert!(
            config.detail.contains("Ignored unknown setting(s)"),
            "{}",
            config.detail
        );
        assert!(
            config.detail.contains("requird_checks"),
            "{}",
            config.detail
        );
        assert!(
            config.detail.contains("Did you mean `required_checks`?"),
            "{}",
            config.detail
        );
        assert!(config.detail.contains("future_option"), "{}", config.detail);

        let view = combine(1, false, checks, Vec::new());
        let json = serde_json::to_value(&view).expect("setup API payload serializes");
        let detail = json["checks"]
            .as_array()
            .expect("checks array")
            .iter()
            .find(|check| check["id"] == "repository_config")
            .and_then(|check| check["detail"].as_str())
            .expect("repository_config detail");
        assert!(detail.contains("requird_checks"), "{detail}");
        assert!(
            detail.contains("Did you mean `required_checks`?"),
            "{detail}"
        );
    }

    #[test]
    fn typo_settings_are_shown_with_blocking_reasons() {
        let checks = run_setup_checks(FakeTransport {
            config_content: Some(encode_config("requird_checks = [\"ci\"]\n")),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, FAILED, "{}", config.detail);
        assert!(
            config.detail.contains("Did you mean `required_checks`?"),
            "{}",
            config.detail
        );

        let checks = run_setup_checks(FakeTransport {
            config_content: Some(encode_config(
                "required_checks = [\"verify / fast\"]\nsame_repo_onyl = true\n",
            )),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, FAILED, "{}", config.detail);
        assert!(
            config.detail.contains("same_repo_only is false"),
            "{}",
            config.detail
        );
        assert!(
            config.detail.contains("Did you mean `same_repo_only`?"),
            "{}",
            config.detail
        );
    }

    #[test]
    fn too_new_min_version_fails_closed_in_setup_with_both_versions() {
        let checks = run_setup_checks(FakeTransport {
            config_content: Some(encode_config(
                "required_checks = [\"verify / fast\"]\nmin_version = \"999.0.0\"\n",
            )),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, FAILED, "{}", config.detail);
        assert!(config.detail.contains("999.0.0"), "{}", config.detail);
        assert!(
            config.detail.contains(env!("CARGO_PKG_VERSION")),
            "{}",
            config.detail
        );
    }

    fn ref_conditions(include: &[&str]) -> RulesetConditions {
        ref_conditions_with_exclude(include, &[])
    }

    fn ref_conditions_with_exclude(include: &[&str], exclude: &[&str]) -> RulesetConditions {
        RulesetConditions {
            ref_name: Some(RefName {
                include: include.iter().map(|pattern| (*pattern).into()).collect(),
                exclude: exclude.iter().map(|pattern| (*pattern).into()).collect(),
            }),
        }
    }

    #[test]
    fn queue_ruleset_needs_app_bypass_and_all_three_restrictions() {
        let summary = |include: &str| RulesetSummary {
            id: 1,
            target: "branch".into(),
            enforcement: "active".into(),
            conditions: Some(ref_conditions(&[include])),
        };
        let detail = |app_only: bool| RulesetDetail {
            conditions: Some(ref_conditions(&["refs/heads/mergespan/queue/**"])),
            bypass_actors: Some(if app_only {
                vec![BypassActor {
                    actor_id: Some(42),
                    actor_type: "Integration".into(),
                    bypass_mode: "always".into(),
                }]
            } else {
                vec![BypassActor {
                    actor_id: Some(7),
                    actor_type: "User".into(),
                    bypass_mode: "always".into(),
                }]
            }),
            rules: ["creation", "update", "deletion"]
                .iter()
                .map(|kind| Rule {
                    kind: (*kind).into(),
                    parameters: Value::Null,
                })
                .collect(),
        };
        let good = vec![(summary("refs/heads/mergespan/queue/**"), detail(true))];
        assert_eq!(
            queue_rules_check(&good, &RulesetGaps::default(), 42, None).status,
            PASSED
        );
        let human = vec![(summary("refs/heads/mergespan/queue/**"), detail(false))];
        assert_eq!(
            queue_rules_check(&human, &RulesetGaps::default(), 42, None).status,
            FAILED
        );
        let mut nonmatching = detail(true);
        nonmatching.conditions = Some(ref_conditions(&["refs/heads/main"]));
        let none = vec![(summary("refs/heads/main"), nonmatching)];
        assert_eq!(
            queue_rules_check(&none, &RulesetGaps::default(), 42, None).status,
            FAILED
        );
        let mut omitted = detail(true);
        omitted.bypass_actors = None;
        assert_eq!(
            queue_rules_check(
                &[(summary("refs/heads/mergespan/queue/**"), omitted)],
                &RulesetGaps::default(),
                42,
                None,
            )
            .status,
            RESTRICTED
        );
        let mut inaccessible = RulesetGaps::default();
        inaccessible.record_error(Some(403));
        assert_eq!(
            queue_rules_check(&none, &inaccessible, 42, None).status,
            RESTRICTED,
            "an unread active ruleset could still match, so no-match is not proven"
        );
    }

    #[test]
    fn queue_rules_require_numeric_candidate_coverage() {
        let summary = |conditions: RulesetConditions| RulesetSummary {
            id: 1,
            target: "branch".into(),
            enforcement: "active".into(),
            conditions: Some(conditions),
        };
        let detail = |conditions: RulesetConditions, bypass_actors| RulesetDetail {
            conditions: Some(conditions),
            bypass_actors,
            rules: ["creation", "update", "deletion"]
                .iter()
                .map(|kind| Rule {
                    kind: (*kind).into(),
                    parameters: Value::Null,
                })
                .collect(),
        };
        let app_bypass = || {
            Some(vec![BypassActor {
                actor_id: Some(5_961_926),
                actor_type: "Integration".into(),
                bypass_mode: "always".into(),
            }])
        };
        let run = |conditions: RulesetConditions, bypass_actors| {
            queue_rules_check(
                &[(
                    summary(conditions.clone()),
                    detail(conditions, bypass_actors),
                )],
                &RulesetGaps::default(),
                5_961_926,
                Some("main"),
            )
        };

        // The sandbox's actual candidate ruleset shape: canonical queue scope,
        // creation/update/deletion, and only the MergeSpan App as bypass.
        let canonical = ref_conditions(&["refs/heads/mergespan/queue/**"]);
        assert_eq!(run(canonical.clone(), app_bypass()).status, PASSED);
        assert_eq!(run(canonical.clone(), None).status, RESTRICTED);

        // A literal probe ref is not a policy for mergespan/queue/<PR number>.
        let probe = ref_conditions(&["refs/heads/mergespan/queue/probe"]);
        let check = run(probe, app_bypass());
        assert_eq!(check.status, FAILED);
        assert!(check.detail.contains("numeric"), "{}", check.detail);

        // An exact numeric ref covers only that PR, not every candidate.
        let exact = ref_conditions(&["refs/heads/mergespan/queue/7"]);
        assert_eq!(run(exact, app_bypass()).status, FAILED);

        // An exclusion that intersects numeric PR refs breaks the full scope.
        let excluded = ref_conditions_with_exclude(
            &["refs/heads/mergespan/queue/**"],
            &["refs/heads/mergespan/queue/7"],
        );
        let check = run(excluded, app_bypass());
        assert_eq!(check.status, FAILED);
        assert!(check.detail.contains("does not cover"), "{}", check.detail);

        // Excluding a non-numeric literal does not intersect actual candidates.
        let probe_excluded = ref_conditions_with_exclude(
            &["refs/heads/mergespan/queue/**"],
            &["refs/heads/mergespan/queue/probe"],
        );
        assert_eq!(run(probe_excluded, app_bypass()).status, PASSED);

        // A pattern whose numeric coverage cannot be proven must not pass.
        let wildcard = ref_conditions(&["refs/heads/mergespan/queue/1*"]);
        assert_eq!(run(wildcard, app_bypass()).status, UNKNOWN);
    }

    #[test]
    fn base_bypass_distinguishes_human_bypass_from_none() {
        let summary = RulesetSummary {
            id: 1,
            target: "branch".into(),
            enforcement: "active".into(),
            conditions: Some(ref_conditions(&["refs/heads/main"])),
        };
        let detail = |bypass_actors| RulesetDetail {
            conditions: Some(ref_conditions(&["refs/heads/main"])),
            bypass_actors,
            rules: vec![],
        };
        assert_eq!(
            base_bypass_check(
                &[(summary.clone(), detail(Some(vec![])))],
                &RulesetGaps::default(),
                Some("main"),
                None,
                None,
            )
            .status,
            PASSED
        );
        assert_eq!(
            base_bypass_check(
                &[(
                    summary.clone(),
                    detail(Some(vec![BypassActor {
                        actor_id: Some(7),
                        actor_type: "User".into(),
                        bypass_mode: "always".into(),
                    }]))
                )],
                &RulesetGaps::default(),
                Some("main"),
                None,
                None,
            )
            .status,
            FAILED
        );
        assert_eq!(
            base_bypass_check(
                &[(
                    summary.clone(),
                    detail(Some(vec![BypassActor {
                        actor_id: Some(42),
                        actor_type: "Integration".into(),
                        bypass_mode: "always".into(),
                    }]))
                )],
                &RulesetGaps::default(),
                Some("main"),
                None,
                None,
            )
            .status,
            FAILED
        );
        assert_eq!(
            base_bypass_check(
                &[(summary.clone(), detail(None))],
                &RulesetGaps::default(),
                Some("main"),
                None,
                None,
            )
            .status,
            RESTRICTED
        );
        assert_eq!(
            base_bypass_check(
                &[(summary.clone(), detail(Some(vec![])))],
                &RulesetGaps::default(),
                Some("main"),
                Some("main"),
                None,
            )
            .status,
            PASSED,
            "~DEFAULT_BRANCH conditions match the repository default branch"
        );
        let default_only = RulesetSummary {
            id: 2,
            target: "branch".into(),
            enforcement: "active".into(),
            conditions: Some(ref_conditions(&["~DEFAULT_BRANCH"])),
        };
        let default_match_detail = RulesetDetail {
            conditions: Some(ref_conditions(&["~DEFAULT_BRANCH"])),
            bypass_actors: Some(vec![]),
            rules: vec![],
        };
        assert_eq!(
            base_bypass_check(
                &[(default_only, default_match_detail)],
                &RulesetGaps::default(),
                Some("main"),
                Some("main"),
                None,
            )
            .status,
            PASSED
        );
    }

    #[derive(Clone)]
    struct RulesetTransport {
        list_pages: Vec<Value>,
        details: BTreeMap<u64, Value>,
        detail_status: BTreeMap<u64, u16>,
        calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        /// Branch served by the branch and rules routes; defaults to `main`.
        served_branch: Option<&'static str>,
    }

    impl mergespan_github::api::Transport for RulesetTransport {
        async fn send(
            &self,
            request: mergespan_github::api::TransportRequest,
        ) -> Result<mergespan_github::api::TransportResponse, mergespan_github::error::TransportError>
        {
            let url = request.url.clone();
            let mut headers = Vec::new();
            let body = if let Some(tail) = url.split("/rulesets/").nth(1) {
                let id = tail
                    .split('/')
                    .next()
                    .and_then(|value| value.parse::<u64>().ok())
                    .expect("detail path id");
                self.calls.lock().unwrap().push(format!("detail:{id}"));
                match self.details.get(&id) {
                    Some(body) => body.clone(),
                    None => {
                        return Ok(mergespan_github::api::TransportResponse {
                            status: self.detail_status.get(&id).copied().unwrap_or(404),
                            headers: Vec::new(),
                            body: br#"{"message":"Not Found"}"#.to_vec(),
                        });
                    }
                }
            } else if url.contains("/rulesets?") {
                let page = url
                    .split(['?', '&'])
                    .find_map(|part| part.strip_prefix("page="))
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(1);
                self.calls.lock().unwrap().push(format!("list:{page}"));
                let body = self
                    .list_pages
                    .get(page.saturating_sub(1))
                    .expect("list page")
                    .clone();
                if page < self.list_pages.len() {
                    headers.push((
                        "Link".into(),
                        format!(
                            "<https://api.github.com/repos/acme/demo/rulesets?includes_parents=true&per_page=100&page={}>; rel=\"next\"",
                            page + 1
                        ),
                    ));
                }
                body
            } else if url.ends_with("/app") {
                serde_json::json!({
                    "id": 42,
                    "permissions": {
                        "contents": "write",
                        "pull_requests": "write",
                        "issues": "write",
                        "checks": "write",
                        "actions": "write",
                        "metadata": "read"
                    },
                    "events": ["push", "pull_request", "check_run", "check_suite", "workflow_run", "issue_comment"]
                })
            } else if url.contains("/app/installations/11/access_tokens") {
                serde_json::json!({"token": "installation-token", "expires_at": "", "permissions": {}, "repository_selection": "selected"})
            } else if url.ends_with("/repos/acme/demo") {
                serde_json::json!({"default_branch": "main", "allow_squash_merge": true})
            } else if url.contains("/contents/.github/mergespan.toml") {
                serde_json::json!({
                    "type": "file",
                    "encoding": "base64",
                    "content": "YmFzZSA9ICJtYWluIgpxdWV1ZV9sYWJlbCA9ICJxdWV1ZSIKdXJnZW50X2xhYmVsID0gInVyZ2VudCIKcmVxdWlyZWRfY2hlY2tzID0gWyJ2ZXJpZnkgLyBmYXN0Il0KdGltZW91dF9taW51dGVzID0gNjAKc2FtZV9yZXBvX29ubHkgPSB0cnVlCg==",
                    "sha": "file-sha",
                    "path": ".github/mergespan.toml",
                    "size": 1
                })
            } else if url.contains("/rules/branches/main") {
                serde_json::json!([{
                    "type": "pull_request",
                    "parameters": {"allowed_merge_methods": ["squash"]}
                }, {
                    "type": "required_status_checks",
                    "parameters": {
                        "required_status_checks": [{"context": "mergespan", "integration_id": 42}],
                        "strict_required_status_checks_policy": false
                    }
                }])
            } else if url.contains(&format!(
                "/branches/{}",
                self.served_branch.unwrap_or("main")
            )) {
                serde_json::json!({"commit": {"sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}})
            } else if url.contains("/commits/") && url.contains("/check-runs") {
                serde_json::json!({
                    "total_count": 1,
                    "check_runs": [{
                        "id": 1,
                        "name": "verify / fast",
                        "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "status": "completed",
                        "conclusion": "success",
                        "app": {"id": 15368}
                    }]
                })
            } else {
                return Ok(mergespan_github::api::TransportResponse {
                    status: 403,
                    headers: Vec::new(),
                    body: br#"{"message":"Forbidden"}"#.to_vec(),
                });
            };
            Ok(mergespan_github::api::TransportResponse {
                status: 200,
                headers,
                body: serde_json::to_vec(&body).unwrap(),
            })
        }
    }

    fn run_ruleset_checks(
        list_pages: Vec<Value>,
        details: BTreeMap<u64, Value>,
        detail_status: BTreeMap<u64, u16>,
    ) -> (Vec<SetupCheck>, Vec<String>) {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let api = mergespan_github::api::GitHubApi::new(
            RulesetTransport {
                list_pages,
                details,
                detail_status,
                calls: std::sync::Arc::clone(&calls),
                served_branch: None,
            },
            FakeSigner,
        );
        let grant = super::super::gateway::RepoGrant {
            user_id: 7,
            installation_id: 11,
            repository_id: 99,
            repo: super::super::gateway::RepoRef::new("acme", "demo"),
            permission: crate::dashboard::policy::Permission::Read,
        };
        let context = SetupContext {
            base: Some("main".into()),
            required_checks: vec!["verify / fast".into()],
            candidate_shas: vec!["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()],
            checks: Vec::new(),
            drift: None,
        };
        let checks = block_on(remote_checks(&api, 42, &grant, &context, 1_000));
        let calls = calls.lock().unwrap().clone();
        (checks, calls)
    }

    fn ruleset_list_entry(id: u64, source_type: &str, target: &str, enforcement: &str) -> Value {
        serde_json::json!({
            "id": id,
            "name": format!("ruleset-{id}"),
            "target": target,
            "source_type": source_type,
            "source": "acme/demo",
            "enforcement": enforcement,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-02T00:00:00Z",
            "node_id": format!("RRS_{id}"),
            "_links": {
                "self": {"href": format!("https://api.github.com/repos/acme/demo/rulesets/{id}")},
                "html": {"href": format!("https://github.com/acme/demo/rules/{id}")}
            }
        })
    }

    fn ruleset_detail(
        id: u64,
        include: &[&str],
        rule_types: &[&str],
        bypass_actors: Option<Value>,
    ) -> Value {
        let rules: Vec<Value> = rule_types
            .iter()
            .map(|kind| serde_json::json!({"type": kind, "parameters": {}}))
            .collect();
        let mut detail = serde_json::json!({
            "id": id,
            "name": format!("ruleset-{id}"),
            "target": "branch",
            "source_type": "Repository",
            "source": "acme/demo",
            "enforcement": "active",
            "conditions": {"ref_name": {"include": include, "exclude": []}},
            "rules": rules
        });
        if let Some(bypass_actors) = bypass_actors {
            detail["bypass_actors"] = bypass_actors;
        }
        detail
    }

    fn app_bypass(app_id: u64) -> Value {
        serde_json::json!([{
            "actor_id": app_id,
            "actor_type": "Integration",
            "bypass_mode": "always"
        }])
    }

    fn check_status(checks: &[SetupCheck], id: &str) -> String {
        checks
            .iter()
            .find(|check| check.id == id)
            .expect("check")
            .status
            .clone()
    }

    #[test]
    fn recovery_sibling_refs_are_recognized_as_candidate_refs() {
        assert_eq!(
            queue_pattern_coverage("refs/heads/mergespan/queue/**", None),
            QueueCoverage::All
        );
        assert_eq!(
            queue_pattern_coverage("refs/heads/mergespan/queue/17-r4", None),
            QueueCoverage::Some
        );
        assert_eq!(
            queue_pattern_coverage("refs/heads/mergespan/queue/17-r4/extra", None),
            QueueCoverage::None
        );
    }

    #[test]
    fn queue_baseline_does_not_hide_overlapping_restrictions() {
        let list = vec![serde_json::json!([
            ruleset_list_entry(1, "Repository", "branch", "active"),
            ruleset_list_entry(2, "Organization", "branch", "active"),
        ])];
        let canonical = ruleset_detail(
            1,
            &["refs/heads/mergespan/queue/**"],
            &["creation", "update", "deletion"],
            Some(app_bypass(42)),
        );
        for (include, exclude, bypass, expected) in [
            (
                "refs/heads/mergespan/queue/**",
                Some("refs/heads/mergespan/queue/18"),
                Some(serde_json::json!([])),
                FAILED,
            ),
            (
                "refs/heads/mergespan/queue/17",
                None,
                Some(app_bypass(7)),
                FAILED,
            ),
            (
                "refs/heads/mergespan/queue/**",
                None,
                Some(app_bypass(42)),
                PASSED,
            ),
            ("refs/heads/mergespan/queue/17", None, None, RESTRICTED),
            (
                "refs/heads/mergespan/queue/[1-9]*",
                None,
                Some(serde_json::json!([])),
                UNKNOWN,
            ),
            ("refs/heads/mergespan/queue/[1-9]*", None, None, RESTRICTED),
            ("refs/heads/**", None, None, PASSED),
            ("refs/h*/**", None, Some(serde_json::json!([])), UNKNOWN),
            (
                "refs/heads/mergespan/queue/17",
                None,
                Some(serde_json::json!([{
                    "actor_id": 42, "actor_type": "Integration", "bypass_mode": "pull_request"
                }])),
                FAILED,
            ),
            ("~DEFAULT_BRANCH", None, None, PASSED),
        ] {
            let mut extra = ruleset_detail(2, &[include], &["update"], bypass);
            if let Some(exclude) = exclude {
                extra["conditions"]["ref_name"]["exclude"] = serde_json::json!([exclude]);
            }
            let (checks, _) = run_ruleset_checks(
                list.clone(),
                BTreeMap::from([(1, canonical.clone()), (2, extra)]),
                BTreeMap::new(),
            );
            assert_eq!(
                check_status(&checks, "queue_branch_rules"),
                expected,
                "{include}, {exclude:?}"
            );
        }
    }

    #[test]
    fn base_bypass_needs_default_branch_metadata_only_for_relevant_tokens() {
        let summary: RulesetSummary =
            serde_json::from_value(ruleset_list_entry(1, "Repository", "branch", "active"))
                .unwrap();
        let detail = |include, exclude: Option<&str>| {
            let mut detail = ruleset_detail(1, &[include], &[], Some(serde_json::json!([])));
            if let Some(exclude) = exclude {
                detail["conditions"]["ref_name"]["exclude"] = serde_json::json!([exclude]);
            }
            serde_json::from_value(detail).unwrap()
        };
        for (include, exclude, default, expected) in [
            ("~DEFAULT_BRANCH", None, None, UNKNOWN),
            ("~DEFAULT_BRANCH", None, Some("trunk"), FAILED),
            ("~DEFAULT_BRANCH", None, Some("main"), PASSED),
            ("refs/heads/trunk", Some("~DEFAULT_BRANCH"), None, FAILED),
            ("refs/heads/main", Some("~DEFAULT_BRANCH"), None, UNKNOWN),
            ("~DEFAULT_BRANCH", Some("refs/heads/main"), None, FAILED),
        ] {
            let check = base_bypass_check(
                &[(summary.clone(), detail(include, exclude))],
                &RulesetGaps::default(),
                Some("main"),
                default,
                None,
            );
            assert_eq!(
                check.status, expected,
                "{include}, {exclude:?}, {default:?}"
            );
        }
        assert_eq!(
            base_bypass_check(&[], &RulesetGaps::default(), Some("main"), None, None).status,
            FAILED
        );
        assert_eq!(
            base_bypass_check(
                &[
                    (summary.clone(), detail("refs/heads/main", None)),
                    (summary, detail("~DEFAULT_BRANCH", None))
                ],
                &RulesetGaps::default(),
                Some("main"),
                None,
                None
            )
            .status,
            UNKNOWN
        );
    }

    #[test]
    fn ruleset_details_supply_conditions_for_list_without_them() {
        let list = vec![serde_json::json!([
            ruleset_list_entry(28_280_056, "Organization", "branch", "active"),
            ruleset_list_entry(28_451_160, "Repository", "branch", "active")
        ])];
        let details = BTreeMap::from([
            (
                28_280_056,
                ruleset_detail(
                    28_280_056,
                    &["~DEFAULT_BRANCH"],
                    &[],
                    Some(serde_json::json!([])),
                ),
            ),
            (
                28_451_160,
                ruleset_detail(
                    28_451_160,
                    &["refs/heads/mergespan/queue/**"],
                    &["creation", "update", "deletion"],
                    Some(app_bypass(42)),
                ),
            ),
        ]);
        let (checks, calls) = run_ruleset_checks(list, details, BTreeMap::new());
        assert_eq!(check_status(&checks, "queue_branch_rules"), PASSED);
        assert_eq!(check_status(&checks, "base_bypass"), PASSED);
        assert_eq!(
            calls
                .iter()
                .filter(|call| *call == "detail:28280056")
                .count(),
            1
        );
        assert_eq!(
            calls
                .iter()
                .filter(|call| *call == "detail:28451160")
                .count(),
            1
        );
        assert_eq!(calls.iter().filter(|call| *call == "list:1").count(), 1);
    }

    #[test]
    fn ruleset_details_are_only_fetched_for_active_branch_rulesets_once() {
        let list = vec![serde_json::json!([
            ruleset_list_entry(28_280_056, "Repository", "branch", "active"),
            ruleset_list_entry(28_451_160, "Repository", "branch", "active"),
            ruleset_list_entry(30_000_001, "Repository", "branch", "disabled"),
            ruleset_list_entry(30_000_002, "Repository", "tag", "active")
        ])];
        let details = BTreeMap::from([
            (
                28_280_056,
                ruleset_detail(
                    28_280_056,
                    &["refs/heads/main"],
                    &[],
                    Some(serde_json::json!([])),
                ),
            ),
            (
                28_451_160,
                ruleset_detail(
                    28_451_160,
                    &["refs/heads/mergespan/queue/**"],
                    &["creation", "update", "deletion"],
                    Some(app_bypass(42)),
                ),
            ),
            (
                30_000_001,
                ruleset_detail(
                    30_000_001,
                    &["refs/heads/main"],
                    &[],
                    Some(serde_json::json!([])),
                ),
            ),
            (
                30_000_002,
                ruleset_detail(30_000_002, &["~ALL"], &[], Some(serde_json::json!([]))),
            ),
        ]);
        let (checks, calls) = run_ruleset_checks(list, details, BTreeMap::new());
        assert_eq!(check_status(&checks, "queue_branch_rules"), PASSED);
        assert_eq!(check_status(&checks, "base_bypass"), PASSED);
        assert!(!calls.iter().any(|call| call == "detail:30000001"));
        assert!(!calls.iter().any(|call| call == "detail:30000002"));
        assert_eq!(
            calls
                .iter()
                .filter(|call| *call == "detail:28451160")
                .count(),
            1
        );
    }

    #[test]
    fn inaccessible_ruleset_details_are_restricted_not_failed_or_passed() {
        let list = vec![serde_json::json!([
            ruleset_list_entry(28_280_056, "Repository", "branch", "active"),
            ruleset_list_entry(28_451_160, "Repository", "branch", "active")
        ])];
        let details = BTreeMap::from([(
            28_280_056,
            ruleset_detail(
                28_280_056,
                &["~DEFAULT_BRANCH"],
                &[],
                Some(serde_json::json!([])),
            ),
        )]);
        let (checks, _) = run_ruleset_checks(list, details, BTreeMap::from([(28_451_160, 403)]));
        assert_eq!(check_status(&checks, "queue_branch_rules"), RESTRICTED);
        assert_eq!(check_status(&checks, "base_bypass"), RESTRICTED);

        let list = vec![serde_json::json!([
            ruleset_list_entry(28_280_056, "Repository", "branch", "active"),
            ruleset_list_entry(28_451_160, "Repository", "branch", "active")
        ])];
        let details = BTreeMap::from([(
            28_280_056,
            ruleset_detail(
                28_280_056,
                &["~DEFAULT_BRANCH"],
                &[],
                Some(serde_json::json!([])),
            ),
        )]);
        let (checks, _) = run_ruleset_checks(list, details, BTreeMap::from([(28_451_160, 500)]));
        assert_eq!(check_status(&checks, "queue_branch_rules"), UNKNOWN);
        assert_eq!(check_status(&checks, "base_bypass"), UNKNOWN);
    }

    #[test]
    fn omitted_bypass_is_restricted_while_explicit_empty_is_not() {
        let list = vec![serde_json::json!([
            ruleset_list_entry(28_280_056, "Repository", "branch", "active"),
            ruleset_list_entry(28_451_160, "Repository", "branch", "active")
        ])];
        let candidate = ruleset_detail(
            28_451_160,
            &["refs/heads/mergespan/queue/**"],
            &["creation", "update", "deletion"],
            Some(app_bypass(42)),
        );
        let details = BTreeMap::from([
            (
                28_280_056,
                ruleset_detail(28_280_056, &["~DEFAULT_BRANCH"], &[], None),
            ),
            (28_451_160, candidate),
        ]);
        let (checks, _) = run_ruleset_checks(list.clone(), details, BTreeMap::new());
        assert_eq!(check_status(&checks, "queue_branch_rules"), PASSED);
        assert_eq!(check_status(&checks, "base_bypass"), RESTRICTED);

        let candidate_without_bypass = ruleset_detail(
            28_451_160,
            &["refs/heads/mergespan/queue/**"],
            &["creation", "update", "deletion"],
            None,
        );
        let details = BTreeMap::from([
            (
                28_280_056,
                ruleset_detail(
                    28_280_056,
                    &["~DEFAULT_BRANCH"],
                    &[],
                    Some(serde_json::json!([])),
                ),
            ),
            (28_451_160, candidate_without_bypass),
        ]);
        let (checks, _) = run_ruleset_checks(list.clone(), details, BTreeMap::new());
        assert_eq!(check_status(&checks, "queue_branch_rules"), RESTRICTED);
        assert_eq!(check_status(&checks, "base_bypass"), PASSED);
    }

    #[test]
    fn ruleset_no_match_is_failed_only_without_partial_evidence() {
        let list = vec![serde_json::json!([ruleset_list_entry(
            28_280_056,
            "Repository",
            "branch",
            "active"
        )])];
        let details = BTreeMap::from([(
            28_280_056,
            ruleset_detail(
                28_280_056,
                &["~DEFAULT_BRANCH"],
                &[],
                Some(serde_json::json!([])),
            ),
        )]);
        let (checks, _) = run_ruleset_checks(list, details, BTreeMap::new());
        assert_eq!(check_status(&checks, "queue_branch_rules"), FAILED);
        assert_eq!(check_status(&checks, "base_bypass"), PASSED);
        assert!(checks
            .iter()
            .find(|check| check.id == "queue_branch_rules")
            .unwrap()
            .detail
            .contains("No active branch ruleset"));

        let list = vec![serde_json::json!([ruleset_list_entry(
            28_451_160,
            "Repository",
            "branch",
            "active"
        )])];
        let (checks, _) =
            run_ruleset_checks(list, BTreeMap::new(), BTreeMap::from([(28_451_160, 403)]));
        assert_eq!(check_status(&checks, "queue_branch_rules"), RESTRICTED);
        assert_ne!(check_status(&checks, "queue_branch_rules"), FAILED);
    }

    #[test]
    fn base_no_match_is_failed_when_details_are_conclusive() {
        let list = vec![serde_json::json!([ruleset_list_entry(
            28_451_160,
            "Repository",
            "branch",
            "active"
        )])];
        let details = BTreeMap::from([(
            28_451_160,
            ruleset_detail(
                28_451_160,
                &["refs/heads/mergespan/queue/**"],
                &["creation", "update", "deletion"],
                Some(app_bypass(42)),
            ),
        )]);
        let (checks, calls) = run_ruleset_checks(list, details, BTreeMap::new());
        assert_eq!(check_status(&checks, "queue_branch_rules"), PASSED);
        assert_eq!(check_status(&checks, "base_bypass"), FAILED);
        let base = checks
            .iter()
            .find(|check| check.id == "base_bypass")
            .unwrap();
        assert!(
            base.detail.contains("active repository ruleset matches"),
            "{}",
            base.detail
        );
        assert!(calls.iter().any(|call| call == "detail:28451160"));
    }

    #[test]
    fn ruleset_list_pagination_and_inherited_rulesets_are_used() {
        let list_pages = vec![
            serde_json::json!([ruleset_list_entry(
                28_280_056,
                "Organization",
                "branch",
                "active"
            )]),
            serde_json::json!([ruleset_list_entry(
                28_451_160,
                "Repository",
                "branch",
                "active"
            )]),
        ];
        let details = BTreeMap::from([
            (
                28_280_056,
                ruleset_detail(
                    28_280_056,
                    &["~DEFAULT_BRANCH"],
                    &[],
                    Some(serde_json::json!([])),
                ),
            ),
            (
                28_451_160,
                ruleset_detail(
                    28_451_160,
                    &["refs/heads/mergespan/queue/**"],
                    &["creation", "update", "deletion"],
                    Some(app_bypass(42)),
                ),
            ),
        ]);
        let (checks, calls) = run_ruleset_checks(list_pages, details, BTreeMap::new());
        assert_eq!(check_status(&checks, "queue_branch_rules"), PASSED);
        assert_eq!(check_status(&checks, "base_bypass"), PASSED);
        assert!(calls.iter().any(|call| call == "list:2"));
    }

    #[test]
    fn ruleset_detail_without_conditions_is_unknown_not_green() {
        let list = vec![serde_json::json!([ruleset_list_entry(
            28_451_160,
            "Repository",
            "branch",
            "active"
        )])];
        let mut detail = ruleset_detail(
            28_451_160,
            &["refs/heads/mergespan/queue/**"],
            &["creation", "update", "deletion"],
            Some(app_bypass(42)),
        );
        detail.as_object_mut().unwrap().remove("conditions");
        let details = BTreeMap::from([(28_451_160, detail)]);
        let (checks, _) = run_ruleset_checks(list, details, BTreeMap::new());
        assert_eq!(check_status(&checks, "queue_branch_rules"), UNKNOWN);
        assert_eq!(
            check_status(&checks, "base_bypass"),
            UNKNOWN,
            "missing conditions are missing evidence, not a conclusive base no-match"
        );
    }

    fn encode_config(source: &str) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = source.as_bytes();
        let mut encoded = String::new();
        for chunk in bytes.chunks(3) {
            let first = chunk[0] as u32;
            let second = chunk.get(1).copied().unwrap_or(0) as u32;
            let third = chunk.get(2).copied().unwrap_or(0) as u32;
            let value = (first << 16) | (second << 8) | third;
            encoded.push(TABLE[((value >> 18) & 63) as usize] as char);
            encoded.push(TABLE[((value >> 12) & 63) as usize] as char);
            encoded.push(if chunk.len() > 1 {
                TABLE[((value >> 6) & 63) as usize] as char
            } else {
                '='
            });
            encoded.push(if chunk.len() > 2 {
                TABLE[(value & 63) as usize] as char
            } else {
                '='
            });
        }
        encoded
    }

    const DEFAULT_CONFIG_CONTENT: &str = "YmFzZSA9ICJtYWluIgpxdWV1ZV9sYWJlbCA9ICJxdWV1ZSIKdXJnZW50X2xhYmVsID0gInVyZ2VudCIKcmVxdWlyZWRfY2hlY2tzID0gWyJ2ZXJpZnkgLyBmYXN0Il0KdGltZW91dF9taW51dGVzID0gNjAKc2FtZV9yZXBvX29ubHkgPSB0cnVlCg==";

    #[derive(Default)]
    struct FakeTransport {
        inherited_rule_on_next_page: bool,
        metadata_status: Option<u16>,
        config_status: Option<u16>,
        config_content: Option<String>,
        ruleset_status: Option<u16>,
        rules_branch_status: Option<u16>,
        inferred_check: Option<&'static str>,
        inferred_integration: Option<u64>,
        inferred_check_on_next_page: bool,
        default_branch: Option<&'static str>,
        /// Branch served by the branch and rules routes; defaults to `main`.
        served_branch: Option<&'static str>,
        branch_status: Option<u16>,
        tree_status: Option<u16>,
        tree_truncated: bool,
        tree_has_config: bool,
        calls: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    }

    impl mergespan_github::api::Transport for FakeTransport {
        async fn send(
            &self,
            request: mergespan_github::api::TransportRequest,
        ) -> Result<mergespan_github::api::TransportResponse, mergespan_github::error::TransportError>
        {
            let url = request.url.clone();
            self.calls.borrow_mut().push(url.clone());
            let status = if url.ends_with("/repos/acme/demo") {
                self.metadata_status
            } else if url.contains("/contents/.github/mergespan.toml") {
                self.config_status
            } else if url.contains("/repos/acme/demo/rulesets?") {
                self.ruleset_status
            } else if url.contains(&format!(
                "/rules/branches/{}",
                self.served_branch.unwrap_or("main")
            )) {
                self.rules_branch_status
            } else if url.contains(&format!(
                "/branches/{}",
                self.served_branch.unwrap_or("main")
            )) {
                self.branch_status
            } else {
                None
            };
            if let Some(status) = status {
                return Ok(mergespan_github::api::TransportResponse {
                    status,
                    headers: Vec::new(),
                    body: br#"{"message":"Repository evidence unavailable"}"#.to_vec(),
                });
            }
            if url.contains("/git/trees/") {
                let requested = url.rsplit('/').next().unwrap();
                let a = "a".repeat(40);
                let github_tree = "b".repeat(40);
                let body = if requested == a {
                    if self.tree_truncated {
                        serde_json::json!({"sha": a, "truncated": true, "tree": []})
                    } else {
                        serde_json::json!({
                            "sha": a,
                            "truncated": false,
                            "tree": [{
                                "path": ".github",
                                "mode": "040000",
                                "type": "tree",
                                "sha": github_tree
                            }]
                        })
                    }
                } else if requested == github_tree {
                    let tree = if self.tree_has_config {
                        vec![serde_json::json!({
                            "path": "mergespan.toml",
                            "mode": "100644",
                            "type": "blob",
                            "sha": "c".repeat(40)
                        })]
                    } else {
                        Vec::new()
                    };
                    serde_json::json!({"sha": github_tree, "truncated": false, "tree": tree})
                } else {
                    return Ok(mergespan_github::api::TransportResponse {
                        status: 404,
                        headers: Vec::new(),
                        body: br#"{"message":"Not Found"}"#.to_vec(),
                    });
                };
                return Ok(mergespan_github::api::TransportResponse {
                    status: self.tree_status.unwrap_or(200),
                    headers: Vec::new(),
                    body: serde_json::to_vec(&body).unwrap(),
                });
            }
            let mut headers = Vec::new();
            let body = if url.ends_with("/app") {
                serde_json::json!({
                    "id": 42,
                    "permissions": {
                        "contents": "write",
                        "pull_requests": "write",
                        "issues": "write",
                        "checks": "write",
                        "actions": "write",
                        "metadata": "read"
                    },
                    "events": ["push", "pull_request", "check_run", "check_suite", "workflow_run", "issue_comment"]
                })
            } else if url.contains("/app/installations/11/access_tokens") {
                serde_json::json!({"token": "installation-token", "expires_at": "", "permissions": {}, "repository_selection": "selected"})
            } else if url.ends_with("/repos/acme/demo") {
                serde_json::json!({
                    "default_branch": self.default_branch.unwrap_or("main"),
                    "allow_squash_merge": true
                })
            } else if url.contains("/contents/.github/mergespan.toml") {
                serde_json::json!({
                    "type": "file",
                    "encoding": "base64",
                    "content": self.config_content.as_deref().unwrap_or(DEFAULT_CONFIG_CONTENT),
                    "sha": "file-sha",
                    "path": ".github/mergespan.toml",
                    "size": 1
                })
            } else if url.contains(&format!(
                "/rules/branches/{}",
                self.served_branch.unwrap_or("main")
            )) && url.contains("page=2")
            {
                if self.inferred_check_on_next_page {
                    serde_json::json!([{
                        "type": "required_status_checks",
                        "parameters": {
                            "required_status_checks": [{
                                "context": self.inferred_check.unwrap_or("verify / fast"),
                                "integration_id": self.inferred_integration.unwrap_or(15368)
                            }],
                            "strict_required_status_checks_policy": false
                        }
                    }])
                } else {
                    serde_json::json!([{
                        "type": "pull_request",
                        "parameters": {"allowed_merge_methods": ["merge"]}
                    }])
                }
            } else if url.contains(&format!(
                "/rules/branches/{}",
                self.served_branch.unwrap_or("main")
            )) {
                if self.inherited_rule_on_next_page {
                    headers.push((
                        "Link".into(),
                        format!("<https://api.github.com/repos/acme/demo/rules/branches/{}?page=2>; rel=\"next\"", self.served_branch.unwrap_or("main")),
                    ));
                }
                let mut required = vec![serde_json::json!({
                    "context": "mergespan",
                    "integration_id": 42
                })];
                if let Some(name) = self.inferred_check {
                    required.push(serde_json::json!({
                        "context": name,
                        "integration_id": self.inferred_integration.unwrap_or(15368)
                    }));
                }
                serde_json::json!([{
                    "type": "pull_request",
                    "parameters": {"allowed_merge_methods": ["squash"]}
                }, {
                    "type": "required_status_checks",
                    "parameters": {
                        "required_status_checks": required,
                        "strict_required_status_checks_policy": false
                    }
                }])
            } else if url.contains(&format!(
                "/branches/{}",
                self.served_branch.unwrap_or("main")
            )) {
                serde_json::json!({"commit": {"sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}})
            } else if url.contains("/commits/") && url.contains("/check-runs") {
                serde_json::json!({
                    "total_count": 1,
                    "check_runs": [{
                        "id": 1,
                        "name": "verify / fast",
                        "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "status": "completed",
                        "conclusion": "success",
                        "app": {"id": 15368}
                    }]
                })
            } else {
                return Ok(mergespan_github::api::TransportResponse {
                    status: 403,
                    headers: Vec::new(),
                    body: br#"{"message":"Forbidden"}"#.to_vec(),
                });
            };
            Ok(mergespan_github::api::TransportResponse {
                status: 200,
                headers,
                body: serde_json::to_vec(&body).unwrap(),
            })
        }
    }

    struct FakeSigner;

    impl mergespan_github::auth::Signer for FakeSigner {
        async fn sign_rs256(
            &self,
            _message: &[u8],
        ) -> Result<Vec<u8>, mergespan_github::error::SignerError> {
            Ok(vec![0u8; 256])
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Wake, Waker};
        struct WakeNoop;
        impl Wake for WakeNoop {
            fn wake(self: std::sync::Arc<Self>) {}
        }
        let waker = Waker::from(std::sync::Arc::new(WakeNoop));
        let mut context = Context::from_waker(&waker);
        let mut future = Box::pin(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(value) => return value,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn run_setup_checks(transport: FakeTransport) -> Vec<SetupCheck> {
        run_setup_checks_with_context(
            transport,
            SetupContext {
                base: Some("main".into()),
                required_checks: vec!["verify / fast".into()],
                candidate_shas: vec!["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()],
                checks: Vec::new(),
                drift: None,
            },
        )
    }

    fn run_setup_checks_with_context(
        transport: FakeTransport,
        context: SetupContext,
    ) -> Vec<SetupCheck> {
        let api = mergespan_github::api::GitHubApi::new(transport, FakeSigner);
        let grant = super::super::gateway::RepoGrant {
            user_id: 7,
            installation_id: 11,
            repository_id: 99,
            repo: super::super::gateway::RepoRef::new("acme", "demo"),
            permission: crate::dashboard::policy::Permission::Read,
        };
        block_on(remote_checks(&api, 42, &grant, &context, 1_000))
    }

    #[test]
    fn confirmed_absence_infers_from_rules_or_fails_closed_without_not_enabled() {
        for (transport, expected_config, expected_summary, inference_failed) in [
            (
                FakeTransport {
                    metadata_status: Some(404),
                    config_status: Some(404),
                    ..Default::default()
                },
                "unknown",
                "unknown",
                false,
            ),
            (
                FakeTransport {
                    config_status: Some(403),
                    ..Default::default()
                },
                "unknown",
                "unknown",
                false,
            ),
            (
                FakeTransport {
                    config_status: Some(500),
                    ..Default::default()
                },
                "unknown",
                "unknown",
                false,
            ),
            (
                FakeTransport {
                    config_content: Some("bm90IHRvbWwK".into()),
                    ..Default::default()
                },
                "failed",
                "failed",
                false,
            ),
            (
                FakeTransport {
                    config_status: Some(404),
                    rules_branch_status: Some(403),
                    ..Default::default()
                },
                "failed",
                "failed",
                true,
            ),
            (
                FakeTransport {
                    config_status: Some(404),
                    ..Default::default()
                },
                "failed",
                "failed",
                true,
            ),
            (
                FakeTransport {
                    ruleset_status: Some(404),
                    ..Default::default()
                },
                "passed",
                "restricted",
                false,
            ),
        ] {
            let checks = run_setup_checks(transport);
            assert_eq!(check_status(&checks, "repository_config"), expected_config);
            let config = checks
                .iter()
                .find(|check| check.id == "repository_config")
                .unwrap();
            assert_ne!(config.status, NOT_ENABLED);
            if inference_failed {
                assert!(config.status == FAILED);
                assert!(
                    config.remediation.contains("ruleset")
                        && config.remediation.contains(".github/mergespan.toml"),
                    "{}",
                    config.remediation
                );
            }
            let local = SetupCheck::new("config_loaded", "Queue configuration", PASSED, "", "");
            let view = combine(1, false, checks, vec![local]);
            assert_eq!(view.summary, expected_summary);
            assert!(view.checks.iter().any(|check| check.id == "config_loaded"));
        }
    }

    #[test]
    fn absent_file_infers_actual_checks_from_all_rule_pages() {
        let checks = run_setup_checks(FakeTransport {
            config_status: Some(404),
            inherited_rule_on_next_page: true,
            inferred_check_on_next_page: true,
            inferred_check: Some("verify / fast"),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, PASSED, "{}", config.detail);
        assert!(config.detail.contains("inferred"), "{}", config.detail);
        assert!(
            config.detail.contains("active branch rules"),
            "{}",
            config.detail
        );
        assert!(
            config.detail.contains("verify / fast"),
            "the actual inferred check must be reported: {}",
            config.detail
        );
        assert_eq!(
            check_status(&checks, "required_checks_observed"),
            PASSED,
            "inferred checks are compared with recent Actions evidence"
        );
    }

    #[test]
    fn setup_context_public_payload_carries_optional_drift() {
        let context = SetupContext {
            base: Some("main".into()),
            required_checks: vec!["ci".into()],
            candidate_shas: Vec::new(),
            checks: Vec::new(),
            drift: Some(DriftView {
                bound: "main".into(),
                current: "trunk".into(),
                at_ms: 1_000,
            }),
        };
        let value = serde_json::to_value(&context).unwrap();
        assert_eq!(value["drift"]["bound"], "main");
        assert_eq!(value["drift"]["current"], "trunk");
        let parsed: SetupContext = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.drift, context.drift);

        // Older gateway payloads omit the field and still decode.
        let old = serde_json::json!({
            "base": "main",
            "required_checks": ["ci"],
            "candidate_shas": [],
            "checks": []
        });
        let parsed: SetupContext = serde_json::from_value(old).unwrap();
        assert!(parsed.drift.is_none());
    }

    #[test]
    fn setup_rejects_a_bound_base_that_differs_from_the_repository_default() {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let checks = run_setup_checks(FakeTransport {
            config_status: Some(404),
            default_branch: Some("trunk"),
            served_branch: Some("main"),
            inferred_check: Some("verify / fast"),
            calls: std::rc::Rc::clone(&calls),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, FAILED, "{}", config.detail);
        assert!(config.detail.contains("`main`"), "{}", config.detail);
        assert!(config.detail.contains("`trunk`"), "{}", config.detail);
        assert!(
            config.remediation.contains("never rebinds"),
            "{}",
            config.remediation
        );
        let calls = calls.borrow();
        // The old bound ref may still exist and is read, but the mismatch is
        // reported rather than silently following the new default.
        assert!(
            calls.iter().any(|url| url.contains("/branches/main")),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|url| url.contains("/branches/trunk")),
            "setup must not follow the repository default in place: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|url| url.contains("/contents/.github/mergespan.toml")
                    && url.contains("ref=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")),
            "the file lookup must use the exact base commit, not a branch name: {calls:?}"
        );
    }

    #[test]
    fn setup_resolves_an_implicit_base_from_the_verified_repository_default() {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let checks = run_setup_checks_with_context(
            FakeTransport {
                config_status: Some(404),
                default_branch: Some("trunk"),
                served_branch: Some("trunk"),
                inferred_check: Some("verify / fast"),
                calls: std::rc::Rc::clone(&calls),
                ..Default::default()
            },
            SetupContext {
                base: None,
                required_checks: vec!["verify / fast".into()],
                candidate_shas: vec!["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()],
                checks: Vec::new(),
                drift: None,
            },
        );
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, PASSED, "{}", config.detail);
        assert!(config.detail.contains("inferred"), "{}", config.detail);
        let calls = calls.borrow();
        assert!(
            calls.iter().any(|url| url.contains("/branches/trunk")),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|url| url.contains("/branches/main")),
            "no implicit main guess: {calls:?}"
        );
    }

    #[test]
    fn setup_toml_uses_verified_master_and_rejects_an_explicit_main() {
        for bound in [None, Some("master")] {
            for explicit in [false, true] {
                let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
                let source = if explicit {
                    "base = 'main'\nrequired_checks = ['verify / fast']\nsame_repo_only = true"
                } else {
                    "required_checks = ['verify / fast']\nsame_repo_only = true"
                };
                let checks = run_setup_checks_with_context(
                    FakeTransport {
                        config_content: Some(encode_config(source)),
                        default_branch: Some("master"),
                        served_branch: Some("master"),
                        calls: calls.clone(),
                        ..Default::default()
                    },
                    SetupContext {
                        base: bound.map(str::to_owned),
                        required_checks: Vec::new(),
                        candidate_shas: Vec::new(),
                        checks: Vec::new(),
                        drift: None,
                    },
                );
                let config = checks
                    .iter()
                    .find(|check| check.id == "repository_config")
                    .unwrap();
                assert_eq!(
                    config.status,
                    if explicit { FAILED } else { PASSED },
                    "{}",
                    config.detail
                );
                if explicit {
                    assert!(
                        config.detail.contains("`main`") && config.detail.contains("`master`"),
                        "{}",
                        config.detail
                    );
                }
                let calls = calls.borrow();
                assert!(calls.iter().any(|url| url.ends_with("/contents/.github/mergespan.toml?ref=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")), "{calls:?}");
                assert!(
                    calls
                        .iter()
                        .any(|url| url.contains("/rules/branches/master")),
                    "{calls:?}"
                );
                assert!(
                    !calls.iter().any(|url| url.contains("/branches/main")),
                    "{calls:?}"
                );
                if !explicit {
                    assert_eq!(check_status(&checks, "required_checks_observed"), PASSED);
                }
            }
        }
    }

    #[test]
    fn setup_does_not_guess_main_when_the_implicit_default_is_unreadable() {
        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let checks = run_setup_checks_with_context(
            FakeTransport {
                metadata_status: Some(500),
                calls: std::rc::Rc::clone(&calls),
                ..Default::default()
            },
            SetupContext {
                base: None,
                required_checks: vec!["verify / fast".into()],
                candidate_shas: Vec::new(),
                checks: Vec::new(),
                drift: None,
            },
        );
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, UNKNOWN, "{}", config.detail);
        assert!(
            config.detail.contains("does not guess `main`"),
            "{}",
            config.detail
        );
        assert!(
            !config.remediation.contains("explicit base"),
            "{}",
            config.remediation
        );
        assert!(
            !calls
                .borrow()
                .iter()
                .any(|url| url.contains("/branches/main")),
            "must not read main without verified metadata: {:?}",
            calls.borrow()
        );
    }

    #[test]
    fn setup_surfaces_an_active_default_branch_drift_hold() {
        let checks = run_setup_checks_with_context(
            FakeTransport {
                served_branch: Some("main"),
                ..Default::default()
            },
            SetupContext {
                base: Some("main".into()),
                required_checks: vec!["verify / fast".into()],
                candidate_shas: Vec::new(),
                checks: Vec::new(),
                drift: Some(DriftView {
                    bound: "main".into(),
                    current: "trunk".into(),
                    at_ms: 1_000,
                }),
            },
        );
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, FAILED, "{}", config.detail);
        assert!(config.detail.contains("`main`"), "{}", config.detail);
        assert!(config.detail.contains("`trunk`"), "{}", config.detail);
        assert!(
            config.remediation.contains("retries every minute"),
            "{}",
            config.remediation
        );
    }

    #[test]
    fn setup_reports_a_missing_main_base_with_the_unsupported_default() {
        let checks = run_setup_checks(FakeTransport {
            branch_status: Some(404),
            default_branch: Some("trunk"),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, FAILED);
        assert!(config.detail.contains("main"), "{}", config.detail);
        assert!(config.detail.contains("trunk"), "{}", config.detail);
        assert!(config.remediation.contains("main"));
    }

    #[test]
    fn setup_does_not_infer_when_the_exact_commit_tree_is_unreadable() {
        let checks = run_setup_checks(FakeTransport {
            config_status: Some(404),
            tree_status: Some(404),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, UNKNOWN, "{}", config.detail);
        assert!(
            config.detail.contains("absence could not be proven"),
            "{}",
            config.detail
        );
        assert!(config.remediation.contains("does not infer"));
    }

    #[test]
    fn setup_does_not_infer_from_a_truncated_commit_tree() {
        let checks = run_setup_checks(FakeTransport {
            config_status: Some(404),
            tree_truncated: true,
            inferred_check: Some("verify / fast"),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, FAILED, "{}", config.detail);
        assert!(
            config.detail.contains("could not prove the file absent"),
            "{}",
            config.detail
        );
    }

    #[test]
    fn absent_file_with_a_foreign_bound_check_is_a_visible_failure() {
        let checks = run_setup_checks(FakeTransport {
            config_status: Some(404),
            inferred_check: Some("ci"),
            inferred_integration: Some(9999),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, FAILED);
        assert!(
            config.detail.contains("not GitHub Actions") && config.detail.contains("9999"),
            "{}",
            config.detail
        );
        assert!(config.remediation.contains("branch ruleset"));
        assert!(config.remediation.contains(".github/mergespan.toml"));
    }

    #[test]
    fn absent_file_without_useful_checks_names_the_reason_and_fix() {
        let checks = run_setup_checks(FakeTransport {
            config_status: Some(404),
            ..Default::default()
        });
        let config = checks
            .iter()
            .find(|check| check.id == "repository_config")
            .unwrap();
        assert_eq!(config.status, FAILED);
        assert!(
            config.detail.contains("other than MergeSpan"),
            "{}",
            config.detail
        );
        assert!(config.remediation.contains("branch ruleset"));
        assert!(config.remediation.contains(".github/mergespan.toml"));
    }

    #[test]
    fn remote_checks_use_existing_credentials_and_never_false_green() {
        let checks = run_setup_checks(FakeTransport::default());
        let by_id = |id: &str| checks.iter().find(|check| check.id == id).unwrap();
        assert_eq!(by_id("app_permissions").status, PASSED);
        assert_eq!(by_id("app_events").status, PASSED);
        assert_eq!(by_id("repository_config").status, PASSED);
        assert_eq!(by_id("required_checks_observed").status, PASSED);
        assert_eq!(by_id("base_rules").status, PASSED);
        // A 403 on rulesets is restricted, with an explanation, not a false pass.
        assert_eq!(by_id("queue_branch_rules").status, RESTRICTED);
        assert_eq!(by_id("base_bypass").status, RESTRICTED);
        for check in &checks {
            assert!(!check.detail.contains("installation-token"));
            assert!(!check.remediation.contains("Bearer"));
        }
        let checks = run_setup_checks(FakeTransport {
            inherited_rule_on_next_page: true,
            ..Default::default()
        });
        let base = checks
            .iter()
            .find(|check| check.id == "base_rules")
            .unwrap();
        assert_eq!(base.status, FAILED, "{}", base.detail);
    }

    #[test]
    fn missing_delivery_rows_are_unknown_not_green() {
        let delivery = DeliveryHealth {
            detail: "No delivery attempts are recorded. The current runtime does not write delivery_attempts for new or ignored webhooks, so this is unknown rather than proof that deliveries are healthy; use queue events for current activity.".into(),
            attempts: 0,
            failures: 0,
        };
        let checks = local_checks(None, None, None, &delivery, 1);
        assert_eq!(
            checks
                .iter()
                .find(|check| check.id == "delivery_health")
                .unwrap()
                .status,
            UNKNOWN
        );
        assert_eq!(
            checks
                .iter()
                .find(|check| check.id == "config_loaded")
                .unwrap()
                .status,
            UNKNOWN
        );

        let raw = r#"{"coordinator":{"core":{"manual_pause":{"reason":"operator","actor":"alice","at_ms":1}}}}"#;
        let checks = local_checks(None, None, Some(raw), &delivery, 1);
        assert_eq!(
            checks
                .iter()
                .find(|check| check.id == "manual_controls")
                .unwrap()
                .status,
            FAILED
        );
        assert_eq!(
            checks
                .iter()
                .find(|check| check.id == "safety_pause")
                .unwrap()
                .status,
            PASSED,
            "manual control is not a safety pause"
        );
    }
}
