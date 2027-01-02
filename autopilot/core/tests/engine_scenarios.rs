mod common;

use chrono::Duration;
use common::{
    InMemoryTicketStore, ManualClock, MockContextProvider, MockModelProvider, MockNotifier,
    MockRemoteExecutor,
};
use remoteops_autopilot_core::{
    AccessCodeLifecycle, ActionFingerprint, ActionId, ActionKind, ActionRecord, ActionStatus,
    ApprovalId, ApprovalRecord, ApprovalSource, ApprovalValidationError, AttachmentRef,
    AutopilotEngine, CircuitBreakerLimits, Clock, CloseOutcome, ContextScope, ContextSourceId,
    ControlConfirmation, CostEstimate, CreateTicketRequest, DEFAULT_SHORT_WAIT_THRESHOLD_MS,
    DeviceId, EngineError, EphemeralAccessCode, HumanResolutionConfirmation, IdempotencyKey,
    ModelCallOutcome, ModelDataScope, ModelError, ModelProfileId, NotificationError,
    PermissionLevel, PolicyRuleSet, ReasoningEffort, ReleaseOutcome, RemoteAccessCode,
    RemoteChannelKind, RemoteError, RemoteInteractionState, RemoteSessionRecord,
    RemoteSessionStatus, SessionGeneration, SessionId, StepOutcome, StoreError,
    TOOL_CONTEXT_BOOTSTRAP, TOOL_CONTEXT_READ, TOOL_CONTEXT_SEARCH, TOOL_FINISH_TICKET,
    TOOL_REMOTE_ACTION, TOOL_REQUEST_CONTEXT_SELECTION, TOOL_REQUEST_USER_INFO, TicketId,
    TicketStatus, TicketStore, ToolCallRequest, WaitTimeoutOutcome, WaitingReason,
    compute_action_fingerprint,
};
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct TestHarness {
    clock: Arc<ManualClock>,
    store: Arc<InMemoryTicketStore>,
    remote: Arc<MockRemoteExecutor>,
    notifier: Arc<MockNotifier>,
    engine: AutopilotEngine,
}

impl TestHarness {
    fn new() -> Self {
        let clock = Arc::new(ManualClock::fixed());
        let store = Arc::new(InMemoryTicketStore::new());
        let remote = Arc::new(MockRemoteExecutor::new(Arc::clone(&clock)));
        let notifier = Arc::new(MockNotifier::new());
        let engine = AutopilotEngine::new(
            Arc::clone(&store) as Arc<dyn TicketStore>,
            Arc::clone(&remote) as Arc<dyn remoteops_autopilot_core::RemoteExecutor>,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Some(Arc::clone(&notifier) as Arc<dyn remoteops_autopilot_core::Notifier>),
        );
        Self {
            clock,
            store,
            remote,
            notifier,
            engine,
        }
    }

    fn make_ephemeral_code(
        &self,
        raw: &str,
        ttl_secs: i64,
        max_attempts: u32,
    ) -> EphemeralAccessCode {
        let code = RemoteAccessCode::parse(raw).expect("valid code");
        EphemeralAccessCode::new(
            code,
            self.clock.now() + Duration::seconds(ttl_secs),
            max_attempts,
        )
    }
}

fn tool_call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCallRequest {
    ToolCallRequest {
        call_id: id.to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

fn remote_call(
    id: &str,
    kind: &str,
    tool_name: &str,
    arguments: &serde_json::Value,
    summary: &str,
) -> ToolCallRequest {
    tool_call(
        id,
        TOOL_REMOTE_ACTION,
        json!({
            "kind": kind,
            "tool_name": tool_name,
            "arguments": arguments,
            "summary": summary,
        }),
    )
}

fn register_candidate_projects(h: &TestHarness) -> (ContextSourceId, ContextSourceId) {
    let ctx_a = ContextSourceId::new("proj-a").expect("id");
    let ctx_b = ContextSourceId::new("proj-b").expect("id");
    h.engine.register_context_provider(
        ctx_a.clone(),
        Arc::new(MockContextProvider::new(
            "proj-a",
            "项目 A",
            ContextScope::Project,
            Some(PolicyRuleSet {
                max_permission: PermissionLevel::FullAccess,
                ..PolicyRuleSet::default()
            }),
            "项目 A 摘要",
            vec![("a.md", "项目 A 文档")],
        )),
    );
    h.engine.register_context_provider(
        ctx_b.clone(),
        Arc::new(MockContextProvider::new(
            "proj-b",
            "项目 B",
            ContextScope::Project,
            None,
            "项目 B 摘要",
            vec![("b.md", "项目 B 文档")],
        )),
    );
    (ctx_a, ctx_b)
}

fn make_crashed_write(id: &str, now: chrono::DateTime<chrono::Utc>) -> ActionRecord {
    ActionRecord {
        action_id: remoteops_autopilot_core::ActionId::new(id).expect("id"),
        idempotency_key: IdempotencyKey::generate(),
        kind: ActionKind::WriteBackground,
        status: ActionStatus::Executing,
        tool_name: "write_config".to_owned(),
        summary: "崩溃前遗留写动作".to_owned(),
        fingerprint: compute_action_fingerprint(
            ActionKind::WriteBackground,
            "write_config",
            &json!({}),
        ),
        session_id: None,
        session_generation: None,
        approval_id: None,
        created_at: now,
        updated_at: now,
        reconciled_by_action_id: None,
    }
}

fn base_ticket_request(model: &str, permission: PermissionLevel) -> CreateTicketRequest {
    CreateTicketRequest {
        ticket_id: None,
        initial_prompt: "线上服务响应超时，请排查原因".to_owned(),
        attachments: Vec::new(),
        model_profile_id: ModelProfileId::new(model).expect("valid model id"),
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
        access_code: None,
    }
}

// ============================================================================
// 剧本 1：离线看图直出结案（零次调用 pair + 销毁 EphemeralAccessCode）
// ============================================================================

#[tokio::test]
async fn scenario_01_offline_vision_and_context_resolves_without_pairing() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "vision-private",
        true,
        ModelDataScope::PrivateCloud,
        Some(Arc::clone(&h.clock)),
    ));
    let ctx_id = ContextSourceId::new("ctx-runbook").expect("ctx id");
    let ctx = Arc::new(MockContextProvider::new(
        "ctx-runbook",
        "运维排障手册",
        ContextScope::Project,
        None,
        "常见报错码与排查手册",
        vec![
            (
                "err-502.md",
                "502 网关超时：请检查上游 8080 端口配置与连接池上限。",
            ),
            ("err-504.md", "504 代理超时：检查防火墙与超时阈值设置。"),
        ],
    ));

    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.engine.register_context_provider(
        ctx_id.clone(),
        ctx as Arc<dyn remoteops_autopilot_core::ContextProvider>,
    );

    // 剧本：分页检索(limit=1 校验 has_more/next_cursor) -> 分段读取(max_chars=12 校验 truncated) -> 离线结案 Resolved。
    model.push_tool_call(
        tool_call(
            "c1",
            TOOL_CONTEXT_SEARCH,
            json!({ "source_id": "ctx-runbook", "query": "超时", "limit": 1 }),
        ),
        10_000,
        50,
    );
    model.push_tool_call(
        tool_call(
            "c2",
            TOOL_CONTEXT_READ,
            json!({ "source_id": "ctx-runbook", "doc_ref": "err-502.md", "max_chars": 12 }),
        ),
        10_000,
        50,
    );
    model.push_tool_call(
        tool_call("c3", TOOL_FINISH_TICKET, json!({ "outcome": "resolved", "summary": "已依据截图报错 502 与手册定位并给出修复步骤" })),
        10_000,
        50,
    );

    let mut req = base_ticket_request("vision-private", PermissionLevel::ReadOnly);
    req.attachments = vec![AttachmentRef {
        id: "img-502".to_owned(),
        media_type: "image/png".to_owned(),
        byte_len: 48_000,
    }];
    req.selected_context_sources = vec![ctx_id.clone()];
    req.access_code = Some(h.make_ephemeral_code("482915307", 300, 3));

    let ticket = h.engine.create_ticket(req).await.expect("create ticket");
    let run = h
        .engine
        .run_until_paused(&ticket.ticket_id, 10)
        .await
        .expect("run until closed");

    assert!(matches!(
        run.final_outcome,
        StepOutcome::Closed {
            outcome: CloseOutcome::Resolved,
            ..
        }
    ));
    assert_eq!(
        h.remote.pair_call_count(),
        0,
        "离线结案严禁触发 RemoteExecutor::pair"
    );
    assert_eq!(
        h.engine.access_code_lifecycle(&ticket.ticket_id),
        Some(AccessCodeLifecycle::Disposed),
        "离线结案后必须立即销毁暂存凭据"
    );

    let cp = h
        .store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert_eq!(cp.context_refs.len(), 1);
    assert_eq!(cp.context_refs[0].source_id, ctx_id);
    assert!(
        cp.context_refs[0].cursor.is_some(),
        "分段读取截断应保留游标"
    );
    assert_eq!(cp.budget_spent.confirmed_cost_micros, 30_000);

    // 验证模型收到的是 AttachmentRef，且 Checkpoint JSON 不含图片 Base64 或控制码明文。
    let sent = model.recorded_requests();
    assert_eq!(sent[0].messages[0].attachments.len(), 1);
    assert_eq!(sent[0].messages[0].attachments[0].id, "img-502");
    let cp_json = serde_json::to_string(&cp).expect("serialize cp");
    assert!(!cp_json.contains("482915307"));
}

// ============================================================================
// 剧本 2：视觉预检拦截 + 公有云外发拦截 + 中途切模型恢复
// ============================================================================

fn register_scenario_02_models(
    h: &TestHarness,
) -> (
    Arc<MockModelProvider>,
    Arc<MockModelProvider>,
    Arc<MockModelProvider>,
) {
    let text_only = Arc::new(MockModelProvider::new(
        "text-local",
        false,
        ModelDataScope::Local,
        None,
    ));
    let public_cloud = Arc::new(MockModelProvider::new(
        "vision-public-cloud",
        true,
        ModelDataScope::PublicCloud,
        None,
    ));
    let private_vision = Arc::new(MockModelProvider::new(
        "vision-private",
        true,
        ModelDataScope::PrivateCloud,
        None,
    ));
    private_vision.push_tool_call(
        tool_call(
            "c1",
            TOOL_FINISH_TICKET,
            json!({ "outcome": "diagnosed", "summary": "切至私有视觉模型后已定位截图错误" }),
        ),
        15_000,
        0,
    );
    for m in [&text_only, &public_cloud, &private_vision] {
        h.engine
            .register_model(Arc::clone(m) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    }
    (text_only, public_cloud, private_vision)
}

#[tokio::test]
async fn scenario_02_vision_precheck_blocks_non_vision_and_switch_model_recovers() {
    let h = TestHarness::new();
    let (text_only, public_cloud, private_vision) = register_scenario_02_models(&h);

    let mut req = base_ticket_request("text-local", PermissionLevel::ReadOnly);
    req.global_rules.forbid_external_data_egress = true;
    req.attachments = vec![AttachmentRef {
        id: "img-err".to_owned(),
        media_type: "image/webp".to_owned(),
        byte_len: 12_345,
    }];
    let ticket = h.engine.create_ticket(req).await.expect("create");

    // 1. 无视觉模型不得被调用，转 Waiting(NeedInfo)。
    let step1 = h.engine.step(&ticket.ticket_id).await.expect("step 1");
    assert!(matches!(
        step1,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedInfo,
            ..
        }
    ));
    assert_eq!(text_only.generate_call_count(), 0);

    // 2. 切到公有云模型在 forbid_external_data_egress 下在 switch_model 前置校验即被拦截，零落盘、不改版本号。
    let rev_before = h
        .store
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists")
        .revision;
    let blocked_switch = h
        .engine
        .switch_model(
            &ticket.ticket_id,
            ModelProfileId::new("vision-public-cloud").expect("id"),
            Some(ReasoningEffort::High),
        )
        .await;
    assert!(matches!(
        blocked_switch,
        Err(EngineError::ExternalDataEgressBlocked { .. })
    ));
    assert_eq!(
        h.store
            .load_ticket(&ticket.ticket_id)
            .await
            .expect("load")
            .expect("exists")
            .revision,
        rev_before
    );
    assert_eq!(public_cloud.generate_call_count(), 0);

    // 3. 切到支持视觉的私有模型后恢复并成功结案。
    h.engine
        .switch_model(
            &ticket.ticket_id,
            ModelProfileId::new("vision-private").expect("id"),
            Some(ReasoningEffort::High),
        )
        .await
        .expect("switch to private vision");
    let done = h.engine.step(&ticket.ticket_id).await.expect("step vision");
    assert!(matches!(
        done,
        StepOutcome::Closed {
            outcome: CloseOutcome::Diagnosed,
            ..
        }
    ));
    assert_eq!(private_vision.generate_call_count(), 1);
    assert_eq!(
        private_vision.recorded_requests()[0].reasoning_effort,
        Some(ReasoningEffort::High)
    );
}

