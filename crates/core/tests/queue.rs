use std::collections::BTreeSet;

use mergespan_core::{
    Action, CheckConclusion, CheckObservation, CheckSource, CheckState, CheckStatus,
    ChecksObservation, CiMode, Command, CommandId, CommandOutcome, CommandSettlement, Config,
    DequeueReason, Event, EventDetail, EventKind, EventSource, FailureKind, Generation, HeadActor,
    MergeReadinessObservation, ObservationActor, PrNumber, PrState, PullRequestObservation,
    QueueEvent, Sha, State, WorkflowOverlap, WorkflowPermissionEvidence, reduce,
};

const BASE: &str = "a1";

fn config() -> Config {
    Config {
        base: "main".into(),
        queue_label: "queue".into(),
        urgent_label: "urgent".into(),
        required_checks: vec!["ci".into()],
        timeout_minutes: 60,
        same_repo_only: false,
        ci_mode: CiMode::PrAndQueue,
    }
}

fn labels(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn pr_obs(number: PrNumber, head: &str, seq: u64) -> PullRequestObservation {
    PullRequestObservation {
        number,
        state: PrState::Open,
        draft: false,
        base_ref: "main".into(),
        base_repo_full_name: "owner/repo".into(),
        head_repo_full_name: "owner/repo".into(),
        head_sha: head.into(),
        base_sha: BASE.into(),
        labels: labels(&["queue"]),
        head_actor: HeadActor::Unknown,
        seq,
    }
}

fn with_labels(mut observation: PullRequestObservation, items: &[&str]) -> PullRequestObservation {
    observation.labels = labels(items);
    observation
}

struct Harness {
    state: State,
    commands: Vec<Command>,
    events: Vec<QueueEvent>,
}

impl Harness {
    fn new() -> Self {
        Self::with_config(config())
    }

    fn with_config(config: Config) -> Self {
        Self {
            state: State::new(config),
            commands: Vec::new(),
            events: Vec::new(),
        }
    }

    fn apply_raw(&mut self, event: Event) -> Vec<Command> {
        let transition = reduce(self.state.clone(), event);
        self.state = transition.state;
        self.commands.extend(transition.commands.iter().cloned());
        self.events.extend(transition.events);
        transition.commands
    }

    /// Legacy tests exercise ordinary candidates. In pr_and_queue the first
    /// queue-front command is now a reuse proof; settle it as unproven here so
    /// existing tests keep asserting the ordinary candidate path. Reuse tests
    /// use [`Self::apply_raw`] to see the proof itself.
    fn apply(&mut self, event: Event) -> Vec<Command> {
        let mut all = self.apply_raw(event);
        let mut latest = all.clone();
        while let Some(proof) = find_action(&latest, |action| {
            matches!(action, Action::VerifyPullRequestHeadReuse { .. })
        }) {
            let id = proof.id;
            latest = self.apply_raw(Event::CommandSettled(CommandSettlement {
                command_id: id,
                at_ms: 0,
                outcome: CommandOutcome::PullRequestHeadReuseUnavailable,
            }));
            all.extend(latest.iter().cloned());
        }
        all
    }

    /// Apply one event and return only the events it produced.
    fn apply_events(&mut self, event: Event) -> Vec<QueueEvent> {
        let transition = reduce(self.state.clone(), event);
        self.state = transition.state;
        self.commands.extend(transition.commands.iter().cloned());
        let events = transition.events;
        self.events.extend(events.iter().cloned());
        events
    }

    fn observe(&mut self, observation: PullRequestObservation) -> Vec<Command> {
        self.apply(Event::PullRequestObserved(observation))
    }

    fn settle(
        &mut self,
        command_id: CommandId,
        at_ms: u64,
        outcome: CommandOutcome,
    ) -> Vec<Command> {
        self.apply(Event::CommandSettled(CommandSettlement {
            command_id,
            at_ms,
            outcome,
        }))
    }

    fn timer(&mut self, now_ms: u64) -> Vec<Command> {
        self.apply(Event::Timer { now_ms })
    }

    fn active(&self) -> &mergespan_core::ActiveCandidate {
        self.state.active.as_ref().expect("active candidate")
    }

    fn record(&self, pr: PrNumber) -> &mergespan_core::TrackedPullRequest {
        self.state
            .pull_requests
            .get(&pr)
            .expect("tracked pull request")
    }
}

fn find_action<F>(commands: &[Command], predicate: F) -> Option<&Command>
where
    F: Fn(&Action) -> bool,
{
    commands.iter().find(|command| predicate(&command.action))
}

fn create_command(commands: &[Command]) -> &Command {
    find_action(commands, |action| {
        matches!(action, Action::CreateCandidate { .. })
    })
    .expect("create candidate command")
}

fn cleanup_commands(commands: &[Command]) -> Vec<&Command> {
    commands
        .iter()
        .filter(|command| matches!(command.action, Action::CleanupCandidate { .. }))
        .collect()
}

fn remove_label_command(commands: &[Command]) -> &Command {
    find_action(commands, |action| {
        matches!(action, Action::RemoveLabel { .. })
    })
    .expect("remove label command")
}

fn comment_commands(commands: &[Command]) -> Vec<&Command> {
    commands
        .iter()
        .filter(|command| matches!(command.action, Action::Comment { .. }))
        .collect()
}

fn check_states(commands: &[Command]) -> Vec<CheckState> {
    commands
        .iter()
        .filter_map(|command| match &command.action {
            Action::PublishCheckRun { state, .. } => Some(state.clone()),
            _ => None,
        })
        .collect()
}

fn check_summaries(commands: &[Command]) -> Vec<String> {
    commands
        .iter()
        .filter_map(|command| match &command.action {
            Action::PublishCheckRun { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .collect()
}

fn verify_command(commands: &[Command]) -> Option<&Command> {
    find_action(commands, |action| {
        matches!(action, Action::VerifyMergeReadiness { .. })
    })
}

fn merge_command(commands: &[Command]) -> Option<&Command> {
    find_action(commands, |action| {
        matches!(action, Action::MergePullRequest { .. })
    })
}

fn assert_no_merge(commands: &[Command]) {
    assert!(
        merge_command(commands).is_none(),
        "checks alone must never emit a merge"
    );
}

#[derive(Clone, Debug)]
struct Started {
    pr: PrNumber,
    head_sha: Sha,
    generation: Generation,
    base_sha: Sha,
    candidate_sha: Sha,
    candidate_tree_sha: Sha,
    create_id: CommandId,
}

fn start_candidate(
    harness: &mut Harness,
    pr: PrNumber,
    head: &str,
    candidate: &str,
    tree: &str,
) -> Started {
    let mut observation = pr_obs(pr, head, 1);
    observation.labels = [harness.state.config.queue_label.clone()].into();
    let commands = harness.observe(observation);
    let create = create_command(&commands).clone();
    let base_sha = match &create.action {
        Action::CreateCandidate { base_sha, .. } => base_sha.clone(),
        _ => unreachable!(),
    };
    let generation = create.generation;
    harness.settle(
        create.id,
        1_000,
        CommandOutcome::CandidateCreated {
            base_sha: base_sha.clone(),
            candidate_sha: candidate.into(),
            candidate_tree_sha: tree.into(),
        },
    );
    Started {
        pr,
        head_sha: head.into(),
        generation,
        base_sha,
        candidate_sha: candidate.into(),
        candidate_tree_sha: tree.into(),
        create_id: create.id,
    }
}

fn check(
    name: &str,
    head_sha: &str,
    conclusion: CheckConclusion,
    started_at_ms: u64,
    details_url: Option<&str>,
) -> CheckObservation {
    CheckObservation {
        name: name.into(),
        head_sha: head_sha.into(),
        source: CheckSource::GitHubActions,
        started_at_ms,
        status: CheckStatus::Completed { conclusion },
        details_url: details_url.map(str::to_owned),
    }
}

fn pass_checks(harness: &mut Harness, started: &Started, seq: u64) -> Option<CommandId> {
    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: started.pr,
        generation: started.generation,
        candidate_sha: started.candidate_sha.clone(),
        checks: vec![check(
            "ci",
            &started.candidate_sha,
            CheckConclusion::Success,
            10,
            None,
        )],
        seq,
    }));
    assert_no_merge(&commands);
    verify_command(&commands).map(|command| command.id)
}

fn ready_observation(
    started: &Started,
    request_id: CommandId,
    seq: u64,
) -> MergeReadinessObservation {
    MergeReadinessObservation {
        request_id,
        pr: started.pr,
        generation: started.generation,
        pull_request: pr_obs(started.pr, &started.head_sha, seq),
        base_sha: started.base_sha.clone(),
        candidate_ref_sha: started.candidate_sha.clone(),
        candidate_tree_sha: started.candidate_tree_sha.clone(),
    }
}

fn merge_success(harness: &mut Harness, started: &Started, command: &Command) -> Vec<Command> {
    harness.settle(
        command.id,
        2_000,
        CommandOutcome::PullRequestMerged {
            merge_sha: "m1".into(),
            parent_sha: started.base_sha.clone(),
            tree_sha: started.candidate_tree_sha.clone(),
        },
    )
}

fn acknowledge_cleanup(harness: &mut Harness, commands: &[Command]) -> Vec<Command> {
    let mut emitted = Vec::new();
    for command in cleanup_commands(commands) {
        emitted.extend(harness.settle(command.id, 3_000, CommandOutcome::CandidateCleaned));
    }
    emitted
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[test]
fn config_parses_confirmed_migration_schema() {
    let parsed = Config::from_toml(
        r#"
base = "main"
queue_label = "queue"
urgent_label = "urgent"
required_checks = ["ci", "build"]
timeout_minutes = 15
same_repo_only = true
"#,
    )
    .expect("valid config");
    assert_eq!(parsed.base, "main");
    assert_eq!(parsed.queue_label, "queue");
    assert_eq!(parsed.urgent_label, "urgent");
    assert_eq!(parsed.required_checks, vec!["ci", "build"]);
    assert_eq!(parsed.timeout_minutes, 15);
    assert!(parsed.same_repo_only);
}

#[test]
fn config_applies_documented_defaults() {
    let parsed = Config::from_toml(r#"required_checks = ["ci"]"#).expect("defaults");
    assert_eq!(parsed.base, "main");
    assert_eq!(parsed.queue_label, "queue");
    assert_eq!(parsed.urgent_label, "urgent");
    assert_eq!(parsed.timeout_minutes, 60);
    assert!(!parsed.same_repo_only);
    assert_eq!(parsed.ci_mode, CiMode::PrAndQueue);
}

#[test]
fn config_parses_both_ci_modes_with_snake_case_values() {
    let pr_and_queue = Config::from_toml("required_checks = [\"ci\"]\nci_mode = \"pr_and_queue\"")
        .expect("explicit default mode");
    assert_eq!(pr_and_queue.ci_mode, CiMode::PrAndQueue);

    let queue_only = Config::from_toml("required_checks = [\"ci\"]\nci_mode = \"queue_only\"")
        .expect("queue-only mode");
    assert_eq!(queue_only.ci_mode, CiMode::QueueOnly);
    assert!(queue_only.validate().is_ok());
    assert!(Config::from_toml("required_checks = []\nci_mode = \"queue_only\"").is_err());
}

#[test]
fn config_rejects_unknown_ci_mode_with_the_allowed_values() {
    for value in ["queue-only", "QueueOnly", "queue"] {
        let error = Config::from_toml(&format!(
            "required_checks = [\"ci\"]\nci_mode = \"{value}\""
        ))
        .expect_err("only the documented snake_case values are accepted");
        let message = error.to_string();
        assert!(message.contains("ci_mode"), "{message}");
        assert!(message.contains("pr_and_queue"), "{message}");
        assert!(message.contains("queue_only"), "{message}");
    }
}

#[test]
fn inferred_config_uses_safe_defaults_and_requires_checks() {
    let inferred = Config::inferred("release", vec!["ci".into()]);
    assert_eq!(inferred.base, "release");
    assert_eq!(inferred.queue_label, "queue");
    assert_eq!(inferred.urgent_label, "urgent");
    assert_eq!(inferred.required_checks, vec!["ci"]);
    assert_eq!(inferred.timeout_minutes, 60);
    assert!(inferred.same_repo_only);
    assert_eq!(inferred.ci_mode, CiMode::PrAndQueue);
    assert!(inferred.validate().is_ok());
    assert!(Config::inferred("main", Vec::new()).validate().is_err());
}

#[test]
fn config_rejects_unsafe_settings() {
    assert!(Config::from_toml("required_checks = []").is_err());
    assert!(
        Config::from_toml(
            r#"
queue_label = "same"
urgent_label = "same"
required_checks = ["ci"]
"#
        )
        .is_err()
    );
    assert!(Config::from_toml("required_checks = [\"ci\"]\ntimeout_minutes = 0").is_err());
}

#[test]
fn config_collects_unknown_top_level_fields_with_optional_suggestions() {
    let (parsed, warnings) = Config::from_toml_with_warnings(
        r#"
required_checks = ["ci"]
requird_checks = ["lint"]
future_option = true

[future_table]
enabled = true
"#,
    )
    .expect("unknown top-level settings are ignored");

    assert_eq!(parsed.required_checks, vec!["ci"]);
    let names: Vec<&str> = warnings
        .iter()
        .map(|warning| warning.field.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["future_option", "future_table", "requird_checks"]
    );

    let typo = warnings
        .iter()
        .find(|warning| warning.field == "requird_checks")
        .expect("typo warning");
    assert_eq!(typo.suggestion.as_deref(), Some("required_checks"));
    let future = warnings
        .iter()
        .find(|warning| warning.field == "future_option")
        .expect("future option warning");
    assert_eq!(future.suggestion, None);
}

#[test]
fn config_unknown_fields_alone_do_not_invalidate_the_config() {
    let parsed = Config::from_toml(
        "required_checks = [\"ci\"]\nfuture_option = true\nlegacy_label = \"old\"\n",
    )
    .expect("unknown top-level settings stay non-blocking");
    assert_eq!(parsed.required_checks, vec!["ci"]);
    assert_eq!(parsed.queue_label, "queue");
}

#[test]
fn config_accepts_typed_u64_values_and_ignores_unknown_integers() {
    let (parsed, warnings) = Config::from_toml_with_warnings(
        "required_checks = [\"ci\"]\n\
         timeout_minutes = 9223372036854775808\n\
         future_option = 18446744073709551615\n",
    )
    .expect("typed u64 values stay valid");
    assert_eq!(parsed.timeout_minutes, 9223372036854775808);
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].field, "future_option");
}

#[test]
fn config_warnings_survive_typed_failures_but_not_syntax_errors() {
    let warnings = Config::warnings_from_toml("requird_checks = [\"ci\"]\n");
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0].field, "requird_checks");
    assert_eq!(warnings[0].suggestion.as_deref(), Some("required_checks"));

    assert!(Config::warnings_from_toml("required_checks = [\n").is_empty());
}

