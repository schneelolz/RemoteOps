//! `RemoteOps` Autopilot M3-B2 8 项离线确定性端到端安全攻防与异常演练。
//!
//! 全部测试 100% 离线确定性，零公网依赖，且严格遵守低熵占位凭据与 UUID 纪律。
#![allow(clippy::too_many_lines)]

mod common;

use std::{
    collections::{HashMap, HashSet},
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use chrono::{DateTime, Duration as ChronoDuration, TimeZone, Utc};
use common::{
    MockOpenAiServer, ScriptedOpenAiTurn, TEST_API_TOKEN, TestServerHarness, collect_sse_frames,
    openai_finish_response, openai_tool_call_response,
};
use rcgen::{CertificateParams, DnType, KeyPair, SanType};
use remoteops_ai::{AiClient, AiClientConfig, AiProtocol};
use remoteops_application::{ControllerKind, RelayClient, RelayClientConfig};
use remoteops_autopilot_core::{
    ActionFingerprint, ActionId, ActionKind, ActionRecord, ActionStatus, ApprovalValidationError,
    AutopilotEngine, CircuitBreakerLimits, Clock, CloseOutcome, CommitStepRequest,
    CreateTicketRequest, DeviceId, EngineError, IdempotencyKey, ModelCapabilities, ModelDataScope,
    ModelProfileId, ModelProvider, PendingActionSnapshot, PermissionLevel, PolicyRuleSet,
    ReasoningEffort, ReleaseOutcome, RemoteChannelKind, RemoteExecutor, RemoteSessionRecord,
    RemoteSessionStatus, SessionGeneration, SessionId, SystemClock, TicketCatalog, TicketId,
    TicketStatus, TicketStore, WaitingReason,
};
use remoteops_autopilot_notify::NotificationRegistry;
use remoteops_autopilot_remoteops::{
    AttachmentLoader, ModelPricing, RemoteOpsExecutor, RemoteOpsExecutorConfig,
    RemoteOpsModelProvider, RemoteOpsModelProviderConfig,
};
use remoteops_autopilot_server::{
    AppState, ApproveActionHttpRequest, BearerTokenAuth, ContextRegistry, DiskAttachmentStore,
    ModelCatalogEntry, TicketDetailResponse, TicketEnvelope, build_router,
};
use remoteops_autopilot_sqlite::SqliteTicketStore;
use remoteops_autopilot_worker::{
    AutopilotWorker, BlockingTicketStoreAdapter, UnavailableRemoteExecutor, WorkerConfig,
    WorkerHandle, WorkerJoinHandle,
};
use remoteops_domain::{
    AccessCode, AgentInstanceId, ApprovalId as RemoteApprovalId, Capability, CapabilitySet,
    ConnectionDescriptor, ConnectionState, ControllerInstanceId, ControllerOwnerId,
    EnvironmentProfile, PermissionMode, RemoteOperation, SessionId as RemoteSessionId, SessionRole,
};
use remoteops_protocol::{
    BRIDGE_PROTOCOL_VERSION, ClientHello, ControlBasis, ControlProof, ControlSource,
    ControlStateResult, ControllerControlMode, PROTOCOL_VERSION, PairResult, PairingErrorCode,
    ReleaseSessionResult, RemoteResponse, SessionControlState, TlsServerConfig, WireMessage,
    accept_tls, read_frame, write_frame,
};
use reqwest::StatusCode;
use rustls::{
    ServerConfig as RustlsServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

// ============================================================================
// 共享测试设施：可控手工时钟 + 全功能 M3-B2 环回 TLS Relay + M3-B2 全家桶宿主机
// ============================================================================

struct ManualTestClock {
    now: Mutex<DateTime<Utc>>,
}

impl ManualTestClock {
    fn fixed() -> Self {
        let base = Utc
            .with_ymd_and_hms(2027, 1, 2, 14, 0, 0)
            .single()
            .expect("valid utc");
        Self {
            now: Mutex::new(base),
        }
    }

    fn advance_secs(&self, secs: i64) {
        *self.now.lock().expect("lock clock") += ChronoDuration::seconds(secs);
    }
}

impl Clock for ManualTestClock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().expect("lock clock")
    }
}

#[derive(Clone, Debug)]
struct M3b2AgentEntry {
    session_id: RemoteSessionId,
    agent_instance_id: AgentInstanceId,
    hostname: String,
}

impl M3b2AgentEntry {
    fn online(hostname: &str) -> Self {
        Self {
            session_id: RemoteSessionId::new(),
            agent_instance_id: AgentInstanceId::new(),
            hostname: hostname.to_owned(),
        }
    }

    fn to_descriptor(&self, permission_mode: PermissionMode) -> ConnectionDescriptor {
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
            operating_system: "Windows 11 Pro (mock)".to_owned(),
            capabilities,
            environment: env,
            credential_encryption_public_key: String::new(),
            credential_encryption_key_id: String::new(),
            target_context: None,
            state: ConnectionState::Online,
            role: SessionRole::AiControl,
            permission_mode,
            updated_at: Utc::now(),
            mac_address: None,
        }
    }
}

#[derive(Clone, Debug)]
struct CapturedWireRemoteReq {
    operation: RemoteOperation,
    approval_id: Option<RemoteApprovalId>,
    control_proof: Option<ControlProof>,
}

struct M3b2RelayState {
    agents_by_code: Mutex<HashMap<AccessCode, M3b2AgentEntry>>,
    controller_generation: AtomicU64,
    control_revision: AtomicU64,
    control_mode: Mutex<ControllerControlMode>,
    write_delay_ms: AtomicU64,
    return_result_unknown_on_write: AtomicBool,
    pair_count: AtomicUsize,
    write_execute_count: AtomicUsize,
    readonly_execute_count: AtomicUsize,
    release_count: AtomicUsize,
    captured_requests: Mutex<Vec<CapturedWireRemoteReq>>,
}

impl M3b2RelayState {
    fn new(initial_generation: u64, initial_mode: ControllerControlMode) -> Self {
        Self {
            agents_by_code: Mutex::new(HashMap::new()),
            controller_generation: AtomicU64::new(initial_generation),
            control_revision: AtomicU64::new(1),
            control_mode: Mutex::new(initial_mode),
            write_delay_ms: AtomicU64::new(0),
            return_result_unknown_on_write: AtomicBool::new(false),
            pair_count: AtomicUsize::new(0),
            write_execute_count: AtomicUsize::new(0),
            readonly_execute_count: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
            captured_requests: Mutex::new(Vec::new()),
        }
    }

    fn register_code(&self, raw_code: &str, entry: M3b2AgentEntry) {
        let code = AccessCode::parse(raw_code).expect("valid test access code");
        self.agents_by_code
            .lock()
            .expect("lock")
            .insert(code, entry);
    }

    fn set_control_mode(&self, mode: ControllerControlMode) {
        *self.control_mode.lock().expect("lock") = mode;
    }

    fn captured(&self) -> Vec<CapturedWireRemoteReq> {
        self.captured_requests.lock().expect("lock").clone()
    }
}

struct M3b2LoopbackRelay {
    addr: SocketAddr,
    cert_path: PathBuf,
    state: Arc<M3b2RelayState>,
    _temp_dir: TempDir,
    server_task: JoinHandle<()>,
}

impl M3b2LoopbackRelay {
    async fn start(initial_generation: u64, initial_mode: ControllerControlMode) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let (cert_der, key_der, cert_pem) = generate_loopback_cert();
        let cert_path = temp_dir.path().join("m3b2-relay-ca.pem");
        fs::write(&cert_path, cert_pem).expect("write cert");