// ============================================================================
// 剧本 3：按需连机 + 瞬时网络抖动重试 + 凭据擦除 + 独立人工确认
// ============================================================================

async fn assert_closed_and_released(h: &TestHarness, ticket_id: &TicketId, expected_device: &str) {
    assert_eq!(
        h.remote.release_call_count(),
        1,
        "结案时必须自动释放活跃远端会话"
    );
    let ticket = h
        .store
        .load_ticket(ticket_id)
        .await
        .expect("load")
        .expect("exists");
    assert_eq!(ticket.remote_session.status, RemoteSessionStatus::None);
    let cp = h
        .store
        .load_checkpoint(ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert!(cp.session_id.is_none());
    assert!(cp.session_generation.is_none());
    assert_eq!(
        cp.target_device_id,
        Some(DeviceId::new(expected_device).expect("id"))
    );
}

#[tokio::test]
async fn scenario_03_on_demand_pairing_transport_retry_and_independent_human_confirmation() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "diag-model",
        true,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);

    h.remote.bind_code_to_device("A9K7M2P4Q", "dev-prod-01");
    h.remote.push_pair_result(Err(RemoteError::Transport(
        "relay transient EOF".to_owned(),
    )));
    model.push_tool_call(
        remote_call(
            "c1",
            "read_only",
            "check_service",
            &json!({ "service": "orders-api" }),
            "只读检查订单服务状态",
        ),
        10_000,
        0,
    );
    model.push_tool_call(
        tool_call(
            "c2",
            TOOL_FINISH_TICKET,
            json!({ "outcome": "diagnosed", "summary": "已只读核实 orders-api 进程退出原因" }),
        ),
        10_000,
        0,
    );

    let mut req = base_ticket_request("diag-model", PermissionLevel::ReadOnly);
    req.access_code = Some(h.make_ephemeral_code("A9K7M2P4Q", 300, 3));
    let ticket = h.engine.create_ticket(req).await.expect("create");
    let run = h
        .engine
        .run_until_paused(&ticket.ticket_id, 10)
        .await
        .expect("run");
    assert!(matches!(
        run.final_outcome,
        StepOutcome::Closed {
            outcome: CloseOutcome::Diagnosed,
            ..
        }
    ));
    assert_eq!(
        h.remote.pair_call_count(),
        2,
        "首次 Transport 失败后应自动重试配对"
    );
    assert_eq!(h.remote.execute_call_count(), 1);
    assert_eq!(
        h.engine.access_code_lifecycle(&ticket.ticket_id),
        Some(AccessCodeLifecycle::Consumed)
    );

    // AI 结案后人工确认仍保持 Pending，互不覆盖；同时活跃远端会话须自动释放并收敛至 None。
    assert_closed_and_released(&h, &ticket.ticket_id, "dev-prod-01").await;
    let after_close = h
        .store
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists");
    assert_eq!(
        after_close.status,
        TicketStatus::Closed(CloseOutcome::Diagnosed)
    );
    assert_eq!(
        after_close.human_confirmation,
        HumanResolutionConfirmation::Pending
    );

    // 人工独立确认已解决，保留 AI 原结案结论。
    let confirmed = h
        .engine
        .record_human_confirmation(
            &ticket.ticket_id,
            HumanResolutionConfirmation::ConfirmedResolved,
            Some("运维同学已验证诊断结论准确".to_owned()),
        )
        .await
        .expect("confirm");
    assert_eq!(
        confirmed.status,
        TicketStatus::Closed(CloseOutcome::Diagnosed)
    );
    assert_eq!(
        confirmed.human_confirmation,
        HumanResolutionConfirmation::ConfirmedResolved
    );
}

// ============================================================================
// 剧本 4：多背景候选识别锁只读 -> NeedContextSelection -> 确认归属解锁
// ============================================================================

#[tokio::test]
async fn scenario_04_candidate_identification_locks_readonly_until_confirmed() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    let (ctx_a, ctx_b) = register_candidate_projects(&h);

    // 候选模式：读摘要放行 -> 后台写被只读锁阻断 -> 请求确认归属 -> 确认后写操作解锁。
    model.push_tool_call(
        tool_call(
            "c1",
            TOOL_CONTEXT_BOOTSTRAP,
            json!({ "source_id": "proj-a" }),
        ),
        5_000,
        0,
    );
    model.push_tool_call(
        remote_call(
            "c2",
            "write_background",
            "restart_service",
            &json!({ "service": "api" }),
            "候选模式下尝试写操作",
        ),
        5_000,
        0,
    );
    model.push_tool_call(
        tool_call(
            "c3",
            TOOL_REQUEST_CONTEXT_SELECTION,
            json!({ "candidate_source_ids": ["proj-a", "proj-b"], "prompt": "请确认工单归属项目 A 还是项目 B" }),
        ),
        5_000,
        0,
    );
    model.push_tool_call(
        remote_call(
            "c4",
            "write_background",
            "restart_service",
            &json!({ "service": "api" }),
            "归属确认后重启服务",
        ),
        5_000,
        0,
    );

    let mut req = base_ticket_request("m1", PermissionLevel::FullAccess);
    req.candidate_identification_mode = true;
    req.candidate_context_sources = vec![ctx_a.clone(), ctx_b];
    req.access_code = Some(h.make_ephemeral_code("111222333", 300, 3));
    let ticket = h.engine.create_ticket(req).await.expect("create");

    let paused = h
        .engine
        .run_until_paused(&ticket.ticket_id, 10)
        .await
        .expect("run");
    assert!(matches!(
        paused.final_outcome,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedContextSelection,
            ..
        }
    ));
    assert_eq!(
        h.remote.execute_call_count(),
        0,
        "候选模式只读锁必须阻断写操作"
    );
    assert_eq!(
        h.remote.pair_call_count(),
        0,
        "被策略拒绝的写操作不应浪费配对"
    );

    h.engine
        .confirm_context_selection(&ticket.ticket_id, vec![ctx_a], Vec::new())
        .await
        .expect("confirm context");
    let after = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("step after confirm");
    assert!(matches!(after, StepOutcome::Progressed { .. }));
    assert_eq!(
        h.remote.execute_call_count(),
        1,
        "确认归属后写操作已解锁执行"
    );
}

// ============================================================================
// 剧本 5：长短等待释放与换码续跑防连错机
// ============================================================================

async fn setup_scenario_05(h: &TestHarness) -> TicketId {
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.remote.bind_code_to_device("CODE-DEV1-A", "dev-01");
    h.remote.bind_code_to_device("CODE-DEV2-WRONG", "dev-02");
    h.remote.bind_code_to_device("CODE-DEV1-B", "dev-01");

    model.push_tool_call(
        remote_call("c1", "read_only", "check_service", &json!({}), "首次检查"),
        5_000,
        0,
    );
    model.push_tool_call(
        tool_call(
            "c2",
            TOOL_REQUEST_USER_INFO,
            json!({ "prompt": "请确认是否继续排查" }),
        ),
        5_000,
        0,
    );
    model.push_tool_call(
        remote_call(
            "c3",
            "read_only",
            "check_service",
            &json!({ "phase": 2 }),
            "续跑检查",
        ),
        5_000,
        0,
    );

    let mut req = base_ticket_request("m1", PermissionLevel::ReadOnly);
    req.access_code = Some(h.make_ephemeral_code("CODE-DEV1-A", 300, 2));
    h.engine.create_ticket(req).await.expect("create").ticket_id
}

#[tokio::test]
async fn scenario_05_short_long_wait_release_and_target_mismatch_guard_on_resume() {
    let h = TestHarness::new();
    let ticket_id = setup_scenario_05(&h).await;

    let wait = h
        .engine
        .run_until_paused(&ticket_id, 5)
        .await
        .expect("wait");
    assert!(matches!(
        wait.final_outcome,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedInfo,
            ..
        }
    ));

    // 短等待（30s < 90s）：保持会话 Active 保活，不释放；长等待（累计 95s >= 90s）：主动释放并保留 target_device_id。
    h.clock.advance_secs(30);
    let short_res = h
        .engine
        .evaluate_wait_timeout(&ticket_id, DEFAULT_SHORT_WAIT_THRESHOLD_MS)
        .await
        .expect("short");
    assert!(matches!(short_res, WaitTimeoutOutcome::KeptAlive { .. }));
    assert_eq!(h.remote.release_call_count(), 0);

    h.clock.advance_secs(65);
    let long_res = h
        .engine
        .evaluate_wait_timeout(&ticket_id, DEFAULT_SHORT_WAIT_THRESHOLD_MS)
        .await
        .expect("long");
    assert!(matches!(
        long_res,
        WaitTimeoutOutcome::Released {
            release_outcome: ReleaseOutcome::Confirmed,
            ..
        }
    ));
    assert_eq!(h.remote.release_call_count(), 1);
    let cp = h
        .store
        .load_checkpoint(&ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert_eq!(
        cp.target_device_id,
        Some(DeviceId::new("dev-01").expect("id"))
    );
    assert!(cp.session_id.is_none());

    // 误给 dev-02 控制码：必须因 TargetMismatch 拦截并转 Waiting(NeedAccessCode)。
    h.engine
        .submit_user_reply(&ticket_id, "继续检查", Vec::new())
        .await
        .expect("reply");
    h.engine
        .submit_access_code(&ticket_id, h.make_ephemeral_code("CODE-DEV2-WRONG", 300, 2))
        .await
        .expect("wrong");
    let mismatch = h.engine.step(&ticket_id).await.expect("step mismatch");
    assert!(matches!(
        mismatch,
        StepOutcome::Waiting { reason: WaitingReason::NeedAccessCode, ref detail, .. } if detail.contains("remote_target_mismatch")
    ));

    // 换对 dev-01 新码后无缝续跑滞留的检查动作。
    h.engine
        .submit_access_code(&ticket_id, h.make_ephemeral_code("CODE-DEV1-B", 300, 2))
        .await
        .expect("right");
    let resumed = h.engine.step(&ticket_id).await.expect("resume");
    assert!(matches!(resumed, StepOutcome::Progressed { .. }));
    assert_eq!(h.remote.execute_call_count(), 2);
}