#[test]
fn config_min_version_accepts_lower_equal_and_ignores_build_metadata() {
    Config::from_toml("required_checks = [\"ci\"]\nmin_version = \"0.0.1\"")
        .expect("an older minimum is satisfied");
    let current = env!("CARGO_PKG_VERSION");
    Config::from_toml(&format!(
        "required_checks = [\"ci\"]\nmin_version = \"{current}+build.9\""
    ))
    .expect("build metadata does not affect semver precedence");
}

#[test]
fn config_min_version_above_the_running_version_fails_with_both_versions() {
    let error = Config::from_toml("required_checks = [\"ci\"]\nmin_version = \"999.0.0\"\n")
        .expect_err("a newer minimum must fail closed");
    let message = error.to_string();
    assert!(message.contains("min_version"), "{message}");
    assert!(message.contains("999.0.0"), "{message}");
    assert!(message.contains(env!("CARGO_PKG_VERSION")), "{message}");
}

#[test]
fn config_min_version_requires_a_strict_semver_string() {
    for source in [
        "required_checks = [\"ci\"]\nmin_version = \"v0.2.0\"\n",
        "required_checks = [\"ci\"]\nmin_version = \"0.2\"\n",
        "required_checks = [\"ci\"]\nmin_version = 2\n",
    ] {
        let error = Config::from_toml(source).expect_err("invalid minimum must fail closed");
        let message = error.to_string();
        assert!(message.contains("min_version"), "{message}");
    }
}

#[test]
fn config_min_version_is_parse_only() {
    let (parsed, warnings) =
        Config::from_toml_with_warnings("required_checks = [\"ci\"]\nmin_version = \"0.0.1\"\n")
            .expect("valid minimum");
    assert!(warnings.is_empty(), "min_version is a known key");
    let encoded = toml::to_string(&parsed).expect("config serializes");
    assert!(
        !encoded.contains("min_version"),
        "checkpoints must not gain a parse-only field: {encoded}"
    );
}

// ---------------------------------------------------------------------------
// Enqueue and candidate creation
// ---------------------------------------------------------------------------

#[test]
fn enqueue_requires_label_draft_base_and_same_repo_rules() {
    let mut harness = Harness::new();

    harness.observe(with_labels(pr_obs(1, "b1", 1), &[]));
    assert!(harness.state.pull_requests.is_empty());

    harness.observe({
        let mut observation = pr_obs(2, "b2", 1);
        observation.draft = true;
        observation
    });
    assert!(harness.state.active.is_none());

    harness.observe({
        let mut observation = pr_obs(3, "b3", 1);
        observation.base_ref = "release".into();
        observation
    });
    assert!(harness.state.active.is_none());

    let mut fork_config = config();
    fork_config.same_repo_only = true;
    let mut fork_harness = Harness::with_config(fork_config);
    fork_harness.observe({
        let mut observation = pr_obs(4, "b4", 1);
        observation.head_repo_full_name = "someone/fork".into();
        observation
    });
    assert!(fork_harness.state.active.is_none());

    let commands = harness.observe(pr_obs(5, "b5", 1));
    let create = create_command(&commands);
    assert_eq!(
        create.action,
        Action::CreateCandidate {
            branch: "mergespan/queue/5".into(),
            base_ref: "main".into(),
            base_sha: BASE.into(),
            head_sha: "b5".into(),
        }
    );
    assert_eq!(create.generation, 1);
    assert!(harness.state.queue.is_empty());
    assert_eq!(harness.active().generation, 1);
    assert_eq!(harness.active().pr_head_sha, "b5");
    assert_eq!(harness.active().base_sha.as_deref(), Some(BASE));
    assert!(check_states(&commands).contains(&CheckState::Validating));
}

#[test]
fn same_repo_only_false_allows_forks() {
    let mut harness = Harness::new();
    harness.observe({
        let mut observation = pr_obs(9, "b9", 1);
        observation.head_repo_full_name = "someone/fork".into();
        observation
    });
    assert_eq!(harness.active().pr, 9);
}

#[test]
fn candidate_creation_records_exact_abc_and_tree() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 7, "b7", "c7", "tree7");

    let active = harness.active();
    assert_eq!(active.pr, 7);
    assert_eq!(active.pr_head_sha, "b7");
    assert_eq!(active.base_sha.as_deref(), Some("a1"));
    assert_eq!(active.candidate_sha.as_deref(), Some("c7"));
    assert_eq!(active.candidate_tree_sha.as_deref(), Some("tree7"));
    assert_eq!(active.validation_started_at_ms, Some(1_000));
    assert!(matches!(
        active.phase,
        mergespan_core::CandidatePhase::Validating
    ));

    let commands = harness
        .commands
        .iter()
        .filter(|command| {
            matches!(
                command.action,
                Action::VerifyCandidateChecks { candidate_sha: ref sha } if sha == "c7"
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(commands.len(), 1);
    // The reuse proof is settled as unproven before the candidate command, so
    // the legacy helper no longer sees command id 1 here.
    assert!(started.create_id > 1);
}

#[test]
fn pr_head_reuse_proof_hands_off_to_guarded_merge_with_reuse_only_cleanup() {
    let mut harness = Harness::new();
    let commands = harness.apply_raw(Event::PullRequestObserved(pr_obs(70, "b70", 1)));
    let proof = find_action(&commands, |action| {
        matches!(action, Action::VerifyPullRequestHeadReuse { .. })
    })
    .expect("reuse proof")
    .clone();
    assert_eq!(
        proof.action,
        Action::VerifyPullRequestHeadReuse {
            branch: "mergespan/queue/70".into(),
            base_ref: "main".into(),
            base_sha: BASE.into(),
            head_sha: "b70".into(),
        }
    );
    assert!(create_command_or_none(&commands).is_none());
    assert!(cleanup_commands(&commands).is_empty());
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::ProvingReuse { command_id } if command_id == proof.id
    ));

    let commands = harness.apply_raw(Event::CommandSettled(CommandSettlement {
        command_id: proof.id,
        at_ms: 1_000,
        outcome: CommandOutcome::PullRequestHeadReusable {
            base_sha: BASE.into(),
            head_sha: "b70".into(),
            head_tree_sha: "t70".into(),
        },
    }));
    let merge = merge_command(&commands).expect("guarded merge").clone();
    assert_eq!(
        merge.action,
        Action::MergePullRequest {
            branch: "mergespan/queue/70".into(),
            head_sha: "b70".into(),
            base_sha: BASE.into(),
            candidate_sha: "b70".into(),
            candidate_tree_sha: "t70".into(),
            validation_deadline_at_ms: Some(1_000 + 60 * 60_000),
            reuse_pr_head: true,
        }
    );
    assert!(cleanup_commands(&commands).is_empty());
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::PreparingMerge { command_id } if command_id == merge.id
    ));

    let commands = harness.apply_raw(Event::CommandSettled(CommandSettlement {
        command_id: merge.id,
        at_ms: 2_000,
        outcome: CommandOutcome::PullRequestMerged {
            merge_sha: "m70".into(),
            parent_sha: BASE.into(),
            tree_sha: "t70".into(),
        },
    }));
    assert!(harness.state.active.is_none());
    assert!(check_states(&commands).contains(&CheckState::Success));
    assert!(
        check_summaries(&commands)
            .iter()
            .any(|summary| summary.contains("Reused the pull request head checks"))
    );
    let cleanup = cleanup_commands(&commands);
    assert_eq!(cleanup.len(), 1);
    assert!(matches!(
        cleanup[0].action,
        Action::CleanupCandidate {
            candidate_sha: None,
            reuse_pr_head: true,
            ..
        }
    ));
}

