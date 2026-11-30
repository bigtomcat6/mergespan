//! Append-only queue-event persistence and read queries.
//!
//! Events are produced by the pure reducer ([`mergespan_core::QueueEvent`])
//! and by dashboard operations. The runtime writes them in the same SQLite
//! transaction as the state that produced them; this module only maps them to
//! rows and reads them back for the dashboard.
//!
//! The read side never mutates. A page is newest-first and uses an opaque
//! numeric cursor (the last row id), so a client can page without offsets.

use serde::{Deserialize, Serialize};

use mergespan_core::{EventKind, EventShas, QueueEvent};
use serde_json::Value;

use crate::store::{SqlStore, SqlValue, StoreError};

/// Convert reducer events into bindable rows.
pub fn rows_for(
    events: &[QueueEvent],
    at_ms: i64,
) -> Result<Vec<crate::store::QueueEventRow>, StoreError> {
    events
        .iter()
        .map(|event| {
            let detail_json = serde_json::to_string(&event.detail)
                .map_err(|_| StoreError::InvalidValue("event.detail"))?;
            Ok(crate::store::QueueEventRow {
                at_ms,
                kind: serde_json::to_value(event.kind)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .ok_or(StoreError::InvalidValue("event.kind"))?,
                pr: event
                    .pr
                    .map(i64::try_from)
                    .transpose()
                    .map_err(|_| StoreError::InvalidValue("event.pr"))?,
                generation: event
                    .generation
                    .map(i64::try_from)
                    .transpose()
                    .map_err(|_| StoreError::InvalidValue("event.generation"))?,
                source: serde_json::to_value(event.source)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .ok_or(StoreError::InvalidValue("event.source"))?,
                actor: event.actor.clone(),
                request_id: event.request_id.clone(),
                a: event.shas.a.clone(),
                b: event.shas.b.clone(),
                c: event.shas.c.clone(),
                s: event.shas.s.clone(),
                detail_json,
            })
        })
        .collect()
}

/// One event as the dashboard sees it (§3 `EventView`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventView {
    /// Stable string id, used as the pagination cursor.
    pub id: String,
    pub at_ms: u64,
    pub kind: String,
    pub pr: Option<u64>,
    pub generation: Option<u64>,
    pub source: String,
    pub actor: Option<String>,
    pub request_id: Option<String>,
    pub shas: EventShas,
    pub detail: Value,
    /// Cached PR title. Additive to §3; omitted when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Cached PR author. Additive to §3; omitted when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

/// Event page filters. All filters are optional; an empty filter returns the
/// newest page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventQuery {
    /// Restrict to these kinds (`enqueued`, `merged`, ...).
    pub kinds: Vec<String>,
    /// Restrict to one pull request.
    pub pr: Option<u64>,
    /// Restrict to events whose A/B/C/S commit starts with this value.
    pub sha: Option<String>,
    /// Inclusive lower timestamp bound.
    pub since_ms: Option<u64>,
    /// Exclusive upper timestamp bound.
    pub until_ms: Option<u64>,
    /// Opaque cursor: return rows older than this id.
    pub cursor: Option<String>,
    /// Page size; clamped to [`MAX_EVENT_PAGE`].
    pub limit: usize,
}

/// Maximum page size accepted by [`load_events`].
pub const MAX_EVENT_PAGE: usize = 100;
/// Default page size for the events page.
pub const DEFAULT_EVENT_PAGE: usize = 50;
/// Maximum rows returned by the diagnostics delivery log.
pub const MAX_DELIVERIES: usize = 50;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventPage {
    pub events: Vec<EventView>,
    pub next_cursor: Option<String>,
}

