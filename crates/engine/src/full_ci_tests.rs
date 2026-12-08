//! Full CI A: seeded invariant harness for the queue coordinator.
//!
//! The harness drives the real [`Coordinator`] one `Work` at a time and
//! answers it with a scripted authoritative world. It never talks to GitHub
//! and adds no dependency: a small SplitMix64 generator supplies every seeded
//! decision and random commit SHA.
//!
//! Invariants exercised here:
//!
//! * I1 — a merge is only reported as landed when the settlement's parent and
//!   tree are the exact candidate base A and candidate tree C. A wrong
//!   parent/tree is reported as `PostMergeMismatch`, which pauses the queue;
//!   it is never a success. The production `queue_api` path, including the
//!   final base read and squash read-back, is covered by the randomized tests
//!   in `queue_api.rs`.
//! * I2 — replaying a delivery (including a redelivery after a lost one) or a
//!   late observation adds no new command. A duplicate command ID may only be
//!   reissued read-first (`Work::recovery`).
//! * I3 — once the scheduled deliveries stop, checks, cleanups and
//!   reconciliation keep running and the queue converges to idle without a
//!   safety pause. Each PR/generation reaches exactly one terminal state.
//! * I4 — dequeue reasons are the specific CI failure / conflict / external
//!   push / timeout / closed values, not a generic failure.
//! * I5 — an urgent reorder waits behind the active candidate, including a
//!   preparing merge and an issued handoff; a new push still vetoes the old
//!   green.
//!
//! The default (short) sample is part of the shared action's
//! `cargo test --workspace`; the `#[ignore]`d long sample is the explicit
//! nightly command and does not run in the default workspace. A failing seed
//! prints its mode, the stable failure category, the minimized deliveries and
//! one reproduction command for exactly that test.

use std::collections::{BTreeMap, BTreeSet};

use mergespan_core::{
    Action, CheckConclusion, CheckObservation, CheckSource, CheckState, CheckStatus,
    ChecksObservation, Command, CommandOutcome, DequeueReason, Event, EventDetail, EventKind,
    FailureKind, HeadActor, MergeReadinessObservation, PrNumber, PrState, PullRequestObservation,
    Seq, Sha, WorkflowOverlap,
};

use super::coordinator_tests::{coordinator, create_and_reach_merge, record_merge_intent};
use super::*;
use crate::queue_api::CommandExecution;

/// SplitMix64. Deterministic across platforms and dependency-free.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed ^ 0xD1B5_4A32_D192_ED03)
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A valid 40-hex commit SHA.
    pub(crate) fn sha(&mut self) -> Sha {
        format!("{:040x}", self.next_u64())
    }

    fn index(&mut self, len: usize) -> usize {
        (self.next_u64() as usize) % len
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Happy,
    ChecksFailure,
    CreateConflict,
    MergeConflict,
    ExternalPush,
    UrgentSwitch,
    ClosePr,
    Timeout,
    LostCreate,
    LostMerge,
    ReadinessRace,
}

#[derive(Clone, Debug)]
struct Case {
    prs: Vec<PrNumber>,
    mode: Mode,
}

fn case_for(seed: u64) -> Case {
    let mut rng = Rng::new(seed ^ 0xA5A5_5A5A_C3C3_3C3C);
    let prs = 1 + rng.index(3) as u64;
    let prs = (1..=prs).collect::<Vec<_>>();
    let modes = [
        Mode::Happy,
        Mode::Happy,
        Mode::ChecksFailure,
        Mode::CreateConflict,
        Mode::MergeConflict,
        Mode::ExternalPush,
        Mode::UrgentSwitch,
        Mode::ClosePr,
        Mode::Timeout,
        Mode::LostCreate,
        Mode::LostMerge,
        Mode::ReadinessRace,
    ];
    let mut mode = modes[rng.index(modes.len())];
    if mode == Mode::UrgentSwitch && prs.len() < 2 {
        mode = Mode::Happy;
    }
    Case { prs, mode }
}

/// One small, explicitly scheduled delivery. Redelivery is two entries with
/// the same action; loss is `lost = true` (the world still changes, but no
/// webhook hint reaches the coordinator, so reconciliation has to recover it).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum DeliveryKind {
    Push { pr: PrNumber, head: Sha },
    Urgent { pr: PrNumber },
    Close { pr: PrNumber },
    StaleRead { pr: PrNumber },
    Reconcile,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Delivery {
    at_ms: u64,
    kind: DeliveryKind,
    lost: bool,
    /// The first event for a PR may need to wait until the initial queue scan
    /// has tracked it. Redeliveries are safe to route even after it left.
    needs_tracked: bool,
}

fn deliveries_for(case: &Case, rng: &mut Rng) -> Vec<Delivery> {
    let target = case.prs[0];
    let urgent = case.prs.get(1).copied().unwrap_or(target);
    let t = 1_000;
    let lost = rng.index(2) == 0;
    let mut deliveries = Vec::new();
    match case.mode {
        Mode::ExternalPush => {
            let head = rng.sha();
            deliveries.push(Delivery {
                at_ms: t,
                kind: DeliveryKind::Push {
                    pr: target,
                    head: head.clone(),
                },
                lost,
                needs_tracked: true,
            });
            deliveries.push(Delivery {
                at_ms: t + 1,
                kind: DeliveryKind::Push { pr: target, head },
                lost,
                needs_tracked: false,
            });
        }
        Mode::UrgentSwitch => {
            deliveries.push(Delivery {
                at_ms: t,
                kind: DeliveryKind::Urgent { pr: urgent },
                lost,
                needs_tracked: true,
            });
            deliveries.push(Delivery {
                at_ms: t + 1,
                kind: DeliveryKind::Urgent { pr: urgent },
                lost,
                needs_tracked: false,
            });
        }
        Mode::ClosePr => {
            deliveries.push(Delivery {
                at_ms: t,
                kind: DeliveryKind::Close { pr: target },
                lost,
                needs_tracked: true,
            });
            deliveries.push(Delivery {
                at_ms: t + 1,
                kind: DeliveryKind::Close { pr: target },
                lost,
                needs_tracked: false,
            });
        }
        Mode::Happy => {
            if rng.index(2) == 0 {
                deliveries.push(Delivery {
                    at_ms: t,
                    kind: DeliveryKind::StaleRead { pr: target },
                    lost: false,
                    needs_tracked: true,
                });
            }
        }
        _ => {}
    }
    // A lost urgent must wait for the real periodic scan, not a reconcile hint.
    if case.mode == Mode::UrgentSwitch && lost {
        return deliveries;
    }
    for at_ms in [t, t + 2] {
        deliveries.push(Delivery {
            at_ms,
            kind: DeliveryKind::Reconcile,
            lost: false,
            needs_tracked: false,
        });
    }
    deliveries
}

fn process_deliveries(
    coordinator: &mut Coordinator,
    world: &mut World,
    delivery_effect_open: &mut Option<bool>,
    deliveries: &mut Vec<Delivery>,
    now: u64,
    trace: &mut Vec<String>,
) {
    let mut due = Vec::new();
    let mut pending = Vec::new();
    for delivery in deliveries.drain(..) {
        let pr = match &delivery.kind {
            DeliveryKind::Push { pr, .. }
            | DeliveryKind::Urgent { pr }
            | DeliveryKind::Close { pr }
            | DeliveryKind::StaleRead { pr } => Some(*pr),
            DeliveryKind::Reconcile => None,
        };
        if delivery.at_ms <= now
            && (!delivery.needs_tracked
                || pr.is_none_or(|pr| coordinator.state().core.pull_requests.contains_key(&pr)))
        {
            due.push(delivery);
        } else {
            pending.push(delivery);
        }
    }
    *deliveries = pending;
    for delivery in due {
        trace.push(format!(
            "delivery={:?} lost={}",
            delivery.kind, delivery.lost
        ));
        let pr = match &delivery.kind {
            DeliveryKind::Push { pr, head } => {
                if let Some(record) = world.prs.get(pr) {
                    if record.state == PrState::Open
                        && record
                            .labels
                            .contains(&coordinator.state().config.queue_label)
                    {
                        *delivery_effect_open = Some(true);
                    }
                }
                world.external_push(*pr, head.clone());
                Some(*pr)
            }
            DeliveryKind::Urgent { pr } => {
                world.urgent(*pr);
                Some(*pr)
            }
            DeliveryKind::Close { pr } => {
                if let Some(record) = world.prs.get(pr) {
                    if record.state == PrState::Open
                        && record
                            .labels
                            .contains(&coordinator.state().config.queue_label)
                    {
                        *delivery_effect_open = Some(true);
                    }
                }
                world.mark_closed(*pr);
                Some(*pr)
            }
            DeliveryKind::StaleRead { pr } => Some(*pr),
            DeliveryKind::Reconcile => None,
        };
        if delivery.lost {
            continue;
        }
        match pr {
            Some(number) => coordinator.on_webhook_hint(now, WebhookHint::PullRequest { number }),
            None => coordinator.on_webhook_hint(now, WebhookHint::Reconcile),
        }
    }
}

fn pr_obs(number: PrNumber, head: &str, base: &str, seq: Seq) -> PullRequestObservation {
    PullRequestObservation {
        number,
        state: PrState::Open,
        draft: false,
        base_ref: "main".into(),
        base_repo_full_name: "o/r".into(),
        head_repo_full_name: "o/r".into(),
        head_sha: head.into(),
        base_sha: base.into(),
        labels: BTreeSet::from(["queue".to_string()]),
        head_actor: HeadActor::External,
        seq,
    }
}

fn checks(candidate: &str, status: CheckStatus) -> Vec<CheckObservation> {
    vec![CheckObservation {
        name: "ci".into(),
        head_sha: candidate.into(),
        source: CheckSource::GitHubActions,
        started_at_ms: 0,
        status,
        details_url: None,
    }]
}

fn failed_checks(candidate: &str) -> Vec<CheckObservation> {
    checks(
        candidate,
        CheckStatus::Completed {
            conclusion: CheckConclusion::Failure,
        },
    )
}

fn settle(outcome: CommandOutcome) -> WorkResult {
    WorkResult::Command(Ok(CommandExecution::Settle(outcome)))
}

fn event(event: Event) -> WorkResult {
    WorkResult::Command(Ok(CommandExecution::Event(event)))
}

fn next_work(coordinator: &mut Coordinator, now: u64) -> Work {
    coordinator.on_alarm(now).expect("expected work")
}

fn next_command(coordinator: &mut Coordinator, now: u64) -> (Work, Command) {
    let work = next_work(coordinator, now);
    let WorkOp::Command(command) = work.op.clone() else {
        panic!("expected a command work item, got {:?}", work.op);
    };
    (work, command)
}

fn boot_queued_pr(coordinator: &mut Coordinator, now: u64) {
    coordinator.on_webhook_hint(now, WebhookHint::PullRequest { number: 1 });
    let work = next_work(coordinator, now);
    coordinator
        .apply_work(
            now,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(
                1, "head1", "base1", work.seq,
            ))),
        )
        .unwrap();
}

fn complete_create(coordinator: &mut Coordinator, now: u64) {
    let (work, command) = next_command(coordinator, now);
    assert!(matches!(command.action, Action::CreateCandidate { .. }));
    coordinator
        .apply_work(
            now,
            work.key,
            settle(CommandOutcome::CandidateCreated {
                base_sha: "base1".into(),
                candidate_sha: "cand1".into(),
                candidate_tree_sha: "tree1".into(),
            }),
        )
        .unwrap();
}

