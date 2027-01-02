//! 离线测试共享夹具：环回 TLS `WireMessage` 协议测试 Relay 与本地 Axum Mock `OpenAI` 服务。
#![allow(dead_code)]

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use chrono::Utc;
use rcgen::{CertificateParams, DnType, KeyPair, SanType};
use remoteops_application::{ControllerKind, RelayClient, RelayClientConfig};
use remoteops_domain::{
    AccessCode, AgentInstanceId, ApprovalId, Capability, CapabilitySet, ConnectionDescriptor,
    ConnectionState, ControllerInstanceId, ControllerOwnerId, EnvironmentProfile, EventSource,
    PermissionMode, RemoteOperation, SessionId, SessionRole,
};
use remoteops_protocol::{
    BRIDGE_PROTOCOL_VERSION, ClientHello, ControlProof, ControlSource, ControlStateResult,
    ControllerControlMode, PROTOCOL_VERSION, PairResult, PairingErrorCode, ReleaseSessionResult,
    RemoteResponse, SessionControlState, TlsServerConfig, WireMessage, accept_tls, read_frame,
    write_frame,
};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

/// 环回测试 Relay 中登记的目标设备档案。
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

    pub fn to_descriptor(&self) -> ConnectionDescriptor {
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

/// 环回测试 Relay 捕获的真实远端请求快照（用于断言 wire 层 `ControlProof` 与 `approval_id`）。
#[derive(Clone, Debug)]
pub struct CapturedRemoteRequest {
    pub session_id: SessionId,
    pub source: EventSource,
    pub operation: RemoteOperation,
    pub approval_id: Option<ApprovalId>,
    pub control_proof: Option<ControlProof>,
}

/// 环回协议测试 Relay 共享可控状态（支持故障注入与主动推送）。
pub struct MockRelayState {
    pub agents_by_code: Mutex<HashMap<AccessCode, MockAgentEntry>>,
    pub pair_error_override: Mutex<Option<(PairingErrorCode, String)>>,
    pub controller_generation: AtomicU64,
    pub control_revision: AtomicU64,
    pub control_mode: Mutex<ControllerControlMode>,
    pub control_source: Mutex<Option<ControlSource>>,
    pub initialization_pending: AtomicBool,
    pub control_state_fail: AtomicBool,
    pub stall_remote_request: AtomicBool,
    pub return_result_unknown: AtomicBool,
    pub remote_error_override: Mutex<Option<(String, String)>>,
    pub stall_emergency_stop: AtomicBool,
    pub fail_emergency_stop: AtomicBool,
    pub stall_release: AtomicBool,
    pub fail_release: AtomicBool,
    pub pair_count: AtomicUsize,
    pub execute_count: AtomicUsize,
    pub emergency_stop_count: AtomicUsize,
    pub release_count: AtomicUsize,
    pub last_executed_operations: Mutex<Vec<RemoteOperation>>,
    pub captured_requests: Mutex<Vec<CapturedRemoteRequest>>,
    push_sender: Mutex<Option<mpsc::UnboundedSender<WireMessage>>>,
}

impl MockRelayState {
    fn new(initial_generation: u64) -> Self {
        Self {
            agents_by_code: Mutex::new(HashMap::new()),
            pair_error_override: Mutex::new(None),
            controller_generation: AtomicU64::new(initial_generation),
            control_revision: AtomicU64::new(1),
            control_mode: Mutex::new(ControllerControlMode::StepByStep),
            control_source: Mutex::new(Some(ControlSource::Local)),
            initialization_pending: AtomicBool::new(false),
            control_state_fail: AtomicBool::new(false),
            stall_remote_request: AtomicBool::new(false),
            return_result_unknown: AtomicBool::new(false),
            remote_error_override: Mutex::new(None),
            stall_emergency_stop: AtomicBool::new(false),
            fail_emergency_stop: AtomicBool::new(false),
            stall_release: AtomicBool::new(false),
            fail_release: AtomicBool::new(false),
            pair_count: AtomicUsize::new(0),
            execute_count: AtomicUsize::new(0),
            emergency_stop_count: AtomicUsize::new(0),
            release_count: AtomicUsize::new(0),
            last_executed_operations: Mutex::new(Vec::new()),
            captured_requests: Mutex::new(Vec::new()),
            push_sender: Mutex::new(None),
        }
    }

    pub fn set_control_mode(&self, mode: ControllerControlMode) {
        *self.control_mode.lock().expect("锁不应中毒") = mode;
    }

    pub fn set_remote_error(&self, error: Option<(String, String)>) {
        *self.remote_error_override.lock().expect("锁不应中毒") = error;
    }

    pub fn take_captured_requests(&self) -> Vec<CapturedRemoteRequest> {
        std::mem::take(&mut *self.captured_requests.lock().expect("锁不应中毒"))
    }

    pub fn register_code(&self, raw_code: &str, entry: MockAgentEntry) {
        let code = AccessCode::parse(raw_code).expect("测试注册控制码应合法");
        self.agents_by_code
            .lock()
            .expect("锁不应中毒")
            .insert(code, entry);
    }

    pub fn push_to_controller(&self, message: WireMessage) {
        if let Some(sender) = self.push_sender.lock().expect("锁不应中毒").as_ref() {
            let _ = sender.send(message);
        }
    }
}

/// 轻量环回 TLS `WireMessage` 协议测试 Relay。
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
        let temp_dir = tempfile::tempdir().expect("应创建临时证书目录");
        let (cert_der, key_der, cert_pem) = generate_loopback_cert();
        let cert_path = temp_dir.path().join("relay-test-ca.pem");
        std::fs::write(&cert_path, cert_pem).expect("应写出测试证书 PEM");

        let server_cfg = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .expect("测试服务端 TLS 配置应有效");
        let tls_server = TlsServerConfig {
            inner: Arc::new(server_cfg),
        };

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("应绑定环回端口");
        let addr = listener.local_addr().expect("应读取监听地址");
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
                    handle_controller_connection(tls_stream, st).await;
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
        self.connect_client_with_mode(PermissionMode::ReadOnly)
            .await
    }

    pub async fn connect_client_controlled(&self) -> Arc<RelayClient> {
        self.connect_client_with_mode(PermissionMode::ControllerApproved)
            .await
    }

    pub async fn connect_client_with_mode(
        &self,
        permission_mode: PermissionMode,
    ) -> Arc<RelayClient> {
        let config = RelayClientConfig {
            relay_address: self.addr.to_string(),
            server_name: "127.0.0.1".to_owned(),
            ca_certificate: Some(self.cert_path.clone()),
            tls_fingerprint: None,
            audit_log: None,
            controller_kind: ControllerKind::Ai,
            owner_id: ControllerOwnerId::new(),
            permission_mode,
            authentication_token: "test-autopilot-controller-auth-token-0123456789".to_owned(),
            reconnect_delay: Duration::from_millis(50),
        };
        let client = RelayClient::connect(config, ControllerInstanceId::new())
            .await
            .expect("应连接到环回测试 Relay");
        client
            .wait_until_connected(Duration::from_secs(5))
            .await
            .expect("RelayClient 应完成握手");
        Arc::new(client)
    }
}

