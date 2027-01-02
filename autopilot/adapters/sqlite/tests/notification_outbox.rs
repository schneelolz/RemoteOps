use chrono::{DateTime, Duration, TimeZone, Utc};
use remoteops_autopilot_core::{
    Checkpoint, EventSeq, HumanResolutionConfirmation, NotificationSeverity, RemoteSessionRecord,
    Revision, RunId, StoreError, TicketId, TicketRecord, TicketStatus, TicketStore,
};
use remoteops_autopilot_sqlite::{
    NewNotificationOutboxEntry, OutboxStatus, SCHEMA_VERSION, SqliteTicketStore,
    TicketNotificationPolicy,
};
use rusqlite::{Connection, params};
use serde_json::json;
use std::path::Path;
use tempfile::tempdir;

const LEGACY_V1_SCHEMA_DDL: &str = r"
CREATE TABLE tickets (
    ticket_id TEXT PRIMARY KEY NOT NULL,
    active_run_id TEXT NOT NULL,
    status_json TEXT NOT NULL,
    human_confirmation TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 0),
    last_event_seq INTEGER NOT NULL CHECK (last_event_seq >= 0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE ticket_events (
    ticket_id TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK (seq > 0),
    run_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (ticket_id, seq),
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);
CREATE TABLE checkpoints (
    ticket_id TEXT PRIMARY KEY NOT NULL,
    run_id TEXT NOT NULL,
    schema_version INTEGER NOT NULL CHECK (schema_version >= 1),
    revision INTEGER NOT NULL CHECK (revision >= 0),
    last_event_seq INTEGER NOT NULL CHECK (last_event_seq >= 0),
    checkpoint_json TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);
CREATE TABLE actions_and_approvals (
    seq_id INTEGER PRIMARY KEY AUTOINCREMENT,
    record_kind TEXT NOT NULL CHECK (record_kind IN ('action', 'approval')),
    record_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    status TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (record_kind, record_id),
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);
CREATE TABLE remote_sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ticket_id TEXT NOT NULL,
    session_id TEXT,
    generation INTEGER NOT NULL CHECK (generation >= 0),
    target_device_id TEXT,
    channel_kind_json TEXT,
    status TEXT NOT NULL,
    connected_at TEXT,
    released_at TEXT,
    release_outcome_json TEXT,
    is_current INTEGER NOT NULL CHECK (is_current IN (0, 1)),
    updated_at TEXT NOT NULL,
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);
CREATE UNIQUE INDEX idx_remote_sessions_one_current_per_ticket
    ON remote_sessions (ticket_id) WHERE is_current = 1;
