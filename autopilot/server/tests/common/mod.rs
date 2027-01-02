//! `remoteops-autopilot-server` 离线端到端测试共享夹具：
//! - 环回 TLS `WireMessage` 测试 Relay（零公网依赖）；
//! - 脚本化本地 Axum Mock `OpenAI` 服务（支持延迟与请求捕获）；
//! - 真实 HTTP + SSE 嵌入式服务端测试实例与 SSE 帧解析器。
#![allow(dead_code)]

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Json, Router, routing::post};
use chrono::Utc;
use rcgen::{CertificateParams, DnType, KeyPair, SanType};
use remoteops_ai::{AiClient, AiClientConfig, AiProtocol};
use remoteops_application::{ControllerKind, RelayClient, RelayClientConfig};
use remoteops_autopilot_core::{
    AutopilotEngine, CircuitBreakerLimits, ContextScope, ContextSourceId, ModelCapabilities,
    ModelDataScope, ModelProfileId, ModelProvider, PolicyRuleSet, ReasoningEffort, RemoteExecutor,
    SystemClock, TicketCatalog, TicketEvent, TicketStore,
};
use remoteops_autopilot_notify::NotificationRegistry;
use remoteops_autopilot_remoteops::{
    AttachmentLoader, ModelPricing, RemoteOpsExecutor, RemoteOpsModelProvider,
    RemoteOpsModelProviderConfig,
};
use remoteops_autopilot_server::{
    AppState, BearerTokenAuth, ContextRegistry, ContextSourceKind, DiskAttachmentStore,
    MarkdownContextProvider, ModelCatalogEntry, build_router,
};
use remoteops_autopilot_sqlite::SqliteTicketStore;
use remoteops_autopilot_worker::{
    AutopilotWorker, BlockingTicketStoreAdapter, UnavailableRemoteExecutor, WorkerConfig,
    WorkerHandle, WorkerJoinHandle,
};
use remoteops_domain::{
    AccessCode, AgentInstanceId, Capability, CapabilitySet, ConnectionDescriptor, ConnectionState,
    ControllerInstanceId, ControllerOwnerId, EnvironmentProfile, PermissionMode, RemoteOperation,
    SessionId, SessionRole,
};
use remoteops_protocol::{
    BRIDGE_PROTOCOL_VERSION, ClientHello, ControlSource, ControlStateResult, ControllerControlMode,
    PROTOCOL_VERSION, PairResult, PairingErrorCode, ReleaseSessionResult, RemoteResponse,
    SessionControlState, TlsServerConfig, WireMessage, accept_tls, read_frame, write_frame,
};
use rustls::{
    ServerConfig as RustlsServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

pub const TEST_API_TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaa";
pub const SAMPLE_PNG_BYTES: &[u8] =
    b"\x89PNG\r\n\x1a\nAUTOPILOT_M2B_E2E_UNIQUE_PNG_SCREENSHOT_PAYLOAD_BYTES_2027";

/// 单轮脚本化 Mock `OpenAI` 响应。
#[derive(Clone)]
pub struct ScriptedOpenAiTurn {
    pub delay: Duration,
    pub body: Value,
}

impl ScriptedOpenAiTurn {
    pub fn immediate(body: Value) -> Self {
        Self {
            delay: Duration::ZERO,
            body,
        }
    }

    pub fn delayed(delay: Duration, body: Value) -> Self {
        Self { delay, body }
    }
}

/// 本地 Axum Mock `OpenAI` `/v1/responses` 服务。
pub struct MockOpenAiServer {
    pub base_url: String,
    pub captured_requests: Arc<Mutex<Vec<Value>>>,
    pub call_count: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockOpenAiServer {
    pub async fn start(turns: Vec<ScriptedOpenAiTurn>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::from(turns)));
        let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
        let calls = Arc::new(AtomicUsize::new(0));

        let q = Arc::clone(&queue);
        let cap = Arc::clone(&captured);
        let cnt = Arc::clone(&calls);

        let router = Router::new().route(
            "/v1/responses",
            post(move |Json(body): Json<Value>| {
                let q = Arc::clone(&q);
                let cap = Arc::clone(&cap);
                let cnt = Arc::clone(&cnt);
                async move {
                    cap.lock().expect("lock").push(body);
                    cnt.fetch_add(1, Ordering::SeqCst);
                    let turn = q.lock().expect("lock").pop_front().unwrap_or_else(|| {
                        ScriptedOpenAiTurn::immediate(openai_finish_response(
                            "fallback-finish",
                            "diagnosed",
                            "默认结案",
                        ))
                    });
                    if !turn.delay.is_zero() {
                        tokio::time::sleep(turn.delay).await;
                    }
                    Json(turn.body)
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock ai");
        let addr = listener.local_addr().expect("local addr");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        Self {
            base_url: format!("http://{addr}/v1"),
            captured_requests: captured,
            call_count: calls,
            task,
        }
    }
}

impl Drop for MockOpenAiServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn openai_tool_call_response(
    text: Option<&str>,
    call_id: &str,
    name: &str,
    arguments_json: &str,
) -> Value {
    let mut output = Vec::new();
    if let Some(t) = text {
        output.push(json!({
            "type": "message",
            "content": [{"type": "output_text", "text": t}]
        }));
    }
    output.push(json!({
        "type": "function_call",
        "call_id": call_id,
        "name": name,
        "arguments": arguments_json
    }));
    json!({
        "status": "completed",
        "output": output,
        "usage": {
            "input_tokens": 1200,
            "output_tokens": 100,
            "input_tokens_details": { "cached_tokens": 0 }
        }
    })
}

pub fn openai_finish_response(call_id: &str, outcome: &str, summary: &str) -> Value {
    let args = json!({ "outcome": outcome, "summary": summary }).to_string();
    openai_tool_call_response(None, call_id, "finish_ticket", &args)
}

/// 环回测试 Relay 中登记的模拟 Agent。
#[derive(Clone, Debug)]
pub struct MockAgentEntry {
    pub session_id: SessionId,
    pub agent_instance_id: AgentInstanceId,
    pub hostname: String,
    pub operating_system: String,
    pub role: SessionRole,
    pub state: ConnectionState,
}

impl MockAgentEntry {
    pub fn online(hostname: &str) -> Self {
        Self {
            session_id: SessionId::new(),
            agent_instance_id: AgentInstanceId::new(),
            hostname: hostname.to_owned(),
            operating_system: "Linux 6.8 (mock)".to_owned(),
            role: SessionRole::AiReadOnly,
            state: ConnectionState::Online,
        }
    }

    fn to_descriptor(&self) -> ConnectionDescriptor {
        let capabilities = CapabilitySet::new([
            Capability::Cmd,
            Capability::PowerShell,
            Capability::WindowsPowerShell,
            Capability::FileTransfer,
        ]);
        let mut env = EnvironmentProfile::empty();
        env.protocol_version = PROTOCOL_VERSION;
        ConnectionDescriptor {
            session_id: self.session_id,
            agent_instance_id: self.agent_instance_id,
            display_index: 1,
            alias: None,
            hostname: self.hostname.clone(),
            operating_system: self.operating_system.clone(),
            capabilities,
            environment: env,
            credential_encryption_public_key: String::new(),
            credential_encryption_key_id: String::new(),
            target_context: None,
            state: self.state,
            role: self.role,
            permission_mode: PermissionMode::ReadOnly,
            updated_at: Utc::now(),
            mac_address: None,
        }
    }
}

pub struct MockRelayState {
    pub agents_by_code: Mutex<HashMap<AccessCode, MockAgentEntry>>,
    pub controller_generation: AtomicU64,
    pub pair_count: AtomicUsize,
    pub execute_count: AtomicUsize,
    pub emergency_stop_count: AtomicUsize,
    pub release_count: AtomicUsize,
}

impl MockRelayState {
    fn new(initial_generation: u64) -> Self {
        Self {
            agents_by_code: Mutex::new(HashMap::new()),
            controller_generation: AtomicU64::new(initial_generation),
            pair_count: AtomicUsize::new(0),
            execute_count: AtomicUsize::new(0),
            emergency_stop_count: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
        }
    }

    pub fn register_code(&self, raw_code: &str, entry: MockAgentEntry) {
        let code = AccessCode::parse(raw_code).expect("valid test access code");
        self.agents_by_code
            .lock()
            .expect("lock")
            .insert(code, entry);
    }
}

pub struct LoopbackTestRelay {
    pub addr: SocketAddr,
    pub cert_path: PathBuf,
    pub state: Arc<MockRelayState>,
    _temp_dir: TempDir,
    server_task: JoinHandle<()>,
}

impl LoopbackTestRelay {
    pub async fn start(initial_generation: u64) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let (cert_der, key_der, cert_pem) = generate_loopback_cert();
        let cert_path = temp_dir.path().join("relay-ca.pem");
        std::fs::write(&cert_path, cert_pem).expect("write cert");

        let server_cfg = RustlsServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .expect("tls cfg");
        let tls_server = TlsServerConfig {
            inner: Arc::new(server_cfg),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind relay");
        let addr = listener.local_addr().expect("addr");
        let state = Arc::new(MockRelayState::new(initial_generation));
        let loop_state = Arc::clone(&state);

        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let tls = tls_server.clone();
                let st = Arc::clone(&loop_state);
                tokio::spawn(async move {
                    let Ok(tls_stream) = accept_tls(stream, &tls).await else {
                        return;
                    };
                    handle_relay_conn(tls_stream, st).await;
                });
            }
        });

        Self {
            addr,
            cert_path,
            state,
            _temp_dir: temp_dir,
            server_task,
        }
    }

    pub async fn connect_client(&self) -> Arc<RelayClient> {
        let client = RelayClient::connect(
            RelayClientConfig {
                relay_address: self.addr.to_string(),
                server_name: "127.0.0.1".to_owned(),
                ca_certificate: Some(self.cert_path.clone()),
                tls_fingerprint: None,
                audit_log: None,
                controller_kind: ControllerKind::Ai,
                owner_id: ControllerOwnerId::new(),
                permission_mode: PermissionMode::ReadOnly,
                authentication_token: "b".repeat(36),
                reconnect_delay: Duration::from_millis(50),
            },
            ControllerInstanceId::new(),
        )
        .await
        .expect("connect relay");
        client
            .wait_until_connected(Duration::from_secs(5))
            .await
            .expect("handshake");
        Arc::new(client)
    }
}

impl Drop for LoopbackTestRelay {
    fn drop(&mut self) {
        self.server_task.abort();
    }
}

async fn handle_relay_conn(
    tls_stream: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    state: Arc<MockRelayState>,
) {
    let (mut reader, mut writer) = tokio::io::split(tls_stream);
    let Ok(WireMessage::Hello(ClientHello::Controller(hello))) =
        read_frame::<WireMessage, _>(&mut reader).await
    else {
        return;
    };
    let controller_id = hello.controller_instance_id;
    let welcome = WireMessage::ControllerWelcome {
        release_catalog: None,
        test_pairing_supported: true,
        bridge_protocol_version: Some(BRIDGE_PROTOCOL_VERSION),
        tcp_forward_version: None,
        desktop_version: None,
        protocol_version: PROTOCOL_VERSION,
        resource_tools_schema_version: Some(1),
        tool_center_schema_version: None,
        tool_feedback_schema_version: None,
        global_guide: None,
    };
    if write_frame(&mut writer, &welcome).await.is_err() {
        return;
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<WireMessage>();
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if write_frame(&mut writer, &msg).await.is_err() {
                break;
            }
        }
    });

    while let Ok(message) = read_frame::<WireMessage, _>(&mut reader).await {
        dispatch_relay_message(message, controller_id, &state, &tx);
    }
    writer_task.abort();
}

