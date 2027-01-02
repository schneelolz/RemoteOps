//! `RemoteOps` Autopilot M3-A 6 项离线确定性端到端自动化演练。
//!
//! 全部测试 100% 离线确定性，零公网依赖，且严格遵守低熵占位凭据纪律。
#![allow(clippy::too_many_lines)]

mod common;

use std::{
    collections::{HashSet, VecDeque},
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode as AxumStatusCode},
    routing::post,
};
use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use common::{
    LoopbackTestRelay, MockAgentEntry, MockOpenAiServer, SAMPLE_PNG_BYTES, ScriptedOpenAiTurn,
    TEST_API_TOKEN, TestServerHarness, collect_sse_frames, openai_finish_response,
    openai_tool_call_response,
};
use remoteops_ai::{AiClient, AiClientConfig, AiProtocol};
use remoteops_autopilot_core::{
    AutopilotEngine, CircuitBreakerLimits, Clock, CloseOutcome, ContextProvider, ContextScope,
    ContextSourceId, ModelCapabilities, ModelDataScope, ModelProfileId, ModelProvider,
    PermissionLevel, PolicyRuleSet, ReasoningEffort, RemoteExecutor, RemoteSessionStatus,
    SystemClock, TicketCatalog, TicketStatus, TicketStore, WaitingReason,
};
use remoteops_autopilot_notify::NotificationRegistry;
use remoteops_autopilot_remoteops::{
    AttachmentLoader, ModelPricing, RemoteOpsExecutor, RemoteOpsModelProvider,
    RemoteOpsModelProviderConfig,
};
use remoteops_autopilot_server::{
    AppState, BearerTokenAuth, ContextRegistry, ContextSourceKind, ContextsCatalogResponse,
    CreateTicketHttpRequest, DirectoryContextLimits, DirectoryContextProvider, DiskAttachmentStore,
    MarkdownContextProvider, ModelCatalogEntry, ModelServerConfig, ModelsCatalogResponse,
    ServerConfig, StructuredContextProvider, SubmitAccessCodeHttpRequest, TicketDetailResponse,
    TicketEnvelope, build_router,
};
use remoteops_autopilot_sqlite::SqliteTicketStore;
use remoteops_autopilot_worker::{
    AutopilotWorker, BlockingTicketStoreAdapter, UnavailableRemoteExecutor, WorkerConfig,
    WorkerHandle, WorkerJoinHandle,
};
use remoteops_domain::SessionId;
use reqwest::StatusCode;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle};

// ============================================================================
// 测试辅助：可控手工时钟 + 脚本化 Mock Anthropic 服务 + 灵活多模型测试宿主机
// ============================================================================

struct ManualTestClock {
    now: Mutex<DateTime<Utc>>,
}

impl ManualTestClock {
    fn fixed() -> Self {
        let base = Utc
            .with_ymd_and_hms(2027, 1, 2, 10, 0, 0)
            .single()
            .expect("valid utc");
        Self {
            now: Mutex::new(base),
        }
    }

    fn advance_secs(&self, secs: i64) {
        let mut guard = self.now.lock().expect("lock clock");
        *guard += ChronoDuration::seconds(secs);
    }
}

impl Clock for ManualTestClock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().expect("lock clock")
    }
}

#[derive(Clone)]
struct ScriptedHttpTurn {
    status: AxumStatusCode,
    body: Value,
}

impl ScriptedHttpTurn {
    fn ok(body: Value) -> Self {
        Self {
            status: AxumStatusCode::OK,
            body,
        }
    }

    fn error(status: AxumStatusCode, body: Value) -> Self {
        Self { status, body }
    }
}

type CapturedAnthropicHeaders = Arc<Mutex<Vec<(Option<String>, Option<String>, Option<String>)>>>;

struct MockAnthropicServer {
    base_url: String,
    captured_headers: CapturedAnthropicHeaders,
    captured_bodies: Arc<Mutex<Vec<Value>>>,
    call_count: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockAnthropicServer {
    async fn start(turns: Vec<ScriptedHttpTurn>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::from(turns)));
        let headers_cap = Arc::new(Mutex::new(Vec::new()));
        let bodies_cap = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));

        let q = Arc::clone(&queue);
        let h_cap = Arc::clone(&headers_cap);
        let b_cap = Arc::clone(&bodies_cap);
        let cnt = Arc::clone(&calls);

        let router = Router::new().route(
            "/v1/messages",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let q = Arc::clone(&q);
                let h_cap = Arc::clone(&h_cap);
                let b_cap = Arc::clone(&b_cap);
                let cnt = Arc::clone(&cnt);
                async move {
                    let api_key = headers
                        .get("x-api-key")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let version = headers
                        .get("anthropic-version")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    h_cap.lock().expect("lock").push((api_key, version, auth));
                    b_cap.lock().expect("lock").push(body);
                    cnt.fetch_add(1, Ordering::SeqCst);

                    let turn = q.lock().expect("lock").pop_front().unwrap_or_else(|| {
                        ScriptedHttpTurn::ok(anthropic_finish_response(
                            "toolu_fallback",
                            "diagnosed",
                            "默认 Anthropic 结案",
                        ))
                    });
                    (turn.status, Json(turn.body))
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock anthropic");
        let addr = listener.local_addr().expect("addr");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        Self {
            base_url: format!("http://{addr}/v1"),
            captured_headers: headers_cap,
            captured_bodies: bodies_cap,
            call_count: calls,
            task,
        }
    }
}

