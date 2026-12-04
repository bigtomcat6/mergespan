//! Required-check evaluation and check-run reconciliation helpers.
//!
//! Required-check evaluation is intentionally fail-closed: any ambiguity in the
//! source app, commit, or page completeness makes `all_passed()` false.

use std::collections::BTreeSet;

use crate::error::Error;
use crate::model::{
    BranchRule, CheckConclusion, CheckRun, CheckRunIdentity, CheckRunUpsert, CreateCheckRun,
    UpdateCheckRun,
};

/// The only app that may produce required checks in v0.1.
pub const GITHUB_ACTIONS_APP_ID: u64 = crate::model::GITHUB_ACTIONS_APP_ID;

/// State of one required check after evaluating GitHub's check runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequiredCheckState {
    /// Completed with a success conclusion.
    Success,
    /// A run exists but is not completed.
    Pending,
    /// A run completed without success.
    Failed,
    /// No run exists for the required name on the exact SHA.
    Missing,
    /// More than one authoritative run was found and they disagree.
    Ambiguous,
}

/// One required check's outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequiredCheckOutcome {
    /// Required check name.
    pub name: String,
    /// Evaluated state.
    pub state: RequiredCheckState,
    /// Check run ID when a run was found.
    pub check_run_id: Option<u64>,
    /// Details URL, when available.
    pub details_url: Option<String>,
    /// Conclusion, when completed.
    pub conclusion: Option<CheckConclusion>,
}

/// Required-check evaluation result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequiredChecksReport {
    /// Whether every page of check runs was received.
    pub complete: bool,
    /// One outcome per required check name, in input order.
    pub checks: Vec<RequiredCheckOutcome>,
}

impl RequiredChecksReport {
    /// Whether all required checks passed and the data is complete.
    pub fn all_passed(&self) -> bool {
        self.complete
            && !self.checks.is_empty()
            && self
                .checks
                .iter()
                .all(|check| matches!(check.state, RequiredCheckState::Success))
    }
}

/// Evaluate required checks against GitHub Actions runs for one exact commit.
///
/// `runs` must be the complete set for the commit (see `list_actions_check_runs`).
/// Required checks must come from the GitHub Actions app, on the exact candidate
/// SHA, and must have a known completion state.
pub fn evaluate_required_checks(
    required: &[String],
    runs: &[CheckRun],
    candidate_sha: &str,
    complete: bool,
) -> Result<RequiredChecksReport, Error> {
    if !crate::validate::is_git_sha(candidate_sha) {
        return Err(Error::InvalidRequest(
            "candidate sha is not a git object id".into(),
        ));
    }
    if required.iter().any(|name| name.trim().is_empty()) {
        return Err(Error::InvalidRequest(
            "required check names must not be empty".into(),
        ));
    }

    let mut checks = Vec::with_capacity(required.len());
    for name in required {
        checks.push(evaluate_one(name, runs, candidate_sha));
    }
    Ok(RequiredChecksReport { complete, checks })
}

fn evaluate_one(name: &str, runs: &[CheckRun], candidate_sha: &str) -> RequiredCheckOutcome {
    let matches: Vec<&CheckRun> = runs
        .iter()
        .filter(|run| {
            run.name == name
                && run.head_sha == candidate_sha
                && run.app.as_ref().map(|app| app.id) == Some(GITHUB_ACTIONS_APP_ID)
        })
        .collect();

    if matches.is_empty() {
        return RequiredCheckOutcome {
            name: name.to_owned(),
            state: RequiredCheckState::Missing,
            check_run_id: None,
            details_url: None,
            conclusion: None,
        };
    }

    let latest = match select_latest(&matches) {
        Ok(run) => run,
        Err(()) => {
            return RequiredCheckOutcome {
                name: name.to_owned(),
                state: RequiredCheckState::Ambiguous,
                check_run_id: None,
                details_url: None,
                conclusion: None,
            };
        }
    };

    let state = if latest.status.is_completed() {
        match latest.conclusion {
            Some(conclusion) if conclusion.is_success() => RequiredCheckState::Success,
            Some(_) | None => RequiredCheckState::Failed,
        }
    } else {
        RequiredCheckState::Pending
    };

    RequiredCheckOutcome {
        name: name.to_owned(),
        state,
        check_run_id: Some(latest.id),
        details_url: latest.details_url.clone(),
        conclusion: latest.conclusion,
    }
}