// ============================================================================
// 剧本 6：两阶段审批执行与 5 类非法审批拦截
// ============================================================================

fn build_approval(
    id: &str,
    act: &ActionRecord,
    sess_id: &SessionId,
    sess_gen: SessionGeneration,
    fp: &ActionFingerprint,
    now: chrono::DateTime<chrono::Utc>,
) -> ApprovalRecord {
    ApprovalRecord {
        approval_id: ApprovalId::new(id).expect("id"),
        action_id: act.action_id.clone(),
        idempotency_key: act.idempotency_key.clone(),
        session_id: sess_id.clone(),
        session_generation: sess_gen,
        action_fingerprint: fp.clone(),
        source: ApprovalSource::DesktopHuman,
        approver_id: Some("alice".to_owned()),
        external_ref: None,
        issued_at: now - Duration::seconds(5),
        expires_at: now + Duration::seconds(120),
        consumed_at: None,
    }
}

async fn assert_five_invalid_approvals_rejected(
    h: &TestHarness,
    ticket_id: &TicketId,
    act: &ActionRecord,
    sess_id: &SessionId,
    sess_gen: SessionGeneration,
    valid_fp: &ActionFingerprint,
) {
    let now = h.clock.now();
    // ① 过期审批
    let mut expired = build_approval("appr-expired", act, sess_id, sess_gen, valid_fp, now);
    expired.expires_at = now;
    assert!(matches!(
        h.engine.submit_approval(ticket_id, expired).await,
        Err(EngineError::InvalidApproval(
            ApprovalValidationError::Expired { .. }
        ))
    ));
    // ② 已消费重复审批
    let mut replayed = build_approval("appr-replayed", act, sess_id, sess_gen, valid_fp, now);
    replayed.consumed_at = Some(now - Duration::seconds(1));
    assert!(matches!(
        h.engine.submit_approval(ticket_id, replayed).await,
        Err(EngineError::InvalidApproval(
            ApprovalValidationError::AlreadyConsumed { .. }
        ))
    ));
    // ③ 跨 session_id
    let mut wrong_sess = build_approval("appr-wrong-sess", act, sess_id, sess_gen, valid_fp, now);
    wrong_sess.session_id = SessionId::new("sess-other").expect("id");
    assert!(matches!(
        h.engine.submit_approval(ticket_id, wrong_sess).await,
        Err(EngineError::InvalidApproval(
            ApprovalValidationError::SessionMismatch { .. }
        ))
    ));
    // ④ 跨 session_generation
    let mut wrong_gen = build_approval("appr-wrong-gen", act, sess_id, sess_gen, valid_fp, now);
    wrong_gen.session_generation = SessionGeneration::new(99);
    assert!(matches!(
        h.engine.submit_approval(ticket_id, wrong_gen).await,
        Err(EngineError::InvalidApproval(
            ApprovalValidationError::SessionGenerationMismatch { .. }
        ))
    ));
    // ⑤ 篡改动作指纹
    let mut tampered = build_approval("appr-tampered", act, sess_id, sess_gen, valid_fp, now);
    tampered.action_fingerprint = ActionFingerprint::compute(
        ActionKind::WriteBackground,
        "restart_service",
        r#"{"service":"drop-db"}"#,
    );
    assert!(matches!(
        h.engine.submit_approval(ticket_id, tampered).await,
        Err(EngineError::InvalidApproval(
            ApprovalValidationError::FingerprintMismatch { .. }
        ))
    ));
}

#[tokio::test]
async fn scenario_06_two_phase_approval_commit_and_five_invalid_approval_rejections() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.remote.bind_code_to_device("CODE-APPROVE", "dev-01");

    let args = json!({ "service": "billing" });
    model.push_tool_call(
        tool_call(
            "c1",
            TOOL_REMOTE_ACTION,
            json!({
                "kind": "write_background",
                "tool_name": "restart_service",
                "arguments": args,
                "summary": "重启计费服务"
            }),
        ),
        5_000,
        0,
    );

    let mut req = base_ticket_request("m1", PermissionLevel::ExternalApproval);
    req.access_code = Some(h.make_ephemeral_code("CODE-APPROVE", 300, 2));
    let ticket = h.engine.create_ticket(req).await.expect("create");

    let wait = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("need approval");
    assert!(matches!(
        wait,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedApproval,
            ..
        }
    ));

    let pending = h.store.snapshot_actions(&ticket.ticket_id);
    let act = &pending[0];
    let sess_id = act.session_id.clone().expect("sess");
    let sess_gen = act.session_generation.expect("gen");
    let valid_fp =
        compute_action_fingerprint(ActionKind::WriteBackground, "restart_service", &args);
    assert_eq!(act.fingerprint, valid_fp);

    assert_five_invalid_approvals_rejected(
        &h,
        &ticket.ticket_id,
        act,
        &sess_id,
        sess_gen,
        &valid_fp,
    )
    .await;
    assert_eq!(h.remote.execute_call_count(), 0);

    // 验证两阶段落盘顺序：在进入 RemoteExecutor::execute 瞬间，存储中 Action 已为 Executing 且 Approval 已 consumed！
    let phase1_verified = Arc::new(AtomicBool::new(false));
    let store_ref = Arc::clone(&h.store);
    let tid_ref = ticket.ticket_id.clone();
    let verified_flag = Arc::clone(&phase1_verified);
    let appr_id = ApprovalId::new("appr-ok").expect("id");
    let appr_id_ref = appr_id.clone();
    h.remote.set_before_execute_hook(Arc::new(move |ctx, _req| {
        let actions = store_ref.snapshot_actions(&tid_ref);
        let target = actions
            .iter()
            .find(|a| a.action_id == ctx.action_id)
            .expect("action persisted");
        let appr = store_ref
            .snapshot_approval(&appr_id_ref)
            .expect("approval persisted");
        assert_eq!(
            target.status,
            ActionStatus::Executing,
            "阶段 1 必须先落盘 Executing"
        );
        assert!(appr.consumed_at.is_some(), "阶段 1 必须在同事务消费审批");
        verified_flag.store(true, Ordering::SeqCst);
    }));

    let valid_appr = build_approval("appr-ok", act, &sess_id, sess_gen, &valid_fp, h.clock.now());
    h.engine
        .submit_approval(&ticket.ticket_id, valid_appr)
        .await
        .expect("submit valid approval");
    let exec_step = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("execute approved");
    assert!(matches!(exec_step, StepOutcome::Progressed { .. }));
    assert!(phase1_verified.load(Ordering::SeqCst));
    assert_eq!(h.remote.execute_call_count(), 1);
}

// ============================================================================
// 剧本 7：Unknown 写中断 + 崩溃遗留 Executing 恢复 + 只读核对解锁
// ============================================================================

async fn setup_scenario_07(h: &TestHarness) -> TicketId {
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.remote.bind_code_to_device("CODE-7", "dev-07");
    h.remote
        .push_execute_result(Err(RemoteError::TimeoutOutcomeUnknown {
            reason: "rpc ack timeout".to_owned(),
        }));
    model.push_tool_call(
        remote_call(
            "w1",
            "write_background",
            "restart_service",
            &json!({ "n": 1 }),
            "写操作 1",
        ),
        5_000,
        0,
    );
    model.push_tool_call(
        remote_call(
            "w2",
            "write_background",
            "restart_service",
            &json!({ "n": 2 }),
            "未核对前的写操作 2",
        ),
        5_000,
        0,
    );
    model.push_tool_call(
        remote_call(
            "r1",
            "read_only",
            "check_service",
            &json!({}),
            "只读核对服务状态",
        ),
        5_000,
        0,
    );
    model.push_tool_call(
        remote_call(
            "w3",
            "write_background",
            "restart_service",
            &json!({ "n": 3 }),
            "核对后的写操作 3",
        ),
        5_000,
        0,
    );

    let mut req = base_ticket_request("m1", PermissionLevel::FullAccess);
    req.access_code = Some(h.make_ephemeral_code("CODE-7", 300, 2));
    h.engine.create_ticket(req).await.expect("create").ticket_id
}

#[tokio::test]
async fn scenario_07_unknown_timeout_crash_recovery_and_readonly_reconciliation_unlock() {
    let h = TestHarness::new();
    let ticket_id = setup_scenario_07(&h).await;

    // A. TimeoutOutcomeUnknown -> Unknown 阻断新写 -> ReadOnly 核对 + 收敛 -> 解锁写。
    let _ = h.engine.step(&ticket_id).await.expect("w1 timeout");
    let cp1 = h
        .store
        .load_checkpoint(&ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert!(cp1.has_unreconciled_unknown_write());
    let unknown_id = cp1.pending_actions[0].action_id.clone();

    let _ = h.engine.step(&ticket_id).await.expect("w2 blocked");
    assert_eq!(h.remote.execute_call_count(), 1);

    let _ = h.engine.step(&ticket_id).await.expect("r1 readonly");
    assert_eq!(h.remote.execute_call_count(), 2);
    let read_action_id = h
        .store
        .snapshot_actions(&ticket_id)
        .into_iter()
        .find(|a| a.kind == ActionKind::ReadOnly && a.status == ActionStatus::Succeeded)
        .expect("read action")
        .action_id;

    h.engine
        .reconcile_unknown_action(
            &ticket_id,
            &unknown_id,
            &read_action_id,
            ActionStatus::Succeeded,
            "只读核对确认服务已完成重启",
        )
        .await
        .expect("reconcile");
    let _ = h.engine.step(&ticket_id).await.expect("w3 unblocked");
    assert_eq!(h.remote.execute_call_count(), 3);

    // B. 崩溃恢复：阶段 1 遗留 Executing 写动作，重建引擎首次 step 收敛为 Unknown，绝不重放。
    let crashed = make_crashed_write("act-crashed-write", h.clock.now());
    h.store
        .inject_crashed_executing_action(&ticket_id, &crashed);
    let fresh_engine = AutopilotEngine::new(
        Arc::clone(&h.store) as Arc<dyn TicketStore>,
        Arc::clone(&h.remote) as Arc<dyn remoteops_autopilot_core::RemoteExecutor>,
        Arc::clone(&h.clock) as Arc<dyn Clock>,
        None,
    );
    let recovered = fresh_engine.step(&ticket_id).await.expect("recover");
    assert!(matches!(
        recovered,
        StepOutcome::RecoveredUnknownActions { ref action_ids, .. }
            if action_ids.len() == 1 && action_ids[0].as_str() == "act-crashed-write"
    ));
    assert_eq!(
        h.remote.execute_call_count(),
        3,
        "崩溃恢复绝不可自动重放遗留写动作"
    );
}

// ============================================================================
// 剧本 8：被顶号 SessionReplaced 与 GenerationMismatch 安全收敛
// ============================================================================

#[tokio::test]
async fn scenario_08_session_replaced_and_generation_mismatch_converge_to_need_access_code() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.remote.bind_code_to_device("CODE-8A", "dev-08");
    h.remote.bind_code_to_device("CODE-8B", "dev-08");

    // 1. 只读动作遇 SessionReplaced -> 会话归 None，动作 Failed，工单转 NeedAccessCode。
    h.remote
        .push_execute_result(Err(RemoteError::SessionReplaced));
    model.push_tool_call(
        tool_call("c1", TOOL_REMOTE_ACTION, json!({ "kind": "read_only", "tool_name": "check_service", "arguments": {}, "summary": "读操作遇顶号" })),
        5_000,
        0,
    );
    // 2. 换新码后，写动作遇 GenerationMismatch -> 会话归 None，写动作标 Unknown 保留在 pending_actions，工单转 NeedAccessCode。
    h.remote
        .push_execute_result(Err(RemoteError::GenerationMismatch {
            expected: SessionGeneration::new(9),
            actual: SessionGeneration::new(2),
        }));
    model.push_tool_call(
        tool_call("c2", TOOL_REMOTE_ACTION, json!({ "kind": "write_background", "tool_name": "restart_service", "arguments": {}, "summary": "写操作遇代际错位" })),
        5_000,
        0,
    );

    let mut req = base_ticket_request("m1", PermissionLevel::FullAccess);
    req.access_code = Some(h.make_ephemeral_code("CODE-8A", 300, 2));
    let ticket = h.engine.create_ticket(req).await.expect("create");

    let s1 = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("session replaced");
    assert!(matches!(
        s1,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedAccessCode,
            ..
        }
    ));
    let t1 = h
        .store
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("t1")
        .expect("exists");
    assert_eq!(t1.remote_session.status, RemoteSessionStatus::None);

    // 补新码后继续执行写操作遇 GenerationMismatch。
    h.engine
        .submit_access_code(&ticket.ticket_id, h.make_ephemeral_code("CODE-8B", 300, 2))
        .await
        .expect("new code");
    let s2 = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("gen mismatch");
    assert!(matches!(
        s2,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedAccessCode,
            ..
        }
    ));
    let cp2 = h
        .store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp2")
        .expect("exists");
    assert!(
        cp2.has_unreconciled_unknown_write(),
        "写操作遇代际错位须保守标记 Unknown"
    );
    assert!(cp2.session_id.is_none());
}