#[test]
fn pr_head_reuse_unavailable_builds_candidate_without_a_ref_cleanup() {
    let mut harness = Harness::new();
    let commands = harness.apply_raw(Event::PullRequestObserved(pr_obs(71, "b71", 1)));
    let proof = find_action(&commands, |action| {
        matches!(action, Action::VerifyPullRequestHeadReuse { .. })
    })
    .expect("reuse proof")
    .clone();
    let commands = harness.apply_raw(Event::CommandSettled(CommandSettlement {
        command_id: proof.id,
        at_ms: 1_000,
        outcome: CommandOutcome::PullRequestHeadReuseUnavailable,
    }));
    let create = create_command(&commands);
    assert!(matches!(
        create.action,
        Action::CreateCandidate { ref head_sha, .. } if head_sha == "b71"
    ));
    assert!(cleanup_commands(&commands).is_empty());
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::Creating { command_id } if command_id == create.id
    ));
    assert!(!harness.active().reuse_pr_head);
    assert!(harness.active().reuse_pr_head_disallowed);
}

#[test]
fn reuse_final_unavailable_before_green_rebuilds_and_retires_only_local_intent() {
    let mut harness = Harness::new();
    let commands = harness.apply_raw(Event::PullRequestObserved(pr_obs(72, "b72", 1)));
    let proof = find_action(&commands, |action| {
        matches!(action, Action::VerifyPullRequestHeadReuse { .. })
    })
    .expect("reuse proof")
    .clone();
    let commands = harness.apply_raw(Event::CommandSettled(CommandSettlement {
        command_id: proof.id,
        at_ms: 1_000,
        outcome: CommandOutcome::PullRequestHeadReusable {
            base_sha: BASE.into(),
            head_sha: "b72".into(),
            head_tree_sha: "t72".into(),
        },
    }));
    let merge = merge_command(&commands).expect("reuse merge").clone();
    let commands = harness.apply_raw(Event::CommandSettled(CommandSettlement {
        command_id: merge.id,
        at_ms: 2_000,
        outcome: CommandOutcome::PullRequestHeadReuseUnavailable,
    }));
    let cleanup = cleanup_commands(&commands);
    assert_eq!(cleanup.len(), 1);
    assert!(matches!(
        cleanup[0].action,
        Action::CleanupCandidate {
            candidate_sha: None,
            reuse_pr_head: true,
            ..
        }
    ));
    let create = create_command(&commands);
    assert!(cleanup[0].id < create.id);
    assert!(!harness.active().reuse_pr_head);
    assert!(harness.active().reuse_pr_head_disallowed);
    assert!(harness.state.pending_cleanup.contains_key(&cleanup[0].id));
}

#[test]
fn reuse_parent_mismatch_after_put_pauses_and_fails_the_gate() {
    // The reducer, not only the direct engine command call, must turn a
    // post-preflight parent mismatch on a reused head into a pause and a
    // visible failed gate. The merge is already committed by GitHub; the
    // queue must never report it as matched success.
    let mut harness = Harness::new();
    let commands = harness.apply_raw(Event::PullRequestObserved(pr_obs(75, "b75", 1)));
    let proof = find_action(&commands, |action| {
        matches!(action, Action::VerifyPullRequestHeadReuse { .. })
    })
    .expect("reuse proof")
    .clone();
    let commands = harness.apply_raw(Event::CommandSettled(CommandSettlement {
        command_id: proof.id,
        at_ms: 1_000,
        outcome: CommandOutcome::PullRequestHeadReusable {
            base_sha: BASE.into(),
            head_sha: "b75".into(),
            head_tree_sha: "t75".into(),
        },
    }));
    let merge = merge_command(&commands).expect("reuse merge").clone();

    let event_mark = harness.events.len();
    let commands = harness.apply_raw(Event::CommandSettled(CommandSettlement {
        command_id: merge.id,
        at_ms: 2_000,
        outcome: CommandOutcome::PullRequestMerged {
            merge_sha: "m75".into(),
            parent_sha: "f75".into(),
            tree_sha: "t75".into(),
        },
    }));
    let events = &harness.events[event_mark..];

    assert!(harness.state.active.is_none());
    let pause = harness.state.paused.as_ref().expect("paused queue");
    assert_eq!(pause.reason, mergespan_core::PauseReason::PostMergeMismatch);
    assert_eq!(pause.pr, Some(75));
    assert_eq!(
        pause
            .expected
            .as_ref()
            .map(|expected| expected.parent.as_str()),
        Some(BASE)
    );
    assert_eq!(
        pause.actual.as_ref().map(|actual| actual.parent.as_str()),
        Some("f75")
    );
    assert_eq!(kinds(events), vec![EventKind::Merged, EventKind::Paused]);
    assert!(matches!(
        &events[0].detail,
        EventDetail::Merged { matched: false, .. }
    ));
    assert!(check_states(&commands).contains(&CheckState::Failure));
    assert!(
        check_summaries(&commands)
            .iter()
            .any(|summary| summary.contains("Post-merge verification failed"))
    );
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert!(matches!(
        cleanup_commands(&commands)[0].action,
        Action::CleanupCandidate {
            candidate_sha: None,
            reuse_pr_head: true,
            ..
        }
    ));
    assert!(comment_commands(&commands).len() == 1);
}

#[test]
fn stale_reuse_merge_keeps_ordinary_path_until_a_base_refresh() {
    let mut harness = Harness::new();
    let commands = harness.apply_raw(Event::PullRequestObserved(pr_obs(73, "b73", 1)));
    let proof = find_action(&commands, |action| {
        matches!(action, Action::VerifyPullRequestHeadReuse { .. })
    })
    .expect("reuse proof")
    .clone();
    let commands = harness.apply_raw(Event::CommandSettled(CommandSettlement {
        command_id: proof.id,
        at_ms: 1_000,
        outcome: CommandOutcome::PullRequestHeadReusable {
            base_sha: BASE.into(),
            head_sha: "b73".into(),
            head_tree_sha: "t73".into(),
        },
    }));
    let merge = merge_command(&commands).expect("reuse merge").clone();
    let commands = harness.apply_raw(Event::CommandSettled(CommandSettlement {
        command_id: merge.id,
        at_ms: 2_000,
        outcome: CommandOutcome::Failed {
            kind: FailureKind::Stale,
            message: "head moved before PUT".into(),
        },
    }));
    assert!(cleanup_commands(&commands).iter().all(|command| matches!(
        command.action,
        Action::CleanupCandidate {
            reuse_pr_head: true,
            ..
        }
    )));
    assert!(
        harness
            .record(73)
            .queue
            .is_some_and(|queue| queue.reuse_pr_head_disallowed)
    );

    let commands = acknowledge_cleanup(&mut harness, &commands);
    assert!(
        find_action(&commands, |action| matches!(
            action,
            Action::VerifyPullRequestHeadReuse { .. }
        ))
        .is_none(),
        "the requeued generation must stay ordinary"
    );
    assert_eq!(create_command(&commands).pr, 73);
    let next_create = create_command(&commands).clone();

    // The ordinary rebuild is active on the old base. An authoritative base
    // move requeues it, but the discarded proof must stay discarded: the next
    // action builds a candidate at the fresh base instead of re-proving the
    // same head against a new ancestor.
    let mut moved = pr_obs(73, "b73", 2);
    moved.base_sha = "a2".into();
    let commands = harness.apply_raw(Event::PullRequestObserved(moved));
    assert!(cleanup_commands(&commands).iter().all(|command| matches!(
        command.action,
        Action::CleanupCandidate {
            reuse_pr_head: false,
            ..
        }
    )));
    assert!(
        harness
            .record(73)
            .queue
            .is_some_and(|queue| queue.reuse_pr_head_disallowed),
        "a base refresh must not resurrect the discarded reuse proof"
    );

    // The same PR is at the queue front again. Acknowledge the ordinary
    // cleanup and observe the next action: it is a creation at a2, never a
    // second reuse probe.
    let commands = acknowledge_cleanup(&mut harness, &commands);
    assert!(
        find_action(&commands, |action| matches!(
            action,
            Action::VerifyPullRequestHeadReuse { .. }
        ))
        .is_none(),
        "no re-probe until a new queue entry"
    );
    let rebuilt = create_command(&commands);
    assert!(rebuilt.id > next_create.id);
    assert!(matches!(
        rebuilt.action,
        Action::CreateCandidate { ref base_sha, .. } if base_sha == "a2"
    ));
}

#[test]
fn queue_only_never_emits_the_reuse_proof() {
    let mut config = config();
    config.ci_mode = CiMode::QueueOnly;
    let mut harness = Harness::with_config(config);
    let commands = harness.apply_raw(Event::PullRequestObserved(pr_obs(74, "b74", 1)));
    assert!(
        find_action(&commands, |action| {
            matches!(action, Action::VerifyPullRequestHeadReuse { .. })
        })
        .is_none()
    );
    assert_eq!(create_command(&commands).pr, 74);
}

#[test]
fn candidate_created_from_wrong_base_fails_closed() {
    let mut harness = Harness::new();
    let commands = harness.observe(pr_obs(8, "b8", 1));
    let create = create_command(&commands).clone();
    let commands = harness.settle(
        create.id,
        1_000,
        CommandOutcome::CandidateCreated {
            base_sha: "wrong-base".into(),
            candidate_sha: "c8".into(),
            candidate_tree_sha: "t8".into(),
        },
    );
    assert!(harness.state.active.is_none());
    assert_eq!(cleanup_commands(&commands).len(), 1);
    let remove = remove_label_command(&commands);
    assert_eq!(
        remove.action,
        Action::RemoveLabel {
            label: "queue".into()
        }
    );
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("did not match the exact base commit"));
    assert_no_merge(&commands);
}

// ---------------------------------------------------------------------------
// Checks
// ---------------------------------------------------------------------------