/// Run one filtered, newest-first event query.
pub fn load_events<B: crate::store::SqlExecutor>(
    store: &SqlStore<B>,
    query: &EventQuery,
    pr_info: &std::collections::BTreeMap<u64, crate::coordinator::PrInfo>,
) -> Result<EventPage, StoreError> {
    let limit = if query.limit == 0 {
        DEFAULT_EVENT_PAGE
    } else {
        query.limit.min(MAX_EVENT_PAGE)
    };
    let mut sql = String::from(
        "SELECT id, at_ms, kind, pr, generation, source, actor, request_id, a, b, c, s, \
         detail_json FROM queue_events WHERE 1 = 1",
    );
    let mut params: Vec<SqlValue> = Vec::new();
    if let Some(pr) = query.pr {
        sql.push_str(" AND pr = ?");
        params.push(SqlValue::Integer(pr as i64));
    }
    if let Some(sha) = query
        .sha
        .as_deref()
        .map(str::trim)
        .filter(|sha| sha.len() >= 7 && sha.chars().all(|ch| ch.is_ascii_hexdigit()))
    {
        sql.push_str(
            " AND (substr(a, 1, ?) = ? OR substr(b, 1, ?) = ? OR substr(c, 1, ?) = ? \
             OR substr(s, 1, ?) = ?)",
        );
        let len = sha.len() as i64;
        for _ in 0..4 {
            params.push(SqlValue::Integer(len));
            params.push(SqlValue::Text(sha.to_owned()));
        }
    }
    if !query.kinds.is_empty() {
        sql.push_str(" AND kind IN (");
        for (index, kind) in query.kinds.iter().enumerate() {
            if index > 0 {
                sql.push(',');
            }
            sql.push('?');
            params.push(SqlValue::Text(kind.clone()));
        }
        sql.push(')');
    }
    if let Some(since) = query.since_ms {
        sql.push_str(" AND at_ms >= ?");
        params.push(SqlValue::Integer(since as i64));
    }
    if let Some(until) = query.until_ms {
        sql.push_str(" AND at_ms < ?");
        params.push(SqlValue::Integer(until as i64));
    }
    if let Some(cursor) = query
        .cursor
        .as_deref()
        .and_then(|cursor| cursor.parse::<i64>().ok())
    {
        sql.push_str(" AND id < ?");
        params.push(SqlValue::Integer(cursor));
    }
    sql.push_str(" ORDER BY id DESC LIMIT ?");
    // One extra row detects whether another page exists.
    params.push(SqlValue::Integer((limit + 1) as i64));

    let rows = store.backend().query(&sql, &params)?;
    let mut events = Vec::with_capacity(rows.len().min(limit));
    for row in rows.iter().take(limit) {
        events.push(event_view(row, pr_info)?);
    }
    let next_cursor = (rows.len() > limit)
        .then(|| events.last().map(|event| event.id.clone()))
        .flatten();
    Ok(EventPage {
        events,
        next_cursor,
    })
}

/// All retained events for one pull request, oldest first.
pub fn load_pr_events<B: crate::store::SqlExecutor>(
    store: &SqlStore<B>,
    pr: u64,
    pr_info: &std::collections::BTreeMap<u64, crate::coordinator::PrInfo>,
) -> Result<Vec<EventView>, StoreError> {
    let rows = store.backend().query(
        "SELECT id, at_ms, kind, pr, generation, source, actor, request_id, a, b, c, s, \
         detail_json FROM queue_events WHERE pr = ? ORDER BY id ASC",
        &[SqlValue::Integer(pr as i64)],
    )?;
    rows.iter().map(|row| event_view(row, pr_info)).collect()
}

/// One row of the diagnostics delivery log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryView {
    pub at_ms: u64,
    pub delivery_id: String,
    pub event: Option<String>,
    pub action: Option<String>,
    pub result: String,
}

/// Newest delivery attempts that reached repository storage.
pub fn load_deliveries<B: crate::store::SqlExecutor>(
    store: &SqlStore<B>,
    limit: usize,
) -> Result<Vec<DeliveryView>, StoreError> {
    let limit = limit.clamp(1, MAX_DELIVERIES);
    let rows = store.backend().query(
        "SELECT at_ms, delivery_id, event, action, result FROM delivery_attempts \
         ORDER BY id DESC LIMIT ?",
        &[SqlValue::Integer(limit as i64)],
    )?;
    let mut deliveries = Vec::with_capacity(rows.len());
    for row in rows {
        deliveries.push(DeliveryView {
            at_ms: u64::try_from(row.integer(0)?).unwrap_or_default(),
            delivery_id: row.text(1)?.to_owned(),
            event: row.optional_text(2)?.map(str::to_owned),
            action: row.optional_text(3)?.map(str::to_owned),
            result: row.text(4)?.to_owned(),
        });
    }
    Ok(deliveries)
}

