//! Pure queue reducer. `reduce(state, event)` is the entire behaviour of
//! MergeSpan v0.1: no clock, no network, no async runtime.

use crate::command::CheckFailureNotice;
use crate::command::{
    Action, CheckState, Command, CommandOutcome, CommandSettlement, FailureKind,
    WorkflowPermissionEvidence,
};
use crate::config::CiMode;
use crate::event::Event;
use crate::events::{
    DequeueReason, EventDetail, EventKind, EventShas, MergeExpectation, ObservationActor,
    QueueEvent, RebuildReason, is_self_echo,
};
use crate::model::{
    CHECK_NAME, CheckObservation, CheckSource, CheckStatus, ChecksObservation, CommandId,
    MergeReadinessObservation, PrNumber, PrState, PullRequestObservation, Sha, candidate_branch,
    is_candidate_branch,
};
use crate::state::{
    ActiveCandidate, CandidatePhase, CleanupRef, ManualHold, PublishedCheck, QueuePause,
    QueuedPullRequest, State, TrackedPullRequest,
};
use crate::status::{RemovalEvidence, StatusReason, StatusState};

/// Why an active candidate is being returned to the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequeueCause {
    /// An urgent pull request arrived while this candidate was active.
    Preempted { by_pr: PrNumber },
    /// The base branch head moved away from the candidate's base.
    BaseMoved,
    /// MergeSpan itself pushed a new pull request head.
    HeadMoved,
    /// The final freshness read no longer matched the candidate.
    ReadinessChanged,
    /// A command reported that its evidence was stale.
    Stale,
}

pub const SQUASH_REFUSAL_PREFIX: &str = "squash refused:";

/// New state plus every durable command the runtime must enqueue. Persist both
/// in the same transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    pub state: State,
    pub commands: Vec<Command>,
    /// Append-only history produced by this transition. Persist it in the
    /// same transaction as the state.
    pub events: Vec<QueueEvent>,
}

/// Apply one event. This function is pure and deterministic.
pub fn reduce(state: State, event: Event) -> Transition {
    Reducer::new(state).run(event)
}

struct Reducer {
    state: State,
    commands: Vec<Command>,
    events: Vec<QueueEvent>,
}

impl Reducer {
    fn new(state: State) -> Self {
        Self {
            state,
            commands: Vec::new(),
            events: Vec::new(),
        }
    }