#[test]
fn required_checks_must_be_actions_results_on_the_candidate_sha() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 10, "b10", "c10", "t10");

    let mut other_source = check("ci", "c10", CheckConclusion::Success, 1, None);
    other_source.source = CheckSource::Other;
    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 10,
        generation: started.generation,
        candidate_sha: "c10".into(),
        checks: vec![other_source],
        seq: 1,
    }));
    assert!(verify_command(&commands).is_none());

    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 10,
        generation: started.generation,
        candidate_sha: "c10".into(),
        checks: vec![check(
            "ci",
            "not-the-candidate",
            CheckConclusion::Success,
            1,
            None,
        )],
        seq: 2,
    }));
    assert!(verify_command(&commands).is_none());

    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 10,
        generation: started.generation + 1,
        candidate_sha: "c10".into(),
        checks: vec![check("ci", "c10", CheckConclusion::Success, 1, None)],
        seq: 3,
    }));
    assert!(verify_command(&commands).is_none());

    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 10,
        generation: started.generation,
        candidate_sha: "c10".into(),
        checks: vec![CheckObservation {
            name: "ci".into(),
            head_sha: "c10".into(),
            source: CheckSource::GitHubActions,
            started_at_ms: 4,
            status: CheckStatus::InProgress,
            details_url: None,
        }],
        seq: 4,
    }));
    assert!(verify_command(&commands).is_none());

    let verify_id = pass_checks(&mut harness, &started, 5).expect("freshness request");
    assert!(verify_id > 0);
    assert_no_merge(&harness.commands);
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::Verifying { .. }
    ));
}

#[test]
fn check_failure_dequeues_comments_with_link_and_waits_for_acks() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 11, "b11", "c11", "t11");

    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 11,
        generation: started.generation,
        candidate_sha: "c11".into(),
        checks: vec![check(
            "ci",
            "c11",
            CheckConclusion::Failure,
            1,
            Some("https://ci.example/run/1"),
        )],
        seq: 1,
    }));

    assert!(harness.state.active.is_none());
    assert_eq!(cleanup_commands(&commands).len(), 1);
    let remove = remove_label_command(&commands);
    assert_eq!(
        remove.action,
        Action::RemoveLabel {
            label: "queue".into()
        }
    );
    assert_eq!(harness.record(11).unlabel_pending, Some(remove.id));

    let comments = comment_commands(&commands);
    assert_eq!(comments.len(), 1);
    let Action::Comment { body, .. } = &comments[0].action else {
        unreachable!()
    };
    assert!(body.contains("required check `ci` failed"));
    assert!(body.contains("https://ci.example/run/1"));
    assert_eq!(
        body,
        "MergeSpan removed this pull request from the queue because a required check \
         failed.\n\n- required check `ci` failed: https://ci.example/run/1\n\nFix the \
         failure, then add the `queue` label again.",
        "without base evidence the legacy comment must be byte-for-byte unchanged"
    );

    let (failure_details, failure_title, failure_summary) = commands
        .iter()
        .find_map(|command| match &command.action {
            Action::PublishCheckRun {
                state: CheckState::Failure,
                details_url,
                title,
                summary,
                ..
            } => Some((details_url.clone(), title.clone(), summary.clone())),
            _ => None,
        })
        .expect("failure check");
    assert_eq!(failure_details.as_deref(), Some("https://ci.example/run/1"));
    assert_eq!(
        failure_title.as_deref(),
        Some("Removed: required check `ci` failed"),
        "the check title is the canonical one-line state and reason"
    );
    assert!(
        failure_summary.contains("### MergeSpan: Removed: required check \\`ci\\` failed")
            && failure_summary.contains("https://ci.example/run/1"),
        "the check summary is the same rendered surface as the status comment: {failure_summary}"
    );
    assert_no_merge(&commands);

    let old_generation = started.generation;
    harness.settle(remove.id, 2_000, CommandOutcome::Completed);
    let commands = harness.observe(pr_obs(11, "b11", 2));
    assert!(create_command_or_none(&commands).is_none());
    // Re-enqueued, but the previous candidate branch is still being cleaned.
    assert!(harness.state.queue.contains(&11));
    assert!(harness.state.active.is_none());
    assert!(harness.state.pending_cleanup.len() == 1);
    assert!(harness.record(11).generation > old_generation);

    let cleanup_id = *harness.state.pending_cleanup.keys().next().unwrap();
    let commands = harness.settle(cleanup_id, 3_000, CommandOutcome::CandidateCleaned);
    let create = create_command(&commands);
    assert!(matches!(
        create.action,
        Action::CreateCandidate { ref branch, .. } if branch == "mergespan/queue/11"
    ));
    assert!(create.generation > old_generation);
}

// ---------------------------------------------------------------------------
// Timeout and conflict
// ---------------------------------------------------------------------------

#[test]
fn timeout_dequeues_and_removes_label() {
    let mut harness = Harness::new();
    let _started = start_candidate(&mut harness, 12, "b12", "c12", "t12");

    let commands = harness.timer(1_000 + 60 * 60_000 - 1);
    assert!(commands.is_empty());
    assert!(harness.state.active.is_some());

    let commands = harness.timer(1_000 + 60 * 60_000);
    assert!(harness.state.active.is_none());
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert_eq!(remove_label_command(&commands).generation, 1);
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("timed out after 60 minutes"));
    assert!(
        check_summaries(&commands)
            .iter()
            .any(|summary| summary.contains("timed out after 60 minutes"))
    );
}

#[test]
fn merge_conflict_dequeues_without_auto_retry() {
    let mut harness = Harness::new();
    let commands = harness.observe(pr_obs(13, "b13", 1));
    let create = create_command(&commands).clone();
    let commands = harness.settle(
        create.id,
        1_000,
        CommandOutcome::Failed {
            kind: FailureKind::MergeConflict,
            message: "conflict".into(),
        },
    );

    assert!(harness.state.active.is_none());
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert_eq!(
        remove_label_command(&commands).action,
        Action::RemoveLabel {
            label: "queue".into()
        }
    );
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("conflicts with the base branch"));
    assert!(body.contains("conflict"));
    assert!(
        check_summaries(&commands)
            .iter()
            .any(|summary| summary.contains("Merge conflict while building candidate: conflict"))
    );
    assert_no_merge(&commands);
}

#[test]
fn workflow_permission_refusal_dequeues_with_shared_actionable_detail_and_cleanup() {
    let mut harness = Harness::new();
    let commands = harness.observe(pr_obs(73, "b73", 1));
    let create = create_command(&commands).clone();
    let evidence = WorkflowPermissionEvidence {
        refused_path: ".github/workflows/verify.yml".into(),
        behind_by: Some(2),
        overlap: WorkflowOverlap::Confirmed,
        overlapping_workflows: vec![".github/workflows/verify.yml".into()],
    };
    let commands = harness.settle(
        create.id,
        1_000,
        CommandOutcome::WorkflowPermissionRefused {
            branch: Some("mergespan/queue/73".into()),
            evidence,
        },
    );

    assert!(harness.state.active.is_none());
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert_eq!(
        remove_label_command(&commands).action,
        Action::RemoveLabel {
            label: "queue".into()
        }
    );
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    for expected in [
        "workflow-permission grounds",
        ".github/workflows/verify.yml",
        "2 commits behind the `main` base",
        "confirmed overlaps",
        "```sh\ngit fetch origin && git merge 'origin/main'\n```",
        "add the `queue` label again",
        "Synchronizing the branch is a workaround",
        "approved Workflows write access and has accepted it",
    ] {
        assert!(body.contains(expected), "missing {expected:?} in {body}");
    }
    assert!(!body.contains("No need to grant"));
    assert!(!body.contains("GitHub response:"));
    assert!(!body.contains("conflicts with the base branch"));

    let summaries = check_summaries(&commands);
    assert!(
        summaries.iter().any(|summary| {
            summary.contains("Workflow permission refusal:")
                && summary.contains(".github/workflows/verify.yml")
                && summary.contains("2 commits behind the `main` base")
                && summary.contains("```sh\ngit fetch origin && git merge 'origin/main'\n```")
                && summary.contains("Synchronizing the branch is a workaround")
                && !summary.contains("GitHub response:")
        }),
        "{summaries:?}"
    );

    let dequeued = harness
        .events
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
        other => panic!("unexpected detail: {other:?}"),
    }
    assert_no_merge(&commands);
}

#[test]
fn workflow_permission_refusal_without_owned_ref_skips_cleanup_but_keeps_detail() {
    let mut harness = Harness::new();
    let commands = harness.observe(pr_obs(74, "b74", 1));
    let create = create_command(&commands).clone();
    let commands = harness.settle(
        create.id,
        1_000,
        CommandOutcome::WorkflowPermissionRefused {
            branch: None,
            evidence: WorkflowPermissionEvidence {
                refused_path: ".github/workflows/verify.yml".into(),
                behind_by: None,
                overlap: WorkflowOverlap::Unknown,
                overlapping_workflows: Vec::new(),
            },
        },
    );

    assert!(harness.state.active.is_none());
    assert!(cleanup_commands(&commands).is_empty());
    assert!(harness.state.pending_cleanup.is_empty());
    assert_eq!(
        remove_label_command(&commands).action,
        Action::RemoveLabel {
            label: "queue".into()
        }
    );
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("could not determine whether the pull request head"));
    assert!(body.contains("If the head is behind"));
    assert!(body.contains("If the head already includes the base"));
    assert!(body.contains("approved Workflows write access and has accepted it"));
    assert!(!body.contains("No need to grant"));
    assert!(!body.contains("conflicts with the base branch"));
}

#[test]
fn workflow_permission_refusal_for_current_head_asks_an_administrator() {
    let mut harness = Harness::new();
    let commands = harness.observe(pr_obs(75, "b75", 1));
    let create = create_command(&commands).clone();
    let commands = harness.settle(
        create.id,
        1_000,
        CommandOutcome::WorkflowPermissionRefused {
            branch: Some("mergespan/queue/75".into()),
            evidence: WorkflowPermissionEvidence {
                refused_path: ".github/workflows/verify.yml".into(),
                behind_by: Some(0),
                overlap: WorkflowOverlap::Unknown,
                overlapping_workflows: Vec::new(),
            },
        },
    );

    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("already includes the current `main` base"));
    assert!(body.contains("Ask a repository administrator"));
    assert!(body.contains("workflow rules"));
    assert!(body.contains("approved Workflows write access and has accepted it"));
    assert!(!body.contains("git fetch origin"));
    assert!(!body.contains("No need to grant"));
    assert!(!body.contains("conflicts with the base branch"));
    assert_eq!(cleanup_commands(&commands).len(), 1);
}

