use super::*;
use crate::store::{InboundCommit, QueueEventRow, SqlSession, SqlStore, StateRecord};

use rusqlite::Connection;

fn row(at_ms: i64, kind: &str, pr: Option<i64>, source: &str, detail: &str) -> QueueEventRow {
    QueueEventRow {
        at_ms,
        kind: kind.into(),
        pr,
        generation: Some(1),
        source: source.into(),
        actor: None,
        request_id: None,
        a: None,
        b: Some("b".repeat(40)),
        c: None,
        s: None,
        detail_json: detail.into(),
    }
}

fn seed_store(rows: Vec<QueueEventRow>) -> SqlStore<Connection> {
    let store = SqlStore::open(Connection::open_in_memory().unwrap()).unwrap();
    store
        .commit_inbound(InboundCommit {
            delivery_id: "seed".into(),
            received_at_ms: 1,
            expected_generation: None,
            new_generation: 1,
            state_json: "{}".into(),
            outbox: vec![],
        })
        .unwrap();
    store
        .checkpoint_with_events(
            StateRecord {
                generation: 2,
                state_json: "{}".into(),
                updated_at_ms: 2_000_000,
            },
            &rows,
        )
        .unwrap();
    store
}

fn query(since_ms: u64, until_ms: u64, priority: PriorityFilter) -> StatsQuery {
    StatsQuery {
        since_ms,
        until_ms,
        priority,
    }
}

fn seed_episodes() -> SqlStore<Connection> {
    seed_store(vec![
        row(
            1_000_100,
            "enqueued",
            Some(1),
            "label",
            r#"{"type":"enqueued","label":"queue","urgent":false,"position":1}"#,
        ),
        row(
            1_000_200,
            "candidate_created",
            Some(1),
            "system",
            r#"{"type":"candidate_created"}"#,
        ),
        row(
            1_000_500,
            "checks_passed",
            Some(1),
            "system",
            r#"{"type":"checks_passed","checks":["verify"]}"#,
        ),
        row(
            1_001_000,
            "merged",
            Some(1),
            "system",
            r#"{"type":"merged","merge_sha":"s","parent_sha":"a","tree_sha":"c","matched":true}"#,
        ),
        row(
            1_000_300,
            "enqueued",
            Some(2),
            "label",
            r#"{"type":"enqueued","label":"queue","urgent":true,"position":1}"#,
        ),
        row(
            1_000_400,
            "candidate_created",
            Some(2),
            "system",
            r#"{"type":"candidate_created"}"#,
        ),
        row(
            1_001_100,
            "dequeued",
            Some(2),
            "system",
            r#"{"type":"dequeued","reason":"check_failed","message":"red"}"#,
        ),
        row(
            1_000_500,
            "enqueued",
            Some(3),
            "label",
            r#"{"type":"enqueued","label":"queue","urgent":false,"position":2}"#,
        ),
    ])
}