// ============================================================================
// 剧本 9：人机并行保护（GUI 让权不阻断只读 + 外部状态漂移中止过期后台写）
// ============================================================================

#[tokio::test]
async fn scenario_09_human_ai_parallel_gui_yield_and_external_state_drift_abort() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.remote.bind_code_to_device("CODE-9", "dev-09");

    model.push_tool_call(
        tool_call("r1", TOOL_REMOTE_ACTION, json!({ "kind": "read_only", "tool_name": "check_service", "arguments": {}, "summary": "人工操作期间后台只读" })),
        5_000,
        0,
    );
    model.push_tool_call(
        tool_call("g1", TOOL_REMOTE_ACTION, json!({ "kind": "gui_input", "tool_name": "click_button", "arguments": { "x": 100, "y": 200 }, "summary": "点击确认按钮" })),
        5_000,
        0,
    );
    model.push_tool_call(
        tool_call("w1", TOOL_REMOTE_ACTION, json!({ "kind": "write_background", "tool_name": "write_config", "arguments": { "k": "v" }, "summary": "覆盖配置文件" })),
        5_000,
        0,
    );

    let mut req = base_ticket_request("m1", PermissionLevel::FullAccess);
    req.access_code = Some(h.make_ephemeral_code("CODE-9", 300, 2));
    let ticket = h.engine.create_ticket(req).await.expect("create");

    // 1. gui_human_active == true：后台只读正常放行，GUI 输入主动让权暂停且不调用 execute。
    h.remote.set_interaction_state(RemoteInteractionState {
        gui_human_active: true,
        external_state_drift: None,
    });
    let s1 = h.engine.step(&ticket.ticket_id).await.expect("readonly ok");
    assert!(matches!(s1, StepOutcome::Progressed { .. }));
    assert_eq!(h.remote.execute_call_count(), 1);

    let s2 = h.engine.step(&ticket.ticket_id).await.expect("gui yield");
    assert!(matches!(
        s2,
        StepOutcome::Waiting {
            reason: WaitingReason::HumanTakeover,
            ..
        }
    ));
    assert_eq!(
        h.remote.execute_call_count(),
        1,
        "GUI 让权绝不得调用 execute"
    );

    // 2. 人工交回控制权，但外部状态已漂移：后台写被中止并回传漂移事实，不调用 execute。
    h.engine
        .resume_from_human_takeover(&ticket.ticket_id, Some("人工已微调配置".to_owned()))
        .await
        .expect("resume");
    h.remote.set_interaction_state(RemoteInteractionState {
        gui_human_active: false,
        external_state_drift: Some("nginx.conf mtime changed".to_owned()),
    });

    let s3 = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("write aborted on drift");
    assert!(matches!(
        s3,
        StepOutcome::Progressed { ref summary, .. } if summary.contains("nginx.conf mtime changed")
    ));
    assert_eq!(
        h.remote.execute_call_count(),
        1,
        "检测到状态漂移绝不可盲目覆盖写操作"
    );
}

// ============================================================================
// 剧本 10：四道熔断阀全覆盖（软上限续杯 + UncertainBilling 硬上限 + 连续 3 次同错）
// ============================================================================

fn setup_scenario_10_model(h: &TestHarness) {
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        Some(Arc::clone(&h.clock)),
    ));
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.engine.register_context_provider(
        ContextSourceId::new("ctx-1").expect("id"),
        Arc::new(MockContextProvider::new(
            "ctx-1",
            "手册",
            ContextScope::Project,
            None,
            "摘要",
            vec![("a.md", "内容")],
        )),
    );

    let boot = |id| tool_call(id, TOOL_CONTEXT_BOOTSTRAP, json!({ "source_id": "ctx-1" }));
    model.push_tool_call(boot("c1"), 20_000, 100);
    model.push_tool_call(boot("c2"), 20_000, 6_000);
    for _ in 0..3 {
        model.push_outcome(Err(ModelError::Unavailable("503".to_owned())), 10);
    }
    model.push_outcome(
        Ok(ModelCallOutcome::UncertainBilling {
            estimated_cost: CostEstimate {
                estimated_input_tokens: 1000,
                estimated_output_tokens: 500,
                estimated_cost_micros: 60_000,
            },
            reason: "stream EOF after send".to_owned(),
        }),
        10,
    );
}

#[tokio::test]
async fn scenario_10_four_circuit_breakers_soft_topup_uncertain_hard_cap_and_error_streak() {
    let h = TestHarness::new();
    setup_scenario_10_model(&h);

    let mut req = base_ticket_request("m1", PermissionLevel::ReadOnly);
    req.selected_context_sources = vec![ContextSourceId::new("ctx-1").expect("id")];
    req.circuit_breaker_limits = CircuitBreakerLimits::new(1, 5_000, 100_000);
    let ticket = h.engine.create_ticket(req).await.expect("create");

    // ① 步数软上限 -> BudgetTopUp -> 续杯；② 耗时软上限 -> BudgetTopUp -> 续杯。
    let s1 = h.engine.step(&ticket.ticket_id).await.expect("step soft");
    assert!(matches!(
        s1,
        StepOutcome::Waiting {
            reason: WaitingReason::BudgetTopUp,
            ..
        }
    ));
    h.engine
        .approve_round_top_up(&ticket.ticket_id)
        .await
        .expect("topup 1");

    let s2 = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("duration soft");
    assert!(matches!(
        s2,
        StepOutcome::Waiting {
            reason: WaitingReason::BudgetTopUp,
            ..
        }
    ));
    h.engine
        .approve_round_top_up(&ticket.ticket_id)
        .await
        .expect("topup 2");

    // ③ 连续 3 次同错 -> Waiting(NeedInfo)。
    let mut err_req = base_ticket_request("m1", PermissionLevel::ReadOnly);
    err_req.circuit_breaker_limits = CircuitBreakerLimits::new(10, 60_000, 100_000);
    let err_ticket = h.engine.create_ticket(err_req).await.expect("create err");
    let streak = h
        .engine
        .run_until_paused(&err_ticket.ticket_id, 10)
        .await
        .expect("3 errors");
    assert!(matches!(
        streak.final_outcome,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedInfo,
            ..
        }
    ));

    // ④ UncertainBilling 触达总费用硬上限 -> Closed(Aborted) 且拒绝续杯。
    let hard = h.engine.step(&ticket.ticket_id).await.expect("hard cap");
    assert!(matches!(
        hard,
        StepOutcome::Closed {
            outcome: CloseOutcome::Aborted,
            ..
        }
    ));
    assert!(matches!(
        h.engine.approve_round_top_up(&ticket.ticket_id).await,
        Err(EngineError::HardCostCapExceeded(_))
    ));
}

// ============================================================================
// 剧本 11：急停双分支（Confirmed vs Uncertain）
// ============================================================================

#[tokio::test]
async fn scenario_11_emergency_stop_confirmed_and_uncertain_branches() {
    // 分支 A：Confirmed -> 会话归 None，工单 Aborted。
    let h1 = TestHarness::new();
    let m1 = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    m1.push_tool_call(
        tool_call("c1", TOOL_REMOTE_ACTION, json!({ "kind": "read_only", "tool_name": "check_service", "arguments": {}, "summary": "建立会话" })),
        5_000,
        0,
    );
    h1.engine
        .register_model(m1 as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h1.remote.bind_code_to_device("CODE-STOP-1", "dev-11a");

    let mut req1 = base_ticket_request("m1", PermissionLevel::ReadOnly);
    req1.access_code = Some(h1.make_ephemeral_code("CODE-STOP-1", 300, 2));
    let t1 = h1.engine.create_ticket(req1).await.expect("create 1");
    let _ = h1
        .engine
        .step(&t1.ticket_id)
        .await
        .expect("establish session 1");

    let stop1 = h1
        .engine
        .emergency_stop(&t1.ticket_id, "人工紧急叫停")
        .await
        .expect("stop confirmed");
    assert_eq!(
        stop1.ticket.status,
        TicketStatus::Closed(CloseOutcome::Aborted)
    );
    assert_eq!(
        stop1.ticket.remote_session.status,
        RemoteSessionStatus::None
    );
    assert!(matches!(
        stop1.stop_confirmation,
        Some(ControlConfirmation::Confirmed { .. })
    ));
    assert!(matches!(
        stop1.release_confirmation,
        Some(ControlConfirmation::Confirmed { .. })
    ));

    // 分支 B：Uncertain -> 工单仍结案 Aborted，会话保留 Uncertain 供外层重试释放。
    let h2 = TestHarness::new();
    let m2 = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    m2.push_tool_call(
        tool_call("c1", TOOL_REMOTE_ACTION, json!({ "kind": "read_only", "tool_name": "check_service", "arguments": {}, "summary": "建立会话" })),
        5_000,
        0,
    );
    h2.engine
        .register_model(m2 as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h2.remote.bind_code_to_device("CODE-STOP-2", "dev-11b");
    h2.remote.set_stop_and_release_confirmations(
        ControlConfirmation::Confirmed {
            confirmed_at: h2.clock.now(),
            detail: Some("stop sent".to_owned()),
        },
        ControlConfirmation::Uncertain {
            reason: "release ack lost".to_owned(),
        },
    );

    let mut req2 = base_ticket_request("m1", PermissionLevel::ReadOnly);
    req2.access_code = Some(h2.make_ephemeral_code("CODE-STOP-2", 300, 2));
    let t2 = h2.engine.create_ticket(req2).await.expect("create 2");
    let _ = h2
        .engine
        .step(&t2.ticket_id)
        .await
        .expect("establish session 2");

    let stop2 = h2
        .engine
        .emergency_stop(&t2.ticket_id, "弱网环境急停")
        .await
        .expect("stop uncertain");
    assert_eq!(
        stop2.ticket.status,
        TicketStatus::Closed(CloseOutcome::Aborted)
    );
    assert_eq!(
        stop2.ticket.remote_session.status,
        RemoteSessionStatus::Uncertain
    );
    assert!(stop2.ticket.remote_session.session_id.is_some());
    assert!(matches!(
        stop2.release_confirmation,
        Some(ControlConfirmation::Uncertain { .. })
    ));
}

// ============================================================================
// 剧本 12：乐观锁冲突 + lookup_commit 幂等恢复 + Notifier 故障隔离
// ============================================================================

#[tokio::test]
async fn scenario_12_optimistic_lock_conflict_idempotent_lookup_and_notifier_isolation() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    model.push_tool_call(
        tool_call(
            "c1",
            TOOL_REQUEST_USER_INFO,
            json!({ "prompt": "测试通知失败隔离" }),
        ),
        5_000,
        0,
    );
    model.push_tool_call(
        tool_call(
            "c2",
            TOOL_FINISH_TICKET,
            json!({ "outcome": "resolved", "summary": "幂等恢复后顺利结案" }),
        ),
        5_000,
        0,
    );
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);

    // 1. Notifier 故意报错，核心状态仍成功落盘且 step 返回 Ok（附带非致命 notification_error）。
    h.notifier.set_fail_delivery(true);
    let ticket = h
        .engine
        .create_ticket(base_ticket_request("m1", PermissionLevel::ReadOnly))
        .await
        .expect("create");

    let wait = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("notifier failure must not fail step");
    assert!(matches!(
        wait,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedInfo,
            notification_error: Some(NotificationError::DeliveryFailed(_)),
            ..
        }
    ));
    let persisted = h
        .store
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists");
    assert_eq!(
        persisted.status,
        TicketStatus::Waiting(WaitingReason::NeedInfo)
    );

    // 2. 存储已落盘但响应丢失：引擎调用 lookup_commit 安全恢复原始 CommitStepResult，不重复写事件。
    h.store.inject_lost_response_on_next_commit();
    let replied = h
        .engine
        .submit_user_reply(&ticket.ticket_id, "补充信息", Vec::new())
        .await
        .expect("lookup_commit should recover lost commit response");
    assert_eq!(replied.status, TicketStatus::Running);
    assert!(h.store.lookup_commit_call_count() >= 1);

    // 3. 真实并发乐观锁冲突：返回 StoreError::VersionConflict 且不破坏已提交状态。
    h.store
        .inject_concurrent_bump_on_next_commit(ticket.ticket_id.clone());
    let conflict = h
        .engine
        .request_human_takeover(&ticket.ticket_id, "并发冲突测试")
        .await;
    assert!(matches!(
        conflict,
        Err(EngineError::Store(StoreError::VersionConflict { .. }))
    ));

    // 冲突之后重新读取最新版本号继续执行，正常结案（Notifier 持续报错依然不影响）。
    let closed = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("finish after conflict");
    assert!(matches!(
        closed,
        StepOutcome::Closed {
            outcome: CloseOutcome::Resolved,
            notification_error: Some(NotificationError::DeliveryFailed(_)),
            ..
        }
    ));
}

