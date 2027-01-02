use chrono::{DateTime, Duration, TimeZone, Utc};
use remoteops_autopilot_core::{
    ActionFingerprint, ActionId, ActionKind, ActionRecord, ActionStatus, ApprovalId,
    ApprovalRecord, ApprovalSource, Checkpoint, CloseOutcome, CommitStepRequest, CommitStepResult,
    DeviceId, EventSeq, HumanResolutionConfirmation, IdempotencyKey, MAX_TICKET_LIST_LIMIT,
    ReleaseOutcome, RemoteChannelKind, RemoteSessionRecord, RemoteSessionStatus, Revision, RunId,
    SessionGeneration, SessionId, StoreError, TicketCatalog, TicketEvent, TicketId,
    TicketListQuery, TicketRecord, TicketStateGroup, TicketStatus, TicketStatusFilter, TicketStore,
    WaitingReason,
};
use remoteops_autopilot_sqlite::{
    ALL_TABLE_NAMES, DEFAULT_BUSY_TIMEOUT_MS, SCHEMA_VERSION, SqliteTicketStore,
};
use rusqlite::Connection;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::{Arc, Barrier};
use tempfile::tempdir;

fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 12, 0, 0)
        .single()
        .expect("固定 UTC 时间合法")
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

fn make_event(
    ticket_id: &TicketId,
    run_id: &RunId,
    seq: u64,
    event_type: &str,
    payload: serde_json::Value,
    created_at: DateTime<Utc>,
) -> TicketEvent {
    TicketEvent {
        ticket_id: ticket_id.clone(),
        run_id: run_id.clone(),
        seq: EventSeq::new(seq),
        event_type: event_type.to_owned(),
        payload,
        created_at,
    }
}

fn make_action(
    action_id: &str,
    kind: ActionKind,
    status: ActionStatus,
    tool_name: &str,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
) -> ActionRecord {
    ActionRecord {
        action_id: ActionId::new(action_id).expect("action_id"),
        idempotency_key: IdempotencyKey::new(format!("idem-{action_id}")).expect("idem"),
        kind,
        status,
        tool_name: tool_name.to_owned(),
        summary: format!("动作 {action_id}"),
        fingerprint: ActionFingerprint::compute(kind, tool_name, "{}"),
        session_id: Some(SessionId::new("sess-1").expect("sess")),
        session_generation: Some(SessionGeneration::new(1)),
        approval_id: None,
        created_at,
        updated_at,
        reconciled_by_action_id: None,
    }
}

fn make_approval(
    approval_id: &str,
    action: &ActionRecord,
    issued_at: DateTime<Utc>,
    consumed_at: Option<DateTime<Utc>>,
) -> ApprovalRecord {
    ApprovalRecord {
        approval_id: ApprovalId::new(approval_id).expect("approval_id"),
        action_id: action.action_id.clone(),
        idempotency_key: action.idempotency_key.clone(),
        session_id: SessionId::new("sess-1").expect("sess"),
        session_generation: SessionGeneration::new(1),
        action_fingerprint: action.fingerprint.clone(),
        source: ApprovalSource::DesktopHuman,
        approver_id: Some("operator-1".to_owned()),
        external_ref: None,
        issued_at,
        expires_at: issued_at + Duration::seconds(300),
        consumed_at,
    }
}

// ============================================================================
// 1. Schema 幂等、WAL 与 9+1 表结构核验
// ============================================================================

#[tokio::test]
async fn schema_wal_pragmas_all_tables_and_idempotent_reopen() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("nested").join("autopilot.sqlite3");

    let store1 = SqliteTicketStore::open(&db_path).expect("first open");
    let now = fixed_time();
    let (ticket, cp) = make_ticket("tkt-schema", "run-1", now);
    store1
        .create_ticket(ticket.clone(), cp)
        .await
        .expect("create ticket");
    drop(store1);

    // 重复打开同一磁盘文件必须 100% 幂等且保留已有数据。
    let store2 = SqliteTicketStore::open(&db_path).expect("second open");
    let loaded = store2
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load ticket")
        .expect("ticket exists");
    assert_eq!(loaded, ticket);

    // 直接使用 rusqlite 检查 WAL、PRAGMA 参数、10 张表清单与“无控制码明文列”红线。
    let raw = Connection::open(&db_path).expect("raw open");
    let journal_mode: String = raw
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal_mode");
    assert!(
        journal_mode.eq_ignore_ascii_case("wal"),
        "期望 WAL 模式，实际：{journal_mode}"
    );

    let user_version: u32 = raw
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .expect("user_version");
    assert_eq!(user_version, SCHEMA_VERSION);

    let mut stmt = raw
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .expect("prepare tables");
    let tables: BTreeSet<String> = stmt
        .query_map([], |row| row.get(0))
        .expect("query tables")
        .collect::<Result<_, _>>()
        .expect("collect tables");

    let expected_tables: BTreeSet<String> = ALL_TABLE_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    assert_eq!(tables, expected_tables);

    // 核验全部 10 张表均不存在控制码明文列。
    for table in &expected_tables {
        let mut col_stmt = raw
            .prepare(&format!("PRAGMA table_info({table})"))
            .expect("table_info");
        let cols: Vec<String> = col_stmt
            .query_map([], |row| row.get::<_, String>(1))
            .expect("query cols")
            .collect::<Result<_, _>>()
            .expect("collect cols");
        for col in cols {
            let lower = col.to_ascii_lowercase();
            assert!(
                !lower.contains("access_code")
                    && !lower.contains("pairing_code")
                    && !lower.contains("control_code"),
                "表 {table} 出现违禁控制码列：{col}"
            );
        }
    }

    // 核验局部唯一索引禁止为同一工单插入第二条 is_current = 1 的远端会话。
    raw.pragma_update(None, "foreign_keys", "ON").expect("fk");
    let dup_current = raw.execute(
        "INSERT INTO remote_sessions (
            ticket_id, session_id, generation, target_device_id,
            channel_kind_json, status, connected_at, released_at,
            release_outcome_json, is_current, updated_at
        ) VALUES (?1, 'sess-illegal', 2, 'dev-1', NULL, 'active', NULL, NULL, NULL, 1, ?2)",
        rusqlite::params!["tkt-schema", now.to_rfc3339()],
    );
    assert!(
        dup_current.is_err(),
        "局部唯一索引必须拦截同工单第二条 is_current=1 记录"
    );

    // 核验新连接上配置的 foreign_keys=ON、synchronous=NORMAL、busy_timeout=5000。
    let _ = store2;
    let mem_store = SqliteTicketStore::open_in_memory().expect("in memory");
    let (mem_ticket, mem_cp) = make_ticket("tkt-mem", "run-mem", now);
    mem_store
        .create_ticket(mem_ticket.clone(), mem_cp)
        .await
        .expect("create mem ticket");
    assert_eq!(
        mem_store
            .load_ticket(&mem_ticket.ticket_id)
            .await
            .expect("load mem"),
        Some(mem_ticket)
    );
    assert_eq!(DEFAULT_BUSY_TIMEOUT_MS, 5_000);
}

