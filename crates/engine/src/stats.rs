//! Bounded queue statistics over retained `queue_events` history.
//!
//! The dashboard asks one repository Durable Object for aggregate numbers. No
//! GitHub call is made: the whole answer is derived from SQLite rows with one
//! indexed window scan and at most one bounded pre-window lookback query.
//!
//! The contract is deliberately conservative:
//!
//! * the main window and lookback share [`MAX_STATS_EVENTS`] raw rows plus
//!   one overflow probe; a dense main window returns `window_too_dense`;
//! * history is retained for [`HISTORY_RETENTION_MS`](crate::coordinator::HISTORY_RETENTION_MS)
//!   (90 days) and a requested window is clipped to that retention floor;
//! * only applied lifecycle rows count as effects. A legacy `source = panel`
//!   acceptance is an intent and is ignored;
//! * every duration has an explicit sample and unknown count, so sparse or
//!   pruned history is visible rather than silently averaged away.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::store::{SqlExecutor, SqlStore, SqlValue, StoreError};

/// Hard cap on rows examined from the main event window.
pub const MAX_STATS_EVENTS: usize = 10_000;
/// Maximum PRs included in the pre-window episode lookback.
pub const MAX_LOOKBACK_PRS: usize = 200;
/// Default dashboard statistics window.
pub const DEFAULT_STATS_WINDOW_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Priority filter selected by the dashboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PriorityFilter {
    #[default]
    All,
    Urgent,
    Normal,
}

impl PriorityFilter {
    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "all" => Self::All,
            "urgent" => Self::Urgent,
            "normal" => Self::Normal,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Urgent => "urgent",
            Self::Normal => "normal",
        }
    }

    fn keeps(self, urgent: bool) -> bool {
        match self {
            Self::All => true,
            Self::Urgent => urgent,
            Self::Normal => !urgent,
        }
    }
}

/// One statistics request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatsQuery {
    pub since_ms: u64,
    pub until_ms: u64,
    pub priority: PriorityFilter,
}

/// Window metadata echoed with the answer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsWindow {
    /// Effective inclusive lower bound (after retention clipping).
    pub since_ms: u64,
    /// Effective exclusive upper bound.
    pub until_ms: u64,
    /// Requested lower bound before retention clipping.
    pub requested_since_ms: u64,
    /// Oldest retained instant (`until_ms - 90 days`).
    pub retention_floor_ms: u64,
    pub priority: PriorityFilter,
}

/// Honest coverage of the scanned history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsCoverage {
    /// `complete` or `window_too_dense`.
    pub state: String,
    /// Main-window rows examined (never more than [`MAX_STATS_EVENTS`]).
    pub sampled_events: u64,
    /// Hard row cap.
    pub cap: u64,
    /// Requested window started before the retention floor and was clipped.
    pub clipped_to_retention: bool,
    /// PRs with a terminal row but no admission in the window/lookback.
    pub unknown_terminals: u64,
    /// Episodes still open at the end of the window.
    pub open_episodes: u64,
    /// Pre-window admissions recovered for episodes that end in the window.
    pub lookback_episodes: u64,
    /// The raw-row or PR bound left some prior histories unresolved.
    pub lookback_truncated: bool,
    /// Wanted prior episodes whose admission could not be recovered inside
    /// the shared raw-row budget. These remain unknown, not zero.
    pub unrecovered_prior_episodes: u64,
}

/// The headline numbers on the home cards.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StatsTotals {
    pub enqueues: u64,
    pub merges: u64,
    pub dequeues: u64,
    pub merge_rate: Option<f64>,
    pub queue_peak: u64,
    pub mean_queue_ms: Option<u64>,
    pub wait_fraction: Option<f64>,
    pub candidate_runs: u64,
    pub candidate_failures: u64,
    pub candidate_failure_rate: Option<f64>,
    pub interrupted_candidates: u64,
    pub base_invalidated_candidates: u64,
    pub wasted_attempts: u64,
    pub merged_episodes: u64,
    pub avg_attempts_per_merged: Option<f64>,
}

/// Distribution statistics for one observation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurationStats {
    pub avg_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub max_ms: Option<u64>,
    pub sample: u64,
    pub unknown: u64,
}

/// Queue and candidate-validation durations.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsDurations {
    pub queue: DurationStats,
    /// Candidate creation (build start) to the checks outcome.
    pub ci: DurationStats,
    /// Per-episode wait share, with the observations that could not be paired.
    pub wait: DurationStats,
}

/// One exit outcome bucket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeCount {
    pub outcome: String,
    pub count: u64,
}

