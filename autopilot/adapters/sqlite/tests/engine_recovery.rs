use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use remoteops_autopilot_core::{
    ActionExecutionContext, ActionKind, ActionStatus, ApprovalId, ApprovalRecord, ApprovalSource,
    ApprovalValidationContext, ApprovalValidationError, AutopilotEngine, CircuitBreakerLimits,
    Clock, CloseOutcome, ControlConfirmation, CostEstimate, CreateTicketRequest, DeviceId,
    EngineError, EphemeralAccessCode, ExecutionGrant, ModelCallOutcome, ModelCapabilities,
    ModelDataScope, ModelError, ModelProfileId, ModelProvider, ModelRequest, ModelResponse,
    ModelUsage, PairResult, PermissionLevel, PolicyRuleSet, ReasoningEffort, RemoteAccessCode,
    RemoteActionRequest, RemoteActionResult, RemoteCapabilities, RemoteChannelKind, RemoteError,
    RemoteExecutor, RemoteInteractionState, RemoteSessionStatus, SessionGeneration, SessionId,
    StepOutcome, TOOL_FINISH_TICKET, TOOL_REMOTE_ACTION, TicketStatus, TicketStore,
    ToolCallRequest, WaitingReason, compute_action_fingerprint, validate_approval,
};
use remoteops_autopilot_sqlite::SqliteTicketStore;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use tokio::sync::Notify;

// ============================================================================
// 轻量测试桩（时钟、脚本化模型与远端执行器）
// ============================================================================

struct ManualClock {
    now: Mutex<DateTime<Utc>>,
}

impl ManualClock {
    fn fixed() -> Self {
        let base = Utc
            .with_ymd_and_hms(2027, 1, 1, 14, 0, 0)
            .single()
            .expect("固定 UTC 测试时间合法");
        Self {
            now: Mutex::new(base),
        }
    }

    fn advance_secs(&self, secs: i64) {
        let mut guard = self.now.lock().expect("lock clock");
        *guard += Duration::seconds(secs);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().expect("lock clock")
    }
}

struct ScriptedModel {
    profile_id: ModelProfileId,
    turns: Mutex<VecDeque<ToolCallRequest>>,
}

impl ScriptedModel {
    fn new(profile: &str, calls: Vec<ToolCallRequest>) -> Self {
        Self {
            profile_id: ModelProfileId::new(profile).expect("profile id"),
            turns: Mutex::new(calls.into_iter().collect()),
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
            supports_vision: false,
            reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
            context_window_tokens: 64_000,
            data_scope: ModelDataScope::PrivateCloud,
        }
    }

    fn estimate_cost(&self, _request: &ModelRequest) -> Result<CostEstimate, ModelError> {
        Ok(CostEstimate {
            estimated_input_tokens: 200,
            estimated_output_tokens: 100,
            estimated_cost_micros: 5_000,
        })
    }

    async fn generate(&self, _request: &ModelRequest) -> Result<ModelCallOutcome, ModelError> {
        let next = self
            .turns
            .lock()
            .expect("lock turns")
            .pop_front()
            .ok_or_else(|| ModelError::Internal("scripted model queue exhausted".to_owned()))?;
        Ok(ModelCallOutcome::Completed(ModelResponse {
            text: None,
            tool_calls: vec![next],
            usage: ModelUsage {
                input_tokens: 200,
                output_tokens: 80,
                cached_input_tokens: 0,
                actual_cost_micros: 5_000,
            },
            finish_reason: "tool_calls".to_owned(),
        }))
    }
}

struct RemoteState {
    next_generation: u64,
    execute_calls: Vec<(ActionExecutionContext, RemoteActionRequest)>,
    execute_results: VecDeque<Result<RemoteActionResult, RemoteError>>,
    release_calls: usize,
    crash_on_next_execute: Option<Arc<Notify>>,
}

struct MockRemote {
    clock: Arc<ManualClock>,
    device_id: DeviceId,
    state: Mutex<RemoteState>,
}

impl MockRemote {
    fn new(clock: Arc<ManualClock>, device_id: &str) -> Self {
        Self {
            clock,
            device_id: DeviceId::new(device_id).expect("device id"),
            state: Mutex::new(RemoteState {
                next_generation: 0,
                execute_calls: Vec::new(),
                execute_results: VecDeque::new(),
                release_calls: 0,
                crash_on_next_execute: None,
            }),
        }
    }

    fn push_execute_result(&self, res: Result<RemoteActionResult, RemoteError>) {
        self.state
            .lock()
            .expect("lock remote")
            .execute_results
            .push_back(res);
    }