#[test]
fn recovery_sibling_branch_is_persisted_and_used_for_readiness_and_merge() {
    let mut harness = Harness::new();
    let commands = harness.observe(pr_obs(70, "b70", 1));
    let create = create_command(&commands).clone();
    let base_sha = match &create.action {
        Action::CreateCandidate { base_sha, .. } => base_sha.clone(),
        _ => unreachable!(),
    };
    let generation = create.generation;
    let branch = "mergespan/queue/70-r4";
    let commands = harness.settle(
        create.id,
        1_000,
        CommandOutcome::CandidateCreatedOnBranch {
            base_sha: base_sha.clone(),
            candidate_sha: "c70".into(),
            candidate_tree_sha: "t70".into(),
            branch: branch.into(),
        },
    );
    assert_eq!(harness.active().branch, branch);
    assert!(create_command_or_none(&commands).is_none());

    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 70,
        generation,
        candidate_sha: "c70".into(),
        checks: vec![check("ci", "c70", CheckConclusion::Success, 10, None)],
        seq: 2,
    }));
    let verify = verify_command(&commands).expect("verify");
    assert!(matches!(
        &verify.action,
        Action::VerifyMergeReadiness { branch: selected, .. } if selected == branch
    ));
    let commands = harness.apply(Event::MergeReadinessObserved(MergeReadinessObservation {
        request_id: verify.id,
        pr: 70,
        generation,
        pull_request: pr_obs(70, "b70", 3),
        base_sha: base_sha.clone(),
        candidate_ref_sha: "c70".into(),
        candidate_tree_sha: "t70".into(),
    }));
    let merge = merge_command(&commands).expect("merge");
    assert!(matches!(
        &merge.action,
        Action::MergePullRequest { branch: selected, .. } if selected == branch
    ));

    let commands = harness.timer(1_000 + 60 * 60_000);
    let cleanup = cleanup_commands(&commands);
    assert_eq!(cleanup.len(), 1);
    assert!(matches!(
        &cleanup[0].action,
        Action::CleanupCandidate { branch: selected, .. } if selected == branch
    ));
}

#[test]
fn candidate_creation_failed_on_sibling_cleans_only_that_ref() {
    let mut harness = Harness::new();
    let commands = harness.observe(pr_obs(71, "b71", 1));
    let create = create_command(&commands).clone();
    let branch = "mergespan/queue/71-r5";
    let commands = harness.settle(
        create.id,
        1_000,
        CommandOutcome::CandidateCreationFailed {
            kind: FailureKind::MergeConflict,
            message: "conflict on sibling".into(),
            branch: Some(branch.into()),
        },
    );
    assert!(harness.state.active.is_none());
    let cleanup = cleanup_commands(&commands);
    assert_eq!(cleanup.len(), 1);
    assert!(matches!(
        &cleanup[0].action,
        Action::CleanupCandidate { branch: selected, .. } if selected == branch
    ));
    assert_eq!(
        remove_label_command(&commands).action,
        Action::RemoveLabel {
            label: "queue".into()
        }
    );
}

#[test]
fn candidate_creation_failed_without_owned_ref_never_cleans_the_deterministic_branch() {
    let mut harness = Harness::new();
    let commands = harness.observe(pr_obs(72, "b72", 1));
    let create = create_command(&commands).clone();
    let commands = harness.settle(
        create.id,
        1_000,
        CommandOutcome::CandidateCreationFailed {
            kind: FailureKind::Other,
            message: "deterministic ref is not ours".into(),
            branch: None,
        },
    );
    assert!(harness.state.active.is_none());
    assert!(cleanup_commands(&commands).is_empty());
    assert!(harness.state.pending_cleanup.is_empty());
    assert_eq!(
        remove_label_command(&commands).action,
        Action::RemoveLabel {
            label: "queue".into()
        }
    );
}

#[test]
fn squash_conflict_details_reach_summary_and_comment() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 14, "b14", "c14", "t14");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();
    assert!(harness.state.mark_squash_sent(merge.id));

    let commands = harness.settle(
        merge.id,
        2_000,
        CommandOutcome::Failed {
            kind: FailureKind::MergeConflict,
            message: "GitHub refused the squash with HTTP 405 and reports mergeable=false".into(),
        },
    );
    assert!(harness.state.active.is_none());
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("GitHub refused"));
    assert!(body.contains("mergeable=false"));
    assert!(
        check_summaries(&commands)
            .iter()
            .any(|summary| summary.contains("Squash merge reported a conflict: GitHub refused"))
    );
    assert_eq!(
        remove_label_command(&commands).generation,
        started.generation
    );
}

#[test]
fn exhausted_squash_refusal_keeps_refusal_wording() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 15, "b15", "c15", "t15");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();

    let commands = harness.settle(
        merge.id,
        2_000,
        CommandOutcome::Failed {
            kind: FailureKind::Other,
            message: "squash refused: Required status check is expected".into(),
        },
    );
    assert!(harness.state.active.is_none());
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("squash refused: Required status check is expected"));
    assert!(
        check_summaries(&commands)
            .iter()
            .any(|summary| summary.contains("squash refused: Required status check is expected"))
    );
    assert!(
        check_summaries(&commands)
            .iter()
            .all(|summary| !summary.starts_with("Squash merge failed: squash refused:"))
    );
}

#[test]
fn squash_revalidation_after_handoff_returns_to_validating() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 16, "b16", "c16", "t16");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();
    assert!(harness.state.mark_squash_sent(merge.id));
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::Merging { .. }
    ));

    let commands = harness.settle(merge.id, 2_000, CommandOutcome::RevalidateChecks);
    assert!(commands.is_empty());
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::Validating
    ));
    assert!(harness.state.active.is_some());
}

#[test]
fn squash_refused_before_deadline_returns_to_validation() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 17, "b17", "c17", "t17");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();
    assert!(harness.state.mark_squash_sent(merge.id));

    let commands = harness.settle(
        merge.id,
        2_000,
        CommandOutcome::SquashRefused {
            message: "squash refused: Required status check is expected".into(),
            unmerged_confirmed: true,
        },
    );
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::Validating
    ));
    assert!(harness.state.active.is_some());
    assert!(
        check_summaries(&commands)
            .iter()
            .any(|summary| summary.contains("squash refused: Required status check is expected"))
    );
}

#[test]
fn timeout_keeps_confirmed_refusal_during_revalidation_and_merge_preflight() {
    const REFUSAL: &str = "squash refused: Required status check is expected";
    for subsequent_phase in 0..=2 {
        let mut harness = Harness::new();
        let started = start_candidate(&mut harness, 17, "b17", "c17", "t17");
        let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
        let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
            &started, request_id, 2,
        )));
        let merge_id = merge_command(&commands).expect("merge").id;
        assert!(harness.state.mark_squash_sent(merge_id));
        let deadline = 1_000 + 60 * 60_000;
        harness.settle(
            merge_id,
            deadline - 1,
            CommandOutcome::SquashRefused {
                message: REFUSAL.into(),
                unmerged_confirmed: true,
            },
        );

        if subsequent_phase >= 1 {
            let request_id = pass_checks(&mut harness, &started, 3).expect("verify again");
            if subsequent_phase == 2 {
                let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
                    &started, request_id, 4,
                )));
                assert!(merge_command(&commands).is_some());
            }
        }

        let commands = harness.timer(deadline);
        assert!(harness.state.active.is_none());
        assert!(commands.iter().any(|command| matches!(
            &command.action,
            Action::PublishCheckRun { state: CheckState::Failure, summary, .. }
                if summary.contains(REFUSAL)
        )));
        assert!(commands.iter().any(|command| matches!(
            &command.action,
            Action::Comment { body, .. } if body.contains(REFUSAL)
        )));
        assert_eq!(
            remove_label_command(&commands).generation,
            started.generation
        );
    }
}

#[test]
fn squash_refused_after_deadline_dequeues_with_saved_refusal() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 18, "b18", "c18", "t18");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();
    assert!(harness.state.mark_squash_sent(merge.id));

    let commands = harness.settle(
        merge.id,
        1_000 + 60 * 60_000,
        CommandOutcome::SquashRefused {
            message: "squash refused: Required status check is expected".into(),
            unmerged_confirmed: true,
        },
    );
    assert!(harness.state.active.is_none());
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert!(
        check_summaries(&commands)
            .iter()
            .any(|summary| summary.contains("squash refused: Required status check is expected"))
    );
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("squash refused: Required status check is expected"));
    assert_eq!(
        remove_label_command(&commands).generation,
        started.generation
    );
}

#[test]
fn unconfirmed_squash_refusal_after_deadline_does_not_mislabel_a_merge() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 19, "b19", "c19", "t19");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();
    assert!(harness.state.mark_squash_sent(merge.id));

    let commands = harness.settle(
        merge.id,
        1_000 + 60 * 60_000,
        CommandOutcome::SquashRefused {
            message: "squash refused: read-back failed".into(),
            unmerged_confirmed: false,
        },
    );
    assert!(harness.state.active.is_some());
    assert!(cleanup_commands(&commands).is_empty());
    assert!(
        check_summaries(&commands)
            .iter()
            .any(|summary| summary.contains("squash refused: read-back failed"))
    );
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::Validating
    ));
}

// ---------------------------------------------------------------------------
// Serial queue and urgent
// ---------------------------------------------------------------------------

#[test]
fn two_pull_requests_are_validated_serially() {
    let mut harness = Harness::new();
    let first = start_candidate(&mut harness, 20, "b20", "c20", "t20");

    let commands = harness.observe(pr_obs(21, "b21", 1));
    assert!(create_command_or_none(&commands).is_none());
    assert_eq!(harness.state.queue, vec![21]);
    assert_eq!(
        check_states(&commands),
        vec![CheckState::Queued { position: 1 }]
    );

    let request_id = pass_checks(&mut harness, &first, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &first, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge command").clone();
    let commands = merge_success(&mut harness, &first, &merge);
    assert!(check_states(&commands).contains(&CheckState::Success));
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert_eq!(harness.state.queue, vec![21]);
    assert!(harness.state.active.is_none());

    let cleanup_commands = acknowledge_cleanup(&mut harness, &commands);
    let create = create_command(&cleanup_commands);
    assert_eq!(create.pr, 21);
    assert_eq!(create.generation, 2);
}

#[test]
fn urgent_enqueue_waits_behind_the_active_candidate_without_preemption() {
    let mut harness = Harness::new();
    let active = start_candidate(&mut harness, 30, "b30", "c30", "t30");
    let generation = harness.active().generation;

    let commands = harness.observe(pr_obs(31, "b31", 1));
    assert!(create_command_or_none(&commands).is_none());
    assert_eq!(harness.state.queue, vec![31]);

    let commands = harness.observe(with_labels(pr_obs(32, "b32", 1), &["queue", "urgent"]));
    assert!(cleanup_commands(&commands).is_empty());
    assert!(harness.state.pending_cleanup.is_empty());
    assert!(
        harness
            .events
            .iter()
            .all(|event| event.kind != EventKind::Interrupted)
    );
    assert_eq!(harness.active().pr, active.pr);
    assert_eq!(harness.active().generation, generation);
    assert_eq!(harness.active().candidate_sha.as_deref(), Some("c30"));
    assert!(harness.record(30).queue.is_none());
    assert_eq!(harness.state.queue, vec![32, 31]);
    assert!(harness.record(32).queue.unwrap().urgent);
    assert!(!harness.record(32).queue.unwrap().interrupted);
    assert!(create_command_or_none(&commands).is_none());
    assert_eq!(
        check_states(&commands),
        vec![
            CheckState::Queued { position: 1 },
            CheckState::Queued { position: 2 }
        ]
    );
    let summaries = check_summaries(&commands);
    assert!(summaries.iter().any(|summary| summary.contains("urgent")));

    // The active candidate finishes normally and the urgent wait starts next.
    let request_id = pass_checks(&mut harness, &active, 2).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &active, request_id, 3,
    )));
    let merge = merge_command(&commands).expect("merge").clone();
    let commands = merge_success(&mut harness, &active, &merge);
    assert_eq!(cleanup_commands(&commands).len(), 1);
    let started_next = acknowledge_cleanup(&mut harness, &commands);
    let create = create_command(&started_next);
    assert_eq!(create.pr, 32);
    assert_eq!(create.generation, harness.record(32).generation);
}