// ============================================================================
// 补充剧本 13：配对遇 OwnerConflict / SlotOccupied + CancelledBeforeDispatch 零费用 + 预检硬上限不调模型
// ============================================================================

#[tokio::test]
async fn scenario_13_pair_conflicts_cancelled_before_dispatch_and_precheck_hard_cap() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);

    // 1. CancelledBeforeDispatch 零费用入账。
    model.push_outcome(
        Ok(ModelCallOutcome::CancelledBeforeDispatch {
            reason: "upstream queue cancelled".to_owned(),
        }),
        0,
    );
    // 2. 远端动作配对遇 OwnerConflict -> NeedAccessCode；再遇 SlotOccupied -> NeedAccessCode。
    model.push_tool_call(
        tool_call("c1", TOOL_REMOTE_ACTION, json!({ "kind": "read_only", "tool_name": "check_service", "arguments": {}, "summary": "检查" })),
        10_000,
        0,
    );
    h.remote
        .push_pair_result(Err(RemoteError::OwnerConflict("other operator".to_owned())));
    h.remote
        .push_pair_result(Err(RemoteError::SlotOccupied("ai slot full".to_owned())));

    let mut req = base_ticket_request("m1", PermissionLevel::ReadOnly);
    req.global_rules.denied_commands = BTreeSet::from(["rm -rf".to_owned()]);
    req.access_code = Some(h.make_ephemeral_code("CODE-13A", 300, 2));
    req.circuit_breaker_limits = CircuitBreakerLimits::new(10, 60_000, 50_000);
    let ticket = h.engine.create_ticket(req).await.expect("create");

    let cancelled = h.engine.step(&ticket.ticket_id).await.expect("cancelled");
    assert!(matches!(cancelled, StepOutcome::Progressed { .. }));
    let cp0 = h
        .store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert_eq!(
        cp0.budget_spent.total_committed_cost_micros(),
        0,
        "发车前取消必须零费用入账"
    );

    let owner_wait = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("owner conflict");
    assert!(matches!(
        owner_wait,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedAccessCode,
            ..
        }
    ));

    h.engine
        .submit_access_code(&ticket.ticket_id, h.make_ephemeral_code("CODE-13B", 300, 2))
        .await
        .expect("code B");
    let slot_wait = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("slot occupied");
    assert!(matches!(
        slot_wait,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedAccessCode,
            ..
        }
    ));

    // 3. 调用前 estimate_cost 将触达硬上限：直接硬停机，绝不调用 model.generate。
    let mut cap_req = base_ticket_request("m1", PermissionLevel::ReadOnly);
    cap_req.ticket_id = Some(TicketId::new("tkt-precheck-cap").expect("id"));
    cap_req.circuit_breaker_limits = CircuitBreakerLimits::new(10, 60_000, 25_000);
    model.set_estimated_cost(30_000);
    let calls_before = model.generate_call_count();
    let cap_ticket = h
        .engine
        .create_ticket(cap_req)
        .await
        .expect("create cap ticket");
    let cap_step = h
        .engine
        .step(&cap_ticket.ticket_id)
        .await
        .expect("precheck hard stop");
    assert!(matches!(
        cap_step,
        StepOutcome::Closed {
            outcome: CloseOutcome::Aborted,
            ..
        }
    ));
    assert_eq!(
        model.generate_call_count(),
        calls_before,
        "费用预估超硬上限时严禁发出 model.generate 请求"
    );
}

// ============================================================================
// 剧本 14：连机后触发费用硬上限时自动释放远端会话（Confirmed 与 Uncertain 双分支）
// ============================================================================

async fn run_connected_hard_cap_case(
    release_confirmation: ControlConfirmation,
) -> (TestHarness, TicketId) {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    model.set_estimated_cost(10_000);
    model.push_tool_call(
        remote_call(
            "c1",
            "read_only",
            "check_service",
            &json!({}),
            "连机检查触发费用硬上限",
        ),
        50_000,
        0,
    );
    h.engine
        .register_model(model as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.remote.bind_code_to_device("CODE-CAP", "dev-cap-01");
    h.remote.set_stop_and_release_confirmations(
        ControlConfirmation::Confirmed {
            confirmed_at: h.clock.now(),
            detail: None,
        },
        release_confirmation,
    );

    let mut req = base_ticket_request("m1", PermissionLevel::ReadOnly);
    req.access_code = Some(h.make_ephemeral_code("CODE-CAP", 300, 2));
    req.circuit_breaker_limits = CircuitBreakerLimits::new(10, 60_000, 50_000);
    let ticket = h.engine.create_ticket(req).await.expect("create");

    let step = h.engine.step(&ticket.ticket_id).await.expect("hard stop");
    assert!(matches!(
        step,
        StepOutcome::Closed {
            outcome: CloseOutcome::Aborted,
            ..
        }
    ));
    (h, ticket.ticket_id)
}

#[tokio::test]
async fn scenario_14_hard_cost_cap_releases_active_remote_session_confirmed_and_uncertain() {
    // 分支 A：释放确认成功 -> 会话收敛为 None，清理 session_id/generation 并保留 target_device_id。
    let (h1, tid1) = run_connected_hard_cap_case(ControlConfirmation::Confirmed {
        confirmed_at: ManualClock::fixed().now(),
        detail: Some("released on cap".to_owned()),
    })
    .await;
    assert_eq!(h1.remote.release_call_count(), 1);
    let t1 = h1
        .store
        .load_ticket(&tid1)
        .await
        .expect("t1")
        .expect("exists");
    let cp1 = h1
        .store
        .load_checkpoint(&tid1)
        .await
        .expect("cp1")
        .expect("exists");
    assert_eq!(t1.status, TicketStatus::Closed(CloseOutcome::Aborted));
    assert_eq!(t1.remote_session.status, RemoteSessionStatus::None);
    assert!(cp1.session_id.is_none());
    assert!(cp1.session_generation.is_none());
    assert_eq!(
        cp1.target_device_id,
        Some(DeviceId::new("dev-cap-01").expect("id"))
    );

    // 分支 B：释放结果 Uncertain -> 工单仍结案 Aborted，会话收敛为 Uncertain 供外层后续清理。
    let (h2, tid2) = run_connected_hard_cap_case(ControlConfirmation::Uncertain {
        reason: "release timeout".to_owned(),
    })
    .await;
    assert_eq!(h2.remote.release_call_count(), 1);
    let t2 = h2
        .store
        .load_ticket(&tid2)
        .await
        .expect("t2")
        .expect("exists");
    assert_eq!(t2.status, TicketStatus::Closed(CloseOutcome::Aborted));
    assert_eq!(t2.remote_session.status, RemoteSessionStatus::Uncertain);
    assert!(t2.remote_session.session_id.is_some());
}

// ============================================================================
// 剧本 15：背景隔离校验（不选背景与候选模式下均放行全局/白名单背景，拒绝未授权项目背景）
// ============================================================================

fn register_isolation_contexts(
    h: &TestHarness,
) -> (ContextSourceId, ContextSourceId, ContextSourceId) {
    let global_id = ContextSourceId::new("ctx-global").expect("id");
    let cand_id = ContextSourceId::new("ctx-cand").expect("id");
    let secret_id = ContextSourceId::new("ctx-secret-proj").expect("id");
    h.engine.register_context_provider(
        global_id.clone(),
        Arc::new(MockContextProvider::new(
            "ctx-global",
            "全局强制背景",
            ContextScope::Global,
            None,
            "全局规范",
            vec![("g.md", "全局文档")],
        )),
    );
    h.engine.register_context_provider(
        cand_id.clone(),
        Arc::new(MockContextProvider::new(
            "ctx-cand",
            "候选项目背景",
            ContextScope::Project,
            None,
            "候选摘要",
            vec![("c.md", "候选文档")],
        )),
    );
    h.engine.register_context_provider(
        secret_id.clone(),
        Arc::new(MockContextProvider::new(
            "ctx-secret-proj",
            "未授权项目背景",
            ContextScope::Project,
            None,
            "机密项目",
            vec![("s.md", "机密文档")],
        )),
    );
    (global_id, cand_id, secret_id)
}

#[tokio::test]
async fn scenario_15_context_isolation_blocks_unselected_project_contexts() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&model) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    let (global_id, cand_id, secret_id) = register_isolation_contexts(&h);

    // 场景 A：工单不选任何项目背景（selected_context_sources 为空），允许读全局背景，拒绝读未授权项目背景。
    model.push_tool_call(
        tool_call(
            "a1",
            TOOL_CONTEXT_BOOTSTRAP,
            json!({ "source_id": "ctx-global" }),
        ),
        1_000,
        0,
    );
    model.push_tool_call(
        tool_call(
            "a2",
            TOOL_CONTEXT_BOOTSTRAP,
            json!({ "source_id": "ctx-secret-proj" }),
        ),
        1_000,
        0,
    );
    let ticket_a = h
        .engine
        .create_ticket(base_ticket_request("m1", PermissionLevel::ReadOnly))
        .await
        .expect("create A");
    let _ = h.engine.step(&ticket_a.ticket_id).await.expect("global ok");
    let _ = h
        .engine
        .step(&ticket_a.ticket_id)
        .await
        .expect("secret denied");
    let cp_a = h
        .store
        .load_checkpoint(&ticket_a.ticket_id)
        .await
        .expect("cp A")
        .expect("exists");
    assert!(cp_a.context_refs.iter().any(|c| c.source_id == global_id));
    assert!(!cp_a.context_refs.iter().any(|c| c.source_id == secret_id));

    // 场景 B：候选识别模式下允许读全局与候选白名单背景，仍拒绝未在候选名单内的其他项目背景。
    model.push_tool_call(
        tool_call(
            "b1",
            TOOL_CONTEXT_BOOTSTRAP,
            json!({ "source_id": "ctx-global" }),
        ),
        1_000,
        0,
    );
    model.push_tool_call(
        tool_call(
            "b2",
            TOOL_CONTEXT_BOOTSTRAP,
            json!({ "source_id": "ctx-cand" }),
        ),
        1_000,
        0,
    );
    model.push_tool_call(
        tool_call(
            "b3",
            TOOL_CONTEXT_READ,
            json!({ "source_id": "ctx-secret-proj", "doc_ref": "s.md" }),
        ),
        1_000,
        0,
    );
    let mut req_b = base_ticket_request("m1", PermissionLevel::ReadOnly);
    req_b.candidate_identification_mode = true;
    req_b.candidate_context_sources = vec![cand_id.clone()];
    let ticket_b = h.engine.create_ticket(req_b).await.expect("create B");
    for _ in 0..3 {
        let _ = h.engine.step(&ticket_b.ticket_id).await.expect("step B");
    }
    let cp_b = h
        .store
        .load_checkpoint(&ticket_b.ticket_id)
        .await
        .expect("cp B")
        .expect("exists");
    assert!(cp_b.context_refs.iter().any(|c| c.source_id == global_id));
    assert!(cp_b.context_refs.iter().any(|c| c.source_id == cand_id));
    assert!(!cp_b.context_refs.iter().any(|c| c.source_id == secret_id));
}