fn dequeue_reason(events: &[mergespan_core::QueueEvent]) -> Option<DequeueReason> {
    events.iter().find_map(|event| {
        if event.kind != EventKind::Dequeued {
            return None;
        }
        match &event.detail {
            EventDetail::Dequeued { reason, .. } => Some(*reason),
            _ => None,
        }
    })
}

// ---------------------------------------------------------------------------
// Seeded model driver
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct WorldPr {
    state: PrState,
    head: Sha,
    base: Sha,
    labels: BTreeSet<String>,
}

#[derive(Clone)]
struct Candidate {
    base: Sha,
    sha: Sha,
    tree: Sha,
}

struct World {
    prs: BTreeMap<PrNumber, WorldPr>,
    seq: Seq,
    candidates: BTreeMap<(PrNumber, u64), Candidate>,
    checks_reads: usize,
    stale_read: Option<PullRequestObservation>,
    lost_urgent: Option<PrNumber>,
}

impl World {
    fn new(case: &Case, rng: &mut Rng) -> Self {
        let base = rng.sha();
        let mut prs = BTreeMap::new();
        for number in &case.prs {
            prs.insert(
                *number,
                WorldPr {
                    state: PrState::Open,
                    head: rng.sha(),
                    base: base.clone(),
                    labels: BTreeSet::from(["queue".to_string()]),
                },
            );
        }
        Self {
            prs,
            seq: 10,
            candidates: BTreeMap::new(),
            checks_reads: 0,
            stale_read: None,
            lost_urgent: None,
        }
    }

    fn build_observation(&self, number: PrNumber, seq: Seq) -> PullRequestObservation {
        let Some(pr) = self.prs.get(&number) else {
            return pr_obs(number, "", "", seq);
        };
        PullRequestObservation {
            number,
            state: pr.state,
            draft: false,
            base_ref: "main".into(),
            base_repo_full_name: "o/r".into(),
            head_repo_full_name: "o/r".into(),
            head_sha: pr.head.clone(),
            base_sha: pr.base.clone(),
            labels: if pr.state == PrState::Open {
                pr.labels.clone()
            } else {
                BTreeSet::new()
            },
            head_actor: HeadActor::External,
            seq,
        }
    }

    fn observation_fresh(&mut self, number: PrNumber) -> PullRequestObservation {
        self.seq = self.seq.saturating_add(1);
        let seq = self.seq;
        self.build_observation(number, seq)
    }

    fn list(&mut self) -> Vec<PullRequestObservation> {
        let numbers: Vec<PrNumber> = self
            .prs
            .iter()
            .filter(|(_, pr)| pr.state == PrState::Open && pr.labels.contains("queue"))
            .map(|(number, _)| *number)
            .collect();
        numbers
            .into_iter()
            .map(|number| self.observation_fresh(number))
            .collect()
    }

    fn mark_merged(&mut self, number: PrNumber) {
        if let Some(pr) = self.prs.get_mut(&number) {
            pr.state = PrState::Merged;
            pr.labels.clear();
        }
    }

    fn mark_closed(&mut self, number: PrNumber) {
        if let Some(pr) = self.prs.get_mut(&number) {
            pr.state = PrState::Closed;
            pr.labels.clear();
        }
    }

    fn external_push(&mut self, number: PrNumber, head: Sha) {
        if let Some(pr) = self.prs.get_mut(&number) {
            pr.head = head;
        }
    }

    fn urgent(&mut self, number: PrNumber) {
        if let Some(pr) = self.prs.get_mut(&number) {
            pr.labels.insert("urgent".into());
        }
    }
}

#[derive(Default)]
struct Stats {
    steps: usize,
    commands: usize,
    merge_settlements: usize,
    merge_recoveries: usize,
    check_reads: usize,
    reconciles: usize,
    stale_ignored: bool,
    periodic_urgent: bool,
    /// One row per dequeue event, with its PR and generation.
    dequeues: Vec<(PrNumber, u64, DequeueReason)>,
    /// Successful merge events, with PR and generation.
    merged: Vec<(PrNumber, u64)>,
    /// Successful merge order, one entry per PR.
    merged_order: Vec<PrNumber>,
    unmatched_merges: usize,
}

fn record_events(coordinator: &mut Coordinator, stats: &mut Stats) {
    for event in coordinator.take_events() {
        let Some(pr) = event.pr else {
            continue;
        };
        match event.detail {
            EventDetail::Dequeued { reason, .. } => {
                stats
                    .dequeues
                    .push((pr, event.generation.unwrap_or_default(), reason));
            }
            EventDetail::Merged { matched, .. } if matched => {
                let generation = event.generation.unwrap_or_default();
                stats.merged.push((pr, generation));
                stats.merged_order.push(pr);
            }
            EventDetail::Merged { matched: false, .. } => stats.unmatched_merges += 1,
            _ => {}
        }
    }
}

struct Fired {
    timeout: bool,
    create_failure: bool,
    lost_merge: bool,
    readiness_race: bool,
    merge_conflict: bool,
}

impl Fired {
    fn new() -> Self {
        Self {
            timeout: false,
            create_failure: false,
            lost_merge: false,
            readiness_race: false,
            merge_conflict: false,
        }
    }
}

fn mutation_kind(action: &Action) -> Option<&'static str> {
    match action {
        Action::CreateCandidate { .. } => Some("create"),
        Action::MergePullRequest { .. } => Some("merge"),
        Action::CleanupCandidate { .. } => Some("cleanup"),
        Action::RemoveLabel { .. } => Some("remove_label"),
        Action::AddLabel { .. } | Action::AddLabels { .. } => Some("add_label"),
        Action::PublishCheckRun { .. } | Action::CompleteLegacyCheckRun { .. } => Some("check"),
        Action::Comment { .. } => Some("comment"),
        Action::React { .. } => Some("react"),
        Action::VerifyCandidateChecks { .. }
        | Action::VerifyMergeReadiness { .. }
        | Action::VerifyPullRequestHeadReuse { .. } => None,
    }
}

fn active_pr(coordinator: &Coordinator) -> Option<PrNumber> {
    coordinator
        .state()
        .core
        .active
        .as_ref()
        .map(|active| active.pr)
}