fn dispatch_relay_message(
    message: WireMessage,
    controller_id: ControllerInstanceId,
    state: &MockRelayState,
    tx: &mpsc::UnboundedSender<WireMessage>,
) {
    match message {
        WireMessage::Heartbeat { .. } => {
            let _ = tx.send(WireMessage::HeartbeatAck {
                received_at: Utc::now(),
            });
        }
        WireMessage::PairRequest(req) => {
            state.pair_count.fetch_add(1, Ordering::SeqCst);
            let res = handle_pair(state, req);
            let _ = tx.send(WireMessage::PairResult(res));
        }
        WireMessage::ControlStateRequest(req) => {
            let gen_val = state.controller_generation.load(Ordering::SeqCst);
            let _ = tx.send(WireMessage::ControlStateResult(ControlStateResult {
                request_id: req.request_id,
                state: Some(SessionControlState {
                    initialization_pending: false,
                    session_id: req.session_id,
                    agent_generation: 1,
                    controller_id,
                    controller_generation: gen_val,
                    revision: 1,
                    mode: ControllerControlMode::ReadOnly,
                    source: Some(ControlSource::Local),
                    expires_at: None,
                }),
                error: None,
            }));
        }
        WireMessage::RemoteRequest(req) => {
            let resp = handle_remote_req(state, &req);
            let _ = tx.send(WireMessage::RemoteResponse(resp));
        }
        WireMessage::ReleaseSessionRequest(req) => {
            state.release_count.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: req.request_id,
                session_id: req.session_id,
                released: true,
                error: None,
            }));
        }
        _ => {}
    }
}