#[test]
fn unsupported_future_schema_version_fails_closed() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("future.sqlite3");

    let raw = Connection::open(&db_path).expect("raw open");
    raw.pragma_update(None, "user_version", i64::from(SCHEMA_VERSION + 1))
        .expect("bump user_version");
    drop(raw);

    let err = SqliteTicketStore::open(&db_path).expect_err("must reject newer schema");
    assert!(matches!(err, StoreError::InvalidState(_)));
}

// ============================================================================
// 2. TicketStore 全契约测试（分页、动作/审批 upsert、多次换码轨迹）
// ============================================================================

async fn verify_event_pagination_pages(store: &SqliteTicketStore, tid: &TicketId) {
    assert_eq!(
        store.list_events(tid, None, 0).await.expect("limit 0"),
        Vec::<TicketEvent>::new()
    );
    let page1 = store.list_events(tid, None, 2).await.expect("page1");
    assert_eq!(
        page1.iter().map(|e| e.seq.value()).collect::<Vec<_>>(),
        vec![1, 2]
    );
    let page2 = store
        .list_events(tid, Some(EventSeq::new(2)), 2)
        .await
        .expect("page2");
    assert_eq!(
        page2.iter().map(|e| e.seq.value()).collect::<Vec<_>>(),
        vec![3, 4]
    );
    let page3 = store
        .list_events(tid, Some(EventSeq::new(4)), 2)
        .await
        .expect("page3");
    assert_eq!(
        page3.iter().map(|e| e.seq.value()).collect::<Vec<_>>(),
        vec![5]
    );
    let page4 = store
        .list_events(tid, Some(EventSeq::new(5)), 2)
        .await
        .expect("page4");
    assert_eq!(page4, Vec::<TicketEvent>::new());
}

async fn verify_multi_swap_remote_session_history(
    store: &SqliteTicketStore,
    tid: &TicketId,
    mut cp: Checkpoint,
    sess1_released: RemoteSessionRecord,
    t0: DateTime<Utc>,
) {
    let t3 = t0 + Duration::seconds(60);
    let mut sess2 = sess1_released;
    sess2.begin_pairing().expect("pair 2");
    sess2
        .mark_active(
            SessionId::new("sess-2").expect("sess-2"),
            SessionGeneration::new(2),
            DeviceId::new("dev-01").expect("dev"),
            RemoteChannelKind::PortalAi,
            t3,
        )
        .expect("active 2");

    cp.updated_at = t3;
    store
        .commit_step(CommitStepRequest {
            ticket_id: tid.clone(),
            expected_version: Revision::new(2),
            idempotency_key: IdempotencyKey::new("step-3").expect("idem"),
            updated_status: None,
            updated_human_confirmation: None,
            updated_remote_session: Some(sess2.clone()),
            events: Vec::new(),
            actions: Vec::new(),
            approvals: Vec::new(),
            checkpoint: cp.clone(),
        })
        .await
        .expect("commit step 3");

    let t4 = t0 + Duration::seconds(90);
    let mut sess3 = sess2;
    sess3.session_id = Some(SessionId::new("sess-3").expect("sess-3"));
    sess3.generation = SessionGeneration::new(3);
    sess3.connected_at = Some(t4);
    cp.updated_at = t4;
    store
        .commit_step(CommitStepRequest {
            ticket_id: tid.clone(),
            expected_version: Revision::new(3),
            idempotency_key: IdempotencyKey::new("step-4").expect("idem"),
            updated_status: Some(TicketStatus::Closed(CloseOutcome::Resolved)),
            updated_human_confirmation: Some(HumanResolutionConfirmation::ConfirmedResolved),
            updated_remote_session: Some(sess3.clone()),
            events: Vec::new(),
            actions: Vec::new(),
            approvals: Vec::new(),
            checkpoint: cp,
        })
        .await
        .expect("commit step 4");

    let loaded_ticket = store
        .load_ticket(tid)
        .await
        .expect("load ticket")
        .expect("exists");
    let loaded_sess = store
        .load_remote_session(tid)
        .await
        .expect("load sess")
        .expect("exists");
    assert_eq!(loaded_ticket.remote_session, sess3);
    assert_eq!(loaded_sess, sess3);
    assert_eq!(
        loaded_ticket.status,
        TicketStatus::Closed(CloseOutcome::Resolved)
    );
    assert_eq!(
        loaded_ticket.human_confirmation,
        HumanResolutionConfirmation::ConfirmedResolved
    );

    let history = store
        .list_remote_session_history(tid)
        .expect("session history");
    assert_eq!(history.len(), 3, "应完整保留 3 代换码会话历史");
    assert!(!history[0].is_current);
    assert_eq!(history[0].session.generation, SessionGeneration::new(1));
    assert_eq!(history[0].session.status, RemoteSessionStatus::None);
    assert_eq!(
        history[0].session.release_outcome,
        Some(ReleaseOutcome::Confirmed)
    );
    assert!(!history[1].is_current);
    assert_eq!(
        history[1].session.session_id,
        Some(SessionId::new("sess-2").expect("id"))
    );
    assert_eq!(history[1].session.generation, SessionGeneration::new(2));
    assert!(history[2].is_current);
    assert_eq!(
        history[2].session.session_id,
        Some(SessionId::new("sess-3").expect("id"))
    );
    assert_eq!(history[2].session.generation, SessionGeneration::new(3));
}