#[allow(clippy::too_many_arguments)]
fn answer(
    coordinator: &mut Coordinator,
    world: &mut World,
    case: &Case,
    fired: &mut Fired,
    rng: &mut Rng,
    now: u64,
    work: Work,
    stats: &mut Stats,
) -> Result<bool, String> {
    match &work.op {
        WorkOp::Command(command) => {
            stats.commands += 1;
            let mut may_have_landed = false;
            let result = match &command.action {
                Action::VerifyPullRequestHeadReuse { .. } => {
                    // The seeded harness stays on the ordinary candidate path;
                    // reuse has its own production-path tests in queue_api.
                    settle(CommandOutcome::PullRequestHeadReuseUnavailable)
                }
                Action::CreateCandidate { base_sha, .. } => {
                    if case.mode == Mode::CreateConflict
                        && command.pr == case.prs[0]
                        && !fired.create_failure
                    {
                        fired.create_failure = true;
                        settle(CommandOutcome::Failed {
                            kind: FailureKind::MergeConflict,
                            message: "candidate conflicts with base".into(),
                        })
                    } else if case.mode == Mode::LostCreate && !fired.create_failure {
                        fired.create_failure = true;
                        WorkResult::Command(Ok(CommandExecution::Retry(
                            "response lost during create".into(),
                        )))
                    } else {
                        let candidate = Candidate {
                            base: base_sha.clone(),
                            sha: rng.sha(),
                            tree: rng.sha(),
                        };
                        world
                            .candidates
                            .insert((command.pr, command.generation), candidate.clone());
                        may_have_landed = true;
                        settle(CommandOutcome::CandidateCreated {
                            base_sha: candidate.base,
                            candidate_sha: candidate.sha,
                            candidate_tree_sha: candidate.tree,
                        })
                    }
                }
                Action::VerifyCandidateChecks { candidate_sha } => {
                    world.checks_reads += 1;
                    stats.check_reads += 1;
                    let status = if world.lost_urgent.is_some() && !stats.periodic_urgent {
                        // Keep the first PR validating while the urgent PR has no hint.
                        CheckStatus::InProgress
                    } else if case.mode == Mode::ChecksFailure && command.pr == case.prs[0] {
                        CheckStatus::Completed {
                            conclusion: CheckConclusion::Failure,
                        }
                    } else {
                        CheckStatus::Completed {
                            conclusion: CheckConclusion::Success,
                        }
                    };
                    event(Event::ChecksObserved(ChecksObservation {
                        pr: command.pr,
                        generation: command.generation,
                        candidate_sha: candidate_sha.clone(),
                        checks: checks(candidate_sha, status),
                        seq: work.seq,
                    }))
                }
                Action::VerifyMergeReadiness {
                    base_sha,
                    candidate_sha,
                    ..
                } => {
                    let raced = case.mode == Mode::ReadinessRace && !fired.readiness_race;
                    if raced {
                        fired.readiness_race = true;
                    }
                    let candidate = world
                        .candidates
                        .get(&(command.pr, command.generation))
                        .cloned()
                        .unwrap_or_else(|| Candidate {
                            base: base_sha.clone(),
                            sha: candidate_sha.clone(),
                            tree: "d".repeat(40),
                        });
                    let base = if raced {
                        let mut observation = world.observation_fresh(command.pr);
                        world.seq = world.seq.saturating_add(1);
                        let fresh = rng.sha();
                        observation.base_sha = fresh.clone();
                        return coordinator
                            .apply_work(
                                now,
                                work.key,
                                event(Event::MergeReadinessObserved(MergeReadinessObservation {
                                    request_id: command.id,
                                    pr: command.pr,
                                    generation: command.generation,
                                    pull_request: observation,
                                    base_sha: fresh,
                                    candidate_ref_sha: candidate.sha.clone(),
                                    candidate_tree_sha: candidate.tree.clone(),
                                })),
                            )
                            .map_err(|error| format!("readiness apply failed: {error:?}"))
                            .map(|_| false);
                    } else {
                        base_sha.clone()
                    };
                    let observation = world.observation_fresh(command.pr);
                    event(Event::MergeReadinessObserved(MergeReadinessObservation {
                        request_id: command.id,
                        pr: command.pr,
                        generation: command.generation,
                        pull_request: observation,
                        base_sha: base,
                        candidate_ref_sha: candidate.sha.clone(),
                        candidate_tree_sha: candidate.tree.clone(),
                    }))
                }
                Action::MergePullRequest { .. } => {
                    let candidate = world
                        .candidates
                        .get(&(command.pr, command.generation))
                        .cloned()
                        .unwrap_or_else(|| Candidate {
                            base: "a".repeat(40),
                            sha: "c".repeat(40),
                            tree: "d".repeat(40),
                        });
                    // Mirror the production checkpoint callback: a new merge
                    // preflight must pass Gate and Handoff before any PUT.
                    // A denied checkpoint vetoes the preflight without a merge.
                    let mut handed_off = work.recovery;
                    if !work.recovery {
                        record_merge_intent(coordinator, command);
                        let context = coordinator.session().clone();
                        let pending = BTreeSet::new();
                        let gate = coordinator.checkpoint_squash(
                            command.id,
                            work.seq,
                            SquashCheckpoint::Gate,
                            &pending,
                            &context,
                        );
                        let handoff = gate
                            && coordinator.checkpoint_squash(
                                command.id,
                                work.seq,
                                SquashCheckpoint::Handoff,
                                &pending,
                                &context,
                            );
                        if !handoff {
                            return coordinator
                                .apply_work(
                                    now,
                                    work.key,
                                    WorkResult::Command(Ok(
                                        CommandExecution::SquashPreflightVetoed,
                                    )),
                                )
                                .map_err(|error| {
                                    format!("veto apply failed: {error:?} after {work:?}")
                                })
                                .map(|_| false);
                        }
                        handed_off = true;
                    }
                    if !handed_off {
                        settle(CommandOutcome::RevalidateChecks)
                    } else if case.mode == Mode::MergeConflict
                        && command.pr == case.prs[0]
                        && !fired.merge_conflict
                    {
                        fired.merge_conflict = true;
                        may_have_landed = true;
                        settle(CommandOutcome::Failed {
                            kind: FailureKind::MergeConflict,
                            message: "squash reported a conflict".into(),
                        })
                    } else if case.mode == Mode::LostMerge && !fired.lost_merge {
                        fired.lost_merge = true;
                        WorkResult::Command(Ok(CommandExecution::Retry(
                            "response lost during squash".into(),
                        )))
                    } else {
                        if work.recovery {
                            stats.merge_recoveries += 1;
                        }
                        stats.merge_settlements += 1;
                        world.mark_merged(command.pr);
                        may_have_landed = true;
                        settle(CommandOutcome::PullRequestMerged {
                            merge_sha: rng.sha(),
                            parent_sha: candidate.base,
                            tree_sha: candidate.tree,
                        })
                    }
                }
                Action::CleanupCandidate { .. } => {
                    world.candidates.remove(&(command.pr, command.generation));
                    settle(CommandOutcome::CandidateCleaned)
                }
                Action::RemoveLabel { label } => {
                    if let Some(pr) = world.prs.get_mut(&command.pr) {
                        pr.labels.remove(label);
                    }
                    settle(CommandOutcome::Completed)
                }
                Action::AddLabel { label } => {
                    if let Some(pr) = world.prs.get_mut(&command.pr) {
                        pr.labels.insert(label.clone());
                    }
                    settle(CommandOutcome::Completed)
                }
                Action::AddLabels { labels, .. } => {
                    if let Some(pr) = world.prs.get_mut(&command.pr) {
                        for label in labels {
                            pr.labels.insert(label.clone());
                        }
                    }
                    settle(CommandOutcome::Completed)
                }
                Action::PublishCheckRun { .. }
                | Action::CompleteLegacyCheckRun { .. }
                | Action::Comment { .. }
                | Action::React { .. } => settle(CommandOutcome::Completed),
            };
            coordinator
                .apply_work(now, work.key, result)
                .map_err(|error| format!("apply_work failed: {error:?} after {work:?}"))
                .map(|_| may_have_landed)
        }
        WorkOp::ObservePullRequest { number } => {
            let stale = work.key == WorkKey::Hint(*number)
                && world
                    .stale_read
                    .as_ref()
                    .is_some_and(|old| old.number == *number);
            let before = stale.then(|| {
                (
                    coordinator.state().core.clone(),
                    coordinator.state().outbox.clone(),
                    coordinator.pending_events.len(),
                )
            });
            let observation = if stale {
                let old = world.stale_read.take().unwrap();
                let tracked = &coordinator.state().core.pull_requests[number];
                if old.seq >= tracked.last_seq || old.head_sha == tracked.head_sha {
                    return Err(format!(
                        "I2 violated: PR {number} did not receive an outdated head"
                    ));
                }
                old
            } else {
                world.observation_fresh(*number)
            };
            coordinator
                .apply_work(
                    now,
                    work.key,
                    WorkResult::PullRequest(PullRequestFetch::Found(observation)),
                )
                .map_err(|error| format!("hint apply failed: {error:?}"))?;
            if let Some((core, outbox, events)) = before {
                if coordinator.state().core != core
                    || coordinator.state().outbox != outbox
                    || coordinator.pending_events.len() != events
                {
                    return Err(format!(
                        "I2 violated: stale head for PR {number} changed state or emitted effects"
                    ));
                }
                stats.stale_ignored = true;
            }
            Ok(false)
        }
        WorkOp::VerifyDefaultBranch => coordinator
            .apply_work(
                now,
                work.key,
                WorkResult::DefaultBranch(Ok(coordinator.state().config.base.clone())),
            )
            .map_err(|error| format!("default-branch apply failed: {error:?}"))
            .map(|_| false),
        WorkOp::ObserveQueue => {
            stats.reconciles += 1;
            let observations = world.list();
            let urgent = world.lost_urgent.filter(|pr| {
                !stats.periodic_urgent
                    && observations.iter().any(|observation| {
                        observation.number == *pr && observation.has_label("urgent")
                    })
            });
            if let Some(pr) = urgent {
                if stats.reconciles < 2
                    || now < coordinator.state().next_reconcile_at_ms
                    || coordinator
                        .state()
                        .core
                        .pull_requests
                        .get(&pr)
                        .is_none_or(|pr| pr.has_label("urgent"))
                {
                    return Err(format!("I5 violated: lost urgent PR {pr} did not first appear urgent on a periodic scan"));
                }
            }
            coordinator
                .apply_work(now, work.key, WorkResult::Queue(Ok(observations)))
                .map_err(|error| format!("reconcile apply failed: {error:?}"))?;
            if let Some(pr) = urgent {
                stats.periodic_urgent =
                    coordinator.state().core.pull_requests[&pr].has_label("urgent");
            }
            Ok(false)
        }
        WorkOp::Comment { .. } => coordinator
            .apply_work(
                now,
                work.key,
                WorkResult::Comment(Err("comment fixtures are not used".into())),
            )
            .map_err(|error| format!("comment apply failed: {error:?}"))
            .map(|_| false),
    }
}

/// A quiet queue is converged when nothing is active, queued, hinted or
/// waiting to merge/clean up, and reconciliation has completed at least once
/// after the inputs stopped. Periodic reconciliation itself keeps waking the
/// alarm, so wall-clock idleness is not a useful termination signal.
fn converged(coordinator: &Coordinator) -> bool {
    let core = &coordinator.state().core;
    core.active.is_none()
        && core.queue.is_empty()
        && core.paused.is_none()
        && coordinator.state().hints.is_empty()
        && coordinator.state().reconcile.is_none()
        && coordinator.state().last_reconcile_result.as_deref() == Some("ok")
        && coordinator.state().outbox.values().all(|entry| {
            !matches!(
                entry.command.action,
                Action::MergePullRequest { .. } | Action::CleanupCandidate { .. }
            )
        })
}

fn drain(
    coordinator: &mut Coordinator,
    world: &mut World,
    case: &Case,
    rng: &mut Rng,
    now: &mut u64,
    stats: &mut Stats,
) -> Result<(), String> {
    let mut fired = Fired::new();
    for _ in 0..800 {
        if converged(coordinator) {
            return Ok(());
        }
        if let Some(work) = coordinator.on_alarm(*now) {
            answer(coordinator, world, case, &mut fired, rng, *now, work, stats)?;
            record_events(coordinator, stats);
            continue;
        }
        let next = coordinator.next_alarm_at_ms(*now);
        *now = next.unwrap_or(*now + 60_000).max(*now + 1);
    }
    Err(format!(
        "convergence did not settle within 800 drain steps (active={:?}, queue={:?}, \
         hints={}, reconcile={:?}, last={:?}, outbox={:?})",
        coordinator.state().core.active,
        coordinator.state().core.queue,
        coordinator.state().hints.len(),
        coordinator.state().reconcile,
        coordinator.state().last_reconcile_result,
        coordinator
            .state()
            .outbox
            .values()
            .map(mutation_kind_of)
            .collect::<Vec<_>>()
    ))
}

fn mutation_kind_of(entry: &OutboxEntry) -> &'static str {
    mutation_kind(&entry.command.action).unwrap_or("read")
}

fn failure_category(error: &str) -> &'static str {
    let error = error.lines().next().unwrap_or_default();
    for (needle, category) in [
        ("I1 violated", "I1"),
        ("I2 violated", "I2"),
        ("I4 violated", "I4"),
        ("I5 violated", "I5"),
        ("scheduled deliveries were not consumed", "I3-deliveries"),
        ("convergence did not settle", "I3-convergence"),
        ("no checks observation", "I3-no-checks"),
        ("unexpected safety pause", "I3-pause"),
        ("active candidate survived", "I3-active"),
        ("queue did not drain", "I3-queue"),
        ("reconciliation did not complete", "I3-reconcile"),
        ("did not reach a merged terminal state", "I3-terminal"),
        ("did not merge after the affected PR left", "I3-terminal"),
        ("unexpected dequeue in successful mode", "I4-unexpected"),
        ("I3 violated", "I3"),
        ("production merge path errored", "production-merge"),
        ("readiness apply failed", "readiness-apply"),
        ("hint apply failed", "hint-apply"),
        ("reconcile apply failed", "reconcile-apply"),
        ("apply_work failed", "apply-work"),
    ] {
        if error.contains(needle) {
            return category;
        }
    }
    "other"
}

fn expected_dequeue(mode: Mode) -> Option<DequeueReason> {
    match mode {
        Mode::ChecksFailure => Some(DequeueReason::CheckFailed),
        Mode::CreateConflict | Mode::MergeConflict => Some(DequeueReason::MergeConflict),
        Mode::ExternalPush => Some(DequeueReason::ExternalPush),
        Mode::ClosePr => Some(DequeueReason::Closed),
        Mode::Timeout => Some(DequeueReason::TimedOut),
        _ => None,
    }
}