    fn run(mut self, event: Event) -> Transition {
        self.apply(event);
        self.pump();
        self.refresh_waiting_statuses();
        Transition {
            state: self.state,
            commands: self.commands,
            events: self.events,
        }
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::PullRequestObserved(observation) => {
                self.on_pull_request_observed(observation, None);
            }
            Event::PullRequestObservedFrom(observation, actor) => {
                self.on_pull_request_observed(observation, Some(actor));
            }
            Event::ChecksObserved(observation) => self.on_checks_observed(observation),
            Event::MergeReadinessObserved(observation) => {
                self.on_merge_readiness_observed(observation);
            }
            Event::CommandSettled(settlement) => self.on_command_settled(settlement),
            Event::Timer { now_ms } => self.on_timer(now_ms),
            Event::ResumeQueue => self.state.paused = None,
            Event::ManualPause(control) => {
                if let Some(hold) = ManualHold::new(&control.reason, &control.actor, control.at_ms)
                {
                    self.state.manual_pause = Some(hold);
                    self.manual_event(EventKind::ManualPaused, &control);
                }
            }
            Event::ManualResume(control) => {
                if self.state.manual_pause.take().is_some() {
                    self.manual_event(EventKind::ManualResumed, &control);
                    self.renew_held_verified_deadline(control.at_ms);
                }
            }
            Event::Freeze(control) => {
                if let Some(hold) = ManualHold::new(&control.reason, &control.actor, control.at_ms)
                {
                    self.state.freeze = Some(hold);
                    self.manual_event(EventKind::Frozen, &control);
                }
            }
            Event::Unfreeze(control) => {
                if self.state.freeze.take().is_some() {
                    self.manual_event(EventKind::Unfrozen, &control);
                    self.renew_held_verified_deadline(control.at_ms);
                }
            }
        }
    }

    fn manual_event(&mut self, kind: EventKind, control: &crate::event::ManualControl) {
        self.events.push(QueueEvent::panel(
            kind,
            None,
            None,
            control.actor.clone(),
            control.request_id.clone().unwrap_or_default(),
            EventDetail::ManualControl {
                reason: control
                    .reason
                    .trim()
                    .chars()
                    .take(crate::state::MAX_MANUAL_REASON_CHARS)
                    .collect(),
                at_ms: control.at_ms,
            },
        ));
        self.refresh_hold_statuses();
    }

    fn refresh_hold_statuses(&mut self) {
        let active = self.state.active.as_ref().and_then(|active| {
            let record = self.state.pull_requests.get(&active.pr)?;
            let check = record.last_check.clone()?;
            Some((active.pr, active.generation, record.head_sha.clone(), check))
        });
        if let Some((pr, generation, head_sha, check)) = active {
            self.publish_check(
                pr,
                generation,
                &head_sha,
                check.state,
                check.summary,
                check.details_url,
            );
        }
    }

    fn actor_login(actor: &Option<ObservationActor>) -> Option<String> {
        actor.as_ref().and_then(|actor| actor.login.clone())
    }

    fn label_event(
        &mut self,
        kind: EventKind,
        pr: PrNumber,
        generation: Option<u64>,
        actor: &Option<ObservationActor>,
        shas: EventShas,
        detail: EventDetail,
    ) {
        if is_self_echo(actor.as_ref()) {
            return;
        }
        self.events.push(QueueEvent::label(
            kind,
            pr,
            generation,
            Self::actor_login(actor),
            shas,
            detail,
        ));
    }

    fn emit(&mut self, pr: PrNumber, generation: u64, action: Action) -> CommandId {
        let command = self.state.make_command(pr, generation, action);
        let id = command.id;
        self.commands.push(command);
        id
    }

    fn publish_check(
        &mut self,
        pr: PrNumber,
        generation: u64,
        head_sha: &str,
        state: CheckState,
        summary: String,
        details_url: Option<String>,
    ) {
        self.publish_check_retiring(pr, generation, head_sha, state, summary, details_url, None);
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_check_retiring(
        &mut self,
        pr: PrNumber,
        generation: u64,
        head_sha: &str,
        state: CheckState,
        summary: String,
        details_url: Option<String>,
        retire_head_sha: Option<&str>,
    ) {
        let Some(record) = self.state.pull_requests.get(&pr) else {
            return;
        };
        let hold = self.state.hold_summary();
        let view = PublishedCheck {
            generation,
            head_sha: head_sha.to_owned(),
            state: state.clone(),
            summary: summary.clone(),
            details_url: details_url.clone(),
            hold: hold.clone(),
        };
        if record.last_check.as_ref() == Some(&view) {
            return;
        }
        // Persist the transition before rendering so the snapshot sees it.
        // Validating snapshots derive their saved refusal text from
        // `last_check`; rendering first would drop the refusal the queue just
        // published.
        if let Some(record) = self.state.pull_requests.get_mut(&pr) {
            record.last_check = Some(view);
        }
        // When the PR's visible snapshot describes this exact check state,
        // its rendering is the single source for the check and status output.
        // The transition's exact summary is appended when the escaped,
        // compact status surface would otherwise lose actionable detail
        // (workflow-permission remediation, reuse wording). Transitions
        // without a matching snapshot keep their own text.
        let rendered = self
            .state
            .status_snapshot(pr, 0)
            .filter(|snapshot| check_state_matches_snapshot(&state, snapshot.state));
        let title = rendered.as_ref().map(|snapshot| snapshot.title());
        let published = match hold {
            Some(hold) => format!("{summary} · {hold}"),
            None => summary,
        };
        let summary = rendered
            .map(|snapshot| {
                let body = snapshot.summary();
                if body.contains(&published) {
                    body
                } else {
                    format!("{body}\n\n{published}")
                }
            })
            .unwrap_or(published);
        let command = self.state.make_command(
            pr,
            generation,
            Action::PublishCheckRun {
                name: CHECK_NAME.into(),
                head_sha: head_sha.to_owned(),
                state,
                title,
                summary,
                details_url,
                retire_head_sha: retire_head_sha.map(str::to_owned),
            },
        );
        self.commands.push(command);
    }

    fn refresh_waiting_statuses(&mut self) {
        let queue = self.state.queue.clone();
        for (index, pr) in queue.iter().enumerate() {
            let Some(record) = self.state.pull_requests.get(pr) else {
                continue;
            };
            let generation = record.generation;
            let head_sha = record.head_sha.clone();
            let urgent = record.queue.is_some_and(|entry| entry.urgent);
            let position = index + 1;
            let summary = if urgent {
                format!("Queued at position {position} (urgent)")
            } else {
                format!("Queued at position {position}")
            };
            self.publish_check(
                *pr,
                generation,
                &head_sha,
                CheckState::queued(position),
                summary,
                None,
            );
        }
    }

    fn on_pull_request_observed(
        &mut self,
        observation: PullRequestObservation,
        actor: Option<ObservationActor>,
    ) {
        if self.state.active.as_ref().is_some_and(|active| {
            active.pr == observation.number
                && matches!(active.phase, CandidatePhase::Merging { .. })
        }) {
            return;
        }
        let Some(previous) = self.state.pull_requests.get(&observation.number).cloned() else {
            if observation.state != PrState::Open
                || !observation.has_label(&self.state.config.queue_label)
                || self
                    .state
                    .pruned_observations_through
                    .is_some_and(|seq| observation.seq <= seq)
            {
                return;
            }
            self.state.pull_requests.insert(
                observation.number,
                TrackedPullRequest {
                    number: observation.number,
                    state: observation.state,
                    draft: observation.draft,
                    base_ref: observation.base_ref.clone(),
                    base_repo_full_name: observation.base_repo_full_name.clone(),
                    head_repo_full_name: observation.head_repo_full_name.clone(),
                    head_sha: observation.head_sha.clone(),
                    base_sha: observation.base_sha.clone(),
                    labels: observation.labels.clone(),
                    last_seq: observation.seq,
                    generation: 0,
                    queue: None,
                    unlabel_pending: None,
                    last_check: None,
                },
            );
            self.consider_enqueue(observation.number, &actor);
            return;
        };

        // Duplicate or out-of-order snapshots are hints only: ignore them.
        if observation.seq <= previous.last_seq || previous.state == PrState::Merged {
            return;
        }

        let head_changed = observation.head_sha != previous.head_sha;
        let was_active = self
            .state
            .active
            .as_ref()
            .is_some_and(|active| active.pr == observation.number);
        let was_queued = previous.queue.is_some();

        self.update_record_from_observation(&observation);

        // A merge observed through a pull request read is terminal. Record it
        // before the ineligible/dequeue paths so their stale removal evidence
        // cannot overwrite the merged status. The decision paths below still
        // run unchanged; this only supplies the status.
        if observation.state == PrState::Merged
            && !self
                .state
                .status_evidence
                .get(&observation.number)
                .is_some_and(|evidence| evidence.merge_confirmed)
            && (was_queued
                || was_active
                || self.state.status_evidence.contains_key(&observation.number))
        {
            self.record_observed_merge(observation.number);
        }

        if head_changed && (was_queued || was_active) {
            if observation.head_actor.is_external() {
                self.external_push_dequeue(
                    observation.number,
                    &previous.head_sha,
                    &observation.head_sha,
                );
                return;
            }
            if was_active {
                // MergeSpan itself moved the head; the candidate is stale but
                // this is not a user push. Rebuild rather than dequeue.
                self.requeue_active(RequeueCause::HeadMoved);
                return;
            }
        }

        let Some(record) = self.state.pull_requests.get(&observation.number).cloned() else {
            return;
        };
        let active_here = self
            .state
            .active
            .as_ref()
            .is_some_and(|active| active.pr == observation.number);

        if active_here {
            if !record.is_eligible(&self.state.config) {
                self.invalidate_active_ineligible(actor.as_ref());
            } else if self.state.active.as_ref().is_some_and(|active| {
                !observation.base_sha.is_empty()
                    && active
                        .base_sha
                        .as_deref()
                        .is_some_and(|base| base != observation.base_sha)
            }) {
                self.requeue_active(RequeueCause::BaseMoved);
            }
            return;
        }

        if record.queue.is_some() {
            if !record.is_eligible(&self.state.config) {
                self.dequeue_waiting_ineligible(observation.number, actor.as_ref());
                return;
            }
            let urgent_now = observation.has_label(&self.state.config.urgent_label);
            let was_urgent = record.queue.is_some_and(|entry| entry.urgent);
            if urgent_now && !was_urgent {
                self.set_queued_urgent(observation.number, true);
                self.promote_urgent(observation.number, &actor);
            } else if !urgent_now && was_urgent {
                self.set_queued_urgent(observation.number, false);
            }
            return;
        }

        self.consider_enqueue(observation.number, &actor);
    }

    fn update_record_from_observation(&mut self, observation: &PullRequestObservation) {
        if let Some(record) = self.state.pull_requests.get_mut(&observation.number) {
            record.state = observation.state;
            record.draft = observation.draft;
            record.base_ref = observation.base_ref.clone();
            record.base_repo_full_name = observation.base_repo_full_name.clone();
            record.head_repo_full_name = observation.head_repo_full_name.clone();
            record.head_sha = observation.head_sha.clone();
            record.base_sha = observation.base_sha.clone();
            record.labels = observation.labels.clone();
            record.last_seq = observation.seq;
        }
    }

    fn consider_enqueue(&mut self, pr: PrNumber, actor: &Option<ObservationActor>) {
        let Some(record) = self.state.pull_requests.get(&pr) else {
            return;
        };
        if record.queue.is_some() || record.unlabel_pending.is_some() {
            return;
        }
        if !record.is_eligible(&self.state.config) {
            return;
        }

        let urgent = record.has_label(&self.state.config.urgent_label);
        let label = self.state.config.queue_label.clone();
        let head_sha = record.head_sha.clone();
        let generation = self.state.allocate_generation();
        if let Some(record) = self.state.pull_requests.get_mut(&pr) {
            record.generation = generation;
            record.queue = Some(QueuedPullRequest {
                urgent,
                interrupted: false,
                reuse_pr_head_disallowed: false,
            });
        }
        self.clear_status_evidence(pr);
        let position = if urgent {
            self.state.queue.insert(0, pr);
            1
        } else {
            self.state.queue.push(pr);
            self.state.queue.len()
        };
        self.label_event(
            EventKind::Enqueued,
            pr,
            Some(generation),
            actor,
            EventShas {
                b: Some(head_sha),
                ..EventShas::default()
            },
            EventDetail::Enqueued {
                label,
                urgent,
                position,
            },
        );
        if urgent {
            self.maybe_preempt(pr);
        }
    }

    fn set_queued_urgent(&mut self, pr: PrNumber, urgent: bool) {
        if let Some(record) = self.state.pull_requests.get_mut(&pr)
            && let Some(entry) = &mut record.queue
        {
            entry.urgent = urgent;
        }
    }

    fn promote_urgent(&mut self, pr: PrNumber, actor: &Option<ObservationActor>) {
        if let Some(index) = self.state.queue.iter().position(|queued| *queued == pr) {
            self.state.queue.remove(index);
        }
        self.state.queue.insert(0, pr);
        let generation = self
            .state
            .pull_requests
            .get(&pr)
            .map(|record| record.generation);
        let head_sha = self
            .state
            .pull_requests
            .get(&pr)
            .map(|record| record.head_sha.clone());
        self.label_event(
            EventKind::Urgent,
            pr,
            generation,
            actor,
            EventShas {
                b: head_sha,
                ..EventShas::default()
            },
            EventDetail::Urgent { position: 1 },
        );
        self.maybe_preempt(pr);
    }

    fn is_urgent(&self, pr: PrNumber) -> bool {
        self.state
            .pull_requests
            .get(&pr)
            .and_then(|record| record.queue)
            .is_some_and(|entry| entry.urgent)
    }

    fn maybe_preempt(&mut self, urgent_pr: PrNumber) {
        // A fail-closed pause protects the exact active attempt until an
        // operator resumes. A new urgent label must queue behind it instead of
        // emitting a cleanup that would invalidate the paused command.
        if self.state.paused.is_some() {
            return;
        }
        let Some(active) = self.state.active.as_ref() else {
            return;
        };
        if active.pr == urgent_pr {
            return;
        }
        if matches!(active.phase, CandidatePhase::Merging { .. }) {
            return;
        }
        self.requeue_active(RequeueCause::Preempted { by_pr: urgent_pr });
    }

    fn requeue_active(&mut self, cause: RequeueCause) {
        self.requeue_active_with_cleanup(cause, true);
    }

    fn requeue_active_with_cleanup(&mut self, cause: RequeueCause, cleanup: bool) {
        let Some(active) = self.state.active.take() else {
            return;
        };
        if cleanup {
            self.emit_cleanup(&active);
        }
        let urgent = self
            .state
            .pull_requests
            .get(&active.pr)
            .is_some_and(|record| record.has_label(&self.state.config.urgent_label));
        let generation = self.state.allocate_generation();
        let head_sha = active.pr_head_sha.clone();
        if let Some(record) = self.state.pull_requests.get_mut(&active.pr) {
            let carried = record
                .queue
                .is_some_and(|queue| queue.reuse_pr_head_disallowed)
                || active.reuse_pr_head
                || active.reuse_pr_head_disallowed;
            // Once a reused proof has been discarded, every subsequent requeue
            // in this generation keeps the ordinary-only fallback. A base move
            // invalidates the old proof but does not resurrect it: the next
            // action must build a fresh candidate at the new base rather than
            // re-probing the same head against a different ancestor. Only a
            // brand-new enqueue (which allocates a fresh generation) resets
            // the flag.
            let reuse_pr_head_disallowed = carried;
            record.generation = generation;
            record.queue = Some(QueuedPullRequest {
                urgent,
                interrupted: matches!(cause, RequeueCause::Preempted { .. }),
                reuse_pr_head_disallowed,
            });
        } else {
            return;
        }
        let insert_at = self
            .state
            .queue
            .iter()
            .position(|queued| !self.is_urgent(*queued))
            .unwrap_or(self.state.queue.len());
        self.state.queue.insert(insert_at, active.pr);
        let position = insert_at + 1;
        match cause {
            RequeueCause::Preempted { by_pr } => {
                self.events.push(QueueEvent::system(
                    EventKind::Interrupted,
                    Some(active.pr),
                    Some(active.generation),
                    EventShas {
                        b: Some(head_sha),
                        ..EventShas::default()
                    },
                    EventDetail::Interrupted { by_pr, position },
                ));
            }
            RequeueCause::BaseMoved => {
                self.events.push(QueueEvent::system(
                    EventKind::CandidateRebuilt,
                    Some(active.pr),
                    Some(active.generation),
                    EventShas {
                        a: active.base_sha.clone(),
                        b: Some(head_sha.clone()),
                        c: active.candidate_sha.clone(),
                        ..EventShas::default()
                    },
                    EventDetail::CandidateRebuilt {
                        reason: RebuildReason::BaseMoved,
                        retired_generation: active.generation,
                        base_sha: active.base_sha.clone(),
                        head_sha,
                    },
                ));
            }
            RequeueCause::HeadMoved => {
                self.events.push(QueueEvent::system(
                    EventKind::CandidateRebuilt,
                    Some(active.pr),
                    Some(active.generation),
                    EventShas {
                        a: active.base_sha.clone(),
                        b: Some(active.pr_head_sha.clone()),
                        c: active.candidate_sha.clone(),
                        ..EventShas::default()
                    },
                    EventDetail::CandidateRebuilt {
                        reason: RebuildReason::HeadMoved,
                        retired_generation: active.generation,
                        base_sha: active.base_sha.clone(),
                        head_sha,
                    },
                ));
            }
            RequeueCause::ReadinessChanged => {
                self.events.push(QueueEvent::system(
                    EventKind::CandidateRebuilt,
                    Some(active.pr),
                    Some(active.generation),
                    EventShas {
                        a: active.base_sha.clone(),
                        b: Some(head_sha.clone()),
                        c: active.candidate_sha.clone(),
                        ..EventShas::default()
                    },
                    EventDetail::CandidateRebuilt {
                        reason: RebuildReason::ReadinessChanged,
                        retired_generation: active.generation,
                        base_sha: active.base_sha.clone(),
                        head_sha,
                    },
                ));
            }
            RequeueCause::Stale => {
                self.events.push(QueueEvent::system(
                    EventKind::CandidateRebuilt,
                    Some(active.pr),
                    Some(active.generation),
                    EventShas {
                        a: active.base_sha.clone(),
                        b: Some(head_sha.clone()),
                        c: active.candidate_sha.clone(),
                        ..EventShas::default()
                    },
                    EventDetail::CandidateRebuilt {
                        reason: RebuildReason::Stale,
                        retired_generation: active.generation,
                        base_sha: active.base_sha.clone(),
                        head_sha,
                    },
                ));
            }
        }
    }

    fn emit_cleanup(&mut self, active: &ActiveCandidate) {
        // A reused pull request head, or a proof still in progress, has no
        // candidate ref. Every abandonment or completion path must leave the
        // PR ref alone while retiring only this generation's local intents.
        let reuse_pr_head =
            active.reuse_pr_head || matches!(active.phase, CandidatePhase::ProvingReuse { .. });
        let id = self.emit(
            active.pr,
            active.generation,
            Action::CleanupCandidate {
                branch: active.branch.clone(),
                candidate_sha: if reuse_pr_head {
                    None
                } else {
                    active.candidate_sha.clone()
                },
                reuse_pr_head,
            },
        );
        self.state.pending_cleanup.insert(
            id,
            CleanupRef {
                pr: active.pr,
                generation: active.generation,
            },
        );
    }

    fn end_active_with_cleanup(&mut self) -> Option<ActiveCandidate> {
        let active = self.state.active.take()?;
        self.emit_cleanup(&active);
        Some(active)
    }

    fn remove_from_queue(&mut self, pr: PrNumber) {
        if let Some(index) = self.state.queue.iter().position(|queued| *queued == pr) {
            self.state.queue.remove(index);
        }
        if let Some(record) = self.state.pull_requests.get_mut(&pr) {
            record.queue = None;
        }
    }

    /// A fresh entry starts a new status episode; nothing from a previous
    /// removal or merge may leak into the new queued/validating snapshot.
    fn clear_status_evidence(&mut self, pr: PrNumber) {
        if let Some(evidence) = self.state.status_evidence.get_mut(&pr) {
            evidence.removal = None;
            evidence.merge_confirmed = false;
            evidence.merge_verified = false;
            evidence.merge_sha = None;
            evidence.candidate_sha = None;
        }
    }

    fn record_removal(&mut self, pr: PrNumber, removal: RemovalEvidence) {
        // An external merge is terminal. The existing ineligible/external-push
        // paths still run unchanged, but their stale removal evidence must not
        // override the terminal merged snapshot.
        if self
            .state
            .pull_requests
            .get(&pr)
            .is_some_and(|record| record.state == PrState::Merged)
        {
            self.record_observed_merge(pr);
            return;
        }
        let evidence = self.state.status_evidence.entry(pr).or_default();
        evidence.removal = Some(removal);
        evidence.merge_confirmed = false;
        evidence.merge_verified = false;
        evidence.merge_sha = None;
    }

    /// Record a merge observed through a pull request read. It is terminal but
    /// not verified by MergeSpan; a known merge commit may be attached later.
    fn record_observed_merge(&mut self, pr: PrNumber) {
        let evidence = self.state.status_evidence.entry(pr).or_default();
        if evidence.merge_verified {
            return;
        }
        if !evidence.merge_confirmed {
            evidence.merge_sha = None;
            evidence.candidate_sha = None;
        }
        evidence.merge_confirmed = true;
        evidence.merge_verified = false;
        evidence.removal = None;
    }

    fn ineligible_next_action(&self, record: &TrackedPullRequest) -> String {
        let config = &self.state.config;
        let mut actions = Vec::new();
        if record.state == PrState::Closed {
            actions.push("Reopen the pull request.".to_owned());
        } else if record.state == PrState::Merged {
            actions.push("No action needed; the pull request is already merged.".to_owned());
        } else if record.draft {
            actions.push("Mark the pull request ready for review.".to_owned());
        }
        if record.base_ref != config.base {
            actions.push(format!("Retarget the pull request to {}.", config.base));
        }
        let same_repo = !record.head_repo_full_name.is_empty()
            && record.head_repo_full_name == record.base_repo_full_name;
        if config.same_repo_only && !same_repo {
            actions.push("Push the head branch to the base repository.".to_owned());
        }
        if !record.has_label(&config.queue_label) {
            actions.push(format!("Add the {} label again.", config.queue_label));
        }
        if actions.is_empty() {
            "The pull request is no longer eligible for the queue.".to_owned()
        } else {
            actions.join(" ")
        }
    }

    fn ineligible_removal(&self, record: &TrackedPullRequest) -> RemovalEvidence {
        RemovalEvidence {
            reason: StatusReason::from(self.ineligible_reason(record)),
            summary: Some("Pull request is no longer eligible for the queue".to_owned()),
            head_sha: Some(record.head_sha.clone()),
            candidate_sha: None,
            check_failure: None,
            base_check_failure: None,
            next_action: Some(self.ineligible_next_action(record)),
        }
    }

    fn remove_queue_label(&mut self, pr: PrNumber) {
        let Some(record) = self.state.pull_requests.get(&pr) else {
            return;
        };
        if record.unlabel_pending.is_some() || !record.has_label(&self.state.config.queue_label) {
            return;
        }
        let generation = record.generation;
        let label = self.state.config.queue_label.clone();
        let id = self.emit(pr, generation, Action::RemoveLabel { label });
        if let Some(record) = self.state.pull_requests.get_mut(&pr) {
            record.unlabel_pending = Some(id);
        }
    }

    fn emit_comment(&mut self, pr: PrNumber, generation: u64, body: String) {
        self.emit(
            pr,
            generation,
            Action::Comment {
                body,
                reply_to: None,
                check_failure: None,
            },
        );
    }

    fn pause(
        &mut self,
        reason: crate::state::PauseReason,
        pr: Option<PrNumber>,
        message: String,
        expected: Option<MergeExpectation>,
        actual: Option<MergeExpectation>,
    ) {
        if self.state.paused.is_none() {
            self.state.paused = Some(QueuePause {
                reason,
                pr,
                message: message.clone(),
                expected: expected.clone(),
                actual: actual.clone(),
            });
            let generation = self.state.active.as_ref().map(|active| active.generation);
            self.events.push(QueueEvent::system(
                EventKind::Paused,
                pr,
                generation,
                EventShas::default(),
                EventDetail::Paused {
                    reason,
                    message,
                    expected,
                    actual,
                },
            ));
        }
    }

    fn external_push_dequeue(&mut self, pr: PrNumber, old_head: &str, new_head: &str) {
        let candidate_sha = self
            .state
            .active
            .as_ref()
            .filter(|active| active.pr == pr)
            .and_then(|active| active.candidate_sha.clone());
        if self
            .state
            .active
            .as_ref()
            .is_some_and(|active| active.pr == pr)
        {
            self.end_active_with_cleanup();
        }
        self.remove_from_queue(pr);

        let (generation, check_head) = match self.state.pull_requests.get(&pr) {
            Some(record) => (record.generation, record.head_sha.clone()),
            None => return,
        };
        let summary =
            format!("Head moved from {old_head} to {new_head} by someone other than MergeSpan");
        self.record_removal(
            pr,
            RemovalEvidence {
                reason: StatusReason::ExternalPush,
                summary: Some(summary.clone()),
                head_sha: Some(old_head.to_owned()),
                candidate_sha,
                check_failure: None,
                base_check_failure: None,
                next_action: None,
            },
        );
        self.publish_check_retiring(
            pr,
            generation,
            &check_head,
            CheckState::Failure,
            summary.clone(),
            None,
            Some(old_head),
        );
        self.remove_queue_label(pr);
        let label = self.state.config.queue_label.clone();
        let body = format!(
            "This pull request was removed from the queue because new commits were pushed by \
             someone other than MergeSpan. Revise and finalize the pull request, then add the \
             `{label}` label again."
        );
        self.emit_comment(pr, generation, body);
        self.events.push(QueueEvent::system(
            EventKind::Dequeued,
            Some(pr),
            Some(generation),
            EventShas {
                b: Some(new_head.to_owned()),
                ..EventShas::default()
            },
            EventDetail::Dequeued {
                reason: DequeueReason::ExternalPush,
                message: Some(summary),
                failing_check: None,
                details_url: None,
                base_check_failure: None,
                old_head: Some(old_head.to_owned()),
                new_head: Some(new_head.to_owned()),
            },
        ));
    }

    fn ineligible_reason(&self, record: &TrackedPullRequest) -> DequeueReason {
        if record.state != PrState::Open {
            DequeueReason::Closed
        } else if record.draft {
            DequeueReason::Draft
        } else {
            // A removed queue label, a base-branch change or a fork head all
            // make the pull request ineligible; the contract has no distinct
            // reason for the last two.
            DequeueReason::LabelRemoved
        }
    }

    fn invalidate_active_ineligible(&mut self, actor: Option<&ObservationActor>) {
        let Some(active) = self.state.active.clone() else {
            return;
        };
        let record = self.state.pull_requests.get(&active.pr).cloned();
        let reason = record
            .as_ref()
            .map(|record| self.ineligible_reason(record))
            .unwrap_or(DequeueReason::LabelRemoved);
        let mut removal = record
            .as_ref()
            .map(|record| self.ineligible_removal(record))
            .unwrap_or_else(|| RemovalEvidence {
                reason: StatusReason::from(reason),
                summary: Some("Pull request is no longer eligible for the queue".to_owned()),
                head_sha: Some(active.pr_head_sha.clone()),
                candidate_sha: active.candidate_sha.clone(),
                check_failure: None,
                base_check_failure: None,
                next_action: None,
            });
        removal.head_sha = Some(active.pr_head_sha.clone());
        removal.candidate_sha = active.candidate_sha.clone();
        self.end_active_with_cleanup();
        self.remove_from_queue(active.pr);
        let summary = "Pull request is no longer eligible for the queue".to_owned();
        self.record_removal(active.pr, removal);
        self.publish_check(
            active.pr,
            active.generation,
            &active.pr_head_sha,
            CheckState::Failure,
            summary.clone(),
            None,
        );
        self.ineligible_event(
            active.pr,
            active.generation,
            actor,
            EventShas {
                a: active.base_sha.clone(),
                b: Some(active.pr_head_sha.clone()),
                c: active.candidate_sha.clone(),
                ..EventShas::default()
            },
            reason,
            summary,
        );
    }

    fn dequeue_waiting_ineligible(&mut self, pr: PrNumber, actor: Option<&ObservationActor>) {
        let Some(record) = self.state.pull_requests.get(&pr).cloned() else {
            return;
        };
        let reason = self.ineligible_reason(&record);
        let removal = self.ineligible_removal(&record);
        self.remove_from_queue(pr);
        let summary = "Pull request is no longer eligible for the queue".to_owned();
        self.record_removal(pr, removal);
        self.publish_check(
            pr,
            record.generation,
            &record.head_sha,
            CheckState::Failure,
            summary.clone(),
            None,
        );
        self.ineligible_event(
            pr,
            record.generation,
            actor,
            EventShas {
                b: Some(record.head_sha.clone()),
                ..EventShas::default()
            },
            reason,
            summary,
        );
    }

    fn ineligible_event(
        &mut self,
        pr: PrNumber,
        generation: u64,
        actor: Option<&ObservationActor>,
        shas: EventShas,
        reason: DequeueReason,
        summary: String,
    ) {
        let removed_label = reason == DequeueReason::LabelRemoved
            && self
                .state
                .pull_requests
                .get(&pr)
                .is_some_and(|record| !record.has_label(&self.state.config.queue_label));
        let detail = EventDetail::Dequeued {
            reason,
            message: Some(summary),
            failing_check: None,
            details_url: None,
            base_check_failure: None,
            old_head: None,
            new_head: None,
        };
        if removed_label {
            self.label_event(
                EventKind::Dequeued,
                pr,
                Some(generation),
                &actor.cloned(),
                shas,
                detail,
            );
        } else {
            self.events.push(QueueEvent::system(
                EventKind::Dequeued,
                Some(pr),
                Some(generation),
                shas,
                detail,
            ));
        }
    }

    fn fail_active(
        &mut self,
        summary: String,
        details_url: Option<String>,
        comment: String,
        reason: DequeueReason,
        check_failure: Option<CheckFailureNotice>,
    ) {
        self.fail_active_with_cleanup(true, summary, details_url, comment, reason, check_failure);
    }

    /// Dequeue a failed candidate without deleting the deterministic ref.
    ///
    /// Used when candidate creation could not prove that this runtime created
    /// or verified the ref. The ref is left untouched for its real owner and no
    /// cleanup gate is installed for it.
    fn fail_active_without_cleanup(
        &mut self,
        summary: String,
        details_url: Option<String>,
        comment: String,
        reason: DequeueReason,
        check_failure: Option<CheckFailureNotice>,
    ) {
        self.fail_active_with_cleanup(false, summary, details_url, comment, reason, check_failure);
    }

    fn fail_active_with_cleanup(
        &mut self,
        cleanup: bool,
        summary: String,
        details_url: Option<String>,
        comment: String,
        reason: DequeueReason,
        check_failure: Option<CheckFailureNotice>,
    ) {
        let Some(active) = self.state.active.clone() else {
            return;
        };
        let removal = RemovalEvidence {
            reason: StatusReason::from(reason),
            summary: Some(summary.clone()),
            head_sha: Some(active.pr_head_sha.clone()),
            candidate_sha: active.candidate_sha.clone(),
            check_failure: check_failure.clone(),
            base_check_failure: None,
            next_action: None,
        };
        if cleanup {
            self.end_active_with_cleanup();
        } else {
            self.state.active = None;
        }
        self.remove_from_queue(active.pr);
        self.record_removal(active.pr, removal);
        self.publish_check(
            active.pr,
            active.generation,
            &active.pr_head_sha,
            CheckState::Failure,
            summary.clone(),
            details_url.clone(),
        );
        self.remove_queue_label(active.pr);
        let failing_check = check_failure.as_ref().map(|notice| notice.name.clone());
        self.emit(
            active.pr,
            active.generation,
            Action::Comment {
                body: comment,
                reply_to: None,
                check_failure,
            },
        );
        self.events.push(QueueEvent::system(
            EventKind::Dequeued,
            Some(active.pr),
            Some(active.generation),
            EventShas {
                a: active.base_sha.clone(),
                b: Some(active.pr_head_sha.clone()),
                c: active.candidate_sha.clone(),
                ..EventShas::default()
            },
            EventDetail::Dequeued {
                reason,
                message: Some(summary),
                failing_check,
                details_url,
                base_check_failure: None,
                old_head: None,
                new_head: None,
            },
        ));
    }

    fn on_checks_observed(&mut self, observation: ChecksObservation) {
        let Some(active) = self.state.active.clone() else {
            return;
        };
        if active.pr != observation.pr
            || active.generation != observation.generation
            || active.candidate_sha.as_deref() != Some(observation.candidate_sha.as_str())
            || !matches!(active.phase, CandidatePhase::Validating)
            || observation.seq <= active.checks_seq
        {
            return;
        }

        if let Some(current) = &mut self.state.active {
            current.checks_seq = observation.seq;
        }

        let required = self.state.config.required_checks.clone();
        match evaluate_checks(&required, &observation.candidate_sha, &observation.checks) {
            CheckEvaluation::Pending => {}
            CheckEvaluation::Ready => self.begin_verify(active, required),
            CheckEvaluation::Failed {
                summary,
                details_url,
                name,
            } => {
                let notice = CheckFailureNotice {
                    name,
                    base_ref: active.base_ref,
                    queue_label: self.state.config.queue_label.clone(),
                    summary: summary.clone(),
                    details_url: details_url.clone(),
                };
                self.fail_active(
                    summary,
                    details_url,
                    notice.body(None),
                    DequeueReason::CheckFailed,
                    Some(notice),
                );
            }
        }
    }

    fn begin_verify(&mut self, active: ActiveCandidate, checks: Vec<String>) {
        let (Some(base_sha), Some(candidate_sha)) =
            (active.base_sha.clone(), active.candidate_sha.clone())
        else {
            return;
        };
        self.events.push(QueueEvent::system(
            EventKind::ChecksPassed,
            Some(active.pr),
            Some(active.generation),
            EventShas {
                a: active.base_sha.clone(),
                b: Some(active.pr_head_sha.clone()),
                c: Some(candidate_sha.clone()),
                ..EventShas::default()
            },
            EventDetail::ChecksPassed { checks },
        ));
        let request_id = self.emit(
            active.pr,
            active.generation,
            Action::VerifyMergeReadiness {
                branch: active.branch.clone(),
                base_ref: active.base_ref.clone(),
                head_sha: active.pr_head_sha.clone(),
                base_sha,
                candidate_sha,
                reuse_pr_head: active.reuse_pr_head,
            },
        );
        if let Some(current) = &mut self.state.active {
            current.phase = CandidatePhase::Verifying { request_id };
        }
        self.publish_check(
            active.pr,
            active.generation,
            &active.pr_head_sha,
            CheckState::Validating,
            self.saved_squash_refusal(&active)
                .unwrap_or("Required checks passed; verifying merge freshness")
                .to_owned(),
            None,
        );
    }

    fn on_merge_readiness_observed(&mut self, observation: MergeReadinessObservation) {
        let Some(active) = self.state.active.clone() else {
            return;
        };
        let CandidatePhase::Verifying { request_id } = active.phase else {
            return;
        };
        if observation.request_id != request_id
            || observation.pr != active.pr
            || observation.generation != active.generation
        {
            return;
        }
        let Some(record) = self.state.pull_requests.get(&observation.pr).cloned() else {
            return;
        };
        if observation.pull_request.seq < record.last_seq {
            return;
        }

        self.update_record_from_observation(&observation.pull_request);
        if let Some(record) = self.state.pull_requests.get_mut(&observation.pr) {
            record.base_sha = observation.base_sha.clone();
        }

        let Some(record) = self.state.pull_requests.get(&observation.pr).cloned() else {
            return;
        };
        if !record.is_eligible(&self.state.config) {
            self.invalidate_active_ineligible(None);
            return;
        }

        if observation.pull_request.head_sha != active.pr_head_sha {
            if observation.pull_request.head_actor.is_external() {
                self.external_push_dequeue(
                    observation.pr,
                    &active.pr_head_sha,
                    &observation.pull_request.head_sha,
                );
            } else {
                self.requeue_active(RequeueCause::HeadMoved);
            }
            return;
        }

        let expected_candidate = active.candidate_sha.clone().unwrap_or_default();
        let expected_tree = active.candidate_tree_sha.clone().unwrap_or_default();
        let expected_base = active.base_sha.clone().unwrap_or_default();
        if expected_candidate.is_empty()
            || expected_tree.is_empty()
            || expected_base.is_empty()
            || observation.candidate_ref_sha != expected_candidate
            || observation.candidate_tree_sha != expected_tree
            || observation.base_sha != expected_base
        {
            self.requeue_active(RequeueCause::ReadinessChanged);
            return;
        }

        self.events.push(QueueEvent::system(
            EventKind::Verified,
            Some(active.pr),
            Some(active.generation),
            EventShas {
                a: Some(expected_base.clone()),
                b: Some(active.pr_head_sha.clone()),
                c: Some(expected_candidate.clone()),
                ..EventShas::default()
            },
            EventDetail::Verified {
                candidate_sha: expected_candidate.clone(),
                candidate_tree_sha: expected_tree.clone(),
            },
        ));
        let command_id = self.emit(
            active.pr,
            active.generation,
            Action::MergePullRequest {
                branch: active.branch.clone(),
                head_sha: active.pr_head_sha.clone(),
                base_sha: expected_base,
                candidate_sha: expected_candidate,
                candidate_tree_sha: expected_tree,
                validation_deadline_at_ms: active
                    .validation_started_at_ms
                    .map(|start| start.saturating_add(self.state.config.timeout_ms())),
                reuse_pr_head: active.reuse_pr_head,
            },
        );
        if let Some(current) = &mut self.state.active {
            current.phase = CandidatePhase::PreparingMerge { command_id };
        }
        self.publish_check(
            active.pr,
            active.generation,
            &active.pr_head_sha,
            CheckState::Validating,
            self.saved_squash_refusal(&active)
                .unwrap_or("Required checks passed; merging")
                .to_owned(),
            None,
        );
    }

    fn on_command_settled(&mut self, settlement: CommandSettlement) {
        let command_id = settlement.command_id;
        if let Some(active) = self.state.active.clone() {
            match active.phase {
                CandidatePhase::ProvingReuse {
                    command_id: expected,
                } if expected == command_id => {
                    self.settle_reuse(active, settlement);
                    return;
                }
                CandidatePhase::Creating {
                    command_id: expected,
                } if expected == command_id => {
                    self.settle_create(active, settlement);
                    return;
                }
                CandidatePhase::PreparingMerge {
                    command_id: expected,
                }
                | CandidatePhase::Merging {
                    command_id: expected,
                } if expected == command_id => {
                    self.settle_merge(active, settlement);
                    return;
                }
                _ => {}
            }
        }

        if let Some(cleanup) = self.state.pending_cleanup.remove(&command_id) {
            self.settle_cleanup(cleanup, settlement);
            return;
        }

        if let Some(pr) = self.pr_with_unlabel(command_id) {
            self.settle_unlabel(pr, settlement);
        }
    }

    fn pr_with_unlabel(&self, command_id: CommandId) -> Option<PrNumber> {
        self.state
            .pull_requests
            .iter()
            .find_map(|(pr, record)| (record.unlabel_pending == Some(command_id)).then_some(*pr))
    }

    /// Persist the ref a runtime actually used for a candidate.
    ///
    /// Only the exact deterministic and `-r<nonce>` sibling shapes for this
    /// pull request are accepted, so a malformed outcome cannot redirect later
    /// reads, merges or cleanup to an unrelated branch.
    fn adopt_active_branch(&mut self, pr: PrNumber, branch: &str) -> bool {
        if !is_candidate_branch(pr, branch) {
            return false;
        }
        let Some(current) = &mut self.state.active else {
            return false;
        };
        if current.pr != pr {
            return false;
        }
        current.branch = branch.to_owned();
        true
    }

    fn settle_workflow_permission_refusal(
        &mut self,
        evidence: WorkflowPermissionEvidence,
        cleanup: bool,
    ) {
        let detail = evidence.detail(&self.state.config.base, &self.state.config.queue_label);
        let summary = format!("Workflow permission refusal: {detail}");
        let body = format!(
            "MergeSpan removed this pull request from the queue because GitHub refused the \
             candidate merge on workflow-permission grounds.\n\n{summary}"
        );
        if cleanup {
            self.fail_active(summary, None, body, DequeueReason::WorkflowPermission, None);
        } else {
            self.fail_active_without_cleanup(
                summary,
                None,
                body,
                DequeueReason::WorkflowPermission,
                None,
            );
        }
    }

    fn settle_create_failure(&mut self, kind: FailureKind, message: String, cleanup: bool) {
        match kind {
            FailureKind::Stale => self.requeue_active_with_cleanup(RequeueCause::Stale, cleanup),
            FailureKind::MergeConflict => {
                let body = format!(
                    "MergeSpan removed this pull request from the queue because the merge \
                     candidate could not be created: the pull request conflicts with the base \
                     branch.\n\n{message}"
                );
                if cleanup {
                    self.fail_active(
                        format!("Merge conflict while building candidate: {message}"),
                        None,
                        body,
                        DequeueReason::MergeConflict,
                        None,
                    );
                } else {
                    self.fail_active_without_cleanup(
                        format!("Merge conflict while building candidate: {message}"),
                        None,
                        body,
                        DequeueReason::MergeConflict,
                        None,
                    );
                }
            }
            FailureKind::Other => {
                let summary = format!("Could not build a merge candidate: {message}");
                let body = format!(
                    "MergeSpan removed this pull request from the queue because it could not \
                     build a merge candidate: {message}"
                );
                if cleanup {
                    self.fail_active(summary, None, body, DequeueReason::CheckFailed, None);
                } else {
                    self.fail_active_without_cleanup(
                        summary,
                        None,
                        body,
                        DequeueReason::CheckFailed,
                        None,
                    );
                }
            }
        }
    }

    /// Select the ordinary candidate path for an active generation that has no
    /// candidate ref yet, or whose reused-head proof is being discarded.
    fn start_candidate_from_active(&mut self, active: ActiveCandidate) {
        let Some(base_sha) = active.base_sha.clone().filter(|sha| !sha.is_empty()) else {
            return;
        };
        // A discarded reused proof leaves a persisted merge intent behind even
        // though no candidate ref exists. Retire it before the ordinary build
        // records fresh evidence; this task never reads or writes a ref.
        if active.reuse_pr_head {
            self.emit_cleanup(&active);
        }
        let branch = active.branch.clone();
        let base_ref = active.base_ref.clone();
        let head_sha = active.pr_head_sha.clone();
        let command_id = self.emit(
            active.pr,
            active.generation,
            Action::CreateCandidate {
                branch,
                base_ref,
                base_sha: base_sha.clone(),
                head_sha: head_sha.clone(),
            },
        );
        if let Some(current) = &mut self.state.active {
            current.reuse_pr_head = false;
            current.reuse_pr_head_disallowed = true;
            current.candidate_sha = None;
            current.candidate_tree_sha = None;
            current.checks_seq = 0;
            current.validation_started_at_ms = None;
            current.phase = CandidatePhase::Creating { command_id };
        }
        self.publish_check(
            active.pr,
            active.generation,
            &active.pr_head_sha,
            CheckState::Validating,
            "Validating merge candidate".to_owned(),
            None,
        );
    }

    /// Apply the durable result of the pull request head reuse proof.
    ///
    /// A successful proof installs B as the tested commit and hands directly to
    /// the existing durable merge intent. Anything else, including an
    /// unreadable proof, selects the ordinary candidate path in the same
    /// generation. No branch intent or ref ownership is created here.
    fn settle_reuse(&mut self, active: ActiveCandidate, settlement: CommandSettlement) {
        match settlement.outcome {
            CommandOutcome::PullRequestHeadReusable {
                base_sha,
                head_sha,
                head_tree_sha,
            } => {
                let expected_base = active.base_sha.clone().unwrap_or_default();
                if base_sha != expected_base
                    || expected_base.is_empty()
                    || head_sha != active.pr_head_sha
                    || head_tree_sha.is_empty()
                {
                    self.start_candidate_from_active(active);
                    return;
                }
                let deadline = settlement
                    .at_ms
                    .saturating_add(self.state.config.timeout_ms());
                let command_id = self.emit(
                    active.pr,
                    active.generation,
                    Action::MergePullRequest {
                        branch: active.branch.clone(),
                        head_sha: head_sha.clone(),
                        base_sha: base_sha.clone(),
                        candidate_sha: head_sha.clone(),
                        candidate_tree_sha: head_tree_sha.clone(),
                        validation_deadline_at_ms: Some(deadline),
                        reuse_pr_head: true,
                    },
                );
                if let Some(current) = &mut self.state.active {
                    current.base_sha = Some(base_sha.clone());
                    current.candidate_sha = Some(head_sha.clone());
                    current.candidate_tree_sha = Some(head_tree_sha.clone());
                    current.reuse_pr_head = true;
                    current.reuse_pr_head_disallowed = false;
                    current.validation_started_at_ms = Some(settlement.at_ms);
                    current.checks_seq = 0;
                    current.phase = CandidatePhase::PreparingMerge { command_id };
                }
                self.events.push(QueueEvent::system(
                    EventKind::Verified,
                    Some(active.pr),
                    Some(active.generation),
                    EventShas {
                        a: Some(base_sha),
                        b: Some(head_sha.clone()),
                        c: Some(head_sha.clone()),
                        ..EventShas::default()
                    },
                    EventDetail::Verified {
                        candidate_sha: head_sha,
                        candidate_tree_sha: head_tree_sha,
                    },
                ));
                self.publish_check(
                    active.pr,
                    active.generation,
                    &active.pr_head_sha,
                    CheckState::Validating,
                    "Reused the pull request head checks; merging".to_owned(),
                    None,
                );
            }
            // Every non-proof, including a failed or unreadable observation,
            // takes the ordinary candidate path without creating a ref here.
            _ => self.start_candidate_from_active(active),
        }
    }

    fn settle_create(&mut self, active: ActiveCandidate, mut settlement: CommandSettlement) {
        if let CommandOutcome::CandidateCreatedOnBranch {
            base_sha,
            candidate_sha,
            candidate_tree_sha,
            branch,
        } = settlement.outcome
        {
            if !self.adopt_active_branch(active.pr, &branch) {
                self.fail_active_without_cleanup(
                    "Candidate used an unexpected branch".to_owned(),
                    None,
                    "MergeSpan removed this pull request from the queue because the merge \
                     candidate reported an unexpected branch."
                        .to_owned(),
                    DequeueReason::CheckFailed,
                    None,
                );
                return;
            }
            settlement.outcome = CommandOutcome::CandidateCreated {
                base_sha,
                candidate_sha,
                candidate_tree_sha,
            };
        }
        match settlement.outcome {
            CommandOutcome::CandidateCreated {
                base_sha,
                candidate_sha,
                candidate_tree_sha,
            } => {
                let expected_base = active.base_sha.clone().unwrap_or_default();
                if base_sha != expected_base
                    || expected_base.is_empty()
                    || candidate_sha.is_empty()
                    || candidate_tree_sha.is_empty()
                {
                    self.fail_active(
                        "Candidate was created from an unexpected base commit".to_owned(),
                        None,
                        "MergeSpan removed this pull request from the queue because the merge \
                         candidate did not match the exact base commit it requested."
                            .to_owned(),
                        DequeueReason::CheckFailed,
                        None,
                    );
                    return;
                }
                if let Some(current) = &mut self.state.active {
                    current.base_sha = Some(base_sha.clone());
                    current.candidate_sha = Some(candidate_sha.clone());
                    current.candidate_tree_sha = Some(candidate_tree_sha.clone());
                    current.phase = CandidatePhase::Validating;
                    current.validation_started_at_ms = Some(settlement.at_ms);
                    current.checks_seq = 0;
                }
                self.events.push(QueueEvent::system(
                    EventKind::CandidateCreated,
                    Some(active.pr),
                    Some(active.generation),
                    EventShas {
                        a: Some(base_sha.clone()),
                        b: Some(active.pr_head_sha.clone()),
                        c: Some(candidate_sha.clone()),
                        ..EventShas::default()
                    },
                    EventDetail::CandidateCreated {
                        base_sha,
                        head_sha: active.pr_head_sha.clone(),
                        candidate_sha: candidate_sha.clone(),
                        candidate_tree_sha,
                    },
                ));
                self.publish_check(
                    active.pr,
                    active.generation,
                    &active.pr_head_sha,
                    CheckState::Validating,
                    "Required checks running".to_owned(),
                    None,
                );
                self.emit(
                    active.pr,
                    active.generation,
                    Action::VerifyCandidateChecks { candidate_sha },
                );
            }
            CommandOutcome::WorkflowPermissionRefused { branch, evidence } => {
                // The refusal is definitive. Clean up only a ref this attempt
                // actually created or verified; an absent branch means the
                // deterministic ref was left untouched and must not be deleted.
                let cleanup = branch
                    .as_deref()
                    .is_some_and(|branch| self.adopt_active_branch(active.pr, branch));
                self.settle_workflow_permission_refusal(evidence, cleanup);
            }
            CommandOutcome::Failed { kind, message } => {
                self.settle_create_failure(kind, message, true);
            }
            CommandOutcome::CandidateCreationFailed {
                kind,
                message,
                branch,
            } => {
                // Cleanup is safe only for a ref this attempt actually created
                // or verified. An absent branch means the deterministic ref
                // was left untouched and must not be deleted.
                let cleanup = branch
                    .as_deref()
                    .is_some_and(|branch| self.adopt_active_branch(active.pr, branch));
                self.settle_create_failure(kind, message, cleanup);
            }
            _ => {}
        }
    }

    fn settle_merge(&mut self, active: ActiveCandidate, settlement: CommandSettlement) {
        match settlement.outcome {
            CommandOutcome::PullRequestMerged {
                merge_sha,
                parent_sha,
                tree_sha,
            } => self.reconcile_merge(active, merge_sha, parent_sha, tree_sha),
            CommandOutcome::PostMergeMismatch { message } => {
                self.finish_merged(&active);
                self.pause_post_merge(&active, message, None, None);
            }
            CommandOutcome::SquashRefused {
                message,
                unmerged_confirmed,
            } => {
                let summary = if message.starts_with(SQUASH_REFUSAL_PREFIX) {
                    message
                } else {
                    format!("{SQUASH_REFUSAL_PREFIX} {message}")
                };
                let expired = active
                    .validation_started_at_ms
                    .map(|start| start.saturating_add(self.state.config.timeout_ms()))
                    .is_some_and(|deadline| settlement.at_ms >= deadline);
                if expired && unmerged_confirmed {
                    self.fail_squash_refusal(summary);
                } else if active.reuse_pr_head {
                    // There is no candidate ref to re-validate in place.
                    // Discard the reused proof and rebuild C.
                    self.start_candidate_from_active(active);
                } else {
                    if let Some(current) = &mut self.state.active {
                        current.phase = CandidatePhase::Validating;
                    }
                    let summary = if unmerged_confirmed {
                        summary
                    } else {
                        self.saved_squash_refusal(&active).map_or_else(
                            || format!("Squash read-back unconfirmed; {summary}"),
                            str::to_owned,
                        )
                    };
                    self.publish_check(
                        active.pr,
                        active.generation,
                        &active.pr_head_sha,
                        CheckState::Validating,
                        summary,
                        None,
                    );
                }
            }
            CommandOutcome::RevalidateChecks
                if active.reuse_pr_head
                    && matches!(
                        active.phase,
                        CandidatePhase::PreparingMerge { .. } | CandidatePhase::Merging { .. }
                    ) =>
            {
                // A reused proof is never revalidated in place: it has no
                // candidate polling path. Rebuild and verify C instead.
                self.start_candidate_from_active(active);
            }
            CommandOutcome::PullRequestHeadReuseUnavailable if active.reuse_pr_head => {
                // The final head/tree/check read before green withdrew the
                // reused proof. No gate was published, so select the ordinary
                // candidate path in this generation without re-probing.
                self.start_candidate_from_active(active);
            }
            CommandOutcome::RevalidateChecks
                if matches!(
                    active.phase,
                    CandidatePhase::PreparingMerge { .. } | CandidatePhase::Merging { .. }
                ) =>
            {
                // A refusal after handoff never reached a merge commit. Returning
                // to validation rebuilds the gate with fresh checks before the
                // next squash attempt.
                if let Some(current) = &mut self.state.active {
                    current.phase = CandidatePhase::Validating;
                }
            }
            CommandOutcome::Failed {
                kind: FailureKind::Stale,
                ..
            } => self.requeue_active(RequeueCause::Stale),
            CommandOutcome::Failed {
                kind: FailureKind::MergeConflict,
                message,
            } => {
                let body = format!(
                    "MergeSpan removed this pull request from the queue because the squash merge \
                     reported a conflict.\n\n{message}"
                );
                self.fail_active(
                    format!("Squash merge reported a conflict: {message}"),
                    None,
                    body,
                    DequeueReason::MergeConflict,
                    None,
                );
            }
            CommandOutcome::Failed { message, .. } => {
                let summary = if message.starts_with(SQUASH_REFUSAL_PREFIX) {
                    message.clone()
                } else {
                    format!("Squash merge failed: {message}")
                };
                let body = format!(
                    "MergeSpan removed this pull request from the queue because the squash merge \
                     failed: {message}"
                );
                self.fail_active(summary, None, body, DequeueReason::CheckFailed, None);
            }
            _ => {}
        }
    }

    fn saved_squash_refusal(&self, active: &ActiveCandidate) -> Option<&str> {
        // The previous format did not distinguish confirmed from unconfirmed read-back.
        let check = self
            .state
            .pull_requests
            .get(&active.pr)?
            .last_check
            .as_ref()?;
        (check.generation == active.generation
            && check.head_sha == active.pr_head_sha
            && check.state == CheckState::Validating
            && check.summary.starts_with(SQUASH_REFUSAL_PREFIX)
            && !check
                .summary
                .ends_with("; retrying within the validation window"))
        .then_some(check.summary.as_str())
    }

    fn fail_squash_refusal(&mut self, summary: String) {
        let body = format!(
            "MergeSpan removed this pull request from the queue because the squash was \
             refused.\n\n{summary}"
        );
        self.fail_active(summary, None, body, DequeueReason::CheckFailed, None);
    }

    fn reconcile_merge(
        &mut self,
        active: ActiveCandidate,
        merge_sha: Sha,
        parent_sha: Sha,
        tree_sha: Sha,
    ) {
        let expected_base = active.base_sha.clone().unwrap_or_default();
        let expected_tree = active.candidate_tree_sha.clone().unwrap_or_default();
        self.finish_merged(&active);
        if let Some(evidence) = self.state.status_evidence.get_mut(&active.pr) {
            evidence.merge_sha = Some(merge_sha.clone());
        }

        let is_match = !expected_base.is_empty()
            && !expected_tree.is_empty()
            && parent_sha == expected_base
            && tree_sha == expected_tree;
        self.events.push(QueueEvent::system(
            EventKind::Merged,
            Some(active.pr),
            Some(active.generation),
            EventShas {
                a: Some(expected_base.clone()),
                b: Some(active.pr_head_sha.clone()),
                c: active.candidate_sha.clone(),
                s: Some(merge_sha.clone()),
            },
            EventDetail::Merged {
                merge_sha: merge_sha.clone(),
                parent_sha: parent_sha.clone(),
                tree_sha: tree_sha.clone(),
                matched: is_match,
            },
        ));
        if is_match {
            let summary = if active.reuse_pr_head {
                format!("Reused the pull request head checks; merged as {merge_sha}")
            } else {
                format!("Merged as {merge_sha}")
            };
            self.publish_check(
                active.pr,
                active.generation,
                &active.pr_head_sha,
                CheckState::Success,
                summary,
                None,
            );
            return;
        }

        self.pause_post_merge(
            &active,
            format!(
                "Expected parent `{expected_base}` and tree `{expected_tree}`, got parent \
             `{parent_sha}` and tree `{tree_sha}`."
            ),
            Some(MergeExpectation {
                parent: expected_base,
                tree: expected_tree,
            }),
            Some(MergeExpectation {
                parent: parent_sha,
                tree: tree_sha,
            }),
        );
    }

    fn finish_merged(&mut self, active: &ActiveCandidate) {
        self.end_active_with_cleanup();
        if let Some(record) = self.state.pull_requests.get_mut(&active.pr) {
            record.state = PrState::Merged;
            record.queue = None;
        }
        let evidence = self.state.status_evidence.entry(active.pr).or_default();
        evidence.merge_confirmed = true;
        evidence.merge_verified = true;
        evidence.merge_sha = None;
        evidence.candidate_sha = active.candidate_sha.clone();
        evidence.removal = None;
    }

    fn pause_post_merge(
        &mut self,
        active: &ActiveCandidate,
        reason: String,
        expected: Option<MergeExpectation>,
        actual: Option<MergeExpectation>,
    ) {
        self.publish_check(
            active.pr,
            active.generation,
            &active.pr_head_sha,
            CheckState::Failure,
            "Post-merge verification failed; queue paused".into(),
            None,
        );
        let message = format!(
            "MergeSpan paused the queue after merging this pull request: post-merge verification failed.\n\n{reason}\n\nA human must investigate before the queue resumes."
        );
        self.pause(
            crate::state::PauseReason::PostMergeMismatch,
            Some(active.pr),
            message.clone(),
            expected,
            actual,
        );
        self.emit_comment(active.pr, active.generation, message);
    }

    fn settle_cleanup(&mut self, cleanup: CleanupRef, settlement: CommandSettlement) {
        if let CommandOutcome::Failed { message, .. } = settlement.outcome {
            let body = format!(
                "MergeSpan could not clean up the candidate branch for pull request #{}: {message}",
                cleanup.pr
            );
            self.pause(
                crate::state::PauseReason::CommandFailure,
                Some(cleanup.pr),
                body.clone(),
                None,
                None,
            );
            self.emit_comment(cleanup.pr, cleanup.generation, body);
        }
    }

    fn settle_unlabel(&mut self, pr: PrNumber, settlement: CommandSettlement) {
        let generation = self
            .state
            .pull_requests
            .get(&pr)
            .map(|record| record.generation)
            .unwrap_or_default();
        if let Some(record) = self.state.pull_requests.get_mut(&pr) {
            record.unlabel_pending = None;
            if settlement.outcome == CommandOutcome::Completed {
                record.labels.remove(&self.state.config.queue_label);
            }
        }
        if let CommandOutcome::Failed { message, .. } = settlement.outcome {
            let body = format!(
                "MergeSpan could not remove the queue label from pull request #{pr}: {message}"
            );
            self.pause(
                crate::state::PauseReason::CommandFailure,
                Some(pr),
                body.clone(),
                None,
                None,
            );
            self.emit_comment(pr, generation, body);
        }
    }

    /// A verified candidate parked by a manual hold may outlive its original
    /// validation window. On the last release, start a fresh window only when
    /// that window already elapsed; the merge preflight re-reads PR, base,
    /// candidate and checks before any handoff.
    fn renew_held_verified_deadline(&mut self, now_ms: u64) {
        if self.state.manual_pause.is_some() || self.state.freeze.is_some() {
            return;
        }
        if self.state.active.as_ref().is_some_and(|active| {
            matches!(active.phase, CandidatePhase::PreparingMerge { .. })
                && self.saved_squash_refusal(active).is_some()
        }) {
            return;
        }
        let timeout = self.state.config.timeout_ms();
        let Some(active) = self.state.active.as_mut() else {
            return;
        };
        if !matches!(active.phase, CandidatePhase::PreparingMerge { .. }) {
            return;
        }
        if active
            .validation_started_at_ms
            .is_some_and(|started| now_ms >= started.saturating_add(timeout))
        {
            active.validation_started_at_ms = Some(now_ms);
        }
    }

    fn on_timer(&mut self, now_ms: u64) {
        let Some(active) = self.state.active.clone() else {
            return;
        };
        if !matches!(
            active.phase,
            CandidatePhase::Validating
                | CandidatePhase::Verifying { .. }
                | CandidatePhase::PreparingMerge { .. }
        ) {
            return;
        }
        let Some(started_at) = active.validation_started_at_ms else {
            return;
        };
        let timeout = self.state.config.timeout_ms();
        if now_ms < started_at.saturating_add(timeout) {
            return;
        }
        if let Some(summary) = self.saved_squash_refusal(&active) {
            self.fail_squash_refusal(summary.to_owned());
            return;
        }
        if matches!(active.phase, CandidatePhase::PreparingMerge { .. }) && self.state.merge_hold()
        {
            // The candidate passed checks and was verified while a manual hold
            // parked the handoff. The release path starts a fresh bounded
            // window; keep the verified candidate until then.
            return;
        }
        let minutes = self.state.config.timeout_minutes;
        let summary = format!("Validation timed out after {minutes} minutes");
        let body = format!(
            "MergeSpan removed this pull request from the queue because validation timed out \
             after {minutes} minutes."
        );
        self.fail_active(summary, None, body, DequeueReason::TimedOut, None);
    }

    fn pump(&mut self) {
        if self.state.paused.is_some()
            || self.state.manual_pause.is_some()
            || self.state.active.is_some()
            || !self.state.pending_cleanup.is_empty()
        {
            return;
        }

        loop {
            let Some(&pr) = self.state.queue.first() else {
                return;
            };
            let Some(record) = self.state.pull_requests.get(&pr).cloned() else {
                self.state.queue.remove(0);
                continue;
            };
            if record.queue.is_none() {
                self.state.queue.remove(0);
                continue;
            }
            if !record.is_eligible(&self.state.config) {
                self.state.queue.remove(0);
                if let Some(current) = self.state.pull_requests.get_mut(&pr) {
                    current.queue = None;
                }
                // The engine may have replaced the config (for example the
                // queue label). The drop decision is unchanged; record the
                // terminal status so the comment does not stay stale.
                let removal = self.ineligible_removal(&record);
                self.record_removal(pr, removal);
                continue;
            }
            if record.base_sha.is_empty() {
                // Wait for an authoritative base-head observation.
                return;
            }

            let generation = record.generation;
            let head_sha = record.head_sha.clone();
            let base_sha = record.base_sha.clone();
            let base_ref = self.state.config.base.clone();
            let reuse = self.state.config.ci_mode == CiMode::PrAndQueue
                && !record
                    .queue
                    .is_some_and(|queue| queue.reuse_pr_head_disallowed);
            self.state.queue.remove(0);
            if let Some(record) = self.state.pull_requests.get_mut(&pr) {
                record.queue = None;
            }

            let branch = candidate_branch(pr);
            let (phase, summary) = if reuse {
                let id = self.emit(
                    pr,
                    generation,
                    Action::VerifyPullRequestHeadReuse {
                        branch: branch.clone(),
                        base_ref: base_ref.clone(),
                        base_sha: base_sha.clone(),
                        head_sha: head_sha.clone(),
                    },
                );
                (
                    CandidatePhase::ProvingReuse { command_id: id },
                    "Validating merge candidate",
                )
            } else {
                let id = self.emit(
                    pr,
                    generation,
                    Action::CreateCandidate {
                        branch: branch.clone(),
                        base_ref: base_ref.clone(),
                        base_sha: base_sha.clone(),
                        head_sha: head_sha.clone(),
                    },
                );
                (
                    CandidatePhase::Creating { command_id: id },
                    "Validating merge candidate",
                )
            };
            let mut active =
                ActiveCandidate::new(pr, generation, base_ref, head_sha.clone(), phase);
            active.base_sha = Some(base_sha);
            active.reuse_pr_head_disallowed = !reuse;
            self.state.active = Some(active);
            self.publish_check(
                pr,
                generation,
                &head_sha,
                CheckState::Validating,
                summary.to_owned(),
                None,
            );
            return;
        }
    }
}