fn handle_pair(state: &MockRelayState, req: remoteops_protocol::PairRequest) -> PairResult {
    let Some(code) = req.pairing_code else {
        return PairResult {
            connection_resume_token: None,
            request_id: req.request_id,
            connection: None,
            error: Some("缺少控制码".to_owned()),
            error_code: Some(PairingErrorCode::Rejected),
        };
    };
    let guard = state.agents_by_code.lock().expect("lock");
    let Some(entry) = guard.get(&code) else {
        return PairResult {
            connection_resume_token: None,
            request_id: req.request_id,
            connection: None,
            error: Some("控制码不存在或已过期".to_owned()),
            error_code: Some(PairingErrorCode::UnknownOrExpired),
        };
    };
    PairResult {
        connection_resume_token: None,
        request_id: req.request_id,
        connection: Some(entry.to_descriptor()),
        error: None,
        error_code: None,
    }
}

fn handle_remote_req(
    state: &MockRelayState,
    req: &remoteops_protocol::RemoteRequest,
) -> RemoteResponse {
    if matches!(req.operation, RemoteOperation::EmergencyStop) {
        state.emergency_stop_count.fetch_add(1, Ordering::SeqCst);
        return RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: "远端会话已急停".to_owned(),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: None,
        };
    }
    state.execute_count.fetch_add(1, Ordering::SeqCst);
    match &req.operation {
        RemoteOperation::RunCommand { command, .. } => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: format!("只读命令成功：{command}"),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: Some(json!({ "stdout": format!("ok:{command}") })),
        },
        RemoteOperation::DescribeHostCapabilities => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: "宿主只读能力清单已返回".to_owned(),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: Some(json!({ "readonly_capabilities": ["health_snapshot"] })),
        },
        _ => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(1),
            summary: "非只读拒绝".to_owned(),
            error_code: Some("policy_denied".to_owned()),
            payload_base64: None,
            sha256: None,
            details: None,
        },
    }
}