fn assert_case_result(
    case: &Case,
    stats: &Stats,
    urgent: Option<PrNumber>,
    delivery_effect_open: Option<bool>,
    merge_generations: &BTreeMap<(PrNumber, u64), u64>,
) -> Result<(), String> {
    if stats.unmatched_merges != 0 {
        return Err(format!(
            "I1 violated: {} merge(s) settled with matched=false in random mode {:?}",
            stats.unmatched_merges, case.mode
        ));
    }

    let mut seen_dequeues = BTreeSet::new();
    for (pr, generation, _) in &stats.dequeues {
        if !seen_dequeues.insert(*pr) {
            return Err(format!(
                "I2/I3 violated: PR {pr} produced more than one dequeue event"
            ));
        }
        if *generation == 0 {
            return Err(format!(
                "I3 violated: PR {pr} dequeued without a generation"
            ));
        }
    }
    let merged_set: BTreeSet<PrNumber> = stats.merged_order.iter().copied().collect();
    if merged_set.len() != stats.merged_order.len() {
        return Err(format!(
            "I2/I3 violated: duplicate merged event per PR: {:?}",
            stats.merged_order
        ));
    }
    // Every successful merge must name the generation of an actual merge
    // command, not just any PR.
    for (pr, generation) in &stats.merged {
        if *generation == 0 {
            return Err(format!("I3 violated: PR {pr} merged without a generation"));
        }
        if !merge_generations.contains_key(&(*pr, *generation)) {
            return Err(format!(
                "I3 violated: merged event PR {pr} generation {generation} has no merge command"
            ));
        }
    }
    for (pr, generation, _) in &stats.dequeues {
        if *generation == 0 {
            return Err(format!(
                "I3 violated: PR {pr} dequeued without a generation"
            ));
        }
        if stats.merged.iter().any(|(merged_pr, merged_generation)| {
            merged_pr == pr && merged_generation == generation
        }) {
            return Err(format!(
                "I3/I4 violated: PR {pr} generation {generation} both merged and dequeued"
            ));
        }
    }

    let target = case.prs[0];
    match case.mode {
        Mode::Happy | Mode::LostCreate | Mode::LostMerge | Mode::ReadinessRace => {
            for pr in &case.prs {
                if !merged_set.contains(pr) {
                    return Err(format!(
                        "I3 violated: PR {pr} did not reach a merged terminal state: {:?}",
                        stats.merged_order
                    ));
                }
            }
            if !stats.dequeues.is_empty() {
                return Err(format!(
                    "I2/I4 violated: unexpected dequeue in successful mode: {:?}",
                    stats.dequeues
                ));
            }
        }
        Mode::UrgentSwitch => {
            for pr in &case.prs {
                if !merged_set.contains(pr) {
                    return Err(format!(
                        "I5 violated: PR {pr} did not merge after urgent handoff: {:?}",
                        stats.merged_order
                    ));
                }
            }
            if let Some(urgent) = urgent {
                // At promotion at most one candidate was active. The urgent PR
                // may follow it, but every other waiting PR must follow urgent.
                let urgent_position = stats.merged_order.iter().position(|pr| *pr == urgent);
                if urgent_position.is_none_or(|position| position > 1) {
                    return Err(format!(
                        "I5 violated: urgent PR {urgent} was not at the front of the waiting \
                         queue behind an active candidate: {:?}",
                        stats.merged_order
                    ));
                }
            }
            if !stats.dequeues.is_empty() {
                return Err(format!(
                    "I5 violated: urgent reorder dequeued instead of merging: {:?}",
                    stats.dequeues
                ));
            }
        }
        _ => {
            let expected = expected_dequeue(case.mode).expect("failure mode has a reason");
            let target_dequeues: Vec<&(PrNumber, u64, DequeueReason)> = stats
                .dequeues
                .iter()
                .filter(|(pr, _, _)| *pr == target)
                .collect();
            // A fixed failure is always observed. An external push/close is
            // only required to dequeue if it happened while the PR was still
            // open and labelled; if it landed after a legitimate merge, the
            // terminal state is merged, not dequeued.
            let must_dequeue = matches!(
                case.mode,
                Mode::ChecksFailure | Mode::CreateConflict | Mode::MergeConflict | Mode::Timeout
            ) || delivery_effect_open == Some(true);
            if must_dequeue {
                if target_dequeues.len() != 1 || target_dequeues[0].2 != expected {
                    return Err(format!(
                        "I4 violated: PR {target} expected exactly one {expected:?} dequeue, got {:?}",
                        stats.dequeues
                    ));
                }
                if merged_set.contains(&target) {
                    return Err(format!(
                        "I3/I4 violated: PR {target} both dequeued and merged"
                    ));
                }
            } else if !target_dequeues.is_empty() || !merged_set.contains(&target) {
                return Err(format!(
                    "I4 violated: PR {target} did not end merged without a dequeue: {:?}",
                    stats.dequeues
                ));
            }
            for pr in &case.prs[1..] {
                if !merged_set.contains(pr) {
                    return Err(format!(
                        "I3 violated: queued PR {pr} did not merge after the affected PR left: {:?}",
                        stats.merged_order
                    ));
                }
            }
        }
    }
    Ok(())
}

fn run_case(seed: u64, max_steps: usize, deliveries: &mut Vec<Delivery>) -> Result<(), String> {
    let case = case_for(seed);
    let mut rng = Rng::new(seed);
    let mut coordinator = coordinator();
    coordinator.state.next_reconcile_at_ms = 0;
    let mut world = World::new(&case, &mut rng);
    let mut urgent = None;
    for delivery in deliveries.iter() {
        match delivery.kind {
            DeliveryKind::Urgent { pr } => {
                urgent = Some(pr);
                if delivery.lost {
                    world.lost_urgent = Some(pr);
                }
            }
            DeliveryKind::StaleRead { pr } => {
                // Archive the original head, then advance it before the initial scan.
                world.stale_read = Some(world.observation_fresh(pr));
                world.external_push(pr, rng.sha());
            }
            _ => {}
        }
    }
    let stale_scheduled = world.stale_read.is_some();
    let mut fired = Fired::new();
    let mut stats = Stats::default();
    let mut delivery_effect_open: Option<bool> = None;
    let mut issued: BTreeMap<u64, &'static str> = BTreeMap::new();
    let mut landed: BTreeSet<u64> = BTreeSet::new();
    let mut merge_commands: BTreeMap<(PrNumber, u64), u64> = BTreeMap::new();
    let mut now = 1_000u64;
    let mut trace: Vec<String> = Vec::new();
    let mut reconciles_at_input_stop = None;

    for step in 0..max_steps.saturating_add(800) {
        if step >= max_steps && !deliveries.is_empty() {
            return Err(format!(
                "I3 violated: scheduled deliveries were not consumed before the step cap: {deliveries:?}\ntrace: {trace:?}"
            ));
        }
        stats.steps += 1;
        process_deliveries(
            &mut coordinator,
            &mut world,
            &mut delivery_effect_open,
            deliveries,
            now,
            &mut trace,
        );
        if deliveries.is_empty() {
            let at_stop = *reconciles_at_input_stop.get_or_insert(stats.reconciles);
            if stats.reconciles > at_stop && converged(&coordinator) {
                break;
            }
        }

        if case.mode == Mode::Timeout
            && !fired.timeout
            && coordinator.state().core.active.is_some()
            && !world.candidates.is_empty()
        {
            fired.timeout = true;
            now = now.saturating_add(61 * 60 * 1_000);
        }

        let next_delivery = deliveries.iter().map(|delivery| delivery.at_ms).min();
        let Some(work) = coordinator.on_alarm(now) else {
            let next_alarm = coordinator.next_alarm_at_ms(now);
            let next = match (next_alarm, next_delivery) {
                (Some(alarm), Some(delivery)) => Some(alarm.min(delivery)),
                (Some(alarm), None) => Some(alarm),
                (None, Some(delivery)) => Some(delivery),
                (None, None) => None,
            };
            now = next.unwrap_or(now + 60_000).max(now + 1);
            continue;
        };
        trace.push(describe(&work));

        if let WorkOp::Command(command) = &work.op {
            if let Some(kind) = mutation_kind(&command.action) {
                if issued.insert(command.id, kind).is_some() && !work.recovery {
                    // Only a command that may already have landed needs a
                    // read-first replay. A preflight that never mutated the
                    // world (for example a merge Retry in the Reading phase)
                    // may be reissued as a fresh attempt; that is the
                    // production `Reading -> Ready` contract, not a duplicate
                    // external action.
                    if landed.contains(&command.id) {
                        return Err(format!(
                            "I2 violated: command {} ({kind}) was issued again after it may \
                             have landed, without a read-first recovery\n\
                             trace tail: {:?}",
                            command.id,
                            trace.iter().rev().take(8).collect::<Vec<_>>()
                        ));
                    }
                } else if kind == "merge" {
                    let key = (command.pr, command.generation);
                    if merge_commands
                        .insert(key, command.id)
                        .is_some_and(|previous| previous != command.id)
                    {
                        return Err(format!(
                            "I5 violated: a second merge command was issued for PR {} \
                             generation {}\ntrace: {:?}",
                            command.pr, command.generation, trace
                        ));
                    }
                }
            }
        }

        let may_have_landed = answer(
            &mut coordinator,
            &mut world,
            &case,
            &mut fired,
            &mut rng,
            now,
            work.clone(),
            &mut stats,
        )?;
        if may_have_landed {
            if let WorkOp::Command(command) = &work.op {
                landed.insert(command.id);
            }
        }
        record_events(&mut coordinator, &mut stats);

        // Structural invariants after every applied transition.
        let core = &coordinator.state().core;
        let mut seen = BTreeSet::new();
        for pr in &core.queue {
            if !seen.insert(*pr) {
                return Err(format!("queue contains PR {pr} twice after {trace:?}"));
            }
        }
        let merges: Vec<&Command> = coordinator
            .state()
            .outbox
            .values()
            .filter(|entry| matches!(entry.command.action, Action::MergePullRequest { .. }))
            .map(|entry| &entry.command)
            .collect();
        if merges.len() > 1 {
            return Err(format!(
                "I5 violated: {} merge commands pending: {:?}",
                merges.len(),
                trace
            ));
        }
        if core.paused.is_some() {
            break;
        }
    }

    let paused = coordinator
        .state()
        .core
        .paused
        .as_ref()
        .map(|pause| pause.reason);
    if let Some(reason) = paused {
        return Err(format!(
            "I3 violated: unexpected safety pause {reason:?} in mode {:?}\ntrace: {:?}",
            case.mode, trace
        ));
    }

    if reconciles_at_input_stop.is_none_or(|at_stop| stats.reconciles <= at_stop)
        || !converged(&coordinator)
    {
        return Err(format!(
            "I3 violated: convergence did not settle after input stop\ntrace tail: {:?}",
            trace.iter().rev().take(16).collect::<Vec<_>>()
        ));
    }
    if stale_scheduled && !stats.stale_ignored {
        return Err(
            "I2 violated: a scheduled late observation was never served through a hint read".into(),
        );
    }
    if world.lost_urgent.is_some() && !stats.periodic_urgent {
        return Err(
            "I5 violated: lost urgent label was not applied by periodic reconciliation".into(),
        );
    }
    let has_checks_mode = matches!(
        case.mode,
        Mode::Happy
            | Mode::ChecksFailure
            | Mode::MergeConflict
            | Mode::LostMerge
            | Mode::ReadinessRace
    );
    if stats.check_reads == 0 && has_checks_mode {
        return Err(format!(
            "I3 violated: no checks observation was read\nstats: steps={} commands={} merges={}\ntrace: {:?}",
            stats.steps, stats.commands, stats.merge_settlements, trace
        ));
    }
    assert_case_result(&case, &stats, urgent, delivery_effect_open, &merge_commands).map_err(
        |error| {
            format!(
            "{error}\nstats: steps={} commands={} merges={} dequeues={:?} merged={:?}\ntrace: {:?}",
            stats.steps,
            stats.commands,
            stats.merge_settlements,
            stats.dequeues,
            stats.merged_order,
            trace
        )
        },
    )?;
    Ok(())
}