#[test]
fn urgent_label_added_to_a_queued_pr_moves_it_behind_the_active_candidate() {
    let mut harness = Harness::new();
    let active = start_candidate(&mut harness, 40, "b40", "c40", "t40");
    let generation = harness.active().generation;
    let commands = harness.observe(pr_obs(41, "b41", 1));
    assert!(create_command_or_none(&commands).is_none());
    let commands = harness.observe(pr_obs(42, "b42", 1));
    assert!(create_command_or_none(&commands).is_none());
    assert_eq!(harness.state.queue, vec![41, 42]);

    let commands = harness.observe(with_labels(pr_obs(42, "b42", 2), &["queue", "urgent"]));
    assert!(cleanup_commands(&commands).is_empty());
    assert!(harness.state.pending_cleanup.is_empty());
    assert!(
        harness
            .events
            .iter()
            .all(|event| event.kind != EventKind::Interrupted)
    );
    assert_eq!(harness.active().pr, active.pr);
    assert_eq!(harness.active().generation, generation);
    assert!(harness.record(40).queue.is_none());
    assert_eq!(harness.state.queue, vec![42, 41]);
    assert!(harness.record(42).queue.unwrap().urgent);
    assert!(!harness.record(42).queue.unwrap().interrupted);
    assert!(create_command_or_none(&commands).is_none());
    assert_eq!(
        check_states(&commands),
        vec![
            CheckState::Queued { position: 1 },
            CheckState::Queued { position: 2 }
        ]
    );
}

#[test]
fn promoted_urgent_merges_after_the_active_candidate_and_before_the_other_waiting_pr() {
    let mut harness = Harness::new();
    let active = start_candidate(&mut harness, 50, "b50", "c50", "t50");
    harness.observe(pr_obs(51, "b51", 1));
    harness.observe(pr_obs(52, "b52", 1));
    assert_eq!(harness.state.queue, vec![51, 52]);
    harness.observe(with_labels(pr_obs(52, "b52", 2), &["queue", "urgent"]));
    assert_eq!(harness.state.queue, vec![52, 51]);

    // A validates and merges without interruption.
    let request_id = pass_checks(&mut harness, &active, 2).expect("verify A");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &active, request_id, 3,
    )));
    let merge_a = merge_command(&commands).expect("merge A").clone();
    let commands = merge_success(&mut harness, &active, &merge_a);
    let started_next = acknowledge_cleanup(&mut harness, &commands);
    let create_c = create_command(&started_next).clone();
    assert_eq!(create_c.pr, 52);
    let generation_c = create_c.generation;
    harness.settle(
        create_c.id,
        2_500,
        CommandOutcome::CandidateCreated {
            base_sha: BASE.into(),
            candidate_sha: "c52".into(),
            candidate_tree_sha: "t52".into(),
        },
    );
    let urgent = Started {
        pr: 52,
        head_sha: "b52".into(),
        generation: generation_c,
        base_sha: BASE.into(),
        candidate_sha: "c52".into(),
        candidate_tree_sha: "t52".into(),
        create_id: create_c.id,
    };

    // C (promoted urgent) validates and merges next.
    let request_id = pass_checks(&mut harness, &urgent, 4).expect("verify C");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &urgent, request_id, 5,
    )));
    let merge_c = merge_command(&commands).expect("merge C").clone();
    let commands = merge_success(&mut harness, &urgent, &merge_c);
    let started_next = acknowledge_cleanup(&mut harness, &commands);
    let create_b = create_command(&started_next).clone();
    assert_eq!(create_b.pr, 51);
    let generation_b = create_b.generation;
    harness.settle(
        create_b.id,
        3_500,
        CommandOutcome::CandidateCreated {
            base_sha: BASE.into(),
            candidate_sha: "c51".into(),
            candidate_tree_sha: "t51".into(),
        },
    );
    let ordinary = Started {
        pr: 51,
        head_sha: "b51".into(),
        generation: generation_b,
        base_sha: BASE.into(),
        candidate_sha: "c51".into(),
        candidate_tree_sha: "t51".into(),
        create_id: create_b.id,
    };

    // B (ordinary) validates and merges last.
    let request_id = pass_checks(&mut harness, &ordinary, 6).expect("verify B");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &ordinary, request_id, 7,
    )));
    let merge_b = merge_command(&commands).expect("merge B").clone();
    let commands = merge_success(&mut harness, &ordinary, &merge_b);
    assert!(cleanup_commands(&commands).len() == 1);
    acknowledge_cleanup(&mut harness, &commands);
    assert!(harness.state.active.is_none());
    assert!(harness.state.queue.is_empty());
}

#[test]
fn urgent_arrival_while_merging_does_not_abort_the_merge() {
    let mut harness = Harness::new();
    let first = start_candidate(&mut harness, 50, "b50", "c50", "t50");
    let request_id = pass_checks(&mut harness, &first, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &first, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();
    assert!(harness.state.mark_squash_sent(merge.id));
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::Merging { .. }
    ));

    let commands = harness.observe(with_labels(pr_obs(51, "b51", 1), &["queue", "urgent"]));
    assert!(cleanup_commands(&commands).is_empty());
    assert!(harness.state.active.is_some());
    assert_eq!(harness.state.queue, vec![51]);

    let commands = merge_success(&mut harness, &first, &merge);
    assert!(cleanup_commands(&commands).len() == 1);
    let started_next = acknowledge_cleanup(&mut harness, &commands);
    let start = create_command(&started_next);
    assert_eq!(start.pr, 51);
}

// ---------------------------------------------------------------------------
// Final freshness
// ---------------------------------------------------------------------------

#[test]
fn final_freshness_success_merges_with_b() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 60, "b60", "c60", "t60");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");

    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();
    assert_eq!(
        merge.action,
        Action::MergePullRequest {
            branch: "mergespan/queue/60".into(),
            head_sha: "b60".into(),
            base_sha: "a1".into(),
            candidate_sha: "c60".into(),
            candidate_tree_sha: "t60".into(),
            validation_deadline_at_ms: Some(1_000 + 60 * 60_000),
            reuse_pr_head: false,
        }
    );
    assert!(cleanup_commands(&commands).is_empty());
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::PreparingMerge { .. }
    ));

    let commands = merge_success(&mut harness, &started, &merge);
    assert!(check_states(&commands).contains(&CheckState::Success));
    assert!(harness.state.active.is_none());
    assert_eq!(cleanup_commands(&commands).len(), 1);
}

#[test]
fn main_moved_before_merge_rebuilds_with_new_base() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 61, "b61", "c61", "t61");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");

    let mut readiness = ready_observation(&started, request_id, 2);
    readiness.base_sha = "a2".into();
    readiness.pull_request.base_sha = "a2".into();
    let commands = harness.apply(Event::MergeReadinessObserved(readiness));

    assert_no_merge(&commands);
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert!(harness.state.active.is_none());
    assert_eq!(harness.state.queue, vec![61]);
    assert!(harness.record(61).generation > started.generation);
    assert_eq!(harness.record(61).base_sha, "a2");
    assert!(harness.state.pending_cleanup.len() == 1);

    // An old-generation readiness response cannot revive the discarded candidate.
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 3,
    )));
    assert!(commands.is_empty());

    let cleanup_id = *harness.state.pending_cleanup.keys().next().unwrap();
    let commands = harness.settle(cleanup_id, 3_000, CommandOutcome::CandidateCleaned);
    let create = create_command(&commands);
    assert_eq!(
        create.action,
        Action::CreateCandidate {
            branch: "mergespan/queue/61".into(),
            base_ref: "main".into(),
            base_sha: "a2".into(),
            head_sha: "b61".into(),
        }
    );
}

#[test]
fn candidate_branch_moved_before_merge_rebuilds() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 62, "b62", "c62", "t62");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");

    let mut readiness = ready_observation(&started, request_id, 2);
    readiness.candidate_ref_sha = "c62-moved".into();
    let commands = harness.apply(Event::MergeReadinessObserved(readiness));
    assert_no_merge(&commands);
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert_eq!(harness.state.queue, vec![62]);
}

#[test]
fn head_mismatch_with_unknown_actor_is_external_and_dequeues() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 63, "b63", "c63", "t63");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");

    let mut readiness = ready_observation(&started, request_id, 2);
    readiness.pull_request.head_sha = "b63-new".into();
    readiness.pull_request.head_actor = HeadActor::Unknown;
    let commands = harness.apply(Event::MergeReadinessObserved(readiness));

    assert_no_merge(&commands);
    assert!(harness.state.active.is_none());
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert_eq!(
        remove_label_command(&commands).action,
        Action::RemoveLabel {
            label: "queue".into()
        }
    );
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("new commits were pushed by someone other than MergeSpan"));
    assert!(check_states(&commands).contains(&CheckState::Failure));
}

#[test]
fn queued_head_change_by_unknown_actor_dequeues_without_touching_active() {
    let mut harness = Harness::new();
    let _first = start_candidate(&mut harness, 64, "b64", "c64", "t64");
    harness.observe(pr_obs(65, "b65", 1));
    assert_eq!(harness.state.queue, vec![65]);

    let mut changed = pr_obs(65, "b65-new", 2);
    changed.head_actor = HeadActor::Unknown;
    let commands = harness.observe(changed);
    assert!(harness.state.active.is_some());
    assert!(harness.state.queue.is_empty());
    assert_eq!(cleanup_commands(&commands).len(), 0);
    assert_eq!(remove_label_command(&commands).generation, 2);
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("new commits were pushed by someone other than MergeSpan"));
}

// ---------------------------------------------------------------------------
// Post-merge reconciliation
// ---------------------------------------------------------------------------