fn event_view(
    row: &crate::store::SqlRow,
    pr_info: &std::collections::BTreeMap<u64, crate::coordinator::PrInfo>,
) -> Result<EventView, StoreError> {
    let id = row.integer(0)?;
    let pr = row
        .optional_integer(3)?
        .and_then(|pr| u64::try_from(pr).ok());
    let info = pr.and_then(|pr| pr_info.get(&pr));
    let kind = row.text(2)?.to_owned();
    if !kind_is_known(&kind) {
        return Err(StoreError::InvalidValue("event.kind"));
    }
    Ok(EventView {
        id: id.to_string(),
        at_ms: u64::try_from(row.integer(1)?).unwrap_or_default(),
        kind,
        pr,
        generation: row
            .optional_integer(4)?
            .and_then(|value| u64::try_from(value).ok()),
        source: row.text(5)?.to_owned(),
        actor: row.optional_text(6)?.map(str::to_owned),
        request_id: row.optional_text(7)?.map(str::to_owned),
        shas: EventShas {
            a: row.optional_text(8)?.map(str::to_owned),
            b: row.optional_text(9)?.map(str::to_owned),
            c: row.optional_text(10)?.map(str::to_owned),
            s: row.optional_text(11)?.map(str::to_owned),
        },
        detail: serde_json::from_str(row.text(12)?)
            .map_err(|_| StoreError::InvalidValue("event.detail"))?,
        title: info.map(|info| info.title.clone()),
        author: info.and_then(|info| info.author.clone()),
    })
}

/// Every event kind in the dashboard contract, in a stable order.
pub const KINDS: [EventKind; 17] = [
    EventKind::Enqueued,
    EventKind::Urgent,
    EventKind::CandidateCreated,
    EventKind::CandidateRebuilt,
    EventKind::Interrupted,
    EventKind::ChecksPassed,
    EventKind::Verified,
    EventKind::Merged,
    EventKind::Dequeued,
    EventKind::Paused,
    EventKind::Resumed,
    EventKind::ReconcileRequested,
    EventKind::ManualPaused,
    EventKind::ManualResumed,
    EventKind::Frozen,
    EventKind::Unfrozen,
    EventKind::CommandRequested,
];

fn kind_is_known(kind: &str) -> bool {
    KINDS.iter().any(|known| kind_str(*known) == kind)
}

/// Parse a dashboard `kinds` query value. Unknown values are ignored.
pub fn parse_kinds(values: impl IntoIterator<Item = String>) -> Vec<String> {
    values
        .into_iter()
        .filter(|value| KINDS.iter().any(|kind| kind_str(*kind) == value))
        .collect()
}

/// Parse the free-text `q` filter into a PR number or SHA prefix.
pub fn parse_search(search: &str) -> (Option<u64>, Option<String>) {
    let search = search.trim();
    if search.is_empty() {
        return (None, None);
    }
    if search.chars().all(|ch| ch.is_ascii_digit()) {
        if let Ok(pr) = search.parse::<u64>() {
            return (Some(pr), None);
        }
    }
    if search.len() >= 7 && search.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return (None, Some(search.to_owned()));
    }
    (None, None)
}