fn describe(work: &Work) -> String {
    let key = format!("{:?}", work.key);
    let op = match &work.op {
        WorkOp::Command(command) => format!("command/{:?}", command.action.kind()),
        WorkOp::ObservePullRequest { number } => format!("observe-pr-{number}"),
        WorkOp::VerifyDefaultBranch => "verify-default".into(),
        WorkOp::ObserveQueue => "observe-queue".into(),
        WorkOp::Comment { comment_id } => format!("comment-{comment_id}"),
    };
    format!("{key}:{op}:recovery={}", work.recovery)
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn minimize_deliveries<F>(deliveries: &mut Vec<Delivery>, error: &mut String, mut run: F)
where
    F: FnMut(&mut Vec<Delivery>) -> Result<(), String>,
{
    let category = failure_category(error);
    if matches!(category, "other" | "I3-deliveries") {
        return;
    }
    let mut index = 0;
    while index < deliveries.len() {
        let mut candidate = deliveries.clone();
        candidate.remove(index);
        let mut pending = candidate.clone();
        if let Err(candidate_error) = run(&mut pending) {
            if pending.is_empty() && failure_category(&candidate_error) == category {
                *deliveries = candidate;
                *error = candidate_error;
                index = 0;
                continue;
            }
        }
        index += 1;
    }
}

pub(crate) fn repro_command(test: &str, seed: u64, exact_case: &str, ignored: bool) -> String {
    let ignored_flag = if ignored { " --ignored" } else { "" };
    format!(
        "MERGESPAN_FULL_CI_SEED={seed} {exact_case} cargo test --locked \
         -p mergespan-engine --lib {test} -- --exact{ignored_flag} --nocapture"
    )
}

fn seeded_deliveries(seed: u64) -> Vec<Delivery> {
    // Keep replay RNG independent of the schedule without reusing world SHAs.
    deliveries_for(&case_for(seed), &mut Rng::new(seed ^ 0xD311_7E12))
}

fn run_seeds(seeds: usize, steps: usize, label: &str, ignored: bool) {
    let seed = std::env::var("MERGESPAN_FULL_CI_SEED").ok().map(|value| {
        value
            .parse::<u64>()
            .expect("MERGESPAN_FULL_CI_SEED must be an integer")
    });
    let exact_deliveries = std::env::var("MERGESPAN_FULL_CI_DELIVERIES")
        .ok()
        .map(|value| {
            assert!(
                seed.is_some(),
                "MERGESPAN_FULL_CI_DELIVERIES requires a seed"
            );
            serde_json::from_str::<Vec<Delivery>>(&value)
                .expect("invalid MERGESPAN_FULL_CI_DELIVERIES")
        });
    let run = |seed| {
        let mut deliveries = exact_deliveries
            .clone()
            .unwrap_or_else(|| seeded_deliveries(seed));
        let mut pending = deliveries.clone();
        if let Err(mut error) = run_case(seed, steps, &mut pending) {
            if exact_deliveries.is_none() {
                minimize_deliveries(&mut deliveries, &mut error, |candidate| {
                    run_case(seed, steps, candidate)
                });
            }
            let category = failure_category(&error);
            let mode = case_for(seed).mode;
            let exact_case = format!(
                "MERGESPAN_FULL_CI_STEPS={steps} MERGESPAN_FULL_CI_DELIVERIES='{}'",
                serde_json::to_string(&deliveries).unwrap()
            );
            let test = format!("{}::{label}", module_path!().split_once("::").unwrap().1);
            panic!(
                "{label} failed seed={seed} mode={mode:?} category={category}\n{error}\nrepro: {}",
                repro_command(&test, seed, &exact_case, ignored)
            );
        }
    };
    if let Some(seed) = seed {
        run(seed);
    } else {
        (1..=seeds as u64).for_each(run);
    }
}

#[test]
fn full_ci_delivery_plan_covers_redelivery_and_loss() {
    let mut seen_push = false;
    let mut seen_urgent = false;
    let mut seen_close = false;
    let mut lost_urgent = None;
    let mut stale = None;
    for seed in 1..=200 {
        let case = case_for(seed);
        let deliveries = seeded_deliveries(seed);
        match case.mode {
            Mode::ExternalPush => {
                seen_push = true;
                assert!(
                    deliveries
                        .iter()
                        .filter(|d| matches!(d.kind, DeliveryKind::Push { .. }))
                        .count()
                        >= 2
                );
                assert!(
                    deliveries
                        .iter()
                        .filter(|d| matches!(d.kind, DeliveryKind::Reconcile))
                        .count()
                        >= 1
                );
                let lost: Vec<bool> = deliveries
                    .iter()
                    .filter(|d| matches!(d.kind, DeliveryKind::Push { .. }))
                    .map(|d| d.lost)
                    .collect();
                assert!(
                    lost.iter().all(|l| *l == lost[0]),
                    "a lost delivery must be lost on redelivery too"
                );
            }
            Mode::UrgentSwitch => {
                seen_urgent = true;
                assert!(
                    deliveries
                        .iter()
                        .filter(|d| matches!(d.kind, DeliveryKind::Urgent { .. }))
                        .count()
                        >= 2
                );
                if deliveries.iter().any(|delivery| delivery.lost) {
                    assert!(deliveries.iter().all(|delivery| delivery.lost
                        && matches!(delivery.kind, DeliveryKind::Urgent { .. })));
                    lost_urgent.get_or_insert((seed, deliveries));
                }
            }
            Mode::Happy
                if deliveries
                    .iter()
                    .any(|delivery| matches!(delivery.kind, DeliveryKind::StaleRead { .. })) =>
            {
                stale.get_or_insert((seed, deliveries));
            }
            Mode::ClosePr => {
                seen_close = true;
                assert!(
                    deliveries
                        .iter()
                        .filter(|d| matches!(d.kind, DeliveryKind::Close { .. }))
                        .count()
                        >= 2
                );
            }
            _ => {}
        }
    }
    assert!(
        seen_push && seen_urgent && seen_close,
        "the seeded range must cover all reorder deliveries"
    );
    for (seed, mut deliveries) in [
        lost_urgent.expect("lost urgent seed"),
        stale.expect("stale head seed"),
    ] {
        run_case(seed, 120, &mut deliveries).unwrap();
    }
}

#[test]
fn full_ci_repro_command_is_the_exact_failing_test() {
    assert_eq!(
        repro_command("queue_api::tests::full_ci_i1_seeded_long", 25, "MERGESPAN_FULL_CI_VARIANT=7", true),
        "MERGESPAN_FULL_CI_SEED=25 MERGESPAN_FULL_CI_VARIANT=7 cargo test --locked \
         -p mergespan-engine --lib queue_api::tests::full_ci_i1_seeded_long -- --exact --ignored --nocapture"
    );
    assert_eq!(
        repro_command("coordinator::full_ci_tests::full_ci_seeded_short", 7, "MERGESPAN_FULL_CI_DELIVERIES='[]'", false),
        "MERGESPAN_FULL_CI_SEED=7 MERGESPAN_FULL_CI_DELIVERIES='[]' cargo test --locked \
         -p mergespan-engine --lib coordinator::full_ci_tests::full_ci_seeded_short -- --exact --nocapture"
    );
}

#[test]
fn full_ci_delivery_minimizer_preserves_only_consumed_failures() {
    let terminal = "I3 violated: PR 1 did not reach a merged terminal state";
    let [first, second, extra] = [1000, 1001, 1002].map(|at_ms| Delivery {
        at_ms,
        kind: DeliveryKind::Reconcile,
        lost: false,
        needs_tracked: false,
    });
    let mut deliveries = vec![first.clone(), second.clone(), extra];
    let mut error = terminal.to_string();
    let run = |pending: &mut Vec<Delivery>| -> Result<(), String> {
        if pending.contains(&first) && pending.contains(&second) {
            pending.clear();
            Err(terminal.into())
        } else if pending.contains(&second) {
            // Same category, but a required delivery never arrived.
            Err(terminal.into())
        } else {
            pending.clear();
            Err("I3 violated: queue did not drain".into())
        }
    };
    minimize_deliveries(&mut deliveries, &mut error, run);
    assert_eq!(deliveries, [first.clone(), second.clone()]);
    let mut replay = serde_json::from_str(&serde_json::to_string(&deliveries).unwrap()).unwrap();
    assert_eq!(replay, deliveries);
    assert_eq!(run(&mut replay).unwrap_err(), error);
    assert!(replay.is_empty());

    let mut unconsumed = seeded_deliveries(1);
    let mut error = run_case(1, 0, &mut unconsumed).unwrap_err();
    assert_eq!(failure_category(&error), "I3-deliveries");
    minimize_deliveries(&mut unconsumed, &mut error, |pending| {
        run_case(1, 0, pending)
    });
    assert_eq!(unconsumed, seeded_deliveries(1));
}

#[test]
fn full_ci_failure_category_is_stable() {
    assert_eq!(
        failure_category("I1 violated: ... from seed=1\n... about: trace"),
        "I1"
    );
    assert_eq!(failure_category("I2 violated: command ..."), "I2");
    assert_eq!(
        failure_category("I3 violated: active candidate survived ..."),
        "I3-active"
    );
    assert_eq!(
        failure_category("scheduled deliveries were not consumed ..."),
        "I3-deliveries"
    );
    assert_eq!(failure_category("I4 violated: PR 1 ..."), "I4");
    assert_eq!(failure_category("I5 violated: urgent ..."), "I5");
    assert_eq!(failure_category("some unknown error"), "other");
}

#[test]
fn full_ci_seeded_short() {
    // Short sample: already included in the shared action's
    // `cargo test --locked --workspace` step. It is kept as a separately
    // runnable, scaled-down seed set, not as a second CI step.
    run_seeds(
        env_usize("MERGESPAN_FULL_CI_SEEDS", 8),
        env_usize("MERGESPAN_FULL_CI_STEPS", 120),
        "full_ci_seeded_short",
        false,
    );
}

#[test]
#[ignore = "nightly Full CI A long sample; run explicitly with --ignored"]
fn full_ci_seeded_long() {
    run_seeds(
        env_usize("MERGESPAN_FULL_CI_SEEDS", 200),
        env_usize("MERGESPAN_FULL_CI_STEPS", 400),
        "full_ci_seeded_long",
        true,
    );
}

// ---------------------------------------------------------------------------
// I2: replay and late observations add no user-visible action
// ---------------------------------------------------------------------------

#[test]
fn full_ci_i2_replayed_delivery_and_late_observation_add_no_command() {
    let mut queue = coordinator();
    queue.on_webhook_hint(10, WebhookHint::PullRequest { number: 1 });
    // A second delivery of the same hint coalesces before any read.
    queue.on_webhook_hint(10, WebhookHint::PullRequest { number: 1 });
    let work = next_work(&mut queue, 10);
    let observation = pr_obs(1, "head1", "base1", work.seq);
    queue
        .apply_work(
            10,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(observation.clone())),
        )
        .unwrap();
    let _ = queue.take_events();

    let commands_after_first = queue.state().core.next_command_id;
    let outbox_after_first: Vec<_> = queue.state().outbox.keys().copied().collect();
    assert!(commands_after_first > 0);

    // The exact same result replayed is not a new authoritative transition,
    // and cannot add a duplicate external action.
    assert!(queue
        .apply_work(
            10,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(observation.clone())),
        )
        .is_err());
    assert_eq!(queue.state().core.next_command_id, commands_after_first);
    assert_eq!(
        queue.state().outbox.keys().copied().collect::<Vec<_>>(),
        outbox_after_first
    );

    // A later delivery carrying an older observation is a stale event: the
    // read may happen, but the core must ignore it and add nothing.
    queue.on_webhook_hint(11, WebhookHint::PullRequest { number: 1 });
    let mut late = observation.clone();
    late.seq = late.seq.saturating_sub(1);
    late.head_sha = "head-late".into();
    queue
        .apply_work(
            11,
            WorkKey::Hint(1),
            WorkResult::PullRequest(PullRequestFetch::Found(late)),
        )
        .unwrap();
    assert_eq!(queue.state().core.next_command_id, commands_after_first);
    assert_eq!(
        queue.state().outbox.keys().copied().collect::<Vec<_>>(),
        outbox_after_first
    );
    assert!(queue.take_events().is_empty());
}