#[test]
fn episode_metrics_are_correct_and_priority_filtered() {
    let store = seed_episodes();
    let view = compute(
        &store,
        &query(1_000_000, 1_100_000, PriorityFilter::All),
        1_100_000,
    )
    .unwrap();
    assert_eq!(view.coverage.state, "complete");
    assert_eq!(view.totals.enqueues, 3);
    assert_eq!(view.totals.merges, 1);
    assert_eq!(view.totals.dequeues, 1);
    assert_eq!(view.totals.merge_rate, Some(0.5));
    assert_eq!(view.totals.queue_peak, 3);
    assert_eq!(view.totals.mean_queue_ms, Some(850));
    // PR1 wait 100/900; PR2 wait 100/800.
    assert_eq!(
        view.totals.wait_fraction,
        Some((100.0 / 900.0 + 100.0 / 800.0) / 2.0)
    );
    assert_eq!(view.durations.queue.sample, 2);
    assert_eq!(view.durations.queue.p95_ms, Some(900));
    assert_eq!(view.durations.ci.sample, 2);
    assert_eq!(view.durations.ci.avg_ms, Some(500));
    assert_eq!(view.durations.ci.p95_ms, Some(700));
    assert_eq!(view.totals.candidate_runs, 2);
    assert_eq!(view.totals.avg_attempts_per_merged, Some(1.0));
    assert_eq!(view.totals.candidate_failures, 1);
    assert_eq!(view.totals.candidate_failure_rate, Some(0.5));
    assert_eq!(view.coverage.open_episodes, 1);

    let outcome = |name: &str| {
        view.outcomes
            .iter()
            .find(|outcome| outcome.outcome == name)
            .unwrap()
            .count
    };
    assert_eq!(outcome("merged"), 1);
    assert_eq!(outcome("check_failed"), 1);

    let urgent = compute(
        &store,
        &query(1_000_000, 1_100_000, PriorityFilter::Urgent),
        1_100_000,
    )
    .unwrap();
    assert_eq!(urgent.totals.enqueues, 1);
    assert_eq!(urgent.totals.merges, 0);
    assert_eq!(urgent.totals.dequeues, 1);
    assert_eq!(urgent.totals.merge_rate, Some(0.0));
    assert_eq!(urgent.totals.queue_peak, 1);

    let normal = compute(
        &store,
        &query(1_000_000, 1_100_000, PriorityFilter::Normal),
        1_100_000,
    )
    .unwrap();
    assert_eq!(normal.totals.enqueues, 2);
    assert_eq!(normal.totals.merges, 1);
    assert_eq!(normal.totals.dequeues, 0);
    assert_eq!(normal.totals.merge_rate, Some(1.0));
    assert_eq!(normal.coverage.open_episodes, 1);

    let priorities = view
        .priorities
        .iter()
        .map(|item| (item.priority.as_str(), item.enqueues, item.merges))
        .collect::<Vec<_>>();
    assert_eq!(priorities, vec![("normal", 2, 1), ("urgent", 1, 0)]);
}

#[test]
fn repeated_pr_episodes_are_separate_and_later_enqueue_starts_again() {
    let store = seed_store(vec![
        row(
            1_000_100,
            "enqueued",
            Some(7),
            "label",
            r#"{"type":"enqueued","label":"queue","urgent":false,"position":1}"#,
        ),
        row(
            1_000_200,
            "candidate_created",
            Some(7),
            "system",
            r#"{"type":"candidate_created"}"#,
        ),
        row(
            1_000_300,
            "merged",
            Some(7),
            "system",
            r#"{"type":"merged"}"#,
        ),
        row(
            1_000_400,
            "enqueued",
            Some(7),
            "label",
            r#"{"type":"enqueued","label":"queue","urgent":false,"position":1}"#,
        ),
        row(
            1_000_500,
            "candidate_created",
            Some(7),
            "system",
            r#"{"type":"candidate_created"}"#,
        ),
        row(
            1_000_600,
            "dequeued",
            Some(7),
            "label",
            r#"{"type":"dequeued","reason":"label_removed"}"#,
        ),
    ]);
    let view = compute(
        &store,
        &query(1_000_000, 1_100_000, PriorityFilter::All),
        1_100_000,
    )
    .unwrap();
    assert_eq!(view.totals.enqueues, 2);
    assert_eq!(view.totals.merges, 1);
    assert_eq!(view.totals.dequeues, 1);
    assert_eq!(view.totals.merge_rate, Some(0.5));
    assert_eq!(view.coverage.open_episodes, 0);
    assert_eq!(
        view.outcomes
            .iter()
            .find(|outcome| outcome.outcome == "label_removed")
            .unwrap()
            .count,
        1
    );
}

#[test]
fn workflow_permission_dequeue_is_a_distinct_failed_outcome() {
    let store = seed_store(vec![
        row(
            1_000_100,
            "enqueued",
            Some(8),
            "label",
            r#"{"type":"enqueued","label":"queue","urgent":false,"position":1}"#,
        ),
        row(
            1_000_200,
            "candidate_created",
            Some(8),
            "system",
            r#"{"type":"candidate_created"}"#,
        ),
        row(
            1_001_100,
            "dequeued",
            Some(8),
            "system",
            r#"{"type":"dequeued","reason":"workflow_permission","message":"refused"}"#,
        ),
    ]);
    let view = compute(
        &store,
        &query(1_000_000, 1_100_000, PriorityFilter::All),
        1_100_000,
    )
    .unwrap();
    assert_eq!(view.totals.dequeues, 1);
    assert_eq!(view.totals.candidate_failures, 1);
    assert_eq!(
        view.outcomes
            .iter()
            .find(|outcome| outcome.outcome == "workflow_permission")
            .unwrap()
            .count,
        1
    );
    assert_eq!(
        view.outcomes
            .iter()
            .find(|outcome| outcome.outcome == "conflict")
            .unwrap()
            .count,
        0
    );
}