    fn arm_crash_on_next_execute(&self, notify: Arc<Notify>) {
        self.state
            .lock()
            .expect("lock remote")
            .crash_on_next_execute = Some(notify);
    }

    fn execute_call_count(&self) -> usize {
        self.state.lock().expect("lock remote").execute_calls.len()
    }

    fn release_call_count(&self) -> usize {
        self.state.lock().expect("lock remote").release_calls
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
        expected_target_id: Option<&str>,
    ) -> Result<PairResult, RemoteError> {
        if let Some(expected) = expected_target_id
            && expected != self.device_id.as_str()
        {
            return Err(RemoteError::TargetMismatch {
                expected: expected.to_owned(),
                actual: self.device_id.as_str().to_owned(),
            });
        }

        let mut st = self.state.lock().expect("lock remote");
        st.next_generation += 1;
        let gen_num = st.next_generation;
        Ok(PairResult {
            session_id: SessionId::new(format!("sess-{gen_num}")).expect("sess id"),
            session_generation: SessionGeneration::new(gen_num),
            target_device_id: self.device_id.clone(),
            channel_kind: RemoteChannelKind::NativeAi,
            connected_at: self.clock.now(),
        })
    }

    async fn capabilities(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<RemoteCapabilities, RemoteError> {
        Ok(RemoteCapabilities {
            supports_shell: true,
            supports_file_transfer: true,
            supports_gui_vision: false,
            supports_gui_input: false,
            supports_emergency_stop: true,
            supported_tools: vec!["check_service".to_owned(), "restart_service".to_owned()],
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
        ctx: ActionExecutionContext,
        request: RemoteActionRequest,
    ) -> Result<RemoteActionResult, RemoteError> {
        let crash_notify = self
            .state
            .lock()
            .expect("lock remote")
            .crash_on_next_execute
            .take();
        if let Some(notify) = crash_notify {
            // 阶段 1 已落盘 Executing + 消费一次性审批，此时模拟进程在 RPC 途中崩溃。
            notify.notify_one();
            std::future::pending::<()>().await;
        }

        let mut st = self.state.lock().expect("lock remote");
        st.execute_calls.push((ctx, request.clone()));
        if let Some(scripted) = st.execute_results.pop_front() {
            return scripted;
        }
        Ok(RemoteActionResult {
            output: json!({ "ok": true, "tool": request.tool_name }),
            summary: format!("已执行 {}", request.tool_name),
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
        Ok(ControlConfirmation::Confirmed {
            confirmed_at: self.clock.now(),
            detail: Some("cancelled".to_owned()),
        })
    }

    async fn emergency_stop(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
        _reason: &str,
    ) -> Result<ControlConfirmation, RemoteError> {
        Ok(ControlConfirmation::Confirmed {
            confirmed_at: self.clock.now(),
            detail: Some("stopped".to_owned()),
        })
    }

    async fn release(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<ControlConfirmation, RemoteError> {
        self.state.lock().expect("lock remote").release_calls += 1;
        Ok(ControlConfirmation::Confirmed {
            confirmed_at: self.clock.now(),
            detail: Some("released".to_owned()),
        })
    }
}

fn remote_tool_call(
    id: &str,
    kind: &str,
    tool_name: &str,
    arguments: &serde_json::Value,
    summary: &str,
) -> ToolCallRequest {
    ToolCallRequest {
        call_id: id.to_owned(),
        name: TOOL_REMOTE_ACTION.to_owned(),
        arguments: json!({
            "kind": kind,
            "tool_name": tool_name,
            "arguments": arguments,
            "summary": summary,
        }),
    }
}

fn finish_tool_call(id: &str, outcome: &str, summary: &str) -> ToolCallRequest {
    ToolCallRequest {
        call_id: id.to_owned(),
        name: TOOL_FINISH_TICKET.to_owned(),
        arguments: json!({
            "outcome": outcome,
            "summary": summary,
        }),
    }
}

fn base_request(
    model: &str,
    permission: PermissionLevel,
    clock: &ManualClock,
    raw_code: &str,
) -> CreateTicketRequest {
    let code = RemoteAccessCode::parse(raw_code).expect("valid access code");
    let ephemeral = EphemeralAccessCode::new(code, clock.now() + Duration::seconds(600), 3);
    CreateTicketRequest {
        ticket_id: None,
        initial_prompt: "线上订单服务异常，请排查并恢复".to_owned(),
        attachments: Vec::new(),
        model_profile_id: ModelProfileId::new(model).expect("model id"),
        reasoning_effort: Some(ReasoningEffort::Medium),
        global_rules: PolicyRuleSet {
            max_permission: PermissionLevel::FullAccess,
            ..PolicyRuleSet::default()
        },
        project_rules: Vec::new(),
        selected_context_sources: Vec::new(),
        candidate_context_sources: Vec::new(),
        candidate_identification_mode: false,
        requested_permission: permission,
        circuit_breaker_limits: CircuitBreakerLimits::new(20, 300_000, 1_000_000),
        access_code: Some(ephemeral),
    }
}

// ============================================================================
// 剧本 A：真实磁盘 SQLite 重启恢复 Unknown 写阻断 -> 只读核对收敛 -> 解锁结案释放
// ============================================================================

async fn scenario_a_phase1_run_until_unknown_write(
    db_path: &std::path::Path,
    clock: &Arc<ManualClock>,
    remote: &Arc<MockRemote>,
) -> remoteops_autopilot_core::TicketId {
    let store = Arc::new(SqliteTicketStore::open(db_path).expect("open disk store"));
    let model = Arc::new(ScriptedModel::new(
        "m-disk",
        vec![
            remote_tool_call(
                "c1",
                "read_only",
                "check_service",
                &json!({ "service": "orders" }),
                "连机只读诊断服务状态",
            ),
            remote_tool_call(
                "c2",
                "write_background",
                "restart_service",
                &json!({ "service": "orders" }),
                "重启订单服务（模拟超时结果未知）",
            ),
        ],
    ));
    remote.push_execute_result(Ok(RemoteActionResult {
        output: json!({ "status": "degraded" }),
        summary: "orders 服务异常".to_owned(),
        attachments: Vec::new(),
    }));
    remote.push_execute_result(Err(RemoteError::TimeoutOutcomeUnknown {
        reason: "rpc ack timeout".to_owned(),
    }));

    let engine = AutopilotEngine::new(
        Arc::clone(&store) as Arc<dyn TicketStore>,
        Arc::clone(remote) as Arc<dyn RemoteExecutor>,
        Arc::clone(clock) as Arc<dyn Clock>,
        None,
    );
    engine.register_model(model as Arc<dyn ModelProvider>);

    let ticket = engine
        .create_ticket(base_request(
            "m-disk",
            PermissionLevel::FullAccess,
            clock,
            "482915307",
        ))
        .await
        .expect("create ticket");

    assert!(matches!(
        engine.step(&ticket.ticket_id).await.expect("step 1"),
        StepOutcome::Progressed { .. }
    ));
    assert!(matches!(
        engine.step(&ticket.ticket_id).await.expect("step 2"),
        StepOutcome::Progressed { .. }
    ));
    assert_eq!(remote.execute_call_count(), 2);
    let cp = store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert!(cp.has_unreconciled_unknown_write());

    // 返回后彻底销毁原引擎与 SQLite 连接。
    ticket.ticket_id
}

fn build_scenario_a_phase2_model() -> Arc<ScriptedModel> {
    Arc::new(ScriptedModel::new(
        "m-disk",
        vec![
            remote_tool_call(
                "c3",
                "write_background",
                "restart_service",
                &json!({ "service": "orders", "retry": 2 }),
                "重启后在未核对前尝试新写操作（应被拦截）",
            ),
            remote_tool_call(
                "c4",
                "read_only",
                "check_service",
                &json!({ "service": "orders", "verify": true }),
                "重启后执行只读核对",
            ),
            remote_tool_call(
                "c5",
                "write_background",
                "restart_service",
                &json!({ "service": "orders", "post_reconcile": true }),
                "核对收敛后执行新写操作（应解锁放行）",
            ),
            finish_tool_call("c6", "resolved", "只读核对收敛后完成恢复并结案"),
        ],
    ))
}

async fn scenario_a_phase2_reopen_reconcile_and_close(
    db_path: &std::path::Path,
    ticket_id: &remoteops_autopilot_core::TicketId,
    clock: &Arc<ManualClock>,
    remote: &Arc<MockRemote>,
) {
    let reopened_store = Arc::new(SqliteTicketStore::open(db_path).expect("reopen disk store"));
    let fresh_engine = AutopilotEngine::new(
        Arc::clone(&reopened_store) as Arc<dyn TicketStore>,
        Arc::clone(remote) as Arc<dyn RemoteExecutor>,
        Arc::clone(clock) as Arc<dyn Clock>,
        None,
    );
    fresh_engine.register_model(build_scenario_a_phase2_model() as Arc<dyn ModelProvider>);

    let cp_after_restart = reopened_store
        .load_checkpoint(ticket_id)
        .await
        .expect("cp after restart")
        .expect("exists");
    assert!(cp_after_restart.has_unreconciled_unknown_write());
    let unknown_action_id = cp_after_restart.unreconciled_unknown_writes()[0]
        .action_id
        .clone();

    assert!(matches!(
        fresh_engine
            .step(ticket_id)
            .await
            .expect("blocked new write"),
        StepOutcome::Progressed { .. }
    ));
    assert_eq!(
        remote.execute_call_count(),
        2,
        "磁盘重启后 Unknown 写动作必须继续阻断新写操作"
    );

    assert!(matches!(
        fresh_engine.step(ticket_id).await.expect("readonly verify"),
        StepOutcome::Progressed { .. }
    ));
    assert_eq!(remote.execute_call_count(), 3);

    let verify_action_id = reopened_store
        .list_actions(ticket_id)
        .await
        .expect("list actions")
        .iter()
        .rev()
        .find(|a| a.kind == ActionKind::ReadOnly && a.status == ActionStatus::Succeeded)
        .expect("readonly verify action")
        .action_id
        .clone();
    fresh_engine
        .reconcile_unknown_action(
            ticket_id,
            &unknown_action_id,
            &verify_action_id,
            ActionStatus::Succeeded,
            "只读核对确认此前重启已生效",
        )
        .await
        .expect("reconcile unknown action");

    assert!(matches!(
        fresh_engine.step(ticket_id).await.expect("unblocked write"),
        StepOutcome::Progressed { .. }
    ));
    assert_eq!(remote.execute_call_count(), 4);
    assert!(matches!(
        fresh_engine.step(ticket_id).await.expect("finish ticket"),
        StepOutcome::Closed {
            outcome: CloseOutcome::Resolved,
            ..
        }
    ));
    assert_eq!(remote.release_call_count(), 1, "结案必须自动释放远端会话");

    let final_ticket = reopened_store
        .load_ticket(ticket_id)
        .await
        .expect("final ticket")
        .expect("exists");
    assert_eq!(
        final_ticket.status,
        TicketStatus::Closed(CloseOutcome::Resolved)
    );
    assert_eq!(
        final_ticket.remote_session.status,
        RemoteSessionStatus::None
    );
    assert_eq!(
        reopened_store
            .load_remote_session(ticket_id)
            .await
            .expect("final sess"),
        Some(final_ticket.remote_session)
    );
}

#[tokio::test]
async fn disk_restart_preserves_unknown_write_block_until_readonly_reconciliation_and_close() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("engine_scenario_a.sqlite3");
    let clock = Arc::new(ManualClock::fixed());
    let remote = Arc::new(MockRemote::new(Arc::clone(&clock), "dev-prod-a"));

    let ticket_id = scenario_a_phase1_run_until_unknown_write(&db_path, &clock, &remote).await;

    clock.advance_secs(15);
    scenario_a_phase2_reopen_reconcile_and_close(&db_path, &ticket_id, &clock, &remote).await;
}

// ============================================================================
// 剧本 B：两阶段提交阶段 1 落盘 Executing + 消费一次性审批后进程崩溃 -> 重启收敛
// ============================================================================

async fn scenario_b_phase1_crash_after_consuming_approval(
    db_path: &std::path::Path,
    clock: &Arc<ManualClock>,
    remote: &Arc<MockRemote>,
    appr_id: &ApprovalId,
) -> (
    remoteops_autopilot_core::TicketId,
    remoteops_autopilot_core::ActionId,
    ApprovalRecord,
) {
    let write_args = json!({ "service": "billing" });
    let store = Arc::new(SqliteTicketStore::open(db_path).expect("open disk store"));
    let model = Arc::new(ScriptedModel::new(
        "m-approval",
        vec![remote_tool_call(
            "w-appr",
            "write_background",
            "restart_service",
            &write_args,
            "需要一次性审批的重启写操作",
        )],
    ));

    let engine = AutopilotEngine::new(
        Arc::clone(&store) as Arc<dyn TicketStore>,
        Arc::clone(remote) as Arc<dyn RemoteExecutor>,
        Arc::clone(clock) as Arc<dyn Clock>,
        None,
    );
    engine.register_model(model as Arc<dyn ModelProvider>);

    let ticket = engine
        .create_ticket(base_request(
            "m-approval",
            PermissionLevel::ExternalApproval,
            clock,
            "918273645",
        ))
        .await
        .expect("create ticket");

    let wait = engine.step(&ticket.ticket_id).await.expect("need approval");
    assert!(matches!(
        wait,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedApproval,
            ..
        }
    ));

    let actions = store
        .list_actions(&ticket.ticket_id)
        .await
        .expect("list actions");
    assert_eq!(actions.len(), 1);
    let pending_action = &actions[0];
    let fingerprint =
        compute_action_fingerprint(ActionKind::WriteBackground, "restart_service", &write_args);
    let approval = ApprovalRecord {
        approval_id: appr_id.clone(),
        action_id: pending_action.action_id.clone(),
        idempotency_key: pending_action.idempotency_key.clone(),
        session_id: pending_action.session_id.clone().expect("sess_id"),
        session_generation: pending_action.session_generation.expect("sess_gen"),
        action_fingerprint: fingerprint,
        source: ApprovalSource::DesktopHuman,
        approver_id: Some("lead-ops".to_owned()),
        external_ref: None,
        issued_at: clock.now() - Duration::seconds(2),
        expires_at: clock.now() + Duration::seconds(300),
        consumed_at: None,
    };
    engine
        .submit_approval(&ticket.ticket_id, approval.clone())
        .await
        .expect("submit valid approval");

    let crash_notify = Arc::new(Notify::new());
    remote.arm_crash_on_next_execute(Arc::clone(&crash_notify));
    tokio::select! {
        _ = engine.step(&ticket.ticket_id) => {
            panic!("应被模拟崩溃提前中断，不应执行完阶段 2");
        }
        () = crash_notify.notified() => {}
    }

    (ticket.ticket_id, pending_action.action_id.clone(), approval)
}

#[tokio::test]
async fn disk_crash_after_phase1_recovers_executing_to_unknown_and_blocks_approval_replay() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("engine_scenario_b.sqlite3");
    let clock = Arc::new(ManualClock::fixed());
    let remote = Arc::new(MockRemote::new(Arc::clone(&clock), "dev-prod-b"));
    let appr_id = ApprovalId::new("appr-once-crash").expect("approval id");

    let (ticket_id, crashed_action_id, original_approval) =
        scenario_b_phase1_crash_after_consuming_approval(&db_path, &clock, &remote, &appr_id).await;

    // 重开磁盘 SQLite 文件并新建 AutopilotEngine 核验崩溃恢复。
    clock.advance_secs(10);
    let reopened_store = Arc::new(SqliteTicketStore::open(&db_path).expect("reopen disk store"));

    let pre_recovery_actions = reopened_store
        .list_actions(&ticket_id)
        .await
        .expect("actions before recovery");
    assert_eq!(pre_recovery_actions[0].action_id, crashed_action_id);
    assert_eq!(pre_recovery_actions[0].status, ActionStatus::Executing);

    let persisted_approval = reopened_store
        .load_approval(&appr_id)
        .await
        .expect("load approval")
        .expect("approval persisted");
    assert!(
        persisted_approval.consumed_at.is_some(),
        "阶段 1 必须在同事务消费一次性审批并落盘"
    );

    let fresh_engine = AutopilotEngine::new(
        Arc::clone(&reopened_store) as Arc<dyn TicketStore>,
        Arc::clone(&remote) as Arc<dyn RemoteExecutor>,
        Arc::clone(&clock) as Arc<dyn Clock>,
        None,
    );
    fresh_engine.register_model(Arc::new(ScriptedModel::new("m-approval", Vec::new())));

    let recovered = fresh_engine
        .step(&ticket_id)
        .await
        .expect("recover executing action");
    assert!(matches!(
        recovered,
        StepOutcome::RecoveredUnknownActions { ref action_ids, .. }
            if action_ids.as_slice() == std::slice::from_ref(&crashed_action_id)
    ));
    assert_eq!(
        remote.execute_call_count(),
        0,
        "崩溃恢复绝不得自动重放遗留 Executing 写动作"
    );
    assert_eq!(
        reopened_store
            .list_actions(&ticket_id)
            .await
            .expect("actions after recovery")[0]
            .status,
        ActionStatus::Unknown
    );

    let replay_ctx = ApprovalValidationContext {
        action_id: original_approval.action_id.clone(),
        idempotency_key: original_approval.idempotency_key.clone(),
        session_id: original_approval.session_id.clone(),
        session_generation: original_approval.session_generation,
        action_fingerprint: original_approval.action_fingerprint.clone(),
        now: clock.now(),
    };
    assert!(matches!(
        validate_approval(&persisted_approval, &replay_ctx),
        Err(ApprovalValidationError::AlreadyConsumed { .. })
    ));

    let engine_replay = fresh_engine
        .submit_approval(&ticket_id, persisted_approval)
        .await;
    assert!(matches!(
        engine_replay,
        Err(
            EngineError::InvalidApproval(ApprovalValidationError::AlreadyConsumed { .. })
                | EngineError::InvalidOperation(_)
        )
    ));
}