impl Drop for LoopbackTestRelay {
    fn drop(&mut self) {
        self.server_task.abort();
    }
}

async fn handle_controller_connection(
    tls_stream: tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    state: Arc<MockRelayState>,
) {
    let (mut reader, mut writer) = tokio::io::split(tls_stream);

    // 1. 完成 ControllerHello -> ControllerWelcome 握手。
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
    *state.push_sender.lock().expect("锁不应中毒") = Some(tx.clone());

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if write_frame(&mut writer, &msg).await.is_err() {
                break;
            }
        }
    });

    while let Ok(message) = read_frame::<WireMessage, _>(&mut reader).await {
        dispatch_wire_message(message, controller_id, &state, &tx);
    }

    writer_task.abort();
}

fn dispatch_wire_message(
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
            let result = handle_pair_request(state, req);
            let _ = tx.send(WireMessage::PairResult(result));
        }
        WireMessage::ControlStateRequest(req) => {
            let result = handle_control_state_request(state, controller_id, &req);
            let _ = tx.send(WireMessage::ControlStateResult(result));
        }
        WireMessage::RemoteRequest(req) => {
            if let Some(resp) = handle_remote_request(state, &req) {
                let _ = tx.send(WireMessage::RemoteResponse(resp));
            }
        }
        WireMessage::ReleaseSessionRequest(req) => {
            state.release_count.fetch_add(1, Ordering::SeqCst);
            if state.stall_release.load(Ordering::SeqCst) {
                return;
            }
            let result = if state.fail_release.load(Ordering::SeqCst) {
                ReleaseSessionResult {
                    request_id: req.request_id,
                    session_id: req.session_id,
                    released: false,
                    error: Some("测试注入：释放确认失败".to_owned()),
                }
            } else {
                ReleaseSessionResult {
                    request_id: req.request_id,
                    session_id: req.session_id,
                    released: true,
                    error: None,
                }
            };
            let _ = tx.send(WireMessage::ReleaseSessionResult(result));
        }
        _ => {}
    }
}

