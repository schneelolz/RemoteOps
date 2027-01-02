//! 全家桶端到端联调测试：
//! `AutopilotEngine` + 磁盘 `SqliteTicketStore` + `RemoteOpsModelProvider`（Mock `OpenAI` HTTP）
//! + `RemoteOpsExecutor`（环回 TLS 协议测试 Relay + 真实 `RelayClient` + `ToolRuntime`）。

mod common;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::{Json, Router, routing::post};
use chrono::{Duration, Utc};
use common::{LoopbackTestRelay, MockAgentEntry};
use remoteops_ai::{AiClient, AiClientConfig, AiProtocol, ImageDetail, ImageInput};
use remoteops_autopilot_core::{
    ActionKind, ActionStatus, ApprovalId as CoreApprovalId, ApprovalRecord, ApprovalSource,
    AttachmentRef, AutopilotEngine, CircuitBreakerLimits, CloseOutcome, CreateTicketRequest,
    EphemeralAccessCode, ModelCapabilities, ModelDataScope, ModelProfileId, ModelProvider,
    PermissionLevel, PolicyRuleSet, ReasoningEffort, ReleaseOutcome, RemoteAccessCode,
    RemoteExecutor, RemoteSessionStatus, StepOutcome, SystemClock, TOOL_FINISH_TICKET,
    TOOL_RECONCILE_UNKNOWN_ACTION, TOOL_REMOTE_ACTION, TicketStatus, TicketStore, WaitingReason,
    compute_action_fingerprint,
};
use remoteops_autopilot_remoteops::{
    InMemoryAttachmentLoader, ModelPricing, RemoteOpsExecutor, RemoteOpsExecutorConfig,
    RemoteOpsModelProvider, RemoteOpsModelProviderConfig,
};
use remoteops_autopilot_sqlite::SqliteTicketStore;
use remoteops_domain::ApprovalId as RemoteApprovalId;
use remoteops_protocol::ControllerControlMode;
use serde_json::{Value, json};
use tokio::net::TcpListener;