#[test]
fn post_merge_mismatch_pauses_and_fails_closed() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 70, "b70", "c70", "t70");
    harness.observe(pr_obs(71, "b71", 1));
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();

    let commands = harness.settle(
        merge.id,
        2_000,
        CommandOutcome::PullRequestMerged {
            merge_sha: "m70".into(),
            parent_sha: "wrong-parent".into(),
            tree_sha: "wrong-tree".into(),
        },
    );

    assert!(harness.state.active.is_none());
    assert_eq!(harness.state.queue, vec![71]);
    let pause = harness.state.paused.as_ref().expect("paused queue");
    assert_eq!(pause.reason, mergespan_core::PauseReason::PostMergeMismatch);
    assert_eq!(pause.pr, Some(70));
    let body = match &comment_commands(&commands)[0].action {
        Action::Comment { body, .. } => body,
        _ => unreachable!(),
    };
    assert!(body.contains("post-merge verification failed"));
    assert!(body.contains("wrong-parent"));
    assert!(check_states(&commands).contains(&CheckState::Failure));
    assert_eq!(cleanup_commands(&commands).len(), 1);

    let cleanup_id = *harness.state.pending_cleanup.keys().next().unwrap();
    let commands = harness.settle(cleanup_id, 3_000, CommandOutcome::CandidateCleaned);
    assert!(create_command_or_none(&commands).is_none());
    assert_eq!(harness.state.queue, vec![71]);
    assert!(harness.state.active.is_none());

    let commands = harness.apply(Event::ResumeQueue);
    let create = create_command(&commands);
    assert_eq!(create.pr, 71);
}

#[test]
fn mergespan_head_push_rebuilds_instead_of_dequeuing() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 85, "b85", "c85", "t85");

    let mut changed = pr_obs(85, "b85-new", 2);
    changed.head_actor = HeadActor::MergeSpan;
    let commands = harness.observe(changed);

    assert!(harness.state.active.is_none());
    assert_eq!(harness.state.queue, vec![85]);
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert!(
        find_action(&commands, |action| matches!(
            action,
            Action::RemoveLabel { .. }
        ))
        .is_none()
    );
    assert!(comment_commands(&commands).is_empty());
    assert!(harness.record(85).generation > started.generation);

    let cleanup_id = *harness.state.pending_cleanup.keys().next().unwrap();
    let commands = harness.settle(cleanup_id, 3_000, CommandOutcome::CandidateCleaned);
    let create = create_command(&commands);
    assert_eq!(
        create.action,
        Action::CreateCandidate {
            branch: "mergespan/queue/85".into(),
            base_ref: "main".into(),
            base_sha: BASE.into(),
            head_sha: "b85-new".into(),
        }
    );
}

#[test]
fn newest_rerun_of_a_required_check_wins() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 86, "b86", "c86", "t86");

    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 86,
        generation: started.generation,
        candidate_sha: "c86".into(),
        checks: vec![
            check("ci", "c86", CheckConclusion::Failure, 10, None),
            check("ci", "c86", CheckConclusion::Success, 20, None),
        ],
        seq: 1,
    }));
    assert!(verify_command(&commands).is_some());
    assert_no_merge(&commands);
}

// ---------------------------------------------------------------------------
// Duplicates, ordering, fencing
// ---------------------------------------------------------------------------

#[test]
fn duplicate_and_out_of_order_observations_are_ignored() {
    let mut harness = Harness::new();
    harness.observe(pr_obs(80, "b80", 2));
    let baseline = harness.commands.len();

    let commands = harness.observe(pr_obs(80, "b80", 2));
    assert!(commands.is_empty());
    let commands = harness.observe(pr_obs(80, "b80", 1));
    assert!(commands.is_empty());
    assert_eq!(harness.commands.len(), baseline);
}

#[test]
fn stale_check_sequences_and_generations_are_fenced() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 81, "b81", "c81", "t81");

    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 81,
        generation: started.generation,
        candidate_sha: "c81".into(),
        checks: vec![CheckObservation {
            name: "ci".into(),
            head_sha: "c81".into(),
            source: CheckSource::GitHubActions,
            started_at_ms: 1,
            status: CheckStatus::InProgress,
            details_url: None,
        }],
        seq: 1,
    }));
    assert!(verify_command(&commands).is_none());

    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 81,
        generation: started.generation,
        candidate_sha: "c81".into(),
        checks: vec![check("ci", "c81", CheckConclusion::Success, 1, None)],
        seq: 1,
    }));
    assert!(verify_command(&commands).is_none(), "duplicate seq");

    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 81,
        generation: started.generation,
        candidate_sha: "c81".into(),
        checks: vec![check("ci", "c81", CheckConclusion::Success, 1, None)],
        seq: 2,
    }));
    assert!(verify_command(&commands).is_some());

    let commands = harness.apply(Event::ChecksObserved(ChecksObservation {
        pr: 81,
        generation: started.generation + 1,
        candidate_sha: "c81".into(),
        checks: vec![check("ci", "c81", CheckConclusion::Success, 1, None)],
        seq: 3,
    }));
    assert!(commands.is_empty());
}

#[test]
fn duplicate_command_settlements_are_ignored() {
    let mut harness = Harness::new();
    let commands = harness.observe(pr_obs(82, "b82", 1));
    let create = create_command(&commands).clone();
    let outcome = CommandOutcome::CandidateCreated {
        base_sha: BASE.into(),
        candidate_sha: "c82".into(),
        candidate_tree_sha: "t82".into(),
    };
    harness.settle(create.id, 1_000, outcome.clone());
    let commands = harness.settle(create.id, 1_100, outcome);
    assert!(commands.is_empty());
    assert_eq!(harness.active().candidate_sha.as_deref(), Some("c82"));
}

#[test]
fn label_removal_and_draft_dequeue_without_unlabel_side_effects() {
    let mut harness = Harness::new();
    let _started = start_candidate(&mut harness, 83, "b83", "c83", "t83");

    let commands = harness.observe(pr_obs(84, "b84", 1));
    assert!(create_command_or_none(&commands).is_none());
    assert_eq!(harness.state.queue, vec![84]);

    let mut closed = pr_obs(84, "b84", 2);
    closed.state = PrState::Closed;
    let commands = harness.observe(closed);
    assert!(harness.state.queue.is_empty());
    assert!(harness.state.active.is_some(), "active PR is untouched");
    assert!(
        find_action(&commands, |action| matches!(
            action,
            Action::RemoveLabel { .. }
        ))
        .is_none()
    );
    assert!(comment_commands(&commands).is_empty());
    assert!(cleanup_commands(&commands).is_empty());
    assert!(check_states(&commands).contains(&CheckState::Failure));

    let commands = harness.observe(with_labels(pr_obs(83, "b83", 2), &[]));
    assert!(harness.state.active.is_none());
    assert_eq!(cleanup_commands(&commands).len(), 1);
    assert!(
        find_action(&commands, |action| matches!(
            action,
            Action::RemoveLabel { .. }
        ))
        .is_none()
    );
    assert!(comment_commands(&commands).is_empty());
    assert!(check_states(&commands).contains(&CheckState::Failure));
}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

#[test]
fn state_and_commands_round_trip_through_json() {
    let mut harness = Harness::new();
    let _started = start_candidate(&mut harness, 90, "b90", "c90", "t90");
    let json = serde_json::to_string(&harness.state).expect("serialize state");
    let restored: State = serde_json::from_str(&json).expect("deserialize state");
    assert_eq!(restored, harness.state);

    let json = serde_json::to_string(&Event::Timer { now_ms: 42 }).expect("event");
    let restored: Event = serde_json::from_str(&json).expect("event back");
    assert_eq!(restored, Event::Timer { now_ms: 42 });

    let json = serde_json::to_string(&harness.commands).expect("commands");
    let restored: Vec<Command> = serde_json::from_str(&json).expect("commands back");
    assert_eq!(restored, harness.commands);
}

// Helpers for commands produced by the harness' internal history.
fn create_command_or_none(commands: &[Command]) -> Option<&Command> {
    find_action(commands, |action| {
        matches!(action, Action::CreateCandidate { .. })
    })
}

// ---------------------------------------------------------------------------
// Queue events
// ---------------------------------------------------------------------------

fn kinds(events: &[QueueEvent]) -> Vec<EventKind> {
    events.iter().map(|event| event.kind).collect()
}

#[test]
fn duplicate_and_out_of_order_observations_emit_no_events() {
    let mut harness = Harness::new();
    // Keep PR 1 waiting behind an active candidate so label changes stay on
    // the queued path.
    start_candidate(&mut harness, 9, "b9", "c9", "t9");
    let events = harness.apply_events(Event::PullRequestObserved(pr_obs(1, "b1", 1)));
    assert_eq!(kinds(&events), vec![EventKind::Enqueued]);
    assert_eq!(events[0].source, EventSource::Label);

    // Exact replay.
    let events = harness.apply_events(Event::PullRequestObserved(pr_obs(1, "b1", 1)));
    assert!(events.is_empty());

    // Older snapshot.
    let events = harness.apply_events(Event::PullRequestObserved(pr_obs(1, "b1", 0)));
    assert!(events.is_empty());

    // A label flip delivered twice produces one urgent event.
    let mut urgent = pr_obs(1, "b1", 2);
    urgent.labels = labels(&["queue", "urgent"]);
    let events = harness.apply_events(Event::PullRequestObserved(urgent.clone()));
    assert_eq!(kinds(&events), vec![EventKind::Urgent]);
    let events = harness.apply_events(Event::PullRequestObserved(urgent));
    assert!(events.is_empty());
    assert!(harness.state.active.is_some());
}

#[test]
fn stale_checks_and_readiness_emit_no_events() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 2, "b2", "c2", "t2");
    let events = harness.apply_events(Event::ChecksObserved(ChecksObservation {
        pr: started.pr,
        generation: started.generation,
        candidate_sha: started.candidate_sha.clone(),
        checks: vec![check(
            "ci",
            &started.candidate_sha,
            CheckConclusion::Success,
            10,
            None,
        )],
        seq: 1,
    }));
    assert_eq!(kinds(&events), vec![EventKind::ChecksPassed]);

    // Stale generation and stale sequence.
    let mut stale = ChecksObservation {
        pr: started.pr,
        generation: started.generation.saturating_sub(1),
        candidate_sha: started.candidate_sha.clone(),
        checks: vec![check(
            "ci",
            &started.candidate_sha,
            CheckConclusion::Success,
            10,
            None,
        )],
        seq: 2,
    };
    assert!(
        harness
            .apply_events(Event::ChecksObserved(stale.clone()))
            .is_empty()
    );
    stale.seq = 1;
    stale.generation = started.generation;
    assert!(
        harness
            .apply_events(Event::ChecksObserved(stale))
            .is_empty()
    );

    let request_id = harness
        .commands
        .iter()
        .find_map(|command| match &command.action {
            Action::VerifyMergeReadiness { .. } => Some(command.id),
            _ => None,
        })
        .expect("verify command");
    let events = harness.apply_events(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    assert_eq!(kinds(&events), vec![EventKind::Verified]);
    assert_eq!(
        events[0].shas.c.as_deref(),
        Some(started.candidate_sha.as_str())
    );
}