fn handle_control_state_request(
    state: &MockRelayState,
    controller_id: ControllerInstanceId,
    req: &remoteops_protocol::ControlStateRequest,
) -> ControlStateResult {
    if state.control_state_fail.load(Ordering::SeqCst) {
        return ControlStateResult {
            request_id: req.request_id,
            state: None,
            error: Some("测试注入：控制状态同步失败".to_owned()),
        };
    }
    let generation = state.controller_generation.load(Ordering::SeqCst);
    let revision = state.control_revision.load(Ordering::SeqCst);
    let mode = *state.control_mode.lock().expect("锁不应中毒");
    let source = *state.control_source.lock().expect("锁不应中毒");
    let initialization_pending = state.initialization_pending.load(Ordering::SeqCst);
    ControlStateResult {
        request_id: req.request_id,
        state: Some(SessionControlState {
            initialization_pending,
            session_id: req.session_id,
            agent_generation: 1,
            controller_id,
            controller_generation: generation,
            revision,
            mode,
            source,
            expires_at: None,
        }),
        error: None,
    }
}

fn handle_remote_request(
    state: &MockRelayState,
    req: &remoteops_protocol::RemoteRequest,
) -> Option<RemoteResponse> {
    if matches!(req.operation, RemoteOperation::EmergencyStop) {
        state.emergency_stop_count.fetch_add(1, Ordering::SeqCst);
        if state.stall_emergency_stop.load(Ordering::SeqCst) {
            return None;
        }
        return Some(if state.fail_emergency_stop.load(Ordering::SeqCst) {
            RemoteResponse {
                request_id: req.request_id,
                session_id: req.session_id,
                exit_code: Some(1),
                summary: "急停执行未确认".to_owned(),
                error_code: Some("stop_failed".to_owned()),
                payload_base64: None,
                sha256: None,
                details: None,
            }
        } else {
            RemoteResponse {
                request_id: req.request_id,
                session_id: req.session_id,
                exit_code: Some(0),
                summary: "远端会话已急停".to_owned(),
                error_code: None,
                payload_base64: None,
                sha256: None,
                details: None,
            }
        });
    }

    state.execute_count.fetch_add(1, Ordering::SeqCst);
    state
        .last_executed_operations
        .lock()
        .expect("锁不应中毒")
        .push(req.operation.clone());
    state
        .captured_requests
        .lock()
        .expect("锁不应中毒")
        .push(CapturedRemoteRequest {
            session_id: req.session_id,
            source: req.source,
            operation: req.operation.clone(),
            approval_id: req.approval_id,
            control_proof: req.control_proof.clone(),
        });

    if state.stall_remote_request.load(Ordering::SeqCst) {
        return None;
    }
    if let Some((code, message)) = state
        .remote_error_override
        .lock()
        .expect("锁不应中毒")
        .clone()
    {
        return Some(RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(1),
            summary: message,
            error_code: Some(code),
            payload_base64: None,
            sha256: None,
            details: None,
        });
    }
    if state.return_result_unknown.load(Ordering::SeqCst) {
        return Some(RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: None,
            summary: "远端动作超时，结果未知".to_owned(),
            error_code: Some("result_unknown".to_owned()),
            payload_base64: None,
            sha256: None,
            details: None,
        });
    }

    Some(build_remote_response(req))
}