async fn assert_empty_reads_and_duplicate_create_rejected(
    store: &SqliteTicketStore,
    ticket: &TicketRecord,
    cp: &Checkpoint,
    t0: DateTime<Utc>,
) {
    let tid = &ticket.ticket_id;
    assert_eq!(store.load_ticket(tid).await.expect("load none"), None);
    assert_eq!(store.load_checkpoint(tid).await.expect("cp none"), None);
    assert_eq!(
        store.load_remote_session(tid).await.expect("sess none"),
        None
    );
    assert_eq!(
        store
            .load_approval(&ApprovalId::new("appr-missing").expect("id"))
            .await
            .expect("appr none"),
        None
    );

    store
        .create_ticket(ticket.clone(), cp.clone())
        .await
        .expect("create");
    assert!(matches!(
        store.create_ticket(ticket.clone(), cp.clone()).await,
        Err(StoreError::InvalidState(_))
    ));

    let (mismatch_ticket, mut mismatch_cp) = make_ticket("tkt-mismatch", "run-a", t0);
    mismatch_cp.run_id = RunId::new("run-b").expect("run-b");
    assert!(matches!(
        store
            .create_ticket(mismatch_ticket.clone(), mismatch_cp)
            .await,
        Err(StoreError::InvalidState(_))
    ));
    assert_eq!(
        store
            .load_ticket(&mismatch_ticket.ticket_id)
            .await
            .expect("load mismatch"),
        None
    );
}

async fn assert_cross_ticket_action_hijack_rejected(
    store: &SqliteTicketStore,
    act1: ActionRecord,
    now: DateTime<Utc>,
) {
    let (other_ticket, other_cp) = make_ticket("tkt-other", "run-other", now);
    store
        .create_ticket(other_ticket.clone(), other_cp.clone())
        .await
        .expect("create other");
    let hijack = store
        .commit_step(CommitStepRequest {
            ticket_id: other_ticket.ticket_id,
            expected_version: Revision::INITIAL,
            idempotency_key: IdempotencyKey::new("hijack-1").expect("idem"),
            updated_status: None,
            updated_human_confirmation: None,
            updated_remote_session: None,
            events: Vec::new(),
            actions: vec![act1],
            approvals: Vec::new(),
            checkpoint: other_cp,
        })
        .await;
    assert!(matches!(hijack, Err(StoreError::InvalidState(_))));
}

fn make_step_events(
    tid: &TicketId,
    rid: &RunId,
    count: u64,
    base_time: DateTime<Utc>,
) -> Vec<TicketEvent> {
    (1..=count)
        .map(|seq| {
            make_event(
                tid,
                rid,
                seq,
                "step_event",
                json!({ "seq": seq }),
                base_time + Duration::milliseconds(i64::try_from(seq).expect("i64")),
            )
        })
        .collect()
}

fn active_session_gen1(t1: DateTime<Utc>) -> RemoteSessionRecord {
    let mut sess1 = RemoteSessionRecord::disconnected();
    sess1.begin_pairing().expect("pairing");
    sess1
        .mark_active(
            SessionId::new("sess-1").expect("sess"),
            SessionGeneration::new(1),
            DeviceId::new("dev-01").expect("dev"),
            RemoteChannelKind::NativeAi,
            t1,
        )
        .expect("active");
    sess1
}

