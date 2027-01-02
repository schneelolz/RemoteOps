//! `remoteops-autopilot-worker` 核心并发、抢占急停、版本冲突收敛、启动恢复与等待超时测试。

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use remoteops_autopilot_core::{
    ActionExecutionContext, ActionFingerprint, ActionId, ActionKind, ActionRecord, ActionStatus,
    ApprovalId, ApprovalRecord, ApprovalSource, AutopilotEngine, CircuitBreakerLimits, Clock,
    CloseOutcome, CommitStepRequest, CommitStepResult, ControlConfirmation, CostEstimate,
    CreateTicketRequest, DeviceId, EphemeralAccessCode, EventSeq, ExecutionGrant, IdempotencyKey,
    ModelCallOutcome, ModelCapabilities, ModelDataScope, ModelError, ModelProfileId, ModelProvider,
    ModelRequest, ModelResponse, ModelUsage, PairResult, PermissionLevel, PolicyRuleSet,
    ReleaseOutcome, RemoteAccessCode, RemoteActionRequest, RemoteActionResult, RemoteCapabilities,
    RemoteChannelKind, RemoteError, RemoteExecutor, RemoteInteractionState, RemoteSessionRecord,
    RemoteSessionStatus, SessionGeneration, SessionId, StoreError, TOOL_FINISH_TICKET,
    TOOL_REMOTE_ACTION, TOOL_REQUEST_USER_INFO, TicketCatalog, TicketEvent, TicketId,
    TicketListQuery, TicketRecord, TicketStatus, TicketStatusFilter, TicketStore, ToolCallRequest,
    WaitingReason, compute_action_fingerprint,
};
use remoteops_autopilot_sqlite::SqliteTicketStore;
use remoteops_autopilot_worker::{
    AutopilotWorker, BlockingTicketStoreAdapter, UnavailableRemoteExecutor, WorkerConfig,
};
use serde_json::json;
use tempfile::tempdir;

struct ManualClock {
    now: Mutex<DateTime<Utc>>,
}

impl ManualClock {
    fn fixed() -> Self {
        let base = Utc
            .with_ymd_and_hms(2027, 1, 1, 12, 0, 0)
            .single()
            .expect("valid utc");
        Self {
            now: Mutex::new(base),
        }
    }

    fn advance_secs(&self, secs: i64) {
        *self.now.lock().expect("clock") += ChronoDuration::seconds(secs);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().expect("clock")
    }
}

struct ScriptedModel {
    profile_id: ModelProfileId,
    delay: Duration,
    turns: Mutex<VecDeque<ModelResponse>>,
    calls: AtomicUsize,
}

