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
    ActionStatus, AttachmentRef, AutopilotEngine, CircuitBreakerLimits, CloseOutcome,
    CreateTicketRequest, EphemeralAccessCode, ModelCapabilities, ModelDataScope, ModelProfileId,
    ModelProvider, PermissionLevel, PolicyRuleSet, ReasoningEffort, ReleaseOutcome,
    RemoteAccessCode, RemoteExecutor, RemoteSessionStatus, StepOutcome, SystemClock, TicketStatus,
    TicketStore,
};
use remoteops_autopilot_remoteops::{
    InMemoryAttachmentLoader, ModelPricing, RemoteOpsExecutor, RemoteOpsModelProvider,
    RemoteOpsModelProviderConfig,
};
use remoteops_autopilot_sqlite::SqliteTicketStore;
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