/// One UTC day in the selected window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsDay {
    /// `YYYY-MM-DD`.
    pub day: String,
    pub day_start_ms: u64,
    pub enqueues: u64,
    pub merges: u64,
    /// Episodes open at the end of this UTC day.
    pub queue_length: u64,
    pub candidate_runs: u64,
    pub candidate_results: Vec<OutcomeCount>,
}

/// Priority grouping independent of the selected filter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PriorityTotals {
    pub priority: String,
    pub enqueues: u64,
    pub merges: u64,
    pub merge_rate: Option<f64>,
}

/// One metric's tooltip/definition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetricDefinition {
    pub metric: String,
    pub definition: String,
}

/// The complete statistics payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatsView {
    pub window: StatsWindow,
    pub coverage: StatsCoverage,
    pub scope_note: String,
    pub totals: StatsTotals,
    pub durations: StatsDurations,
    pub outcomes: Vec<OutcomeCount>,
    pub daily: Vec<StatsDay>,
    pub priorities: Vec<PriorityTotals>,
    pub definitions: Vec<MetricDefinition>,
}

const SCOPE_NOTE: &str = "These are MergeSpan queue metrics only. Mergify retry budgets, batching, bisection and Fail First do not exist in MergeSpan and are intentionally omitted. Dequeue reasons are MergeSpan's own; history is retained for 90 days.";

const OUTCOMES: [&str; 11] = [
    "merged",
    "check_failed",
    "timeout",
    "conflict",
    "workflow_permission",
    "label_removed",
    "closed",
    "new_commits",
    "draft",
    "console_comment",
    "expiry",
];

const CANDIDATE_RESULTS: [&str; 5] = ["passed", "failed", "interrupted", "pending", "unknown"];

/// Compute one statistics window from retained events.
pub fn compute<B: SqlExecutor>(
    store: &SqlStore<B>,
    query: &StatsQuery,
    now_ms: u64,
) -> Result<StatsView, StoreError> {
    let requested_since = query.since_ms.min(query.until_ms);
    let until_ms = query.until_ms.min(now_ms);
    let retention_floor_ms = now_ms.saturating_sub(crate::coordinator::HISTORY_RETENTION_MS);
    let since_ms = requested_since.max(retention_floor_ms).min(until_ms);
    let clipped_to_retention = requested_since < retention_floor_ms;
    let window = StatsWindow {
        since_ms,
        until_ms,
        requested_since_ms: requested_since,
        retention_floor_ms,
        priority: query.priority,
    };

    let rows = load_window(store, since_ms, until_ms, MAX_STATS_EVENTS + 1)?;
    if rows.len() > MAX_STATS_EVENTS {
        return Ok(dense_view(window, clipped_to_retention, rows.len() as u64));
    }
    let mut coverage = StatsCoverage {
        state: "complete".into(),
        sampled_events: rows.len() as u64,
        cap: MAX_STATS_EVENTS as u64,
        clipped_to_retention,
        unknown_terminals: 0,
        open_episodes: 0,
        lookback_episodes: 0,
        lookback_truncated: false,
        unrecovered_prior_episodes: 0,
    };
    if since_ms >= until_ms {
        return Ok(empty_view(window, coverage));
    }

    let mut events: Vec<StatsEvent> = rows.iter().map(decode_event).collect::<Result<_, _>>()?;
    events.sort_by_key(|event| (event.at_ms, event.id));

    // The main window did not overflow; lookback can use its unread probe slot
    // and any other remaining raw rows, without issuing a second probe.
    let lookback_budget = MAX_STATS_EVENTS + 1 - rows.len();
    let lookback = load_lookback(store, &events, since_ms, lookback_budget)?;
    coverage.lookback_truncated = lookback.truncated;
    coverage.lookback_episodes = lookback.episodes.len() as u64;
    coverage.unrecovered_prior_episodes = lookback.unrecovered;

    let mut tracker = Tracker::default();
    for (pr, start) in &lookback.episodes {
        tracker.start_episode(*pr, start.at_ms, start.urgent, false);
    }
    for event in &events {
        tracker.apply(event);
    }
    tracker.finish();

    let view = aggregate(&window, &mut coverage, &tracker, query, since_ms, until_ms);
    Ok(view)
}