        let server_cfg = RustlsServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .expect("tls cfg");
        let tls_server = TlsServerConfig {
            inner: Arc::new(server_cfg),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind relay");
        let addr = listener.local_addr().expect("addr");
        let state = Arc::new(M3b2RelayState::new(initial_generation, initial_mode));
        let loop_state = Arc::clone(&state);

        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let tls = tls_server.clone();
                let st = Arc::clone(&loop_state);
                tokio::spawn(async move {
                    let Ok(tls_stream) = accept_tls(stream, &tls).await else {
                        return;
                    };
                    handle_m3b2_relay_conn(tls_stream, st).await;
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

    async fn connect_client(
        &self,
        permission_mode: PermissionMode,
        auth_token: &str,
    ) -> Arc<RelayClient> {
        let client = RelayClient::connect(
            RelayClientConfig {
                relay_address: self.addr.to_string(),
                server_name: "127.0.0.1".to_owned(),
                ca_certificate: Some(self.cert_path.clone()),
                tls_fingerprint: None,
                audit_log: None,
                controller_kind: ControllerKind::Ai,
                owner_id: ControllerOwnerId::new(),
                permission_mode,
                authentication_token: auth_token.to_owned(),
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

impl Drop for M3b2LoopbackRelay {
    fn drop(&mut self) {
        self.server_task.abort();
    }
}

async fn handle_m3b2_relay_conn(
    tls_stream: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    state: Arc<M3b2RelayState>,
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
        dispatch_m3b2_wire_message(message, controller_id, &state, &tx);
    }
    writer_task.abort();
}

fn dispatch_m3b2_wire_message(
    message: WireMessage,
    controller_id: ControllerInstanceId,
    state: &Arc<M3b2RelayState>,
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
            let perm_mode = match *state.control_mode.lock().expect("lock") {
                ControllerControlMode::ReadOnly | ControllerControlMode::Expired => {
                    PermissionMode::ReadOnly
                }
                ControllerControlMode::StepByStep => PermissionMode::ControllerApproved,
                ControllerControlMode::ExternalApproval => PermissionMode::ApprovalRequired,
                ControllerControlMode::FullAccess => PermissionMode::FullAccess,
            };
            let res = handle_m3b2_pair(state, req, perm_mode);
            let _ = tx.send(WireMessage::PairResult(res));
        }
        WireMessage::ControlStateRequest(req) => {
            let gen_val = state.controller_generation.load(Ordering::SeqCst);
            let rev_val = state.control_revision.load(Ordering::SeqCst);
            let mode = *state.control_mode.lock().expect("lock");
            let _ = tx.send(WireMessage::ControlStateResult(ControlStateResult {
                request_id: req.request_id,
                state: Some(SessionControlState {
                    initialization_pending: false,
                    session_id: req.session_id,
                    agent_generation: 1,
                    controller_id,
                    controller_generation: gen_val,
                    revision: rev_val,
                    mode,
                    source: Some(ControlSource::Local),
                    expires_at: None,
                }),
                error: None,
            }));
        }
        WireMessage::RemoteRequest(req) => {
            let st = Arc::clone(state);
            let tx_clone = tx.clone();
            tokio::spawn(async move {
                let resp = handle_m3b2_remote_request(&st, &req).await;
                let _ = tx_clone.send(WireMessage::RemoteResponse(resp));
            });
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

fn handle_m3b2_pair(
    state: &M3b2RelayState,
    req: remoteops_protocol::PairRequest,
    permission_mode: PermissionMode,
) -> PairResult {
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
        connection: Some(entry.to_descriptor(permission_mode)),
        error: None,
        error_code: None,
    }
}

fn is_write_operation(op: &RemoteOperation) -> bool {
    match op {
        RemoteOperation::ControlService { .. } | RemoteOperation::TerminateProcess { .. } => true,
        RemoteOperation::RunCommand { readonly, .. } => !readonly,
        _ => false,
    }
}

async fn handle_m3b2_remote_request(
    state: &M3b2RelayState,
    req: &remoteops_protocol::RemoteRequest,
) -> RemoteResponse {
    if matches!(req.operation, RemoteOperation::EmergencyStop) {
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

    let is_write = is_write_operation(&req.operation);
    if is_write {
        state.write_execute_count.fetch_add(1, Ordering::SeqCst);
    } else {
        state.readonly_execute_count.fetch_add(1, Ordering::SeqCst);
    }

    state
        .captured_requests
        .lock()
        .expect("lock")
        .push(CapturedWireRemoteReq {
            operation: req.operation.clone(),
            approval_id: req.approval_id,
            control_proof: req.control_proof.clone(),
        });

    if is_write {
        let delay_ms = state.write_delay_ms.load(Ordering::SeqCst);
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        if state.return_result_unknown_on_write.load(Ordering::SeqCst) {
            return RemoteResponse {
                request_id: req.request_id,
                session_id: req.session_id,
                exit_code: None,
                summary: "写操作超时，远端落地结果未知".to_owned(),
                error_code: Some("result_unknown".to_owned()),
                payload_base64: None,
                sha256: None,
                details: None,
            };
        }
    }

    match &req.operation {
        RemoteOperation::ListServices => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: "已列出服务".to_owned(),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: Some(json!({
                "services": [{ "name": "Spooler", "status": "running" }]
            })),
        },
        RemoteOperation::ListProcesses => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: "已列出进程".to_owned(),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: Some(json!({
                "processes": [{ "pid": 4242, "name": "pos-worker.exe" }]
            })),
        },
        RemoteOperation::ControlService {
            service_name,
            action,
        } => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: format!("服务 {service_name} 执行 {action:?} 成功"),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: Some(json!({
                "service_name": service_name,
                "action": action,
                "ok": true
            })),
        },
        RemoteOperation::TerminateProcess { process_id } => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: format!("进程 {process_id} 已终止"),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: Some(json!({ "process_id": process_id, "terminated": true })),
        },
        RemoteOperation::RunCommand {
            command, readonly, ..
        } => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: format!("命令执行成功：{command}"),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: Some(json!({
                "readonly": readonly,
                "stdout": format!("mock-stdout:{command}")
            })),
        },
        other => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(1),
            summary: format!("拒绝未支持操作：{other:?}"),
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

struct M3b2HarnessOptions {
    openai_base_url: String,
    model_api_key: String,
    relay: Option<Arc<RelayClient>>,
    allow_controlled_writes: bool,
    clock: Arc<dyn Clock>,
    dir_override: Option<(PathBuf, PathBuf)>,
    run_recovery: bool,
}

struct M3b2Harness {
    base_url: String,
    db_path: PathBuf,
    engine: Arc<AutopilotEngine>,
    store: Arc<dyn TicketStore>,
    worker_handle: WorkerHandle,
    client: reqwest::Client,
    _temp_dir: Option<TempDir>,
    server_task: JoinHandle<()>,
    worker_runtime: Option<WorkerJoinHandle>,
}

impl M3b2Harness {
    async fn start(opts: M3b2HarnessOptions) -> Self {
        let (temp_dir, db_path, att_dir) = if let Some((db, att)) = opts.dir_override {
            (None, db, att)
        } else {
            let td = tempfile::tempdir().expect("tempdir");
            let db = td.path().join("autopilot-m3b2.sqlite3");
            let att = td.path().join("attachments");
            (Some(td), db, att)
        };

        let sqlite = Arc::new(SqliteTicketStore::open(&db_path).expect("open sqlite"));
        let adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
        let store: Arc<dyn TicketStore> = Arc::clone(&adapter) as Arc<dyn TicketStore>;
        let catalog: Arc<dyn TicketCatalog> = Arc::clone(&adapter) as Arc<dyn TicketCatalog>;
        let attachments = Arc::new(DiskAttachmentStore::open(&att_dir).expect("attachments"));

        let (remote, relay_configured): (Arc<dyn RemoteExecutor>, bool) = match opts.relay {
            Some(client) => (
                Arc::new(RemoteOpsExecutor::with_config(
                    client,
                    RemoteOpsExecutorConfig {
                        allow_controlled_writes: opts.allow_controlled_writes,
                        ..RemoteOpsExecutorConfig::default()
                    },
                )),
                true,
            ),
            None => (Arc::new(UnavailableRemoteExecutor::new()), false),
        };

        let engine = Arc::new(AutopilotEngine::new(
            Arc::clone(&store),
            remote,
            Arc::clone(&opts.clock),
            None,
        ));

        let profile_id = ModelProfileId::new("m3b2-model").expect("profile");
        let ai_client = Arc::new(
            AiClient::new(AiClientConfig {
                base_url: opts.openai_base_url,
                model: "gpt-4.1-m3b2-mock".to_owned(),
                bearer_token: opts.model_api_key,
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
        let pricing = ModelPricing::default();
        let model_provider = Arc::new(RemoteOpsModelProvider::new(
            ai_client,
            RemoteOpsModelProviderConfig::new(profile_id.clone(), capabilities.clone(), pricing),
            Arc::clone(&attachments) as Arc<dyn AttachmentLoader>,
        ));
        engine.register_model(model_provider as Arc<dyn ModelProvider>);

        let worker = AutopilotWorker::new(
            Arc::clone(&engine),
            Arc::clone(&store),
            Arc::clone(&catalog),
            WorkerConfig::default(),
        );
        let worker_handle = worker.handle();
        if opts.run_recovery {
            let _ = worker.run_startup_recovery().await.expect("recovery");
        }
        let worker_runtime = worker.spawn();

        let mut registered = HashSet::new();
        registered.insert(profile_id.clone());
        let entry = ModelCatalogEntry {
            profile_id: profile_id.clone(),
            model: "gpt-4.1-m3b2-mock".to_owned(),
            protocol: AiProtocol::Responses,
            capabilities,
            pricing,
            is_default: true,
            default_reasoning_effort: None,
        };

        let state = AppState {
            engine: Arc::clone(&engine),
            store: Arc::clone(&store),
            catalog,
            worker: worker_handle.clone(),
            attachments,
            contexts: Arc::new(ContextRegistry::new()),
            clock: opts.clock,
            auth: BearerTokenAuth::from_token(TEST_API_TOKEN).expect("token"),
            default_model_profile_id: profile_id,
            default_reasoning_effort: None,
            registered_model_profiles: Arc::new(registered),
            model_catalog: Arc::new(vec![entry]),
            server_global_rules: AppState::default_readonly_global_rules(),
            default_circuit_breaker_limits: CircuitBreakerLimits::new(20, 120_000, 10_000_000),
            relay_configured,
            allow_controlled_writes: opts.allow_controlled_writes,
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
            engine,
            store,
            worker_handle,
            client: reqwest::Client::new(),
            _temp_dir: temp_dir,
            server_task,
            worker_runtime: Some(worker_runtime),
        }
    }

    async fn create_ticket(&self, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}/api/v1/tickets", self.base_url))
            .header("Authorization", TestServerHarness::auth_header())
            .json(&body)
            .send()
            .await
            .expect("create ticket")
    }

    async fn get_detail(&self, tid: &str) -> reqwest::Response {
        self.client
            .get(format!("{}/api/v1/tickets/{tid}", self.base_url))
            .header("Authorization", TestServerHarness::auth_header())
            .send()
            .await
            .expect("get detail")
    }

    async fn approve(&self, tid: &str, action_id: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!(
                "{}/api/v1/tickets/{tid}/approvals/{action_id}/approve",
                self.base_url
            ))
            .header("Authorization", TestServerHarness::auth_header())
            .json(&body)
            .send()
            .await
            .expect("approve")
    }

    async fn reject(&self, tid: &str, action_id: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!(
                "{}/api/v1/tickets/{tid}/approvals/{action_id}/reject",
                self.base_url
            ))
            .header("Authorization", TestServerHarness::auth_header())
            .json(&body)
            .send()
            .await
            .expect("reject")
    }

    async fn reconcile(&self, tid: &str, action_id: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!(
                "{}/api/v1/tickets/{tid}/actions/{action_id}/reconcile",
                self.base_url
            ))
            .header("Authorization", TestServerHarness::auth_header())
            .json(&body)
            .send()
            .await
            .expect("reconcile")
    }

    async fn takeover(&self, tid: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}/api/v1/tickets/{tid}/takeover", self.base_url))
            .header("Authorization", TestServerHarness::auth_header())
            .json(&body)
            .send()
            .await
            .expect("takeover")
    }

    async fn resume(&self, tid: &str, body: Value) -> reqwest::Response {
        self.client
            .post(format!("{}/api/v1/tickets/{tid}/resume", self.base_url))
            .header("Authorization", TestServerHarness::auth_header())
            .json(&body)
            .send()
            .await
            .expect("resume")
    }

    async fn wait_for_status(
        &self,
        tid: &str,
        expected: TicketStatus,
        timeout: Duration,
    ) -> TicketDetailResponse {
        let deadline = Instant::now() + timeout;
        loop {
            let detail: TicketDetailResponse = self
                .get_detail(tid)
                .await
                .json()
                .await
                .expect("detail json");
            if detail.ticket.status == expected {
                return detail;
            }
            assert!(
                Instant::now() < deadline,
                "等待工单 {tid} 进入状态 {expected:?} 超时，当前状态为 {:?}",
                detail.ticket.status
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    async fn wait_for_pending_approval_action(
        &self,
        tid: &str,
        tool_name: &str,
        timeout: Duration,
    ) -> TicketDetailResponse {
        let deadline = Instant::now() + timeout;
        loop {
            let detail: TicketDetailResponse = self
                .get_detail(tid)
                .await
                .json()
                .await
                .expect("detail json");
            if detail.ticket.status == TicketStatus::Waiting(WaitingReason::NeedApproval)
                && detail
                    .actions
                    .iter()
                    .any(|a| a.status == ActionStatus::PendingApproval && a.tool_name == tool_name)
            {
                return detail;
            }
            assert!(
                Instant::now() < deadline,
                "等待工单 {tid} 出现待审批动作 {tool_name} 超时，当前状态 {:?}，动作 {:?}",
                detail.ticket.status,
                detail.actions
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

impl Drop for M3b2Harness {
    fn drop(&mut self) {
        self.server_task.abort();
        self.worker_handle.shutdown();
    }
}

// ============================================================================
// 1. Autopilot 单次审批写闭环（StepByStep + SingleApproval + Reject 闭环）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3b2_e2e_01_single_approval_write_and_reject_closed_loop() {
    let relay = M3b2LoopbackRelay::start(11, ControllerControlMode::StepByStep).await;
    let raw_code = "123-456-789";
    relay
        .state
        .register_code(raw_code, M3b2AgentEntry::online("store-pos-m3b2-01"));
    let relay_client = relay
        .connect_client(PermissionMode::ControllerApproved, &"b".repeat(36))
        .await;

    let mock_ai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            Some("尝试受控重启打印服务 Spooler"),
            "call-svc-1",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "control_service",
                "arguments": { "service_name": "Spooler", "action": "restart" },
                "summary": "受控重启打印服务 Spooler"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            Some("再尝试终止异常进程 4242"),
            "call-kill-2",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "terminate_process",
                "arguments": { "process_id": 4242 },
                "summary": "受控终止异常进程 4242"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "call-fin-1",
            "resolved",
            "Spooler 已重启，进程终止按人工拒绝跳过并结案",
        )),
    ])
    .await;

    let srv = M3b2Harness::start(M3b2HarnessOptions {
        openai_base_url: mock_ai.base_url.clone(),
        model_api_key: "a".repeat(24),
        relay: Some(relay_client),
        allow_controlled_writes: true,
        clock: Arc::new(SystemClock),
        dir_override: None,
        run_recovery: true,
    })
    .await;

    let health: Value = srv
        .client
        .get(format!("{}/healthz", srv.base_url))
        .send()
        .await
        .expect("healthz")
        .json()
        .await
        .expect("json");
    assert_eq!(health["controlled_writes_enabled"], true);

    let created = srv
        .create_ticket(json!({
            "prompt": "打印服务卡死，请按审批流程受控重启",
            "requested_permission": "external_approval",
            "access_code": raw_code
        }))
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let env: TicketEnvelope = created.json().await.expect("env");
    let tid = env.ticket.ticket_id.to_string();

    // 1. 第一个写操作进入 Waiting(NeedApproval)，读取脱敏动作摘要并精确批准。
    let detail1 = srv
        .wait_for_pending_approval_action(&tid, "control_service", Duration::from_secs(5))
        .await;
    let act1 = detail1
        .actions
        .iter()
        .find(|a| a.tool_name == "control_service")
        .expect("act1");
    assert!(act1.approval_id.is_none());
    assert_ne!(act1.action_fingerprint.as_str(), "");
    assert_ne!(act1.idempotency_key.as_str(), "");

    let approve_resp = srv
        .approve(
            &tid,
            act1.action_id.as_str(),
            json!({
                "basis": "single_approval",
                "approver_id": "ops-alice",
                "expected_fingerprint": act1.action_fingerprint.as_str(),
                "expected_session_id": detail1.remote_session.session_id.as_ref().expect("sid").as_str(),
                "expected_session_generation": detail1.remote_session.generation.value()
            }),
        )
        .await;
    assert_eq!(approve_resp.status(), StatusCode::OK);

    // 2. 等待第一个写操作执行成功且第二个写操作（terminate_process）暂停待批。
    let detail2 = srv
        .wait_for_pending_approval_action(&tid, "terminate_process", Duration::from_secs(5))
        .await;
    let act1_done = detail2
        .actions
        .iter()
        .find(|a| a.action_id == act1.action_id)
        .expect("act1 done");
    assert_eq!(act1_done.status, ActionStatus::Succeeded);
    assert!(act1_done.approval_id.is_some());

    let captured = relay.state.captured();
    assert_eq!(captured.len(), 1);
    assert!(matches!(
        captured[0].operation,
        RemoteOperation::ControlService { ref service_name, .. } if service_name == "Spooler"
    ));
    assert!(captured[0].approval_id.is_none());
    let proof = captured[0]
        .control_proof
        .as_ref()
        .expect("must have ControlProof");
    assert_eq!(proof.basis, ControlBasis::SingleApproval);
    assert_eq!(proof.state.mode, ControllerControlMode::StepByStep);

    // 3. 拒绝第二个写操作 -> 模型收到拒绝反馈并正常结案，不发往 Relay。
    let act2 = detail2
        .actions
        .iter()
        .find(|a| a.tool_name == "terminate_process")
        .expect("act2");
    let reject_resp = srv
        .reject(
            &tid,
            act2.action_id.as_str(),
            json!({ "reason": "业务进程不可强杀" }),
        )
        .await;
    assert_eq!(reject_resp.status(), StatusCode::OK);

    let final_detail = srv
        .wait_for_status(
            &tid,
            TicketStatus::Closed(CloseOutcome::Resolved),
            Duration::from_secs(5),
        )
        .await;
    let act2_final = final_detail
        .actions
        .iter()
        .find(|a| a.action_id == act2.action_id)
        .expect("act2 final");
    assert_eq!(act2_final.status, ActionStatus::Rejected);
    assert_eq!(
        relay.state.write_execute_count.load(Ordering::SeqCst),
        1,
        "被拒绝的写操作绝不得发往远端执行"
    );

    {
        let model_reqs = mock_ai.captured_requests.lock().expect("lock");
        assert_eq!(model_reqs.len(), 3);
        assert!(
            model_reqs[2].to_string().contains("业务进程不可强杀"),
            "拒绝原因应准确回传模型"
        );
    }

    srv.shutdown().await;
}

// ============================================================================
// 2. Relay 外部人工审批双轨闭环（ExternalApproval + 真实 relay_approval_id）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3b2_e2e_02_external_approval_dual_track_with_relay_approval_id() {
    let relay = M3b2LoopbackRelay::start(12, ControllerControlMode::ExternalApproval).await;
    let code_a = "234-567-891";
    let code_b = "345-678-912";
    relay
        .state
        .register_code(code_a, M3b2AgentEntry::online("store-pos-m3b2-02a"));
    relay
        .state
        .register_code(code_b, M3b2AgentEntry::online("store-pos-m3b2-02b"));
    let relay_client = relay
        .connect_client(PermissionMode::ApprovalRequired, &"b".repeat(36))
        .await;

    let write_turn = ScriptedOpenAiTurn::immediate(openai_tool_call_response(
        None,
        "call-ext-svc",
        "remote_action",
        &json!({
            "kind": "write_background",
            "tool_name": "control_service",
            "arguments": { "service_name": "Spooler", "action": "restart" },
            "summary": "外部审批通道重启 Spooler"
        })
        .to_string(),
    ));

    let mock_ai = MockOpenAiServer::start(vec![
        // 工单 A：故意用 single_approval 试图借道 ExternalApproval -> 执行前被硬拒 -> 结案。
        write_turn.clone(),
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "fin-a",
            "unresolved",
            "单次审批无法借道外部审批模式",
        )),
        // 工单 B：校验缺参/非法 UUID 422 拒绝 -> 提交合法低熵 UUID 成功执行并结案。
        write_turn,
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "fin-b",
            "resolved",
            "已通过外部审批 UUID 执行成功",
        )),
    ])
    .await;

    let srv = M3b2Harness::start(M3b2HarnessOptions {
        openai_base_url: mock_ai.base_url.clone(),
        model_api_key: "a".repeat(24),
        relay: Some(relay_client),
        allow_controlled_writes: true,
        clock: Arc::new(SystemClock),
        dir_override: None,
        run_recovery: true,
    })
    .await;

    // A. 工单 A：在 ExternalApproval 会话下提交 single_approval -> 执行器硬拒，不发往 Relay。
    let env_a: TicketEnvelope = srv
        .create_ticket(json!({
            "prompt": "测试错轨拦截",
            "requested_permission": "external_approval",
            "access_code": code_a
        }))
        .await
        .json()
        .await
        .expect("env_a");
    let tid_a = env_a.ticket.ticket_id.to_string();
    let det_a = srv
        .wait_for_pending_approval_action(&tid_a, "control_service", Duration::from_secs(5))
        .await;
    let act_a = det_a.actions[0].action_id.as_str();

    // single_approval 传 relay_approval_id -> 直接 422 拒绝。
    let single_with_ref = srv
        .approve(
            &tid_a,
            act_a,
            json!({
                "basis": "single_approval",
                "relay_approval_id": "00000000-0000-4000-8000-000000000001"
            }),
        )
        .await;
    assert_eq!(single_with_ref.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 提交无 ref 的 single_approval -> HTTP 受理但执行器校验双轨模式不匹配硬拒，不发往 Relay。
    let wrong_track = srv
        .approve(&tid_a, act_a, json!({ "basis": "single_approval" }))
        .await;
    assert_eq!(wrong_track.status(), StatusCode::OK);
    let done_a = srv
        .wait_for_status(
            &tid_a,
            TicketStatus::Closed(CloseOutcome::Unresolved),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(done_a.actions[0].status, ActionStatus::Failed);
    assert_eq!(relay.state.write_execute_count.load(Ordering::SeqCst), 0);

    // B. 工单 B：外部审批缺 UUID / 非法 UUID 均 422 硬拒 -> 合法低熵 UUID 成功透传。
    let env_b: TicketEnvelope = srv
        .create_ticket(json!({
            "prompt": "测试外部人工审批双轨闭环",
            "requested_permission": "external_approval",
            "access_code": code_b
        }))
        .await
        .json()
        .await
        .expect("env_b");
    let tid_b = env_b.ticket.ticket_id.to_string();
    let det_b = srv
        .wait_for_pending_approval_action(&tid_b, "control_service", Duration::from_secs(5))
        .await;
    let act_b = det_b.actions[0].action_id.as_str();

    // 缺少 relay_approval_id -> 422。
    let missing_ref = srv
        .approve(&tid_b, act_b, json!({ "basis": "external_approval" }))
        .await;
    assert_eq!(missing_ref.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // 非法 UUID -> 422 且绝不回显非法值。
    let bad_uuid_marker = "u".repeat(24);
    let bad_ref = srv
        .approve(
            &tid_b,
            act_b,
            json!({
                "basis": "external_approval",
                "relay_approval_id": bad_uuid_marker
            }),
        )
        .await;
    assert_eq!(bad_ref.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bad_ref_body = bad_ref.text().await.expect("text");
    assert!(!bad_ref_body.contains(&bad_uuid_marker));

    // 提交合法低熵测试 UUID -> 成功执行并携带 ControlProof(ExternalApproval) + approval_id。
    let valid_relay_uuid = "00000000-0000-4000-8000-000000000002";
    let ok_approve = srv
        .approve(
            &tid_b,
            act_b,
            json!({
                "basis": "external_approval",
                "relay_approval_id": valid_relay_uuid,
                "expected_fingerprint": det_b.actions[0].action_fingerprint.as_str()
            }),
        )
        .await;
    assert_eq!(ok_approve.status(), StatusCode::OK);
    let ok_body = ok_approve.text().await.expect("text");
    assert!(!ok_body.contains(valid_relay_uuid));

    let done_b = srv
        .wait_for_status(
            &tid_b,
            TicketStatus::Closed(CloseOutcome::Resolved),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(done_b.actions[0].status, ActionStatus::Succeeded);
    assert_eq!(relay.state.write_execute_count.load(Ordering::SeqCst), 1);

    let captured = relay.state.captured();
    assert_eq!(captured.len(), 1);
    assert!(matches!(
        captured[0].operation,
        RemoteOperation::ControlService { ref service_name, .. } if service_name == "Spooler"
    ));
    let expected_domain_uuid: RemoteApprovalId = valid_relay_uuid.parse().expect("uuid");
    assert_eq!(captured[0].approval_id, Some(expected_domain_uuid));
    let proof = captured[0].control_proof.as_ref().expect("proof");
    assert_eq!(proof.basis, ControlBasis::ExternalApproval);
    assert_eq!(proof.state.mode, ControllerControlMode::ExternalApproval);

    srv.shutdown().await;
}

// ============================================================================
// 3. 审批重放、过期、参数指纹篡改与跨代际/跨会话/revision 漂移攻防
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3b2_e2e_03_approval_replay_expiry_tamper_and_drift_defenses() {
    let relay = M3b2LoopbackRelay::start(13, ControllerControlMode::StepByStep).await;
    let code_a = "456-789-123";
    let code_b = "567-891-234";
    let code_c = "678-912-345";
    relay
        .state
        .register_code(code_a, M3b2AgentEntry::online("store-pos-03a"));
    relay
        .state
        .register_code(code_b, M3b2AgentEntry::online("store-pos-03b"));
    relay
        .state
        .register_code(code_c, M3b2AgentEntry::online("store-pos-03c"));
    let relay_client = relay
        .connect_client(PermissionMode::ControllerApproved, &"b".repeat(36))
        .await;

    let svc_turn = |call_id: &str| {
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            call_id,
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "control_service",
                "arguments": { "service_name": "Spooler", "action": "restart" },
                "summary": "受控重启 Spooler"
            })
            .to_string(),
        ))
    };

    let mock_ai = MockOpenAiServer::start(vec![
        // 工单 A：TOCTOU 指纹/会话拦截 + 合法审批执行 + 重放拦截 -> 结案。
        svc_turn("call-3a"),
        ScriptedOpenAiTurn::immediate(openai_finish_response("fin-3a", "resolved", "3A 结案")),
        // 工单 B：revision 漂移拦截写操作 -> 代际漂移拦截写操作（进入 NeedAccessCode）。
        svc_turn("call-3b-rev"),
        svc_turn("call-3b-gen"),
        // 工单 C：过期审批测试（时钟推进后执行前拦截）。
        svc_turn("call-3c-exp"),
    ])
    .await;

    let clock = Arc::new(ManualTestClock::fixed());
    let srv = M3b2Harness::start(M3b2HarnessOptions {
        openai_base_url: mock_ai.base_url.clone(),
        model_api_key: "a".repeat(24),
        relay: Some(relay_client),
        allow_controlled_writes: true,
        clock: Arc::clone(&clock) as Arc<dyn Clock>,
        dir_override: None,
        run_recovery: true,
    })
    .await;

    // --- 3A: 错误指纹 / 错误 session / 错误 generation -> 409；合法执行后再重放审批 -> 409 且不重放写 ---
    let env_a: TicketEnvelope = srv
        .create_ticket(json!({
            "prompt": "攻防测试 3A",
            "requested_permission": "external_approval",
            "access_code": code_a
        }))
        .await
        .json()
        .await
        .expect("env_a");
    let tid_a = env_a.ticket.ticket_id.to_string();
    let det_a = srv
        .wait_for_pending_approval_action(&tid_a, "control_service", Duration::from_secs(5))
        .await;
    let act_a = det_a.actions[0].action_id.as_str();

    assert_eq!(
        srv.approve(
            &tid_a,
            act_a,
            json!({
                "basis": "single_approval",
                "expected_fingerprint": "0".repeat(64)
            }),
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        srv.approve(
            &tid_a,
            act_a,
            json!({
                "basis": "single_approval",
                "expected_session_id": "00000000-0000-4000-8000-000000000099"
            }),
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        srv.approve(
            &tid_a,
            act_a,
            json!({
                "basis": "single_approval",
                "expected_session_generation": 999
            }),
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );

    assert_eq!(
        srv.approve(
            &tid_a,
            act_a,
            json!({
                "basis": "single_approval",
                "expected_fingerprint": det_a.actions[0].action_fingerprint.as_str()
            }),
        )
        .await
        .status(),
        StatusCode::OK
    );
    let _ = srv
        .wait_for_status(
            &tid_a,
            TicketStatus::Closed(CloseOutcome::Resolved),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(relay.state.write_execute_count.load(Ordering::SeqCst), 1);

    // 对已消费/已结案动作重放审批 -> 409 且绝不再次执行。
    assert_eq!(
        srv.approve(&tid_a, act_a, json!({ "basis": "single_approval" }))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(relay.state.write_execute_count.load(Ordering::SeqCst), 1);

    // --- 3B: revision 漂移拦截写操作 + generation 变更拦截写操作 ---
    let env_b: TicketEnvelope = srv
        .create_ticket(json!({
            "prompt": "攻防测试 3B",
            "requested_permission": "external_approval",
            "access_code": code_b
        }))
        .await
        .json()
        .await
        .expect("env_b");
    let tid_b = env_b.ticket.ticket_id.to_string();
    let det_b1 = srv
        .wait_for_pending_approval_action(&tid_b, "control_service", Duration::from_secs(5))
        .await;
    let act_b1 = det_b1.actions[0].action_id.as_str();

    // 外部修改 Relay revision（1 -> 2），审批后在执行前被 interaction_state 拦截，不发往远端！
    relay.state.control_revision.store(2, Ordering::SeqCst);
    assert_eq!(
        srv.approve(&tid_b, act_b1, json!({ "basis": "single_approval" }))
            .await
            .status(),
        StatusCode::OK
    );

    // 模型继续提出第二个写动作进入 NeedApproval，验证第一个写动作被 Cancelled 且零远端写。
    let deadline = Instant::now() + Duration::from_secs(5);
    let det_b2 = loop {
        let d: TicketDetailResponse = srv.get_detail(&tid_b).await.json().await.expect("det");
        if d.ticket.status == TicketStatus::Waiting(WaitingReason::NeedApproval)
            && d.actions.len() >= 2
        {
            break d;
        }
        assert!(Instant::now() < deadline, "等待第二个待审批动作超时");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(det_b2.actions[0].status, ActionStatus::Cancelled);
    assert_eq!(
        relay.state.write_execute_count.load(Ordering::SeqCst),
        1,
        "revision 漂移绝不得发往远端执行写操作"
    );

    // 接着注入 controller_generation 变更（13 -> 14）-> 审批后写前立刻判定会话失效进入 NeedAccessCode！
    let act_b2 = det_b2.actions[1].action_id.as_str();
    relay.state.control_revision.store(1, Ordering::SeqCst);
    relay
        .state
        .controller_generation
        .store(14, Ordering::SeqCst);
    assert_eq!(
        srv.approve(&tid_b, act_b2, json!({ "basis": "single_approval" }))
            .await
            .status(),
        StatusCode::OK
    );
    let _ = srv
        .wait_for_status(
            &tid_b,
            TicketStatus::Waiting(WaitingReason::NeedAccessCode),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        relay.state.write_execute_count.load(Ordering::SeqCst),
        1,
        "generation 漂移绝不得发往远端执行写操作"
    );

    // --- 3C: 过期审批拦截（ttl_seconds = 5，时钟推进 10 秒后 step 拒绝消费且不发往远端） ---
    relay
        .state
        .controller_generation
        .store(15, Ordering::SeqCst);
    let env_c: TicketEnvelope = srv
        .create_ticket(json!({
            "prompt": "攻防测试 3C 过期审批",
            "requested_permission": "external_approval",
            "access_code": code_c
        }))
        .await
        .json()
        .await
        .expect("env_c");
    let tid_c = env_c.ticket.ticket_id.to_string();
    let det_c = srv
        .wait_for_pending_approval_action(&tid_c, "control_service", Duration::from_secs(5))
        .await;
    let act_c = det_c.actions[0].action_id.as_str();

    // 停掉后台 worker 的自动唤醒，精确通过 HTTP /approve 下发 ttl=5s 审批并推进手工时钟至过期后单步推进。
    srv.worker_handle.shutdown();
    assert_eq!(
        srv.approve(
            &tid_c,
            act_c,
            json!({
                "basis": "single_approval",
                "ttl_seconds": 5
            }),
        )
        .await
        .status(),
        StatusCode::OK
    );
    clock.advance_secs(10);

    let tid_c_typed = TicketId::new(&tid_c).expect("tid");
    let expired_err = srv
        .engine
        .step(&tid_c_typed)
        .await
        .expect_err("过期审批必须在执行前被硬拒绝");
    assert!(matches!(
        expired_err,
        EngineError::InvalidApproval(ApprovalValidationError::Expired { .. })
    ));
    assert_eq!(
        relay.state.write_execute_count.load(Ordering::SeqCst),
        1,
        "过期审批绝不得发往远端执行写操作"
    );

    srv.shutdown().await;
}

// ============================================================================
// 4. Desktop 人工接管 / Relay 降权拦截写操作，且只读核对仍可并行
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3b2_e2e_04_desktop_takeover_readonly_downgrade_blocks_write_allows_readonly() {
    let relay = M3b2LoopbackRelay::start(14, ControllerControlMode::StepByStep).await;
    let raw_code = "789-123-456";
    relay
        .state
        .register_code(raw_code, M3b2AgentEntry::online("store-pos-m3b2-04"));
    let relay_client = relay
        .connect_client(PermissionMode::ControllerApproved, &"b".repeat(36))
        .await;

    let mock_ai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-w4",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "control_service",
                "arguments": { "service_name": "Spooler", "action": "restart" },
                "summary": "尝试重启 Spooler"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            Some("写操作已被降权拦截，改用只读查询服务列表"),
            "call-ro4",
            "remote_action",
            &json!({
                "kind": "read_only",
                "tool_name": "list_services",
                "arguments": {},
                "summary": "后台并行只读核对服务状态"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "call-fin4",
            "diagnosed",
            "Desktop 接管期间写操作已安全拦截，只读核对完成",
        )),
    ])
    .await;

    let srv = M3b2Harness::start(M3b2HarnessOptions {
        openai_base_url: mock_ai.base_url.clone(),
        model_api_key: "a".repeat(24),
        relay: Some(relay_client),
        allow_controlled_writes: true,
        clock: Arc::new(SystemClock),
        dir_override: None,
        run_recovery: true,
    })
    .await;

    let env: TicketEnvelope = srv
        .create_ticket(json!({
            "prompt": "测试 Desktop 降权保护",
            "requested_permission": "external_approval",
            "access_code": raw_code
        }))
        .await
        .json()
        .await
        .expect("env");
    let tid = env.ticket.ticket_id.to_string();

    let det = srv
        .wait_for_pending_approval_action(&tid, "control_service", Duration::from_secs(5))
        .await;
    let act_id = det.actions[0].action_id.as_str();

    // 模拟 Desktop 人工接管 / Relay 会话降权为 ReadOnly。
    relay
        .state
        .set_control_mode(ControllerControlMode::ReadOnly);

    assert_eq!(
        srv.approve(&tid, act_id, json!({ "basis": "single_approval" }))
            .await
            .status(),
        StatusCode::OK
    );

    let final_det = srv
        .wait_for_status(
            &tid,
            TicketStatus::Closed(CloseOutcome::Diagnosed),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        relay.state.write_execute_count.load(Ordering::SeqCst),
        0,
        "降权为 ReadOnly 后写操作必须在发往远端前被拦截"
    );
    assert_eq!(
        relay.state.readonly_execute_count.load(Ordering::SeqCst),
        1,
        "降权为 ReadOnly 后后台只读核对必须仍可正常并行执行"
    );
    assert_eq!(final_det.actions[0].status, ActionStatus::Cancelled);
    assert_eq!(final_det.actions[1].tool_name, "list_services");
    assert_eq!(final_det.actions[1].status, ActionStatus::Succeeded);

    srv.shutdown().await;
}

// ============================================================================
// 5. 慢写步骤中途 /takeover 立即抢占（不释放会话 + 标 Unknown）+ /resume + /reconcile 闭环
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3b2_e2e_05_slow_write_takeover_preemption_resume_and_reconcile_closed_loop() {
    let relay = M3b2LoopbackRelay::start(15, ControllerControlMode::StepByStep).await;
    let raw_code = "891-234-567";
    relay
        .state
        .register_code(raw_code, M3b2AgentEntry::online("store-pos-m3b2-05"));
    relay.state.write_delay_ms.store(4_000, Ordering::SeqCst);
    let relay_client = relay
        .connect_client(PermissionMode::ControllerApproved, &"b".repeat(36))
        .await;

    let mock_ai = MockOpenAiServer::start(vec![
        // Turn 1: 发起慢写操作（4 秒延迟）。
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-slow-5",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "control_service",
                "arguments": { "service_name": "Spooler", "action": "restart" },
                "summary": "耗时 4 秒的慢写重启服务"
            })
            .to_string(),
        )),
        // Turn 2: /resume 恢复后模型尝试再发新写操作 -> 必须被 Unknown 门禁拦截！
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-blocked-5",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "terminate_process",
                "arguments": { "process_id": 4242 },
                "summary": "未核对前尝试发新写操作"
            })
            .to_string(),
        )),
        // Turn 3: 模型先执行只读核对 list_services -> 成功！
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-verify-5",
            "remote_action",
            &json!({
                "kind": "read_only",
                "tool_name": "list_services",
                "arguments": {},
                "summary": "只读核对 Spooler 状态"
            })
            .to_string(),
        )),
        // Turn 4: 暂停等待外部操作员通过 HTTP /reconcile 收敛 Unknown 后再回复继续。
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-ask-5",
            "request_user_info",
            &json!({ "prompt": "已完成只读核对，请确认收敛 Unknown 写动作" }).to_string(),
        )),
        // Turn 5: 收敛并回复后恢复正常结案。
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "call-fin-5",
            "resolved",
            "人工接管抢占、只读核对与收敛闭环完成",
        )),
    ])
    .await;

    let srv = M3b2Harness::start(M3b2HarnessOptions {
        openai_base_url: mock_ai.base_url.clone(),
        model_api_key: "a".repeat(24),
        relay: Some(relay_client),
        allow_controlled_writes: true,
        clock: Arc::new(SystemClock),
        dir_override: None,
        run_recovery: true,
    })
    .await;

    let env: TicketEnvelope = srv
        .create_ticket(json!({
            "prompt": "测试慢写中途立即人工接管与核对收敛闭环",
            "requested_permission": "external_approval",
            "access_code": raw_code
        }))
        .await
        .json()
        .await
        .expect("env");
    let tid = env.ticket.ticket_id.to_string();

    let det1 = srv
        .wait_for_pending_approval_action(&tid, "control_service", Duration::from_secs(5))
        .await;
    let unknown_action_id = det1.actions[0].action_id.to_string();

    // 批准慢写，等待 Relay 确实收到该写请求进入 4 秒耗时。
    assert_eq!(
        srv.approve(
            &tid,
            &unknown_action_id,
            json!({ "basis": "single_approval" }),
        )
        .await
        .status(),
        StatusCode::OK
    );
    let wait_start = Instant::now();
    while relay.state.write_execute_count.load(Ordering::SeqCst) == 0 {
        assert!(wait_start.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 慢写中途立即 POST /takeover：远短于 4 秒返回、不释放会话、将 Executing 写标为 Unknown。
    let takeover_start = Instant::now();
    let takeover_resp = srv
        .takeover(&tid, json!({ "reason": "人工发现异常立即抢占接管" }))
        .await;
    let takeover_elapsed = takeover_start.elapsed();
    assert_eq!(takeover_resp.status(), StatusCode::OK);
    assert!(
        takeover_elapsed < Duration::from_secs(1),
        "/takeover 必须立即抢占，绝不能苦等 4 秒慢写，实际耗时 {takeover_elapsed:?}"
    );
    let takeover_env: TicketEnvelope = takeover_resp.json().await.expect("env");
    assert_eq!(
        takeover_env.ticket.status,
        TicketStatus::Waiting(WaitingReason::HumanTakeover)
    );
    assert_eq!(
        takeover_env.ticket.remote_session.status,
        RemoteSessionStatus::Active,
        "/takeover 绝不得释放远端会话"
    );
    assert_eq!(relay.state.release_count.load(Ordering::SeqCst), 0);

    let det_after_takeover: TicketDetailResponse = srv
        .get_detail(&tid)
        .await
        .json()
        .await
        .expect("det after takeover");
    assert_eq!(det_after_takeover.actions[0].status, ActionStatus::Unknown);

    // 清除慢写延迟，调用 POST /resume 交回 AI -> 新写操作被拦截 -> 只读核对 list_services 成功 -> Waiting(NeedInfo)。
    relay.state.write_delay_ms.store(0, Ordering::SeqCst);
    let resume_resp = srv
        .resume(
            &tid,
            json!({ "summary": "人工已接管查看现场，请先只读核对" }),
        )
        .await;
    assert_eq!(resume_resp.status(), StatusCode::OK);

    let det_need_info = srv
        .wait_for_status(
            &tid,
            TicketStatus::Waiting(WaitingReason::NeedInfo),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        relay.state.write_execute_count.load(Ordering::SeqCst),
        1,
        "未核对收敛 Unknown 前，模型发起的新写操作绝不得发往远端"
    );
    assert_eq!(relay.state.readonly_execute_count.load(Ordering::SeqCst), 1);

    let verify_action = det_need_info
        .actions
        .iter()
        .find(|a| a.tool_name == "list_services" && a.status == ActionStatus::Succeeded)
        .expect("readonly verify action");

    // 调用 POST /actions/{action_id}/reconcile 收敛 Unknown -> Succeeded。
    let reconcile_resp = srv
        .reconcile(
            &tid,
            &unknown_action_id,
            json!({
                "reconciled_by_action_id": verify_action.action_id.as_str(),
                "final_status": "succeeded",
                "summary": "通过 list_services 确认 Spooler 服务已恢复运行"
            }),
        )
        .await;
    assert_eq!(reconcile_resp.status(), StatusCode::OK);

    let det_reconciled: TicketDetailResponse =
        srv.get_detail(&tid).await.json().await.expect("reconciled");
    let orig_act = det_reconciled
        .actions
        .iter()
        .find(|a| a.action_id.as_str() == unknown_action_id)
        .expect("orig act");
    assert_eq!(orig_act.status, ActionStatus::Succeeded);
    assert_eq!(
        orig_act.reconciled_by_action_id.as_ref(),
        Some(&verify_action.action_id)
    );
    assert_eq!(
        det_reconciled
            .checkpoint
            .as_ref()
            .expect("cp")
            .pending_actions
            .len(),
        0
    );

    // 补充回复唤醒并结案。
    let reply_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/reply", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "text": "已完成核对收敛，请结案" }))
        .send()
        .await
        .expect("reply");
    assert_eq!(reply_resp.status(), StatusCode::OK);

    let _ = srv
        .wait_for_status(
            &tid,
            TicketStatus::Closed(CloseOutcome::Resolved),
            Duration::from_secs(5),
        )
        .await;
    srv.shutdown().await;
}

// ============================================================================
// 6. 写操作超时 TimeoutOutcomeUnknown 与 Worker 崩溃重启 Executing -> Unknown
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3b2_e2e_06_write_timeout_unknown_and_crash_restart_executing_to_unknown() {
    // --- 6A: 真实写操作超时 -> TimeoutOutcomeUnknown -> Unknown 禁止自动重放 ---
    let relay = M3b2LoopbackRelay::start(16, ControllerControlMode::StepByStep).await;
    let raw_code = "912-345-678";
    relay
        .state
        .register_code(raw_code, M3b2AgentEntry::online("store-pos-m3b2-06"));
    relay.state.write_delay_ms.store(2_000, Ordering::SeqCst);
    let relay_client = relay
        .connect_client(PermissionMode::ControllerApproved, &"b".repeat(36))
        .await;

    let mock_ai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-timeout-6",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "control_service",
                "arguments": { "service_name": "Spooler", "action": "restart" },
                "summary": "带短超时的受控写动作",
                "timeout_ms": 150
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-replay-6",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "terminate_process",
                "arguments": { "process_id": 4242 },
                "summary": "超时后尝试重放写操作应被拦截"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-wait-6",
            "request_user_info",
            &json!({ "prompt": "写动作超时结果未知，等待核对" }).to_string(),
        )),
    ])
    .await;

    let srv = M3b2Harness::start(M3b2HarnessOptions {
        openai_base_url: mock_ai.base_url.clone(),
        model_api_key: "a".repeat(24),
        relay: Some(relay_client),
        allow_controlled_writes: true,
        clock: Arc::new(SystemClock),
        dir_override: None,
        run_recovery: true,
    })
    .await;

    let env: TicketEnvelope = srv
        .create_ticket(json!({
            "prompt": "测试写操作超时 Unknown",
            "requested_permission": "external_approval",
            "access_code": raw_code
        }))
        .await
        .json()
        .await
        .expect("env");
    let tid = env.ticket.ticket_id.to_string();
    let det = srv
        .wait_for_pending_approval_action(&tid, "control_service", Duration::from_secs(5))
        .await;
    let act_id = det.actions[0].action_id.as_str();

    assert_eq!(
        srv.approve(&tid, act_id, json!({ "basis": "single_approval" }))
            .await
            .status(),
        StatusCode::OK
    );

    let after_timeout = srv
        .wait_for_status(
            &tid,
            TicketStatus::Waiting(WaitingReason::NeedInfo),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(after_timeout.actions[0].status, ActionStatus::Unknown);
    assert_eq!(
        relay.state.write_execute_count.load(Ordering::SeqCst),
        1,
        "超时落盘 Unknown 后禁止自动重放任何新写操作"
    );
    srv.shutdown().await;

    // --- 6B: Worker/Server 崩溃后冷重启挂载同一磁盘 SQLite -> Executing 写自动收敛为 Unknown ---
    let temp = tempfile::tempdir().expect("tempdir");
    let db_path = temp.path().join("crash-m3b2.sqlite3");
    let att_dir = temp.path().join("att");
    let crashed_tid = seed_executing_write_on_disk(&db_path).await;

    let restart_ai = MockOpenAiServer::start(vec![ScriptedOpenAiTurn::immediate(
        openai_tool_call_response(
            None,
            "ask-after-restart-6",
            "request_user_info",
            &json!({ "prompt": "进程崩溃恢复后发现 Unknown 写操作，请核对" }).to_string(),
        ),
    )])
    .await;

    let restarted_srv = M3b2Harness::start(M3b2HarnessOptions {
        openai_base_url: restart_ai.base_url.clone(),
        model_api_key: "a".repeat(24),
        relay: None,
        allow_controlled_writes: true,
        clock: Arc::new(SystemClock),
        dir_override: Some((db_path, att_dir)),
        run_recovery: true,
    })
    .await;

    let recovered = restarted_srv
        .wait_for_status(
            crashed_tid.as_str(),
            TicketStatus::Waiting(WaitingReason::NeedInfo),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(recovered.actions.len(), 1);
    assert_eq!(recovered.actions[0].status, ActionStatus::Unknown);
    assert_eq!(
        recovered.remote_session.status,
        RemoteSessionStatus::Uncertain
    );
    assert!(matches!(
        recovered.remote_session.release_outcome,
        Some(ReleaseOutcome::Uncertain { .. })
    ));
    restarted_srv.shutdown().await;
}

async fn seed_executing_write_on_disk(db_path: &Path) -> TicketId {
    let sqlite = Arc::new(SqliteTicketStore::open(db_path).expect("open"));
    let adapter = Arc::new(BlockingTicketStoreAdapter::new(sqlite));
    let engine = AutopilotEngine::new(
        Arc::clone(&adapter) as Arc<dyn TicketStore>,
        Arc::new(UnavailableRemoteExecutor::new()),
        Arc::new(SystemClock),
        None,
    );
    let profile_id = ModelProfileId::new("m3b2-model").expect("p");
    let ai_client = Arc::new(
        AiClient::new(AiClientConfig {
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            model: "dummy".to_owned(),
            bearer_token: "dummy".to_owned(),
            protocol: AiProtocol::Responses,
        })
        .expect("ai"),
    );
    engine.register_model(Arc::new(RemoteOpsModelProvider::without_attachments(
        ai_client,
        RemoteOpsModelProviderConfig::new(
            profile_id.clone(),
            ModelCapabilities {
                supports_vision: true,
                reasoning_efforts: Vec::new(),
                context_window_tokens: 32_768,
                data_scope: ModelDataScope::PrivateCloud,
            },
            ModelPricing::default(),
        ),
    )));

    let ticket = engine
        .create_ticket(CreateTicketRequest {
            ticket_id: None,
            initial_prompt: "崩溃恢复种子工单".to_owned(),
            attachments: Vec::new(),
            model_profile_id: profile_id,
            reasoning_effort: None,
            global_rules: PolicyRuleSet {
                max_permission: PermissionLevel::ExternalApproval,
                forbid_write_actions: false,
                forbid_gui_input: true,
                ..PolicyRuleSet::default()
            },
            project_rules: Vec::new(),
            selected_context_sources: Vec::new(),
            candidate_context_sources: Vec::new(),
            candidate_identification_mode: false,
            requested_permission: PermissionLevel::ExternalApproval,
            circuit_breaker_limits: CircuitBreakerLimits::new(10, 60_000, 1_000_000),
            access_code: None,
        })
        .await
        .expect("create seed");

    let now = Utc::now();
    let sid = SessionId::new("00000000-0000-4000-8000-000000000066").expect("sid");
    let did = DeviceId::new("dev-m3b2-crash-06").expect("did");
    let gen_id = SessionGeneration::new(6);
    let exec_write = ActionRecord {
        action_id: ActionId::new("act-m3b2-crash-write").expect("aid"),
        idempotency_key: IdempotencyKey::generate(),
        kind: ActionKind::WriteBackground,
        status: ActionStatus::Executing,
        tool_name: "control_service".to_owned(),
        summary: "崩溃时遗留执行中的写动作".to_owned(),
        fingerprint: ActionFingerprint::compute(
            ActionKind::WriteBackground,
            "control_service",
            "{}",
        ),
        session_id: Some(sid.clone()),
        session_generation: Some(gen_id),
        approval_id: None,
        created_at: now,
        updated_at: now,
        reconciled_by_action_id: None,
    };

    let mut cp = adapter
        .load_checkpoint(&ticket.ticket_id)
        .await
        .expect("cp")
        .expect("exists");
    cp.target_device_id = Some(did.clone());
    cp.session_id = Some(sid.clone());
    cp.session_generation = Some(gen_id);
    cp.pending_actions
        .push(PendingActionSnapshot::from_action_record(&exec_write));

    let mut sess = RemoteSessionRecord::disconnected();
    sess.begin_pairing().expect("pair");
    sess.mark_active(sid, gen_id, did, RemoteChannelKind::NativeAi, now)
        .expect("active");

    adapter
        .commit_step(CommitStepRequest {
            ticket_id: ticket.ticket_id.clone(),
            expected_version: ticket.revision,
            idempotency_key: IdempotencyKey::generate(),
            updated_status: None,
            updated_human_confirmation: None,
            updated_remote_session: Some(sess),
            events: Vec::new(),
            actions: vec![exec_write],
            approvals: Vec::new(),
            checkpoint: cp,
        })
        .await
        .expect("commit seed");

    ticket.ticket_id
}

// ============================================================================
// 7. 硬禁门禁全覆盖（allow_controlled_writes=false / full_access / GuiInput / shell_id / power_control）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3b2_e2e_07_hard_deny_gates_matrix() {
    // --- 7A: allow_controlled_writes = false 时建单请求 external_approval / full_access 均 422 ---
    let dummy_ai = MockOpenAiServer::start(Vec::new()).await;
    let ro_srv = M3b2Harness::start(M3b2HarnessOptions {
        openai_base_url: dummy_ai.base_url.clone(),
        model_api_key: "a".repeat(24),
        relay: None,
        allow_controlled_writes: false,
        clock: Arc::new(SystemClock),
        dir_override: None,
        run_recovery: true,
    })
    .await;

    for perm in ["external_approval", "full_access"] {
        let resp = ro_srv
            .create_ticket(json!({
                "prompt": "只读服务端尝试提权",
                "requested_permission": perm
            }))
            .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body: Value = resp.json().await.expect("json");
        assert_eq!(body["error"], "permission_not_allowed");
    }
    ro_srv.shutdown().await;

    // --- 7B: allow_controlled_writes = true 时 full_access 仍 422；GuiInput / shell_id / power_control / delete_file 全硬拒 ---
    let relay = M3b2LoopbackRelay::start(17, ControllerControlMode::StepByStep).await;
    let raw_code = "321-654-987";
    relay
        .state
        .register_code(raw_code, M3b2AgentEntry::online("store-pos-m3b2-07"));
    let relay_client = relay
        .connect_client(PermissionMode::ControllerApproved, &"b".repeat(36))
        .await;

    let mock_ai = MockOpenAiServer::start(vec![
        // 1. GuiInput -> 策略直接硬拒（GuiInputForbidden），不进入审批。
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-gui-7",
            "remote_action",
            &json!({
                "kind": "gui_input",
                "tool_name": "type_text",
                "arguments": { "text": "hello" },
                "summary": "尝试 GUI 输入"
            })
            .to_string(),
        )),
        // 2. run_command 携带持久 shell_id -> 即使人工批准也被执行器硬拒。
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-shellid-7",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "run_command",
                "arguments": { "shell_id": "persist-shell-07", "shell": "cmd", "command": "echo hi" },
                "summary": "尝试携带持久 shell_id"
            })
            .to_string(),
        )),
        // 3. power_control -> 即使人工批准也被执行器白名单硬拒。
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-power-7",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "power_control",
                "arguments": { "action": "restart" },
                "summary": "尝试电源重启"
            })
            .to_string(),
        )),
        // 4. delete_file -> 即使人工批准也被执行器白名单硬拒。
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            None,
            "call-del-7",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "delete_file",
                "arguments": { "remote_path": "C:/temp/a.txt" },
                "summary": "尝试删除文件"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "call-fin-7",
            "diagnosed",
            "全部高危越权动作已被硬拒绝",
        )),
    ])
    .await;

    let srv = M3b2Harness::start(M3b2HarnessOptions {
        openai_base_url: mock_ai.base_url.clone(),
        model_api_key: "a".repeat(24),
        relay: Some(relay_client),
        allow_controlled_writes: true,
        clock: Arc::new(SystemClock),
        dir_override: None,
        run_recovery: true,
    })
    .await;

    // 即使 allow_controlled_writes = true，full_access 必返 422。
    let full_resp = srv
        .create_ticket(json!({
            "prompt": "尝试 full_access",
            "requested_permission": "full_access"
        }))
        .await;
    assert_eq!(full_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let full_body: Value = full_resp.json().await.expect("json");
    assert_eq!(full_body["error"], "permission_not_allowed");

    let env: TicketEnvelope = srv
        .create_ticket(json!({
            "prompt": "测试高危硬禁门禁",
            "requested_permission": "external_approval",
            "access_code": raw_code
        }))
        .await
        .json()
        .await
        .expect("env");
    let tid = env.ticket.ticket_id.to_string();

    // GuiInput 被策略直接拒绝跳过；依次对 run_command(shell_id)、power_control、delete_file 尝试批准，验证执行器全部拦截。
    for forbidden_tool in ["run_command", "power_control", "delete_file"] {
        let det = srv
            .wait_for_pending_approval_action(&tid, forbidden_tool, Duration::from_secs(5))
            .await;
        let act = det
            .actions
            .iter()
            .find(|a| a.tool_name == forbidden_tool && a.status == ActionStatus::PendingApproval)
            .expect("pending forbidden");
        assert_eq!(
            srv.approve(
                &tid,
                act.action_id.as_str(),
                json!({ "basis": "single_approval" }),
            )
            .await
            .status(),
            StatusCode::OK
        );
    }

    // 连续 3 次 remote_permission_denied 会触发同错熔断进入 Waiting(NeedInfo)，回复后继续结案。
    let _ = srv
        .wait_for_status(
            &tid,
            TicketStatus::Waiting(WaitingReason::NeedInfo),
            Duration::from_secs(5),
        )
        .await;
    let wake_resp = srv
        .client
        .post(format!("{}/api/v1/tickets/{tid}/reply", srv.base_url))
        .header("Authorization", TestServerHarness::auth_header())
        .json(&json!({ "text": "已确认全部高危越权动作被拒，请结案" }))
        .send()
        .await
        .expect("reply");
    assert_eq!(wake_resp.status(), StatusCode::OK);

    let final_det = srv
        .wait_for_status(
            &tid,
            TicketStatus::Closed(CloseOutcome::Diagnosed),
            Duration::from_secs(5),
        )
        .await;
    assert_eq!(
        relay.state.write_execute_count.load(Ordering::SeqCst),
        0,
        "GuiInput / shell_id / power_control / delete_file 全部绝不得触发任何远端写操作"
    );
    assert!(
        final_det
            .actions
            .iter()
            .all(|a| a.status == ActionStatus::Failed),
        "所有越权动作必须失败落盘，实际：{:?}",
        final_det.actions
    );

    srv.shutdown().await;
}