#[test]
fn panel_intents_are_not_applied_effects() {
    let store = seed_store(vec![
        row(
            1_000_100,
            "enqueued",
            Some(9),
            "label",
            r#"{"type":"enqueued","label":"queue","urgent":false,"position":1}"#,
        ),
        row(
            1_000_200,
            "dequeued",
            Some(9),
            "panel",
            r#"{"type":"panel","action":"dequeue","actor":"alice","permission":"write","result":"accepted","reason":"panel"}"#,
        ),
        row(
            1_000_300,
            "dequeued",
            Some(9),
            "label",
            r#"{"type":"dequeued","reason":"label_removed"}"#,
        ),
    ]);
    let view = compute(
        &store,
        &query(1_000_000, 1_100_000, PriorityFilter::All),
        1_100_000,
    )
    .unwrap();
    assert_eq!(view.totals.enqueues, 1);
    assert_eq!(view.totals.dequeues, 1);
    assert_eq!(view.totals.merge_rate, Some(0.0));
    assert_eq!(
        view.outcomes
            .iter()
            .find(|outcome| outcome.outcome == "console_comment")
            .unwrap()
            .count,
        0
    );
}

#[test]
fn rebuilds_waste_attempts_and_stay_in_the_failure_denominator() {
    let store = seed_store(vec![
        row(
            1_000_100,
            "enqueued",
            Some(4),
            "label",
            r#"{"type":"enqueued","label":"queue","urgent":false,"position":1}"#,
        ),
        row(
            1_000_200,
            "candidate_created",
            Some(4),
            "system",
            r#"{"type":"candidate_created"}"#,
        ),
        row(
            1_000_300,
            "candidate_rebuilt",
            Some(4),
            "system",
            r#"{"type":"candidate_rebuilt","reason":"base_moved","retired_generation":1,"head_sha":"b"}"#,
        ),
        row(
            1_000_400,
            "candidate_created",
            Some(4),
            "system",
            r#"{"type":"candidate_created"}"#,
        ),
        row(
            1_000_500,
            "interrupted",
            Some(4),
            "system",
            r#"{"type":"interrupted","by_pr":5,"position":1}"#,
        ),
        row(
            1_000_600,
            "candidate_created",
            Some(4),
            "system",
            r#"{"type":"candidate_created"}"#,
        ),
        row(
            1_000_700,
            "dequeued",
            Some(4),
            "system",
            r#"{"type":"dequeued","reason":"timed_out"}"#,
        ),
    ]);
    let view = compute(
        &store,
        &query(1_000_000, 1_100_000, PriorityFilter::All),
        1_100_000,
    )
    .unwrap();
    assert_eq!(view.totals.candidate_runs, 3);
    assert_eq!(view.totals.candidate_failures, 1);
    assert_eq!(view.totals.interrupted_candidates, 1);
    assert_eq!(view.totals.base_invalidated_candidates, 1);
    assert_eq!(view.totals.wasted_attempts, 2);
    assert_eq!(view.totals.avg_attempts_per_merged, None);
}

#[test]
fn window_is_hard_capped_and_overflow_is_not_partial() {
    let rows = (0..=MAX_STATS_EVENTS)
        .map(|index| {
            row(
                1_000_000 + index as i64,
                "enqueued",
                Some((index % 5 + 1) as i64),
                "label",
                r#"{"type":"enqueued","label":"queue","urgent":false,"position":1}"#,
            )
        })
        .collect();
    let store = seed_store(rows);
    let dense = compute(
        &store,
        &query(1_000_000, 2_000_000, PriorityFilter::All),
        2_000_000,
    )
    .unwrap();
    assert_eq!(dense.coverage.state, "window_too_dense");
    assert_eq!(dense.coverage.sampled_events, MAX_STATS_EVENTS as u64);
    assert_eq!(dense.totals.enqueues, 0);
    assert_eq!(dense.totals.merge_rate, None);
    assert!(dense.daily.is_empty());

    // Exactly the cap is complete, including a hot PR with many attempts.
    let rows = (0..MAX_STATS_EVENTS)
        .map(|index| {
            row(
                1_000_000 + index as i64,
                "candidate_created",
                Some(1),
                "system",
                r#"{"type":"candidate_created"}"#,
            )
        })
        .collect();
    let store = seed_store(rows);
    let complete = compute(
        &store,
        &query(1_000_000, 2_000_000, PriorityFilter::All),
        2_000_000,
    )
    .unwrap();
    assert_eq!(complete.coverage.state, "complete");
    assert_eq!(complete.coverage.sampled_events, MAX_STATS_EVENTS as u64);
}