// ---------------------------------------------------------------------------
// I4: exact dequeue reasons
// ---------------------------------------------------------------------------

#[test]
fn full_ci_i4_dequeue_reasons_are_specific() {
    // CI failure.
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 100);
    complete_create(&mut queue, 100);
    let (work, command) = loop {
        let (work, command) = next_command(&mut queue, 100);
        if matches!(command.action, Action::VerifyCandidateChecks { .. }) {
            break (work, command);
        }
        queue
            .apply_work(100, work.key, settle(CommandOutcome::Completed))
            .unwrap();
    };
    assert!(matches!(
        command.action,
        Action::VerifyCandidateChecks { ref candidate_sha } if candidate_sha == "cand1"
    ));
    queue
        .apply_work(
            100,
            work.key,
            event(Event::ChecksObserved(ChecksObservation {
                pr: 1,
                generation: command.generation,
                candidate_sha: "cand1".into(),
                checks: failed_checks("cand1"),
                seq: work.seq,
            })),
        )
        .unwrap();
    assert_eq!(
        dequeue_reason(&queue.take_events()),
        Some(DequeueReason::CheckFailed),
        "a failed required check is CheckFailed"
    );

    // Candidate creation conflict.
    let mut queue = coordinator();
    boot_queued_pr(&mut queue, 110);
    let (work, _) = next_command(&mut queue, 110);
    queue
        .apply_work(
            110,
            work.key,
            settle(CommandOutcome::Failed {
                kind: FailureKind::MergeConflict,
                message: "conflict".into(),
            }),
        )
        .unwrap();
    assert_eq!(
        dequeue_reason(&queue.take_events()),
        Some(DequeueReason::MergeConflict)
    );

    // Squash conflict.
    let mut queue = coordinator();
    let (work, _) = create_and_reach_merge(&mut queue, 120);
    queue
        .apply_work(
            120,
            work.key,
            settle(CommandOutcome::Failed {
                kind: FailureKind::MergeConflict,
                message: "conflict".into(),
            }),
        )
        .unwrap();
    assert_eq!(
        dequeue_reason(&queue.take_events()),
        Some(DequeueReason::MergeConflict)
    );

    // External push while a candidate is ready.
    let mut queue = coordinator();
    let _ = create_and_reach_merge(&mut queue, 130);
    queue.on_webhook_hint(131, WebhookHint::PullRequest { number: 1 });
    queue
        .apply_work(
            131,
            WorkKey::Hint(1),
            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(
                1,
                "head-pushed",
                "base1",
                queue.state().next_seq + 1,
            ))),
        )
        .unwrap();
    assert_eq!(
        dequeue_reason(&queue.take_events()),
        Some(DequeueReason::ExternalPush)
    );
    assert!(queue
        .state()
        .outbox
        .values()
        .all(|entry| !matches!(entry.command.action, Action::MergePullRequest { .. })));

    // Validation timeout.
    let mut queue = coordinator();
    let _ = create_and_reach_merge(&mut queue, 140);
    let started = queue
        .state()
        .core
        .active
        .as_ref()
        .and_then(|active| active.validation_started_at_ms)
        .expect("validation window");
    let deadline = started.saturating_add(queue.state().config.timeout_ms());
    let _ = queue.on_alarm(deadline);
    assert_eq!(
        dequeue_reason(&queue.take_events()),
        Some(DequeueReason::TimedOut)
    );

    // Closed pull request.
    let mut queue = coordinator();
    let _ = create_and_reach_merge(&mut queue, 150);
    queue.on_webhook_hint(151, WebhookHint::PullRequest { number: 1 });
    let mut closed = pr_obs(1, "head1", "base1", queue.state().next_seq + 1);
    closed.state = PrState::Closed;
    queue
        .apply_work(
            151,
            WorkKey::Hint(1),
            WorkResult::PullRequest(PullRequestFetch::Found(closed)),
        )
        .unwrap();
    assert_eq!(
        dequeue_reason(&queue.take_events()),
        Some(DequeueReason::Closed)
    );

    // A squash refused after the validation deadline is currently reported
    // as CheckFailed by the dashboard contract. This is the approved reason
    // vocabulary, not a conflict; the test pins the observed mapping.
    let mut queue = coordinator();
    let (work, merge) = create_and_reach_merge(&mut queue, 160);
    record_merge_intent(&mut queue, &merge);
    let started = queue
        .state()
        .core
        .active
        .as_ref()
        .and_then(|active| active.validation_started_at_ms)
        .expect("validation window");
    let deadline = started.saturating_add(queue.state().config.timeout_ms());
    queue
        .apply_work(
            deadline,
            work.key,
            settle(CommandOutcome::SquashRefused {
                message: "squash refused: required check is expected".into(),
                unmerged_confirmed: true,
            }),
        )
        .unwrap();
    assert_eq!(
        dequeue_reason(&queue.take_events()),
        Some(DequeueReason::CheckFailed),
        "squash refusal is a candidate-validation failure in the reason contract"
    );
}

// ---------------------------------------------------------------------------
// Workflow App permission refusal: production adapter + persisted outputs
// ---------------------------------------------------------------------------

#[test]
fn full_ci_workflow_permission_refusal_uses_the_actual_api_mock_and_persists_detail() {
    use std::cell::RefCell;
    use std::future::Future;
    use std::task::{Context as TaskContext, Poll, Waker};

    use crate::queue_api::{CommandExecution as ApiExecution, QueueSession, SessionContext};
    use mergespan_core::Config;
    use mergespan_github::api::{
        GitHubApi, Method, Transport, TransportRequest, TransportResponse,
    };
    use mergespan_github::auth::{Auth, Signer};
    use mergespan_github::error::{SignerError, TransportError};
    use mergespan_github::model::Repo;

    struct NoSign;
    impl Signer for NoSign {
        async fn sign_rs256(&self, _: &[u8]) -> Result<Vec<u8>, SignerError> {
            Ok(vec![0x5a; 256])
        }
    }

    #[derive(Clone)]
    struct RecordedRequest {
        method: Method,
        url: String,
        observe_only: bool,
        timeout_ms: Option<u64>,
    }

    #[derive(Clone, Default)]
    struct WorkflowApi {
        requests: std::rc::Rc<RefCell<Vec<RecordedRequest>>>,
        compare_rate_limited: bool,
    }

    impl Transport for WorkflowApi {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            let url = request.url.split('?').next().unwrap().to_owned();
            self.requests.borrow_mut().push(RecordedRequest {
                method: request.method,
                url: url.clone(),
                observe_only: request.observe_only,
                timeout_ms: request.timeout_ms,
            });
            let a = "a".repeat(40);
            let b = "b".repeat(40);
            let merge_base = "c".repeat(40);
            if self.compare_rate_limited && url.contains("/compare/") {
                return Ok(TransportResponse {
                    status: 429,
                    body: br#"{"message":"rate limited"}"#.to_vec(),
                    headers: vec![
                        ("retry-after".into(), "1".into()),
                        ("x-ratelimit-remaining".into(), "0".into()),
                    ],
                });
            }
            let (status, body) = if url.ends_with("/pulls/7") {
                (
                    200,
                    serde_json::json!({
                        "number": 7, "state": "open", "draft": false, "merged": false,
                        "labels": [{"name": "queue"}],
                        "head": {"sha": b, "ref": "topic",
                                 "repo": {"id": 1, "full_name": "acme/demo"}},
                        "base": {"sha": a, "ref": "main",
                                 "repo": {"id": 1, "full_name": "acme/demo"}}
                    }),
                )
            } else if url.ends_with("/contents/.github/mergespan.toml") {
                (
                    200,
                    serde_json::json!({
                        "type": "file", "encoding": "base64",
                        "content": "cmVxdWlyZWRfY2hlY2tzID0gWydidWlsZCddCnNhbWVfcmVwb19vbmx5ID0gdHJ1ZQo=",
                        "sha": "f".repeat(40), "path": ".github/mergespan.toml", "size": 51
                    }),
                )
            } else if url.ends_with("/branches/main") {
                (
                    200,
                    serde_json::json!({"name": "main", "commit": {"sha": a}}),
                )
            } else if url.ends_with("/branches/mergespan%2Fqueue%2F7") {
                (404, serde_json::json!({"message": "Not Found"}))
            } else if request.method == Method::Post && url.ends_with("/git/refs") {
                (
                    201,
                    serde_json::json!({
                        "ref": "refs/heads/mergespan/queue/7",
                        "object": {"sha": a}
                    }),
                )
            } else if request.method == Method::Post && url.ends_with("/merges") {
                (
                    409,
                    serde_json::json!({
                        "message": "Repository rule violations found refusing to allow a GitHub \
                                    App to create or update workflow \
                                    .github/workflows/verify.yml without workflows permission"
                    }),
                )
            } else if url.contains("/compare/") {
                let requested = url.split_once("/compare/").unwrap().1;
                let (left, _right) = requested.split_once("...").unwrap();
                if left == merge_base {
                    (
                        200,
                        serde_json::json!({
                            "status": "ahead", "ahead_by": 1, "behind_by": 0,
                            "total_commits": 1,
                            "base_commit": {"sha": merge_base},
                            "merge_base_commit": {"sha": merge_base},
                            "commits": [],
                            "files": [
                                {"filename": ".github/workflows/verify.yml",
                                 "status": "modified"}
                            ]
                        }),
                    )
                } else {
                    (
                        200,
                        serde_json::json!({
                            "status": "diverged", "ahead_by": 1, "behind_by": 2,
                            "total_commits": 3,
                            "base_commit": {"sha": a},
                            "merge_base_commit": {"sha": merge_base},
                            "commits": [],
                            "files": [
                                {"filename": ".github/workflows/verify.yml",
                                 "status": "modified"}
                            ]
                        }),
                    )
                }
            } else {
                panic!("unexpected request {url}");
            };
            Ok(TransportResponse {
                status,
                body: serde_json::to_vec(&body).unwrap(),
                headers: vec![],
            })
        }
    }

    fn poll_ready<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut TaskContext::from_waker(Waker::noop()))
        {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("test transport yielded"),
        }
    }

    let base_sha = "a".repeat(40);
    let head_sha = "b".repeat(40);
    let config = Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap();
    let mut queue = Coordinator::new(
        "acme/demo",
        Config::from_toml(
            "required_checks = ['build']\nsame_repo_only = true\nci_mode = 'queue_only'",
        )
        .unwrap(),
        Some("cfg".into()),
    );
    queue.state.next_reconcile_at_ms = 9_000_000;
    queue.on_webhook_hint(1_000, WebhookHint::PullRequest { number: 7 });
    let work = next_work(&mut queue, 1_000);
    assert!(matches!(work.op, WorkOp::ObservePullRequest { number: 7 }));
    let observation = PullRequestObservation {
        number: 7,
        state: PrState::Open,
        draft: false,
        base_ref: "main".into(),
        base_repo_full_name: "acme/demo".into(),
        head_repo_full_name: "acme/demo".into(),
        head_sha: head_sha.clone(),
        base_sha: base_sha.clone(),
        labels: BTreeSet::from(["queue".to_owned()]),
        head_actor: HeadActor::External,
        seq: work.seq,
    };
    queue
        .apply_work(
            1_000,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(observation)),
        )
        .unwrap();
    let (work, command) = next_command(&mut queue, 1_000);
    assert!(matches!(
        &command.action,
        Action::CreateCandidate { base_sha: base, head_sha: head, branch, .. }
            if base == &base_sha && head == &head_sha && branch == "mergespan/queue/7"
    ));

    let api = WorkflowApi::default();
    let requests = api.requests.clone();
    let session = QueueSession::new(
        GitHubApi::new(api, NoSign),
        Repo::new("acme", "demo").unwrap(),
        9,
        config,
    )
    .unwrap();
    let auth = Auth::installation_token("test-only");
    let mut context = SessionContext::default();
    session.record_intent(&command, &mut context).unwrap();
    let execution = poll_ready(session.execute(&auth, &command, work.seq, &mut context)).unwrap();
    let ApiExecution::Settle(outcome) = execution else {
        panic!("unexpected execution: {execution:?}");
    };
    let CommandOutcome::WorkflowPermissionRefused { branch, evidence } = &outcome else {
        panic!("unexpected outcome: {outcome:?}");
    };
    assert_eq!(branch.as_deref(), Some("mergespan/queue/7"));
    assert_eq!(evidence.refused_path, ".github/workflows/verify.yml");
    assert_eq!(evidence.behind_by, Some(2));
    assert_eq!(evidence.overlap, WorkflowOverlap::Confirmed);
    assert_eq!(
        evidence.overlapping_workflows,
        [".github/workflows/verify.yml"]
    );

    queue.apply_work(1_000, work.key, settle(outcome)).unwrap();

    let mut cleanup = None;
    let mut removed_label = None;
    let mut check_summary = None;
    let mut comment_body = None;
    for entry in queue.state().outbox.values() {
        match &entry.command.action {
            Action::CleanupCandidate { branch, .. } => cleanup = Some(branch.clone()),
            Action::RemoveLabel { label } => removed_label = Some(label.clone()),
            Action::PublishCheckRun {
                summary,
                state: CheckState::Failure,
                ..
            } => check_summary = Some(summary.clone()),
            Action::Comment { body, .. } => comment_body = Some(body.clone()),
            Action::MergePullRequest { .. } => panic!("a refused candidate must not merge"),
            Action::AddLabel { .. } | Action::AddLabels { .. } => {
                panic!("a refused candidate must not be requeued")
            }
            _ => {}
        }
    }
    assert_eq!(cleanup.as_deref(), Some("mergespan/queue/7"));
    assert_eq!(removed_label.as_deref(), Some("queue"));
    let check_summary = check_summary.expect("failure check summary");
    let comment_body = comment_body.expect("pull request comment");
    // The check summary carries the exact transition detail. The status
    // comment renders the same evidence through the escaped status surface,
    // so it must still name the cause and remediation without the raw fence.
    let surface = &check_summary;
    assert!(surface.contains("Workflow permission refusal:"));
    assert!(surface.contains(".github/workflows/verify.yml"));
    assert!(surface.contains("2 commits behind the `main` base"));
    assert!(surface.contains("confirmed overlaps"));
    assert!(surface.contains("```sh\ngit fetch origin && git merge 'origin/main'\n```"));
    assert!(surface.contains("Synchronizing the branch is a workaround"));
    assert!(surface.contains("approved Workflows write access and has accepted it"));
    for surface in [&check_summary, &comment_body] {
        assert!(surface.contains("Workflow permission refusal:"));
        assert!(surface.contains(".github/workflows/verify.yml"));
        assert!(surface.contains("confirmed overlaps"));
        assert!(surface.contains("Synchronizing the branch is a workaround"));
        assert!(surface.contains("approved Workflows write access and has accepted it"));
        assert!(!surface.contains("No need to grant"));
        assert!(!surface.contains("Repository rule violations found"));
        assert!(!surface.contains("GitHub response:"));
        assert!(!surface.contains("conflicts with the base branch"));
    }

    let events = queue.take_events();
    let dequeued = events
        .iter()
        .find(|event| event.kind == EventKind::Dequeued)
        .expect("dequeue event");
    match &dequeued.detail {
        EventDetail::Dequeued {
            reason, message, ..
        } => {
            assert_eq!(*reason, DequeueReason::WorkflowPermission);
            let message = message.as_deref().expect("dequeue message");
            assert!(message.contains(".github/workflows/verify.yml"));
            assert!(message.contains("2 commits behind"));
            assert!(message.contains("Synchronizing the branch is a workaround"));
            assert!(!message.contains("GitHub response:"));
        }
        other => panic!("unexpected dequeue detail: {other:?}"),
    }

    let requests = requests.borrow();
    let compare = requests
        .iter()
        .find(|request| {
            request.method == Method::Get
                && request.url.contains("/compare/")
                && request.url.ends_with(&format!("{base_sha}...{head_sha}"))
        })
        .expect("head compare request");
    assert!(
        compare.observe_only,
        "diagnostic compare must be observe-only"
    );
    assert!(
        compare.timeout_ms.is_some_and(|timeout| timeout <= 3_000),
        "diagnostic compare must carry the short whole-read deadline"
    );
}