async fn spawn_e2e_mock_openai() -> (String, Arc<Mutex<Vec<Value>>>) {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let store = Arc::clone(&captured);
    let turns = Arc::clone(&turn_counter);

    let router = Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            let store = Arc::clone(&store);
            let turns = Arc::clone(&turns);
            async move {
                store.lock().expect("锁不应中毒").push(body);
                let round = turns.fetch_add(1, Ordering::SeqCst) + 1;
                match round {
                    // 第 1 轮：离线看图后决定连机，发起真实只读诊断工具 run_readonly_command。
                    1 => Json(json!({
                        "status": "completed",
                        "output": [
                            {
                                "type": "message",
                                "content": [{"type": "output_text", "text": "截图显示服务 8080 端口异常，需要连机执行只读诊断确认主机与进程状态。"}]
                            },
                            {
                                "type": "function_call",
                                "call_id": "e2e-call-1",
                                "name": "remote_action",
                                "arguments": "{\"kind\":\"read_only\",\"tool_name\":\"run_readonly_command\",\"arguments\":{\"shell\":\"system\",\"command\":\"hostname\"},\"summary\":\"只读查询现场主机名\"}"
                            }
                        ],
                        "usage": {
                            "input_tokens": 1500,
                            "output_tokens": 120,
                            "input_tokens_details": { "cached_tokens": 0 }
                        }
                    })),
                    // 第 2 轮：再调一次 describe_host_capabilities 验证多次只读工具复用同一已配对会话。
                    2 => Json(json!({
                        "status": "completed",
                        "output": [
                            {
                                "type": "function_call",
                                "call_id": "e2e-call-2",
                                "name": "remote_action",
                                "arguments": "{\"kind\":\"read_only\",\"tool_name\":\"describe_host_capabilities\",\"arguments\":{},\"summary\":\"读取宿主业务只读能力\"}"
                            }
                        ],
                        "usage": {
                            "input_tokens": 1800,
                            "output_tokens": 80,
                            "input_tokens_details": { "cached_tokens": 1000 }
                        }
                    })),
                    // 第 3 轮：根据真实 ToolRuntime 返回结果结案，触发引擎自动释放远端会话。
                    _ => Json(json!({
                        "status": "completed",
                        "output": [
                            {
                                "type": "function_call",
                                "call_id": "e2e-call-3",
                                "name": "finish_ticket",
                                "arguments": "{\"outcome\":\"diagnosed\",\"summary\":\"已结合截图与现场只读诊断确认门店主机与宿主能力状态，给出定位结论\"}"
                            }
                        ],
                        "usage": {
                            "input_tokens": 2100,
                            "output_tokens": 90,
                            "input_tokens_details": { "cached_tokens": 1500 }
                        }
                    })),
                }
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("本地端口应可绑定");
    let addr = listener.local_addr().expect("应读取本地地址");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    (format!("http://{addr}/v1"), captured)
}

fn build_e2e_model_provider(
    openai_base_url: String,
    model_profile_id: ModelProfileId,
    screenshot_bytes: &[u8],
) -> (Arc<dyn ModelProvider>, String) {
    let ai_client = Arc::new(
        AiClient::new(AiClientConfig {
            base_url: openai_base_url,
            model: "gpt-4.1-e2e".to_owned(),
            bearer_token: "e2e-mock-openai-token".to_owned(),
            protocol: AiProtocol::Responses,
        })
        .expect("AiClient 应构造成功"),
    );

    let screenshot_image = ImageInput::from_bytes("image/png", screenshot_bytes)
        .expect("测试图片应合法")
        .with_detail(ImageDetail::High);
    let screenshot_b64 = screenshot_image.base64_data().to_owned();
    let attachment_loader = Arc::new(InMemoryAttachmentLoader::new());
    attachment_loader.insert("att-e2e-01", screenshot_image);

    let provider = Arc::new(RemoteOpsModelProvider::new(
        ai_client,
        RemoteOpsModelProviderConfig::new(
            model_profile_id,
            ModelCapabilities {
                supports_vision: true,
                reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
                context_window_tokens: 128_000,
                data_scope: ModelDataScope::PrivateCloud,
            },
            ModelPricing {
                input_micros_per_million: 2_000_000,
                cached_input_micros_per_million: 500_000,
                cache_creation_input_micros_per_million: None,
                output_micros_per_million: 8_000_000,
            },
        ),
        attachment_loader,
    ));
    (provider as Arc<dyn ModelProvider>, screenshot_b64)
}

#[tokio::test]
async fn e2e_vision_ticket_pairs_on_demand_runs_readonly_tools_closes_and_persists_sqlite() {
    // 1. 磁盘 SQLite WAL 持久化存储。
    let temp_dir = tempfile::tempdir().expect("应创建临时目录");
    let db_path = temp_dir.path().join("autopilot-e2e.sqlite3");
    let store = Arc::new(SqliteTicketStore::open(&db_path).expect("应打开磁盘 SQLite"));

    // 2. 环回 TLS 协议测试 Relay + 真实 RelayClient + RemoteOpsExecutor。
    let relay = LoopbackTestRelay::start(42).await;
    let agent = MockAgentEntry::online("store-pos-e2e-09");
    let raw_access_code = "k7m-2p9-x4q";
    relay.state.register_code(raw_access_code, agent.clone());
    let relay_client = relay.connect_client().await;
    let remote = Arc::new(RemoteOpsExecutor::new(relay_client));

    // 3. 本地 Axum Mock OpenAI HTTP + AttachmentLoader + RemoteOpsModelProvider。
    let (openai_base_url, captured_model_reqs) = spawn_e2e_mock_openai().await;
    let screenshot_bytes = b"\x89PNG\r\n\x1a\nFAKE_E2E_SCREENSHOT_PAYLOAD_BYTES";
    let model_profile_id = ModelProfileId::new("e2e-vision-model").expect("合法 profile id");
    let (model_provider, screenshot_b64) =
        build_e2e_model_provider(openai_base_url, model_profile_id.clone(), screenshot_bytes);

    // 4. 组装 AutopilotEngine 并带图建单。
    let engine = AutopilotEngine::new(
        Arc::clone(&store) as Arc<dyn TicketStore>,
        Arc::clone(&remote) as Arc<dyn RemoteExecutor>,
        Arc::new(SystemClock),
        None,
    );
    engine.register_model(model_provider);

    let ephemeral_code = EphemeralAccessCode::new(
        RemoteAccessCode::parse(raw_access_code).expect("控制码应合法"),
        Utc::now() + Duration::minutes(10),
        3,
    );
    let ticket = engine
        .create_ticket(CreateTicketRequest {
            ticket_id: None,
            initial_prompt: "门店收银终端弹出 502 报错，已附截图，请先看图再按需连机排查"
                .to_owned(),
            attachments: vec![AttachmentRef {
                id: "att-e2e-01".to_owned(),
                media_type: "image/png".to_owned(),
                byte_len: u64::try_from(screenshot_bytes.len()).expect("长度应适配 u64"),
            }],
            model_profile_id,
            reasoning_effort: Some(ReasoningEffort::Medium),
            global_rules: PolicyRuleSet {
                max_permission: PermissionLevel::ReadOnly,
                ..PolicyRuleSet::default()
            },
            project_rules: Vec::new(),
            selected_context_sources: Vec::new(),
            candidate_context_sources: Vec::new(),
            candidate_identification_mode: false,
            requested_permission: PermissionLevel::ReadOnly,
            circuit_breaker_limits: CircuitBreakerLimits::new(10, 60_000, 10_000_000),
            access_code: Some(ephemeral_code),
        })
        .await
        .expect("带图建单应成功");

    // 建单时绝不提前配对。
    assert_eq!(relay.state.pair_count.load(Ordering::SeqCst), 0);

    // 5. 驱动完整闭环直到结案。
    let run = engine
        .run_until_paused(&ticket.ticket_id, 12)
        .await
        .expect("全家桶端到端运行应成功");

    assert!(
        matches!(
            run.final_outcome,
            StepOutcome::Closed {
                outcome: CloseOutcome::Diagnosed,
                ..
            }
        ),
        "期望 Diagnosed 结案，实际得到 {:?}",
        run.final_outcome
    );

    // 6. 核验 Relay 与适配器交互轨迹：按需配对 1 次、真实执行 2 个只读工具、结案自动释放 1 次。
    assert_eq!(relay.state.pair_count.load(Ordering::SeqCst), 1);
    assert_eq!(relay.state.execute_count.load(Ordering::SeqCst), 2);
    assert_eq!(relay.state.release_count.load(Ordering::SeqCst), 1);
    assert_eq!(remote.active_binding_count(), 0);

    // 核验 Mock OpenAI 第 1 轮确实收到了 AttachmentLoader 按需加载的 PNG 图片。
    {
        let reqs = captured_model_reqs.lock().expect("锁不应中毒");
        assert_eq!(reqs.len(), 3);
        let first_user_content = &reqs[0]["input"][0]["content"];
        assert!(
            first_user_content
                .to_string()
                .contains(&format!("data:image/png;base64,{screenshot_b64}")),
            "模型第 1 轮请求必须携带按需加载的图片 data URL"
        );
    }

    // 7. 重新从磁盘打开 SQLite，核验持久化终态、动作、费用与零敏感泄露。
    verify_persisted_e2e_sqlite(
        &db_path,
        &ticket.ticket_id,
        &agent.agent_instance_id.to_string(),
        &screenshot_b64,
        raw_access_code,
    )
    .await;
}

async fn verify_persisted_e2e_sqlite(
    db_path: &std::path::Path,
    ticket_id: &remoteops_autopilot_core::TicketId,
    expected_device_id: &str,
    screenshot_b64: &str,
    raw_access_code: &str,
) {
    let reopened = SqliteTicketStore::open(db_path).expect("应能重新打开磁盘 SQLite");
    let persisted_ticket = reopened
        .load_ticket(ticket_id)
        .await
        .expect("读取工单应成功")
        .expect("磁盘工单必须存在");
    assert_eq!(
        persisted_ticket.status,
        TicketStatus::Closed(CloseOutcome::Diagnosed)
    );
    assert_eq!(
        persisted_ticket.remote_session.status,
        RemoteSessionStatus::None
    );
    assert_eq!(
        persisted_ticket.remote_session.release_outcome,
        Some(ReleaseOutcome::Confirmed)
    );
    assert_eq!(
        persisted_ticket
            .remote_session
            .target_device_id
            .as_ref()
            .map(remoteops_autopilot_core::DeviceId::as_str),
        Some(expected_device_id)
    );
    assert_eq!(
        persisted_ticket.remote_session.generation.value(),
        42,
        "持久化会话代际必须等于 Relay 权威 controller_generation"
    );

    let checkpoint = reopened
        .load_checkpoint(ticket_id)
        .await
        .expect("读取 Checkpoint 应成功")
        .expect("Checkpoint 必须存在");
    assert!(checkpoint.budget_spent.confirmed_cost_micros > 0);
    assert_eq!(checkpoint.budget_spent.estimated_cost_micros, 0);
    assert!(checkpoint.session_id.is_none());

    let actions = reopened
        .list_actions(ticket_id)
        .await
        .expect("读取动作列表应成功");
    assert_eq!(actions.len(), 2);
    assert!(actions.iter().all(|a| a.status == ActionStatus::Succeeded));

    // 安全红线核验：SQLite 事件流与 Checkpoint 绝不包含图片 Base64 原文或控制码明文。
    let events = reopened
        .list_events(ticket_id, None, 200)
        .await
        .expect("读取事件流应成功");
    let events_json = serde_json::to_string(&events).expect("事件应可序列化");
    let checkpoint_json = serde_json::to_string(&checkpoint).expect("Checkpoint 应可序列化");
    for haystack in [&events_json, &checkpoint_json] {
        assert!(
            !haystack.contains(screenshot_b64),
            "磁盘持久化记录绝不得包含图片 Base64 原文"
        );
        assert!(
            !haystack.contains(raw_access_code) && !haystack.contains("K7M2P9X4Q"),
            "磁盘持久化记录绝不得包含远端控制码明文"
        );
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn e2e_controlled_write_timeout_unknown_blocks_new_writes_until_readonly_reconcile_and_zero_leak()
 {
    let relay = LoopbackTestRelay::start(55).await;
    relay
        .state
        .set_control_mode(ControllerControlMode::ExternalApproval);
    let agent = MockAgentEntry::online("store-write-timeout-01");
    let raw_access_code = "H4J-6K8-M2N";
    relay.state.register_code(raw_access_code, agent.clone());

    let relay_client = relay.connect_client_controlled().await;
    let executor = Arc::new(RemoteOpsExecutor::with_config(
        relay_client,
        RemoteOpsExecutorConfig {
            allow_controlled_writes: true,
            ..RemoteOpsExecutorConfig::default()
        },
    ));

    let temp_dir = tempfile::tempdir().expect("创建临时 SQLite 目录");
    let db_path = temp_dir.path().join("autopilot_write_timeout_e2e.sqlite3");
    let store = Arc::new(SqliteTicketStore::open(&db_path).expect("打开磁盘 SQLite"));

    let captured_unknown_action_id = Arc::new(Mutex::new(Option::<String>::None));
    let captured_reconcile_action_id = Arc::new(Mutex::new(Option::<String>::None));
    let turn_counter = Arc::new(AtomicUsize::new(0));
    let unknown_id_for_mock = Arc::clone(&captured_unknown_action_id);
    let reconcile_id_for_mock = Arc::clone(&captured_reconcile_action_id);
    let turns_for_mock = Arc::clone(&turn_counter);

    let router = Router::new().route(
        "/v1/responses",
        post(move |Json(_body): Json<Value>| {
            let turns = Arc::clone(&turns_for_mock);
            let unknown_id_slot = Arc::clone(&unknown_id_for_mock);
            let reconcile_id_slot = Arc::clone(&reconcile_id_for_mock);
            async move {
                let round = turns.fetch_add(1, Ordering::SeqCst) + 1;
                let call = match round {
                    // 第 1 轮：发起受控写操作 control_service（注入超时 -> Unknown）。
                    1 => json!({
                        "type": "function_call",
                        "call_id": "w-call-1",
                        "name": TOOL_REMOTE_ACTION,
                        "arguments": serde_json::to_string(&json!({
                            "kind": "write_background",
                            "tool_name": "control_service",
                            "arguments": { "service_name": "Spooler", "action": "restart" },
                            "summary": "受控重启打印服务",
                            "timeout_ms": 80
                        })).unwrap()
                    }),
                    // 第 2 轮：在未核对 Unknown 写动作前尝试发起新写操作 -> 必须被引擎拦截。
                    2 => json!({
                        "type": "function_call",
                        "call_id": "w-call-2",
                        "name": TOOL_REMOTE_ACTION,
                        "arguments": serde_json::to_string(&json!({
                            "kind": "write_background",
                            "tool_name": "terminate_process",
                            "arguments": { "process_id": 4242 },
                            "summary": "未核对前尝试新写操作"
                        })).unwrap()
                    }),
                    // 第 3 轮：执行只读核对工具 list_services 确认服务真实状态。
                    3 => json!({
                        "type": "function_call",
                        "call_id": "w-call-3",
                        "name": TOOL_REMOTE_ACTION,
                        "arguments": serde_json::to_string(&json!({
                            "kind": "read_only",
                            "tool_name": "list_services",
                            "arguments": {},
                            "summary": "只读核对服务运行状态"
                        })).unwrap()
                    }),
                    // 第 4 轮：使用 list_services 只读核对动作将 Unknown 写动作收敛为 Succeeded。
                    4 => {
                        let target_unknown_id = unknown_id_slot
                            .lock()
                            .expect("锁不应中毒")
                            .clone()
                            .expect("应已记录 Unknown 写动作 ID");
                        let reconciled_by_id = reconcile_id_slot
                            .lock()
                            .expect("锁不应中毒")
                            .clone()
                            .expect("应已记录只读核对动作 ID");
                        json!({
                            "type": "function_call",
                            "call_id": "w-call-4",
                            "name": TOOL_RECONCILE_UNKNOWN_ACTION,
                            "arguments": serde_json::to_string(&json!({
                                "unknown_action_id": target_unknown_id,
                                "reconciled_by_action_id": reconciled_by_id,
                                "final_status": "succeeded",
                                "summary": "通过 list_services 核对确认服务已恢复运行"
                            })).unwrap()
                        })
                    }
                    // 第 5 轮：结案并自动释放远端会话。
                    _ => json!({
                        "type": "function_call",
                        "call_id": "w-call-5",
                        "name": TOOL_FINISH_TICKET,
                        "arguments": serde_json::to_string(&json!({
                            "outcome": "resolved",
                            "summary": "写操作超时核对后已确认服务恢复运行"
                        })).unwrap()
                    }),
                };
                Json(json!({
                    "status": "completed",
                    "output": [call],
                    "usage": {
                        "input_tokens": 500,
                        "output_tokens": 60,
                        "input_tokens_details": { "cached_tokens": 0 }
                    }
                }))
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定本地端口");
    let addr = listener.local_addr().expect("读取本地地址");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let model_profile_id = ModelProfileId::new("e2e-write-model").expect("profile id");
    let ai_client = Arc::new(
        AiClient::new(AiClientConfig {
            base_url: format!("http://{addr}/v1"),
            model: "gpt-4.1-write-e2e".to_owned(),
            bearer_token: "e2e-write-test-token".to_owned(),
            protocol: AiProtocol::Responses,
        })
        .expect("AiClient"),
    );
    let model_provider = Arc::new(RemoteOpsModelProvider::without_attachments(
        ai_client,
        RemoteOpsModelProviderConfig::new(
            model_profile_id.clone(),
            ModelCapabilities {
                supports_vision: false,
                reasoning_efforts: vec![ReasoningEffort::Low],
                context_window_tokens: 64_000,
                data_scope: ModelDataScope::PrivateCloud,
            },
            ModelPricing {
                input_micros_per_million: 1_000_000,
                cached_input_micros_per_million: 250_000,
                cache_creation_input_micros_per_million: None,
                output_micros_per_million: 4_000_000,
            },
        ),
    ));

    let engine = AutopilotEngine::new(
        Arc::clone(&store) as Arc<dyn TicketStore>,
        Arc::clone(&executor) as Arc<dyn RemoteExecutor>,
        Arc::new(SystemClock),
        None,
    );
    engine.register_model(model_provider as Arc<dyn ModelProvider>);

    let ticket = engine
        .create_ticket(CreateTicketRequest {
            ticket_id: None,
            initial_prompt: "门店打印服务异常，需要经外部审批重启 Spooler 并在超时后执行只读核对"
                .to_owned(),
            attachments: Vec::new(),
            model_profile_id,
            reasoning_effort: Some(ReasoningEffort::Low),
            global_rules: PolicyRuleSet {
                max_permission: PermissionLevel::ExternalApproval,
                ..PolicyRuleSet::default()
            },
            project_rules: Vec::new(),
            selected_context_sources: Vec::new(),
            candidate_context_sources: Vec::new(),
            candidate_identification_mode: false,
            requested_permission: PermissionLevel::ExternalApproval,
            circuit_breaker_limits: CircuitBreakerLimits::new(10, 60_000, 10_000_000),
            access_code: Some(EphemeralAccessCode::new(
                RemoteAccessCode::parse(raw_access_code).expect("code"),
                Utc::now() + Duration::minutes(10),
                3,
            )),
        })
        .await
        .expect("创建工单");

    // 第 1 步：配对并在写操作前暂停等待审批。
    let wait_appr = engine.step(&ticket.ticket_id).await.expect("等待审批");
    assert!(matches!(
        wait_appr,
        StepOutcome::Waiting {
            reason: WaitingReason::NeedApproval,
            ..
        }
    ));

    let pending_write = store
        .list_actions(&ticket.ticket_id)
        .await
        .expect("actions")[0]
        .clone();
    let real_relay_approval_id = RemoteApprovalId::new();
    let real_relay_approval_str = real_relay_approval_id.to_string();
    let write_fp = compute_action_fingerprint(
        ActionKind::WriteBackground,
        "control_service",
        &json!({ "service_name": "Spooler", "action": "restart" }),
    );
    let approval = ApprovalRecord {
        approval_id: CoreApprovalId::new("appr-e2e-timeout-01").expect("appr id"),
        action_id: pending_write.action_id.clone(),
        idempotency_key: pending_write.idempotency_key.clone(),
        session_id: pending_write.session_id.clone().expect("sess"),
        session_generation: pending_write.session_generation.expect("gen"),
        action_fingerprint: write_fp,
        source: ApprovalSource::DesktopHuman,
        approver_id: Some("desktop-operator-01".to_owned()),
        external_ref: Some(real_relay_approval_str.clone()),
        issued_at: Utc::now() - Duration::seconds(2),
        expires_at: Utc::now() + Duration::minutes(5),
        consumed_at: None,
    };
    engine
        .submit_approval(&ticket.ticket_id, approval)
        .await
        .expect("提交外部审批");

    // 第 2 步：注入远端卡死超时 -> 返回 TimeoutOutcomeUnknown -> 磁盘写入 ActionStatus::Unknown。
    relay
        .state
        .stall_remote_request
        .store(true, Ordering::SeqCst);
    let timeout_step = engine.step(&ticket.ticket_id).await.expect("超时步推进");
    assert!(matches!(timeout_step, StepOutcome::Progressed { .. }));
    relay
        .state
        .stall_remote_request
        .store(false, Ordering::SeqCst);

    let after_timeout = store
        .list_actions(&ticket.ticket_id)
        .await
        .expect("actions");
    assert_eq!(after_timeout[0].status, ActionStatus::Unknown);
    *captured_unknown_action_id.lock().expect("锁不应中毒") =
        Some(after_timeout[0].action_id.to_string());

    // 第 3 步：模型尝试直接发新写操作 terminate_process -> 引擎拦截，绝不发往 Relay。
    let execute_count_before_blocked = relay.state.execute_count.load(Ordering::SeqCst);
    let blocked_step = engine.step(&ticket.ticket_id).await.expect("拦截新写操作");
    assert!(matches!(blocked_step, StepOutcome::Progressed { .. }));
    assert_eq!(
        relay.state.execute_count.load(Ordering::SeqCst),
        execute_count_before_blocked,
        "存在未核对 Unknown 写动作时绝不允许发往 Relay 执行新写操作"
    );

    // 第 4 步：执行只读核对 list_services -> 成功。
    let reconcile_read = engine.step(&ticket.ticket_id).await.expect("执行只读核对");
    assert!(matches!(reconcile_read, StepOutcome::Progressed { .. }));
    let after_read = store
        .list_actions(&ticket.ticket_id)
        .await
        .expect("actions");
    let list_services_act = after_read
        .iter()
        .find(|a| a.tool_name == "list_services")
        .expect("应已落盘 list_services 只读核对动作");
    *captured_reconcile_action_id.lock().expect("锁不应中毒") =
        Some(list_services_act.action_id.to_string());

    // 第 5 步：收敛 Unknown 写动作 -> Succeeded。
    let reconcile_converge = engine.step(&ticket.ticket_id).await.expect("收敛 Unknown");
    assert!(matches!(reconcile_converge, StepOutcome::Progressed { .. }));

    // 第 6 步：结案并释放远端会话。
    let final_step = engine.step(&ticket.ticket_id).await.expect("结案");
    assert!(matches!(
        final_step,
        StepOutcome::Closed {
            outcome: CloseOutcome::Resolved,
            ..
        }
    ));

    // 重开磁盘 SQLite 核验最终状态与零泄露。
    let reopened = SqliteTicketStore::open(&db_path).expect("重开 SQLite");
    let final_actions = reopened
        .list_actions(&ticket.ticket_id)
        .await
        .expect("final actions");
    assert_eq!(final_actions.len(), 2);
    assert_eq!(final_actions[0].status, ActionStatus::Succeeded);
    assert!(final_actions[0].reconciled_by_action_id.is_some());
    assert_eq!(final_actions[1].tool_name, "list_services");
    assert_eq!(final_actions[1].status, ActionStatus::Succeeded);

    let events = reopened
        .list_events(&ticket.ticket_id, None, 200)
        .await
        .expect("events");
    let cp = reopened
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("cp exists");
    let events_json = serde_json::to_string(&events).expect("events json");
    let cp_json = serde_json::to_string(&cp).expect("cp json");
    for haystack in [&events_json, &cp_json] {
        assert!(
            !haystack.contains(&real_relay_approval_str),
            "事件流与 Checkpoint 绝不得泄露原始外部审批引用"
        );
        assert!(
            !haystack.contains(raw_access_code) && !haystack.contains("H4J6K8M2N"),
            "事件流与 Checkpoint 绝不得泄露控制码明文"
        );
    }
}