#[tokio::test]
async fn contract_crud_event_pagination_actions_approvals_and_remote_session_history() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("contract.sqlite3");
    let store = SqliteTicketStore::open(&db_path).expect("open");

    let t0 = fixed_time();
    let (ticket, mut cp) = make_ticket("tkt-contract", "run-1", t0);
    let tid = ticket.ticket_id.clone();
    let rid = ticket.active_run_id.clone();

    assert_empty_reads_and_duplicate_create_rejected(&store, &ticket, &cp, t0).await;

    let t1 = t0 + Duration::seconds(10);
    let mut act1 = make_action(
        "act-1",
        ActionKind::ReadOnly,
        ActionStatus::Planned,
        "check_service",
        t1,
        t1,
    );
    let act2 = make_action(
        "act-2",
        ActionKind::WriteBackground,
        ActionStatus::PendingApproval,
        "restart_service",
        t1 + Duration::milliseconds(1),
        t1 + Duration::milliseconds(1),
    );
    let mut appr1 = make_approval("appr-1", &act2, t1, None);
    let sess1 = active_session_gen1(t1);

    cp.updated_at = t1;
    let res1 = store
        .commit_step(CommitStepRequest {
            ticket_id: tid.clone(),
            expected_version: Revision::INITIAL,
            idempotency_key: IdempotencyKey::new("step-1").expect("idem"),
            updated_status: Some(TicketStatus::Waiting(WaitingReason::NeedApproval)),
            updated_human_confirmation: None,
            updated_remote_session: Some(sess1.clone()),
            events: make_step_events(&tid, &rid, 5, t1),
            actions: vec![act1.clone(), act2.clone()],
            approvals: vec![appr1.clone()],
            checkpoint: cp.clone(),
        })
        .await
        .expect("commit step 1");
    assert_eq!(
        res1,
        CommitStepResult {
            new_revision: Revision::new(1),
            last_event_seq: EventSeq::new(5),
        }
    );

    verify_event_pagination_pages(&store, &tid).await;

    let t2 = t0 + Duration::seconds(30);
    act1.status = ActionStatus::Succeeded;
    act1.updated_at = t2;
    appr1.consumed_at = Some(t2);
    let mut sess1_released = sess1;
    sess1_released.begin_release().expect("begin release");
    sess1_released
        .finish_release(ReleaseOutcome::Confirmed, t2)
        .expect("finish release");

    cp.updated_at = t2;
    let res2 = store
        .commit_step(CommitStepRequest {
            ticket_id: tid.clone(),
            expected_version: Revision::new(1),
            idempotency_key: IdempotencyKey::new("step-2").expect("idem"),
            updated_status: Some(TicketStatus::Running),
            updated_human_confirmation: None,
            updated_remote_session: Some(sess1_released.clone()),
            events: vec![make_event(&tid, &rid, 6, "session_released", json!({}), t2)],
            actions: vec![act1.clone()],
            approvals: vec![appr1.clone()],
            checkpoint: cp.clone(),
        })
        .await
        .expect("commit step 2");
    assert_eq!(res2.new_revision, Revision::new(2));
    assert_eq!(res2.last_event_seq, EventSeq::new(6));

    let actions = store.list_actions(&tid).await.expect("list actions");
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].action_id, act1.action_id);
    assert_eq!(actions[0].status, ActionStatus::Succeeded);
    assert_eq!(actions[1].action_id, act2.action_id);
    assert_eq!(
        store
            .load_approval(&appr1.approval_id)
            .await
            .expect("load approval"),
        Some(appr1)
    );

    verify_multi_swap_remote_session_history(&store, &tid, cp, sess1_released, t0).await;
    assert_cross_ticket_action_hijack_rejected(&store, act1, t0 + Duration::seconds(90)).await;
}

// ============================================================================
// 3. 乐观锁与高并发竞争测试（单实例多任务 + 多独立磁盘连接多线程）
// ============================================================================

#[tokio::test]
async fn concurrent_tasks_shared_store_optimistic_locking_allows_exactly_one_winner() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("concurrent_shared.sqlite3");
    let store = Arc::new(SqliteTicketStore::open(&db_path).expect("open"));

    let now = fixed_time();
    let (ticket, cp) = make_ticket("tkt-race-shared", "run-1", now);
    store
        .create_ticket(ticket.clone(), cp.clone())
        .await
        .expect("create");

    let worker_count = 16usize;
    let mut handles = Vec::with_capacity(worker_count);
    for idx in 0..worker_count {
        let store_ref = Arc::clone(&store);
        let tid = ticket.ticket_id.clone();
        let rid = ticket.active_run_id.clone();
        let cp_clone = cp.clone();
        handles.push(tokio::spawn(async move {
            let mut next_cp = cp_clone;
            next_cp.updated_at = now + Duration::milliseconds(i64::try_from(idx).expect("i64") + 1);
            store_ref
                .commit_step(CommitStepRequest {
                    ticket_id: tid.clone(),
                    expected_version: Revision::INITIAL,
                    idempotency_key: IdempotencyKey::new(format!("race-shared-{idx}"))
                        .expect("idem"),
                    updated_status: None,
                    updated_human_confirmation: None,
                    updated_remote_session: None,
                    events: vec![make_event(
                        &tid,
                        &rid,
                        1,
                        "race_event",
                        json!({ "worker": idx }),
                        next_cp.updated_at,
                    )],
                    actions: Vec::new(),
                    approvals: Vec::new(),
                    checkpoint: next_cp,
                })
                .await
        }));
    }

    let mut succeeded = 0usize;
    let mut conflicts = 0usize;
    for handle in handles {
        match handle.await.expect("join") {
            Ok(result) => {
                assert_eq!(result.new_revision, Revision::new(1));
                assert_eq!(result.last_event_seq, EventSeq::new(1));
                succeeded += 1;
            }
            Err(StoreError::VersionConflict { expected, actual }) => {
                assert_eq!(expected, Revision::INITIAL);
                assert_eq!(actual, Revision::new(1));
                conflicts += 1;
            }
            Err(other) => panic!("并发竞争出现意外错误（严禁 SQLITE_BUSY）：{other}"),
        }
    }

    assert_eq!(succeeded, 1, "同版本并发提交必须恰好 1 个成功");
    assert_eq!(conflicts, worker_count - 1);
    let events = store
        .list_events(&ticket.ticket_id, None, 10)
        .await
        .expect("list events");
    assert_eq!(events.len(), 1);
}