#[test]
fn full_ci_workflow_permission_budgeted_429_keeps_cleanup_check_and_comment_unblocked() {
    use std::cell::RefCell;
    use std::future::Future;
    use std::task::{Context as TaskContext, Poll, Waker};

    use crate::orchestration::{Budget, Budgeted};
    use crate::queue_api::{CommandExecution as ApiExecution, QueueSession, SessionContext};
    use mergespan_core::Config;
    use mergespan_github::api::{
        GitHubApi, Method, Transport, TransportRequest, TransportResponse,
    };
    use mergespan_github::auth::{Auth, Signer};
    use mergespan_github::error::{SignerError, TransportError};
    use mergespan_github::model::Repo;

    struct NoSign;
    impl Signer for NoSign {
        async fn sign_rs256(&self, _: &[u8]) -> Result<Vec<u8>, SignerError> {
            Ok(vec![0x5a; 256])
        }
    }

    #[derive(Clone, Default)]
    struct RateLimitedCompare {
        requests: RequestLog,
    }

    type RequestLog = std::rc::Rc<RefCell<Vec<(Method, String, bool, Option<u64>)>>>;

    impl Transport for RateLimitedCompare {
        async fn send(
            &self,
            request: TransportRequest,
        ) -> Result<TransportResponse, TransportError> {
            let url = request.url.split('?').next().unwrap().to_owned();
            self.requests.borrow_mut().push((
                request.method,
                url.clone(),
                request.observe_only,
                request.timeout_ms,
            ));
            if url.contains("/compare/") {
                return Ok(TransportResponse {
                    status: 429,
                    body: br#"{"message":"rate limited"}"#.to_vec(),
                    headers: vec![
                        ("retry-after".into(), "1".into()),
                        ("x-ratelimit-remaining".into(), "0".into()),
                    ],
                });
            }
            let a = "a".repeat(40);
            let b = "b".repeat(40);
            let (status, body) = if url.ends_with("/pulls/7") {
                (
                    200,
                    serde_json::json!({
                        "number": 7, "state": "open", "draft": false, "merged": false,
                        "labels": [{"name": "queue"}],
                        "head": {"sha": b, "ref": "topic",
                                 "repo": {"id": 1, "full_name": "acme/demo"}},
                        "base": {"sha": a, "ref": "main",
                                 "repo": {"id": 1, "full_name": "acme/demo"}}
                    }),
                )
            } else if url.ends_with("/contents/.github/mergespan.toml") {
                (
                    200,
                    serde_json::json!({
                        "type": "file", "encoding": "base64",
                        "content": "cmVxdWlyZWRfY2hlY2tzID0gWydidWlsZCddCnNhbWVfcmVwb19vbmx5ID0gdHJ1ZQo=",
                        "sha": "f".repeat(40), "path": ".github/mergespan.toml", "size": 51
                    }),
                )
            } else if url.ends_with("/branches/main") {
                (
                    200,
                    serde_json::json!({"name": "main", "commit": {"sha": a}}),
                )
            } else if url.ends_with("/branches/mergespan%2Fqueue%2F7") {
                (404, serde_json::json!({"message": "Not Found"}))
            } else if request.method == Method::Post && url.ends_with("/git/refs") {
                (
                    201,
                    serde_json::json!({
                        "ref": "refs/heads/mergespan/queue/7",
                        "object": {"sha": a}
                    }),
                )
            } else if request.method == Method::Post && url.ends_with("/merges") {
                (
                    409,
                    serde_json::json!({
                        "message": "Repository rule violations found refusing to allow a GitHub \
                                    App to create or update workflow \
                                    .github/workflows/verify.yml without workflows permission"
                    }),
                )
            } else {
                panic!("unexpected request {url}");
            };
            Ok(TransportResponse {
                status,
                body: serde_json::to_vec(&body).unwrap(),
                headers: vec![],
            })
        }
    }

    fn poll_ready<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut TaskContext::from_waker(Waker::noop()))
        {
            Poll::Ready(result) => result,
            Poll::Pending => panic!("test transport yielded"),
        }
    }

    let base_sha = "a".repeat(40);
    let head_sha = "b".repeat(40);
    let mut queue = Coordinator::new(
        "acme/demo",
        Config::from_toml(
            "required_checks = ['build']\nsame_repo_only = true\nci_mode = 'queue_only'",
        )
        .unwrap(),
        Some("cfg".into()),
    );
    queue.state.next_reconcile_at_ms = 9_000_000;
    queue.on_webhook_hint(1_000, WebhookHint::PullRequest { number: 7 });
    let work = next_work(&mut queue, 1_000);
    queue
        .apply_work(
            1_000,
            work.key,
            WorkResult::PullRequest(PullRequestFetch::Found(PullRequestObservation {
                number: 7,
                state: PrState::Open,
                draft: false,
                base_ref: "main".into(),
                base_repo_full_name: "acme/demo".into(),
                head_repo_full_name: "acme/demo".into(),
                head_sha: head_sha.clone(),
                base_sha: base_sha.clone(),
                labels: BTreeSet::from(["queue".to_owned()]),
                head_actor: HeadActor::External,
                seq: work.seq,
            })),
        )
        .unwrap();
    let (work, command) = next_command(&mut queue, 1_000);

    let api = RateLimitedCompare::default();
    let requests = api.requests.clone();
    let budget = std::rc::Rc::new(Budget::default());
    let session = QueueSession::new(
        GitHubApi::new(Budgeted::new(budget.clone(), api), NoSign),
        Repo::new("acme", "demo").unwrap(),
        9,
        Config::from_toml("required_checks = ['build']\nsame_repo_only = true").unwrap(),
    )
    .unwrap();
    let auth = Auth::installation_token("test-only");
    let mut context = SessionContext::default();
    session.record_intent(&command, &mut context).unwrap();
    let execution = poll_ready(session.execute(&auth, &command, work.seq, &mut context)).unwrap();
    let ApiExecution::Settle(outcome) = execution else {
        panic!("unexpected execution: {execution:?}");
    };
    let CommandOutcome::WorkflowPermissionRefused { evidence, .. } = &outcome else {
        panic!("unexpected outcome: {outcome:?}");
    };
    assert_eq!(evidence.behind_by, None);
    assert_eq!(evidence.overlap, WorkflowOverlap::Unknown);
    assert_eq!(
        budget.retry_at(),
        0,
        "an observe-only compare must not defer the slice after a 429"
    );
    assert!(!budget.exhausted());
    let requests = requests.borrow();
    assert_eq!(
        requests
            .iter()
            .filter(|(_, url, _, _)| url.contains("/compare/"))
            .count(),
        1,
        "the first rate-limited advisory read ends the whole comparison"
    );
    assert!(requests
        .iter()
        .filter(|(_, url, _, _)| url.contains("/compare/"))
        .all(|(_, _, observe_only, timeout_ms)| {
            *observe_only && timeout_ms.is_some_and(|timeout| timeout <= 3_000)
        }));

    queue.apply_work(1_000, work.key, settle(outcome)).unwrap();

    let mut cleanup = false;
    let mut removed_label = false;
    let mut failure_check = false;
    let mut comment = false;
    for entry in queue.state().outbox.values() {
        match &entry.command.action {
            Action::CleanupCandidate { .. } => cleanup = true,
            Action::RemoveLabel { .. } => removed_label = true,
            Action::PublishCheckRun {
                state: CheckState::Failure,
                ..
            } => failure_check = true,
            Action::Comment { .. } => comment = true,
            Action::AddLabel { .. } | Action::AddLabels { .. } => {
                panic!("a refused candidate must not be requeued")
            }
            _ => {}
        }
    }
    assert!(cleanup, "ref cleanup must not wait for the advisory read");
    assert!(removed_label, "label removal must not wait");
    assert!(failure_check, "failure check must not wait");
    assert!(comment, "refusal comment must not wait");
}