fn generate_loopback_cert() -> (CertificateDer<'static>, PrivateKeyDer<'static>, String) {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("params");
    params
        .distinguished_name
        .push(DnType::CommonName, "127.0.0.1");
    params
        .subject_alt_names
        .push(SanType::IpAddress(std::net::IpAddr::V4(
            std::net::Ipv4Addr::LOCALHOST,
        )));
    let key_pair = KeyPair::generate().expect("keypair");
    let cert = params.self_signed(&key_pair).expect("self signed");
    let cert_der = cert.der().clone();
    let cert_pem = cert.pem();
    let key_der = PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into();
    (cert_der, key_der, cert_pem)
}

/// 嵌入式真实 HTTP + SSE + Worker + Disk `SQLite` 测试服务器实例。
pub struct TestServerHarness {
    pub base_url: String,
    pub db_path: PathBuf,
    pub attachments: Arc<DiskAttachmentStore>,
    pub store: Arc<dyn TicketStore>,
    pub worker_handle: WorkerHandle,
    pub client: reqwest::Client,
    _temp_dir: Option<TempDir>,
    server_task: JoinHandle<()>,
    worker_runtime: Option<WorkerJoinHandle>,
}

impl TestServerHarness {
    pub async fn start_with_options(
        dir_override: Option<(&Path, &Path)>,
        openai_base_url: String,
        relay: Option<Arc<RelayClient>>,
        custom_store: Option<(Arc<dyn TicketStore>, Arc<dyn TicketCatalog>)>,
        run_recovery: bool,
    ) -> Self {
        let (temp_dir, db_path, att_dir) = if let Some((db, att)) = dir_override {
            (None, db.to_path_buf(), att.to_path_buf())
        } else {
            let td = tempfile::tempdir().expect("tempdir");
            let db = td.path().join("autopilot.sqlite3");
            let att = td.path().join("attachments");
            (Some(td), db, att)
        };

        let sqlite_opt = if custom_store.is_none() {
            Some(Arc::new(
                SqliteTicketStore::open(&db_path).expect("open sqlite"),
            ))
        } else {
            None
        };
        let (store, catalog): (Arc<dyn TicketStore>, Arc<dyn TicketCatalog>) =
            if let Some(pair) = custom_store {
                pair
            } else {
                let adapter = Arc::new(BlockingTicketStoreAdapter::new(Arc::clone(
                    sqlite_opt.as_ref().expect("sqlite"),
                )));
                (
                    Arc::clone(&adapter) as Arc<dyn TicketStore>,
                    Arc::clone(&adapter) as Arc<dyn TicketCatalog>,
                )
            };

        let attachments = Arc::new(DiskAttachmentStore::open(&att_dir).expect("open attachments"));
        let (remote, relay_configured): (Arc<dyn RemoteExecutor>, bool) = match relay {
            Some(client) => (Arc::new(RemoteOpsExecutor::new(client)), true),
            None => (Arc::new(UnavailableRemoteExecutor::new()), false),
        };

        let clock: Arc<dyn remoteops_autopilot_core::Clock> = Arc::new(SystemClock);
        let engine = Arc::new(AutopilotEngine::new(
            Arc::clone(&store),
            remote,
            Arc::clone(&clock),
            None,
        ));

        let (profile_id, model_entry) =
            register_mock_model(&engine, openai_base_url, Arc::clone(&attachments));
        let contexts = register_sample_contexts(&engine);

        let worker = AutopilotWorker::new(
            Arc::clone(&engine),
            Arc::clone(&store),
            Arc::clone(&catalog),
            WorkerConfig::default(),
        );
        let worker_handle = worker.handle();
        if run_recovery {
            let _ = worker
                .run_startup_recovery()
                .await
                .expect("startup recovery");
        }
        let worker_runtime = worker.spawn();

        let mut registered = HashSet::new();
        registered.insert(profile_id.clone());

        let state = AppState {
            engine,
            store: Arc::clone(&store),
            catalog,
            worker: worker_handle.clone(),
            attachments: Arc::clone(&attachments),
            contexts: Arc::new(contexts),
            clock,
            auth: BearerTokenAuth::from_token(TEST_API_TOKEN).expect("token"),
            default_model_profile_id: profile_id,
            default_reasoning_effort: None,
            registered_model_profiles: Arc::new(registered),
            model_catalog: Arc::new(vec![model_entry]),
            server_global_rules: AppState::default_readonly_global_rules(),
            default_circuit_breaker_limits: CircuitBreakerLimits::new(15, 120_000, 10_000_000),
            relay_configured,
            allow_controlled_writes: false,
            notification_store: sqlite_opt,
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
            attachments,
            store,
            worker_handle,
            client: reqwest::Client::new(),
            _temp_dir: temp_dir,
            server_task,
            worker_runtime: Some(worker_runtime),
        }
    }