fn recency(run: &CheckRun) -> Option<&str> {
    run.started_at.as_deref().or(run.completed_at.as_deref())
}

fn select_latest<'a>(matches: &[&'a CheckRun]) -> Result<&'a CheckRun, ()> {
    if matches.len() == 1 {
        return Ok(matches[0]);
    }

    // A queued re-run may have no `started_at` while an older run does. Without
    // a timestamp there is no safe ordering, so fail closed.
    if matches.iter().any(|run| recency(run).is_none()) {
        return Err(());
    }

    let max_started = matches
        .iter()
        .filter_map(|run| recency(run))
        .max()
        .ok_or(())?;
    let candidates: Vec<&'a CheckRun> = matches
        .iter()
        .copied()
        .filter(|run| recency(run) == Some(max_started))
        .collect();

    if candidates.len() == 1 {
        return Ok(candidates[0]);
    }

    // Runs with identical timestamps must agree to be unambiguous. Otherwise the
    // caller must reconcile them manually.
    let first_status = candidates[0].status;
    let first_conclusion = candidates[0].conclusion;
    let agree = candidates
        .iter()
        .all(|run| run.status == first_status && run.conclusion == first_conclusion);
    if !agree {
        return Err(());
    }

    // Same result and timestamp: choose the largest ID. GitHub IDs are
    // monotonically increasing, so this is the most recent write.
    candidates.into_iter().max_by_key(|run| run.id).ok_or(())
}

/// Why required checks could not be inferred from the branch's effective rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequiredChecksInferenceError {
    /// No rule requires status checks on this branch.
    NoRequiredStatusChecks,
    /// Only MergeSpan's own gate check is required, so no external evidence
    /// could ever authorize a merge.
    NoUsefulChecks,
    /// A required context is bound to an integration other than GitHub Actions.
    /// Filtering it out would silently weaken the repository's policy.
    ForeignIntegration {
        context: String,
        integration_id: u64,
    },
    /// The rules response is present but cannot be interpreted safely.
    Invalid(String),
}

impl std::fmt::Display for RequiredChecksInferenceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoRequiredStatusChecks => {
                formatter.write_str("no required_status_checks rule applies to the base branch")
            }
            Self::NoUsefulChecks => formatter.write_str(
                "the required checks contain no check other than MergeSpan's own gate check",
            ),
            Self::ForeignIntegration {
                context,
                integration_id,
            } => write!(
                formatter,
                "required check `{context}` is bound to integration {integration_id}, not GitHub Actions"
            ),
            Self::Invalid(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for RequiredChecksInferenceError {}

/// Collect required check contexts from every effective branch rule.
///
/// Contexts bound to GitHub Actions and explicitly unbound contexts are kept.
/// `mergespan_check` is MergeSpan's own gate and is excluded before integration
/// validation. Any other explicit integration binding is rejected rather than
/// filtered, because dropping a foreign requirement would weaken the policy.
/// Duplicate exact contexts are deduplicated and sorted.
pub fn infer_required_checks(
    rules: &[BranchRule],
    mergespan_check: &str,
) -> Result<Vec<String>, RequiredChecksInferenceError> {
    if mergespan_check.trim().is_empty() {
        return Err(RequiredChecksInferenceError::Invalid(
            "MergeSpan check name is empty".into(),
        ));
    }

    let mut checks = BTreeSet::new();
    let mut saw_required_rule = false;
    for rule in rules
        .iter()
        .filter(|rule| rule.kind == "required_status_checks")
    {
        saw_required_rule = true;
        let entries = rule
            .parameters
            .get("required_status_checks")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                RequiredChecksInferenceError::Invalid(
                    "a required_status_checks rule has no required_status_checks list".into(),
                )
            })?;
        for entry in entries {
            let Some(object) = entry.as_object() else {
                return Err(RequiredChecksInferenceError::Invalid(
                    "a required status check entry is not an object".into(),
                ));
            };
            let Some(context) = object.get("context").and_then(serde_json::Value::as_str) else {
                return Err(RequiredChecksInferenceError::Invalid(
                    "a required status check entry has no context".into(),
                ));
            };
            if context.trim().is_empty() {
                return Err(RequiredChecksInferenceError::Invalid(
                    "a required status check context is empty".into(),
                ));
            }
            if context == mergespan_check {
                continue;
            }
            match object.get("integration_id") {
                None | Some(serde_json::Value::Null) => {}
                Some(value) => {
                    let integration_id = value
                        .as_u64()
                        .filter(|integration_id| *integration_id != 0)
                        .ok_or_else(|| {
                            RequiredChecksInferenceError::Invalid(format!(
                                "required check `{context}` has an invalid integration_id"
                            ))
                        })?;
                    if integration_id != GITHUB_ACTIONS_APP_ID {
                        return Err(RequiredChecksInferenceError::ForeignIntegration {
                            context: context.to_owned(),
                            integration_id,
                        });
                    }
                }
            }
            checks.insert(context.to_owned());
        }
    }

    if !saw_required_rule {
        return Err(RequiredChecksInferenceError::NoRequiredStatusChecks);
    }
    if checks.is_empty() {
        return Err(RequiredChecksInferenceError::NoUsefulChecks);
    }
    Ok(checks.into_iter().collect())
}