// ============================================================================
// 剧本 16：存在未核对 Unknown 写操作时，已 Approved 动作执行前仍被拦截且不消费审批
// ============================================================================

#[tokio::test]
async fn scenario_16_approved_action_blocked_by_unreconciled_unknown_write_without_consuming_approval()
 {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    model.push_tool_call(
        remote_call(
            "w1",
            "write_background",
            "restart_service",
            &json!({ "service": "pay" }),
            "待审批写操作",
        ),
        5_000,
        0,
    );
    h.engine
        .register_model(model as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.remote.bind_code_to_device("CODE-16", "dev-16");

    let mut req = base_ticket_request("m1", PermissionLevel::ExternalApproval);
    req.access_code = Some(h.make_ephemeral_code("CODE-16", 300, 2));
    let ticket = h.engine.create_ticket(req).await.expect("create");

    // 1. 动作进入待审批态并提交合法一次性审批，此时审批尚未消费。
    let wait = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("need approval");
    assert!(matches!(
        wait,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedApproval,
            ..
        }
    ));
    let pending_act = h.store.snapshot_actions(&ticket.ticket_id)[0].clone();
    let sess_id = pending_act.session_id.clone().expect("sess");
    let sess_gen = pending_act.session_generation.expect("gen");
    let approval = build_approval(
        "appr-16",
        &pending_act,
        &sess_id,
        sess_gen,
        &pending_act.fingerprint,
        h.clock.now(),
    );
    let appr_id = approval.approval_id.clone();
    h.engine
        .submit_approval(&ticket.ticket_id, approval)
        .await
        .expect("submit approval");

    // 2. 在该已批准动作执行前，注入一条处于 Unknown 的未核对写动作。
    let mut unknown_write = make_crashed_write("act-unknown-prior", h.clock.now());
    unknown_write.status = ActionStatus::Unknown;
    h.store
        .inject_crashed_executing_action(&ticket.ticket_id, &unknown_write);

    // 3. 推进 step：策略复核命中 RequireReadonlyReconciliation，必须拦截执行且不得消费审批。
    let blocked = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("blocked by unknown");
    assert!(matches!(
        blocked,
        StepOutcome::Progressed { ref summary, .. } if summary.contains("未消费审批")
    ));
    assert_eq!(
        h.remote.execute_call_count(),
        0,
        "存在未核对 Unknown 写动作时绝不可执行已批准写操作"
    );
    let saved_appr = h
        .store
        .snapshot_approval(&appr_id)
        .expect("approval exists");
    assert!(
        saved_appr.consumed_at.is_none(),
        "被门禁拦截的已批准动作绝不可消费其审批记录"
    );
}

// ============================================================================
// 剧本 17：进程重启恢复（Running+Executing+Active / Waiting+Active / Pairing / Already None 幂等）
// ============================================================================

#[tokio::test]
async fn scenario_17_recover_after_restart_running_executing_and_active_session_uncertain() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(model as Arc<dyn remoteops_autopilot_core::ModelProvider>);

    let ticket = h
        .engine
        .create_ticket(base_ticket_request("m1", PermissionLevel::FullAccess))
        .await
        .expect("create");

    // 模拟崩溃前状态：Running + 遗留 Executing 写动作 + Active 远端会话。
    let mut crashed_write = make_crashed_write("act-restart-exec-1", h.clock.now());
    crashed_write.status = ActionStatus::Executing;
    h.store
        .inject_crashed_executing_action(&ticket.ticket_id, &crashed_write);

    let mut active_session = RemoteSessionRecord::disconnected();
    active_session.begin_pairing().expect("pairing");
    active_session
        .mark_active(
            SessionId::new("sess-lost-after-restart").expect("sess"),
            SessionGeneration::new(7),
            DeviceId::new("dev-pos-17").expect("dev"),
            RemoteChannelKind::NativeAi,
            h.clock.now(),
        )
        .expect("active");
    h.store
        .inject_remote_session(&ticket.ticket_id, active_session);

    // 模拟重启后远端执行器已丢失内存绑定，release 返回 SessionReplaced。
    h.remote.set_release_error(RemoteError::SessionReplaced);

    let outcome = h
        .engine
        .recover_after_restart(&ticket.ticket_id)
        .await
        .expect("recover_after_restart");

    assert_eq!(
        outcome.recovered_unknown_action_ids,
        vec![ActionId::new("act-restart-exec-1").expect("aid")]
    );
    assert!(outcome.remote_session_recovered);
    assert_eq!(
        outcome.remote_session_status,
        RemoteSessionStatus::Uncertain
    );

    let updated = h
        .store
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists");
    assert_eq!(updated.status, TicketStatus::Running);
    assert_eq!(
        updated.remote_session.status,
        RemoteSessionStatus::Uncertain
    );
    assert!(matches!(
        updated.remote_session.release_outcome,
        Some(ReleaseOutcome::Uncertain { ref reason })
            if reason.contains("worker_restart_lost_in_memory_binding")
    ));

    let cp = h
        .store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert!(cp.has_unreconciled_unknown_write());
    assert_eq!(
        cp.target_device_id.as_ref().map(DeviceId::as_str),
        Some("dev-pos-17"),
        "重启恢复必须保留 target_device_id 防后续换码续跑连错机器"
    );

    // 再次调用应完全幂等，不产生额外 revision 递增。
    let rev_before = updated.revision;
    let second = h
        .engine
        .recover_after_restart(&ticket.ticket_id)
        .await
        .expect("idempotent second call");
    assert_eq!(second.recovered_unknown_action_ids, Vec::<ActionId>::new());
    assert!(!second.remote_session_recovered);
    assert_eq!(second.revision, rev_before);
}

#[tokio::test]
async fn scenario_18_recover_after_restart_waiting_active_confirmed() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    model.push_tool_call(
        tool_call(
            "ask-18",
            TOOL_REQUEST_USER_INFO,
            json!({ "prompt": "等待补充截图" }),
        ),
        5_000,
        0,
    );
    h.engine
        .register_model(model as Arc<dyn remoteops_autopilot_core::ModelProvider>);

    // Waiting + Active：当远端 release 明确返回 Confirmed 时，才收敛为 None 并清空 session_id，保留 target_device_id。
    let t1 = h
        .engine
        .create_ticket(base_ticket_request("m1", PermissionLevel::ReadOnly))
        .await
        .expect("create t1");
    let step1 = h.engine.step(&t1.ticket_id).await.expect("step to waiting");
    assert!(matches!(
        step1,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedInfo,
            ..
        }
    ));

    let mut active_session = RemoteSessionRecord::disconnected();
    active_session.begin_pairing().expect("pairing");
    active_session
        .mark_active(
            SessionId::new("sess-confirmable").expect("sess"),
            SessionGeneration::new(3),
            DeviceId::new("dev-waiting-18").expect("dev"),
            RemoteChannelKind::NativeAi,
            h.clock.now(),
        )
        .expect("active");
    h.store.inject_remote_session(&t1.ticket_id, active_session);

    let r1 = h
        .engine
        .recover_after_restart(&t1.ticket_id)
        .await
        .expect("recover t1");
    assert_eq!(r1.recovered_unknown_action_ids, Vec::<ActionId>::new());
    assert!(r1.remote_session_recovered);
    assert_eq!(r1.remote_session_status, RemoteSessionStatus::None);

    let loaded_t1 = h
        .store
        .load_ticket(&t1.ticket_id)
        .await
        .expect("load t1")
        .expect("exists");
    assert_eq!(
        loaded_t1.status,
        TicketStatus::Waiting(WaitingReason::NeedInfo)
    );
    assert_eq!(loaded_t1.remote_session.status, RemoteSessionStatus::None);
    assert_eq!(
        loaded_t1.remote_session.release_outcome,
        Some(ReleaseOutcome::Confirmed)
    );
    let cp1 = h
        .store
        .load_checkpoint(&t1.ticket_id)
        .await
        .expect("cp1")
        .expect("exists");
    assert!(cp1.session_id.is_none());
    assert!(cp1.session_generation.is_none());
    assert_eq!(
        cp1.target_device_id.as_ref().map(DeviceId::as_str),
        Some("dev-waiting-18")
    );
}

#[tokio::test]
async fn scenario_19_recover_after_restart_pairing_reset_and_already_none_idempotent() {
    let h = TestHarness::new();
    let model = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(model as Arc<dyn remoteops_autopilot_core::ModelProvider>);

    // 1. 遗留 Pairing（尚未拿到 session_id）：安全重置回 None。
    let t2 = h
        .engine
        .create_ticket(base_ticket_request("m1", PermissionLevel::ReadOnly))
        .await
        .expect("create t2");
    let mut pairing_session = RemoteSessionRecord::disconnected();
    pairing_session.begin_pairing().expect("pairing");
    h.store
        .inject_remote_session(&t2.ticket_id, pairing_session);
    let r2 = h
        .engine
        .recover_after_restart(&t2.ticket_id)
        .await
        .expect("recover t2");
    assert!(r2.remote_session_recovered);
    assert_eq!(r2.remote_session_status, RemoteSessionStatus::None);

    // 2. Already None：完全幂等，零写入、零释放调用。
    let t3 = h
        .engine
        .create_ticket(base_ticket_request("m1", PermissionLevel::ReadOnly))
        .await
        .expect("create t3");
    let rev3 = t3.revision;
    let release_calls_before = h.remote.release_call_count();
    let r3 = h
        .engine
        .recover_after_restart(&t3.ticket_id)
        .await
        .expect("recover t3");
    assert_eq!(r3.recovered_unknown_action_ids, Vec::<ActionId>::new());
    assert!(!r3.remote_session_recovered);
    assert_eq!(r3.remote_session_status, RemoteSessionStatus::None);
    assert_eq!(r3.revision, rev3);
    assert_eq!(h.remote.release_call_count(), release_calls_before);
}