    pub fn auth_header() -> String {
        format!("Bearer {TEST_API_TOKEN}")
    }

    pub async fn upload_png(&self, bytes: &[u8]) -> reqwest::Response {
        self.client
            .post(format!("{}/api/v1/attachments", self.base_url))
            .header("Authorization", Self::auth_header())
            .header("Content-Type", "image/png")
            .body(bytes.to_vec())
            .send()
            .await
            .expect("upload png")
    }

    pub async fn create_ticket_json(&self, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}/api/v1/tickets", self.base_url))
            .header("Authorization", Self::auth_header())
            .json(&body)
            .send()
            .await
            .expect("create ticket")
    }

    pub async fn get_ticket_detail(&self, ticket_id: &str) -> reqwest::Response {
        self.client
            .get(format!("{}/api/v1/tickets/{ticket_id}", self.base_url))
            .header("Authorization", Self::auth_header())
            .send()
            .await
            .expect("get detail")
    }

    pub async fn shutdown(mut self) {
        self.server_task.abort();
        if let Some(rt) = self.worker_runtime.take() {
            rt.shutdown().await;
        }
    }
}

impl Drop for TestServerHarness {
    fn drop(&mut self) {
        self.server_task.abort();
        self.worker_handle.shutdown();
    }
}

fn register_mock_model(
    engine: &AutopilotEngine,
    openai_base_url: String,
    attachments: Arc<DiskAttachmentStore>,
) -> (ModelProfileId, ModelCatalogEntry) {
    let profile_id = ModelProfileId::new("e2e-model").expect("profile");
    let ai_client = Arc::new(
        AiClient::new(AiClientConfig {
            base_url: openai_base_url,
            model: "gpt-4.1-mock".to_owned(),
            bearer_token: "dummy-ai-placeholder".to_owned(),
            protocol: AiProtocol::Responses,
        })
        .expect("ai client"),
    );
    let capabilities = ModelCapabilities {
        supports_vision: true,
        reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
        context_window_tokens: 128_000,
        data_scope: ModelDataScope::PrivateCloud,
    };
    let pricing = ModelPricing {
        input_micros_per_million: 2_000_000,
        cached_input_micros_per_million: 500_000,
        cache_creation_input_micros_per_million: None,
        output_micros_per_million: 8_000_000,
    };
    let model_provider = Arc::new(RemoteOpsModelProvider::new(
        ai_client,
        RemoteOpsModelProviderConfig::new(profile_id.clone(), capabilities.clone(), pricing),
        attachments as Arc<dyn AttachmentLoader>,
    ));
    engine.register_model(model_provider as Arc<dyn ModelProvider>);
    let entry = ModelCatalogEntry {
        profile_id: profile_id.clone(),
        model: "gpt-4.1-mock".to_owned(),
        protocol: AiProtocol::Responses,
        capabilities,
        pricing,
        is_default: true,
        default_reasoning_effort: None,
    };
    (profile_id, entry)
}