fn handle_pair_request(state: &MockRelayState, req: remoteops_protocol::PairRequest) -> PairResult {
    if let Some((code, msg)) = state
        .pair_error_override
        .lock()
        .expect("锁不应中毒")
        .clone()
    {
        return PairResult {
            connection_resume_token: None,
            request_id: req.request_id,
            connection: None,
            error: Some(msg),
            error_code: Some(code),
        };
    }

    let Some(code) = req.pairing_code else {
        return PairResult {
            connection_resume_token: None,
            request_id: req.request_id,
            connection: None,
            error: Some("缺少控制码".to_owned()),
            error_code: Some(PairingErrorCode::Rejected),
        };
    };

    let guard = state.agents_by_code.lock().expect("锁不应中毒");
    let Some(entry) = guard.get(&code) else {
        return PairResult {
            connection_resume_token: None,
            request_id: req.request_id,
            connection: None,
            error: Some("控制码租约已经过期".to_owned()),
            error_code: Some(PairingErrorCode::UnknownOrExpired),
        };
    };

    if let Some(expected_agent) = req.expected_agent_id
        && expected_agent != entry.agent_instance_id
    {
        return PairResult {
            connection_resume_token: None,
            request_id: req.request_id,
            connection: None,
            error: Some("控制码与预期 Agent 身份不匹配".to_owned()),
            error_code: Some(PairingErrorCode::Rejected),
        };
    }

    PairResult {
        connection_resume_token: None,
        request_id: req.request_id,
        connection: Some(entry.to_descriptor()),
        error: None,
        error_code: None,
    }
}