/// Reconcile a prior check run after a crash.
///
/// Returns `Some(id)` when exactly one prior write matches, `None` when none
/// match, and [`Error::Ambiguous`] when more than one matches.
pub fn reconcile_check_run_id(
    runs: &[CheckRun],
    identity: &CheckRunIdentity,
) -> Result<Option<u64>, Error> {
    identity.validate()?;
    let mut matches: Vec<u64> = runs
        .iter()
        .filter(|run| {
            run.head_sha == identity.head_sha
                && run.name == identity.name
                && run.app.as_ref().map(|app| app.id) == Some(identity.app_id)
                && identity
                    .external_id
                    .as_ref()
                    .map(|external_id| run.external_id.as_deref() == Some(external_id.as_str()))
                    .unwrap_or(true)
        })
        .map(|run| run.id)
        .collect();

    matches.sort_unstable();
    matches.dedup();

    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches[0])),
        _ => Err(Error::Ambiguous(format!(
            "multiple check runs match identity `{}`: {:?}",
            identity.name, matches
        ))),
    }
}

/// Turn a desired check run into a create or update request.
pub fn plan_check_run_upsert(
    previous_check_run_id: Option<u64>,
    desired: &CreateCheckRun,
) -> Result<CheckRunUpsert, Error> {
    desired.validate()?;
    match previous_check_run_id {
        None => Ok(CheckRunUpsert::Create(desired.clone())),
        Some(check_run_id) => {
            if check_run_id == 0 {
                return Err(Error::InvalidRequest("check run id is zero".into()));
            }
            Ok(CheckRunUpsert::Update {
                check_run_id,
                update: UpdateCheckRun {
                    status: Some(desired.status),
                    conclusion: desired.conclusion,
                    details_url: desired.details_url.clone(),
                    output: desired.output.clone(),
                    completed_at: None,
                },
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CheckApp, CheckRun, CheckStatus};

    fn run(
        id: u64,
        status: CheckStatus,
        conclusion: Option<CheckConclusion>,
        started_at: Option<&str>,
    ) -> CheckRun {
        CheckRun {
            id,
            name: "build".into(),
            head_sha: "a".repeat(40),
            external_id: None,
            status,
            conclusion,
            started_at: started_at.map(str::to_owned),
            completed_at: None,
            app: Some(CheckApp {
                id: GITHUB_ACTIONS_APP_ID,
                slug: Some("github-actions".into()),
                name: None,
            }),
            check_suite: None,
            details_url: None,
            output: None,
            pull_requests: Vec::new(),
        }
    }

    #[test]
    fn required_checks_fail_closed_on_wrong_app_or_sha() {
        let required = vec!["build".to_string()];
        let runs = vec![run(
            1,
            CheckStatus::Completed,
            Some(CheckConclusion::Success),
            Some("2026-01-01T00:00:00Z"),
        )];
        let report =
            evaluate_required_checks(&required, &runs, "b".repeat(40).as_str(), true).unwrap();
        assert!(!report.all_passed());
        assert!(matches!(
            report.checks[0].state,
            RequiredCheckState::Missing
        ));
    }

    #[test]
    fn required_checks_pick_latest_run() {
        let required = vec!["build".to_string()];
        let runs = vec![
            run(
                1,
                CheckStatus::Completed,
                Some(CheckConclusion::Failure),
                Some("2026-01-01T00:00:00Z"),
            ),
            run(
                2,
                CheckStatus::Completed,
                Some(CheckConclusion::Success),
                Some("2026-01-01T00:00:01Z"),
            ),
        ];
        let report =
            evaluate_required_checks(&required, &runs, "a".repeat(40).as_str(), true).unwrap();
        assert!(report.all_passed());
    }

    #[test]
    fn required_checks_are_ambiguous_when_latest_runs_disagree() {
        let required = vec!["build".to_string()];
        let runs = vec![
            run(
                1,
                CheckStatus::Completed,
                Some(CheckConclusion::Success),
                Some("2026-01-01T00:00:00Z"),
            ),
            run(
                2,
                CheckStatus::Completed,
                Some(CheckConclusion::Failure),
                Some("2026-01-01T00:00:00Z"),
            ),
        ];
        let report =
            evaluate_required_checks(&required, &runs, "a".repeat(40).as_str(), true).unwrap();
        assert!(!report.all_passed());
        assert!(matches!(
            report.checks[0].state,
            RequiredCheckState::Ambiguous
        ));
    }

    #[test]
    fn pending_run_is_not_success() {
        let required = vec!["build".to_string()];
        let runs = vec![run(
            1,
            CheckStatus::InProgress,
            None,
            Some("2026-01-01T00:00:00Z"),
        )];
        let report =
            evaluate_required_checks(&required, &runs, "a".repeat(40).as_str(), true).unwrap();
        assert!(!report.all_passed());
        assert!(matches!(
            report.checks[0].state,
            RequiredCheckState::Pending
        ));
    }

    #[test]
    fn neutral_and_skipped_do_not_pass() {
        let required = vec!["build".to_string()];
        for conclusion in [CheckConclusion::Neutral, CheckConclusion::Skipped] {
            let runs = vec![run(
                1,
                CheckStatus::Completed,
                Some(conclusion),
                Some("2026-01-01T00:00:00Z"),
            )];
            let report =
                evaluate_required_checks(&required, &runs, "a".repeat(40).as_str(), true).unwrap();
            assert!(!report.all_passed(), "{conclusion:?} must not pass");
        }
    }

    #[test]
    fn untimestamped_duplicate_makes_checks_ambiguous() {
        let required = vec!["build".to_string()];
        let runs = vec![
            run(
                1,
                CheckStatus::Completed,
                Some(CheckConclusion::Success),
                Some("2026-01-01T00:00:00Z"),
            ),
            run(2, CheckStatus::InProgress, None, None),
        ];
        let report =
            evaluate_required_checks(&required, &runs, "a".repeat(40).as_str(), true).unwrap();
        assert!(!report.all_passed());
        assert!(matches!(
            report.checks[0].state,
            RequiredCheckState::Ambiguous
        ));
    }

    #[test]
    fn incomplete_pagination_fails_closed() {
        let required = vec!["build".to_string()];
        let runs = vec![run(
            1,
            CheckStatus::Completed,
            Some(CheckConclusion::Success),
            Some("2026-01-01T00:00:00Z"),
        )];
        let report =
            evaluate_required_checks(&required, &runs, "a".repeat(40).as_str(), false).unwrap();
        assert!(!report.all_passed());
    }

    fn required_rule(entries: serde_json::Value) -> BranchRule {
        BranchRule {
            kind: "required_status_checks".into(),
            parameters: serde_json::json!({ "required_status_checks": entries }),
        }
    }

    #[test]
    fn inference_collects_all_pages_and_dedupes_exact_contexts() {
        let rules = vec![
            required_rule(serde_json::json!([
                {"context": "ci", "integration_id": GITHUB_ACTIONS_APP_ID},
                {"context": "mergespan", "integration_id": 42}
            ])),
            BranchRule {
                kind: "pull_request".into(),
                parameters: serde_json::json!({}),
            },
            required_rule(serde_json::json!([
                {"context": "lint"},
                {"context": "ci", "integration_id": GITHUB_ACTIONS_APP_ID}
            ])),
        ];
        assert_eq!(
            infer_required_checks(&rules, "mergespan").unwrap(),
            vec!["ci".to_string(), "lint".to_string()]
        );
    }

    #[test]
    fn inference_excludes_mergespan_before_integration_validation() {
        let rules = vec![required_rule(serde_json::json!([
            {"context": "mergespan", "integration_id": 999}
        ]))];
        assert_eq!(
            infer_required_checks(&rules, "mergespan"),
            Err(RequiredChecksInferenceError::NoUsefulChecks)
        );
    }

    #[test]
    fn inference_rejects_foreign_or_invalid_requirements() {
        for (entries, expected) in [
            (
                serde_json::json!([{"context": "ci", "integration_id": 1234}]),
                RequiredChecksInferenceError::ForeignIntegration {
                    context: "ci".into(),
                    integration_id: 1234,
                },
            ),
            (
                serde_json::json!([{"context": "ci", "integration_id": 0}]),
                RequiredChecksInferenceError::Invalid(
                    "required check `ci` has an invalid integration_id".into(),
                ),
            ),
            (
                serde_json::json!([{"context": "  ", "integration_id": null}]),
                RequiredChecksInferenceError::Invalid(
                    "a required status check context is empty".into(),
                ),
            ),
        ] {
            assert_eq!(
                infer_required_checks(&[required_rule(entries)], "mergespan"),
                Err(expected)
            );
        }
    }

    #[test]
    fn inference_fails_closed_without_a_useful_rule_or_list() {
        assert_eq!(
            infer_required_checks(&[], "mergespan"),
            Err(RequiredChecksInferenceError::NoRequiredStatusChecks)
        );
        assert_eq!(
            infer_required_checks(
                &[BranchRule {
                    kind: "required_status_checks".into(),
                    parameters: serde_json::json!({}),
                }],
                "mergespan"
            ),
            Err(RequiredChecksInferenceError::Invalid(
                "a required_status_checks rule has no required_status_checks list".into()
            ))
        );
        assert_eq!(
            infer_required_checks(&[required_rule(serde_json::json!([]))], "mergespan"),
            Err(RequiredChecksInferenceError::NoUsefulChecks)
        );
    }

    #[test]
    fn update_patch_carries_state_output_and_clears_stale_details() {
        let desired = CreateCheckRun {
            name: "mergespan".into(),
            head_sha: "a".repeat(40),
            details_url: None,
            external_id: Some("mergespan:42:7:3:aaaa".into()),
            status: CheckStatus::Completed,
            started_at: None,
            conclusion: Some(CheckConclusion::Success),
            output: Some(crate::model::CheckRunOutput {
                title: "Success".into(),
                summary: "Validation passed; merge pending".into(),
                text: None,
            }),
        };
        let CheckRunUpsert::Update { update, .. } =
            plan_check_run_upsert(Some(7001), &desired).unwrap()
        else {
            panic!("expected update");
        };
        let body = serde_json::to_value(&update).unwrap();
        assert_eq!(body["status"], "completed");
        assert_eq!(body["conclusion"], "success");
        assert_eq!(body["output"]["title"], "Success");
        assert_eq!(
            body["output"]["summary"],
            "Validation passed; merge pending"
        );
        assert!(
            body.get("details_url").is_some(),
            "a stale link is cleared with an explicit null: {body}"
        );
        assert!(body["details_url"].is_null());

        let mut failed = desired;
        failed.details_url = Some("https://ci.example/run/1".into());
        failed.conclusion = Some(CheckConclusion::Failure);
        failed.output = Some(crate::model::CheckRunOutput {
            title: "Failure".into(),
            summary: "required check `build` failed".into(),
            text: None,
        });
        let CheckRunUpsert::Update { update, .. } =
            plan_check_run_upsert(Some(7001), &failed).unwrap()
        else {
            panic!("expected update");
        };
        let body = serde_json::to_value(&update).unwrap();
        assert_eq!(body["conclusion"], "failure");
        assert_eq!(body["details_url"], "https://ci.example/run/1");
        assert_eq!(body["output"]["summary"], "required check `build` failed");
    }

    #[test]
    fn reconcile_identifies_one_or_many() {
        let mut runs = vec![run(
            1,
            CheckStatus::Completed,
            Some(CheckConclusion::Success),
            None,
        )];
        runs[0].external_id = Some("gen-1".into());
        let identity = CheckRunIdentity {
            app_id: 999,
            name: "build".into(),
            head_sha: "a".repeat(40),
            external_id: Some("gen-1".into()),
        };
        // App ID differs, so no match.
        assert!(reconcile_check_run_id(&runs, &identity).unwrap().is_none());

        let identity = CheckRunIdentity {
            app_id: GITHUB_ACTIONS_APP_ID,
            name: "build".into(),
            head_sha: "a".repeat(40),
            external_id: Some("gen-1".into()),
        };
        assert_eq!(reconcile_check_run_id(&runs, &identity).unwrap(), Some(1));
    }
}