fn register_sample_contexts(engine: &AutopilotEngine) -> ContextRegistry {
    let mut reg = ContextRegistry::new();

    let global_id = ContextSourceId::new("global-baseline").expect("g");
    let global_provider = Arc::new(MarkdownContextProvider::from_markdown(
        global_id.clone(),
        "全局只读基线",
        "所有工单强制生效的全局基线",
        ContextScope::Global,
        Some(PolicyRuleSet {
            max_permission: remoteops_autopilot_core::PermissionLevel::ReadOnly,
            forbid_write_actions: true,
            forbid_gui_input: true,
            ..PolicyRuleSet::default()
        }),
        "# 全局红线\n仅允许只读诊断。",
    ));
    engine.register_context_provider(
        global_id,
        Arc::clone(&global_provider) as Arc<dyn remoteops_autopilot_core::ContextProvider>,
    );
    reg.register_with_metadata(
        ContextSourceKind::Markdown,
        global_provider.descriptor().clone(),
        true,
        global_provider,
    );

    let proj_id = ContextSourceId::new("project-pos").expect("p");
    let proj_provider = Arc::new(MarkdownContextProvider::from_markdown(
        proj_id.clone(),
        "门店收银系统",
        "门店收银终端排查文档",
        ContextScope::Project,
        None,
        "# 门店收银\n## 端口说明\n主服务监听 8080 端口。",
    ));
    engine.register_context_provider(
        proj_id,
        Arc::clone(&proj_provider) as Arc<dyn remoteops_autopilot_core::ContextProvider>,
    );
    reg.register_with_metadata(
        ContextSourceKind::Markdown,
        proj_provider.descriptor().clone(),
        true,
        proj_provider,
    );

    let disabled_id = ContextSourceId::new("project-disabled").expect("pd");
    let disabled_provider = Arc::new(MarkdownContextProvider::from_markdown(
        disabled_id.clone(),
        "已下线项目",
        "",
        ContextScope::Project,
        None,
        "# 已禁用",
    ));
    reg.register_with_metadata(
        ContextSourceKind::Markdown,
        disabled_provider.descriptor().clone(),
        false,
        disabled_provider,
    );

    reg
}