#[tokio::test]
async fn scenario_20_switch_model_prechecks_vision_effort_and_egress_with_zero_write_on_reject() {
    let h = TestHarness::new();
    let vision_private = Arc::new(MockModelProvider::new(
        "vision-private",
        true,
        ModelDataScope::PrivateCloud,
        None,
    ));
    let text_private = Arc::new(MockModelProvider::new(
        "text-private",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    let vision_public = Arc::new(MockModelProvider::new(
        "vision-public",
        true,
        ModelDataScope::PublicCloud,
        None,
    ));
    h.engine.register_model(
        Arc::clone(&vision_private) as Arc<dyn remoteops_autopilot_core::ModelProvider>
    );
    h.engine.register_model(
        Arc::clone(&text_private) as Arc<dyn remoteops_autopilot_core::ModelProvider>
    );
    h.engine.register_model(
        Arc::clone(&vision_public) as Arc<dyn remoteops_autopilot_core::ModelProvider>
    );

    let mut req = base_ticket_request("vision-private", PermissionLevel::ReadOnly);
    req.global_rules.forbid_external_data_egress = true;
    req.attachments = vec![AttachmentRef {
        id: "img-guard".to_owned(),
        media_type: "image/png".to_owned(),
        byte_len: 1024,
    }];
    let ticket = h.engine.create_ticket(req).await.expect("create");
    let initial_rev = ticket.revision;
    let initial_events = h.store.snapshot_events(&ticket.ticket_id).len();

    // 1. 含截图工单切换至无视觉模型 -> UnsupportedCapability 且零落盘。
    assert!(matches!(
        h.engine
            .switch_model(
                &ticket.ticket_id,
                ModelProfileId::new("text-private").expect("id"),
                None,
            )
            .await,
        Err(EngineError::Model(ModelError::UnsupportedCapability(_)))
    ));

    // 2. 切换至不支持的 reasoning_effort（MockModelProvider 不含 Max）-> UnsupportedCapability 且零落盘。
    assert!(matches!(
        h.engine
            .switch_model(
                &ticket.ticket_id,
                ModelProfileId::new("vision-private").expect("id"),
                Some(ReasoningEffort::Max),
            )
            .await,
        Err(EngineError::Model(ModelError::UnsupportedCapability(_)))
    ));

    // 3. 禁外发策略下切换至公有云模型 -> ExternalDataEgressBlocked 且零落盘。
    assert!(matches!(
        h.engine
            .switch_model(
                &ticket.ticket_id,
                ModelProfileId::new("vision-public").expect("id"),
                Some(ReasoningEffort::High),
            )
            .await,
        Err(EngineError::ExternalDataEgressBlocked { .. })
    ));

    // 验证三次拒绝均零落盘：版本号、事件数、活跃模型均未发生变化。
    let unchanged = h
        .store
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists");
    let cp = h
        .store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert_eq!(unchanged.revision, initial_rev);
    assert_eq!(
        h.store.snapshot_events(&ticket.ticket_id).len(),
        initial_events
    );
    assert_eq!(
        cp.active_model_profile.as_ref().map(ModelProfileId::as_str),
        Some("vision-private")
    );
}

#[tokio::test]
async fn scenario_21_switch_model_never_silently_tops_up_budget_soft_limit() {
    let h = TestHarness::new();
    let m1 = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    let m2 = Arc::new(MockModelProvider::new(
        "m2",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&m1) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.engine
        .register_model(Arc::clone(&m2) as Arc<dyn remoteops_autopilot_core::ModelProvider>);

    let ctx_id = ContextSourceId::new("ctx-step").expect("id");
    h.engine.register_context_provider(
        ctx_id.clone(),
        Arc::new(MockContextProvider::new(
            "ctx-step",
            "步数测试背景",
            ContextScope::Project,
            None,
            "摘要",
            vec![("doc-1", "内容")],
        )),
    );

    // 1. 单轮步数上限为 1：执行一步后触发 Waiting(BudgetTopUp)。
    m1.push_tool_call(
        tool_call(
            "c1",
            TOOL_CONTEXT_BOOTSTRAP,
            json!({ "source_id": "ctx-step" }),
        ),
        1_000,
        0,
    );
    let mut req = base_ticket_request("m1", PermissionLevel::ReadOnly);
    req.selected_context_sources = vec![ctx_id];
    req.circuit_breaker_limits = CircuitBreakerLimits::new(1, 60_000, 100_000);
    let ticket = h.engine.create_ticket(req).await.expect("create");

    let paused = h.engine.step(&ticket.ticket_id).await.expect("step 1");
    assert!(matches!(
        paused,
        StepOutcome::Waiting {
            reason: WaitingReason::BudgetTopUp,
            ..
        }
    ));

    // 2. 切换模型不得暗中续杯：活跃模型更新为 m2，但状态仍保持 Waiting(BudgetTopUp)，round_steps 不清零。
    let switched = h
        .engine
        .switch_model(
            &ticket.ticket_id,
            ModelProfileId::new("m2").expect("id"),
            Some(ReasoningEffort::High),
        )
        .await
        .expect("switch model");
    assert_eq!(
        switched.status,
        TicketStatus::Waiting(WaitingReason::BudgetTopUp),
        "单轮步数已满时切模型绝不可暗中续杯唤醒"
    );
    let cp = h
        .store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert_eq!(
        cp.active_model_profile.as_ref().map(ModelProfileId::as_str),
        Some("m2")
    );
    assert_eq!(cp.budget_spent.round_steps, 1);

    // 3. 只有显式调用 approve_round_top_up 才清零单轮步数并唤醒 Running。
    let topped = h
        .engine
        .approve_round_top_up(&ticket.ticket_id)
        .await
        .expect("top up");
    assert_eq!(topped.status, TicketStatus::Running);
}

#[tokio::test]
async fn scenario_22_confirm_context_selection_enforces_candidate_boundary() {
    let h = TestHarness::new();
    let m1 = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&m1) as Arc<dyn remoteops_autopilot_core::ModelProvider>);

    let cand_a = ContextSourceId::new("cand-a").expect("a");
    let cand_b = ContextSourceId::new("cand-b").expect("b");
    let outside = ContextSourceId::new("outside-project").expect("o");
    for id in [&cand_a, &cand_b, &outside] {
        h.engine.register_context_provider(
            id.clone(),
            Arc::new(MockContextProvider::new(
                id.as_str(),
                id.as_str(),
                ContextScope::Project,
                None,
                "候选摘要",
                vec![("doc-1", "候选内容")],
            )),
        );
    }

    m1.push_tool_call(
        tool_call(
            "ask-ctx",
            TOOL_REQUEST_CONTEXT_SELECTION,
            json!({ "prompt": "请选择归属项目" }),
        ),
        1_000,
        0,
    );
    m1.push_tool_call(
        tool_call(
            "fin",
            TOOL_FINISH_TICKET,
            json!({ "outcome": "diagnosed", "summary": "确认归属后完成诊断" }),
        ),
        1_000,
        0,
    );

    let mut req = base_ticket_request("m1", PermissionLevel::ReadOnly);
    req.candidate_context_sources = vec![cand_a.clone(), cand_b];
    req.candidate_identification_mode = true;
    let ticket = h.engine.create_ticket(req).await.expect("create");

    let wait = h.engine.step(&ticket.ticket_id).await.expect("wait");
    assert!(matches!(
        wait,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedContextSelection,
            ..
        }
    ));

    // 1. 尝试越权注入非候选来源 -> InvalidOperation 拒绝，且不改变状态与版本号。
    let rev_before = h
        .store
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists")
        .revision;
    let err = h
        .engine
        .confirm_context_selection(&ticket.ticket_id, vec![outside], Vec::new())
        .await;
    assert!(matches!(err, Err(EngineError::InvalidOperation(_))));
    let still_waiting = h
        .store
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists");
    assert_eq!(still_waiting.revision, rev_before);
    assert_eq!(
        still_waiting.status,
        TicketStatus::Waiting(WaitingReason::NeedContextSelection)
    );

    // 2. 提交合法候选 ID -> 收敛关闭候选模式并唤醒恢复运行。
    let resumed = h
        .engine
        .confirm_context_selection(&ticket.ticket_id, vec![cand_a], Vec::new())
        .await
        .expect("confirm valid candidate");
    assert_eq!(resumed.status, TicketStatus::Running);
    let done = h.engine.step(&ticket.ticket_id).await.expect("finish");
    assert!(matches!(
        done,
        StepOutcome::Closed {
            outcome: CloseOutcome::Diagnosed,
            ..
        }
    ));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn scenario_phase1_consume_passes_verified_execution_grant_and_redacts_events() {
    let h = TestHarness::new();
    let m1 = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&m1) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.remote.bind_code_to_device("CODE-GRANT-01", "dev-grant");

    let write_args = json!({
        "service_name": "Spooler",
        "action": "restart"
    });
    m1.push_tool_call(
        tool_call(
            "call-write-ext",
            TOOL_REMOTE_ACTION,
            json!({
                "kind": "write_background",
                "tool_name": "control_service",
                "arguments": write_args,
                "summary": "受控重启打印服务"
            }),
        ),
        500,
        0,
    );
    m1.push_tool_call(
        tool_call(
            "call-write-single",
            TOOL_REMOTE_ACTION,
            json!({
                "kind": "write_background",
                "tool_name": "terminate_process",
                "arguments": { "process_id": 4242 },
                "summary": "受控终止异常进程"
            }),
        ),
        500,
        0,
    );

    let ticket = h
        .engine
        .create_ticket(base_ticket_request("m1", PermissionLevel::ExternalApproval))
        .await
        .expect("create");
    h.engine
        .submit_access_code(
            &ticket.ticket_id,
            EphemeralAccessCode::new(
                RemoteAccessCode::parse("CODE-GRANT-01").expect("code"),
                h.clock.now() + Duration::seconds(600),
                3,
            ),
        )
        .await
        .expect("submit code");

    // 第 1 个写操作：等待审批 -> 提交带 external_ref 的 DesktopHuman 审批 -> 核验传入 ExternalApproval grant。
    let wait1 = h.engine.step(&ticket.ticket_id).await.expect("wait1");
    assert!(matches!(
        wait1,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedApproval,
            ..
        }
    ));
    let act1 = h
        .store
        .list_actions(&ticket.ticket_id)
        .await
        .expect("actions")[0]
        .clone();
    let fp1 =
        compute_action_fingerprint(ActionKind::WriteBackground, "control_service", &write_args);
    let raw_ext_ref = "relay-ext-approval-ref-0001";
    let mut appr1 = build_approval(
        "appr-ext-01",
        &act1,
        act1.session_id.as_ref().expect("sess"),
        act1.session_generation.expect("gen"),
        &fp1,
        h.clock.now(),
    );
    appr1.source = ApprovalSource::DesktopHuman;
    appr1.external_ref = Some(raw_ext_ref.to_owned());
    h.engine
        .submit_approval(&ticket.ticket_id, appr1)
        .await
        .expect("submit ext approval");

    let step1 = h.engine.step(&ticket.ticket_id).await.expect("exec1");
    assert!(matches!(step1, StepOutcome::Progressed { .. }));

    // 第 2 个写操作：提交 AuthenticatedHumanChannel 无 external_ref -> 核验传入 SingleApproval grant。
    let wait2 = h.engine.step(&ticket.ticket_id).await.expect("wait2");
    assert!(matches!(
        wait2,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedApproval,
            ..
        }
    ));
    let act2 = h
        .store
        .list_actions(&ticket.ticket_id)
        .await
        .expect("actions")[1]
        .clone();
    let fp2 = compute_action_fingerprint(
        ActionKind::WriteBackground,
        "terminate_process",
        &json!({ "process_id": 4242 }),
    );
    let mut appr2 = build_approval(
        "appr-single-02",
        &act2,
        act2.session_id.as_ref().expect("sess"),
        act2.session_generation.expect("gen"),
        &fp2,
        h.clock.now(),
    );
    appr2.source = ApprovalSource::AuthenticatedHumanChannel {
        channel_id: "ops-im".to_owned(),
    };
    appr2.external_ref = None;
    h.engine
        .submit_approval(&ticket.ticket_id, appr2)
        .await
        .expect("submit single approval");

    let step2 = h.engine.step(&ticket.ticket_id).await.expect("exec2");
    assert!(matches!(step2, StepOutcome::Progressed { .. }));

    let grants = h.remote.executed_grants();
    assert_eq!(grants.len(), 2);
    let g1 = grants[0]
        .as_ref()
        .expect("第 1 次写执行必须携带 ExternalApproval grant");
    assert_eq!(
        g1.basis,
        remoteops_autopilot_core::ExecutionGrantBasis::ExternalApproval
    );
    assert_eq!(g1.external_ref.as_deref(), Some(raw_ext_ref));
    assert_eq!(g1.action_fingerprint, fp1);

    let g2 = grants[1]
        .as_ref()
        .expect("第 2 次写执行必须携带 SingleApproval grant");
    assert_eq!(
        g2.basis,
        remoteops_autopilot_core::ExecutionGrantBasis::SingleApproval
    );
    assert_eq!(g2.external_ref, None);
    assert_eq!(g2.action_fingerprint, fp2);

    // 核验所有事件与 Checkpoint 绝不泄露原始 external_ref 明文。
    let events = h
        .store
        .list_events(&ticket.ticket_id, None, 200)
        .await
        .expect("events");
    let events_json = serde_json::to_string(&events).expect("serialize events");
    assert!(
        !events_json.contains(raw_ext_ref),
        "工单事件流绝不得泄露 external_ref 明文"
    );
    let cp = h
        .store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    let cp_json = serde_json::to_string(&cp).expect("serialize cp");
    assert!(
        !cp_json.contains(raw_ext_ref),
        "Checkpoint 绝不得泄露 external_ref 明文"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn scenario_23_request_human_takeover_converges_executing_write_without_releasing_session() {
    let h = TestHarness::new();
    let m1 = Arc::new(MockModelProvider::new(
        "m1",
        false,
        ModelDataScope::PrivateCloud,
        None,
    ));
    h.engine
        .register_model(Arc::clone(&m1) as Arc<dyn remoteops_autopilot_core::ModelProvider>);
    h.remote.bind_code_to_device("CODE-TAKEOVER-23", "dev-23");

    // 1. 先执行一个只读动作建立 Active 远端会话。
    m1.push_tool_call(
        tool_call(
            "call-ro-init",
            TOOL_REMOTE_ACTION,
            json!({
                "kind": "read_only",
                "tool_name": "check_service",
                "arguments": {},
                "summary": "初始化只读检查并建立活跃会话"
            }),
        ),
        500,
        0,
    );
    // 2. 人工接管恢复后，模型尝试再发一个新写操作 -> 必须被 Unknown 门禁拦截（RequireReadonlyReconciliation）。
    m1.push_tool_call(
        tool_call(
            "call-write-blocked",
            TOOL_REMOTE_ACTION,
            json!({
                "kind": "write_background",
                "tool_name": "restart_service",
                "arguments": { "service_name": "Spooler" },
                "summary": "尝试在未核对前重放写操作"
            }),
        ),
        500,
        0,
    );
    // 3. 模型先执行只读核对动作 -> 放行并成功。
    m1.push_tool_call(
        tool_call(
            "call-ro-verify",
            TOOL_REMOTE_ACTION,
            json!({
                "kind": "read_only",
                "tool_name": "check_service",
                "arguments": { "service_name": "Spooler" },
                "summary": "只读核对服务状态"
            }),
        ),
        500,
        0,
    );
    // 4. 核对收敛后模型再次发起写操作 -> 正常进入 NeedApproval（不再被 Unknown 拦截）。
    m1.push_tool_call(
        tool_call(
            "call-write-after-reconcile",
            TOOL_REMOTE_ACTION,
            json!({
                "kind": "write_background",
                "tool_name": "restart_service",
                "arguments": { "service_name": "Spooler" },
                "summary": "核对后再次申请受控写操作"
            }),
        ),
        500,
        0,
    );

    let mut req = base_ticket_request("m1", PermissionLevel::ExternalApproval);
    req.access_code = Some(h.make_ephemeral_code("CODE-TAKEOVER-23", 600, 3));
    let ticket = h.engine.create_ticket(req).await.expect("create");

    let step_ro = h.engine.step(&ticket.ticket_id).await.expect("init ro");
    assert!(matches!(step_ro, StepOutcome::Progressed { .. }));
    assert_eq!(h.remote.execute_call_count(), 1);

    // 模拟后台慢写步骤已通过 Phase 1 落盘为 ActionStatus::Executing（并额外存在一个 Executing 只读动作）。
    let t_before = h
        .store
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists");
    let mut cp_before = h
        .store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    let now = h.clock.now();
    let exec_write_id = ActionId::new("act-takeover-exec-write").expect("aid");
    let exec_ro_id = ActionId::new("act-takeover-exec-ro").expect("aid");
    let exec_write = ActionRecord {
        action_id: exec_write_id.clone(),
        idempotency_key: IdempotencyKey::generate(),
        kind: ActionKind::WriteBackground,
        status: ActionStatus::Executing,
        tool_name: "restart_service".to_owned(),
        summary: "正在执行的慢写动作".to_owned(),
        fingerprint: compute_action_fingerprint(
            ActionKind::WriteBackground,
            "restart_service",
            &json!({ "service_name": "Spooler" }),
        ),
        session_id: t_before.remote_session.session_id.clone(),
        session_generation: Some(t_before.remote_session.generation),
        approval_id: None,
        created_at: now,
        updated_at: now,
        reconciled_by_action_id: None,
    };
    let exec_ro = ActionRecord {
        action_id: exec_ro_id.clone(),
        idempotency_key: IdempotencyKey::generate(),
        kind: ActionKind::ReadOnly,
        status: ActionStatus::Executing,
        tool_name: "check_service".to_owned(),
        summary: "正在执行的只读动作".to_owned(),
        fingerprint: compute_action_fingerprint(ActionKind::ReadOnly, "check_service", &json!({})),
        session_id: t_before.remote_session.session_id.clone(),
        session_generation: Some(t_before.remote_session.generation),
        approval_id: None,
        created_at: now,
        updated_at: now,
        reconciled_by_action_id: None,
    };
    cp_before
        .pending_actions
        .push(remoteops_autopilot_core::PendingActionSnapshot::from_action_record(&exec_write));
    cp_before
        .pending_actions
        .push(remoteops_autopilot_core::PendingActionSnapshot::from_action_record(&exec_ro));
    h.store
        .commit_step(remoteops_autopilot_core::CommitStepRequest {
            ticket_id: ticket.ticket_id.clone(),
            expected_version: t_before.revision,
            idempotency_key: IdempotencyKey::generate(),
            updated_status: None,
            updated_human_confirmation: None,
            updated_remote_session: None,
            events: Vec::new(),
            actions: vec![exec_write, exec_ro],
            approvals: Vec::new(),
            checkpoint: cp_before,
        })
        .await
        .expect("seed executing actions");

    let rev_before_takeover = h
        .store
        .load_ticket(&ticket.ticket_id)
        .await
        .expect("load")
        .expect("exists")
        .revision;

    // 触发人工接管：必须在同一次原子提交中收敛 Executing 动作 + 切换 Waiting(HumanTakeover)，且绝不释放远端会话。
    let taken = h
        .engine
        .request_human_takeover(&ticket.ticket_id, "人工紧急接管桌面排查")
        .await
        .expect("takeover");
    assert_eq!(
        taken.status,
        TicketStatus::Waiting(WaitingReason::HumanTakeover)
    );
    assert_eq!(
        taken.revision,
        rev_before_takeover.next().expect("single atomic commit"),
        "Executing 收敛与 HumanTakeover 状态变更必须在同一次原子提交中完成"
    );
    assert_eq!(
        taken.remote_session.status,
        RemoteSessionStatus::Active,
        "人工接管绝不得释放活跃远端会话"
    );
    assert_eq!(
        h.remote.release_call_count(),
        0,
        "人工接管绝不得调用 remote.release"
    );

    let actions_after_takeover = h
        .store
        .list_actions(&ticket.ticket_id)
        .await
        .expect("actions");
    let write_after = actions_after_takeover
        .iter()
        .find(|a| a.action_id == exec_write_id)
        .expect("write action");
    assert_eq!(write_after.status, ActionStatus::Unknown);
    let ro_after = actions_after_takeover
        .iter()
        .find(|a| a.action_id == exec_ro_id)
        .expect("ro action");
    assert_eq!(ro_after.status, ActionStatus::Cancelled);

    let cp_after = h
        .store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert!(
        cp_after.has_unreconciled_unknown_write(),
        "Unknown 写动作必须留在 checkpoint.pending_actions 阻断后续新写重放"
    );

    // 恢复 AI 运行后，新写操作仍被阻断（RequireReadonlyReconciliation），不进入审批也不执行远端写。
    let resumed = h
        .engine
        .resume_from_human_takeover(
            &ticket.ticket_id,
            Some("人工排查结束，交回 AI 核对".to_owned()),
        )
        .await
        .expect("resume");
    assert_eq!(resumed.status, TicketStatus::Running);

    let blocked = h
        .engine
        .step(&ticket.ticket_id)
        .await
        .expect("blocked write");
    assert!(matches!(
        blocked,
        StepOutcome::Progressed { ref summary, .. } if summary.contains("Unknown")
    ));
    assert_eq!(h.remote.execute_call_count(), 1, "未核对前严禁执行新写操作");

    // 执行只读核对动作 -> 成功。
    let verify_step = h.engine.step(&ticket.ticket_id).await.expect("verify ro");
    assert!(matches!(verify_step, StepOutcome::Progressed { .. }));
    assert_eq!(h.remote.execute_call_count(), 2);

    let verify_action = h
        .store
        .list_actions(&ticket.ticket_id)
        .await
        .expect("actions")
        .into_iter()
        .find(|a| {
            a.kind == ActionKind::ReadOnly
                && a.status == ActionStatus::Succeeded
                && a.summary == "只读核对服务状态"
        })
        .expect("readonly verification action");

    // 调用 reconcile_unknown_action 收敛 Unknown -> 解除写门禁。
    h.engine
        .reconcile_unknown_action(
            &ticket.ticket_id,
            &exec_write_id,
            &verify_action.action_id,
            ActionStatus::Succeeded,
            "已通过只读查询确认服务状态正常",
        )
        .await
        .expect("reconcile unknown");

    let cp_reconciled = h
        .store
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    assert!(!cp_reconciled.has_unreconciled_unknown_write());

    // 核对收敛后再次申请写操作 -> 正常进入 Waiting(NeedApproval)。
    let next_write = h.engine.step(&ticket.ticket_id).await.expect("next write");
    assert!(matches!(
        next_write,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedApproval,
            ..
        }
    ));
}