CREATE TABLE step_commits (
    ticket_id TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    new_revision INTEGER NOT NULL CHECK (new_revision >= 0),
    last_event_seq INTEGER NOT NULL CHECK (last_event_seq >= 0),
    committed_at TEXT NOT NULL,
    PRIMARY KEY (ticket_id, idempotency_key),
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);
CREATE TABLE users (
    user_id TEXT PRIMARY KEY NOT NULL,
    username TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    role TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE models (
    profile_id TEXT PRIMARY KEY NOT NULL,
    provider_kind TEXT NOT NULL,
    display_name TEXT NOT NULL,
    model_name TEXT NOT NULL,
    endpoint_url TEXT,
    capabilities_json TEXT NOT NULL,
    config_json TEXT NOT NULL DEFAULT '{}',
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE context_sources (
    source_id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    scope TEXT NOT NULL,
    version TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    policy_rules_json TEXT,
    config_json TEXT NOT NULL DEFAULT '{}',
    enabled INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE notification_outbox (
    outbox_id INTEGER PRIMARY KEY AUTOINCREMENT,
    ticket_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    severity TEXT NOT NULL CHECK (severity IN ('info', 'warning', 'action_required', 'critical')),
    channel TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent', 'failed', 'dead_letter')),
    attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    next_attempt_at TEXT NOT NULL,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);
";

fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 2, 8, 0, 0)
        .single()
        .expect("固定时间合法")
}

fn make_ticket(ticket_id: &str, run_id: &str, now: DateTime<Utc>) -> (TicketRecord, Checkpoint) {
    let tid = TicketId::new(ticket_id).expect("ticket_id");
    let rid = RunId::new(run_id).expect("run_id");
    let ticket = TicketRecord {
        ticket_id: tid.clone(),
        active_run_id: rid.clone(),
        status: TicketStatus::Running,
        human_confirmation: HumanResolutionConfirmation::Pending,
        revision: Revision::INITIAL,
        last_event_seq: EventSeq::ZERO,
        remote_session: RemoteSessionRecord::disconnected(),
        created_at: now,
        updated_at: now,
    };
    let checkpoint = Checkpoint::new(tid, rid, Revision::INITIAL, EventSeq::ZERO, now);
    (ticket, checkpoint)
}

fn seed_legacy_v1_database(db_path: &Path, now: DateTime<Utc>) {
    let now_rfc3339 = now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let raw = Connection::open(db_path).expect("create v1 db");
    raw.pragma_update(None, "foreign_keys", "ON").expect("fk");
    raw.execute_batch(LEGACY_V1_SCHEMA_DDL)
        .expect("create v1 schema");

    let (ticket, cp) = make_ticket("tkt-v1-legacy", "run-v1", now);
    raw.execute(
        "INSERT INTO tickets (
            ticket_id, active_run_id, status_json, human_confirmation,
            revision, last_event_seq, created_at, updated_at
        ) VALUES (?1, ?2, ?3, 'pending', 0, 1, ?4, ?4)",
        params![
            ticket.ticket_id.as_str(),
            ticket.active_run_id.as_str(),
            serde_json::to_string(&ticket.status).expect("status json"),
            now_rfc3339,
        ],
    )
    .expect("insert legacy ticket");

    raw.execute(
        "INSERT INTO checkpoints (
            ticket_id, run_id, schema_version, revision, last_event_seq, checkpoint_json, updated_at
        ) VALUES (?1, ?2, 1, 0, 1, ?3, ?4)",
        params![
            ticket.ticket_id.as_str(),
            ticket.active_run_id.as_str(),
            serde_json::to_string(&cp).expect("cp json"),
            now_rfc3339,
        ],
    )
    .expect("insert legacy checkpoint");

    raw.execute(
        "INSERT INTO ticket_events (
            ticket_id, seq, run_id, event_type, payload_json, created_at
        ) VALUES (?1, 1, ?2, 'ticket_created', '{\"prompt\":\"legacy\"}', ?3)",
        params![
            ticket.ticket_id.as_str(),
            ticket.active_run_id.as_str(),
            now_rfc3339
        ],
    )
    .expect("insert legacy event");

    raw.execute(
        "INSERT INTO notification_outbox (
            ticket_id, run_id, severity, channel, payload_json,
            status, attempt_count, next_attempt_at, last_error, created_at, updated_at
        ) VALUES (?1, ?2, 'action_required', 'legacy-hook', '{\"title\":\"legacy\"}',
                  'pending', 0, ?3, NULL, ?3, ?3)",
        params![
            ticket.ticket_id.as_str(),
            ticket.active_run_id.as_str(),
            now_rfc3339
        ],
    )
    .expect("insert legacy outbox row");

    raw.pragma_update(None, "user_version", 1_i64)
        .expect("set v1 user_version");
}

#[tokio::test]
async fn real_disk_v1_to_v2_migration_preserves_data_and_backfills_delivery_id() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("legacy_v1.sqlite3");
    let now = fixed_time();
    seed_legacy_v1_database(&db_path, now);

    // 用新版 SqliteTicketStore::open 平滑升级至 v2。
    let store = SqliteTicketStore::open(&db_path).expect("upgrade v1 -> v2");
    let tid = TicketId::new("tkt-v1-legacy").expect("tid");

    let loaded = store
        .load_ticket(&tid)
        .await
        .expect("load ticket")
        .expect("ticket preserved");
    assert_eq!(loaded.ticket_id, tid);

    let events = store
        .list_events(&tid, None, 10)
        .await
        .expect("load events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, "ticket_created");

    let outbox = store
        .list_ticket_notifications(&tid, 10)
        .expect("list migrated outbox");
    assert_eq!(outbox.len(), 1);
    assert_ne!(outbox[0].delivery_id, "");
    assert_eq!(outbox[0].channel, "legacy-hook");
    assert_eq!(outbox[0].status, OutboxStatus::Pending);

    let policy = TicketNotificationPolicy {
        ticket_id: tid.clone(),
        muted: true,
        channels: Vec::new(),
        updated_at: now + Duration::seconds(5),
    };
    store
        .set_ticket_notification_policy(&policy)
        .expect("write policy after migration");
    assert_eq!(
        store
            .get_ticket_notification_policy(&tid)
            .expect("read policy"),
        Some(policy)
    );
    drop(store);

    // 核验 user_version == 2 与唯一索引存在，再重开验证幂等。
    let raw = Connection::open(&db_path).expect("reopen raw");
    let ver: u32 = raw
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("user_version");
    assert_eq!(ver, SCHEMA_VERSION);
    assert_eq!(ver, 2);

    let idx_exists: Option<i64> = raw
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_notification_outbox_delivery_id'",
            [],
            |row| row.get(0),
        )
        .ok();
    assert_eq!(idx_exists, Some(1));
    drop(raw);

    let reopened = SqliteTicketStore::open(&db_path).expect("idempotent reopen");
    assert_eq!(
        reopened
            .list_ticket_notifications(&tid, 10)
            .expect("still readable")[0]
            .delivery_id,
        outbox[0].delivery_id
    );
}