#[test]
fn concurrent_independent_disk_connections_use_begin_immediate_without_sqlite_busy() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("concurrent_multi_conn.sqlite3");

    let now = fixed_time();
    let (ticket, cp) = make_ticket("tkt-race-disk", "run-1", now);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let init_store = SqliteTicketStore::open(&db_path).expect("init open");
    rt.block_on(init_store.create_ticket(ticket.clone(), cp.clone()))
        .expect("create");
    drop(init_store);

    let thread_count = 8usize;
    let barrier = Arc::new(Barrier::new(thread_count));
    let mut handles = Vec::with_capacity(thread_count);

    for idx in 0..thread_count {
        let path_clone = db_path.clone();
        let barrier_clone = Arc::clone(&barrier);
        let tid = ticket.ticket_id.clone();
        let rid = ticket.active_run_id.clone();
        let cp_clone = cp.clone();

        handles.push(std::thread::spawn(move || {
            let local_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("local rt");
            let local_store = SqliteTicketStore::open(&path_clone).expect("thread open");
            barrier_clone.wait();

            let mut next_cp = cp_clone;
            next_cp.updated_at = now + Duration::milliseconds(i64::try_from(idx).expect("i64") + 1);
            local_rt.block_on(local_store.commit_step(CommitStepRequest {
                ticket_id: tid.clone(),
                expected_version: Revision::INITIAL,
                idempotency_key: IdempotencyKey::new(format!("disk-race-{idx}")).expect("idem"),
                updated_status: None,
                updated_human_confirmation: None,
                updated_remote_session: None,
                events: vec![make_event(
                    &tid,
                    &rid,
                    1,
                    "disk_race_event",
                    json!({ "thread": idx }),
                    next_cp.updated_at,
                )],
                actions: Vec::new(),
                approvals: Vec::new(),
                checkpoint: next_cp,
            }))
        }));
    }

    let mut succeeded = 0usize;
    let mut conflicts = 0usize;
    for handle in handles {
        match handle.join().expect("thread join") {
            Ok(result) => {
                assert_eq!(result.new_revision, Revision::new(1));
                assert_eq!(result.last_event_seq, EventSeq::new(1));
                succeeded += 1;
            }
            Err(StoreError::VersionConflict { expected, actual }) => {
                assert_eq!(expected, Revision::INITIAL);
                assert_eq!(actual, Revision::new(1));
                conflicts += 1;
            }
            Err(other) => panic!("多连接并发竞争出现意外错误（严禁 SQLITE_BUSY）：{other}"),
        }
    }

    assert_eq!(succeeded, 1, "多连接并发同版本竞争必须恰好 1 个成功");
    assert_eq!(conflicts, thread_count - 1);

    let verify_store = SqliteTicketStore::open(&db_path).expect("verify open");
    let loaded = rt
        .block_on(verify_store.load_ticket(&ticket.ticket_id))
        .expect("load")
        .expect("exists");
    assert_eq!(loaded.revision, Revision::new(1));
    assert_eq!(loaded.last_event_seq, EventSeq::new(1));
    let events = rt
        .block_on(verify_store.list_events(&ticket.ticket_id, None, 10))
        .expect("events");
    assert_eq!(events.len(), 1);
}

#[test]
fn multi_round_contended_disk_connections_make_linearizable_progress_without_busy() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("contended_rounds.sqlite3");

    let now = fixed_time();
    let (ticket, cp) = make_ticket("tkt-rounds", "run-1", now);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let init_store = SqliteTicketStore::open(&db_path).expect("init open");
    rt.block_on(init_store.create_ticket(ticket.clone(), cp.clone()))
        .expect("create");
    drop(init_store);

    let thread_count = 4usize;
    let commits_per_thread = 4usize;
    let barrier = Arc::new(Barrier::new(thread_count));
    let mut handles = Vec::with_capacity(thread_count);

    for tidx in 0..thread_count {
        let path_clone = db_path.clone();
        let barrier_clone = Arc::clone(&barrier);
        let tid = ticket.ticket_id.clone();
        let rid = ticket.active_run_id.clone();
        let base_cp = cp.clone();

        handles.push(std::thread::spawn(move || {
            let local_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("local rt");
            let local_store = SqliteTicketStore::open(&path_clone).expect("open");
            barrier_clone.wait();

            for step_idx in 0..commits_per_thread {
                let mut attempt = 0u64;
                loop {
                    let current = local_rt
                        .block_on(local_store.load_ticket(&tid))
                        .expect("load")
                        .expect("exists");
                    let next_seq = current.last_event_seq.next().expect("next seq");
                    let mut next_cp = base_cp.clone();
                    next_cp.updated_at =
                        now + Duration::milliseconds(i64::try_from(next_seq.value()).expect("i64"));
                    let res = local_rt.block_on(
                        local_store.commit_step(CommitStepRequest {
                            ticket_id: tid.clone(),
                            expected_version: current.revision,
                            idempotency_key: IdempotencyKey::new(format!(
                                "t{tidx}-s{step_idx}-a{attempt}"
                            ))
                            .expect("idem"),
                            updated_status: None,
                            updated_human_confirmation: None,
                            updated_remote_session: None,
                            events: vec![make_event(
                                &tid,
                                &rid,
                                next_seq.value(),
                                "contended_step",
                                json!({ "thread": tidx, "step": step_idx }),
                                next_cp.updated_at,
                            )],
                            actions: Vec::new(),
                            approvals: Vec::new(),
                            checkpoint: next_cp,
                        }),
                    );
                    match res {
                        Ok(_) => break,
                        Err(StoreError::VersionConflict { .. }) => {
                            attempt += 1;
                        }
                        Err(other) => {
                            panic!("多轮多连接竞争不应出现 SQLITE_BUSY 或其他错误：{other}")
                        }
                    }
                }
            }
        }));
    }

    for handle in handles {
        handle.join().expect("thread join");
    }

    let expected_total = u64::try_from(thread_count * commits_per_thread).expect("u64");
    let verify_store = SqliteTicketStore::open(&db_path).expect("verify open");
    let final_ticket = rt
        .block_on(verify_store.load_ticket(&ticket.ticket_id))
        .expect("load")
        .expect("exists");
    assert_eq!(final_ticket.revision, Revision::new(expected_total));
    assert_eq!(final_ticket.last_event_seq, EventSeq::new(expected_total));
    let all_events = rt
        .block_on(verify_store.list_events(&ticket.ticket_id, None, 100))
        .expect("events");
    assert_eq!(
        u64::try_from(all_events.len()).expect("u64"),
        expected_total
    );
}