/// An empty but honest result for a backend without durable history.
pub fn empty(query: &StatsQuery, now_ms: u64) -> StatsView {
    let requested_since = query.since_ms.min(query.until_ms);
    let until_ms = query.until_ms.min(now_ms);
    let retention_floor_ms = now_ms.saturating_sub(crate::coordinator::HISTORY_RETENTION_MS);
    let since_ms = requested_since.max(retention_floor_ms).min(until_ms);
    empty_view(
        StatsWindow {
            since_ms,
            until_ms,
            requested_since_ms: requested_since,
            retention_floor_ms,
            priority: query.priority,
        },
        StatsCoverage {
            state: "complete".into(),
            sampled_events: 0,
            cap: MAX_STATS_EVENTS as u64,
            clipped_to_retention: requested_since < retention_floor_ms,
            unknown_terminals: 0,
            open_episodes: 0,
            lookback_episodes: 0,
            lookback_truncated: false,
            unrecovered_prior_episodes: 0,
        },
    )
}

fn dense_view(window: StatsWindow, clipped_to_retention: bool, sampled: u64) -> StatsView {
    StatsView {
        window,
        coverage: StatsCoverage {
            state: "window_too_dense".into(),
            sampled_events: MAX_STATS_EVENTS as u64,
            cap: MAX_STATS_EVENTS as u64,
            clipped_to_retention,
            unknown_terminals: 0,
            open_episodes: 0,
            lookback_episodes: 0,
            lookback_truncated: false,
            unrecovered_prior_episodes: 0,
        },
        scope_note: SCOPE_NOTE.into(),
        totals: StatsTotals::default(),
        durations: StatsDurations::default(),
        outcomes: Vec::new(),
        daily: Vec::new(),
        priorities: Vec::new(),
        definitions: definitions(sampled),
    }
}

fn empty_view(window: StatsWindow, coverage: StatsCoverage) -> StatsView {
    StatsView {
        window,
        coverage,
        scope_note: SCOPE_NOTE.into(),
        totals: StatsTotals::default(),
        durations: StatsDurations::default(),
        outcomes: Vec::new(),
        daily: Vec::new(),
        priorities: Vec::new(),
        definitions: definitions(0),
    }
}

#[derive(Clone, Debug)]
struct StatsEvent {
    id: i64,
    at_ms: u64,
    kind: String,
    pr: Option<u64>,
    source: String,
    detail: Value,
}

fn decode_event(row: &crate::store::SqlRow) -> Result<StatsEvent, StoreError> {
    Ok(StatsEvent {
        id: row.integer(0)?,
        at_ms: row
            .optional_integer(1)?
            .and_then(|value| u64::try_from(value).ok())
            .unwrap_or_default(),
        kind: row.text(2)?.to_owned(),
        pr: row
            .optional_integer(3)?
            .and_then(|value| u64::try_from(value).ok()),
        source: row.text(5)?.to_owned(),
        detail: serde_json::from_str(row.text(6)?)
            .map_err(|_| StoreError::InvalidValue("event.detail"))?,
    })
}

fn load_window<B: SqlExecutor>(
    store: &SqlStore<B>,
    since_ms: u64,
    until_ms: u64,
    limit: usize,
) -> Result<Vec<crate::store::SqlRow>, StoreError> {
    // `INDEXED BY` pins the (at_ms, id) covering index so the planner can
    // never turn this into a table scan on old Durable Object state.
    store.backend().query(
        "SELECT id, at_ms, kind, pr, generation, source, detail_json \
         FROM queue_events INDEXED BY queue_events_at_id_idx \
         WHERE at_ms >= ? AND at_ms < ? ORDER BY at_ms ASC, id ASC LIMIT ?",
        &[
            SqlValue::Integer(since_ms as i64),
            SqlValue::Integer(until_ms as i64),
            SqlValue::Integer(limit as i64),
        ],
    )
}

#[derive(Clone, Debug)]
struct LookbackStart {
    at_ms: u64,
    urgent: bool,
}

#[derive(Default)]
struct Lookback {
    episodes: HashMap<u64, LookbackStart>,
    truncated: bool,
    unrecovered: u64,
}