#[tokio::test]
async fn notification_policy_crud_persistence_and_cascade_delete() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("policy.sqlite3");
    let now = fixed_time();
    let tid = TicketId::new("tkt-policy").expect("tid");

    {
        let store = SqliteTicketStore::open(&db_path).expect("open");
        let missing = TicketNotificationPolicy {
            ticket_id: tid.clone(),
            muted: false,
            channels: vec!["ops-hook".to_owned()],
            updated_at: now,
        };
        assert!(matches!(
            store.set_ticket_notification_policy(&missing),
            Err(StoreError::NotFound(_))
        ));

        let (ticket, cp) = make_ticket("tkt-policy", "run-p1", now);
        store.create_ticket(ticket, cp).await.expect("create");
        assert_eq!(
            store.get_ticket_notification_policy(&tid).expect("none"),
            None
        );

        let initial = TicketNotificationPolicy {
            ticket_id: tid.clone(),
            muted: false,
            channels: vec![
                "ops-hook".to_owned(),
                "tg-oncall".to_owned(),
                "ops-hook".to_owned(),
            ],
            updated_at: now,
        };
        store
            .set_ticket_notification_policy(&initial)
            .expect("insert policy");
        let got = store
            .get_ticket_notification_policy(&tid)
            .expect("get")
            .expect("some");
        assert!(!got.muted);
        assert_eq!(got.channels, vec!["ops-hook", "tg-oncall"]);

        let muted = TicketNotificationPolicy {
            ticket_id: tid.clone(),
            muted: true,
            channels: Vec::new(),
            updated_at: now + Duration::seconds(10),
        };
        store
            .set_ticket_notification_policy(&muted)
            .expect("update policy");
    }

    {
        let reopened = SqliteTicketStore::open(&db_path).expect("reopen");
        let got = reopened
            .get_ticket_notification_policy(&tid)
            .expect("get after reopen")
            .expect("persisted");
        assert!(got.muted);
        assert_eq!(got.channels, Vec::<String>::new());
        assert_eq!(got.updated_at, now + Duration::seconds(10));
    }

    let raw = Connection::open(&db_path).expect("raw open");
    raw.pragma_update(None, "foreign_keys", "ON").expect("fk");
    raw.execute(
        "DELETE FROM tickets WHERE ticket_id = ?1",
        params![tid.as_str()],
    )
    .expect("delete ticket");
    let remaining: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM ticket_notification_policies WHERE ticket_id = ?1",
            params![tid.as_str()],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(remaining, 0);
}

fn sample_outbox_payload(now: DateTime<Utc>) -> String {
    json!({
        "ticket_id": "tkt-outbox",
        "run_id": "run-o1",
        "severity": "action_required",
        "title": "需要人工补充信息",
        "message": "请确认服务端口",
        "waiting_reason": "need_info",
        "occurred_at": now,
    })
    .to_string()
}