fn check_state_matches_snapshot(check: &CheckState, snapshot: StatusState) -> bool {
    matches!(
        (check, snapshot),
        (CheckState::Queued { .. }, StatusState::Queued)
            | (CheckState::Validating, StatusState::Validating)
            | (CheckState::Success, StatusState::Merged)
            | (CheckState::Failure, StatusState::Removed)
    )
}

#[derive(Debug, PartialEq, Eq)]
enum CheckEvaluation {
    Pending,
    Ready,
    Failed {
        summary: String,
        details_url: Option<String>,
        name: String,
    },
}

fn evaluate_checks(
    required: &[String],
    candidate_sha: &str,
    checks: &[CheckObservation],
) -> CheckEvaluation {
    for name in required {
        let mut latest: Option<&CheckObservation> = None;
        for check in checks.iter().filter(|check| {
            check.name == *name
                && check.source == CheckSource::GitHubActions
                && check.head_sha == candidate_sha
        }) {
            match latest {
                None => latest = Some(check),
                Some(current) if check.started_at_ms > current.started_at_ms => {
                    latest = Some(check);
                }
                Some(current)
                    if check.started_at_ms == current.started_at_ms
                        && !is_failed(current)
                        && is_failed(check) =>
                {
                    latest = Some(check);
                }
                _ => {}
            }
        }
        let Some(check) = latest else {
            return CheckEvaluation::Pending;
        };
        match check.status {
            CheckStatus::Completed { conclusion } if conclusion.is_failure() => {
                return CheckEvaluation::Failed {
                    summary: format!("required check `{name}` failed"),
                    details_url: check.details_url.clone(),
                    name: name.clone(),
                };
            }
            CheckStatus::Completed { conclusion } if conclusion.is_success() => {}
            _ => return CheckEvaluation::Pending,
        }
    }
    CheckEvaluation::Ready
}

fn is_failed(check: &CheckObservation) -> bool {
    matches!(
        check.status,
        CheckStatus::Completed { conclusion } if conclusion.is_failure()
    )
}