fn load_lookback<B: SqlExecutor>(
    store: &SqlStore<B>,
    events: &[StatsEvent],
    since_ms: u64,
    budget: usize,
) -> Result<Lookback, StoreError> {
    let mut wants: Vec<u64> = Vec::new();
    for event in events {
        let Some(pr) = event.pr else { continue };
        if event.source == "panel" {
            continue;
        }
        if event.kind == "merged" || event.kind == "dequeued" {
            wants.push(pr);
        }
    }
    let already_admitted: BTreeSet<u64> = events
        .iter()
        .filter(|event| event.source != "panel" && event.kind == "enqueued")
        .filter_map(|event| event.pr)
        .collect();
    wants.retain(|pr| !already_admitted.contains(pr));
    wants.sort_unstable();
    wants.dedup();
    if wants.is_empty() {
        return Ok(Lookback::default());
    }
    let skipped_prs = wants.len().saturating_sub(MAX_LOOKBACK_PRS);
    wants.truncate(MAX_LOOKBACK_PRS);

    let sql = lookback_sql(&wants);
    let rows = store.backend().query(
        &sql,
        &[
            SqlValue::Integer(since_ms as i64),
            SqlValue::Integer(budget as i64),
        ],
    )?;
    let mut unresolved: BTreeSet<u64> = wants.into_iter().collect();
    let mut episodes = HashMap::new();
    for row in &rows {
        let kind = row.text(2)?;
        if !matches!(kind, "enqueued" | "merged" | "dequeued") || row.text(5)? == "panel" {
            continue;
        }
        let pr = row.integer(3)? as u64;
        // The newest applied lifecycle row decides whether this episode was open.
        if unresolved.remove(&pr) && kind == "enqueued" {
            let start = decode_event(row)?;
            episodes.insert(
                pr,
                LookbackStart {
                    at_ms: start.at_ms,
                    urgent: start
                        .detail
                        .get("urgent")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                },
            );
        }
    }

    // At the limit only the last PR's range and later ranges might be incomplete.
    let mut unrecovered = skipped_prs;
    if let Some(last) = rows.last().filter(|_| rows.len() == budget) {
        unrecovered += unresolved.range((last.integer(3)? as u64)..).count();
    }
    Ok(Lookback {
        episodes,
        truncated: unrecovered != 0,
        unrecovered: unrecovered as u64,
    })
}