#[tokio::test]
async fn notification_outbox_due_ordering_and_delivery_id_uniqueness() {
    let store = SqliteTicketStore::open_in_memory().expect("open mem");
    let now = fixed_time();
    let (ticket, cp) = make_ticket("tkt-outbox", "run-o1", now);
    store.create_ticket(ticket, cp).await.expect("create");
    let tid = TicketId::new("tkt-outbox").expect("tid");
    let rid = RunId::new("run-o1").expect("rid");
    let payload = sample_outbox_payload(now);

    let first = store
        .enqueue_notification(&NewNotificationOutboxEntry {
            delivery_id: None,
            ticket_id: tid.clone(),
            run_id: rid.clone(),
            severity: NotificationSeverity::ActionRequired,
            channel: "ops-hook".to_owned(),
            payload_json: payload.clone(),
            next_attempt_at: now + Duration::seconds(20),
            created_at: now,
        })
        .expect("enqueue first");
    assert_ne!(first.delivery_id, "");
    assert_eq!(first.status, OutboxStatus::Pending);
    assert_eq!(first.attempt_count, 0);

    let second = store
        .enqueue_notification(&NewNotificationOutboxEntry {
            delivery_id: Some("dlv-fixed-stable-1".to_owned()),
            ticket_id: tid.clone(),
            run_id: rid.clone(),
            severity: NotificationSeverity::Critical,
            channel: "tg-oncall".to_owned(),
            payload_json: payload.clone(),
            next_attempt_at: now + Duration::seconds(5),
            created_at: now,
        })
        .expect("enqueue second");
    assert_eq!(second.delivery_id, "dlv-fixed-stable-1");

    let dup = store.enqueue_notification(&NewNotificationOutboxEntry {
        delivery_id: Some("dlv-fixed-stable-1".to_owned()),
        ticket_id: tid,
        run_id: rid,
        severity: NotificationSeverity::Info,
        channel: "ops-hook".to_owned(),
        payload_json: payload,
        next_attempt_at: now,
        created_at: now,
    });
    assert!(dup.is_err(), "重复 delivery_id 必须被唯一索引拒绝");

    let due_early = store
        .list_due_notifications(now + Duration::seconds(10), 10)
        .expect("due early");
    assert_eq!(
        due_early.iter().map(|e| e.outbox_id).collect::<Vec<_>>(),
        vec![second.outbox_id]
    );

    let due_all = store
        .list_due_notifications(now + Duration::seconds(30), 10)
        .expect("due all");
    assert_eq!(
        due_all.iter().map(|e| e.outbox_id).collect::<Vec<_>>(),
        vec![second.outbox_id, first.outbox_id]
    );
}

#[tokio::test]
async fn notification_outbox_retry_sent_dead_letter_and_history_limit() {
    let store = SqliteTicketStore::open_in_memory().expect("open mem");
    let now = fixed_time();
    let (ticket, cp) = make_ticket("tkt-outbox", "run-o1", now);
    store.create_ticket(ticket, cp).await.expect("create");
    let tid = TicketId::new("tkt-outbox").expect("tid");
    let rid = RunId::new("run-o1").expect("rid");
    let payload = sample_outbox_payload(now);

    let first = store
        .enqueue_notification(&NewNotificationOutboxEntry {
            delivery_id: None,
            ticket_id: tid.clone(),
            run_id: rid.clone(),
            severity: NotificationSeverity::ActionRequired,
            channel: "ops-hook".to_owned(),
            payload_json: payload.clone(),
            next_attempt_at: now,
            created_at: now,
        })
        .expect("enqueue first");
    let second = store
        .enqueue_notification(&NewNotificationOutboxEntry {
            delivery_id: None,
            ticket_id: tid.clone(),
            run_id: rid,
            severity: NotificationSeverity::Critical,
            channel: "tg-oncall".to_owned(),
            payload_json: payload,
            next_attempt_at: now,
            created_at: now,
        })
        .expect("enqueue second");

    store
        .mark_notification_retry(
            first.outbox_id,
            now + Duration::seconds(60),
            "http_status_503",
            now + Duration::seconds(1),
        )
        .expect("mark retry");
    store
        .mark_notification_sent(second.outbox_id, now + Duration::seconds(2))
        .expect("mark sent");

    assert_eq!(
        store
            .list_due_notifications(now + Duration::seconds(30), 10)
            .expect("before backoff")
            .len(),
        0
    );

    let due_retry = store
        .list_due_notifications(now + Duration::seconds(65), 10)
        .expect("due retry");
    assert_eq!(due_retry.len(), 1);
    assert_eq!(due_retry[0].delivery_id, first.delivery_id);
    assert_eq!(due_retry[0].attempt_count, 1);
    assert_eq!(due_retry[0].status, OutboxStatus::Failed);
    assert_eq!(due_retry[0].last_error.as_deref(), Some("http_status_503"));

    store
        .mark_notification_dead_letter(
            first.outbox_id,
            "http_status_400",
            now + Duration::seconds(66),
        )
        .expect("mark dead letter");
    assert_eq!(
        store
            .list_due_notifications(now + Duration::seconds(1000), 10)
            .expect("empty due")
            .len(),
        0
    );

    let history = store.list_ticket_notifications(&tid, 50).expect("history");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].outbox_id, second.outbox_id);
    assert_eq!(history[0].status, OutboxStatus::Sent);
    assert_eq!(history[1].outbox_id, first.outbox_id);
    assert_eq!(history[1].status, OutboxStatus::DeadLetter);
    assert_eq!(history[1].attempt_count, 2);

    assert_eq!(
        store
            .list_ticket_notifications(&tid, 0)
            .expect("clamped min")
            .len(),
        1
    );
}