impl ScriptedModel {
    fn new(id: &str, delay: Duration, turns: Vec<ModelResponse>) -> Self {
        Self {
            profile_id: ModelProfileId::new(id).expect("profile"),
            delay,
            turns: Mutex::new(turns.into()),
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ModelProvider for ScriptedModel {
    fn profile_id(&self) -> &ModelProfileId {
        &self.profile_id
    }

    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities {
            supports_vision: true,
            reasoning_efforts: Vec::new(),
            context_window_tokens: 32_768,
            data_scope: ModelDataScope::PrivateCloud,
        }
    }

    fn estimate_cost(&self, _request: &ModelRequest) -> Result<CostEstimate, ModelError> {
        Ok(CostEstimate {
            estimated_input_tokens: 100,
            estimated_output_tokens: 50,
            estimated_cost_micros: 100,
        })
    }

    async fn generate(&self, _request: &ModelRequest) -> Result<ModelCallOutcome, ModelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let resp = self
            .turns
            .lock()
            .expect("turns")
            .pop_front()
            .unwrap_or_else(|| finish_response("done"));
        Ok(ModelCallOutcome::Completed(resp))
    }
}

fn tool_response(call_id: &str, name: &str, arguments: serde_json::Value) -> ModelResponse {
    ModelResponse {
        text: None,
        tool_calls: vec![ToolCallRequest {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            arguments,
        }],
        usage: ModelUsage {
            input_tokens: 100,
            output_tokens: 30,
            cached_input_tokens: 0,
            actual_cost_micros: 50,
        },
        finish_reason: "tool_calls".to_owned(),
    }
}

fn finish_response(summary: &str) -> ModelResponse {
    tool_response(
        "finish-call",
        TOOL_FINISH_TICKET,
        json!({ "outcome": "diagnosed", "summary": summary }),
    )
}

struct MockRemote {
    execute_calls: AtomicUsize,
    release_calls: AtomicUsize,
    stop_calls: AtomicUsize,
    release_uncertain: AtomicBool,
    execute_delay: Duration,
}

impl MockRemote {
    fn new(execute_delay: Duration) -> Self {
        Self {
            execute_calls: AtomicUsize::new(0),
            release_calls: AtomicUsize::new(0),
            stop_calls: AtomicUsize::new(0),
            release_uncertain: AtomicBool::new(false),
            execute_delay,
        }
    }
}

#[async_trait]
impl RemoteExecutor for MockRemote {
    fn validate_access_code(&self, _code: &RemoteAccessCode) -> Result<(), RemoteError> {
        Ok(())
    }

    async fn pair(
        &self,
        _code: &RemoteAccessCode,
        _expected_target_id: Option<&str>,
    ) -> Result<PairResult, RemoteError> {
        Ok(PairResult {
            session_id: SessionId::new("sess-worker-1").expect("sess"),
            session_generation: SessionGeneration::new(1),
            target_device_id: DeviceId::new("dev-worker-1").expect("dev"),
            channel_kind: RemoteChannelKind::NativeAi,
            connected_at: Utc::now(),
        })
    }