#[test]
fn self_echoed_label_changes_emit_no_label_event() {
    let mut harness = Harness::new();
    start_candidate(&mut harness, 8, "b8", "c8", "t8");
    let events = harness.apply_events(Event::PullRequestObservedFrom(
        pr_obs(3, "b3", 1),
        ObservationActor {
            login: Some("mergespan[bot]".into()),
            is_self: true,
        },
    ));
    assert!(events.is_empty());
    assert_eq!(harness.state.queue, vec![3]);

    // A human label change keeps its actor.
    let events = harness.apply_events(Event::PullRequestObservedFrom(
        pr_obs(4, "b4", 1),
        ObservationActor {
            login: Some("alice".into()),
            is_self: false,
        },
    ));
    assert_eq!(kinds(&events), vec![EventKind::Enqueued]);
    assert_eq!(events[0].actor.as_deref(), Some("alice"));
}

#[test]
fn urgent_promotion_keeps_the_active_candidate_and_rebuilds_a_moved_head() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 30, "b30", "c30", "t30");
    let generation = harness.active().generation;
    harness.observe(pr_obs(31, "b31", 1));

    let mut urgent = pr_obs(31, "b31", 2);
    urgent.labels = labels(&["queue", "urgent"]);
    let events = harness.apply_events(Event::PullRequestObserved(urgent));
    assert_eq!(kinds(&events), vec![EventKind::Urgent]);
    assert_eq!(harness.active().pr, 30);
    assert_eq!(harness.active().generation, generation);
    assert!(harness.state.pull_requests[&30].queue.is_none());
    assert!(harness.state.pull_requests[&31].queue.unwrap().urgent);
    assert!(!harness.state.pull_requests[&31].queue.unwrap().interrupted);

    // MergeSpan moving its own head rebuilds without a label event.
    let mut moved = pr_obs(31, "b31-new", 3);
    moved.head_actor = HeadActor::MergeSpan;
    moved.labels = labels(&["queue", "urgent"]);
    harness.state.queue = vec![31];
    harness.state.pull_requests.get_mut(&31).unwrap().queue =
        Some(mergespan_core::QueuedPullRequest {
            urgent: true,
            interrupted: false,
            reuse_pr_head_disallowed: false,
        });
    let events = harness.apply_events(Event::PullRequestObserved(moved));
    assert!(kinds(&events).is_empty());
    let _ = started;
}

#[test]
fn dequeue_events_carry_the_contract_reason() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 40, "b40", "c40", "t40");

    // External push while validating.
    let mut pushed = pr_obs(40, "b40-new", 2);
    pushed.head_actor = HeadActor::External;
    let events = harness.apply_events(Event::PullRequestObserved(pushed));
    let dequeued = events
        .iter()
        .find(|event| event.kind == EventKind::Dequeued)
        .expect("dequeued");
    assert!(matches!(
        dequeued.detail,
        EventDetail::Dequeued {
            reason: DequeueReason::ExternalPush,
            old_head: Some(_),
            new_head: Some(_),
            ..
        }
    ));
    let _ = started;

    // Check failure while validating.
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 41, "b41", "c41", "t41");
    let events = harness.apply_events(Event::ChecksObserved(ChecksObservation {
        pr: started.pr,
        generation: started.generation,
        candidate_sha: started.candidate_sha.clone(),
        checks: vec![check(
            "ci",
            &started.candidate_sha,
            CheckConclusion::Failure,
            10,
            Some("https://example.test/run"),
        )],
        seq: 1,
    }));
    let dequeued = events
        .iter()
        .find(|event| event.kind == EventKind::Dequeued)
        .expect("dequeued");
    assert!(matches!(
        dequeued.detail,
        EventDetail::Dequeued {
            ref failing_check,
            ref details_url,
            ..
        } if failing_check.as_deref() == Some("ci")
            && details_url.as_deref() == Some("https://example.test/run")
    ));
}

#[test]
fn post_merge_mismatch_pauses_with_expected_and_actual() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 50, "b50", "c50", "t50");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();

    let events = harness.apply_events(Event::CommandSettled(CommandSettlement {
        command_id: merge.id,
        at_ms: 2_000,
        outcome: CommandOutcome::PullRequestMerged {
            merge_sha: "m50".into(),
            parent_sha: "wrong-parent".into(),
            tree_sha: "wrong-tree".into(),
        },
    }));
    assert_eq!(kinds(&events), vec![EventKind::Merged, EventKind::Paused]);
    let EventDetail::Merged { matched, .. } = &events[0].detail else {
        panic!("merged detail");
    };
    assert!(!*matched);
    assert_eq!(events[0].shas.s.as_deref(), Some("m50"));
    let EventDetail::Paused {
        expected, actual, ..
    } = &events[1].detail
    else {
        panic!("pause detail");
    };
    let (Some(expected), Some(actual)) = (expected, actual) else {
        panic!("expected and actual");
    };
    assert_eq!(expected.parent, started.base_sha);
    assert_eq!(actual.parent, "wrong-parent");
}

#[test]
fn successful_merge_reports_one_merged_event() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 51, "b51", "c51", "t51");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    let merge = merge_command(&commands).expect("merge").clone();
    let events = harness.apply_events(Event::CommandSettled(CommandSettlement {
        command_id: merge.id,
        at_ms: 2_000,
        outcome: CommandOutcome::PullRequestMerged {
            merge_sha: "m51".into(),
            parent_sha: started.base_sha.clone(),
            tree_sha: started.candidate_tree_sha.clone(),
        },
    }));
    assert_eq!(kinds(&events), vec![EventKind::Merged]);
    let EventDetail::Merged { matched, .. } = &events[0].detail else {
        panic!("merged detail");
    };
    assert!(*matched);
}

#[test]
fn manual_pause_is_independent_and_blocks_new_candidates() {
    let mut harness = Harness::new();
    let events = harness.apply_events(Event::ManualPause(mergespan_core::ManualControl {
        reason: "  maintenance window  ".into(),
        actor: "alice".into(),
        request_id: Some("req-pause".into()),
        at_ms: 10,
    }));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::ManualPaused);
    assert_eq!(events[0].source, EventSource::Panel);
    assert_eq!(events[0].actor.as_deref(), Some("alice"));
    assert!(events[0].request_id.as_deref() == Some("req-pause"));
    let hold = harness.state.manual_pause.as_ref().expect("manual pause");
    assert_eq!(hold.reason, "maintenance window");
    assert!(
        harness.state.paused.is_none(),
        "safety pause stays separate"
    );

    let commands = harness.observe(pr_obs(1, "b1", 1));
    assert!(
        commands
            .iter()
            .all(|command| !matches!(command.action, Action::CreateCandidate { .. })),
        "manual pause blocks candidate creation"
    );
    assert!(harness.state.active.is_none());
    let waiting_summary = commands
        .iter()
        .find_map(|command| match &command.action {
            Action::PublishCheckRun { summary, .. } => Some(summary),
            _ => None,
        })
        .expect("waiting check summary");
    // The check output now renders the canonical snapshot: the pause appears
    // as the reason and the hold text in the visible wait line.
    assert!(
        waiting_summary.contains("queue manually paused")
            && waiting_summary.contains("maintenance window"),
        "{waiting_summary}"
    );

    // Safety resume never clears the manual hold.
    harness.apply(Event::ResumeQueue);
    assert!(harness.state.manual_pause.is_some());

    let commands = harness.apply(Event::ManualResume(mergespan_core::ManualControl {
        reason: String::new(),
        actor: "alice".into(),
        request_id: Some("req-unpause".into()),
        at_ms: 20,
    }));
    assert!(
        commands
            .iter()
            .any(|command| matches!(command.action, Action::CreateCandidate { .. })),
        "unpause resumes candidate creation"
    );
}

#[test]
fn freeze_allows_candidate_creation_but_marks_the_check_summary() {
    let mut harness = Harness::new();
    harness.apply_events(Event::Freeze(mergespan_core::ManualControl {
        reason: "hold merges".into(),
        actor: "bob".into(),
        request_id: Some("req-freeze".into()),
        at_ms: 10,
    }));
    let commands = harness.observe(pr_obs(1, "b1", 1));
    assert!(
        commands
            .iter()
            .any(|command| matches!(command.action, Action::CreateCandidate { .. })),
        "freeze still builds a candidate"
    );
    let check = commands
        .iter()
        .find_map(|command| match &command.action {
            Action::PublishCheckRun { summary, .. } => Some(summary),
            _ => None,
        })
        .expect("check summary");
    assert!(check.contains("Queue frozen: hold merges"), "{check}");
}

#[test]
fn manual_hold_requires_a_bounded_trimmed_reason() {
    let mut harness = Harness::new();
    let events = harness.apply_events(Event::ManualPause(mergespan_core::ManualControl {
        reason: "x".repeat(201),
        actor: "alice".into(),
        request_id: Some("req-long".into()),
        at_ms: 10,
    }));
    assert!(events.is_empty());
    assert!(harness.state.manual_pause.is_none());

    let events = harness.apply_events(Event::Freeze(mergespan_core::ManualControl {
        reason: "   ".into(),
        actor: "alice".into(),
        request_id: Some("req-empty".into()),
        at_ms: 11,
    }));
    assert!(events.is_empty());
    assert!(harness.state.freeze.is_none());
}

#[test]
fn manual_hold_protects_a_verified_candidate_from_the_old_validation_deadline() {
    let mut harness = Harness::new();
    let started = start_candidate(&mut harness, 70, "b70", "c70", "t70");
    let request_id = pass_checks(&mut harness, &started, 1).expect("verify");
    let commands = harness.apply(Event::MergeReadinessObserved(ready_observation(
        &started, request_id, 2,
    )));
    assert!(merge_command(&commands).is_some());
    assert!(matches!(
        harness.active().phase,
        mergespan_core::CandidatePhase::PreparingMerge { .. }
    ));
    let original_deadline = harness
        .active()
        .validation_started_at_ms
        .expect("validation start")
        + harness.state.config.timeout_ms();

    harness.apply_events(Event::Freeze(mergespan_core::ManualControl {
        reason: "hold merges".into(),
        actor: "alice".into(),
        request_id: Some("freeze-verified".into()),
        at_ms: 2_000,
    }));
    let commands = harness.timer(original_deadline + 1);
    assert!(commands.is_empty());
    assert!(
        harness.state.active.is_some(),
        "held verified candidate stays"
    );
    assert_eq!(harness.state.queue, Vec::<PrNumber>::new());
    assert!(
        harness
            .record(70)
            .has_label(&harness.state.config.queue_label)
    );

    harness.apply(Event::Unfreeze(mergespan_core::ManualControl {
        reason: String::new(),
        actor: "alice".into(),
        request_id: Some("unfreeze-verified".into()),
        at_ms: original_deadline + 10,
    }));
    assert_eq!(
        harness.active().validation_started_at_ms,
        Some(original_deadline + 10),
        "release starts a fresh bounded verification window"
    );
    let release = original_deadline + 10;
    assert!(
        harness
            .timer(release + harness.state.config.timeout_ms() - 1)
            .is_empty()
    );
    let commands = harness.timer(release + harness.state.config.timeout_ms());
    assert!(commands.iter().any(|command| matches!(
        command.action,
        Action::RemoveLabel { ref label } if label == "queue"
    )));
    assert!(harness.state.active.is_none());
}