#[allow(clippy::too_many_lines)]
fn build_remote_response(req: &remoteops_protocol::RemoteRequest) -> RemoteResponse {
    match &req.operation {
        RemoteOperation::DescribeHostCapabilities => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: "宿主只读能力清单已返回".to_owned(),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: Some(serde_json::json!({
                "provider": "mock-pos-host",
                "readonly_capabilities": ["health_snapshot", "service_status"]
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
            details: Some(serde_json::json!({
                "processes": [
                    { "pid": 4242, "name": "demo-worker.exe" }
                ]
            })),
        },
        RemoteOperation::ListServices => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: "已列出服务".to_owned(),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: Some(serde_json::json!({
                "services": [
                    { "name": "Spooler", "status": "running" }
                ]
            })),
        },
        RemoteOperation::GetFileMetadata { remote_path, .. } => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: format!("已读取文件元数据：{remote_path}"),
            error_code: None,
            payload_base64: None,
            sha256: Some("a".repeat(64)),
            details: Some(serde_json::json!({
                "metadata": {
                    "remote_path": remote_path,
                    "size": 1024
                }
            })),
        },
        RemoteOperation::RunCommand {
            command,
            readonly,
            timeout_secs,
            ..
        } => {
            if !readonly && req.control_proof.is_none() {
                return RemoteResponse {
                    request_id: req.request_id,
                    session_id: req.session_id,
                    exit_code: Some(1),
                    summary: "缺少实时 ControlProof".to_owned(),
                    error_code: Some("control_authorization_required".to_owned()),
                    payload_base64: None,
                    sha256: None,
                    details: None,
                };
            }
            RemoteResponse {
                request_id: req.request_id,
                session_id: req.session_id,
                exit_code: Some(0),
                summary: if *readonly {
                    format!("只读命令执行成功：{command}")
                } else {
                    format!("受控命令执行成功：{command}")
                },
                error_code: None,
                payload_base64: None,
                sha256: None,
                details: Some(serde_json::json!({
                    "readonly": readonly,
                    "timeout_secs": timeout_secs,
                    "stdout": format!("mock-output-for: {command}")
                })),
            }
        }
        RemoteOperation::ControlService {
            service_name,
            action,
        } => {
            if req.control_proof.is_none() {
                return RemoteResponse {
                    request_id: req.request_id,
                    session_id: req.session_id,
                    exit_code: Some(1),
                    summary: "缺少实时 ControlProof".to_owned(),
                    error_code: Some("control_authorization_required".to_owned()),
                    payload_base64: None,
                    sha256: None,
                    details: None,
                };
            }
            RemoteResponse {
                request_id: req.request_id,
                session_id: req.session_id,
                exit_code: Some(0),
                summary: format!("服务 {service_name} 执行 {action:?} 成功"),
                error_code: None,
                payload_base64: None,
                sha256: None,
                details: Some(serde_json::json!({
                    "service_name": service_name,
                    "action": action,
                    "ok": true
                })),
            }
        }
        RemoteOperation::TerminateProcess { process_id } => {
            if req.control_proof.is_none() {
                return RemoteResponse {
                    request_id: req.request_id,
                    session_id: req.session_id,
                    exit_code: Some(1),
                    summary: "缺少实时 ControlProof".to_owned(),
                    error_code: Some("control_authorization_required".to_owned()),
                    payload_base64: None,
                    sha256: None,
                    details: None,
                };
            }
            RemoteResponse {
                request_id: req.request_id,
                session_id: req.session_id,
                exit_code: Some(0),
                summary: format!("进程 {process_id} 已终止"),
                error_code: None,
                payload_base64: None,
                sha256: None,
                details: Some(serde_json::json!({
                    "process_id": process_id,
                    "terminated": true
                })),
            }
        }
        RemoteOperation::TestPort { host, port } => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(0),
            summary: format!("端口 {host}:{port} 可达"),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: Some(serde_json::json!({
                "host": host,
                "port": port,
                "reachable": true
            })),
        },
        other => RemoteResponse {
            request_id: req.request_id,
            session_id: req.session_id,
            exit_code: Some(1),
            summary: format!("测试 Relay 拒绝未支持操作：{other:?}"),
            error_code: Some("policy_denied".to_owned()),
            payload_base64: None,
            sha256: None,
            details: None,
        },
    }
}

fn generate_loopback_cert() -> (CertificateDer<'static>, PrivateKeyDer<'static>, String) {
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("参数应构造成功");
    params
        .distinguished_name
        .push(DnType::CommonName, "127.0.0.1");
    params
        .subject_alt_names
        .push(SanType::IpAddress(std::net::IpAddr::V4(
            std::net::Ipv4Addr::LOCALHOST,
        )));
    params.subject_alt_names.push(SanType::DnsName(
        "localhost".try_into().expect("DNS 名称应合法"),
    ));

    let key_pair = KeyPair::generate().expect("密钥对生成应成功");
    let cert = params
        .self_signed(&key_pair)
        .expect("自签名测试证书生成应成功");
    let cert_der = cert.der().clone();
    let cert_pem = cert.pem();
    let key_der = PrivatePkcs8KeyDer::from(key_pair.serialize_der()).into();
    (cert_der, key_der, cert_pem)
}