fn lookback_sql(prs: &[u64]) -> String {
    // Limit the index-ordered raw input before inspecting kind or source in Rust.
    let mut sql = String::from(
        "SELECT id, at_ms, kind, pr, generation, source, detail_json \
         FROM queue_events INDEXED BY queue_events_pr_at_id_desc_idx \
         WHERE at_ms < ? AND pr IN (",
    );
    // Typed PR numbers keep the query within the Durable Object SQL bind limit.
    for (index, pr) in prs.iter().enumerate() {
        if index > 0 {
            sql.push(',');
        }
        sql.push_str(&pr.to_string());
    }
    sql.push_str(") ORDER BY pr ASC, at_ms DESC, id DESC LIMIT ?");
    sql
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalKind {
    Merged,
    Dequeued,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CandidateResult {
    Passed,
    Failed,
    Interrupted,
    Pending,
    Unknown,
}

impl CandidateResult {
    fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Pending => "pending",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug)]
struct CandidateRun {
    started_ms: u64,
    result: CandidateResult,
    ci_ms: Option<u64>,
}

#[derive(Clone, Debug)]
struct Episode {
    enqueue_ms: u64,
    in_window: bool,
    urgent: bool,
    first_candidate_ms: Option<u64>,
    terminal_ms: Option<u64>,
    terminal: Option<TerminalKind>,
    dequeue_reason: Option<String>,
    runs: Vec<CandidateRun>,
    interrupted_attempts: u64,
    base_invalidated_attempts: u64,
}

#[derive(Default)]
struct Tracker {
    episodes: Vec<Episode>,
    open: HashMap<u64, usize>,
    unknown_terminals: u64,
}

impl Tracker {
    fn start_episode(&mut self, pr: u64, at_ms: u64, urgent: bool, in_window: bool) {
        if let Some(index) = self.open.remove(&pr) {
            self.episodes[index].terminal = None;
        }
        let index = self.episodes.len();
        self.episodes.push(Episode {
            enqueue_ms: at_ms,
            in_window,
            urgent,
            first_candidate_ms: None,
            terminal_ms: None,
            terminal: None,
            dequeue_reason: None,
            runs: Vec::new(),
            interrupted_attempts: 0,
            base_invalidated_attempts: 0,
        });
        self.open.insert(pr, index);
    }

    fn apply(&mut self, event: &StatsEvent) {
        let Some(pr) = event.pr else { return };
        if event.source == "panel" {
            // Accepted dashboard commands are intents. The applied lifecycle
            // row (system/label/comment) is what counts.
            return;
        }
        match event.kind.as_str() {
            "enqueued" => {
                let urgent = event
                    .detail
                    .get("urgent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.start_episode(pr, event.at_ms, urgent, true);
            }
            "candidate_created" => {
                if let Some(index) = self.open.get(&pr).copied() {
                    let episode = &mut self.episodes[index];
                    episode.first_candidate_ms.get_or_insert(event.at_ms);
                    episode.runs.push(CandidateRun {
                        started_ms: event.at_ms,
                        result: CandidateResult::Pending,
                        ci_ms: None,
                    });
                }
            }
            "candidate_rebuilt" => {
                if let Some(index) = self.open.get(&pr).copied() {
                    let episode = &mut self.episodes[index];
                    let reason = event.detail.get("reason").and_then(Value::as_str);
                    if reason == Some("base_moved") {
                        episode.base_invalidated_attempts =
                            episode.base_invalidated_attempts.saturating_add(1);
                    }
                    if let Some(run) = episode.runs.last_mut() {
                        if run.result == CandidateResult::Pending {
                            run.result = CandidateResult::Interrupted;
                        }
                    }
                }
            }
            "interrupted" => {
                if let Some(index) = self.open.get(&pr).copied() {
                    let episode = &mut self.episodes[index];
                    episode.interrupted_attempts = episode.interrupted_attempts.saturating_add(1);
                    if let Some(run) = episode.runs.last_mut() {
                        if run.result == CandidateResult::Pending {
                            run.result = CandidateResult::Interrupted;
                        }
                    }
                }
            }
            "checks_passed" => {
                if let Some(index) = self.open.get(&pr).copied() {
                    let episode = &mut self.episodes[index];
                    if let Some(run) = episode.runs.last_mut() {
                        let elapsed = event.at_ms.saturating_sub(run.started_ms);
                        run.ci_ms = Some(elapsed);
                        if run.result == CandidateResult::Pending {
                            run.result = CandidateResult::Passed;
                        }
                    }
                }
            }
            "merged" => self.terminate(pr, event, TerminalKind::Merged, None),
            "dequeued" => {
                let reason = event
                    .detail
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.terminate(pr, event, TerminalKind::Dequeued, reason);
            }
            _ => {}
        }
    }

    fn terminate(
        &mut self,
        pr: u64,
        event: &StatsEvent,
        terminal: TerminalKind,
        reason: Option<String>,
    ) {
        let Some(index) = self.open.remove(&pr) else {
            self.unknown_terminals = self.unknown_terminals.saturating_add(1);
            return;
        };
        let episode = &mut self.episodes[index];
        episode.terminal_ms = Some(event.at_ms);
        episode.terminal = Some(terminal);
        episode.dequeue_reason = reason.clone();
        if let Some(run) = episode.runs.last_mut() {
            if run.result == CandidateResult::Pending {
                run.result = match (terminal, reason.as_deref()) {
                    (TerminalKind::Merged, _) => CandidateResult::Passed,
                    (TerminalKind::Dequeued, Some("check_failed" | "timed_out")) => {
                        CandidateResult::Failed
                    }
                    (TerminalKind::Dequeued, Some("merge_conflict")) => CandidateResult::Failed,
                    (TerminalKind::Dequeued, Some("workflow_permission")) => {
                        CandidateResult::Failed
                    }
                    _ => CandidateResult::Unknown,
                };
                if run.result == CandidateResult::Failed {
                    run.ci_ms = Some(event.at_ms.saturating_sub(run.started_ms));
                }
            }
        }
    }

    fn finish(&mut self) {
        // Episodes still in `open` are open at the end of the window; they are
        // not an exit outcome and never enter merge-rate denominators.
    }
}

#[allow(clippy::too_many_arguments)]
fn aggregate(
    window: &StatsWindow,
    coverage: &mut StatsCoverage,
    tracker: &Tracker,
    query: &StatsQuery,
    since_ms: u64,
    until_ms: u64,
) -> StatsView {
    let selected: Vec<&Episode> = tracker
        .episodes
        .iter()
        .filter(|episode| query.priority.keeps(episode.urgent))
        .collect();

    coverage.unknown_terminals = tracker.unknown_terminals;
    coverage.open_episodes = selected
        .iter()
        .filter(|episode| episode.terminal.is_none())
        .count() as u64;

    let mut totals = StatsTotals {
        queue_peak: queue_peak(&selected, since_ms, until_ms),
        ..StatsTotals::default()
    };
    let mut queue_times = Vec::new();
    let mut ci_times = Vec::new();
    let mut wait_fractions = Vec::new();
    let queue_unknown = tracker.unknown_terminals;
    let mut wait_unknown = 0u64;
    let mut outcomes: HashMap<&'static str, u64> =
        OUTCOMES.iter().map(|outcome| (*outcome, 0)).collect();

    for episode in &selected {
        if episode.in_window {
            totals.enqueues = totals.enqueues.saturating_add(1);
        }
        for run in &episode.runs {
            totals.candidate_runs = totals.candidate_runs.saturating_add(1);
            if run.result == CandidateResult::Failed {
                totals.candidate_failures = totals.candidate_failures.saturating_add(1);
            }
            if run.result == CandidateResult::Interrupted {
                totals.interrupted_candidates = totals.interrupted_candidates.saturating_add(1);
            }
            if let Some(ci_ms) = run.ci_ms {
                ci_times.push(ci_ms);
            }
        }
        let Some(terminal_ms) = episode.terminal_ms else {
            continue;
        };
        match episode.terminal {
            Some(TerminalKind::Merged) => {
                totals.merges = totals.merges.saturating_add(1);
                totals.merged_episodes = totals.merged_episodes.saturating_add(1);
                *outcomes.get_mut("merged").expect("known outcome") += 1;
                let queue_ms = terminal_ms.saturating_sub(episode.enqueue_ms);
                queue_times.push(queue_ms);
                if let Some(first) = episode.first_candidate_ms {
                    if queue_ms > 0 {
                        let wait = first.saturating_sub(episode.enqueue_ms);
                        wait_fractions.push((wait.min(queue_ms) as f64) / (queue_ms as f64));
                    } else {
                        wait_unknown = wait_unknown.saturating_add(1);
                    }
                } else {
                    wait_unknown = wait_unknown.saturating_add(1);
                }
            }
            Some(TerminalKind::Dequeued) => {
                totals.dequeues = totals.dequeues.saturating_add(1);
                let outcome = outcome_for(episode.dequeue_reason.as_deref());
                *outcomes.entry(outcome).or_insert(0) += 1;
                let queue_ms = terminal_ms.saturating_sub(episode.enqueue_ms);
                queue_times.push(queue_ms);
                if let Some(first) = episode.first_candidate_ms {
                    if queue_ms > 0 {
                        let wait = first.saturating_sub(episode.enqueue_ms);
                        wait_fractions.push((wait.min(queue_ms) as f64) / (queue_ms as f64));
                    } else {
                        wait_unknown = wait_unknown.saturating_add(1);
                    }
                } else {
                    wait_unknown = wait_unknown.saturating_add(1);
                }
            }
            None => {}
        }
    }

    // Base invalidation and interruptions are candidate attempts that were
    // thrown away. The counts come from the same applied event stream.
    totals.interrupted_candidates = selected
        .iter()
        .map(|episode| episode.interrupted_attempts)
        .sum();
    totals.base_invalidated_candidates = selected
        .iter()
        .map(|episode| episode.base_invalidated_attempts)
        .sum();
    totals.wasted_attempts = totals
        .interrupted_candidates
        .saturating_add(totals.base_invalidated_candidates);
    let merged_attempts: u64 = selected
        .iter()
        .filter(|episode| episode.terminal == Some(TerminalKind::Merged))
        .map(|episode| episode.runs.len() as u64)
        .sum();
    totals.avg_attempts_per_merged = (totals.merged_episodes > 0 && merged_attempts > 0)
        .then(|| merged_attempts as f64 / totals.merged_episodes as f64);
    totals.merge_rate = {
        let denominator = totals.merges + totals.dequeues;
        (denominator > 0).then(|| totals.merges as f64 / denominator as f64)
    };
    totals.candidate_failure_rate = (totals.candidate_runs > 0)
        .then(|| totals.candidate_failures as f64 / totals.candidate_runs as f64);
    totals.mean_queue_ms = mean_u64(&queue_times);
    totals.wait_fraction = mean_f64(&wait_fractions);

    let ci_unknown = totals.candidate_runs.saturating_sub(ci_times.len() as u64);
    let queue_stats = duration_stats(queue_times, queue_unknown);
    let ci_stats = duration_stats(ci_times, ci_unknown);
    let wait_stats = DurationStats {
        avg_ms: None,
        p95_ms: None,
        max_ms: None,
        sample: wait_fractions.len() as u64,
        unknown: wait_unknown,
    };

    let outcomes: Vec<OutcomeCount> = OUTCOMES
        .iter()
        .map(|outcome| OutcomeCount {
            outcome: (*outcome).to_owned(),
            count: *outcomes.get(outcome).unwrap_or(&0),
        })
        .collect();

    let daily = daily_stats(&selected, since_ms, until_ms);
    let mut priorities = priority_totals(&tracker.episodes);
    priorities.sort_by(|left, right| left.priority.cmp(&right.priority));

    StatsView {
        window: window.clone(),
        coverage: coverage.clone(),
        scope_note: SCOPE_NOTE.into(),
        totals,
        durations: StatsDurations {
            queue: queue_stats,
            ci: ci_stats,
            wait: wait_stats,
        },
        outcomes,
        daily,
        priorities,
        definitions: definitions(coverage.sampled_events),
    }
}

fn queue_peak(episodes: &[&Episode], since_ms: u64, until_ms: u64) -> u64 {
    // Episodes admitted before the window are already open at the lower bound.
    let mut current = episodes
        .iter()
        .filter(|episode| {
            episode.enqueue_ms < since_ms
                && episode.enqueue_ms < until_ms
                && episode
                    .terminal_ms
                    .is_none_or(|terminal| terminal >= since_ms)
        })
        .count() as i64;
    let mut peak = u64::try_from(current).unwrap_or(0);
    let mut changes: BTreeMap<u64, i64> = BTreeMap::new();
    for episode in episodes {
        if episode.enqueue_ms >= since_ms && episode.enqueue_ms < until_ms {
            *changes.entry(episode.enqueue_ms).or_insert(0) += 1;
        }
        if let Some(terminal) = episode.terminal_ms {
            if terminal >= since_ms && terminal < until_ms {
                *changes.entry(terminal).or_insert(0) -= 1;
            }
        }
    }
    for delta in changes.values() {
        current += delta;
        peak = peak.max(u64::try_from(current).unwrap_or(0));
    }
    peak
}

fn outcome_for(reason: Option<&str>) -> &'static str {
    match reason {
        Some("check_failed") => "check_failed",
        Some("timed_out") => "timeout",
        Some("merge_conflict") => "conflict",
        Some("workflow_permission") => "workflow_permission",
        Some("label_removed") => "label_removed",
        Some("closed") => "closed",
        Some("external_push") => "new_commits",
        Some("draft") => "draft",
        Some("panel" | "console" | "comment" | "command") => "console_comment",
        Some("expiry" | "expired") => "expiry",
        _ => "expiry",
    }
}

fn duration_stats(mut values: Vec<u64>, unknown: u64) -> DurationStats {
    if values.is_empty() {
        return DurationStats {
            avg_ms: None,
            p95_ms: None,
            max_ms: None,
            sample: 0,
            unknown,
        };
    }
    values.sort_unstable();
    let sum: u128 = values.iter().map(|value| *value as u128).sum();
    let sample = values.len() as u64;
    // Nearest-rank p95: ceil(0.95 * n) - 1 in zero-based indexing.
    let rank = ((sample as u128 * 95).div_ceil(100)).max(1) as usize;
    DurationStats {
        avg_ms: Some((sum / sample as u128) as u64),
        p95_ms: Some(values[rank.min(values.len()) - 1]),
        max_ms: values.last().copied(),
        sample,
        unknown,
    }
}

fn mean_u64(values: &[u64]) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let sum: u128 = values.iter().map(|value| *value as u128).sum();
    Some((sum / values.len() as u128) as u64)
}