/// 解析后的单条 SSE 事件帧。
#[derive(Debug, Clone)]
pub struct ParsedSseFrame {
    pub id: u64,
    pub event_type: String,
    pub event: TicketEvent,
    pub raw_data: String,
}

/// 连接 `/api/v1/tickets/{id}/events` 并读取最多 `max_events` 条事件（`None` 表示读至流自然结束）。
pub async fn collect_sse_frames(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    ticket_id: &str,
    last_event_id: Option<u64>,
    max_events: Option<usize>,
) -> Vec<ParsedSseFrame> {
    let mut req = client
        .get(format!("{base_url}/api/v1/tickets/{ticket_id}/events"))
        .header("Authorization", format!("Bearer {token}"));
    if let Some(id) = last_event_id {
        req = req.header("Last-Event-ID", id.to_string());
    }

    let mut resp = req.send().await.expect("connect sse");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let mut buffer = String::new();
    let mut frames = Vec::new();

    let read_fut = async {
        while let Some(chunk) = resp.chunk().await.expect("sse chunk") {
            let text = String::from_utf8_lossy(&chunk).replace("\r\n", "\n");
            buffer.push_str(&text);

            while let Some(pos) = buffer.find("\n\n") {
                let raw_block = buffer[..pos].to_owned();
                buffer.drain(..pos + 2);
                if let Some(frame) = parse_sse_block(&raw_block) {
                    frames.push(frame);
                    if let Some(limit) = max_events
                        && frames.len() >= limit
                    {
                        return;
                    }
                }
            }
        }
    };

    tokio::time::timeout(Duration::from_secs(15), read_fut)
        .await
        .expect("SSE 读取不应超时");
    frames
}

fn parse_sse_block(block: &str) -> Option<ParsedSseFrame> {
    let mut id: Option<u64> = None;
    let mut event_type: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();

    for line in block.lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("id:") {
            id = rest.trim().parse::<u64>().ok();
        } else if let Some(rest) = line.strip_prefix("event:") {
            event_type = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.trim());
        }
    }

    if data_lines.is_empty() {
        return None;
    }
    let raw_data = data_lines.join("\n");
    let event: TicketEvent = serde_json::from_str(&raw_data).expect("valid TicketEvent JSON");
    Some(ParsedSseFrame {
        id: id.expect("sse id"),
        event_type: event_type.expect("sse event"),
        event,
        raw_data,
    })
}