    async fn capabilities(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<RemoteCapabilities, RemoteError> {
        Ok(RemoteCapabilities {
            supports_shell: true,
            supports_file_transfer: false,
            supports_gui_vision: false,
            supports_gui_input: false,
            supports_emergency_stop: true,
            supported_tools: vec!["get_target_info".to_owned()],
        })
    }

    async fn interaction_state(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<RemoteInteractionState, RemoteError> {
        Ok(RemoteInteractionState::default())
    }

    async fn execute(
        &self,
        _ctx: ActionExecutionContext,
        request: RemoteActionRequest,
    ) -> Result<RemoteActionResult, RemoteError> {
        self.execute_calls.fetch_add(1, Ordering::SeqCst);
        if !self.execute_delay.is_zero() {
            tokio::time::sleep(self.execute_delay).await;
        }
        Ok(RemoteActionResult {
            output: json!({ "tool": request.tool_name, "ok": true }),
            summary: format!("执行 {}", request.tool_name),
            attachments: Vec::new(),
        })
    }

    async fn execute_authorized(
        &self,
        ctx: ActionExecutionContext,
        request: RemoteActionRequest,
        _grant: Option<ExecutionGrant>,
    ) -> Result<RemoteActionResult, RemoteError> {
        self.execute(ctx, request).await
    }

    async fn cancel(
        &self,
        _ctx: &ActionExecutionContext,
    ) -> Result<ControlConfirmation, RemoteError> {
        Ok(ControlConfirmation::Uncertain {
            reason: "mock cancel".to_owned(),
        })
    }

    async fn emergency_stop(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
        _reason: &str,
    ) -> Result<ControlConfirmation, RemoteError> {
        self.stop_calls.fetch_add(1, Ordering::SeqCst);
        Ok(ControlConfirmation::Confirmed {
            confirmed_at: Utc::now(),
            detail: Some("stopped".to_owned()),
        })
    }

    async fn release(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<ControlConfirmation, RemoteError> {
        self.release_calls.fetch_add(1, Ordering::SeqCst);
        if self.release_uncertain.load(Ordering::SeqCst) {
            return Ok(ControlConfirmation::Uncertain {
                reason: "lost_binding".to_owned(),
            });
        }
        Ok(ControlConfirmation::Confirmed {
            confirmed_at: Utc::now(),
            detail: Some("released".to_owned()),
        })
    }
}

/// 包装存储并在首次 `commit_step` 时注入一次乐观锁冲突，模拟并发控制面写入碰撞。
struct ConflictInjectingStore {
    inner: Arc<BlockingTicketStoreAdapter>,
    inject_once: AtomicBool,
}

#[async_trait]
impl TicketStore for ConflictInjectingStore {
    async fn create_ticket(
        &self,
        ticket: TicketRecord,
        initial_checkpoint: remoteops_autopilot_core::Checkpoint,
    ) -> Result<(), StoreError> {
        self.inner.create_ticket(ticket, initial_checkpoint).await
    }

    async fn load_ticket(&self, ticket_id: &TicketId) -> Result<Option<TicketRecord>, StoreError> {
        self.inner.load_ticket(ticket_id).await
    }

    async fn load_checkpoint(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<remoteops_autopilot_core::Checkpoint>, StoreError> {
        self.inner.load_checkpoint(ticket_id).await
    }

    async fn list_events(
        &self,
        ticket_id: &TicketId,
        after_seq: Option<EventSeq>,
        limit: usize,
    ) -> Result<Vec<TicketEvent>, StoreError> {
        self.inner.list_events(ticket_id, after_seq, limit).await
    }

    async fn list_actions(&self, ticket_id: &TicketId) -> Result<Vec<ActionRecord>, StoreError> {
        self.inner.list_actions(ticket_id).await
    }

    async fn load_approval(
        &self,
        approval_id: &remoteops_autopilot_core::ApprovalId,
    ) -> Result<Option<remoteops_autopilot_core::ApprovalRecord>, StoreError> {
        self.inner.load_approval(approval_id).await
    }

    async fn load_remote_session(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<RemoteSessionRecord>, StoreError> {
        self.inner.load_remote_session(ticket_id).await
    }

    async fn commit_step(
        &self,
        request: CommitStepRequest,
    ) -> Result<CommitStepResult, StoreError> {
        // 仅在工单已有初始事件（revision >= 1）后注入一次模拟并发碰撞。
        if request.expected_version.value() >= 1 && self.inject_once.swap(false, Ordering::SeqCst) {
            return Err(StoreError::VersionConflict {
                expected: request.expected_version,
                actual: request.expected_version.next().expect("rev"),
            });
        }
        self.inner.commit_step(request).await
    }

    async fn lookup_commit(
        &self,
        ticket_id: &TicketId,
        idempotency_key: &IdempotencyKey,
    ) -> Result<Option<CommitStepResult>, StoreError> {
        self.inner.lookup_commit(ticket_id, idempotency_key).await
    }
}

fn base_request(model_id: &str) -> CreateTicketRequest {
    CreateTicketRequest {
        ticket_id: None,
        initial_prompt: "测试工单".to_owned(),
        attachments: Vec::new(),
        model_profile_id: ModelProfileId::new(model_id).expect("model"),
        reasoning_effort: None,
        global_rules: PolicyRuleSet {
            max_permission: PermissionLevel::ReadOnly,
            forbid_write_actions: true,
            forbid_gui_input: true,
            ..PolicyRuleSet::default()
        },
        project_rules: Vec::new(),
        selected_context_sources: Vec::new(),
        candidate_context_sources: Vec::new(),
        candidate_identification_mode: false,
        requested_permission: PermissionLevel::ReadOnly,
        circuit_breaker_limits: CircuitBreakerLimits::new(10, 60_000, 1_000_000),
        access_code: None,
    }
}

#[tokio::test]
async fn blocking_store_and_unavailable_remote_work_on_current_thread_runtime() {
    let dir = tempdir().expect("tempdir");
    let sqlite = Arc::new(SqliteTicketStore::open(dir.path().join("w.sqlite3")).expect("open"));
    let adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let remote = Arc::new(UnavailableRemoteExecutor::new());

    let code = RemoteAccessCode::parse("123-456-789").expect("code");
    assert!(matches!(
        remote.validate_access_code(&code),
        Err(RemoteError::Transport(_))
    ));
    assert!(matches!(
        remote.pair(&code, None).await,
        Err(RemoteError::AgentOffline)
    ));
    let sid = SessionId::new("s1").expect("s1");
    assert!(matches!(
        remote.release(&sid, SessionGeneration::new(1)).await,
        Ok(ControlConfirmation::Uncertain { .. })
    ));

    let engine = Arc::new(AutopilotEngine::new(
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        remote as Arc<dyn RemoteExecutor>,
        Arc::new(ManualClock::fixed()),
        None,
    ));
    engine.register_model(Arc::new(ScriptedModel::new(
        "m1",
        Duration::ZERO,
        vec![finish_response("纯离线完成")],
    )));

    let ticket = engine
        .create_ticket(base_request("m1"))
        .await
        .expect("create");
    let page = adapter
        .list_tickets(TicketListQuery {
            status_filter: TicketStatusFilter::Running,
            limit: 10,
            cursor: None,
        })
        .await
        .expect("list");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].ticket_id, ticket.ticket_id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emergency_stop_preempts_slow_step_immediately_and_blocks_overwrite() {
    let dir = tempdir().expect("tempdir");
    let sqlite =
        Arc::new(SqliteTicketStore::open(dir.path().join("preempt.sqlite3")).expect("open"));
    let adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let remote = Arc::new(MockRemote::new(Duration::ZERO));
    let model = Arc::new(ScriptedModel::new(
        "slow-model",
        Duration::from_secs(4),
        vec![finish_response("不该覆盖急停")],
    ));

    let engine = Arc::new(AutopilotEngine::new(
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::clone(&remote) as Arc<dyn RemoteExecutor>,
        Arc::new(ManualClock::fixed()),
        None,
    ));
    engine.register_model(Arc::clone(&model) as Arc<dyn ModelProvider>);

    let worker = AutopilotWorker::new(
        Arc::clone(&engine),
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::clone(&adapter) as Arc<dyn TicketCatalog>,
        WorkerConfig::default(),
    );
    let handle = worker.handle();

    let ticket = engine
        .create_ticket(base_request("slow-model"))
        .await
        .expect("create");
    handle.wake_ticket(ticket.ticket_id.clone());

    // 等待慢模型调用确实已经开始执行。
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(model.calls.load(Ordering::SeqCst), 1);

    let started = Instant::now();
    let outcome = handle
        .emergency_stop(&ticket.ticket_id, "立即急停抢占")
        .await
        .expect("emergency stop");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "急停必须立即抢占，绝不能苦等 4 秒慢步骤，实际耗时 {elapsed:?}"
    );
    assert_eq!(
        outcome.ticket.status,
        TicketStatus::Closed(CloseOutcome::Aborted)
    );

    // 等待片刻确认状态保持 Closed(Aborted) 绝不被覆盖。
    tokio::time::sleep(Duration::from_millis(120)).await;
    let persisted = adapter
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists");
    assert_eq!(
        persisted.status,
        TicketStatus::Closed(CloseOutcome::Aborted)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn version_conflict_recovers_gracefully_without_replaying_remote_action() {
    let dir = tempdir().expect("tempdir");
    let sqlite =
        Arc::new(SqliteTicketStore::open(dir.path().join("conflict.sqlite3")).expect("open"));
    let base_adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let conflict_store = Arc::new(ConflictInjectingStore {
        inner: Arc::clone(&base_adapter),
        inject_once: AtomicBool::new(true),
    });
    let remote = Arc::new(MockRemote::new(Duration::ZERO));
    let model = Arc::new(ScriptedModel::new(
        "m-conflict",
        Duration::ZERO,
        vec![
            // 第 1 次遇到注入的 VersionConflict（在写入 assistant_message 前），worker 重载后再推进一次完成。
            finish_response("冲突前尝试"),
            finish_response("冲突后优雅收敛完成"),
        ],
    ));

    let engine = Arc::new(AutopilotEngine::new(
        Arc::clone(&conflict_store) as Arc<dyn TicketStore>,
        Arc::clone(&remote) as Arc<dyn RemoteExecutor>,
        Arc::new(ManualClock::fixed()),
        None,
    ));
    engine.register_model(model as Arc<dyn ModelProvider>);

    let worker = AutopilotWorker::new(
        Arc::clone(&engine),
        Arc::clone(&conflict_store) as Arc<dyn TicketStore>,
        Arc::clone(&base_adapter) as Arc<dyn TicketCatalog>,
        WorkerConfig::default(),
    );
    let handle = worker.handle();
    let mut rx = handle.subscribe_events();

    let ticket = engine
        .create_ticket(base_request("m-conflict"))
        .await
        .expect("create");
    handle.wake_ticket(ticket.ticket_id.clone());

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(t)) = base_adapter.load_ticket(&ticket.ticket_id).await
            && t.status == TicketStatus::Closed(CloseOutcome::Diagnosed)
        {
            break;
        }
        assert!(Instant::now() < deadline, "冲突后工单应优雅收敛结案");
        let _ = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;
    }
    assert_eq!(remote.execute_calls.load(Ordering::SeqCst), 0);
}

async fn seed_crashed_tickets(
    db_path: &std::path::Path,
    clock: &Arc<ManualClock>,
) -> (TicketId, TicketId) {
    let sqlite = Arc::new(SqliteTicketStore::open(db_path).expect("open"));
    let adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let engine = AutopilotEngine::new(
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::new(UnavailableRemoteExecutor::new()),
        Arc::clone(clock) as Arc<dyn Clock>,
        None,
    );
    engine.register_model(Arc::new(ScriptedModel::new(
        "m1",
        Duration::ZERO,
        vec![tool_response(
            "ask-1",
            TOOL_REQUEST_USER_INFO,
            json!({ "prompt": "请补充信息" }),
        )],
    )));

    let ta = engine.create_ticket(base_request("m1")).await.expect("ta");
    let tb = engine.create_ticket(base_request("m1")).await.expect("tb");
    let _ = engine.step(&tb.ticket_id).await.expect("tb to waiting");

    let now = clock.now();
    let exec_write = ActionRecord {
        action_id: ActionId::new("act-crash-write").expect("aid"),
        idempotency_key: IdempotencyKey::generate(),
        kind: ActionKind::WriteBackground,
        status: ActionStatus::Executing,
        tool_name: "restart_service".to_owned(),
        summary: "遗留写动作".to_owned(),
        fingerprint: ActionFingerprint::compute(
            ActionKind::WriteBackground,
            "restart_service",
            "{}",
        ),
        session_id: Some(SessionId::new("sess-old-a").expect("sa")),
        session_generation: Some(SessionGeneration::new(9)),
        approval_id: None,
        created_at: now,
        updated_at: now,
        reconciled_by_action_id: None,
    };
    inject_active_session_and_actions(
        &adapter,
        &ta.ticket_id,
        "sess-old-a",
        9,
        "dev-crash-a",
        vec![exec_write],
        now,
    )
    .await;
    inject_active_session_and_actions(
        &adapter,
        &tb.ticket_id,
        "sess-old-b",
        3,
        "dev-wait-b",
        Vec::new(),
        now,
    )
    .await;
    (ta.ticket_id, tb.ticket_id)
}

async fn inject_active_session_and_actions(
    adapter: &BlockingTicketStoreAdapter,
    ticket_id: &TicketId,
    session_id: &str,
    generation: u64,
    device_id: &str,
    actions: Vec<ActionRecord>,
    now: DateTime<Utc>,
) {
    let ticket = adapter
        .load_ticket(ticket_id)
        .await
        .expect("load")
        .expect("exists");
    let mut cp = adapter
        .load_checkpoint(ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    let sid = SessionId::new(session_id).expect("sid");
    let did = DeviceId::new(device_id).expect("did");
    let session_gen = SessionGeneration::new(generation);
    cp.target_device_id = Some(did.clone());
    cp.session_id = Some(sid.clone());
    cp.session_generation = Some(session_gen);
    for act in &actions {
        cp.pending_actions
            .push(remoteops_autopilot_core::PendingActionSnapshot::from_action_record(act));
    }

    let mut sess = RemoteSessionRecord::disconnected();
    sess.begin_pairing().expect("pair");
    sess.mark_active(sid, session_gen, did, RemoteChannelKind::NativeAi, now)
        .expect("active");

    adapter
        .commit_step(CommitStepRequest {
            ticket_id: ticket_id.clone(),
            expected_version: ticket.revision,
            idempotency_key: IdempotencyKey::generate(),
            updated_status: None,
            updated_human_confirmation: None,
            updated_remote_session: Some(sess),
            events: Vec::new(),
            actions,
            approvals: Vec::new(),
            checkpoint: cp,
        })
        .await
        .expect("inject commit");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_recovery_converges_executing_and_active_sessions() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("recovery.sqlite3");
    let clock = Arc::new(ManualClock::fixed());
    let (tid_a, tid_b) = seed_crashed_tickets(&db_path, &clock).await;

    let sqlite = Arc::new(SqliteTicketStore::open(&db_path).expect("reopen"));
    let adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let remote = Arc::new(MockRemote::new(Duration::ZERO));
    remote.release_uncertain.store(true, Ordering::SeqCst);

    let engine = Arc::new(AutopilotEngine::new(
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::clone(&remote) as Arc<dyn RemoteExecutor>,
        Arc::clone(&clock) as Arc<dyn Clock>,
        None,
    ));
    engine.register_model(Arc::new(ScriptedModel::new(
        "m1",
        Duration::ZERO,
        vec![tool_response(
            "ask-after-recovery",
            TOOL_REQUEST_USER_INFO,
            json!({ "prompt": "恢复后请求确认" }),
        )],
    )));

    let worker = AutopilotWorker::new(
        Arc::clone(&engine),
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::clone(&adapter) as Arc<dyn TicketCatalog>,
        WorkerConfig::default(),
    );

    let report = worker.run_startup_recovery().await.expect("recovery");
    assert_eq!(report.scanned_tickets, 2);
    assert_eq!(report.recovered_tickets, 2);
    assert_eq!(report.recovered_unknown_actions, 1);
    assert_eq!(report.recovered_remote_sessions, 2);
    assert_eq!(report.scheduled_running_tickets, 1);

    let tb_after = adapter
        .load_ticket(&tid_b)
        .await
        .expect("b")
        .expect("exists");
    assert_eq!(
        tb_after.remote_session.status,
        RemoteSessionStatus::Uncertain
    );
    assert!(matches!(
        tb_after.remote_session.release_outcome,
        Some(ReleaseOutcome::Uncertain { .. })
    ));
    let cp_b = adapter
        .load_checkpoint(&tid_b)
        .await
        .expect("cp b")
        .expect("exists");
    assert_eq!(
        cp_b.target_device_id.as_ref().map(DeviceId::as_str),
        Some("dev-wait-b")
    );

    let actions_a = adapter.list_actions(&tid_a).await.expect("actions a");
    assert_eq!(actions_a[0].status, ActionStatus::Unknown);
    let cp_a = adapter
        .load_checkpoint(&tid_a)
        .await
        .expect("cp a")
        .expect("exists");
    assert_eq!(
        cp_a.target_device_id.as_ref().map(DeviceId::as_str),
        Some("dev-crash-a")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_timeout_sweep_keeps_alive_short_wait_and_releases_long_wait() {
    let dir = tempdir().expect("tempdir");
    let sqlite = Arc::new(SqliteTicketStore::open(dir.path().join("wait.sqlite3")).expect("open"));
    let adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let clock = Arc::new(ManualClock::fixed());
    let remote = Arc::new(MockRemote::new(Duration::ZERO));

    let engine = Arc::new(AutopilotEngine::new(
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::clone(&remote) as Arc<dyn RemoteExecutor>,
        Arc::clone(&clock) as Arc<dyn Clock>,
        None,
    ));
    engine.register_model(Arc::new(ScriptedModel::new(
        "m1",
        Duration::ZERO,
        vec![tool_response(
            "ask-wait",
            TOOL_REQUEST_USER_INFO,
            json!({ "prompt": "等待回复" }),
        )],
    )));

    let worker = AutopilotWorker::new(
        Arc::clone(&engine),
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::clone(&adapter) as Arc<dyn TicketCatalog>,
        WorkerConfig::default(),
    );

    let tc = engine.create_ticket(base_request("m1")).await.expect("tc");
    let _ = engine.step(&tc.ticket_id).await.expect("tc wait");
    inject_active_session_and_actions(
        &adapter,
        &tc.ticket_id,
        "sess-wait-c",
        2,
        "dev-wait-c",
        Vec::new(),
        clock.now(),
    )
    .await;

    clock.advance_secs(30);
    assert_eq!(worker.sweep_wait_timeouts_once().await.expect("sweep 1"), 0);

    clock.advance_secs(70);
    assert_eq!(worker.sweep_wait_timeouts_once().await.expect("sweep 2"), 1);
    let tc_after = adapter
        .load_ticket(&tc.ticket_id)
        .await
        .expect("tc")
        .expect("exists");
    assert_eq!(tc_after.remote_session.status, RemoteSessionStatus::None);
    let _ = TOOL_REMOTE_ACTION;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)]
async fn takeover_preempts_slow_write_step_without_releasing_session_and_marks_unknown() {
    let dir = tempdir().expect("tempdir");
    let sqlite =
        Arc::new(SqliteTicketStore::open(dir.path().join("takeover.sqlite3")).expect("open"));
    let adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let clock = Arc::new(ManualClock::fixed());
    let remote = Arc::new(MockRemote::new(Duration::from_secs(4)));
    let write_args = json!({ "service_name": "Spooler", "action": "restart" });
    let model = Arc::new(ScriptedModel::new(
        "m-write",
        Duration::ZERO,
        vec![
            tool_response(
                "call-slow-write",
                TOOL_REMOTE_ACTION,
                json!({
                    "kind": "write_background",
                    "tool_name": "control_service",
                    "arguments": write_args,
                    "summary": "耗时 4 秒的慢写操作"
                }),
            ),
            finish_response("不应在接管后覆盖 HumanTakeover"),
        ],
    ));

    let engine = Arc::new(AutopilotEngine::new(
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::clone(&remote) as Arc<dyn RemoteExecutor>,
        Arc::clone(&clock) as Arc<dyn Clock>,
        None,
    ));
    engine.register_model(model as Arc<dyn ModelProvider>);

    let worker = AutopilotWorker::new(
        Arc::clone(&engine),
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::clone(&adapter) as Arc<dyn TicketCatalog>,
        WorkerConfig::default(),
    );
    let handle = worker.handle();

    let mut req = base_request("m-write");
    req.global_rules = PolicyRuleSet {
        max_permission: PermissionLevel::ExternalApproval,
        forbid_write_actions: false,
        forbid_gui_input: true,
        ..PolicyRuleSet::default()
    };
    req.requested_permission = PermissionLevel::ExternalApproval;
    req.access_code = Some(EphemeralAccessCode::new(
        RemoteAccessCode::parse("123-456-789").expect("code"),
        clock.now() + ChronoDuration::minutes(10),
        3,
    ));
    let ticket = engine.create_ticket(req).await.expect("create");

    // 第 1 步：配对并暂停在 Waiting(NeedApproval)。
    let wait_step = engine.step(&ticket.ticket_id).await.expect("need approval");
    assert!(matches!(
        wait_step,
        remoteops_autopilot_core::StepOutcome::Waiting {
            reason: WaitingReason::NeedApproval,
            ..
        }
    ));

    let pending_action = adapter
        .list_actions(&ticket.ticket_id)
        .await
        .expect("actions")
        .into_iter()
        .next()
        .expect("action");
    let loaded_ticket = adapter
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists");
    let approval = ApprovalRecord {
        approval_id: ApprovalId::generate(),
        action_id: pending_action.action_id.clone(),
        idempotency_key: pending_action.idempotency_key.clone(),
        session_id: loaded_ticket
            .remote_session
            .session_id
            .clone()
            .expect("sid"),
        session_generation: loaded_ticket.remote_session.generation,
        action_fingerprint: compute_action_fingerprint(
            ActionKind::WriteBackground,
            "control_service",
            &write_args,
        ),
        source: ApprovalSource::AuthenticatedHumanChannel {
            channel_id: "worker_test".to_owned(),
        },
        approver_id: Some("ops-test".to_owned()),
        external_ref: None,
        issued_at: clock.now(),
        expires_at: clock.now() + ChronoDuration::seconds(300),
        consumed_at: None,
    };
    engine
        .submit_approval(&ticket.ticket_id, approval)
        .await
        .expect("approve");

    // 唤醒 worker 开始执行 4 秒慢写动作。
    handle.wake_ticket(ticket.ticket_id.clone());

    let wait_exec = Instant::now();
    while remote.execute_calls.load(Ordering::SeqCst) == 0 {
        assert!(
            wait_exec.elapsed() < Duration::from_secs(3),
            "慢写动作应在后台开始执行"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 慢写执行中途立即调用 worker.takeover：必须远短于 4 秒立即生效、不释放会话、标 Unknown。
    let started = Instant::now();
    let taken = handle
        .takeover(&ticket.ticket_id, "人工立即抢占接管")
        .await
        .expect("takeover");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "takeover 必须立即抢占，绝不能苦等 4 秒慢写步骤，实际耗时 {elapsed:?}"
    );
    assert_eq!(
        taken.status,
        TicketStatus::Waiting(WaitingReason::HumanTakeover)
    );
    assert_eq!(
        taken.remote_session.status,
        RemoteSessionStatus::Active,
        "takeover 绝不得释放远端会话"
    );
    assert_eq!(
        remote.release_calls.load(Ordering::SeqCst),
        0,
        "takeover 绝不得调用 remote.release"
    );

    let actions_after = adapter
        .list_actions(&ticket.ticket_id)
        .await
        .expect("actions");
    assert_eq!(actions_after[0].status, ActionStatus::Unknown);

    // 等待片刻确认晚返回的慢步骤绝不得覆盖 Waiting(HumanTakeover) 或 Unknown。
    tokio::time::sleep(Duration::from_millis(150)).await;
    let persisted = adapter
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists");
    assert_eq!(
        persisted.status,
        TicketStatus::Waiting(WaitingReason::HumanTakeover)
    );
    assert_eq!(persisted.remote_session.status, RemoteSessionStatus::Active);
    let persisted_actions = adapter
        .list_actions(&ticket.ticket_id)
        .await
        .expect("actions");
    assert_eq!(persisted_actions[0].status, ActionStatus::Unknown);
}