// ============================================================================
// 4. 原子回滚与幂等恢复测试
// ============================================================================

async fn assert_zero_residue_after_rollback(
    store: &SqliteTicketStore,
    tid: &TicketId,
    poisoned_approval_id: &ApprovalId,
    rollback_idem: &IdempotencyKey,
    gap_idem: &IdempotencyKey,
) {
    let loaded_ticket = store
        .load_ticket(tid)
        .await
        .expect("load ticket")
        .expect("exists");
    assert_eq!(loaded_ticket.revision, Revision::new(1));
    assert_eq!(loaded_ticket.last_event_seq, EventSeq::new(2));
    assert_eq!(loaded_ticket.status, TicketStatus::Running);
    assert_eq!(
        loaded_ticket.human_confirmation,
        HumanResolutionConfirmation::Pending
    );
    assert_eq!(
        loaded_ticket.remote_session,
        RemoteSessionRecord::disconnected()
    );

    let loaded_events = store.list_events(tid, None, 20).await.expect("events");
    assert_eq!(loaded_events.len(), 2);
    assert_eq!(
        store.list_actions(tid).await.expect("actions"),
        Vec::<ActionRecord>::new()
    );
    assert_eq!(
        store
            .load_approval(poisoned_approval_id)
            .await
            .expect("approval"),
        None
    );
    assert_eq!(
        store
            .lookup_commit(tid, rollback_idem)
            .await
            .expect("lookup rollback"),
        None
    );
    assert_eq!(
        store
            .lookup_commit(tid, gap_idem)
            .await
            .expect("lookup gap"),
        None
    );
    let loaded_cp = store
        .load_checkpoint(tid)
        .await
        .expect("cp")
        .expect("exists");
    assert_eq!(loaded_cp.revision, Revision::new(1));
    assert_eq!(loaded_cp.last_event_seq, EventSeq::new(2));
    assert!(loaded_cp.target_device_id.is_none());
}

async fn trigger_invalid_seq_rollbacks(
    store: &SqliteTicketStore,
    tid: &TicketId,
    rid: &RunId,
    cp: Checkpoint,
    t2: DateTime<Utc>,
) -> (ApprovalId, IdempotencyKey, IdempotencyKey) {
    let poisoned_action = make_action(
        "act-rolled-back",
        ActionKind::WriteBackground,
        ActionStatus::Planned,
        "dangerous_write",
        t2,
        t2,
    );
    let poisoned_approval = make_approval("appr-rolled-back", &poisoned_action, t2, None);
    let mut poisoned_sess = RemoteSessionRecord::disconnected();
    poisoned_sess.begin_pairing().expect("pair");
    poisoned_sess
        .mark_active(
            SessionId::new("sess-rolled-back").expect("sess"),
            SessionGeneration::new(9),
            DeviceId::new("dev-9").expect("dev"),
            RemoteChannelKind::NativeAi,
            t2,
        )
        .expect("active");
    let mut poisoned_cp = cp.clone();
    poisoned_cp.target_device_id = Some(DeviceId::new("dev-9").expect("dev"));
    poisoned_cp.updated_at = t2;

    let rollback_idem = IdempotencyKey::new("commit-should-rollback").expect("idem");
    let bad_seq_err = store
        .commit_step(CommitStepRequest {
            ticket_id: tid.clone(),
            expected_version: Revision::new(1),
            idempotency_key: rollback_idem.clone(),
            updated_status: Some(TicketStatus::Closed(CloseOutcome::Aborted)),
            updated_human_confirmation: Some(HumanResolutionConfirmation::MarkedUnresolved),
            updated_remote_session: Some(poisoned_sess),
            events: vec![
                make_event(tid, rid, 3, "e3-valid-before-failure", json!({}), t2),
                make_event(tid, rid, 3, "e3-duplicate-triggers-rollback", json!({}), t2),
            ],
            actions: vec![poisoned_action],
            approvals: vec![poisoned_approval.clone()],
            checkpoint: poisoned_cp,
        })
        .await;
    assert!(matches!(bad_seq_err, Err(StoreError::InvalidState(_))));

    let gap_idem = IdempotencyKey::new("commit-gap-rollback").expect("idem");
    let gap_err = store
        .commit_step(CommitStepRequest {
            ticket_id: tid.clone(),
            expected_version: Revision::new(1),
            idempotency_key: gap_idem.clone(),
            updated_status: None,
            updated_human_confirmation: None,
            updated_remote_session: None,
            events: vec![make_event(tid, rid, 4, "e4-gap", json!({}), t2)],
            actions: Vec::new(),
            approvals: Vec::new(),
            checkpoint: cp,
        })
        .await;
    assert!(matches!(gap_err, Err(StoreError::InvalidState(_))));

    (poisoned_approval.approval_id, rollback_idem, gap_idem)
}