// ---------------------------------------------------------------------------
// I5: urgent waits behind the active candidate, before and after handoff
// ---------------------------------------------------------------------------
fn enqueue_urgent(queue: &mut Coordinator, now: u64, number: PrNumber) {
    queue.on_webhook_hint(now, WebhookHint::PullRequest { number });
    let mut observation = pr_obs(number, "head-urgent", "base1", queue.state().next_seq + 1);
    observation.labels.insert("urgent".into());
    queue
        .apply_work(
            now,
            WorkKey::Hint(number),
            WorkResult::PullRequest(PullRequestFetch::Found(observation)),
        )
        .unwrap();
}

#[test]
fn full_ci_i5_urgent_waits_behind_the_active_candidate_before_and_after_handoff() {
    // Before the handoff checkpoint: urgent queues behind the preparing
    // candidate. The active merge command and old green authorization remain
    // intact, and the original candidate still hands off and merges.
    let mut queue = coordinator();
    let (work, merge) = create_and_reach_merge(&mut queue, 200);
    record_merge_intent(&mut queue, &merge);
    queue
        .session_mut()
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .gate_may_be_green = true;
    let generation = queue.state().core.active.as_ref().unwrap().generation;
    enqueue_urgent(&mut queue, 201, 2);
    let events = queue.take_events();
    assert!(
        events
            .iter()
            .all(|event| event.kind != EventKind::Interrupted),
        "urgent cannot interrupt a preparing merge: {events:?}"
    );
    let active = queue
        .state()
        .core
        .active
        .as_ref()
        .expect("active candidate");
    assert_eq!(active.pr, 1);
    assert_eq!(active.generation, generation);
    assert!(matches!(
        active.phase,
        mergespan_core::CandidatePhase::PreparingMerge { command_id } if command_id == merge.id
    ));
    assert_eq!(queue.state().core.queue, vec![2]);
    assert!(
        queue.state().outbox.values().any(|entry| {
            entry.command.id == merge.id
                && matches!(entry.command.action, Action::MergePullRequest { .. })
        }),
        "urgent must not prune the preparing merge command"
    );

    let context = queue.session().clone();
    let pending = BTreeSet::new();
    assert!(
        queue.checkpoint_squash(
            merge.id,
            work.seq,
            SquashCheckpoint::Handoff,
            &pending,
            &context
        ),
        "the original preparing candidate must still hand off"
    );
    assert!(matches!(
        queue.state().core.active.as_ref().unwrap().phase,
        mergespan_core::CandidatePhase::Merging { command_id } if command_id == merge.id
    ));
    let Action::MergePullRequest {
        base_sha,
        candidate_tree_sha,
        ..
    } = &merge.action
    else {
        unreachable!()
    };
    queue
        .apply_work(
            202,
            work.key,
            settle(CommandOutcome::PullRequestMerged {
                merge_sha: "merge1".into(),
                parent_sha: base_sha.clone(),
                tree_sha: candidate_tree_sha.clone(),
            }),
        )
        .unwrap();
    assert_eq!(queue.state().core.pull_requests[&1].state, PrState::Merged);
    assert!(queue.state().core.active.is_none());
    assert_eq!(queue.state().core.queue, vec![2]);

    // After the handoff checkpoint: urgent waits; it never interrupts the
    // issued squash and never produces a second merge command.
    let mut queue = coordinator();
    let (work, merge) = create_and_reach_merge(&mut queue, 300);
    record_merge_intent(&mut queue, &merge);
    assert!(queue.mark_squash_sent(merge.id));
    assert!(matches!(
        queue.state().core.active.as_ref().unwrap().phase,
        mergespan_core::CandidatePhase::Merging { command_id } if command_id == merge.id
    ));
    enqueue_urgent(&mut queue, 301, 2);
    let events = queue.take_events();
    assert!(
        events
            .iter()
            .all(|event| event.kind != EventKind::Interrupted),
        "a handoff cannot be interrupted: {events:?}"
    );
    assert_eq!(active_pr(&queue), Some(1));
    assert_eq!(queue.state().core.queue, vec![2]);

    let Action::MergePullRequest {
        base_sha,
        candidate_tree_sha,
        ..
    } = &merge.action
    else {
        unreachable!()
    };
    queue
        .apply_work(
            302,
            work.key,
            settle(CommandOutcome::PullRequestMerged {
                merge_sha: "merge1".into(),
                parent_sha: base_sha.clone(),
                tree_sha: candidate_tree_sha.clone(),
            }),
        )
        .unwrap();
    assert_eq!(queue.state().core.pull_requests[&1].state, PrState::Merged);
    assert!(queue.state().core.active.is_none());
    assert_eq!(queue.state().core.queue, vec![2]);
}

#[test]
fn full_ci_i5_urgent_keeps_the_preparing_merge_but_a_new_push_vetoes_it() {
    let mut queue = coordinator();
    let (work, merge) = create_and_reach_merge(&mut queue, 200);
    record_merge_intent(&mut queue, &merge);
    queue
        .session_mut()
        .merges
        .get_mut(&merge.id)
        .unwrap()
        .gate_may_be_green = true;

    // An urgent pull request queues behind the preparing candidate. It does
    // not requeue it or remove the merge command, so the old green
    // authorization remains usable.
    enqueue_urgent(&mut queue, 201, 2);
    let events = queue.take_events();
    assert!(
        events
            .iter()
            .all(|event| event.kind != EventKind::Interrupted),
        "urgent cannot interrupt a preparing merge: {events:?}"
    );
    assert_eq!(active_pr(&queue), Some(1));
    assert!(matches!(
        queue.state().core.active.as_ref().unwrap().phase,
        mergespan_core::CandidatePhase::PreparingMerge { command_id } if command_id == merge.id
    ));
    assert_eq!(queue.state().core.queue, vec![2]);
    assert!(queue.state().outbox.values().any(|entry| {
        entry.command.id == merge.id
            && matches!(entry.command.action, Action::MergePullRequest { .. })
    }));
    let context = queue.session().clone();
    let pending = BTreeSet::new();

    // A new push while the active PR is preparing dequeues it. The queued
    // candidate is cancelled, the old merge never runs, and the old green
    // checkpoint can no longer be reused.
    queue.on_webhook_hint(202, WebhookHint::PullRequest { number: 1 });
    queue
        .apply_work(
            202,
            WorkKey::Hint(1),
            WorkResult::PullRequest(PullRequestFetch::Found(pr_obs(
                1,
                "head-pushed",
                "base1",
                queue.state().next_seq + 1,
            ))),
        )
        .unwrap();
    let events = queue.take_events();
    assert_eq!(dequeue_reason(&events), Some(DequeueReason::ExternalPush));
    assert!(queue.state().core.queue.iter().all(|pr| *pr != 1));
    assert!(queue
        .state()
        .outbox
        .values()
        .all(|entry| !matches!(entry.command.action, Action::MergePullRequest { .. })));
    assert!(!queue.checkpoint_squash(
        merge.id,
        work.seq,
        SquashCheckpoint::Handoff,
        &pending,
        &context
    ));
    assert!(
        events.iter().any(|event| matches!(
            event.detail,
            EventDetail::Dequeued {
                reason: DequeueReason::ExternalPush,
                ..
            }
        )),
        "external push reason must be explicit: {events:?}"
    );
    assert!(
        queue.state().outbox.values().any(|entry| matches!(
            entry.command.action,
            Action::RemoveLabel { .. } | Action::Comment { .. }
        )),
        "the dequeue must leave user-visible label/comment actions"
    );
}

// ---------------------------------------------------------------------------
// I3: a quiet, healthy queue converges without a safety pause
// ---------------------------------------------------------------------------

#[test]
fn full_ci_i3_stopped_inputs_keep_running_checks_and_reconcile() {
    let mut coordinator = coordinator();
    coordinator.state.next_reconcile_at_ms = 0;
    let mut rng = Rng::new(0xC0FF_EE00);
    let case = Case {
        prs: vec![1, 2],
        mode: Mode::Happy,
    };
    let mut world = World::new(&case, &mut rng);
    let mut fired = Fired::new();
    let mut stats = Stats::default();
    let mut now = 1_000u64;

    for _ in 0..200 {
        let Some(work) = coordinator.on_alarm(now) else {
            now = coordinator
                .next_alarm_at_ms(now)
                .unwrap_or(now + 1_000)
                .max(now + 1);
            continue;
        };
        answer(
            &mut coordinator,
            &mut world,
            &case,
            &mut fired,
            &mut rng,
            now,
            work,
            &mut stats,
        )
        .unwrap();
        if coordinator.state().core.active.is_none() && coordinator.state().core.queue.is_empty() {
            break;
        }
        now = now.saturating_add(1_000);
    }

    // Stop every external input and let the remaining checks, cleanups and
    // reconciliation finish. No safety pause is allowed.
    coordinator.on_webhook_hint(now, WebhookHint::Reconcile);
    drain(
        &mut coordinator,
        &mut world,
        &case,
        &mut rng,
        &mut now,
        &mut stats,
    )
    .unwrap();
    assert!(coordinator.state().core.paused.is_none());
    assert!(coordinator.state().core.active.is_none());
    assert!(coordinator.state().core.queue.is_empty());
    assert_eq!(
        coordinator.state().last_reconcile_result.as_deref(),
        Some("ok")
    );
    assert!(stats.check_reads >= 2, "checks kept being polled");
    assert!(stats.reconciles >= 1, "reconciliation ran");
    assert!(
        coordinator
            .state()
            .outbox
            .values()
            .all(|entry| !matches!(entry.command.action, Action::MergePullRequest { .. })),
        "no merge remains to surprise the operator"
    );
}
