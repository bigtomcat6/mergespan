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

use mergespan_core::Config;
use mergespan_github::api::{ApiRequest, GitHubApi, Transport, MAX_PAGINATION_PAGES};
use mergespan_github::auth::{Auth, Signer};
use mergespan_github::model::{CreateInstallationTokenRequest, Repo};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::coordinator::CoordinatorState;
use crate::read_model::RepoStateView;
use crate::store::{SqlExecutor, SqlStore, SqlValue, StoreError};

/// Read-only setup check states.
pub const PASSED: &str = "passed";
pub const FAILED: &str = "failed";
pub const UNKNOWN: &str = "unknown";
pub const RESTRICTED: &str = "restricted";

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
        }
    }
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
}

/// Complete setup view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupView {
    pub checked_at_ms: u64,
    /// True when the answer came from the short-lived service cache.
    pub cached: bool,
    /// `passed`, `failed` or `unknown`. `restricted` checks make the summary
    /// unknown, never passed.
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

/// Combine remote and local checks. Failed wins, then unknown/restricted.
pub fn combine(
    checked_at_ms: u64,
    cached: bool,
    mut remote: Vec<SetupCheck>,
    local: Vec<SetupCheck>,
) -> SetupView {
    remote.extend(local);
    let summary = if remote.iter().any(|check| check.status == FAILED) {
        FAILED
    } else if remote
        .iter()
        .any(|check| matches!(check.status.as_str(), UNKNOWN | RESTRICTED))
    {
        UNKNOWN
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

/// Delivery health from the bounded `delivery_attempts` table.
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
                "{attempts} attempts in the last 24h, {failures} failed/ignored; last result `{result}` at {at} ms. Accepted deliveries are not copied into delivery_attempts."
            ),
            None => "No delivery attempts are recorded. delivery_attempts stores only ignored/duplicate/legacy rows, so this is unknown rather than proof that deliveries are healthy.".into(),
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
        if sha.len() == 40
            && sha.chars().all(|ch| ch.is_ascii_hexdigit())
            && !shas.iter().any(|s| s == sha)
        {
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

    let (config_status, config_detail) = match snapshot {
        Some(state) => (
            PASSED,
            format!(
                "Loaded configuration: base `{}`, {} required check(s), same_repo_only={}.",
                state.config.base,
                state.config.required_checks.len(),
                state.config.same_repo_only
            ),
        ),
        None => (
            UNKNOWN,
            "No durable snapshot exists yet; the effective configuration is unknown.".to_owned(),
        ),
    };
    checks.push(SetupCheck::new(
        "config_loaded",
        "Configuration loaded by the queue",
        config_status,
        config_detail,
        "Reconcile once so the base commit's .github/mergespan.toml is read by MergeSpan.",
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

    // Prefer the branch the durable queue actually loaded (the base branch).
    // The repository default branch is only a fallback before the first read.
    let config_ref = context.base.as_deref().or_else(|| {
        repo_body
            .as_ref()
            .and_then(|body| body.default_branch.as_deref())
    });
    let remote_config = match config_ref {
        Some(branch) => match api
            .get_file_bytes(&repo, ".github/mergespan.toml", Some(branch), &auth)
            .await
        {
            Ok(bytes) => Some(ConfigOutcome::parse(&bytes)),
            Err(error) if error.status() == Some(404) => Some(ConfigOutcome {
                valid: false,
                config: fallback_config(),
                reason: "the file is missing on the base branch",
            }),
            Err(_) => None,
        },
        None => None,
    };
    checks.push(config_check(remote_config.as_ref()));

    let required_checks = remote_config
        .as_ref()
        .filter(|config| config.valid)
        .map(|config| config.config.required_checks.clone())
        .filter(|checks| !checks.is_empty())
        .unwrap_or_else(|| context.required_checks.clone());
    let base = remote_config
        .as_ref()
        .filter(|config| config.valid)
        .map(|config| config.config.base.clone())
        .or_else(|| context.base.clone());

    checks.push(
        required_checks_check(
            api,
            &repo,
            &auth,
            &required_checks,
            context,
            base.as_deref(),
        )
        .await,
    );

    let branch_rules = match base.as_deref() {
        Some(base) => match ApiRequest::get(rules_branch_path(&repo, base)) {
            Ok(request) => api
                .paginate(request, &auth, MAX_PAGINATION_PAGES, |page: Vec<Rule>| page)
                .await
                .ok(),
            Err(_) => None,
        },
        None => None,
    };
    checks.push(base_rules_check(
        branch_rules.as_deref(),
        repo_body.as_ref().and_then(|body| body.allow_squash_merge),
        app_id,
    ));

    let rulesets = api
        .send::<Vec<RulesetSummary>>(
            ApiRequest::get(format!("/repos/{}/{}/rulesets", repo.owner(), repo.name()))
                .expect("validated repository path")
                .with_query("includes_parents", "true")
                .expect("static query")
                .with_query("per_page", "100")
                .expect("static query"),
            &auth,
        )
        .await;
    match rulesets {
        Ok(response) => {
            let mut details = Vec::new();
            let mut queue_detail_failed = false;
            let mut base_detail_failed = false;
            for ruleset in response.body.iter().take(20) {
                let queue_match = ruleset.target == "branch"
                    && ruleset.enforcement == "active"
                    && ruleset_matches(ruleset, "mergespan/queue/probe");
                let base_match = base.as_deref().is_some_and(|base| {
                    ruleset.target == "branch" && ruleset_matches(ruleset, base)
                });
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
                    Ok(response) => details.push((ruleset.clone(), response.body)),
                    Err(_) => {
                        queue_detail_failed |= queue_match;
                        base_detail_failed |= base_match;
                    }
                }
            }
            let queue = queue_rules_check(&details, app_id);
            checks.push(if queue_detail_failed && queue.status == FAILED {
                SetupCheck::new(
                    "queue_branch_rules",
                    "Candidate branch rules",
                    UNKNOWN,
                    "A matching candidate ruleset could not be read in detail, so its bypass list is unknown.",
                    "Recheck when the GitHub API is reachable.",
                )
            } else {
                queue
            });
            let bypass = base_bypass_check(&details, base.as_deref(), branch_rules.as_deref());
            checks.push(if base_detail_failed && bypass.status != FAILED {
                SetupCheck::new(
                    "base_bypass",
                    "Base ruleset bypass list",
                    UNKNOWN,
                    "A matching base ruleset could not be read in detail, so its bypass list is unknown.",
                    "Recheck when the GitHub API is reachable.",
                )
            } else {
                bypass
            });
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
    config: Config,
    reason: &'static str,
}

impl ConfigOutcome {
    fn parse(bytes: &[u8]) -> Self {
        let Ok(source) = std::str::from_utf8(bytes) else {
            return Self {
                valid: false,
                config: fallback_config(),
                reason: "configuration is not UTF-8",
            };
        };
        match Config::from_toml(source) {
            Ok(config) => Self {
                valid: true,
                config,
                reason: "",
            },
            Err(_) => Self {
                valid: false,
                config: fallback_config(),
                reason: "configuration is missing fields or is invalid",
            },
        }
    }
}

fn fallback_config() -> Config {
    Config {
        base: "main".into(),
        queue_label: "queue".into(),
        urgent_label: "urgent".into(),
        required_checks: Vec::new(),
        timeout_minutes: 60,
        same_repo_only: false,
    }
}

fn config_check(config: Option<&ConfigOutcome>) -> SetupCheck {
    match config {
        None => SetupCheck::new(
            "repository_config",
            "Base configuration",
            UNKNOWN,
            "The base branch or .github/mergespan.toml could not be read; configuration is unknown.",
            "Confirm the repository is accessible to the App and the file exists on the base branch.",
        ),
        Some(config) if !config.valid => SetupCheck::new(
            "repository_config",
            "Base configuration",
            FAILED,
            format!(
                ".github/mergespan.toml on the base branch cannot be used: {}.",
                config.reason
            ),
            "Fix the TOML using the mergeSpan README schema, including same_repo_only = true, then merge it to the base branch.",
        ),
        Some(config) if !config.config.same_repo_only => SetupCheck::new(
            "repository_config",
            "Base configuration",
            FAILED,
            format!(
                "same_repo_only is {} on base `{}`; MergeSpan requires true.",
                config.config.same_repo_only, config.config.base
            ),
            "Set same_repo_only = true in .github/mergespan.toml on the base branch.",
        ),
        Some(config) => SetupCheck::new(
            "repository_config",
            "Base configuration",
            PASSED,
            format!(
                "Base `{}` configuration is valid: {} required check(s), same_repo_only=true.",
                config.config.base,
                config.config.required_checks.len()
            ),
            "No action needed.",
        ),
    }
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

#[derive(Clone, Debug, Deserialize)]
struct Rule {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    parameters: Value,
}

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
    /// GitHub omits this field when the caller cannot see the bypass list.
    /// `None` is not the same as an explicit empty list.
    #[serde(default)]
    bypass_actors: Option<Vec<BypassActor>>,
    #[serde(default)]
    rules: Vec<Rule>,
}

#[derive(Clone, Debug, Deserialize)]
struct BypassActor {
    #[serde(default)]
    actor_id: Option<u64>,
    #[serde(default)]
    actor_type: String,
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
        let status = rules
            .iter()
            .find(|rule| rule.kind == "required_status_checks")
            .and_then(|rule| rule.parameters.get("required_status_checks"))
            .and_then(Value::as_array);
        let has_mergespan = status.is_some_and(|checks| {
            checks.iter().any(|check| {
                check.get("context").and_then(Value::as_str) == Some("mergespan")
                    && check.get("integration_id").and_then(Value::as_u64) == Some(app_id)
            })
        });
        if !has_mergespan {
            missing.push("require status check `mergespan` from this App");
        }
        let strict = rules
            .iter()
            .find(|rule| rule.kind == "required_status_checks")
            .and_then(|rule| rule.parameters.get("strict_required_status_checks_policy"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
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

fn queue_rules_check(details: &[(RulesetSummary, RulesetDetail)], app_id: u64) -> SetupCheck {
    let candidates: Vec<&(RulesetSummary, RulesetDetail)> = details
        .iter()
        .filter(|(summary, _)| summary.target == "branch" && summary.enforcement == "active")
        .filter(|(summary, _)| ruleset_matches(summary, "mergespan/queue/probe"))
        .collect();
    if candidates.is_empty() {
        return SetupCheck::new(
            "queue_branch_rules",
            "Candidate branch rules",
            FAILED,
            "No active branch ruleset targets mergespan/queue/**.",
            "Create the documented candidate branch ruleset restricting creation, update and deletion to the MergeSpan App.",
        );
    }
    let mut failures = Vec::new();
    let mut restricted = false;
    for (_, detail) in &candidates {
        let kinds: BTreeSet<&str> = detail.rules.iter().map(|rule| rule.kind.as_str()).collect();
        for required in ["creation", "update", "deletion"] {
            if !kinds.contains(required) {
                failures.push(format!("missing `{required}` rule"));
            }
        }
        match &detail.bypass_actors {
            None => restricted = true,
            Some(actors) => {
                if actors.is_empty() {
                    failures.push(
                        "no App bypass, so MergeSpan cannot update its own candidate branch".into(),
                    );
                }
                for bypass in actors {
                    if bypass.actor_type != "Integration" || bypass.actor_id != Some(app_id) {
                        failures.push("a human or non-MergeSpan bypass actor is present".into());
                    }
                }
            }
        }
    }
    if !failures.is_empty() {
        SetupCheck::new(
            "queue_branch_rules",
            "Candidate branch rules",
            FAILED,
            format!("Candidate branch ruleset issues: {}.", failures.join("; ")),
            "Keep only the MergeSpan App as a bypass and restrict creation, update and deletion of mergespan/queue/**.",
        )
    } else if restricted {
        SetupCheck::new(
            "queue_branch_rules",
            "Candidate branch rules",
            RESTRICTED,
            "The matching candidate ruleset omitted its bypass_actors list, so App-only restriction cannot be proven.",
            "A repository administrator can confirm the bypass list. Do not grant MergeSpan Administration.",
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
    base: Option<&str>,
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
    let matched: Vec<&RulesetDetail> = details
        .iter()
        .filter(|(summary, _)| summary.target == "branch" && ruleset_matches(summary, base))
        .map(|(_, detail)| detail)
        .collect();
    if matched.is_empty() {
        return SetupCheck::new(
            "base_bypass",
            "Base ruleset bypass list",
            UNKNOWN,
            if branch_rules.is_some_and(|rules| !rules.is_empty()) {
                "Base branch rules are visible but no matching repository ruleset bypass list was found."
            } else {
                "No matching base ruleset was returned, so a proven empty bypass list is unavailable."
            },
            "Ask a repository administrator to confirm whether an organization-level bypass exists.",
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
    if restricted && bypasses == 0 {
        return SetupCheck::new(
            "base_bypass",
            "Base ruleset bypass list",
            RESTRICTED,
            "The matching base ruleset omitted bypass_actors, so a proven empty list is unavailable.",
            "A repository administrator can confirm the bypass list without granting MergeSpan Administration.",
        );
    }
    if bypasses > 0 {
        SetupCheck::new(
            "base_bypass",
            "Base ruleset bypass list",
            FAILED,
            if human {
                "A bypass actor (including a human actor) is present on the base branch ruleset."
            } else {
                "An App bypass actor is present on the base branch ruleset."
            },
            "Remove every bypass actor from the base ruleset; the documented base policy has no bypass actors.",
        )
    } else {
        SetupCheck::new(
            "base_bypass",
            "Base ruleset bypass list",
            PASSED,
            "No bypass actor is present on the matching base ruleset.",
            "No action needed.",
        )
    }
}
fn ruleset_matches(summary: &RulesetSummary, branch: &str) -> bool {
    let Some(conditions) = summary.conditions.as_ref() else {
        return false;
    };
    let Some(ref_name) = conditions.ref_name.as_ref() else {
        return false;
    };
    let full = format!("refs/heads/{branch}");
    let included = ref_name
        .include
        .iter()
        .any(|pattern| pattern_matches(pattern, &full));
    let excluded = ref_name
        .exclude
        .iter()
        .any(|pattern| pattern_matches(pattern, &full));
    included && !excluded
}

fn pattern_matches(pattern: &str, branch: &str) -> bool {
    if pattern == "~ALL" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix("/**") {
        return branch == prefix || branch.starts_with(&format!("{prefix}/"));
    }
    pattern == branch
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
    fn summary_prefers_failure_then_unknown_then_pass() {
        let pass = SetupCheck::new("a", "A", PASSED, "", "");
        let unknown = SetupCheck::new("b", "B", UNKNOWN, "", "");
        let failed = SetupCheck::new("c", "C", FAILED, "", "");
        assert_eq!(
            combine(1, false, vec![pass.clone()], vec![]).summary,
            PASSED
        );
        assert_eq!(
            combine(1, false, vec![pass.clone(), unknown.clone()], vec![]).summary,
            UNKNOWN
        );
        assert_eq!(
            combine(1, false, vec![pass, unknown, failed], vec![]).summary,
            FAILED
        );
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
        assert!(pattern_matches(
            "refs/heads/mergespan/queue/**",
            "refs/heads/mergespan/queue/17"
        ));
        assert!(pattern_matches("refs/heads/main", "refs/heads/main"));
        assert!(!pattern_matches("refs/heads/main", "refs/heads/main-2"));
        assert!(pattern_matches("~ALL", "refs/heads/anything"));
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
    fn queue_ruleset_needs_app_bypass_and_all_three_restrictions() {
        let summary = |include: &str| RulesetSummary {
            id: 1,
            target: "branch".into(),
            enforcement: "active".into(),
            conditions: Some(RulesetConditions {
                ref_name: Some(RefName {
                    include: vec![include.into()],
                    exclude: vec![],
                }),
            }),
        };
        let detail = |app_only: bool| RulesetDetail {
            bypass_actors: Some(if app_only {
                vec![BypassActor {
                    actor_id: Some(42),
                    actor_type: "Integration".into(),
                }]
            } else {
                vec![BypassActor {
                    actor_id: Some(7),
                    actor_type: "User".into(),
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
        assert_eq!(queue_rules_check(&good, 42).status, PASSED);
        let human = vec![(summary("refs/heads/mergespan/queue/**"), detail(false))];
        assert_eq!(queue_rules_check(&human, 42).status, FAILED);
        let none = vec![(summary("refs/heads/main"), detail(true))];
        assert_eq!(queue_rules_check(&none, 42).status, FAILED);
        let mut omitted = detail(true);
        omitted.bypass_actors = None;
        assert_eq!(
            queue_rules_check(&[(summary("refs/heads/mergespan/queue/**"), omitted)], 42).status,
            RESTRICTED
        );
    }

    #[test]
    fn base_bypass_distinguishes_human_bypass_from_none() {
        let summary = RulesetSummary {
            id: 1,
            target: "branch".into(),
            enforcement: "active".into(),
            conditions: Some(RulesetConditions {
                ref_name: Some(RefName {
                    include: vec!["refs/heads/main".into()],
                    exclude: vec![],
                }),
            }),
        };
        let no_bypass = RulesetDetail {
            bypass_actors: Some(vec![]),
            rules: vec![],
        };
        assert_eq!(
            base_bypass_check(&[(summary.clone(), no_bypass)], Some("main"), None).status,
            PASSED
        );
        let human = RulesetDetail {
            bypass_actors: Some(vec![BypassActor {
                actor_id: Some(7),
                actor_type: "User".into(),
            }]),
            rules: vec![],
        };
        assert_eq!(
            base_bypass_check(&[(summary.clone(), human)], Some("main"), None).status,
            FAILED
        );
        let app_bypass = RulesetDetail {
            bypass_actors: Some(vec![BypassActor {
                actor_id: Some(42),
                actor_type: "Integration".into(),
            }]),
            rules: vec![],
        };
        assert_eq!(
            base_bypass_check(&[(summary.clone(), app_bypass)], Some("main"), None).status,
            FAILED
        );
        let omitted = RulesetDetail {
            bypass_actors: None,
            rules: vec![],
        };
        assert_eq!(
            base_bypass_check(&[(summary, omitted)], Some("main"), None).status,
            RESTRICTED
        );
    }

    struct FakeTransport {
        inherited_rule_on_next_page: bool,
    }

    impl mergespan_github::api::Transport for FakeTransport {
        async fn send(
            &self,
            request: mergespan_github::api::TransportRequest,
        ) -> Result<mergespan_github::api::TransportResponse, mergespan_github::error::TransportError>
        {
            let url = request.url.clone();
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
            } else if url.contains("/rules/branches/main") && url.contains("page=2") {
                serde_json::json!([{
                    "type": "pull_request",
                    "parameters": {"allowed_merge_methods": ["merge"]}
                }])
            } else if url.contains("/rules/branches/main") {
                if self.inherited_rule_on_next_page {
                    headers.push((
                        "Link".into(),
                        "<https://api.github.com/repos/acme/demo/rules/branches/main?page=2>; rel=\"next\"".into(),
                    ));
                }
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
            } else if url.contains("/branches/main") {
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

    #[test]
    fn remote_checks_use_existing_credentials_and_never_false_green() {
        let api = |inherited_rule_on_next_page| {
            mergespan_github::api::GitHubApi::new(
                FakeTransport {
                    inherited_rule_on_next_page,
                },
                FakeSigner,
            )
        };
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
        };
        let checks = block_on(remote_checks(&api(false), 42, &grant, &context, 1_000));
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
        let checks = block_on(remote_checks(&api(true), 42, &grant, &context, 1_000));
        let base = checks
            .iter()
            .find(|check| check.id == "base_rules")
            .unwrap();
        assert_eq!(base.status, FAILED, "{}", base.detail);
    }

    #[test]
    fn missing_delivery_rows_are_unknown_not_green() {
        let delivery = DeliveryHealth {
            detail: "No delivery attempts are recorded. delivery_attempts stores only ignored/duplicate/legacy rows, so this is unknown rather than proof that deliveries are healthy.".into(),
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