fn mean_f64(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some(values.iter().sum::<f64>() / values.len() as f64)
}

fn priority_totals(episodes: &[Episode]) -> Vec<PriorityTotals> {
    let mut urgent = PriorityTotals {
        priority: "urgent".into(),
        enqueues: 0,
        merges: 0,
        merge_rate: None,
    };
    let mut normal = PriorityTotals {
        priority: "normal".into(),
        enqueues: 0,
        merges: 0,
        merge_rate: None,
    };
    let mut urgent_dequeues = 0u64;
    let mut normal_dequeues = 0u64;
    for episode in episodes {
        let target = if episode.urgent {
            &mut urgent
        } else {
            &mut normal
        };
        if episode.in_window {
            target.enqueues = target.enqueues.saturating_add(1);
        }
        match episode.terminal {
            Some(TerminalKind::Merged) => target.merges = target.merges.saturating_add(1),
            Some(TerminalKind::Dequeued) => {
                if episode.urgent {
                    urgent_dequeues = urgent_dequeues.saturating_add(1);
                } else {
                    normal_dequeues = normal_dequeues.saturating_add(1);
                }
            }
            None => {}
        }
    }
    for (totals, dequeues) in [
        (&mut urgent, urgent_dequeues),
        (&mut normal, normal_dequeues),
    ] {
        let denominator = totals.merges + dequeues;
        totals.merge_rate = (denominator > 0).then(|| totals.merges as f64 / denominator as f64);
    }
    vec![normal, urgent]
}