/// `EventKind` round-trip for tests and diagnostics.
pub fn kind_str(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Enqueued => "enqueued",
        EventKind::Urgent => "urgent",
        EventKind::CandidateCreated => "candidate_created",
        EventKind::CandidateRebuilt => "candidate_rebuilt",
        EventKind::Interrupted => "interrupted",
        EventKind::ChecksPassed => "checks_passed",
        EventKind::Verified => "verified",
        EventKind::Merged => "merged",
        EventKind::Dequeued => "dequeued",
        EventKind::Paused => "paused",
        EventKind::Resumed => "resumed",
        EventKind::ReconcileRequested => "reconcile_requested",
        EventKind::ManualPaused => "manual_paused",
        EventKind::ManualResumed => "manual_resumed",
        EventKind::Frozen => "frozen",
        EventKind::Unfrozen => "unfrozen",
        EventKind::CommandRequested => "command_requested",
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::coordinator::PrInfo;
    use crate::store::{DeliveryAttempt, InboundCommit};

    use rusqlite::Connection;

    fn store() -> SqlStore<Connection> {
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
    }

    fn event(kind: EventKind, pr: Option<u64>, at_ms: i64, sha: &str) -> QueueEvent {
        let _ = at_ms;
        QueueEvent::system(
            kind,
            pr,
            Some(1),
            EventShas {
                b: Some(sha.repeat(40)),
                ..EventShas::default()
            },
            mergespan_core::EventDetail::Urgent { position: 1 },
        )
    }

    fn rows_at(events: &[QueueEvent], at_ms: &[i64]) -> Vec<crate::store::QueueEventRow> {
        events
            .iter()
            .zip(at_ms)
            .flat_map(|(event, at)| rows_for(std::slice::from_ref(event), *at).unwrap())
            .collect()
    }

    #[test]
    fn rows_round_trip_and_pages_filter() {
        let store = store();
        let events = vec![
            event(EventKind::Enqueued, Some(7), 0, "a"),
            event(EventKind::ChecksPassed, Some(7), 0, "b"),
            event(EventKind::Merged, Some(7), 0, "c"),
            event(EventKind::Paused, None, 0, "d"),
        ];
        let rows = rows_at(&events, &[100, 200, 300, 400]);
        store
            .checkpoint_with_events(
                crate::store::StateRecord {
                    generation: 2,
                    state_json: "{}".into(),
                    updated_at_ms: 500,
                },
                &rows,
            )
            .unwrap();

        let all = load_events(&store, &EventQuery::default(), &Default::default()).unwrap();
        assert_eq!(all.events.len(), 4);
        assert_eq!(all.events[0].kind, "paused");
        assert_eq!(all.events[0].id, "4");
        assert_eq!(all.events[0].at_ms, 400);
        assert_eq!(all.next_cursor, None);

        let page = load_events(
            &store,
            &EventQuery {
                limit: 2,
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        assert_eq!(page.events.len(), 2);
        assert_eq!(page.events[0].kind, "paused");
        assert_eq!(page.next_cursor.as_deref(), Some("3"));
        let older = load_events(
            &store,
            &EventQuery {
                limit: 2,
                cursor: page.next_cursor.clone(),
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        assert_eq!(older.events.len(), 2);
        assert_eq!(older.events[0].id, "2");
        assert_eq!(older.next_cursor, None);

        let by_kind = load_events(
            &store,
            &EventQuery {
                kinds: vec!["merged".into(), "paused".into()],
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        assert_eq!(by_kind.events.len(), 2);
        assert!(by_kind
            .events
            .iter()
            .all(|event| event.pr == Some(7) || event.pr.is_none()));

        let by_pr = load_events(
            &store,
            &EventQuery {
                pr: Some(7),
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        assert_eq!(by_pr.events.len(), 3);

        let by_sha = load_events(
            &store,
            &EventQuery {
                sha: Some("c".repeat(12)),
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        assert_eq!(by_sha.events.len(), 1);
        assert_eq!(by_sha.events[0].kind, "merged");

        let by_time = load_events(
            &store,
            &EventQuery {
                since_ms: Some(250),
                ..Default::default()
            },
            &Default::default(),
        )
        .unwrap();
        assert_eq!(by_time.events.len(), 2);
    }

    #[test]
    fn pr_timeline_is_ascending_and_carries_cached_info() {
        let store = store();
        let rows = rows_for(
            &[
                event(EventKind::Enqueued, Some(7), 100, "a"),
                event(EventKind::Verified, Some(7), 200, "b"),
            ],
            300,
        )
        .unwrap();
        store
            .checkpoint_with_events(
                crate::store::StateRecord {
                    generation: 2,
                    state_json: "{}".into(),
                    updated_at_ms: 300,
                },
                &rows,
            )
            .unwrap();
        let mut info = std::collections::BTreeMap::new();
        info.insert(
            7,
            PrInfo {
                pr: 7,
                title: "Add the thing".into(),
                author: Some("alice".into()),
                updated_at_ms: 300,
            },
        );
        let timeline = load_pr_events(&store, 7, &info).unwrap();
        assert_eq!(timeline.len(), 2);
        assert_eq!(timeline[0].kind, "enqueued");
        assert_eq!(timeline[0].title.as_deref(), Some("Add the thing"));
        assert_eq!(timeline[0].author.as_deref(), Some("alice"));
    }

    #[test]
    fn deliveries_are_newest_first_and_bounded() {
        let store = store();
        for (index, result) in ["processed", "duplicate", "processed"].iter().enumerate() {
            store
                .record_delivery_attempt(DeliveryAttempt {
                    delivery_id: format!("d-{index}"),
                    at_ms: 10 + index as i64,
                    event: Some("pull_request".into()),
                    action: Some("labeled".into()),
                    result: (*result).into(),
                })
                .unwrap();
        }
        let deliveries = load_deliveries(&store, 2).unwrap();
        assert_eq!(deliveries.len(), 2);
        assert_eq!(deliveries[0].delivery_id, "d-2");
        assert_eq!(deliveries[1].delivery_id, "d-1");
        assert_eq!(deliveries[1].result, "duplicate");
        assert_eq!(deliveries[0].event.as_deref(), Some("pull_request"));
        assert_eq!(load_deliveries(&store, 0).unwrap().len(), 1);
    }

    #[test]
    fn search_parses_pr_numbers_and_sha_prefixes() {
        assert_eq!(parse_search("127"), (Some(127), None));
        assert_eq!(
            parse_search(&"abcdef1".repeat(5)[..]),
            (None, Some("abcdef1".repeat(5)))
        );
        assert_eq!(parse_search("not-a-pr"), (None, None));
        assert_eq!(parse_search(""), (None, None));
        assert_eq!(
            parse_kinds(["merged".into(), "bogus".into()]),
            vec!["merged"]
        );
    }
}