impl Drop for MockAnthropicServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct MockStatusOpenAiServer {
    base_url: String,
    captured_bodies: Arc<Mutex<Vec<Value>>>,
    call_count: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockStatusOpenAiServer {
    async fn start(turns: Vec<ScriptedHttpTurn>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::from(turns)));
        let bodies_cap = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));

        let q = Arc::clone(&queue);
        let b_cap = Arc::clone(&bodies_cap);
        let cnt = Arc::clone(&calls);

        let router = Router::new().route(
            "/v1/responses",
            post(move |Json(body): Json<Value>| {
                let q = Arc::clone(&q);
                let b_cap = Arc::clone(&b_cap);
                let cnt = Arc::clone(&cnt);
                async move {
                    b_cap.lock().expect("lock").push(body);
                    cnt.fetch_add(1, Ordering::SeqCst);
                    let turn = q.lock().expect("lock").pop_front().unwrap_or_else(|| {
                        ScriptedHttpTurn::ok(openai_finish_response(
                            "fallback-fin",
                            "diagnosed",
                            "默认结案",
                        ))
                    });
                    (turn.status, Json(turn.body))
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind status openai");
        let addr = listener.local_addr().expect("addr");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        Self {
            base_url: format!("http://{addr}/v1"),
            captured_bodies: bodies_cap,
            call_count: calls,
            task,
        }
    }
}

impl Drop for MockStatusOpenAiServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn anthropic_finish_response(call_id: &str, outcome: &str, summary: &str) -> Value {
    json!({
        "id": "msg_finish",
        "type": "message",
        "role": "assistant",
        "stop_reason": "tool_use",
        "content": [
            {
                "type": "thinking",
                "thinking": "HIDDEN_THOUGHT_FINISH_NEVER_LEAK"
            },
            {
                "type": "text",
                "text": "诊断完成，提交结案。"
            },
            {
                "type": "tool_use",
                "id": call_id,
                "name": "finish_ticket",
                "input": { "outcome": outcome, "summary": summary }
            }
        ],
        "usage": {
            "input_tokens": 100,
            "output_tokens": 40,
            "cache_read_input_tokens": 200,
            "cache_creation_input_tokens": 100
        }
    })
}

struct M3aModelSpec {
    profile_id: String,
    base_url: String,
    model: String,
    api_key: String,
    protocol: AiProtocol,
    capabilities: ModelCapabilities,
    pricing: ModelPricing,
}

struct M3aHarnessOptions {
    models: Vec<M3aModelSpec>,
    default_profile_id: String,
    default_reasoning_effort: Option<ReasoningEffort>,
    server_global_rules: PolicyRuleSet,
    limits: CircuitBreakerLimits,
    worker_config: WorkerConfig,
    clock: Arc<dyn Clock>,
    relay: Option<Arc<remoteops_application::RelayClient>>,
    extra_contexts: Vec<(ContextSourceKind, bool, Arc<dyn ContextProvider>)>,
}

struct M3aHarness {
    base_url: String,
    db_path: std::path::PathBuf,
    client: reqwest::Client,
    worker_handle: WorkerHandle,
    _temp_dir: TempDir,
    server_task: JoinHandle<()>,
    worker_runtime: Option<WorkerJoinHandle>,
}

impl M3aHarness {
    async fn start(opts: M3aHarnessOptions) -> Self {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let db_path = temp_dir.path().join("autopilot-m3a.sqlite3");
        let att_dir = temp_dir.path().join("attachments");

        let sqlite = Arc::new(SqliteTicketStore::open(&db_path).expect("sqlite"));
        let adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
        let store: Arc<dyn TicketStore> = Arc::clone(&adapter) as Arc<dyn TicketStore>;
        let catalog: Arc<dyn TicketCatalog> = Arc::clone(&adapter) as Arc<dyn TicketCatalog>;
        let attachments = Arc::new(DiskAttachmentStore::open(&att_dir).expect("attachments"));

        let (remote, relay_configured): (Arc<dyn RemoteExecutor>, bool) = match opts.relay {
            Some(client) => (Arc::new(RemoteOpsExecutor::new(client)), true),
            None => (Arc::new(UnavailableRemoteExecutor::new()), false),
        };

        let engine = Arc::new(AutopilotEngine::new(
            Arc::clone(&store),
            remote,
            Arc::clone(&opts.clock),
            None,
        ));

        let default_pid = ModelProfileId::new(&opts.default_profile_id).expect("default pid");
        let mut registered = HashSet::new();
        let mut model_catalog = Vec::new();
        for spec in opts.models {
            let pid = ModelProfileId::new(&spec.profile_id).expect("pid");
            let ai_client = Arc::new(
                AiClient::new(AiClientConfig {
                    base_url: spec.base_url,
                    model: spec.model.clone(),
                    bearer_token: spec.api_key,
                    protocol: spec.protocol,
                })
                .expect("ai client"),
            );
            let provider = Arc::new(RemoteOpsModelProvider::new(
                ai_client,
                RemoteOpsModelProviderConfig::new(
                    pid.clone(),
                    spec.capabilities.clone(),
                    spec.pricing,
                ),
                Arc::clone(&attachments) as Arc<dyn AttachmentLoader>,
            ));
            engine.register_model(provider as Arc<dyn ModelProvider>);
            registered.insert(pid.clone());
            let is_default = pid == default_pid;
            model_catalog.push(ModelCatalogEntry {
                profile_id: pid,
                model: spec.model,
                protocol: spec.protocol,
                capabilities: spec.capabilities,
                pricing: spec.pricing,
                is_default,
                default_reasoning_effort: is_default
                    .then_some(opts.default_reasoning_effort)
                    .flatten(),
            });
        }

        let mut ctx_reg = ContextRegistry::new();
        // 默认注册一个全局只读基线。
        let global_id = ContextSourceId::new("global-baseline").expect("g");
        let global_provider = Arc::new(MarkdownContextProvider::from_markdown(
            global_id.clone(),
            "全局基线",
            "全局只读基线策略",
            ContextScope::Global,
            Some(PolicyRuleSet {
                max_permission: PermissionLevel::ReadOnly,
                forbid_write_actions: true,
                forbid_gui_input: true,
                ..PolicyRuleSet::default()
            }),
            "# 全局基线\n只读诊断。",
        ));
        engine.register_context_provider(
            global_id,
            Arc::clone(&global_provider) as Arc<dyn ContextProvider>,
        );
        ctx_reg.register_with_metadata(
            ContextSourceKind::Markdown,
            global_provider.descriptor().clone(),
            true,
            global_provider,
        );

        for (kind, enabled, provider) in opts.extra_contexts {
            let desc = provider.describe().await.expect("describe");
            if enabled {
                engine.register_context_provider(desc.source_id.clone(), Arc::clone(&provider));
            }
            ctx_reg.register_with_metadata(kind, desc, enabled, provider);
        }

        let worker = AutopilotWorker::new(
            Arc::clone(&engine),
            Arc::clone(&store),
            Arc::clone(&catalog),
            opts.worker_config,
        );
        let worker_handle = worker.handle();
        let _ = worker.run_startup_recovery().await.expect("recovery");
        let worker_runtime = worker.spawn();

        let state = AppState {
            engine,
            store,
            catalog,
            worker: worker_handle.clone(),
            attachments,
            contexts: Arc::new(ctx_reg),
            clock: opts.clock,
            auth: BearerTokenAuth::from_token(TEST_API_TOKEN).expect("auth"),
            default_model_profile_id: default_pid,
            default_reasoning_effort: opts.default_reasoning_effort,
            registered_model_profiles: Arc::new(registered),
            model_catalog: Arc::new(model_catalog),
            server_global_rules: opts.server_global_rules,
            default_circuit_breaker_limits: opts.limits,
            relay_configured,
            allow_controlled_writes: false,
            notification_store: None,
            notification_registry: Arc::new(NotificationRegistry::new()),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
        let addr = listener.local_addr().expect("addr");
        let router = build_router(state);
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        Self {
            base_url: format!("http://{addr}"),
            db_path,
            client: reqwest::Client::new(),
            worker_handle,
            _temp_dir: temp_dir,
            server_task,
            worker_runtime: Some(worker_runtime),
        }
    }

    async fn wait_for_status(
        &self,
        ticket_id: &str,
        expected: TicketStatus,
        timeout: Duration,
    ) -> TicketDetailResponse {
        let deadline = Instant::now() + timeout;
        loop {
            let detail: TicketDetailResponse = self
                .client
                .get(format!("{}/api/v1/tickets/{ticket_id}", self.base_url))
                .header("Authorization", TestServerHarness::auth_header())
                .send()
                .await
                .expect("get detail")
                .json()
                .await
                .expect("json");
            if detail.ticket.status == expected {
                return detail;
            }
            assert!(
                Instant::now() < deadline,
                "等待工单 {ticket_id} 进入状态 {expected:?} 超时，当前状态为 {:?}",
                detail.ticket.status
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn shutdown(mut self) {
        self.server_task.abort();
        if let Some(rt) = self.worker_runtime.take() {
            rt.shutdown().await;
        }
    }
}

impl Drop for M3aHarness {
    fn drop(&mut self) {
        self.server_task.abort();
        self.worker_handle.shutdown();
    }
}

// ============================================================================
// 1. Anthropic 原生协议全链路（头校验 + 图文 + thinking 零泄露 + cache_creation 准确计费）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3a_e2e_01_anthropic_native_protocol_thinking_isolation_and_cache_creation_billing() {
    let mock_anthropic = MockAnthropicServer::start(vec![
        ScriptedHttpTurn::ok(json!({
            "id": "msg_turn_1",
            "type": "message",
            "role": "assistant",
            "stop_reason": "tool_use",
            "content": [
                {
                    "type": "thinking",
                    "thinking": "SENSITIVE_CHAIN_OF_THOUGHT_ALPHA_DO_NOT_LEAK"
                },
                {
                    "type": "redacted_thinking",
                    "data": "SENSITIVE_REDACTED_THOUGHT_BETA_DO_NOT_LEAK"
                },
                {
                    "type": "text",
                    "text": "收到截图，先读取全局基线背景。"
                },
                {
                    "type": "tool_use",
                    "id": "toolu_ctx_1",
                    "name": "context_bootstrap",
                    "input": { "source_id": "global-baseline" }
                }
            ],
            "usage": {
                "input_tokens": 200,
                "output_tokens": 100,
                "cache_read_input_tokens": 1_000,
                "cache_creation_input_tokens": 500
            }
        })),
        ScriptedHttpTurn::ok(anthropic_finish_response(
            "toolu_fin_2",
            "diagnosed",
            "已通过 Anthropic 原生协议完成图文与背景核查",
        )),
    ])
    .await;

    // 显式定价：input=3M, cache_read=0.3M, cache_creation=None(按 1.25x = 3.75M), output=15M
    // 第 1 轮：(200*3 + 1000*0.3 + 500*3.75 + 100*15) = 600 + 300 + 1875 + 1500 = 4275 micros
    // 第 2 轮：(100*3 + 200*0.3 + 100*3.75 + 40*15) = 300 + 60 + 375 + 600 = 1335 micros
    // 合计：5610 micros
    let dummy_key = "dummy-key-anthropic";
    let srv = M3aHarness::start(M3aHarnessOptions {
        models: vec![M3aModelSpec {
            profile_id: "claude-primary".to_owned(),
            base_url: mock_anthropic.base_url.clone(),
            model: "claude-3-7-sonnet-mock".to_owned(),
            api_key: dummy_key.to_owned(),
            protocol: AiProtocol::Anthropic,
            capabilities: ModelCapabilities {
                supports_vision: true,
                reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
                context_window_tokens: 200_000,
                data_scope: ModelDataScope::PrivateCloud,
            },
            pricing: ModelPricing {
                input_micros_per_million: 3_000_000,
                cached_input_micros_per_million: 300_000,
                cache_creation_input_micros_per_million: None,
                output_micros_per_million: 15_000_000,
            },
        }],
        default_profile_id: "claude-primary".to_owned(),
        default_reasoning_effort: Some(ReasoningEffort::High),
        server_global_rules: AppState::default_readonly_global_rules(),
        limits: CircuitBreakerLimits::new(15, 120_000, 10_000_000),
        worker_config: WorkerConfig::default(),
        clock: Arc::new(SystemClock),
        relay: None,
        extra_contexts: Vec::new(),
    })
    .await;

    let att: Value = srv
        .client
        .post(format!("{}/api/v1/attachments", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .header("Content-Type", "image/png")
        .body(SAMPLE_PNG_BYTES.to_vec())
        .send()
        .await
        .expect("upload")
        .json()
        .await
        .expect("json");
    let att_id = att["id"].as_str().expect("att id").to_owned();

    let created: TicketEnvelope = srv
        .client
        .post(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "prompt": "请使用 Anthropic 原生协议结合截图排查",
            "attachment_ids": [att_id]
        }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("json");
    let tid = created.ticket.ticket_id.to_string();

    let frames =
        collect_sse_frames(&srv.client, &srv.base_url, TEST_API_TOKEN, &tid, None, None).await;
    assert!(!frames.is_empty());

    // 1. 校验 Anthropic 请求头、图文输入、thinking 参数。
    assert_eq!(mock_anthropic.call_count.load(Ordering::SeqCst), 2);
    {
        let headers = mock_anthropic.captured_headers.lock().expect("lock");
        assert_eq!(headers.len(), 2);
        for (key, ver, auth) in headers.iter() {
            assert_eq!(key.as_deref(), Some(dummy_key));
            assert_eq!(ver.as_deref(), Some("2023-06-01"));
            assert!(auth.is_none());
        }
        let bodies = mock_anthropic.captured_bodies.lock().expect("lock");
        assert_eq!(bodies[0]["thinking"]["budget_tokens"], 4_096);
        assert!(bodies[0]["max_tokens"].as_u64().expect("max_tokens") >= 5_120);
        assert_eq!(bodies[0]["messages"][0]["content"][1]["type"], "image");
    }

    // 2. 校验缓存读取 + 缓存写入（1.25x 兜底）准确计费并落入 checkpoint.budget_spent。
    let detail = srv
        .wait_for_status(
            &tid,
            TicketStatus::Closed(CloseOutcome::Diagnosed),
            Duration::from_secs(5),
        )
        .await;
    let cp = detail.checkpoint.as_ref().expect("checkpoint");
    assert_eq!(cp.budget_spent.confirmed_cost_micros, 5_610);

    // 3. 断言隐藏思维链零泄露到工单详情、SSE 帧与 SQLite 文件。
    let detail_json = serde_json::to_string(&detail).expect("json");
    for marker in [
        "SENSITIVE_CHAIN_OF_THOUGHT_ALPHA",
        "SENSITIVE_REDACTED_THOUGHT_BETA",
        "HIDDEN_THOUGHT_FINISH_NEVER_LEAK",
    ] {
        assert!(!detail_json.contains(marker));
        for frame in &frames {
            assert!(!frame.raw_data.contains(marker));
        }
    }
    let sqlite_bytes = fs::read(&srv.db_path).expect("read sqlite");
    let sqlite_lossy = String::from_utf8_lossy(&sqlite_bytes);
    assert!(!sqlite_lossy.contains("SENSITIVE_CHAIN_OF_THOUGHT_ALPHA"));
    assert!(!sqlite_lossy.contains("SENSITIVE_REDACTED_THOUGHT_BETA"));

    srv.shutdown().await;
}

// ============================================================================
// 2. 多模型池目录脱敏与中途切模型安全门禁（视觉、禁外发、推理档位、合法切换续跑）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3a_e2e_02_multi_model_pool_catalog_and_switch_model_security_gates() {
    let primary_ai =
        MockStatusOpenAiServer::start(vec![ScriptedHttpTurn::ok(openai_tool_call_response(
            Some("请补充更多现场信息"),
            "ask-1",
            "request_user_info",
            &json!({ "prompt": "请补充错误码或切更高配模型" }).to_string(),
        ))])
        .await;
    let upgraded_ai = MockStatusOpenAiServer::start(vec![ScriptedHttpTurn::ok(
        openai_finish_response("fin-up", "diagnosed", "切换高配视觉模型后定位根因"),
    )])
    .await;

    let mut global_rules = AppState::default_readonly_global_rules();
    global_rules.forbid_external_data_egress = true;

    let srv = M3aHarness::start(M3aHarnessOptions {
        models: vec![
            M3aModelSpec {
                profile_id: "vision-base".to_owned(),
                base_url: primary_ai.base_url.clone(),
                model: "base-vision".to_owned(),
                api_key: "dummy-key-aaa".to_owned(),
                protocol: AiProtocol::Responses,
                capabilities: ModelCapabilities {
                    supports_vision: true,
                    reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
                    context_window_tokens: 64_000,
                    data_scope: ModelDataScope::PrivateCloud,
                },
                pricing: ModelPricing::default(),
            },
            M3aModelSpec {
                profile_id: "text-only".to_owned(),
                base_url: primary_ai.base_url.clone(),
                model: "plain-text".to_owned(),
                api_key: "dummy-key-bbb".to_owned(),
                protocol: AiProtocol::Responses,
                capabilities: ModelCapabilities {
                    supports_vision: false,
                    reasoning_efforts: vec![ReasoningEffort::Low],
                    context_window_tokens: 32_000,
                    data_scope: ModelDataScope::PrivateCloud,
                },
                pricing: ModelPricing::default(),
            },
            M3aModelSpec {
                profile_id: "public-cloud-vision".to_owned(),
                base_url: upgraded_ai.base_url.clone(),
                model: "public-vision".to_owned(),
                api_key: "dummy-key-ccc".to_owned(),
                protocol: AiProtocol::Responses,
                capabilities: ModelCapabilities {
                    supports_vision: true,
                    reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
                    context_window_tokens: 128_000,
                    data_scope: ModelDataScope::PublicCloud,
                },
                pricing: ModelPricing::default(),
            },
            M3aModelSpec {
                profile_id: "vision-pro".to_owned(),
                base_url: upgraded_ai.base_url.clone(),
                model: "pro-vision".to_owned(),
                api_key: "dummy-key-ddd".to_owned(),
                protocol: AiProtocol::Responses,
                capabilities: ModelCapabilities {
                    supports_vision: true,
                    reasoning_efforts: vec![
                        ReasoningEffort::Low,
                        ReasoningEffort::Medium,
                        ReasoningEffort::High,
                        ReasoningEffort::Max,
                    ],
                    context_window_tokens: 200_000,
                    data_scope: ModelDataScope::PrivateCloud,
                },
                pricing: ModelPricing::default(),
            },
        ],
        default_profile_id: "vision-base".to_owned(),
        default_reasoning_effort: Some(ReasoningEffort::Low),
        server_global_rules: global_rules,
        limits: CircuitBreakerLimits::new(15, 120_000, 10_000_000),
        worker_config: WorkerConfig::default(),
        clock: Arc::new(SystemClock),
        relay: None,
        extra_contexts: Vec::new(),
    })
    .await;

    // 1. GET /api/v1/models 脱敏返回目录且绝不含 api_key。
    let models_resp = srv
        .client
        .get(format!("{}/api/v1/models", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("get models");
    assert_eq!(models_resp.status(), StatusCode::OK);
    let raw_models_text = models_resp.text().await.expect("text");
    for secret in [
        "dummy-key-aaa",
        "dummy-key-bbb",
        "dummy-key-ccc",
        "dummy-key-ddd",
        "api_key",
    ] {
        assert!(!raw_models_text.contains(secret));
    }
    let catalog: ModelsCatalogResponse = serde_json::from_str(&raw_models_text).expect("parse");
    assert_eq!(catalog.models.len(), 4);

    // 2. 上传截图并验证建单前置门禁（无视觉 422、禁外发 403、不支持难度 422）。
    let att: Value = srv
        .client
        .post(format!("{}/api/v1/attachments", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .header("Content-Type", "image/png")
        .body(SAMPLE_PNG_BYTES.to_vec())
        .send()
        .await
        .expect("upload")
        .json()
        .await
        .expect("json");
    let att_id = att["id"].as_str().expect("att id").to_owned();

    let reject_no_vision = srv
        .client
        .post(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "prompt": "截图诊断",
            "attachment_ids": [att_id],
            "model_profile_id": "text-only"
        }))
        .send()
        .await
        .expect("no vision");
    assert_eq!(reject_no_vision.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let reject_egress = srv
        .client
        .post(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "prompt": "截图诊断",
            "attachment_ids": [att_id],
            "model_profile_id": "public-cloud-vision"
        }))
        .send()
        .await
        .expect("egress");
    assert_eq!(reject_egress.status(), StatusCode::FORBIDDEN);

    let reject_effort = srv
        .client
        .post(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "prompt": "截图诊断",
            "model_profile_id": "vision-base",
            "reasoning_effort": "max"
        }))
        .send()
        .await
        .expect("effort");
    assert_eq!(reject_effort.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 3. 合法建单，进入 Waiting(NeedInfo)。
    let created: TicketEnvelope = srv
        .client
        .post(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "prompt": "含截图排障",
            "attachment_ids": [att_id],
            "model_profile_id": "vision-base"
        }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("json");
    let tid = created.ticket.ticket_id.to_string();
    let waiting = srv
        .wait_for_status(
            &tid,
            TicketStatus::Waiting(WaitingReason::NeedInfo),
            Duration::from_secs(5),
        )
        .await;
    let rev_before = waiting.ticket.revision;

    // 4. 中途切模型门禁：无视觉 422、公有云 403、不支持难度 422，且均不改版本号。
    let sw_no_vision = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/model", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "model_profile_id": "text-only", "reasoning_effort": "low" }))
        .send()
        .await
        .expect("sw no vision");
    assert_eq!(sw_no_vision.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let sw_egress = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/model", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "model_profile_id": "public-cloud-vision", "reasoning_effort": "high" }))
        .send()
        .await
        .expect("sw egress");
    assert_eq!(sw_egress.status(), StatusCode::FORBIDDEN);

    let sw_bad_effort = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/model", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "model_profile_id": "vision-base", "reasoning_effort": "max" }))
        .send()
        .await
        .expect("sw bad effort");
    assert_eq!(sw_bad_effort.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let still_waiting: TicketDetailResponse = srv
        .client
        .get(format!("{}/api/v1/tickets/{tid}", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("detail")
        .json()
        .await
        .expect("json");
    assert_eq!(still_waiting.ticket.revision, rev_before);

    // 5. 合法切换至高配模型 vision-pro + max（Responses 安全归一化为 xhigh），唤醒并驱动完成结案。
    let sw_ok = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/model", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "model_profile_id": "vision-pro", "reasoning_effort": "max" }))
        .send()
        .await
        .expect("sw ok");
    assert_eq!(sw_ok.status(), StatusCode::OK);

    let closed = srv
        .wait_for_status(
            &tid,
            TicketStatus::Closed(CloseOutcome::Diagnosed),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        closed
            .checkpoint
            .as_ref()
            .and_then(|cp| cp.active_model_profile.as_ref())
            .map(ModelProfileId::as_str),
        Some("vision-pro")
    );
    {
        let pro_reqs = upgraded_ai.captured_bodies.lock().expect("lock");
        assert_eq!(pro_reqs.len(), 1);
        assert_eq!(pro_reqs[0]["reasoning"]["effort"], "xhigh");
    }

    srv.shutdown().await;
}

// ============================================================================
// 3. 熔断续杯 vs 换模型（绝不暗中续杯）vs 管理员总费用硬上限 409 Conflict
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3a_e2e_03_circuit_breaker_switch_model_vs_top_up_and_hard_cost_cap_409() {
    // 子场景 A：连续 3 次同错 -> Waiting(NeedInfo) -> POST /model 切换健康模型自动恢复 Running 结案。
    let failing_ai = MockStatusOpenAiServer::start(vec![
        ScriptedHttpTurn::error(
            AxumStatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "500-1"}),
        ),
        ScriptedHttpTurn::error(
            AxumStatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "500-2"}),
        ),
        ScriptedHttpTurn::error(
            AxumStatusCode::INTERNAL_SERVER_ERROR,
            json!({"error": "500-3"}),
        ),
    ])
    .await;
    let healthy_ai =
        MockStatusOpenAiServer::start(vec![ScriptedHttpTurn::ok(openai_finish_response(
            "ok-after-switch",
            "diagnosed",
            "切健康模型解除连击并完成诊断",
        ))])
        .await;

    let srv_a = M3aHarness::start(M3aHarnessOptions {
        models: vec![
            M3aModelSpec {
                profile_id: "flaky".to_owned(),
                base_url: failing_ai.base_url.clone(),
                model: "flaky-model".to_owned(),
                api_key: "dummy-flaky-key".to_owned(),
                protocol: AiProtocol::Responses,
                capabilities: ModelCapabilities {
                    supports_vision: false,
                    reasoning_efforts: vec![ReasoningEffort::Low],
                    context_window_tokens: 32_000,
                    data_scope: ModelDataScope::PrivateCloud,
                },
                pricing: ModelPricing::default(),
            },
            M3aModelSpec {
                profile_id: "healthy".to_owned(),
                base_url: healthy_ai.base_url.clone(),
                model: "healthy-model".to_owned(),
                api_key: "dummy-healthy-key".to_owned(),
                protocol: AiProtocol::Responses,
                capabilities: ModelCapabilities {
                    supports_vision: false,
                    reasoning_efforts: vec![ReasoningEffort::Low],
                    context_window_tokens: 32_000,
                    data_scope: ModelDataScope::PrivateCloud,
                },
                pricing: ModelPricing::default(),
            },
        ],
        default_profile_id: "flaky".to_owned(),
        default_reasoning_effort: None,
        server_global_rules: AppState::default_readonly_global_rules(),
        limits: CircuitBreakerLimits::new(10, 120_000, 10_000_000),
        worker_config: WorkerConfig::default(),
        clock: Arc::new(SystemClock),
        relay: None,
        extra_contexts: Vec::new(),
    })
    .await;

    let t_a: TicketEnvelope = srv_a
        .client
        .post(format!("{}/api/v1/tickets", srv_a.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "prompt": "触发连续同错熔断测试" }))
        .send()
        .await
        .expect("create a")
        .json()
        .await
        .expect("json");
    let tid_a = t_a.ticket.ticket_id.to_string();
    let paused_a = srv_a
        .wait_for_status(
            &tid_a,
            TicketStatus::Waiting(WaitingReason::NeedInfo),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        paused_a
            .checkpoint
            .as_ref()
            .expect("cp")
            .budget_spent
            .consecutive_same_error_count,
        3
    );

    let sw_a = srv_a
        .client
        .post(format!("{}/api/v1/tickets/{tid_a}/model", srv_a.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "model_profile_id": "healthy" }))
        .send()
        .await
        .expect("switch a");
    assert_eq!(sw_a.status(), StatusCode::OK);
    let _ = srv_a
        .wait_for_status(
            &tid_a,
            TicketStatus::Closed(CloseOutcome::Diagnosed),
            Duration::from_secs(5),
        )
        .await;
    srv_a.shutdown().await;

    // 子场景 B & C：单轮步数软上限 -> 切模型绝不暗中续杯 -> /top-up 正式续杯 -> 撞总费用硬上限 /top-up 返回 409。
    let step_ai = MockStatusOpenAiServer::start(vec![
        ScriptedHttpTurn::ok(openai_tool_call_response(
            None,
            "ctx-1",
            "context_bootstrap",
            &json!({ "source_id": "global-baseline" }).to_string(),
        )),
        ScriptedHttpTurn::ok(openai_tool_call_response(
            None,
            "ctx-2",
            "context_bootstrap",
            &json!({ "source_id": "global-baseline" }).to_string(),
        )),
    ])
    .await;
    let model2_ai = MockStatusOpenAiServer::start(vec![ScriptedHttpTurn::ok(
        openai_finish_response("fin-b", "diagnosed", "显式续杯后完成结案"),
    )])
    .await;

    // 定价：每轮 1200 input * 2M/1M + 100 output * 8M/1M = 2400 + 800 = 3200 micros。
    // 硬上限设 5_000 micros：第 1 轮 3200 micros 命中步数软上限(1步)；续杯后第 2 轮预估/实际超过 5000 撞硬上限！
    let pricing = ModelPricing {
        input_micros_per_million: 2_000_000,
        cached_input_micros_per_million: 500_000,
        cache_creation_input_micros_per_million: None,
        output_micros_per_million: 8_000_000,
    };
    let srv_b = M3aHarness::start(M3aHarnessOptions {
        models: vec![
            M3aModelSpec {
                profile_id: "m1".to_owned(),
                base_url: step_ai.base_url.clone(),
                model: "m1-mock".to_owned(),
                api_key: "dummy-m1-key".to_owned(),
                protocol: AiProtocol::Responses,
                capabilities: ModelCapabilities {
                    supports_vision: false,
                    reasoning_efforts: vec![ReasoningEffort::Low],
                    context_window_tokens: 32_000,
                    data_scope: ModelDataScope::PrivateCloud,
                },
                pricing,
            },
            M3aModelSpec {
                profile_id: "m2".to_owned(),
                base_url: model2_ai.base_url.clone(),
                model: "m2-mock".to_owned(),
                api_key: "dummy-m2-key".to_owned(),
                protocol: AiProtocol::Responses,
                capabilities: ModelCapabilities {
                    supports_vision: false,
                    reasoning_efforts: vec![ReasoningEffort::Low],
                    context_window_tokens: 32_000,
                    data_scope: ModelDataScope::PrivateCloud,
                },
                pricing,
            },
        ],
        default_profile_id: "m1".to_owned(),
        default_reasoning_effort: None,
        server_global_rules: AppState::default_readonly_global_rules(),
        limits: CircuitBreakerLimits::new(1, 120_000, 100_000),
        worker_config: WorkerConfig::default(),
        clock: Arc::new(SystemClock),
        relay: None,
        extra_contexts: Vec::new(),
    })
    .await;

    let t_b: TicketEnvelope = srv_b
        .client
        .post(format!("{}/api/v1/tickets", srv_b.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "prompt": "单轮步数软上限测试" }))
        .send()
        .await
        .expect("create b")
        .json()
        .await
        .expect("json");
    let tid_b = t_b.ticket.ticket_id.to_string();
    let paused_b = srv_b
        .wait_for_status(
            &tid_b,
            TicketStatus::Waiting(WaitingReason::BudgetTopUp),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        paused_b
            .checkpoint
            .as_ref()
            .expect("cp")
            .budget_spent
            .round_steps,
        1
    );

    // 1. 步数软上限时 POST /model 绝不得暗中续杯！
    let sw_b: TicketEnvelope = srv_b
        .client
        .post(format!("{}/api/v1/tickets/{tid_b}/model", srv_b.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "model_profile_id": "m2" }))
        .send()
        .await
        .expect("switch b")
        .json()
        .await
        .expect("json");
    assert_eq!(
        sw_b.ticket.status,
        TicketStatus::Waiting(WaitingReason::BudgetTopUp)
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        model2_ai.call_count.load(Ordering::SeqCst),
        0,
        "切模型不得暗中续杯唤醒执行新模型"
    );

    // 2. 显式调用 POST /top-up 后才正式续杯唤醒，由 m2 结案！
    let top_up_ok = srv_b
        .client
        .post(format!("{}/api/v1/tickets/{tid_b}/top-up", srv_b.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("top up");
    assert_eq!(top_up_ok.status(), StatusCode::OK);
    let _ = srv_b
        .wait_for_status(
            &tid_b,
            TicketStatus::Closed(CloseOutcome::Diagnosed),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(model2_ai.call_count.load(Ordering::SeqCst), 1);
    srv_b.shutdown().await;

    // 子场景 C：触及管理员总费用硬上限 -> POST /top-up 返回 409 Conflict (error = hard_cost_cap_exceeded)。
    let expensive_ai = MockStatusOpenAiServer::start(vec![ScriptedHttpTurn::ok(json!({
        "status": "completed",
        "output": [{
            "type": "function_call",
            "call_id": "ctx-exp",
            "name": "context_bootstrap",
            "arguments": r#"{"source_id":"global-baseline"}"#
        }],
        "usage": {
            "input_tokens": 10_000,
            "output_tokens": 5_000,
            "input_tokens_details": { "cached_tokens": 0 }
        }
    }))])
    .await;
    let srv_c = M3aHarness::start(M3aHarnessOptions {
        models: vec![M3aModelSpec {
            profile_id: "exp".to_owned(),
            base_url: expensive_ai.base_url.clone(),
            model: "exp-model".to_owned(),
            api_key: "dummy-exp-key".to_owned(),
            protocol: AiProtocol::Responses,
            capabilities: ModelCapabilities {
                supports_vision: false,
                reasoning_efforts: Vec::new(),
                context_window_tokens: 32_000,
                data_scope: ModelDataScope::PrivateCloud,
            },
            pricing: ModelPricing {
                input_micros_per_million: 2_000_000,
                cached_input_micros_per_million: 500_000,
                cache_creation_input_micros_per_million: None,
                output_micros_per_million: 1_000_000,
            },
        }],
        default_profile_id: "exp".to_owned(),
        default_reasoning_effort: None,
        server_global_rules: AppState::default_readonly_global_rules(),
        // 预估费用约 ~3_000 micros (< 10_000)，首轮实际返回 10_000*2 + 5_000*1 = 25_000 micros (>= 10_000) 落盘并硬停机。
        limits: CircuitBreakerLimits::new(10, 120_000, 10_000),
        worker_config: WorkerConfig::default(),
        clock: Arc::new(SystemClock),
        relay: None,
        extra_contexts: Vec::new(),
    })
    .await;

    let t_c: TicketEnvelope = srv_c
        .client
        .post(format!("{}/api/v1/tickets", srv_c.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "prompt": "hi" }))
        .send()
        .await
        .expect("create c")
        .json()
        .await
        .expect("json");
    let tid_c = t_c.ticket.ticket_id.to_string();
    let aborted_c = srv_c
        .wait_for_status(
            &tid_c,
            TicketStatus::Closed(CloseOutcome::Aborted),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        aborted_c
            .checkpoint
            .as_ref()
            .expect("cp")
            .budget_spent
            .confirmed_cost_micros,
        25_000
    );

    let top_up_hard = srv_c
        .client
        .post(format!("{}/api/v1/tickets/{tid_c}/top-up", srv_c.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("top up hard");
    assert_eq!(top_up_hard.status(), StatusCode::CONFLICT);
    let err_body: Value = top_up_hard.json().await.expect("err json");
    assert_eq!(err_body["error"], "hard_cost_cap_exceeded");

    srv_c.shutdown().await;
}

// ============================================================================
// 4. 目录背景库、JSON/TOML 结构化背景库与候选确认防越权闭环
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3a_e2e_04_directory_structured_contexts_and_candidate_confirmation_guard() {
    let kb_temp = tempfile::tempdir().expect("kb temp");
    let kb_dir = kb_temp.path().join("sensitive_local_runbooks_dir");
    fs::create_dir_all(kb_dir.join("ops")).expect("mkdir");
    fs::write(
        kb_dir.join("ops/pos-network.md"),
        "# 收银网络手册\n门店收银机异常时先核对 8080 端口与核心交换机状态：中文多字节验证内容。",
    )
    .expect("write md");
    fs::write(
        kb_dir.join("ops/pos-service.txt"),
        "收银进程监控：核对网关心跳。",
    )
    .expect("write txt");

    let json_path = kb_temp.path().join("sensitive_arch.json");
    fs::write(
        &json_path,
        r#"{"billing":{"port":9001,"owner":"计费组"},"gateway":{"port":8080}}"#,
    )
    .expect("write json");

    let toml_path = kb_temp.path().join("sensitive_inventory.toml");
    fs::write(
        &toml_path,
        "[inventory]\nregion = \"east-1\"\nnote = \"外围系统配置\"\n",
    )
    .expect("write toml");

    let dir_provider = Arc::new(
        DirectoryContextProvider::from_dir(
            ContextSourceId::new("project-dir-kb").expect("id"),
            "目录知识库",
            "门店运维目录",
            ContextScope::Project,
            None,
            &kb_dir,
            DirectoryContextLimits::default(),
        )
        .expect("dir provider"),
    );
    let json_provider = Arc::new(
        StructuredContextProvider::from_file(
            ContextSourceId::new("project-json-kb").expect("id"),
            "JSON 架构库",
            "服务端口映射",
            ContextScope::Project,
            None,
            &json_path,
        )
        .expect("json provider"),
    );
    let toml_provider = Arc::new(
        StructuredContextProvider::from_file(
            ContextSourceId::new("project-toml-kb").expect("id"),
            "TOML 资产库",
            "未入候选的第三项目",
            ContextScope::Project,
            None,
            &toml_path,
        )
        .expect("toml provider"),
    );
    let disabled_provider = Arc::new(MarkdownContextProvider::from_markdown(
        ContextSourceId::new("project-disabled").expect("id"),
        "禁用项目",
        "",
        ContextScope::Project,
        None,
        "# 禁用",
    ));

    let mock_ai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            Some("命中两个候选项目，请确认归属"),
            "c-ask-ctx",
            "request_context_selection",
            &json!({ "prompt": "请确认是目录知识库还是 JSON 架构库" }).to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "c-search",
            "context_search",
            &json!({ "source_id": "project-dir-kb", "query": "收银", "limit": 1 }).to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "c-read",
            "context_read",
            &json!({ "source_id": "project-dir-kb", "doc_ref": "ops/pos-network.md", "max_chars": 24 })
                .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "c-fin",
            "diagnosed",
            "已确认项目归属并完成目录背景库检索与中文分段读取",
        )),
    ])
    .await;

    let srv = M3aHarness::start(M3aHarnessOptions {
        models: vec![M3aModelSpec {
            profile_id: "default".to_owned(),
            base_url: mock_ai.base_url.clone(),
            model: "gpt-4.1-mock".to_owned(),
            api_key: "dummy-ctx-model-key".to_owned(),
            protocol: AiProtocol::Responses,
            capabilities: ModelCapabilities {
                supports_vision: true,
                reasoning_efforts: vec![ReasoningEffort::Low],
                context_window_tokens: 128_000,
                data_scope: ModelDataScope::PrivateCloud,
            },
            pricing: ModelPricing::default(),
        }],
        default_profile_id: "default".to_owned(),
        default_reasoning_effort: None,
        server_global_rules: AppState::default_readonly_global_rules(),
        limits: CircuitBreakerLimits::new(15, 120_000, 10_000_000),
        worker_config: WorkerConfig::default(),
        clock: Arc::new(SystemClock),
        relay: None,
        extra_contexts: vec![
            (ContextSourceKind::Directory, true, dir_provider),
            (ContextSourceKind::Structured, true, json_provider),
            (ContextSourceKind::Structured, true, toml_provider),
            (ContextSourceKind::Markdown, false, disabled_provider),
        ],
    })
    .await;

    // 1. GET /api/v1/contexts 脱敏目录，绝不含本地路径。
    let ctx_resp = srv
        .client
        .get(format!("{}/api/v1/contexts", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("get contexts");
    assert_eq!(ctx_resp.status(), StatusCode::OK);
    let raw_ctx_text = ctx_resp.text().await.expect("text");
    assert!(!raw_ctx_text.contains("sensitive_local_runbooks_dir"));
    assert!(!raw_ctx_text.contains("sensitive_arch.json"));
    assert!(!raw_ctx_text.contains("sensitive_inventory.toml"));
    let parsed_ctx: ContextsCatalogResponse = serde_json::from_str(&raw_ctx_text).expect("parse");
    assert_eq!(parsed_ctx.contexts.len(), 5);

    // 2. 建单互斥校验与超 10 候选拒绝。
    let conflict_create = srv
        .client
        .post(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "prompt": "互斥测试",
            "selected_context_sources": ["project-dir-kb"],
            "candidate_context_sources": ["project-json-kb"]
        }))
        .send()
        .await
        .expect("conflict");
    assert_eq!(conflict_create.status(), StatusCode::BAD_REQUEST);

    // 3. 多背景候选建单 -> Waiting(NeedContextSelection)。
    let created: TicketEnvelope = srv
        .client
        .post(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "prompt": "收银机端口 8080 告警，请识别归属项目",
            "candidate_context_sources": ["project-dir-kb", "project-json-kb"]
        }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("json");
    let tid = created.ticket.ticket_id.to_string();
    let _ = srv
        .wait_for_status(
            &tid,
            TicketStatus::Waiting(WaitingReason::NeedContextSelection),
            Duration::from_secs(5),
        )
        .await;

    // 4. POST /context 拒绝非候选 ID (403)、禁用 ID (400)、全局 ID (400)。
    let reject_outside = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/context", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "selected_context_sources": ["project-toml-kb"] }))
        .send()
        .await
        .expect("outside");
    assert_eq!(reject_outside.status(), StatusCode::FORBIDDEN);

    let reject_disabled = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/context", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "selected_context_sources": ["project-disabled"] }))
        .send()
        .await
        .expect("disabled");
    assert_eq!(reject_disabled.status(), StatusCode::BAD_REQUEST);

    let reject_global = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/context", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "selected_context_sources": ["global-baseline"] }))
        .send()
        .await
        .expect("global");
    assert_eq!(reject_global.status(), StatusCode::BAD_REQUEST);

    // 5. 提交合法候选 ID -> 唤醒并检索目录背景库后结案。
    let ok_confirm = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/context", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "selected_context_sources": ["project-dir-kb"] }))
        .send()
        .await
        .expect("confirm ok");
    assert_eq!(ok_confirm.status(), StatusCode::OK);

    let closed = srv
        .wait_for_status(
            &tid,
            TicketStatus::Closed(CloseOutcome::Diagnosed),
            Duration::from_secs(5),
        )
        .await;
    assert!(
        closed
            .checkpoint
            .as_ref()
            .expect("cp")
            .context_refs
            .iter()
            .any(|r| r.source_id.as_str() == "project-dir-kb")
    );

    srv.shutdown().await;
}

// ============================================================================
// 5. 长等待(>90s)自动释放 + 目标设备不匹配拦截 + 原设备新控制码续跑结案
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3a_e2e_05_long_wait_auto_release_target_mismatch_guard_and_new_code_resume() {
    let relay = LoopbackTestRelay::start(31).await;
    let orig_agent_1 = MockAgentEntry::online("store-orig-05");
    // 同一台设备的第二个控制码：保留相同 agent_instance_id，模拟重新发放的会话控制码。
    let mut orig_agent_2 = orig_agent_1.clone();
    orig_agent_2.session_id = SessionId::new();
    let other_agent = MockAgentEntry::online("store-wrong-machine-99");

    let code_orig_1 = "k7m-2p9-x4q";
    let code_other = "p9q-5t2-z8k";
    let code_orig_2 = "m4n-8r3-v2w";
    relay.state.register_code(code_orig_1, orig_agent_1);
    relay.state.register_code(code_other, other_agent);
    relay.state.register_code(code_orig_2, orig_agent_2);
    let relay_client = relay.connect_client().await;

    let clock = Arc::new(ManualTestClock::fixed());
    let mock_ai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            Some("先建立只读连接读取主机名"),
            "ro-1",
            "remote_action",
            &json!({
                "kind": "read_only",
                "tool_name": "run_readonly_command",
                "arguments": { "shell": "system", "command": "hostname" },
                "summary": "首次只读查主机名"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            Some("请现场同事确认告警时间"),
            "ask-wait",
            "request_user_info",
            &json!({ "prompt": "请告知告警发生时间" }).to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            Some("收到回复，再次只读复核宿主能力"),
            "ro-2",
            "remote_action",
            &json!({
                "kind": "read_only",
                "tool_name": "describe_host_capabilities",
                "arguments": {},
                "summary": "换码续跑后只读复核"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "fin-5",
            "diagnosed",
            "长等待释放后原机换码续跑并完成诊断",
        )),
    ])
    .await;

    let srv = M3aHarness::start(M3aHarnessOptions {
        models: vec![M3aModelSpec {
            profile_id: "default".to_owned(),
            base_url: mock_ai.base_url.clone(),
            model: "gpt-4.1-mock".to_owned(),
            api_key: "dummy-longwait-key".to_owned(),
            protocol: AiProtocol::Responses,
            capabilities: ModelCapabilities {
                supports_vision: false,
                reasoning_efforts: vec![ReasoningEffort::Low],
                context_window_tokens: 128_000,
                data_scope: ModelDataScope::PrivateCloud,
            },
            pricing: ModelPricing::default(),
        }],
        default_profile_id: "default".to_owned(),
        default_reasoning_effort: None,
        server_global_rules: AppState::default_readonly_global_rules(),
        limits: CircuitBreakerLimits::new(20, 120_000, 10_000_000),
        worker_config: WorkerConfig {
            short_wait_threshold_ms: 90_000,
            wait_sweep_interval: Duration::from_millis(40),
            fallback_scan_interval: Duration::from_mins(1),
            ..WorkerConfig::default()
        },
        clock: Arc::clone(&clock) as Arc<dyn Clock>,
        relay: Some(relay_client),
        extra_contexts: Vec::new(),
    })
    .await;

    // 1. 建单带原设备码 1 -> 执行首次只读命令后进入 Waiting(NeedInfo)，会话保持 Active。
    let created: TicketEnvelope = srv
        .client
        .post(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "prompt": "现场收银机间歇异常",
            "access_code": code_orig_1
        }))
        .send()
        .await
        .expect("create")
        .json()
        .await
        .expect("json");
    let tid = created.ticket.ticket_id.to_string();
    let waiting = srv
        .wait_for_status(
            &tid,
            TicketStatus::Waiting(WaitingReason::NeedInfo),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(waiting.remote_session.status, RemoteSessionStatus::Active);
    let orig_device_id = waiting
        .checkpoint
        .as_ref()
        .and_then(|cp| cp.target_device_id.clone())
        .expect("bound target device");

    // 2. 推进模拟时钟 +30s（< 90s）：仍保活不释放。
    clock.advance_secs(30);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(relay.state.release_count.load(Ordering::SeqCst), 0);

    // 3. 再推进模拟时钟 +70s（累计 100s > 90s）：Worker 巡检自动释放远端会话并保留 target_device_id。
    clock.advance_secs(70);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let d: TicketDetailResponse = srv
            .client
            .get(format!("{}/api/v1/tickets/{tid}", srv.base_url))
            .header("Authorization", TestServerHarness::auth_header())
            .send()
            .await
            .expect("detail")
            .json()
            .await
            .expect("json");
        if d.remote_session.status == RemoteSessionStatus::None {
            assert_eq!(
                d.checkpoint
                    .as_ref()
                    .and_then(|cp| cp.target_device_id.clone()),
                Some(orig_device_id.clone()),
                "长等待释放后必须保留原 target_device_id 以防后续换码连错机"
            );
            break;
        }
        assert!(Instant::now() < deadline, "等待长等待自动释放超时");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(relay.state.release_count.load(Ordering::SeqCst), 1);

    // 4. 用户回复信息唤醒 -> 模型发起第二次只读动作 -> 因会话已释放且无新码转 Waiting(NeedAccessCode)。
    let reply_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/reply", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "text": "告警发生在 10:05" }))
        .send()
        .await
        .expect("reply");
    assert_eq!(reply_resp.status(), StatusCode::OK);
    let _ = srv
        .wait_for_status(
            &tid,
            TicketStatus::Waiting(WaitingReason::NeedAccessCode),
            Duration::from_secs(5),
        )
        .await;

    // 5. 提交另一台机器的控制码 -> 触发目标不匹配拦截，绝不在错误机器执行命令，退回 Waiting(NeedAccessCode)。
    let wrong_code_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/access-code", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "access_code": code_other }))
        .send()
        .await
        .expect("wrong code");
    assert_eq!(wrong_code_resp.status(), StatusCode::OK);
    let after_wrong = srv
        .wait_for_status(
            &tid,
            TicketStatus::Waiting(WaitingReason::NeedAccessCode),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(after_wrong.remote_session.status, RemoteSessionStatus::None);
    assert_eq!(
        relay.state.execute_count.load(Ordering::SeqCst),
        1,
        "目标设备不匹配时绝不可在错误机器执行任何命令"
    );

    // 6. 提交原设备新控制码 -> 成功重连并完成第二次只读命令后结案！
    let right_code_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/access-code", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "access_code": code_orig_2 }))
        .send()
        .await
        .expect("right code");
    assert_eq!(right_code_resp.status(), StatusCode::OK);
    let _ = srv
        .wait_for_status(
            &tid,
            TicketStatus::Closed(CloseOutcome::Diagnosed),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(relay.state.execute_count.load(Ordering::SeqCst), 2);
    assert!(relay.state.release_count.load(Ordering::SeqCst) >= 2);

    srv.shutdown().await;
}

// ============================================================================
// 6. 全链路脱敏与零泄露扫描（Debug / HTTP / 错误响应 / SSE / SQLite）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3a_e2e_06_zero_leak_audit_across_debug_http_sse_and_sqlite() {
    let secret_api_key = "dummy-audit-aaaa";
    let secret_access_code = "z3k-9w4-n7m";
    let secret_folder_name = "ultra_private_local_kb_folder_99";

    let kb_temp = tempfile::tempdir().expect("temp");
    let secret_dir = kb_temp.path().join(secret_folder_name);
    fs::create_dir_all(&secret_dir).expect("mkdir");
    fs::write(secret_dir.join("guide.md"), "# 排查手册\n只读诊断。").expect("write");

    // 1. Debug 输出脱敏扫描。
    let cfg = ServerConfig {
        db_path: kb_temp.path().join("db.sqlite3"),
        attachments_dir: kb_temp.path().join("att"),
        listen_addr: "127.0.0.1:8787".to_owned(),
        allow_non_loopback: false,
        allow_controlled_writes: false,
        api_token: TEST_API_TOKEN.to_owned(),
        model: None,
        models: vec![ModelServerConfig {
            profile_id: "audit-model".to_owned(),
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            model: "audit-mock".to_owned(),
            api_key: secret_api_key.to_owned(),
            protocol: AiProtocol::Anthropic,
            supports_vision: false,
            reasoning_efforts: vec![ReasoningEffort::Low],
            context_window_tokens: 32_000,
            data_scope: ModelDataScope::PrivateCloud,
            pricing: ModelPricing::default(),
            cache_creation_input_micros_per_million: None,
        }],
        default_model_profile_id: Some("audit-model".to_owned()),
        default_reasoning_effort: Some(ReasoningEffort::Low),
        relay: None,
        context_sources: Vec::new(),
        notifications: remoteops_autopilot_server::NotificationsConfig::default(),
        web_dir: None,
    };
    let cfg_debug = format!("{cfg:?}");
    assert!(!cfg_debug.contains(secret_api_key));
    assert!(!cfg_debug.contains(TEST_API_TOKEN));

    let create_req_debug = format!(
        "{:?}",
        serde_json::from_value::<CreateTicketHttpRequest>(json!({
            "prompt": "审计",
            "access_code": secret_access_code
        }))
        .expect("parse")
    );
    assert!(!create_req_debug.contains(secret_access_code));
    let code_req_debug = format!(
        "{:?}",
        serde_json::from_value::<SubmitAccessCodeHttpRequest>(json!({
            "access_code": secret_access_code
        }))
        .expect("parse")
    );
    assert!(!code_req_debug.contains(secret_access_code));

    // 2. 启动带目录背景与 Anthropic 协议的服务，收集所有 HTTP / 错误 / SSE / SQLite 字节。
    let mock_anthropic = MockAnthropicServer::start(vec![ScriptedHttpTurn::ok(
        anthropic_finish_response("fin-audit", "diagnosed", "脱敏审计结案"),
    )])
    .await;
    let dir_provider = Arc::new(
        DirectoryContextProvider::from_dir(
            ContextSourceId::new("project-audit-dir").expect("id"),
            "审计目录背景",
            "脱敏测试",
            ContextScope::Project,
            None,
            &secret_dir,
            DirectoryContextLimits::default(),
        )
        .expect("dir"),
    );

    let srv = M3aHarness::start(M3aHarnessOptions {
        models: vec![M3aModelSpec {
            profile_id: "audit-model".to_owned(),
            base_url: mock_anthropic.base_url.clone(),
            model: "claude-audit".to_owned(),
            api_key: secret_api_key.to_owned(),
            protocol: AiProtocol::Anthropic,
            capabilities: ModelCapabilities {
                supports_vision: false,
                reasoning_efforts: vec![ReasoningEffort::Low],
                context_window_tokens: 32_000,
                data_scope: ModelDataScope::PrivateCloud,
            },
            pricing: ModelPricing::default(),
        }],
        default_profile_id: "audit-model".to_owned(),
        default_reasoning_effort: Some(ReasoningEffort::Low),
        server_global_rules: AppState::default_readonly_global_rules(),
        limits: CircuitBreakerLimits::new(10, 120_000, 10_000_000),
        worker_config: WorkerConfig::default(),
        clock: Arc::new(SystemClock),
        relay: None,
        extra_contexts: vec![(ContextSourceKind::Directory, true, dir_provider)],
    })
    .await;

    let models_body = srv
        .client
        .get(format!("{}/api/v1/models", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("models")
        .text()
        .await
        .expect("text");
    let contexts_body = srv
        .client
        .get(format!("{}/api/v1/contexts", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("contexts")
        .text()
        .await
        .expect("text");

    let created_resp = srv
        .client
        .post(format!("{}/api/v1/tickets", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({
            "prompt": "执行脱敏审计测试",
            "selected_context_sources": ["project-audit-dir"],
            "access_code": secret_access_code
        }))
        .send()
        .await
        .expect("create");
    let created_body = created_resp.text().await.expect("text");
    let envelope: TicketEnvelope = serde_json::from_str(&created_body).expect("envelope");
    let tid = envelope.ticket.ticket_id.to_string();

    let frames =
        collect_sse_frames(&srv.client, &srv.base_url, TEST_API_TOKEN, &tid, None, None).await;
    let detail_body = srv
        .client
        .get(format!("{}/api/v1/tickets/{tid}", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .send()
        .await
        .expect("detail")
        .text()
        .await
        .expect("text");

    // 故意触发一个 422/409 错误响应也纳入扫描。
    let err_body = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/model", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "model_profile_id": "audit-model", "reasoning_effort": "max" }))
        .send()
        .await
        .expect("err")
        .text()
        .await
        .expect("text");

    let sqlite_bytes = fs::read(&srv.db_path).expect("read sqlite");
    let sqlite_lossy = String::from_utf8_lossy(&sqlite_bytes);

    let mut surfaces = vec![
        ("GET /models", models_body),
        ("GET /contexts", contexts_body),
        ("POST /tickets", created_body),
        ("GET /tickets/{id}", detail_body),
        ("ERROR /model", err_body),
        ("SQLite", sqlite_lossy.into_owned()),
    ];
    for frame in frames {
        surfaces.push(("SSE", frame.raw_data));
    }

    for (surface, content) in surfaces {
        for forbidden in [secret_api_key, secret_access_code, secret_folder_name] {
            assert!(
                !content.contains(forbidden),
                "在 {surface} 中检测到敏感信息泄露：{forbidden}"
            );
        }
    }

    srv.shutdown().await;
}