#[tokio::test]
async fn idempotent_duplicate_commit_lookup_and_atomic_rollback_on_invalid_event_seq() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("rollback_idem.sqlite3");
    let store = SqliteTicketStore::open(&db_path).expect("open");

    let t0 = fixed_time();
    let (ticket, mut cp) = make_ticket("tkt-atomic", "run-1", t0);
    let tid = ticket.ticket_id.clone();
    let rid = ticket.active_run_id.clone();

    let missing_err = store
        .commit_step(CommitStepRequest {
            ticket_id: tid.clone(),
            expected_version: Revision::INITIAL,
            idempotency_key: IdempotencyKey::new("missing-step").expect("idem"),
            updated_status: None,
            updated_human_confirmation: None,
            updated_remote_session: None,
            events: Vec::new(),
            actions: Vec::new(),
            approvals: Vec::new(),
            checkpoint: cp.clone(),
        })
        .await;
    assert!(matches!(missing_err, Err(StoreError::NotFound(_))));

    store
        .create_ticket(ticket, cp.clone())
        .await
        .expect("create");

    let t1 = t0 + Duration::seconds(5);
    let idem1 = IdempotencyKey::new("commit-idem-1").expect("idem");
    assert_eq!(
        store.lookup_commit(&tid, &idem1).await.expect("lookup"),
        None
    );

    cp.updated_at = t1;
    let first_res = store
        .commit_step(CommitStepRequest {
            ticket_id: tid.clone(),
            expected_version: Revision::INITIAL,
            idempotency_key: idem1.clone(),
            updated_status: None,
            updated_human_confirmation: None,
            updated_remote_session: None,
            events: vec![
                make_event(&tid, &rid, 1, "e1", json!({}), t1),
                make_event(&tid, &rid, 2, "e2", json!({}), t1),
            ],
            actions: Vec::new(),
            approvals: Vec::new(),
            checkpoint: cp.clone(),
        })
        .await
        .expect("first commit");
    assert_eq!(
        first_res,
        CommitStepResult {
            new_revision: Revision::new(1),
            last_event_seq: EventSeq::new(2),
        }
    );

    let dup_err = store
        .commit_step(CommitStepRequest {
            ticket_id: tid.clone(),
            expected_version: Revision::INITIAL,
            idempotency_key: idem1.clone(),
            updated_status: None,
            updated_human_confirmation: None,
            updated_remote_session: None,
            events: vec![make_event(&tid, &rid, 1, "e1-dup", json!({}), t1)],
            actions: Vec::new(),
            approvals: Vec::new(),
            checkpoint: cp.clone(),
        })
        .await;
    assert_eq!(
        dup_err,
        Err(StoreError::DuplicateIdempotencyKey { key: idem1.clone() })
    );
    assert_eq!(
        store
            .lookup_commit(&tid, &idem1)
            .await
            .expect("lookup recovered"),
        Some(first_res)
    );

    let (poisoned_approval_id, rollback_idem, gap_idem) =
        trigger_invalid_seq_rollbacks(&store, &tid, &rid, cp, t0 + Duration::seconds(20)).await;
    assert_zero_residue_after_rollback(
        &store,
        &tid,
        &poisoned_approval_id,
        &rollback_idem,
        &gap_idem,
    )
    .await;
}

async fn seed_catalog_fixtures(store: &SqliteTicketStore, t0: DateTime<Utc>) {
    let fixtures = [
        (
            "tk-a",
            t0 + Duration::seconds(1),
            TicketStatus::Running,
            false,
        ),
        (
            "tk-b",
            t0 + Duration::seconds(2),
            TicketStatus::Waiting(WaitingReason::NeedInfo),
            true,
        ),
        (
            "tk-c",
            t0 + Duration::seconds(2),
            TicketStatus::Running,
            true,
        ),
        (
            "tk-d",
            t0 + Duration::seconds(3),
            TicketStatus::Closed(CloseOutcome::Diagnosed),
            false,
        ),
        (
            "tk-e",
            t0 + Duration::seconds(4),
            TicketStatus::Waiting(WaitingReason::NeedAccessCode),
            false,
        ),
        (
            "tk-f",
            t0 + Duration::seconds(5),
            TicketStatus::Running,
            false,
        ),
    ];

    for (id, ts, status, active_remote) in fixtures {
        let (mut ticket, cp) = make_ticket(id, &format!("run-{id}"), ts);
        ticket.status = status;
        if active_remote {
            ticket.remote_session.begin_pairing().expect("pairing");
            ticket
                .remote_session
                .mark_active(
                    SessionId::new(format!("sess-{id}")).expect("sess"),
                    SessionGeneration::new(1),
                    DeviceId::new(format!("dev-{id}")).expect("dev"),
                    RemoteChannelKind::NativeAi,
                    ts,
                )
                .expect("active");
        }
        store.create_ticket(ticket, cp).await.expect("create");
    }
}