fn daily_stats(episodes: &[&Episode], since_ms: u64, until_ms: u64) -> Vec<StatsDay> {
    let first_day = utc_day_start(since_ms);
    let last_day = utc_day_start(until_ms.saturating_sub(1));
    if until_ms <= since_ms {
        return Vec::new();
    }
    let mut days = Vec::new();
    let mut day = first_day;
    while day <= last_day {
        days.push(StatsDay {
            day: utc_date(day),
            day_start_ms: day,
            ..StatsDay::default()
        });
        day = day.saturating_add(86_400_000);
    }
    if days.is_empty() {
        return days;
    }
    let mut results: Vec<HashMap<&'static str, u64>> = vec![HashMap::new(); days.len()];
    let day_count = days.len();
    let index_for = |at_ms: u64| -> Option<usize> {
        let index = at_ms.saturating_sub(first_day) / 86_400_000;
        usize::try_from(index)
            .ok()
            .filter(|index| *index < day_count)
    };

    for episode in episodes {
        if episode.in_window {
            if let Some(index) = index_for(episode.enqueue_ms) {
                days[index].enqueues = days[index].enqueues.saturating_add(1);
            }
        }
        if episode.terminal == Some(TerminalKind::Merged) {
            if let Some(terminal) = episode.terminal_ms {
                if let Some(index) = index_for(terminal) {
                    days[index].merges = days[index].merges.saturating_add(1);
                }
            }
        }
        for run in &episode.runs {
            if let Some(index) = index_for(run.started_ms) {
                days[index].candidate_runs = days[index].candidate_runs.saturating_add(1);
                *results[index].entry(run.result.as_str()).or_insert(0) += 1;
            }
        }
    }
    for (index, day) in days.iter_mut().enumerate() {
        let end = day.day_start_ms.saturating_add(86_400_000);
        day.queue_length = episodes
            .iter()
            .filter(|episode| {
                episode.enqueue_ms < end && episode.terminal_ms.map(|at| at >= end).unwrap_or(true)
            })
            .count() as u64;
        day.candidate_results = CANDIDATE_RESULTS
            .iter()
            .map(|result| OutcomeCount {
                outcome: (*result).to_owned(),
                count: *results[index].get(result).unwrap_or(&0),
            })
            .collect();
    }
    days
}