#[test]
fn pruned_history_is_explicit_and_lookback_recovers_an_episode() {
    // The admission is older than the window but the merge is inside it.
    let store = seed_store(vec![
        row(
            900_000,
            "enqueued",
            Some(8),
            "label",
            r#"{"type":"enqueued","label":"queue","urgent":false,"position":1}"#,
        ),
        row(
            1_000_500,
            "merged",
            Some(8),
            "system",
            r#"{"type":"merged"}"#,
        ),
    ]);
    let view = compute(
        &store,
        &query(1_000_000, 1_100_000, PriorityFilter::All),
        1_100_000,
    )
    .unwrap();
    assert_eq!(view.coverage.lookback_episodes, 1);
    assert_eq!(
        view.totals.enqueues, 0,
        "the admission itself is not in the window"
    );
    assert_eq!(view.totals.merges, 1);
    assert_eq!(view.durations.queue.sample, 1);
    assert_eq!(view.durations.queue.avg_ms, Some(100_500));

    // A terminal with no admission at all is counted but never invented into a
    // duration or merge-rate denominator.
    let store = seed_store(vec![row(
        1_000_500,
        "dequeued",
        Some(99),
        "system",
        r#"{"type":"dequeued","reason":"closed"}"#,
    )]);
    let view = compute(
        &store,
        &query(1_000_000, 1_100_000, PriorityFilter::All),
        1_100_000,
    )
    .unwrap();
    assert_eq!(view.totals.merges, 0);
    assert_eq!(view.totals.dequeues, 0);
    assert_eq!(view.coverage.unknown_terminals, 1);
    assert_eq!(view.durations.queue.unknown, 1);
}

#[test]
fn requested_window_is_clipped_to_retention() {
    let now = crate::coordinator::HISTORY_RETENTION_MS + 5_000_000;
    let view = compute(
        &seed_store(vec![]),
        &query(0, now, PriorityFilter::All),
        now,
    )
    .unwrap();
    assert_eq!(view.window.retention_floor_ms, 5_000_000);
    assert_eq!(view.window.since_ms, 5_000_000);
    assert_eq!(view.window.requested_since_ms, 0);
    assert!(view.coverage.clipped_to_retention);
}

#[test]
fn stats_window_uses_the_at_id_index() {
    let store = seed_store(vec![]);
    let plan = store
        .backend()
        .query(
            "EXPLAIN QUERY PLAN SELECT id FROM queue_events INDEXED BY queue_events_at_id_idx \
             WHERE at_ms >= 0 AND at_ms < 10 ORDER BY at_ms, id LIMIT 10",
            &[],
        )
        .unwrap();
    let rendered = plan
        .iter()
        .map(|row| row.text(3).unwrap_or_default())
        .collect::<String>();
    assert!(
        rendered.contains("queue_events_at_id_idx"),
        "query plan must use the bounded index: {rendered}"
    );
}