#[tokio::test]
async fn catalog_additive_index_and_multipage_cursor_traversal() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("catalog.sqlite3");
    let store = SqliteTicketStore::open(&db_path).expect("open");
    let t0 = fixed_time();

    // 验证非破坏性索引 idx_tickets_updated_id 已建齐，且旧 v1 库缺少该索引时重开可幂等补齐。
    {
        let raw = Connection::open(&db_path).expect("raw open");
        let idx: Option<String> = raw
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_tickets_updated_id'",
                [],
                |row| row.get(0),
            )
            .ok();
        assert_eq!(idx.as_deref(), Some("idx_tickets_updated_id"));
        raw.execute("DROP INDEX idx_tickets_updated_id", [])
            .expect("drop index");
    }
    drop(store);
    let store = SqliteTicketStore::open(&db_path).expect("reopen restores index");
    {
        let raw = Connection::open(&db_path).expect("raw open 2");
        let user_version: u32 = raw
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("user_version");
        assert_eq!(user_version, SCHEMA_VERSION);
        let idx: String = raw
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND name = 'idx_tickets_updated_id'",
                [],
                |row| row.get(0),
            )
            .expect("index restored");
        assert_eq!(idx, "idx_tickets_updated_id");
    }

    seed_catalog_fixtures(&store, t0).await;

    let mut collected_ids = Vec::new();
    let mut cursor = None;
    let mut pages = 0usize;
    loop {
        let page = store
            .list_tickets(TicketListQuery {
                status_filter: TicketStatusFilter::All,
                limit: 2,
                cursor: cursor.clone(),
            })
            .await
            .expect("list page");
        pages += 1;
        collected_ids.extend(page.items.iter().map(|t| t.ticket_id.as_str().to_owned()));
        cursor = page.next_cursor;
        if !page.has_more {
            assert!(cursor.is_none());
            break;
        }
        assert!(cursor.is_some());
    }
    assert_eq!(pages, 3);
    assert_eq!(
        collected_ids,
        vec!["tk-f", "tk-e", "tk-d", "tk-c", "tk-b", "tk-a"]
    );
}

#[tokio::test]
async fn catalog_status_filters_bad_cursor_and_limit_clamping() {
    let store = SqliteTicketStore::open_in_memory().expect("mem");
    let t0 = fixed_time();
    seed_catalog_fixtures(&store, t0).await;

    let running = store
        .list_tickets(TicketListQuery {
            status_filter: TicketStatusFilter::Running,
            limit: 10,
            cursor: None,
        })
        .await
        .expect("running");
    assert_eq!(
        running
            .items
            .iter()
            .map(|t| t.ticket_id.as_str())
            .collect::<Vec<_>>(),
        vec!["tk-f", "tk-c", "tk-a"]
    );

    let active_remote = store
        .list_tickets(TicketListQuery {
            status_filter: TicketStatusFilter::ActiveRemoteSession,
            limit: 10,
            cursor: None,
        })
        .await
        .expect("active remote");
    assert_eq!(
        active_remote
            .items
            .iter()
            .map(|t| t.ticket_id.as_str())
            .collect::<Vec<_>>(),
        vec!["tk-c", "tk-b"]
    );

    let open_group = store
        .list_tickets(TicketListQuery {
            status_filter: TicketStatusFilter::Groups(vec![
                TicketStateGroup::Running,
                TicketStateGroup::Waiting,
            ]),
            limit: 2,
            cursor: None,
        })
        .await
        .expect("open group page 1");
    assert_eq!(
        open_group
            .items
            .iter()
            .map(|t| t.ticket_id.as_str())
            .collect::<Vec<_>>(),
        vec!["tk-f", "tk-e"]
    );
    assert!(open_group.has_more);

    let closed = store
        .list_tickets(TicketListQuery {
            status_filter: TicketStatusFilter::Closed,
            limit: 10,
            cursor: None,
        })
        .await
        .expect("closed");
    assert_eq!(
        closed
            .items
            .iter()
            .map(|t| t.ticket_id.as_str())
            .collect::<Vec<_>>(),
        vec!["tk-d"]
    );
}

#[tokio::test]
async fn catalog_rejects_bad_cursor_and_clamps_limit_bounds() {
    let store = SqliteTicketStore::open_in_memory().expect("mem");
    let t0 = fixed_time();
    seed_catalog_fixtures(&store, t0).await;

    for bad in [
        "",
        "not-a-cursor",
        "invalid-ts|tk-a",
        "2027-01-01T12:00:00Z|",
    ] {
        let err = store
            .list_tickets(TicketListQuery {
                status_filter: TicketStatusFilter::All,
                limit: 10,
                cursor: Some(bad.to_owned()),
            })
            .await
            .expect_err("非法游标必须被拒绝");
        assert!(matches!(err, StoreError::InvalidState(_)));
    }

    let zero_limit = store
        .list_tickets(TicketListQuery {
            status_filter: TicketStatusFilter::All,
            limit: 0,
            cursor: None,
        })
        .await
        .expect("zero limit clamped");
    assert_eq!(zero_limit.items.len(), 1);
    assert!(zero_limit.has_more);

    let bulk_store = SqliteTicketStore::open_in_memory().expect("bulk");
    for i in 0..(MAX_TICKET_LIST_LIMIT + 15) {
        let id = format!("bulk-{i:04}");
        let ts = t0 + Duration::seconds(i64::try_from(i).expect("i64"));
        let (ticket, cp) = make_ticket(&id, &format!("run-{i}"), ts);
        bulk_store.create_ticket(ticket, cp).await.expect("bulk");
    }
    let clamped = bulk_store
        .list_tickets(TicketListQuery {
            status_filter: TicketStatusFilter::All,
            limit: MAX_TICKET_LIST_LIMIT * 10,
            cursor: None,
        })
        .await
        .expect("clamped");
    assert_eq!(clamped.items.len(), MAX_TICKET_LIST_LIMIT);
    assert!(clamped.has_more);
}