fn utc_day_start(ms: u64) -> u64 {
    (ms / 86_400_000) * 86_400_000
}

fn utc_date(ms: u64) -> String {
    let days = (ms / 86_400_000) as i64;
    // Howard Hinnant's civil-from-days algorithm; no chrono dependency.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}")
}

fn definitions(sampled: u64) -> Vec<MetricDefinition> {
    let items = [
        (
            "enqueues",
            "Applied admissions whose enqueue time falls in the window. A later explicit enqueue starts a new episode.",
        ),
        (
            "merges",
            "Applied squash merges whose merge time falls in the window.",
        ),
        (
            "merge_rate",
            "merges / (merges + applied non-merge dequeues). Every dequeue reason counts as not merged; accepted panel intents do not count.",
        ),
        (
            "wait_fraction",
            "Mean of (first candidate creation - enqueue) / (terminal - enqueue) for completed episodes with a known pair.",
        ),
        (
            "queue_peak",
            "Maximum number of open episodes at one instant in the window.",
        ),
        (
            "daily_merges",
            "Applied merges grouped by UTC day.",
        ),
        (
            "queue_duration",
            "Enqueue to applied merged/dequeued terminal. Average, nearest-rank p95 and maximum; sample and unknown counts shown.",
        ),
        (
            "ci_duration",
            "Candidate creation (build start) to checks outcome. Average, nearest-rank p95 and maximum; sample and unknown counts shown.",
        ),
        (
            "candidate_failure_rate",
            "Candidate runs whose CI outcome failed / all candidate runs including rebuilds and interruptions.",
        ),
        (
            "wasted_attempts",
            "Candidate attempts interrupted by an urgent pull request or invalidated by a base move.",
        ),
        (
            "attempts_per_merge",
            "Candidate runs / merged episodes. A rebuilt or interrupted attempt increases this number.",
        ),
        (
            "coverage",
            "The window and pre-window lookback share a limit of 10,001 indexed rows. window_too_dense suppresses partial numbers when the window exceeds 10,000 rows; lookback checks at most 200 PRs.",
        ),
    ];
    let mut out: Vec<MetricDefinition> = items
        .into_iter()
        .map(|(metric, definition)| MetricDefinition {
            metric: metric.into(),
            definition: definition.into(),
        })
        .collect();
    out.push(MetricDefinition {
        metric: "sampled_events".into(),
        definition: format!("{sampled} queue_events rows examined in the main window."),
    });
    out
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