#[test]
fn lookback_shares_the_raw_row_budget_and_reports_unrecovered_episodes() {
    // 9,998 filler rows + two terminal rows fill the 10,000-row main window,
    // leaving one raw row of lookback budget for two wanted prior episodes.
    let mut rows: Vec<QueueEventRow> = (0..9_998)
        .map(|index| {
            row(
                1_000_100 + index as i64,
                "candidate_created",
                Some(1),
                "system",
                r#"{"type":"candidate_created"}"#,
            )
        })
        .collect();
    rows.push(row(
        1_500_000,
        "merged",
        Some(2),
        "system",
        r#"{"type":"merged"}"#,
    ));
    rows.push(row(
        1_500_001,
        "dequeued",
        Some(3),
        "system",
        r#"{"type":"dequeued","reason":"closed"}"#,
    ));
    rows.push(row(
        900_000,
        "enqueued",
        Some(2),
        "label",
        r#"{"type":"enqueued","label":"queue","urgent":false,"position":1}"#,
    ));
    rows.push(row(
        900_001,
        "enqueued",
        Some(3),
        "label",
        r#"{"type":"enqueued","label":"queue","urgent":false,"position":2}"#,
    ));
    let store = seed_store(rows);
    let view = compute(
        &store,
        &query(1_000_000, 2_000_000, PriorityFilter::All),
        2_000_000,
    )
    .unwrap();
    assert_eq!(view.coverage.state, "complete");
    assert_eq!(view.coverage.sampled_events, 10_000);
    assert!(view.coverage.lookback_truncated);
    assert_eq!(view.coverage.lookback_episodes, 1);
    assert_eq!(view.coverage.unrecovered_prior_episodes, 1);
    assert_eq!(view.coverage.unknown_terminals, 1);
    assert_eq!(view.durations.queue.avg_ms, Some(600_000));
    assert_eq!(view.totals.merges, 1);
    assert_eq!(
        view.totals.dequeues, 0,
        "the unrecovered dequeue stays unknown"
    );
}

#[test]
fn lookback_spends_raw_budget_on_non_lifecycle_history() {
    let mut rows = vec![
        row(900_000, "enqueued", Some(1), "label", r#"{"urgent":false}"#),
        row(900_000, "enqueued", Some(2), "label", r#"{"urgent":true}"#),
        row(1_500_000, "merged", Some(1), "system", "{}"),
        row(1_500_001, "merged", Some(2), "system", "{}"),
    ];
    rows.extend((0..MAX_STATS_EVENTS).map(|index| {
        row(
            950_000 + index as i64,
            "candidate_created",
            Some(2),
            "system",
            "{}",
        )
    }));
    let view = compute(
        &seed_store(rows),
        &query(1_000_000, 2_000_000, PriorityFilter::All),
        2_000_000,
    )
    .unwrap();

    assert_eq!(view.coverage.state, "complete");
    assert_eq!(view.coverage.sampled_events, 2);
    assert!(view.coverage.lookback_truncated);
    assert_eq!(view.coverage.lookback_episodes, 1);
    assert_eq!(view.coverage.unrecovered_prior_episodes, 1);
    assert_eq!(view.coverage.unknown_terminals, 1);
    assert_eq!(view.totals.merges, 1);
    assert_eq!(view.durations.queue.sample, 1);
    assert_eq!(view.durations.queue.unknown, 1);
    assert_eq!(view.durations.queue.avg_ms, Some(600_000));
}

#[test]
fn lookback_query_uses_the_pr_at_id_index() {
    let store = seed_store(vec![]);
    let plan = store
        .backend()
        .query(
            &format!("EXPLAIN QUERY PLAN {}", lookback_sql(&[1, 2])),
            &[SqlValue::Integer(10), SqlValue::Integer(1)],
        )
        .unwrap();
    let rendered = plan
        .iter()
        .map(|row| row.text(3).unwrap_or_default())
        .collect::<String>();
    assert!(
        rendered.contains(
            "SEARCH queue_events USING INDEX queue_events_pr_at_id_desc_idx (pr=? AND at_ms<?)"
        ),
        "lookback must seek directly into its indexed PR/time ranges: {rendered}"
    );
    assert!(!rendered.contains("TEMP B-TREE"), "{rendered}");
}

#[test]
fn interruption_counts_at_event_time_without_a_replacement_admission() {
    let store = seed_store(vec![
        row(
            1_000_100,
            "enqueued",
            Some(11),
            "label",
            r#"{"type":"enqueued","label":"queue","urgent":false,"position":1}"#,
        ),
        row(
            1_000_200,
            "candidate_created",
            Some(11),
            "system",
            r#"{"type":"candidate_created"}"#,
        ),
        row(
            1_000_300,
            "interrupted",
            Some(11),
            "system",
            r#"{"type":"interrupted","by_pr":12,"position":1}"#,
        ),
    ]);
    let view = compute(
        &store,
        &query(1_000_000, 1_100_000, PriorityFilter::All),
        1_100_000,
    )
    .unwrap();
    assert_eq!(view.totals.enqueues, 1);
    assert_eq!(view.totals.candidate_runs, 1);
    assert_eq!(view.totals.interrupted_candidates, 1);
    assert_eq!(view.totals.wasted_attempts, 1);
    assert_eq!(view.coverage.open_episodes, 1);
}