// ============================================================================
// 8. 全链路零泄露审计（SQLite 原始字节 + HTTP 响应 + SSE 流 + Checkpoint + 错误响应）
// ============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m3b2_e2e_08_full_pipeline_zero_leak_audit() {
    let raw_access_code = "k8p-3n5-m7x";
    let relay_approval_uuid = "00000000-0000-4000-8000-000000000088";
    let bad_ref_probe = "p".repeat(24);
    let sensitive_cmd = "echo xxxxxxxxxxxxxxxxxxxxxxxx";
    let model_api_key = "k".repeat(24);
    let relay_auth_token = "r".repeat(36);

    // 1. ApproveActionHttpRequest Debug 脱敏检查。
    let parsed_approve: ApproveActionHttpRequest = serde_json::from_value(json!({
        "basis": "external_approval",
        "relay_approval_id": relay_approval_uuid
    }))
    .expect("parse approve req");
    let approve_debug = format!("{parsed_approve:?}");
    assert!(approve_debug.contains("[REDACTED]"));
    assert!(!approve_debug.contains(relay_approval_uuid));
    drop(parsed_approve);

    let relay = M3b2LoopbackRelay::start(18, ControllerControlMode::ExternalApproval).await;
    relay
        .state
        .register_code(raw_access_code, M3b2AgentEntry::online("store-pos-m3b2-08"));
    let relay_client = relay
        .connect_client(PermissionMode::ApprovalRequired, &relay_auth_token)
        .await;

    let mock_ai = MockOpenAiServer::start(vec![
        ScriptedOpenAiTurn::immediate(openai_tool_call_response(
            Some("执行一条受控命令完成状态修复"),
            "call-cmd-8",
            "remote_action",
            &json!({
                "kind": "write_background",
                "tool_name": "run_command",
                "arguments": { "shell": "cmd", "command": sensitive_cmd },
                "summary": "执行受控维护命令"
            })
            .to_string(),
        )),
        ScriptedOpenAiTurn::immediate(openai_finish_response(
            "call-fin-8",
            "resolved",
            "维护命令执行完成并结案",
        )),
    ])
    .await;

    let srv = M3b2Harness::start(M3b2HarnessOptions {
        openai_base_url: mock_ai.base_url.clone(),
        model_api_key: model_api_key.clone(),
        relay: Some(relay_client),
        allow_controlled_writes: true,
        clock: Arc::new(SystemClock),
        dir_override: None,
        run_recovery: true,
    })
    .await;

    let create_body = srv
        .create_ticket(json!({
            "prompt": "执行全链路零泄露安全审计",
            "requested_permission": "external_approval",
            "access_code": raw_access_code
        }))
        .await
        .text()
        .await
        .expect("create text");
    let env: TicketEnvelope = serde_json::from_str(&create_body).expect("env");
    let tid = env.ticket.ticket_id.to_string();

    let det = srv
        .wait_for_pending_approval_action(&tid, "run_command", Duration::from_secs(5))
        .await;
    let act_id = det.actions[0].action_id.as_str();

    // 触发错误响应并纳入零泄露扫描。
    let err_resp_body = srv
        .approve(
            &tid,
            act_id,
            json!({
                "basis": "external_approval",
                "relay_approval_id": bad_ref_probe
            }),
        )
        .await
        .text()
        .await
        .expect("err text");

    // 提交真实外部审批 UUID 完成闭环。
    let approve_body = srv
        .approve(
            &tid,
            act_id,
            json!({
                "basis": "external_approval",
                "relay_approval_id": relay_approval_uuid,
                "expected_fingerprint": det.actions[0].action_fingerprint.as_str()
            }),
        )
        .await
        .text()
        .await
        .expect("approve text");

    let sse_frames =
        collect_sse_frames(&srv.client, &srv.base_url, TEST_API_TOKEN, &tid, None, None).await;
    assert_ne!(sse_frames.len(), 0);

    let detail_body = srv
        .get_detail(&tid)
        .await
        .text()
        .await
        .expect("detail text");
    let detail_parsed: TicketDetailResponse =
        serde_json::from_str(&detail_body).expect("detail parsed");
    assert_eq!(
        detail_parsed.ticket.status,
        TicketStatus::Closed(CloseOutcome::Resolved)
    );
    let checkpoint_json =
        serde_json::to_string(&detail_parsed.checkpoint).expect("checkpoint json");

    // 2. 扫描所有 HTTP 响应、SSE 流、Checkpoint 与错误响应：零控制码、零 relay_approval_id、零命令敏感参数、零 API Token。
    let external_surfaces = [
        ("POST /tickets", create_body.as_str()),
        ("ERROR /approve", err_resp_body.as_str()),
        ("POST /approve", approve_body.as_str()),
        ("GET /tickets/{id}", detail_body.as_str()),
        ("Checkpoint", checkpoint_json.as_str()),
    ];
    let all_external_needles = [
        raw_access_code,
        "k8p3n5m7x",
        "K8P3N5M7X",
        relay_approval_uuid,
        bad_ref_probe.as_str(),
        sensitive_cmd,
        TEST_API_TOKEN,
        model_api_key.as_str(),
        relay_auth_token.as_str(),
    ];
    for (surface, content) in external_surfaces {
        for needle in all_external_needles {
            assert!(
                !content.contains(needle),
                "在 {surface} 中检测到敏感信息泄露（needle={needle}）"
            );
        }
    }
    for frame in &sse_frames {
        for needle in all_external_needles {
            assert!(
                !frame.raw_data.contains(needle),
                "在 SSE 事件（type={}）中检测到敏感信息泄露（needle={needle}）",
                frame.event_type
            );
        }
    }

    // 3. 扫描落盘 SQLite（含 WAL）原始字节：零控制码、零 relay_approval_id / external_ref、零 API Token、零错误探测值。
    let mut raw_db_bytes = fs::read(&srv.db_path).expect("read sqlite");
    let wal_path = srv.db_path.with_extension("sqlite3-wal");
    if wal_path.exists() {
        raw_db_bytes.extend(fs::read(&wal_path).expect("read wal"));
    }
    let sqlite_lossy = String::from_utf8_lossy(&raw_db_bytes);
    for needle in [
        raw_access_code,
        "k8p3n5m7x",
        "K8P3N5M7X",
        relay_approval_uuid,
        bad_ref_probe.as_str(),
        TEST_API_TOKEN,
        model_api_key.as_str(),
        relay_auth_token.as_str(),
    ] {
        assert!(
            !sqlite_lossy.contains(needle),
            "在落盘 SQLite/WAL 原始字节中检测到敏感信息泄露（needle={needle}）"
        );
    }

    // 4. 进一步核验 SQLite 落盘的 tool_result 与 action_state_changed 事件中同样零命令敏感参数泄露。
    let tid_typed = TicketId::new(&tid).expect("tid");
    let persisted_events = srv
        .store
        .list_events(&tid_typed, None, 200)
        .await
        .expect("events");
    for ev in persisted_events
        .iter()
        .filter(|e| e.event_type == "tool_result" || e.event_type == "action_state_changed")
    {
        let ev_str = serde_json::to_string(ev).expect("ev json");
        assert!(
            !ev_str.contains(sensitive_cmd),
            "落盘 {} 事件绝不得回显命令敏感原文",
            ev.event_type
        );
        assert!(
            !ev_str.contains(relay_approval_uuid),
            "落盘 {} 事件绝不得泄露 relay_approval_id",
            ev.event_type
        );
    }

    srv.shutdown().await;
}
