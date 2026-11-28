//! Required-check evaluation and check-run reconciliation helpers.
//!
//! Required-check evaluation is intentionally fail-closed: any ambiguity in the
//! source app, commit, or page completeness makes `all_passed()` false.

use crate::error::Error;
use crate::model::{
    CheckConclusion, CheckRun, CheckRunIdentity, CheckRunUpsert, CreateCheckRun, UpdateCheckRun,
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
