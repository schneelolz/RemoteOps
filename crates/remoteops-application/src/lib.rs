//! Controller、Agent 和 Relay 壳子共用的应用服务。
//!
//! 这里编排连接、Session、权限、审批、事件和审计，但不依赖 GUI、CLI 或
//! MCP 的具体交互方式。入口程序应把用户输入转换为这里的用例请求，再把
//! 结果转换成自己的界面事件。
#![allow(clippy::missing_errors_doc)]

mod tool_center_client;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicU64, Ordering},
    },
};

use base64::Engine as _;
use chrono::Utc;
use remoteops_audit::{JsonlAuditStore, Redactor, sha256_bytes};
use remoteops_domain::{
    AccessCode, ApprovalId, ApprovalState, AuditEvent, ConnectionDescriptor, ConnectionState,
    ControllerOwnerId, DomainError, EventPayload, EventSource, PermissionMode, RemoteEvent,
    RemoteOperation, RequestId, SessionId, TargetContext,
};
use remoteops_policy::{DefaultPolicy, PolicyDecision};
pub use remoteops_protocol::ControllerKind;
use remoteops_protocol::{
    ApprovalDecision, ApprovalRequest, ApprovalResult, ClientHello, ControlProof,
    ControlStateRequest, ControlStateResult, ControllerControlModeUpdate, ControllerHello,
    GlobalGuide, PROTOCOL_VERSION, PairResult, PairingErrorCode, ReleaseSessionRequest,
    ReleaseSessionResult, RemoteRequest, RemoteResponse, SessionControlState, WireMessage,
    connect_tls, load_client_config, load_native_client_config, load_pinned_client_config,
    read_frame, write_frame,
};
use remoteops_session::ConnectionRegistry;
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::{Mutex, broadcast, mpsc, oneshot, watch},
    time::{Duration as TokioDuration, Instant, interval, sleep, timeout, timeout_at},
};
use tokio_rustls::{client::TlsStream, rustls::ClientConfig};
use tracing::warn;

const CONTROLLER_CONNECT_TIMEOUT: TokioDuration = TokioDuration::from_secs(20);
const CONTROLLER_HEARTBEAT_TIMEOUT: TokioDuration = TokioDuration::from_secs(45);

/// 默认远程操作等待预算（3 分钟）。
pub const DEFAULT_OPERATION_WAIT_BUDGET: TokioDuration = TokioDuration::from_mins(3);
/// 外部资源工具调用（`call_resource_tool`）等待预算：覆盖 Agent 侧 `ResourceTool.timeout_secs` 上限 300 秒 + 15 秒传输缓冲。
pub const RESOURCE_TOOL_CALL_WAIT_BUDGET: TokioDuration = TokioDuration::from_secs(315);
/// 单次命令或持久 Shell 命令默认执行超时（秒）。
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 120;
/// 单次命令或持久 Shell 命令允许的最大执行超时（秒）。
pub const MAX_COMMAND_TIMEOUT_SECS: u64 = 600;
/// 命令等待预算在 Agent 执行超时之上叠加的传输缓冲（秒）。
pub const COMMAND_WAIT_BUFFER_SECS: u64 = 30;

/// 按远程操作类型与声明超时计算 Controller/MCP 侧等待预算。
///
/// - `CallResourceTool` 使用 315 秒（300 秒工具执行上限 + 15 秒传输缓冲）；
/// - `RunCommand` / `RunShellCommand` 按 `timeout_secs.unwrap_or(120).clamp(1, 600) + 30` 动态计算（最长 630 秒，在 915 秒硬上限内）；
/// - 其余普通操作保持默认 3 分钟（180 秒）。
#[must_use]
pub fn operation_wait_budget(operation: &RemoteOperation) -> TokioDuration {
    match operation {
        RemoteOperation::CallResourceTool { .. } => RESOURCE_TOOL_CALL_WAIT_BUDGET,
        RemoteOperation::RunCommand { timeout_secs, .. }
        | RemoteOperation::RunShellCommand { timeout_secs, .. } => {
            let effective_timeout = timeout_secs
                .unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS)
                .clamp(1, MAX_COMMAND_TIMEOUT_SECS);
            TokioDuration::from_secs(effective_timeout + COMMAND_WAIT_BUFFER_SECS)
        }
        _ => DEFAULT_OPERATION_WAIT_BUDGET,
    }
}

/// 应用服务错误。
#[derive(Debug, Error)]
pub enum ApplicationError {
    /// 领域规则拒绝操作。
    #[error(transparent)]
    Domain(#[from] DomainError),
    /// 操作需要人工审批。
    #[error("操作需要人工审批：{approval_id}")]
    ApprovalRequired {
        /// 新建的审批标识。
        approval_id: ApprovalId,
        /// 审批原因。
        reason: String,
    },
    /// 操作被策略拒绝。
    #[error("操作被策略拒绝：{0}")]
    PolicyDenied(String),
    /// 审批不存在或尚未批准。
    #[error("审批不存在或尚未批准")]
    ApprovalNotGranted,
    /// TLS、Relay 或本地传输失败。
    #[error("远程传输失败：{0}")]
    Transport(String),
    /// Agent 返回了远程执行错误。
    #[error("远程操作失败 [{code}]：{message}")]
    Remote {
        /// 稳定远程错误码。
        code: String,
        /// 远程安全摘要。
        message: String,
    },
    /// 等待远程响应超时。
    #[error("等待远程响应超时")]
    Timeout,
    /// 业务响应超时；远端可能仍在执行，不能据此安全重试。
    #[error(
        "等待远程请求 {request_id} 响应超时；执行状态未知，远端操作未确认取消，请先核查状态，不要自动重试"
    )]
    OperationTimedOut {
        /// 用于查询审计或显式取消的原始请求标识。
        request_id: RequestId,
    },
    /// 审计日志写入或导出失败。
    #[error("审计日志失败：{0}")]
    Audit(String),
}

/// Controller 壳子共用的连接、目标和审批服务。
pub struct ControllerCore {
    registry: ConnectionRegistry,
    policy: DefaultPolicy,
}

fn clear_runtime_paths(connection: &mut ConnectionDescriptor) {
    if let Some(context) = connection.target_context.as_mut() {
        context.transfer_root = None;
        context.ssh_trust_cli = None;
    }
}

impl Default for ControllerCore {
    fn default() -> Self {
        Self {
            registry: ConnectionRegistry::new(),
            policy: DefaultPolicy::default(),
        }
    }
}

impl ControllerCore {
    /// 新增或更新 Relay 返回的连接。
    pub fn upsert_connection(
        &mut self,
        mut connection: ConnectionDescriptor,
    ) -> ConnectionDescriptor {
        if connection.state != ConnectionState::Online {
            clear_runtime_paths(&mut connection);
        }
        self.registry.upsert(connection)
    }

    fn invalidate_runtime_paths(&mut self, session_id: SessionId) {
        if let Some(mut connection) = self.registry.get(session_id).cloned() {
            clear_runtime_paths(&mut connection);
            self.registry.upsert(connection);
        }
    }

    fn cache_refreshed_context(
        &mut self,
        expected: &ConnectionDescriptor,
        context: TargetContext,
    ) -> Result<TargetContext, ApplicationError> {
        context.validate().map_err(ApplicationError::Transport)?;
        let mut current = self
            .registry
            .get(expected.session_id)
            .cloned()
            .ok_or_else(|| ApplicationError::Transport("目标会话已结束".into()))?;
        if current.state != ConnectionState::Online
            || current.agent_instance_id != expected.agent_instance_id
            || current.credential_encryption_key_id != expected.credential_encryption_key_id
        {
            return Err(ApplicationError::Transport(
                "目标进程或连接已换代，请重新读取运行事实".into(),
            ));
        }
        current.target_context = Some(context.clone());
        self.registry.upsert(current);
        Ok(context)
    }

    /// 返回全部连接。
    #[must_use]
    pub fn list_connections(&self) -> Vec<ConnectionDescriptor> {
        self.registry.list()
    }

    /// 按会话标识取得连接。
    #[must_use]
    pub fn get_connection(&self, session_id: SessionId) -> Option<&ConnectionDescriptor> {
        self.registry.get(session_id)
    }

    /// 解析会话 UUID、默认编号或别名。
    pub fn resolve_target(&self, target: &str) -> Result<SessionId, ApplicationError> {
        Ok(self.registry.resolve(target)?)
    }

    /// 修改连接别名。
    pub fn set_alias(
        &mut self,
        session_id: SessionId,
        alias: impl Into<String>,
    ) -> Result<(), ApplicationError> {
        Ok(self.registry.set_alias(session_id, alias)?)
    }

    /// 人工接管写入权。
    pub fn human_takeover(&mut self, session_id: SessionId) -> Result<(), ApplicationError> {
        Ok(self.registry.human_takeover(session_id)?)
    }

    /// 释放人工接管，使会话回到 AI 按策略工作的状态。
    pub fn release_human_takeover(
        &mut self,
        session_id: SessionId,
    ) -> Result<(), ApplicationError> {
        Ok(self.registry.release_human_takeover(session_id)?)
    }

    /// 从当前控制端移除连接。
    pub fn remove_connection(
        &mut self,
        session_id: SessionId,
    ) -> Result<ConnectionDescriptor, ApplicationError> {
        Ok(self.registry.remove(session_id)?)
    }

    /// 将当前所有连接标记为传输重连中。
    pub fn mark_all_reconnecting(&mut self) {
        self.registry.mark_all_reconnecting();
        for mut connection in self.registry.list() {
            clear_runtime_paths(&mut connection);
            self.registry.upsert(connection);
        }
    }

    /// 根据策略创建可发送的远程请求，必要时生成审批。
    pub fn prepare_request(
        &mut self,
        session_id: SessionId,
        source: EventSource,
        operation: RemoteOperation,
        approval_id: Option<ApprovalId>,
    ) -> Result<RemoteRequest, ApplicationError> {
        let connection = self
            .registry
            .get(session_id)
            .ok_or(ApplicationError::Domain(DomainError::ConnectionNotFound))?;
        if operation.is_resource_tool()
            && (connection.environment.protocol_version < 18
                || !connection
                    .target_context
                    .as_ref()
                    .is_some_and(resource_tools_supported))
        {
            return Err(ApplicationError::PolicyDenied(
                "resource_tools_unsupported: 目标未启用资源工具协议v1".into(),
            ));
        }
        if operation.is_visual() {
            let reason = if connection.environment.protocol_version < 18 {
                Some("host_context_unknown")
            } else if matches!(operation, RemoteOperation::VisualObserve { .. }) {
                // 显式只读观察可恢复已识别的暂态故障，Agent 仍在执行前重新校验能力。
                connection
                    .target_context
                    .as_ref()
                    .map_or(Some("host_context_unknown"), |context| {
                        if context.visual_probe_allowed() {
                            None
                        } else {
                            Some(
                                context
                                    .visual_disabled_reason()
                                    .unwrap_or("host_context_unknown"),
                            )
                        }
                    })
            } else {
                connection.target_context.as_ref().map_or(
                    Some("host_context_unknown"),
                    TargetContext::visual_disabled_reason,
                )
            };
            if let Some(reason) = reason {
                return Err(ApplicationError::Remote {
                    code: reason.to_owned(),
                    message: "当前目标上下文未允许图形操作".to_owned(),
                });
            }
        }

        match self.policy.evaluate(source, &operation) {
            PolicyDecision::Allow | PolicyDecision::RequireApproval { .. } => {}
            PolicyDecision::Deny { reason } => {
                return Err(ApplicationError::PolicyDenied(reason));
            }
        }

        Ok(RemoteRequest {
            request_id: RequestId::new(),
            session_id,
            source,
            operation,
            approval_id,
            payload_base64: None,
            control_proof: None,
        })
    }
}

/// Controller 连接配置。
#[derive(Clone, Debug)]
pub struct RelayClientConfig {
    /// Relay 地址，例如 `127.0.0.1:7443`。
    pub relay_address: String,
    /// TLS 证书中的服务名或 IP。
    pub server_name: String,
    /// Relay 自签名 CA/证书路径；为空时使用操作系统可信根。
    pub ca_certificate: Option<PathBuf>,
    /// 用户确认并固定的 Relay 叶证书 SHA-256 指纹。
    pub tls_fingerprint: Option<String>,
    /// Controller 本地 JSON Lines 审计文件；为空时不持久化。
    pub audit_log: Option<PathBuf>,
    /// Relay 用于确定可信事件来源和审批权限的控制端类型。
    pub controller_kind: ControllerKind,
    /// Human 与 AI Controller 共同使用的稳定 Owner 标识。
    pub owner_id: ControllerOwnerId,
    /// Human 配对时请求的会话权限；AI 首次配对只能使用默认审批模式。
    pub permission_mode: PermissionMode,
    /// 与控制端类型对应的 Relay 认证令牌。
    pub authentication_token: String,
    /// 传输中断后的重连间隔。
    pub reconnect_delay: TokioDuration,
}

/// 一次远程执行的响应和可选事件。
#[derive(Clone, Debug)]
pub struct OperationResult {
    /// Relay/Agent 返回的结构化响应。
    pub response: RemoteResponse,
}

/// 已经发往 Agent、可等待或由同一 Controller 取消的远程操作。
pub struct PendingOperation {
    /// 原始远程请求标识。
    pub request_id: RequestId,
    /// Agent 最终响应通道。
    receiver: oneshot::Receiver<Result<RemoteResponse, ApplicationError>>,
    registration: PendingRegistration,
}

impl PendingOperation {
    /// 等待远程操作完成。超时或放弃等待只清理本地注册，不代表远端已取消。
    pub async fn wait(self) -> Result<OperationResult, ApplicationError> {
        self.wait_for(DEFAULT_OPERATION_WAIT_BUDGET).await
    }

    /// 以明确预算等待同一远端请求，不创建或重放任务。
    /// # Errors
    /// 超时不代表远端取消；调用方必须保留原请求标识。
    pub async fn wait_for(
        self,
        budget: TokioDuration,
    ) -> Result<OperationResult, ApplicationError> {
        let Self {
            request_id,
            receiver,
            registration,
        } = self;
        let response = timeout(budget.min(TokioDuration::from_secs(915)), receiver)
            .await
            .map_err(|_| ApplicationError::OperationTimedOut { request_id })?
            .map_err(|_| ApplicationError::Transport("远程响应通道已关闭".to_owned()))??;
        drop(registration);
        Ok(OperationResult { response })
    }
}

/// 注册表只进行短时内存操作；同步锁使 future 被丢弃时也能立即回收。
#[derive(Default)]
struct PendingRegistry(StdMutex<BTreeMap<RequestId, PendingRemoteResponse>>);

impl PendingRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<RequestId, PendingRemoteResponse>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct PendingRegistration {
    request_id: RequestId,
    pending: Arc<PendingRegistry>,
}

impl Drop for PendingRegistration {
    fn drop(&mut self) {
        self.pending.lock().remove(&self.request_id);
    }
}

struct ClientInner {
    human_denial: watch::Sender<Option<(String, String)>>,
    test_pairing_supported: std::sync::atomic::AtomicBool,
    bridge_protocol_version: AtomicU64,
    guide_supported: std::sync::atomic::AtomicBool,
    desktop_version: AtomicU64,
    desktop_events: broadcast::Sender<remoteops_protocol::desktop::DesktopEvent>,
    tcp_forward_version: AtomicU64,
    config: RelayClientConfig,
    tls_config: Arc<ClientConfig>,
    controller_instance_id: remoteops_domain::ControllerInstanceId,
    host_identity: remoteops_host_identity::HostIdentity,
    transport: Mutex<Option<ActiveTransport>>,
    transport_generation: AtomicU64,
    // 每次握手重新采集，不从协议18本身推断资源能力。
    resource_tools_schema_version: AtomicU64,
    tool_center: tool_center_client::ToolCenterClientState,
    release_catalog: std::sync::RwLock<Option<remoteops_protocol::release::ReleaseCatalog>>,
    global_guide: Arc<std::sync::RwLock<GlobalGuide>>,
    guide_pending:
        Mutex<BTreeMap<RequestId, oneshot::Sender<Result<GlobalGuide, ApplicationError>>>>,
    tcp_open_pending:
        Mutex<BTreeMap<RequestId, oneshot::Sender<Result<WireMessage, ApplicationError>>>>,
    tcp_events: broadcast::Sender<WireMessage>,
    connected: watch::Sender<bool>,
    core: Mutex<ControllerCore>,
    pending: Arc<PendingRegistry>,
    pair_pending: Mutex<BTreeMap<RequestId, PendingPairRequest>>,
    release_pending: Mutex<BTreeMap<RequestId, oneshot::Sender<ReleaseSessionResult>>>,
    approval_pending: Mutex<BTreeMap<RequestId, oneshot::Sender<ApprovalResult>>>,
    controller_modes: Mutex<Vec<ControllerControlModeUpdate>>,
    control_pending: Mutex<BTreeMap<RequestId, oneshot::Sender<ControlStateResult>>>,
    control_states: Mutex<BTreeMap<SessionId, SessionControlState>>,
    known_pairings: Mutex<BTreeMap<AccessCode, SessionId>>,
    // 受管连接不保留已兑换的一次码，凭据仅存在本Controller进程。
    managed_pairings: Mutex<BTreeMap<SessionId, String>>,
    automatic_pair_pending: Mutex<BTreeMap<RequestId, (Option<AccessCode>, SessionId)>>,
    events: broadcast::Sender<RemoteEvent>,
    event_history: Mutex<VecDeque<RemoteEvent>>,
    audit: Option<Arc<JsonlAuditStore>>,
}

struct PendingPairRequest {
    expected_agent_id: Option<remoteops_domain::AgentInstanceId>,
    // 仅由仍在等待的人工请求建立连接并记录恢复目标。
    pairing_code: AccessCode,
    // 只记录本请求等待期间已结束的会话，随请求完成或取消一起释放。
    excluded_sessions: BTreeSet<SessionId>,
    // 同一传输只发送一次；重连时复用同一请求标识进行幂等兑换。
    last_sent_generation: Option<u64>,
    sender: oneshot::Sender<PairResult>,
}

struct PendingRemoteResponse {
    /// 请求发送时绑定的不可变目标会话。
    session_id: SessionId,
    // 资源失败响应需要保留回退与未知结果元数据。
    resource_operation: bool,
    /// 仅向原始等待者交付匹配的响应。
    sender: oneshot::Sender<Result<RemoteResponse, ApplicationError>>,
}

enum PendingResponseMatch {
    Matched(PendingRemoteResponse),
    SessionMismatch(SessionId),
    NotFound,
}

#[derive(Clone)]
struct ActiveTransport {
    generation: u64,
    sender: mpsc::UnboundedSender<WireMessage>,
    tcp_sender: mpsc::Sender<WireMessage>,
}

/// Controller Core 的真实 Relay 客户端。
#[derive(Clone)]
pub struct RelayClient {
    inner: Arc<ClientInner>,
}

impl RelayClient {
    /// 连接 Relay 并启动可自动恢复的传输任务。
    pub async fn connect(
        config: RelayClientConfig,
        controller_instance_id: remoteops_domain::ControllerInstanceId,
    ) -> Result<Self, ApplicationError> {
        if config.authentication_token.len() < 32 {
            return Err(ApplicationError::Transport(
                "Controller 认证令牌必须至少包含 32 个字节".to_owned(),
            ));
        }
        let tls_config = if let Some(certificate_path) = config.ca_certificate.as_deref() {
            load_client_config(certificate_path)
        } else if let Some(fingerprint) = config.tls_fingerprint.as_deref() {
            timeout(
                CONTROLLER_CONNECT_TIMEOUT,
                load_pinned_client_config(&config.relay_address, &config.server_name, fingerprint),
            )
            .await
            .map_err(|_| ApplicationError::Transport("获取 Relay TLS 证书超时".to_owned()))?
        } else {
            load_native_client_config()
        }
        .map_err(|error| ApplicationError::Transport(error.to_string()))?;
        let (events, _) = broadcast::channel(512);
        let (connected, _) = watch::channel(false);
        let audit = config
            .audit_log
            .clone()
            .map(JsonlAuditStore::new)
            .map(Arc::new);
        let inner = Arc::new(ClientInner {
            human_denial: watch::channel(None).0,
            guide_supported: std::sync::atomic::AtomicBool::new(false),
            test_pairing_supported: std::sync::atomic::AtomicBool::new(false),
            bridge_protocol_version: AtomicU64::new(0),
            tcp_forward_version: AtomicU64::new(0),
            config,
            tls_config,
            controller_instance_id,
            host_identity: remoteops_host_identity::collect(),
            transport: Mutex::new(None),
            transport_generation: AtomicU64::new(0),
            resource_tools_schema_version: AtomicU64::new(0),
            tool_center: tool_center_client::ToolCenterClientState::default(),
            release_catalog: std::sync::RwLock::default(),
            global_guide: Arc::new(std::sync::RwLock::new(GlobalGuide::default())),
            guide_pending: Mutex::new(BTreeMap::new()),
            tcp_open_pending: Mutex::new(BTreeMap::new()),
            tcp_events: broadcast::channel(256).0,
            desktop_events: broadcast::channel(128).0,
            desktop_version: AtomicU64::new(0),
            connected,
            core: Mutex::new(ControllerCore::default()),
            pending: Arc::new(PendingRegistry::default()),
            pair_pending: Mutex::new(BTreeMap::new()),
            release_pending: Mutex::new(BTreeMap::new()),
            approval_pending: Mutex::new(BTreeMap::new()),
            controller_modes: Mutex::new(Vec::new()),
            control_pending: Mutex::new(BTreeMap::new()),
            control_states: Mutex::new(BTreeMap::new()),
            known_pairings: Mutex::new(BTreeMap::new()),
            managed_pairings: Mutex::new(BTreeMap::new()),
            automatic_pair_pending: Mutex::new(BTreeMap::new()),
            events,
            event_history: Mutex::new(VecDeque::with_capacity(2048)),
            audit,
        });

        let (initial_sender, initial_receiver) = oneshot::channel();
        tokio::spawn(connection_supervisor(inner.clone(), initial_sender));
        initial_receiver
            .await
            .map_err(|_| ApplicationError::Transport("Controller 连接任务意外退出".to_owned()))??;

        Ok(Self { inner })
    }

    /// 返回后台确认的人工设备授权拒绝原因。
    #[must_use]
    pub fn human_denial(&self) -> Option<(String, String)> {
        self.inner.human_denial.borrow().clone()
    }

    /// 返回 Controller 当前是否已经连接 Relay。
    #[must_use]
    pub fn is_connected(&self) -> bool {
        *self.inner.connected.borrow()
    }

    /// 查询当前在线 Relay 公告的已发布版本及与本机的关系。
    #[must_use]
    pub fn published_version(&self, product: &str, local: &str) -> Option<(String, &'static str)> {
        if !self.is_connected() {
            return None;
        }
        self.inner
            .release_catalog
            .read()
            .ok()?
            .as_ref()?
            .compare(product, std::env::consts::OS, std::env::consts::ARCH, local)
            .map(|(v, s)| (v.to_owned(), s))
    }

    /// 返回最近一次由 Relay 确认的全局操作指引。
    #[must_use]
    pub fn global_guide(&self) -> GlobalGuide {
        self.inner
            .global_guide
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// 当前 Relay 欢迎消息是否提供全局指引。
    #[must_use]
    pub fn supports_global_guide(&self) -> bool {
        self.inner.guide_supported.load(Ordering::Acquire)
    }

    /// 显式从 Relay 重新读取全局操作指引，不重启传输或重放远程请求。
    pub async fn refresh_global_guide(&self) -> Result<GlobalGuide, ApplicationError> {
        if self.is_connected() && !self.supports_global_guide() {
            return Err(ApplicationError::Remote {
                code: "global_guide_unsupported".into(),
                message: "当前 Relay 未声明全局指引接口，请更新 Relay".into(),
            });
        }
        let request_id = RequestId::new();
        let (sender, receiver) = oneshot::channel();
        self.inner
            .guide_pending
            .lock()
            .await
            .insert(request_id, sender);
        if let Err(error) = self
            .send_wire(WireMessage::GlobalGuideRequest { request_id })
            .await
        {
            self.inner.guide_pending.lock().await.remove(&request_id);
            return Err(error);
        }
        match timeout(TokioDuration::from_secs(15), receiver).await {
            Ok(Ok(Ok(guide))) => Ok(guide),
            Ok(Ok(Err(error))) => Err(error),
            Ok(Err(_)) => Err(ApplicationError::Transport(
                "Relay 指引响应通道已关闭".into(),
            )),
            Err(_) => {
                self.inner.guide_pending.lock().await.remove(&request_id);
                Err(ApplicationError::Transport("Relay 全局指引刷新超时".into()))
            }
        }
    }

    /// 检查当前中继的人工桌面能力。
    #[must_use]
    pub fn supports_desktop(&self) -> bool {
        self.is_connected()
            && self.inner.config.controller_kind == ControllerKind::Human
            && self.inner.desktop_version.load(Ordering::Acquire) == 1
    }

    /// 订阅已绑定桌面的生命周期事件。
    #[must_use]
    pub fn desktop_events(&self) -> broadcast::Receiver<remoteops_protocol::desktop::DesktopEvent> {
        self.inner.desktop_events.subscribe()
    }

    /// 发送人工面板事件。每条事件还须由中继按当前绑定核验。
    pub async fn desktop_command(
        &self,
        event: remoteops_protocol::desktop::DesktopEvent,
    ) -> Result<(), ApplicationError> {
        if !self.supports_desktop() {
            return Err(ApplicationError::Transport(
                "当前连接无法打开人工桌面".into(),
            ));
        }
        self.send_wire(WireMessage::Desktop(event)).await
    }

    /// 复用当前控制端的 TLS 信任配置，接入一次性媒体通道。
    pub async fn desktop_media(
        &self,
        ticket: remoteops_protocol::desktop::Ticket,
    ) -> Result<impl AsyncRead + Unpin + Send + 'static, ApplicationError> {
        let mut stream = connect_tls(
            &self.inner.config.relay_address,
            &self.inner.config.server_name,
            self.inner.tls_config.clone(),
        )
        .await
        .map_err(|e| ApplicationError::Transport(e.to_string()))?;
        write_frame(&mut stream, &WireMessage::DesktopMedia(ticket))
            .await
            .map_err(|e| ApplicationError::Transport(e.to_string()))?;
        Ok(stream)
    }

    /// 订阅持续 TCP 转发的入站数据和关闭事件。
    #[must_use]
    pub fn subscribe_tcp_events(&self) -> broadcast::Receiver<WireMessage> {
        self.inner.tcp_events.subscribe()
    }
    /// 当前 Relay 已确认支持授权转发 v2。
    #[must_use]
    pub fn supports_tcp_forward(&self) -> bool {
        self.is_connected() && self.inner.tcp_forward_version.load(Ordering::Acquire) == 2
    }

    /// 发送有界转发数据或生命周期帧，不建立或重放远端操作。
    pub async fn send_tcp_frame(
        &self,
        frame: remoteops_protocol::tcp_forward::TcpForwardFrame,
    ) -> Result<(), ApplicationError> {
        if !self.supports_tcp_forward() {
            return Err(ApplicationError::Transport(
                "Relay 未连接或不支持 TCP 转发 v2".into(),
            ));
        }
        let transport = self
            .inner
            .transport
            .lock()
            .await
            .clone()
            .ok_or_else(|| ApplicationError::Transport("Relay TCP 传输已经断开".into()))?;
        transport
            .tcp_sender
            .send(WireMessage::TcpForwardV2(frame))
            .await
            .map_err(|_| ApplicationError::Transport("Relay TCP 发送通道已经关闭".into()))
    }

    /// 读取当前绑定的目标策略及管理员申请步骤。
    pub async fn tcp_forward_policy(
        &self,
        session_id: SessionId,
    ) -> Result<remoteops_protocol::tcp_forward::TcpForwardPolicySnapshot, ApplicationError> {
        if !self.supports_tcp_forward() {
            return Err(ApplicationError::Transport(
                "Relay 不支持在线 TCP 策略查询，请升级 Relay".into(),
            ));
        }
        let request_id = RequestId::new();
        let mut events = self.subscribe_tcp_events();
        self.send_wire(WireMessage::TcpForwardPolicyRequest {
            request_id,
            session_id,
        })
        .await?;
        timeout(TokioDuration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Ok(WireMessage::TcpForwardPolicyResponse {
                        request_id: reply,
                        snapshot,
                        error,
                    }) if reply == request_id => {
                        return snapshot.ok_or_else(|| ApplicationError::Remote {
                            code: "tcp_policy_denied".into(),
                            message: error.unwrap_or_else(|| "TCP 策略不可用".into()),
                        });
                    }
                    Ok(_) => {}
                    Err(_) => {
                        return Err(ApplicationError::Transport("TCP 策略响应通道中断".into()));
                    }
                }
            }
        })
        .await
        .map_err(|_| ApplicationError::Transport("TCP 策略查询超时".into()))?
    }

    /// 请求 Relay/Agent 创建一条固定目标的持续 TCP 转发。
    pub async fn open_tcp_forward(
        &self,
        session_id: SessionId,
        target_host: String,
        target_port: u16,
        max_connections: u16,
    ) -> Result<WireMessage, ApplicationError> {
        let request_id = RequestId::new();
        let (sender, receiver) = oneshot::channel();
        self.inner
            .tcp_open_pending
            .lock()
            .await
            .insert(request_id, sender);
        if let Err(error) = self
            .send_wire(WireMessage::TcpForwardOpen {
                request_id,
                session_id,
                target_host,
                target_port,
                max_connections,
            })
            .await
        {
            self.inner.tcp_open_pending.lock().await.remove(&request_id);
            return Err(error);
        }
        timeout(TokioDuration::from_secs(15), receiver)
            .await
            .map_err(|_| ApplicationError::Transport("TCP 转发创建超时".into()))?
            .map_err(|_| ApplicationError::Transport("TCP 转发响应通道已关闭".into()))?
    }

    /// 向已创建的持续 TCP 转发写入一个有界数据块。
    pub async fn send_tcp_forward_data(
        &self,
        forward_id: RequestId,
        connection_id: RequestId,
        data: &[u8],
        eof: bool,
    ) -> Result<(), ApplicationError> {
        if data.len() > 64 * 1024 {
            return Err(ApplicationError::Transport(
                "TCP 转发数据块超过 64 KiB".into(),
            ));
        }
        self.send_wire(WireMessage::TcpForwardData {
            forward_id,
            connection_id,
            data_base64: base64::engine::general_purpose::STANDARD.encode(data),
            eof,
        })
        .await
    }

    /// 关闭持续 TCP 转发或其中一个连接。
    pub async fn close_tcp_forward(
        &self,
        forward_id: RequestId,
        connection_id: Option<RequestId>,
        reason: String,
    ) -> Result<(), ApplicationError> {
        self.send_wire(WireMessage::TcpForwardClose {
            forward_id,
            connection_id,
            reason,
        })
        .await
    }

    /// 当前传输已通过欢迎消息确认资源工具协议v1。
    #[must_use]
    pub fn supports_resource_tools(&self) -> bool {
        self.is_connected()
            && self
                .inner
                .resource_tools_schema_version
                .load(Ordering::Acquire)
                == 1
    }

    /// 等待传输在指定时限内恢复。
    pub async fn wait_until_connected(
        &self,
        timeout_duration: TokioDuration,
    ) -> Result<(), ApplicationError> {
        if self.is_connected() {
            return Ok(());
        }
        let mut receiver = self.inner.connected.subscribe();
        timeout(timeout_duration, async move {
            loop {
                receiver.changed().await.map_err(|_| {
                    ApplicationError::Transport("Controller 连接任务已经退出".to_owned())
                })?;
                if *receiver.borrow() {
                    return Ok(());
                }
            }
        })
        .await
        .map_err(|_| ApplicationError::Timeout)?
    }

    /// 订阅人工、AI 和 Agent 的统一事件流。
    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<RemoteEvent> {
        self.inner.events.subscribe()
    }

    /// 使用配对码绑定一个 Agent。
    ///
    /// # Errors
    ///
    /// 配对码无效、Relay 拒绝配对、连接超时或返回不完整连接信息时失败。
    /// 成功后才会把连接加入当前 Controller 的 Session 列表。
    pub async fn pair(
        &self,
        pairing_code: impl Into<remoteops_domain::AccessCode>,
    ) -> Result<ConnectionDescriptor, ApplicationError> {
        self.pair_for_agent(pairing_code.into(), None).await
    }

    /// 使用控制码配对，并可在建立会话前核对目标设备身份。
    ///
    /// # Errors
    ///
    /// Relay 不支持设备核对、设备不匹配或配对失败时返回错误。
    pub async fn pair_for_agent(
        &self,
        pairing_code: impl Into<remoteops_domain::AccessCode>,
        expected_agent_id: Option<remoteops_domain::AgentInstanceId>,
    ) -> Result<ConnectionDescriptor, ApplicationError> {
        let pairing_code = pairing_code.into();
        let deadline = Instant::now() + TokioDuration::from_secs(20);
        let request_id = RequestId::new();
        let (sender, receiver) = oneshot::channel();
        self.inner.pair_pending.lock().await.insert(
            request_id,
            PendingPairRequest {
                expected_agent_id,
                pairing_code: pairing_code.clone(),
                excluded_sessions: BTreeSet::new(),
                last_sent_generation: None,
                sender,
            },
        );
        // 未收到结果的兑换请求跨传输保留；只重发配对，不重放任何远程操作。
        let transport = self.inner.transport.lock().await.clone();
        if let Some(transport) = transport {
            let _ =
                send_pending_pairings(&self.inner, &transport.sender, transport.generation).await;
        }
        let response = timeout_at(deadline, receiver).await;
        self.inner.pair_pending.lock().await.remove(&request_id);
        let result = response
            .map_err(|_| ApplicationError::Timeout)?
            .map_err(|_| ApplicationError::Transport("Relay 配对响应通道已关闭".to_owned()))?;
        if result.error.is_some() || result.error_code.is_some() {
            return Err(ApplicationError::Remote {
                code: "pairing_failed".to_owned(),
                message: result.error.unwrap_or_else(|| "Relay 拒绝配对".to_owned()),
            });
        }
        let connection = result.connection.ok_or_else(|| ApplicationError::Remote {
            code: "pairing_failed".to_owned(),
            message: "Relay 未返回连接描述".to_owned(),
        })?;
        self.append_audit(AuditEvent {
            session_id: connection.session_id,
            request_id: Some(request_id),
            owner_id: Some(self.inner.config.owner_id),
            controller_instance_id: Some(self.inner.controller_instance_id),
            source: EventSource::Human,
            action: "pair_connection".to_owned(),
            result: format!(
                "paired agent_instance_id={} hostname={}",
                connection.agent_instance_id, connection.hostname
            ),
            approval: ApprovalState::NotRequired,
            permission_mode: self.inner.config.permission_mode,
            occurred_at: Utc::now(),
        })?;
        Ok(connection)
    }

    /// 向 Relay 申请一项与 `session_id` 和完整操作绑定的审批。
    ///
    /// # Errors
    ///
    /// 目标无法解析、Relay 不可用或审批响应超时都会返回错误。该方法只创建
    /// 审批请求，不代表操作已经获批。
    pub async fn request_approval(
        &self,
        target: &str,
        operation: RemoteOperation,
    ) -> Result<ApprovalResult, ApplicationError> {
        let session_id = self.resolve_target(target).await?;
        let request_id = RequestId::new();
        let (sender, receiver) = oneshot::channel();
        self.inner
            .approval_pending
            .lock()
            .await
            .insert(request_id, sender);
        if let Err(error) = self
            .send_wire(WireMessage::ApprovalRequest(ApprovalRequest {
                request_id,
                session_id,
                operation,
            }))
            .await
        {
            self.inner.approval_pending.lock().await.remove(&request_id);
            return Err(error);
        }
        receive_pending(
            &self.inner.approval_pending,
            request_id,
            receiver,
            TokioDuration::from_secs(20),
            "Relay 审批响应通道已关闭",
        )
        .await
    }

    /// 由已认证的人工 Controller 批准或拒绝一项精确操作。
    ///
    /// # Errors
    ///
    /// AI Controller 调用此方法会被拒绝；Session、审批 ID 或操作内容不匹配
    /// 时 Relay 也会拒绝该决定。审批决定通过后仍由 Agent 执行最终校验。
    pub async fn decide_approval(
        &self,
        session_id: SessionId,
        operation: RemoteOperation,
        approval_id: ApprovalId,
        approved: bool,
    ) -> Result<ApprovalResult, ApplicationError> {
        if self.inner.config.controller_kind != ControllerKind::Human {
            return Err(ApplicationError::PolicyDenied(
                "只有人工 Controller 可以作出审批决定".to_owned(),
            ));
        }
        let request_id = RequestId::new();
        let (sender, receiver) = oneshot::channel();
        self.inner
            .approval_pending
            .lock()
            .await
            .insert(request_id, sender);
        if let Err(error) = self
            .send_wire(WireMessage::ApprovalDecision(ApprovalDecision {
                request_id,
                session_id,
                operation,
                approval_id,
                approved,
            }))
            .await
        {
            self.inner.approval_pending.lock().await.remove(&request_id);
            return Err(error);
        }
        receive_pending(
            &self.inner.approval_pending,
            request_id,
            receiver,
            TokioDuration::from_secs(20),
            "Relay 审批响应通道已关闭",
        )
        .await
    }

    /// 返回当前连接列表。
    pub async fn list_connections(&self) -> Vec<ConnectionDescriptor> {
        self.inner.core.lock().await.list_connections()
    }

    /// 查询或变更共享授权，必须等待 Relay 确认；不从本地缓存推断成功。
    pub async fn request_control_state(
        &self,
        request: ControlStateRequest,
    ) -> Result<SessionControlState, ApplicationError> {
        let request_id = request.request_id;
        let session_id = request.session_id;
        let (sender, receiver) = oneshot::channel();
        self.inner
            .control_pending
            .lock()
            .await
            .insert(request_id, sender);
        if let Err(error) = self
            .send_wire(WireMessage::ControlStateRequest(request))
            .await
        {
            self.inner.control_pending.lock().await.remove(&request_id);
            return Err(error);
        }
        let result = receive_pending(
            &self.inner.control_pending,
            request_id,
            receiver,
            TokioDuration::from_secs(5),
            "授权确认通道已关闭",
        )
        .await?;
        if let Some(error) = result.error {
            return Err(ApplicationError::Remote {
                code: "control_sync_failed".into(),
                message: error,
            });
        }
        result
            .state
            .filter(|state| state.session_id == session_id)
            .ok_or_else(|| ApplicationError::Transport("授权确认缺少匹配的会话状态".into()))
    }

    /// 从 Relay 读取当前有效授权及修订号。
    pub async fn query_control_state(
        &self,
        session_id: SessionId,
    ) -> Result<SessionControlState, ApplicationError> {
        self.request_control_state(ControlStateRequest {
            request_id: RequestId::new(),
            session_id,
            expected: None,
            mode: None,
            source: None,
        })
        .await
    }

    /// 返回最后确认的快照，仅用于展示，不用于执行授权。
    pub async fn cached_control_state(&self, session_id: SessionId) -> Option<SessionControlState> {
        self.inner
            .control_states
            .lock()
            .await
            .get(&session_id)
            .cloned()
    }

    /// 向 Relay 上报 MCP 本地控制模式，仅用于管理界面展示。
    pub async fn report_controller_control_modes(
        &self,
        controller_modes: Vec<ControllerControlModeUpdate>,
    ) -> Result<(), ApplicationError> {
        *self.inner.controller_modes.lock().await = controller_modes.clone();
        self.send_wire(WireMessage::Heartbeat {
            sent_at: Utc::now(),
            controller_modes,
        })
        .await
    }

    /// 使用 `session_id`、默认连接编号或唯一别名解析目标。
    pub async fn resolve_target(&self, target: &str) -> Result<SessionId, ApplicationError> {
        self.inner.core.lock().await.resolve_target(target)
    }

    /// 读取指定会话的历史事件。
    pub async fn read_events(
        &self,
        session_id: SessionId,
        after_sequence: Option<u64>,
        limit: usize,
    ) -> Vec<RemoteEvent> {
        let history = self.inner.event_history.lock().await;
        history
            .iter()
            .filter(|event| {
                event.session_id == session_id
                    && after_sequence.is_none_or(|sequence| event.sequence > sequence)
            })
            .take(limit.clamp(1, 500))
            .cloned()
            .collect()
    }

    /// 修改连接别名。
    pub async fn set_alias(
        &self,
        target: &str,
        alias: impl Into<String>,
    ) -> Result<(), ApplicationError> {
        let mut core = self.inner.core.lock().await;
        let session_id = core.resolve_target(target)?;
        core.set_alias(session_id, alias)
    }

    /// 人工接管指定连接。
    pub async fn human_takeover(&self, target: &str) -> Result<OperationResult, ApplicationError> {
        let mut core = self.inner.core.lock().await;
        let session_id = core.resolve_target(target)?;
        let request = core.prepare_request(
            session_id,
            EventSource::Human,
            RemoteOperation::HumanTakeover,
            None,
        )?;
        drop(core);
        let result = self
            .queue_request(request, None, None)
            .await?
            .wait()
            .await?;
        self.inner.core.lock().await.human_takeover(session_id)?;
        Ok(result)
    }

    /// 释放人工接管，让 AI 恢复按 Relay 策略工作。
    pub async fn release_human_takeover(
        &self,
        target: &str,
    ) -> Result<OperationResult, ApplicationError> {
        let mut core = self.inner.core.lock().await;
        let session_id = core.resolve_target(target)?;
        let request = core.prepare_request(
            session_id,
            EventSource::Human,
            RemoteOperation::ReleaseHumanTakeover,
            None,
        )?;
        drop(core);
        let result = self
            .queue_request(request, None, None)
            .await?
            .wait()
            .await?;
        self.inner
            .core
            .lock()
            .await
            .release_human_takeover(session_id)?;
        Ok(result)
    }

    /// 获取精确会话绑定的宿主服务介绍和业务能力。
    /// # Errors
    /// 协议、目标或权限不满足时拒绝执行。
    pub async fn describe_host_capabilities(
        &self,
        target: &str,
        source: EventSource,
    ) -> Result<OperationResult, ApplicationError> {
        self.execute(
            target,
            source,
            RemoteOperation::DescribeHostCapabilities,
            None,
            None,
            None,
        )
        .await
    }

    /// 查询发现结果中的精确宿主实例和能力版本，不自动重放。
    /// # Errors
    /// 协议、目标、参数或权限不满足时拒绝执行。
    pub async fn query_host_capability(
        &self,
        target: &str,
        source: EventSource,
        instance_id: String,
        capability_id: String,
        version: String,
        arguments: serde_json::Value,
    ) -> Result<OperationResult, ApplicationError> {
        self.execute(
            target,
            source,
            RemoteOperation::QueryHostCapability {
                instance_id,
                capability_id,
                version,
                arguments,
            },
            None,
            None,
            None,
        )
        .await
    }

    /// 根据目标字符串和策略执行远程操作。
    ///
    /// # Errors
    ///
    /// 当目标不存在、策略拒绝、需要审批、传输失败或远程操作超时时返回
    /// [`ApplicationError`]。`secret` 不允许用于传递远端凭据。
    pub async fn execute(
        &self,
        target: &str,
        source: EventSource,
        operation: RemoteOperation,
        approval_id: Option<ApprovalId>,
        payload_base64: Option<String>,
        secret: Option<String>,
    ) -> Result<OperationResult, ApplicationError> {
        if secret.is_some() {
            return Err(ApplicationError::PolicyDenied(
                "RemoteOps 协议不允许传递远端秘密".to_owned(),
            ));
        }
        let wait_budget = operation_wait_budget(&operation);
        self.start_execute(
            target,
            source,
            operation,
            approval_id,
            payload_base64,
            secret,
        )
        .await?
        .wait_for(wait_budget)
        .await
    }

    /// 发送远程操作并立即返回可取消的请求句柄。
    ///
    /// # Errors
    ///
    /// 在请求进入传输队列前会完成目标解析、权限策略和审批状态检查；任一
    /// 检查失败都会返回错误并写入脱敏审计记录。
    pub async fn start_execute(
        &self,
        target: &str,
        source: EventSource,
        operation: RemoteOperation,
        approval_id: Option<ApprovalId>,
        payload_base64: Option<String>,
        secret: Option<String>,
    ) -> Result<PendingOperation, ApplicationError> {
        self.start_execute_with_control(
            target,
            source,
            operation,
            approval_id,
            payload_base64,
            secret,
            None,
        )
        .await
    }

    /// 使用审批时的授权快照执行操作，不能用发送时的新快照替换。
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_with_control(
        &self,
        target: &str,
        source: EventSource,
        operation: RemoteOperation,
        approval_id: Option<ApprovalId>,
        payload_base64: Option<String>,
        secret: Option<String>,
        control_proof: Option<ControlProof>,
    ) -> Result<OperationResult, ApplicationError> {
        let wait_budget = operation_wait_budget(&operation);
        self.start_execute_with_control(
            target,
            source,
            operation,
            approval_id,
            payload_base64,
            secret,
            control_proof,
        )
        .await?
        .wait_for(wait_budget)
        .await
    }

    /// 发送携带精确授权快照的请求并返回等待句柄。
    #[allow(clippy::too_many_arguments)]
    pub async fn start_execute_with_control(
        &self,
        target: &str,
        source: EventSource,
        operation: RemoteOperation,
        approval_id: Option<ApprovalId>,
        payload_base64: Option<String>,
        secret: Option<String>,
        control_proof: Option<ControlProof>,
    ) -> Result<PendingOperation, ApplicationError> {
        if matches!(
            operation,
            RemoteOperation::DescribeHostCapabilities | RemoteOperation::QueryHostCapability { .. }
        ) && self.inner.bridge_protocol_version.load(Ordering::Acquire)
            != u64::from(remoteops_protocol::BRIDGE_PROTOCOL_VERSION)
        {
            return Err(ApplicationError::PolicyDenied(
                "bridge_protocol_unsupported: Relay未声明协议22".into(),
            ));
        }
        if secret.is_some() {
            return Err(ApplicationError::PolicyDenied(
                "RemoteOps 协议不允许传递远端秘密".to_owned(),
            ));
        }
        if operation.is_resource_tool()
            && self
                .inner
                .resource_tools_schema_version
                .load(Ordering::Acquire)
                != 1
        {
            return Err(ApplicationError::PolicyDenied(
                "resource_tools_unsupported: Relay未声明资源工具协议v1".into(),
            ));
        }
        let mut core = self.inner.core.lock().await;
        let session_id = core.resolve_target(target)?;
        let mut request =
            match core.prepare_request(session_id, source, operation.clone(), approval_id) {
                Ok(request) => request,
                Err(error) => {
                    let (approval, result) = match &error {
                        ApplicationError::ApprovalRequired { reason, .. } => {
                            (ApprovalState::Pending, reason.clone())
                        }
                        ApplicationError::PolicyDenied(reason) => {
                            (ApprovalState::Rejected, reason.clone())
                        }
                        _ => (ApprovalState::Rejected, error.to_string()),
                    };
                    drop(core);
                    self.append_audit(AuditEvent {
                        session_id,
                        request_id: None,
                        owner_id: Some(self.inner.config.owner_id),
                        controller_instance_id: Some(self.inner.controller_instance_id),
                        source,
                        action: audit_operation(&operation),
                        result,
                        approval,
                        permission_mode: self.inner.config.permission_mode,
                        occurred_at: Utc::now(),
                    })?;
                    return Err(error);
                }
            };
        drop(core);
        request.control_proof = control_proof;
        self.queue_request(request, payload_base64, secret).await
    }

    /// 取消一个尚未完成的远程请求。
    pub async fn cancel(
        &self,
        target: &str,
        request_id: RequestId,
    ) -> Result<OperationResult, ApplicationError> {
        self.execute(
            target,
            EventSource::Human,
            RemoteOperation::CancelRequest { request_id },
            None,
            None,
            None,
        )
        .await
    }

    /// 立即中止指定会话中的全部在途任务并关闭交互资源。
    ///
    /// # Errors
    ///
    /// 当目标不存在、Relay 不可用或远端拒绝停止请求时返回错误。已经提交
    /// 的终态不会被取消结果覆盖。
    pub async fn emergency_stop(&self, target: &str) -> Result<OperationResult, ApplicationError> {
        self.execute(
            target,
            EventSource::Human,
            RemoteOperation::EmergencyStop,
            None,
            None,
            None,
        )
        .await
    }

    /// 关闭远程会话并从当前控制端列表移除。
    pub async fn close_connection(
        &self,
        target: &str,
    ) -> Result<OperationResult, ApplicationError> {
        let session_id = {
            let core = self.inner.core.lock().await;
            core.resolve_target(target)?
        };
        let pending = self
            .start_execute(
                &session_id.to_string(),
                EventSource::Human,
                RemoteOperation::CloseConnection,
                None,
                None,
                None,
            )
            .await?;
        let request_id = pending.request_id;
        match pending.wait().await {
            Ok(result) => {
                self.release_session_request(session_id).await?;
                Ok(result)
            }
            Err(
                error @ (ApplicationError::Remote { .. }
                | ApplicationError::OperationTimedOut { .. }
                | ApplicationError::Timeout),
            ) => match self.release_session_request(session_id).await {
                Ok(()) => {
                    let summary = match &error {
                        ApplicationError::Remote { code, .. } if code == "agent_offline" => {
                            "Agent 当前离线，Relay 已释放会话".to_owned()
                        }
                        _ => format!("Agent 未确认关闭（{error}），Relay 已释放会话"),
                    };
                    Ok(OperationResult {
                        response: RemoteResponse {
                            request_id,
                            session_id,
                            exit_code: Some(0),
                            summary,
                            error_code: None,
                            payload_base64: None,
                            sha256: None,
                            details: None,
                        },
                    })
                }
                Err(_) => Err(error),
            },
            // Relay 传输断开或通道关闭时直接返回错误，不再等待 20 秒释放超时。
            Err(error) => Err(error),
        }
    }

    /// 仅解除发起方的临时配对，保留其他角色的终端和串口。
    pub async fn release_binding(&self, session_id: SessionId) -> Result<(), ApplicationError> {
        if self
            .inner
            .managed_pairings
            .lock()
            .await
            .contains_key(&session_id)
        {
            return Err(ApplicationError::Transport(
                "此受管授权需要通过管理端结束".into(),
            ));
        }
        self.release_session_request(session_id).await
    }

    async fn release_session_request(&self, session_id: SessionId) -> Result<(), ApplicationError> {
        let request_id = RequestId::new();
        let (sender, receiver) = oneshot::channel();
        self.inner
            .release_pending
            .lock()
            .await
            .insert(request_id, sender);
        if let Err(error) = self
            .send_wire(WireMessage::ReleaseSessionRequest(ReleaseSessionRequest {
                request_id,
                session_id,
            }))
            .await
        {
            self.inner.release_pending.lock().await.remove(&request_id);
            return Err(error);
        }
        let release = receive_pending(
            &self.inner.release_pending,
            request_id,
            receiver,
            TokioDuration::from_secs(20),
            "Relay 会话释放响应通道已关闭",
        )
        .await?;
        if release.session_id != session_id {
            return Err(ApplicationError::Transport(
                "Relay 返回了不匹配的会话释放结果".to_owned(),
            ));
        }
        if !release.released {
            return Err(ApplicationError::Remote {
                code: "session_release_failed".to_owned(),
                message: release
                    .error
                    .unwrap_or_else(|| "Relay 未确认会话绑定已经释放".to_owned()),
            });
        }
        forget_session_pairing(&self.inner, session_id).await;
        // 受管会话会先收到ConnectionRemoved，成功释放后的本地收尾必须幂等。
        let _ = self.inner.core.lock().await.remove_connection(session_id);
        self.inner.control_states.lock().await.remove(&session_id);
        fail_session_pending(
            &self.inner,
            session_id,
            "connection_closed",
            "会话已关闭，未完成操作不再等待远端结果",
        );
        Ok(())
    }

    /// 实时读取指定会话的安全上下文；不会调用图形 Provider。
    pub async fn refresh_target_context(
        &self,
        session_id: SessionId,
    ) -> Result<TargetContext, ApplicationError> {
        let expected = {
            let mut core = self.inner.core.lock().await;
            let connection = core
                .get_connection(session_id)
                .ok_or_else(|| ApplicationError::Transport("目标会话已结束".to_owned()))?;
            if connection.state != ConnectionState::Online {
                return Err(ApplicationError::Transport(
                    "目标当前未在线，运行路径未知".into(),
                ));
            }
            if connection.environment.protocol_version < 18
                || connection
                    .target_context
                    .as_ref()
                    .is_none_or(|context| context.validate().is_err())
            {
                return Err(ApplicationError::Remote {
                    code: "unsupported_mode".to_owned(),
                    message: "目标未声明安全上下文查询能力".to_owned(),
                });
            }
            let expected = connection.clone();
            core.invalidate_runtime_paths(session_id);
            expected
        };
        let transport_generation = self.inner.transport_generation.load(Ordering::Acquire);
        let agent_generation = self
            .inner
            .control_states
            .lock()
            .await
            .get(&session_id)
            .map(|state| state.agent_generation);
        let result = self
            .execute(
                &session_id.to_string(),
                EventSource::Ai,
                RemoteOperation::GetTargetContext,
                None,
                None,
                None,
            )
            .await?;
        let value = result
            .response
            .details
            .ok_or_else(|| ApplicationError::Transport("Agent 未返回目标上下文".to_owned()))?;
        let context: TargetContext = serde_json::from_value(value)
            .map_err(|_| ApplicationError::Transport("Agent 返回了无效目标上下文".to_owned()))?;
        // 锁序固定为 core → transport → control_states；状态更新不持 states 等 core。
        // 最后核验必须在取得 core 之后，且提交前不再让出临界区。
        let mut core = self.inner.core.lock().await;
        let transport = self.inner.transport.lock().await;
        let states = self.inner.control_states.lock().await;
        let current_agent_generation = states.get(&session_id).map(|state| state.agent_generation);
        if transport_generation != self.inner.transport_generation.load(Ordering::Acquire)
            || transport.as_ref().map(|active| active.generation) != Some(transport_generation)
            || agent_generation != current_agent_generation
        {
            return Err(ApplicationError::Transport(
                "运行事实查询期间连接换代，请重新读取".into(),
            ));
        }
        core.cache_refreshed_context(&expected, context)
    }

    /// 将指定会话的脱敏审计事件导出为 JSON。
    pub fn export_audit(
        &self,
        session_id: SessionId,
        destination: impl AsRef<std::path::Path>,
    ) -> Result<usize, ApplicationError> {
        let store =
            self.inner.audit.as_ref().ok_or_else(|| {
                ApplicationError::Audit("当前 Controller 未启用审计文件".to_owned())
            })?;
        store
            .export_session(session_id, destination)
            .map_err(|error| ApplicationError::Audit(error.to_string()))
    }

    async fn queue_request(
        &self,
        mut request: RemoteRequest,
        payload_base64: Option<String>,
        _secret: Option<String>,
    ) -> Result<PendingOperation, ApplicationError> {
        request.payload_base64 = payload_base64;
        let request_id = request.request_id;
        self.append_audit(AuditEvent {
            session_id: request.session_id,
            request_id: Some(request.request_id),
            owner_id: Some(self.inner.config.owner_id),
            controller_instance_id: Some(self.inner.controller_instance_id),
            source: request.source,
            action: audit_operation(&request.operation),
            result: "requested".to_owned(),
            approval: outgoing_approval_state(&request),
            permission_mode: self.inner.config.permission_mode,
            occurred_at: Utc::now(),
        })?;
        let (sender, receiver) = oneshot::channel();
        self.inner.pending.lock().insert(
            request_id,
            PendingRemoteResponse {
                resource_operation: request.operation.is_resource_tool(),
                session_id: request.session_id,
                sender,
            },
        );
        // 在下一个 await 前取得清理责任，覆盖发送 future 被取消的窗口。
        let registration = PendingRegistration {
            request_id,
            pending: self.inner.pending.clone(),
        };
        self.send_wire(WireMessage::RemoteRequest(request)).await?;
        Ok(PendingOperation {
            request_id,
            receiver,
            registration,
        })
    }

    async fn send_wire(&self, message: WireMessage) -> Result<(), ApplicationError> {
        let sender = self
            .inner
            .transport
            .lock()
            .await
            .as_ref()
            .map(|transport| transport.sender.clone())
            .ok_or_else(|| {
                ApplicationError::Transport("Controller 正在重新连接 Relay".to_owned())
            })?;
        sender
            .send(message)
            .map_err(|_| ApplicationError::Transport("Controller 传输连接已经关闭".to_owned()))
    }

    #[allow(clippy::needless_pass_by_value)]
    fn append_audit(&self, event: AuditEvent) -> Result<(), ApplicationError> {
        if let Some(store) = &self.inner.audit {
            store
                .append(&event)
                .map_err(|error| ApplicationError::Audit(error.to_string()))?;
        }
        Ok(())
    }
}

async fn receive_pending<T>(
    pending: &Mutex<BTreeMap<RequestId, oneshot::Sender<T>>>,
    request_id: RequestId,
    receiver: oneshot::Receiver<T>,
    timeout_duration: TokioDuration,
    closed_message: &str,
) -> Result<T, ApplicationError> {
    match timeout(timeout_duration, receiver).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(_)) => {
            pending.lock().await.remove(&request_id);
            Err(ApplicationError::Transport(closed_message.to_owned()))
        }
        Err(_) => {
            pending.lock().await.remove(&request_id);
            Err(ApplicationError::Timeout)
        }
    }
}

async fn connection_supervisor(
    inner: Arc<ClientInner>,
    initial_sender: oneshot::Sender<Result<(), ApplicationError>>,
) {
    let mut initial_sender = Some(initial_sender);
    loop {
        let connection = open_controller_connection(&inner).await;
        let stream = match connection {
            Ok(stream) => stream,
            Err(error) => {
                if let Some(sender) = initial_sender.take() {
                    let _ = sender.send(Err(error));
                    return;
                }
                if let ApplicationError::Remote { code, message } = &error
                    && matches!(code.as_str(), "human_expired" | "human_revoked")
                {
                    inner
                        .human_denial
                        .send_replace(Some((code.clone(), message.clone())));
                    return;
                }
                sleep(
                    inner
                        .config
                        .reconnect_delay
                        .max(TokioDuration::from_millis(250)),
                )
                .await;
                continue;
            }
        };

        let result = run_transport(inner.clone(), stream, initial_sender.take()).await;
        set_transport_disconnected(&inner, result.err()).await;
        sleep(
            inner
                .config
                .reconnect_delay
                .max(TokioDuration::from_millis(250)),
        )
        .await;
    }
}

async fn open_controller_connection(
    inner: &ClientInner,
) -> Result<TlsStream<TcpStream>, ApplicationError> {
    complete_controller_connection(inner, async {
        connect_tls(
            &inner.config.relay_address,
            &inner.config.server_name,
            inner.tls_config.clone(),
        )
        .await
        .map_err(|error| ApplicationError::Transport(error.to_string()))
    })
    .await
}

async fn complete_controller_connection<S>(
    inner: &ClientInner,
    connection: impl std::future::Future<Output = Result<S, ApplicationError>>,
) -> Result<S, ApplicationError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    timeout(CONTROLLER_CONNECT_TIMEOUT, async {
        let mut stream = connection.await?;
        exchange_controller_hello(inner, &mut stream).await?;
        Ok(stream)
    })
    .await
    .map_err(|_| {
        ApplicationError::Transport("连接 Relay 超时（TCP/TLS/ControllerWelcome）".to_owned())
    })?
}

async fn exchange_controller_hello<S>(
    inner: &ClientInner,
    stream: &mut S,
) -> Result<(), ApplicationError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_frame(
        stream,
        &WireMessage::Hello(ClientHello::Controller(ControllerHello {
            protocol_version: PROTOCOL_VERSION,
            controller_instance_id: inner.controller_instance_id,
            owner_id: inner.config.owner_id,
            kind: inner.config.controller_kind,
            auth_token: inner.config.authentication_token.clone(),
            hostname: Some(inner.host_identity.hostname.clone()),
            mac_address: inner.host_identity.mac_address.clone(),
        })),
    )
    .await
    .map_err(|error| ApplicationError::Transport(error.to_string()))?;
    match read_frame::<WireMessage, _>(stream)
        .await
        .map_err(|error| ApplicationError::Transport(error.to_string()))?
    {
        WireMessage::ControllerWelcome {
            test_pairing_supported,
            bridge_protocol_version,
            tcp_forward_version,
            desktop_version,
            protocol_version,
            resource_tools_schema_version,
            tool_center_schema_version,
            tool_feedback_schema_version,
            global_guide,
            release_catalog,
        } if protocol_version == PROTOCOL_VERSION => {
            *inner
                .release_catalog
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = release_catalog;
            inner
                .desktop_version
                .store(u64::from(desktop_version.unwrap_or(0)), Ordering::Release);
            inner.bridge_protocol_version.store(
                u64::from(bridge_protocol_version.unwrap_or(0)),
                Ordering::Release,
            );
            inner
                .test_pairing_supported
                .store(test_pairing_supported, Ordering::Release);
            inner
                .guide_supported
                .store(global_guide.is_some(), Ordering::Release);
            inner.tcp_forward_version.store(
                u64::from(tcp_forward_version.unwrap_or(0)),
                Ordering::Release,
            );
            inner.tool_center.set_capability(tool_center_schema_version);
            inner
                .tool_center
                .set_feedback_capability(tool_feedback_schema_version);
            inner.resource_tools_schema_version.store(
                u64::from(resource_tools_schema_version.unwrap_or(0)),
                Ordering::Release,
            );
            if let Some(guide) = global_guide {
                *inner
                    .global_guide
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = guide;
            }
            Ok(())
        }
        WireMessage::Error { code, message, .. } => Err(ApplicationError::Remote { code, message }),
        other => Err(ApplicationError::Transport(format!(
            "Relay 返回意外欢迎消息：{}",
            Redactor::default().redact(&format!("{other:?}"))
        ))),
    }
}

async fn run_transport(
    inner: Arc<ClientInner>,
    stream: TlsStream<TcpStream>,
    initial_sender: Option<oneshot::Sender<Result<(), ApplicationError>>>,
) -> Result<(), ApplicationError> {
    let (sender, receiver) = mpsc::unbounded_channel();
    let (tcp_sender, tcp_receiver) = mpsc::channel(32);
    let generation = {
        // 与运行事实缓存提交共用 core 边界，跳代不能发生在最后核验和提交之间。
        let _core = inner.core.lock().await;
        let mut transport = inner.transport.lock().await;
        let generation = inner
            .transport_generation
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1);
        *transport = Some(ActiveTransport {
            generation,
            sender: sender.clone(),
            tcp_sender,
        });
        generation
    };
    set_connected(&inner.connected, true);
    let initial_controller_modes = inner.controller_modes.lock().await.clone();
    if !initial_controller_modes.is_empty() {
        let _ = sender.send(WireMessage::Heartbeat {
            sent_at: Utc::now(),
            controller_modes: initial_controller_modes,
        });
    }
    if let Some(sender) = initial_sender {
        let _ = sender.send(Ok(()));
    }

    let pairing_recovery_inner = inner.clone();
    let pairing_recovery_sender = sender.clone();
    let pairing_recovery_task = tokio::spawn(async move {
        let retry_delay = pairing_recovery_inner
            .config
            .reconnect_delay
            .max(TokioDuration::from_secs(1));
        let mut retry = interval(retry_delay);
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            retry.tick().await;
            if !send_pending_pairings(
                &pairing_recovery_inner,
                &pairing_recovery_sender,
                generation,
            )
            .await
                || !send_recoverable_pairings(&pairing_recovery_inner, &pairing_recovery_sender)
                    .await
            {
                break;
            }
        }
    });

    let heartbeat_sender = sender.clone();
    let heartbeat_inner = inner.clone();
    let heartbeat_task = tokio::spawn(async move {
        let mut heartbeat = interval(TokioDuration::from_secs(15));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            heartbeat.tick().await;
            let controller_modes = heartbeat_inner.controller_modes.lock().await.clone();
            if heartbeat_sender
                .send(WireMessage::Heartbeat {
                    sent_at: Utc::now(),
                    controller_modes,
                })
                .is_err()
            {
                break;
            }
        }
    });

    let (reader, writer) = tokio::io::split(stream);
    let result = run_transport_io(inner, reader, writer, receiver, tcp_receiver).await;
    heartbeat_task.abort();
    pairing_recovery_task.abort();
    result
}

async fn send_pending_pairings(
    inner: &ClientInner,
    sender: &mpsc::UnboundedSender<WireMessage>,
    generation: u64,
) -> bool {
    let mut pending = inner.pair_pending.lock().await;
    pending.retain(|_, request| !request.sender.is_closed());
    pending.retain(|request_id, request| {
        if request.pairing_code.is_long()
            && inner.bridge_protocol_version.load(Ordering::Acquire)
                != u64::from(remoteops_protocol::BRIDGE_PROTOCOL_VERSION)
        {
            let (sender, _) = oneshot::channel();
            let _ = std::mem::replace(&mut request.sender, sender).send(PairResult {
                request_id: *request_id,
                connection: None,
                connection_resume_token: None,
                error: Some("Relay未声明长授权码协议22，请升级配套Relay".into()),
                error_code: Some(PairingErrorCode::UnsupportedMode),
            });
            return false;
        }
        if request.expected_agent_id.is_some()
            && !inner.test_pairing_supported.load(Ordering::Acquire)
        {
            let (sender, _) = oneshot::channel();
            let _ = std::mem::replace(&mut request.sender, sender).send(PairResult {
                request_id: *request_id,
                connection: None,
                connection_resume_token: None,
                error: Some("Relay 不支持核对预期 Agent 身份，请更新 Relay".into()),
                error_code: Some(PairingErrorCode::UnsupportedMode),
            });
            return false;
        }
        true
    });
    for (request_id, request) in pending.iter_mut() {
        if request.last_sent_generation == Some(generation) {
            continue;
        }
        let message = WireMessage::PairRequest(remoteops_protocol::PairRequest {
            expected_agent_id: request.expected_agent_id,
            request_id: *request_id,
            pairing_code: Some(request.pairing_code.clone()),
            expected_session_id: None,
            connection_resume_token: None,
            permission_mode: inner.config.permission_mode,
        });
        if sender.send(message).is_err() {
            return false;
        }
        request.last_sent_generation = Some(generation);
    }
    true
}

async fn send_recoverable_pairings(
    inner: &ClientInner,
    sender: &mpsc::UnboundedSender<WireMessage>,
) -> bool {
    // 同一锁序覆盖缓存、凭据和在途目标，结束会话后不会再次排队。
    let known = inner.known_pairings.lock().await;
    let managed = inner.managed_pairings.lock().await;
    let mut pending = inner.automatic_pair_pending.lock().await;
    let core = inner.core.lock().await;
    let targets = known
        .iter()
        .map(|(code, session)| (Some(code.clone()), *session, None))
        .chain(
            managed
                .iter()
                .map(|(session, token)| (None, *session, Some(token.clone()))),
        );
    for (pairing_code, session_id, connection_resume_token) in targets {
        if pending.values().any(|(_, session)| *session == session_id)
            || core
                .get_connection(session_id)
                .is_some_and(|connection| connection.state == ConnectionState::Online)
        {
            continue;
        }
        let request_id = RequestId::new();
        pending.insert(request_id, (pairing_code.clone(), session_id));
        if sender
            .send(WireMessage::PairRequest(remoteops_protocol::PairRequest {
                expected_agent_id: None,
                request_id,
                pairing_code,
                expected_session_id: Some(session_id),
                connection_resume_token,
                permission_mode: inner.config.permission_mode,
            }))
            .is_err()
        {
            pending.remove(&request_id);
            return false;
        }
    }
    true
}

async fn forget_session_pairing(inner: &ClientInner, session_id: SessionId) {
    inner
        .known_pairings
        .lock()
        .await
        .retain(|_, paired| *paired != session_id);
    inner.managed_pairings.lock().await.remove(&session_id);
    inner
        .automatic_pair_pending
        .lock()
        .await
        .retain(|_, (_, paired)| *paired != session_id);
}

async fn run_transport_io<R, W>(
    inner: Arc<ClientInner>,
    reader: R,
    writer: W,
    receiver: mpsc::UnboundedReceiver<WireMessage>,
    tcp_receiver: mpsc::Receiver<WireMessage>,
) -> Result<(), ApplicationError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut reader_task = tokio::spawn(read_transport_messages(inner, reader));
    let mut writer_task = tokio::spawn(write_transport_messages(writer, receiver, tcp_receiver));

    tokio::select! {
        result = &mut reader_task => {
            writer_task.abort();
            let _ = writer_task.await;
            flatten_transport_task("读取", result)
        }
        result = &mut writer_task => {
            reader_task.abort();
            let _ = reader_task.await;
            flatten_transport_task("写入", result)
        }
    }
}

async fn read_transport_messages<R>(
    inner: Arc<ClientInner>,
    mut reader: R,
) -> Result<(), ApplicationError>
where
    R: AsyncRead + Unpin,
{
    let mut deadline = Instant::now() + CONTROLLER_HEARTBEAT_TIMEOUT;
    loop {
        // 超时后整个 transport 退出，绝不在取消半帧读取后复用字节流。
        let message = timeout_at(deadline, read_frame::<WireMessage, _>(&mut reader))
            .await
            .map_err(|_| {
                ApplicationError::Transport("Relay 心跳确认超时；连接状态未知".to_owned())
            })?
            .map_err(|error| ApplicationError::Transport(error.to_string()))?;
        if matches!(message, WireMessage::HeartbeatAck { .. }) {
            deadline = Instant::now() + CONTROLLER_HEARTBEAT_TIMEOUT;
        }
        handle_wire_message(&inner, message).await;
    }
}

async fn write_transport_messages<W>(
    mut writer: W,
    mut receiver: mpsc::UnboundedReceiver<WireMessage>,
    mut tcp_receiver: mpsc::Receiver<WireMessage>,
) -> Result<(), ApplicationError>
where
    W: AsyncWrite + Unpin,
{
    loop {
        let message = tokio::select! {
            Some(message) = receiver.recv() => message,
            Some(message) = tcp_receiver.recv() => message,
            else => break,
        };
        write_frame(&mut writer, &message)
            .await
            .map_err(|error| ApplicationError::Transport(error.to_string()))?;
    }
    Err(ApplicationError::Transport(
        "Controller 发送通道已经关闭".to_owned(),
    ))
}

fn flatten_transport_task(
    task_name: &str,
    result: Result<Result<(), ApplicationError>, tokio::task::JoinError>,
) -> Result<(), ApplicationError> {
    result.map_err(|error| {
        ApplicationError::Transport(format!("Controller {task_name}任务意外退出：{error}"))
    })?
}

async fn set_transport_disconnected(inner: &ClientInner, cause: Option<ApplicationError>) {
    let active_generation = inner
        .transport
        .lock()
        .await
        .as_ref()
        .map(|transport| transport.generation);
    if active_generation.is_some() {
        *inner.transport.lock().await = None;
    }
    set_connected(&inner.connected, false);
    inner.core.lock().await.mark_all_reconnecting();
    let message = cause.map_or_else(|| "Relay 连接已关闭".to_owned(), |error| error.to_string());
    fail_pending_requests(inner, &message).await;
}

async fn fail_pending_requests(inner: &ClientInner, message: &str) {
    inner.tool_center.disconnect();
    let guide_pending = std::mem::take(&mut *inner.guide_pending.lock().await);
    for (_, sender) in guide_pending {
        let _ = sender.send(Err(ApplicationError::Transport(message.to_owned())));
    }
    let tcp_pending = std::mem::take(&mut *inner.tcp_open_pending.lock().await);
    for (_, sender) in tcp_pending {
        let _ = sender.send(Err(ApplicationError::Transport(message.to_owned())));
    }
    inner.control_states.lock().await.clear();
    inner.control_pending.lock().await.clear();
    let pending = std::mem::take(&mut *inner.pending.lock());
    for (_, pending) in pending {
        let _ = pending
            .sender
            .send(Err(ApplicationError::Transport(message.to_owned())));
    }
    // PairRequest 的消费结果可能已提交。保留仍在等待的调用，由下一传输使用
    // 原 request_id 找回同一连接；普通远程请求仍按上面的逻辑立即失败。
    inner
        .pair_pending
        .lock()
        .await
        .retain(|_, pending| !pending.sender.is_closed());
    let release_pending = std::mem::take(&mut *inner.release_pending.lock().await);
    drop(release_pending);
    let approval_pending = std::mem::take(&mut *inner.approval_pending.lock().await);
    drop(approval_pending);
    inner.automatic_pair_pending.lock().await.clear();
}

/// 更新 Relay 连接状态，即使当前没有订阅者也要保留最新值。
fn set_connected(sender: &watch::Sender<bool>, connected: bool) {
    sender.send_replace(connected);
}

#[allow(clippy::too_many_lines)]
async fn handle_wire_message(inner: &ClientInner, message: WireMessage) {
    if inner.tool_center.handle(&message) {
        return;
    }
    match message {
        WireMessage::Desktop(event) => {
            let _ = inner.desktop_events.send(event);
        }
        message @ (WireMessage::TcpForwardV2(_)
        | WireMessage::TcpForwardPolicyResponse { .. }
        | WireMessage::TcpForwardData { .. }
        | WireMessage::TcpForwardClose { .. }) => {
            let _ = inner.tcp_events.send(message);
        }
        message @ WireMessage::TcpForwardOpened { request_id, .. } => {
            let _ = inner.tcp_events.send(message.clone());
            if let Some(sender) = inner.tcp_open_pending.lock().await.remove(&request_id) {
                match &message {
                    WireMessage::TcpForwardOpened {
                        error: Some(error), ..
                    } => {
                        let _ = sender.send(Err(ApplicationError::Remote {
                            code: "tcp_forward_open_failed".into(),
                            message: error.clone(),
                        }));
                    }
                    _ => {
                        let _ = sender.send(Ok(message));
                    }
                }
            }
        }
        WireMessage::GlobalGuideResponse {
            request_id,
            guide,
            error,
        } => {
            let result = match (guide, error) {
                (Some(guide), None) => {
                    *inner
                        .global_guide
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = guide.clone();
                    Ok(guide)
                }
                (_, Some(error)) => Err(ApplicationError::Remote {
                    code: "global_guide_unavailable".into(),
                    message: error,
                }),
                _ => Err(ApplicationError::Transport(
                    "Relay 返回空的全局指引响应".into(),
                )),
            };
            if let Some(sender) = inner.guide_pending.lock().await.remove(&request_id) {
                let _ = sender.send(result);
            }
        }
        WireMessage::ControlStateUpdated(state) => {
            cache_control_state(inner, state).await;
        }
        WireMessage::ControlStateResult(result) => {
            if let Some(state) = result.state.clone() {
                cache_control_state(inner, state).await;
            }
            if let Some(sender) = inner
                .control_pending
                .lock()
                .await
                .remove(&result.request_id)
            {
                let _ = sender.send(result);
            }
        }
        WireMessage::PairResult(mut result) => {
            let manual = inner.pair_pending.lock().await.remove(&result.request_id);
            let mut known = inner.known_pairings.lock().await;
            let mut managed = inner.managed_pairings.lock().await;
            let automatic = inner
                .automatic_pair_pending
                .lock()
                .await
                .remove(&result.request_id);
            if let Some(pending) = manual {
                if result.error.is_none()
                    && result.error_code.is_none()
                    && let Some(mut connection) = result.connection.clone()
                {
                    if pending.excluded_sessions.contains(&connection.session_id) {
                        result.connection = None;
                        result.error =
                            Some("Agent 会话已经结束，请使用新控制码重新配对".to_owned());
                        result.error_code = Some(PairingErrorCode::SessionEnded);
                        let _ = pending.sender.send(result);
                        return;
                    }
                    let mut core = inner.core.lock().await;
                    if pending.sender.is_closed() {
                        return;
                    }
                    // 先在副本中分配序号和别名；接收端仍在等待时才同步提交连接和恢复目标。
                    let mut registry = core.registry.clone();
                    if connection.state != ConnectionState::Online {
                        clear_runtime_paths(&mut connection);
                    }
                    result.connection = Some(registry.upsert(connection.clone()));
                    let resume_token = result.connection_resume_token.clone();
                    if pending.sender.send(result).is_ok() {
                        core.registry = registry;
                        if let Some(token) = resume_token {
                            known.retain(|_, paired| *paired != connection.session_id);
                            managed.insert(connection.session_id, token);
                        } else {
                            known.insert(pending.pairing_code, connection.session_id);
                        }
                    }
                } else {
                    let _ = pending.sender.send(result);
                }
            } else if let Some((pairing_code, expected_session_id)) = automatic {
                let still_expected = match &pairing_code {
                    Some(code) => known.get(code) == Some(&expected_session_id),
                    None => managed.contains_key(&expected_session_id),
                };
                if !still_expected {
                    return;
                }
                if result.error.is_none()
                    && result.error_code.is_none()
                    && let Some(connection) = result.connection
                    && connection.session_id == expected_session_id
                {
                    inner.core.lock().await.upsert_connection(connection);
                    if pairing_code.is_none()
                        && let Some(token) = result.connection_resume_token
                    {
                        managed.insert(expected_session_id, token);
                    }
                } else if result.error_code != Some(PairingErrorCode::AgentOffline) {
                    // 无结构化原因的失败也停止恢复，避免退回仅凭控制码重试。
                    if let Some(code) = pairing_code {
                        known.remove(&code);
                    }
                    managed.remove(&expected_session_id);
                    let _ = inner
                        .core
                        .lock()
                        .await
                        .remove_connection(expected_session_id);
                    inner
                        .control_states
                        .lock()
                        .await
                        .remove(&expected_session_id);
                }
            }
            // 没有匹配的待处理请求时丢弃迟到结果，不能重新插入已结束连接。
        }
        WireMessage::ReleaseSessionResult(result) => {
            if let Some(sender) = inner
                .release_pending
                .lock()
                .await
                .remove(&result.request_id)
            {
                let _ = sender.send(result);
            }
        }
        WireMessage::ApprovalResult(result) => {
            if let Some(sender) = inner
                .approval_pending
                .lock()
                .await
                .remove(&result.request_id)
            {
                let _ = sender.send(result);
            }
        }
        WireMessage::RemoteResponse(response) => {
            let pending = {
                let mut pending = inner.pending.lock();
                take_matching_pending(&mut pending, response.request_id, response.session_id)
            };
            let (sender, resource_operation) = match pending {
                PendingResponseMatch::Matched(pending) => {
                    (pending.sender, pending.resource_operation)
                }
                PendingResponseMatch::SessionMismatch(expected_session_id) => {
                    warn!(
                        request_id = %response.request_id,
                        expected_session_id = %expected_session_id,
                        actual_session_id = %response.session_id,
                        "拒绝 session_id 与原请求不匹配的远程响应"
                    );
                    if let Some(store) = &inner.audit {
                        let _ = store.append(&AuditEvent {
                            session_id: expected_session_id,
                            request_id: Some(response.request_id),
                            owner_id: Some(inner.config.owner_id),
                            controller_instance_id: Some(inner.controller_instance_id),
                            source: EventSource::System,
                            action: "remote_response_rejected".to_owned(),
                            result: format!(
                                "session_mismatch expected={expected_session_id} actual={}",
                                response.session_id
                            ),
                            approval: ApprovalState::NotRequired,
                            permission_mode: inner.config.permission_mode,
                            occurred_at: Utc::now(),
                        });
                    }
                    return;
                }
                PendingResponseMatch::NotFound => return,
            };
            if let Some(store) = &inner.audit {
                let _ = store.append(&AuditEvent {
                    session_id: response.session_id,
                    request_id: Some(response.request_id),
                    owner_id: Some(inner.config.owner_id),
                    controller_instance_id: Some(inner.controller_instance_id),
                    source: EventSource::System,
                    action: "remote_response".to_owned(),
                    result: audit_response(&response),
                    approval: ApprovalState::NotRequired,
                    permission_mode: inner.config.permission_mode,
                    occurred_at: Utc::now(),
                });
            }
            let result = if let Some(code) = response.error_code.clone()
                && !resource_operation
            {
                Err(ApplicationError::Remote {
                    code,
                    message: response.summary.clone(),
                })
            } else {
                Ok(response)
            };
            let _ = sender.send(result);
        }
        WireMessage::RemoteEvent(mut event) => {
            if let Some(store) = &inner.audit {
                let _ = store.append(&AuditEvent {
                    session_id: event.session_id,
                    request_id: event.request_id,
                    owner_id: Some(inner.config.owner_id),
                    controller_instance_id: Some(inner.controller_instance_id),
                    source: event.source,
                    action: "remote_event".to_owned(),
                    result: audit_event_payload(&event.payload),
                    approval: event.approval,
                    permission_mode: inner.config.permission_mode,
                    occurred_at: event.occurred_at,
                });
            }
            let mut history = inner.event_history.lock().await;
            // Agent wire sequences restart with the process. The controller's
            // history cursor must remain monotonic across transport recovery.
            event.sequence =
                next_history_sequence(history.back().map(|e| e.sequence), event.sequence);
            if history.len() >= 2048 {
                history.pop_front();
            }
            history.push_back(event.clone());
            drop(history);
            let _ = inner.events.send(event);
        }
        WireMessage::ConnectionUpdated(connection) => {
            let mut core = inner.core.lock().await;
            // 更新只作用于已配对的连接，迟到的状态不能重新建立已结束会话。
            if core.get_connection(connection.session_id).is_some() {
                core.upsert_connection(connection);
            }
        }
        WireMessage::ConnectionRemoved { session_id, reason } => {
            {
                let mut pending = inner.pair_pending.lock().await;
                pending.retain(|_, request| !request.sender.is_closed());
                for request in pending.values_mut() {
                    request.excluded_sessions.insert(session_id);
                }
            }
            inner.control_states.lock().await.remove(&session_id);
            forget_session_pairing(inner, session_id).await;
            let _ = inner.core.lock().await.remove_connection(session_id);
            fail_session_pending(inner, session_id, "connection_removed", &reason);
        }
        WireMessage::Error {
            code,
            message,
            request_id,
        } => {
            if let Some(request_id) = request_id
                && let Some(pending) = inner.pending.lock().remove(&request_id)
            {
                let _ = pending
                    .sender
                    .send(Err(ApplicationError::Remote { code, message }));
            }
        }
        _ => {}
    }
}

// 会话关闭只结束该目标的等待者；先移出锁再交付，避免影响其他目标和迟到回执。
fn fail_session_pending(inner: &ClientInner, session_id: SessionId, code: &str, message: &str) {
    let pending = {
        let mut pending = inner.pending.lock();
        let request_ids = pending
            .iter()
            .filter_map(|(request_id, entry)| {
                (entry.session_id == session_id).then_some(*request_id)
            })
            .collect::<Vec<_>>();
        request_ids
            .into_iter()
            .filter_map(|request_id| pending.remove(&request_id))
            .collect::<Vec<_>>()
    };
    for pending in pending {
        let _ = pending.sender.send(Err(ApplicationError::Remote {
            code: code.to_owned(),
            message: message.to_owned(),
        }));
    }
}

/// 同一绑定只接受更新修订；传输重建时缓存由断线清理。
async fn cache_control_state(inner: &ClientInner, state: SessionControlState) {
    let mut states = inner.control_states.lock().await;
    if states.get(&state.session_id).is_some_and(|old| {
        old.controller_id == state.controller_id
            && old.controller_generation == state.controller_generation
            && (old.agent_generation > state.agent_generation
                || (old.agent_generation == state.agent_generation
                    && old.revision > state.revision))
    }) {
        return;
    }
    let changed_generation = states
        .get(&state.session_id)
        .is_some_and(|old| old.agent_generation != state.agent_generation);
    let session_id = state.session_id;
    states.insert(session_id, state);
    drop(states);
    if changed_generation {
        inner.core.lock().await.invalidate_runtime_paths(session_id);
    }
}

fn outgoing_approval_state(request: &RemoteRequest) -> ApprovalState {
    if request.approval_id.is_some() {
        ApprovalState::Pending
    } else {
        ApprovalState::NotRequired
    }
}

fn take_matching_pending(
    pending: &mut BTreeMap<RequestId, PendingRemoteResponse>,
    request_id: RequestId,
    response_session_id: SessionId,
) -> PendingResponseMatch {
    match pending.get(&request_id) {
        Some(entry) if entry.session_id != response_session_id => {
            PendingResponseMatch::SessionMismatch(entry.session_id)
        }
        Some(_) => pending.remove(&request_id).map_or(
            PendingResponseMatch::NotFound,
            PendingResponseMatch::Matched,
        ),
        None => PendingResponseMatch::NotFound,
    }
}

/// 仅采信已验证版本的结构化能力，不从产品文本推断。
fn resource_tools_supported(context: &TargetContext) -> bool {
    context.schema_version == remoteops_domain::TARGET_CONTEXT_SCHEMA_VERSION
        && context.capabilities.iter().any(|status| {
            status.capability == "resource_tools_v1"
                && status.status == remoteops_domain::CapabilityAvailability::Available
        })
}

#[allow(clippy::too_many_lines)]
fn audit_operation(operation: &RemoteOperation) -> String {
    match operation {
        RemoteOperation::CallResourceTool {
            instance_id,
            tool_name,
            arguments,
        } => format!(
            "call_resource_tool instance_id={instance_id} tool_name={tool_name} arguments_sha256={}",
            sha256_bytes(arguments.to_string().as_bytes())
        ),
        RemoteOperation::QueryHostCapability {
            instance_id,
            capability_id,
            version,
            arguments,
        } => format!(
            "query_host_capability instance_id={instance_id} capability_id={capability_id} version={version} arguments_sha256={}",
            sha256_bytes(arguments.to_string().as_bytes())
        ),
        RemoteOperation::VisualTypeText { target, text } => {
            let target_summary = match target {
                remoteops_domain::VisualTarget::Control {
                    window_fingerprint,
                    target_fingerprint,
                    control_type,
                    ..
                } => format!(
                    "control window={window_fingerprint} target={target_fingerprint} control_type={control_type:?}"
                ),
                remoteops_domain::VisualTarget::Coordinate {
                    window_fingerprint,
                    display_id,
                    x,
                    y,
                    ..
                } => format!(
                    "coordinate window={window_fingerprint} display={display_id} x={x} y={y}"
                ),
            };
            format!(
                "visual_type_text {target_summary} text_bytes={} text_sha256={}",
                text.len(),
                sha256_bytes(text.as_bytes())
            )
        }
        RemoteOperation::UploadFile {
            remote_path,
            size,
            sha256,
            overwrite,
            executable,
        } => format!(
            "upload_file path_sha256={} size={size} sha256={sha256} overwrite={overwrite} executable={executable}",
            sha256_bytes(remote_path.as_bytes())
        ),
        RemoteOperation::BeginUploadFile {
            transfer_id,
            remote_path,
            size,
            sha256,
            overwrite,
            executable,
        } => format!(
            "begin_upload_file transfer_id={transfer_id} path_sha256={} size={size} sha256={sha256} overwrite={overwrite} executable={executable}",
            sha256_bytes(remote_path.as_bytes())
        ),
        RemoteOperation::UploadFileChunk {
            transfer_id,
            offset,
            size,
            sha256,
        } => format!(
            "upload_file_chunk transfer_id={transfer_id} offset={offset} size={size} sha256={sha256}"
        ),
        RemoteOperation::CompleteUploadFile { transfer_id } => {
            format!("complete_upload_file transfer_id={transfer_id}")
        }
        RemoteOperation::AbortUploadFile { transfer_id } => {
            format!("abort_upload_file transfer_id={transfer_id}")
        }
        RemoteOperation::DownloadFile {
            remote_path,
            overwrite_local,
        } => format!(
            "download_file path_sha256={} overwrite_local={overwrite_local}",
            sha256_bytes(remote_path.as_bytes())
        ),
        RemoteOperation::AuthorizeDownloadFile {
            remote_path,
            overwrite_local,
        } => format!(
            "authorize_download_file path_sha256={} overwrite_local={overwrite_local}",
            sha256_bytes(remote_path.as_bytes())
        ),
        RemoteOperation::DownloadFileChunk {
            remote_path,
            offset,
            max_bytes,
        } => format!(
            "download_file_chunk path_sha256={} offset={offset} max_bytes={max_bytes}",
            sha256_bytes(remote_path.as_bytes())
        ),
        RemoteOperation::GetTargetContext => "get_target_context".to_owned(),
        RemoteOperation::RunCommand {
            shell,
            command,
            readonly,
            timeout_secs,
        } => format!(
            "run_command shell={shell:?} readonly={readonly} timeout_secs={timeout_secs:?} command_bytes={} command_sha256={}",
            command.len(),
            sha256_bytes(command.as_bytes())
        ),
        RemoteOperation::RunShellCommand {
            shell_id,
            shell,
            command,
            readonly,
            timeout_secs,
        } => format!(
            "run_shell_command shell_id={shell_id} shell={shell:?} readonly={readonly} timeout_secs={timeout_secs:?} command_bytes={} command_sha256={}",
            command.len(),
            sha256_bytes(command.as_bytes())
        ),
        RemoteOperation::RunSsh {
            host,
            port,
            username,
            command,
            readonly,
            ..
        } => format!(
            "run_ssh target={username}@{host}:{port} readonly={readonly} command_bytes={} command_sha256={}",
            command.len(),
            sha256_bytes(command.as_bytes())
        ),
        RemoteOperation::RunSerialQuery {
            serial_session_id,
            command,
            profile,
            readonly,
            overall_timeout_millis,
            idle_timeout_millis,
            max_bytes,
            max_pages,
            ..
        } => format!(
            "run_serial_query serial_session_id={serial_session_id} profile={profile:?} readonly={readonly} command_bytes={} command_sha256={} overall_timeout_millis={overall_timeout_millis} idle_timeout_millis={idle_timeout_millis} max_bytes={max_bytes} max_pages={max_pages}",
            command.len(),
            sha256_bytes(command.as_bytes())
        ),
        RemoteOperation::RunSerialBatch {
            serial_session_id,
            commands,
            profile,
            stop_on_error,
            expect_rules,
            max_expect_rounds,
            per_command_timeout_millis,
            overall_timeout_millis,
            idle_timeout_millis,
            max_bytes_per_command,
            max_pages_per_command,
            readonly,
            ..
        } => {
            let joined = commands.join("\n");
            format!(
                "run_serial_batch serial_session_id={serial_session_id} profile={profile:?} readonly={readonly} command_count={} commands_bytes={} commands_sha256={} stop_on_error={stop_on_error} expect_rules={} max_expect_rounds={max_expect_rounds} per_command_timeout_millis={per_command_timeout_millis} overall_timeout_millis={overall_timeout_millis} idle_timeout_millis={idle_timeout_millis} max_bytes_per_command={max_bytes_per_command} max_pages_per_command={max_pages_per_command}",
                commands.len(),
                joined.len(),
                sha256_bytes(joined.as_bytes()),
                expect_rules.len(),
            )
        }
        RemoteOperation::GetFileMetadata {
            remote_path,
            include_sha256,
        } => {
            format!(
                "get_file_metadata path_sha256={} include_sha256={include_sha256}",
                sha256_bytes(remote_path.as_bytes())
            )
        }
        RemoteOperation::MoveFile {
            source_path,
            destination_path,
            overwrite,
        } => format!(
            "move_file source_sha256={} destination_sha256={} overwrite={overwrite}",
            sha256_bytes(source_path.as_bytes()),
            sha256_bytes(destination_path.as_bytes())
        ),
        RemoteOperation::DeleteFile { remote_path } => format!(
            "delete_file path_sha256={}",
            sha256_bytes(remote_path.as_bytes())
        ),
        RemoteOperation::TcpExchange {
            host,
            port,
            byte_count,
            max_response_bytes,
            timeout_millis,
            ..
        } => format!(
            "tcp_exchange host={host} port={port} bytes={byte_count} max_response_bytes={max_response_bytes} timeout_millis={timeout_millis}"
        ),
        RemoteOperation::TerminateProcess { process_id } => {
            format!("terminate_process process_id={process_id}")
        }
        RemoteOperation::ControlService {
            service_name,
            action,
        } => format!(
            "control_service name_sha256={} action={action:?}",
            sha256_bytes(service_name.as_bytes())
        ),
        _ => serde_json::to_string(operation).unwrap_or_else(|_| format!("{operation:?}")),
    }
}

fn audit_response(response: &RemoteResponse) -> String {
    format!(
        "exit_code={:?} error_code={:?} summary_bytes={} summary_sha256={} payload_bytes={} sha256={:?}",
        response.exit_code,
        response.error_code,
        response.summary.len(),
        sha256_bytes(response.summary.as_bytes()),
        response
            .payload_base64
            .as_ref()
            .map_or(0, std::string::String::len),
        response.sha256
    )
}

fn next_history_sequence(previous: Option<u64>, received: u64) -> u64 {
    previous.map_or(received, |last| received.max(last.saturating_add(1)))
}

fn audit_event_payload(payload: &EventPayload) -> String {
    match payload {
        EventPayload::OperationRequested { operation } => {
            format!("operation_requested {}", audit_operation(operation))
        }
        EventPayload::OutputChunk { stderr, text } => format!(
            "output_chunk stderr={stderr} bytes={} sha256={}",
            text.len(),
            sha256_bytes(text.as_bytes())
        ),
        EventPayload::OperationCompleted { exit_code, summary } => format!(
            "operation_completed exit_code={exit_code:?} summary_bytes={} summary_sha256={}",
            summary.len(),
            sha256_bytes(summary.as_bytes())
        ),
        EventPayload::OperationFailed { code, message } => format!(
            "operation_failed code={code} message_bytes={} message_sha256={}",
            message.len(),
            sha256_bytes(message.as_bytes())
        ),
        other => {
            serde_json::to_string(other).unwrap_or_else(|_| "event_serialization_failed".to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn history_cursor_survives_agent_sequence_reset() {
        let before_restart = super::next_history_sequence(None, 42);
        let after_restart = super::next_history_sequence(Some(before_restart), 1);
        assert!(after_restart > before_restart);
        assert_eq!(super::next_history_sequence(Some(after_restart), 2), 44);
        assert_eq!(super::next_history_sequence(Some(44), 100), 100);
    }
    use chrono::Utc;
    use remoteops_domain::{
        AgentInstanceId, CapabilitySet, ConnectionState, ControllerInstanceId, ControllerOwnerId,
        SessionRole, ShellKind,
    };
    use tokio::io::{AsyncWriteExt, duplex};

    use super::*;

    fn test_connection(session_id: SessionId, state: ConnectionState) -> ConnectionDescriptor {
        ConnectionDescriptor {
            session_id,
            agent_instance_id: AgentInstanceId::new(),
            target_context: None,
            display_index: 0,
            alias: None,
            hostname: "LAB-WIN-A".to_owned(),
            mac_address: None,
            operating_system: "Windows 11".to_owned(),
            capabilities: CapabilitySet::default(),
            environment: remoteops_domain::EnvironmentProfile::empty(),
            credential_encryption_public_key: String::new(),
            credential_encryption_key_id: String::new(),
            state,
            role: SessionRole::HumanControl,
            permission_mode: PermissionMode::ApprovalRequired,
            updated_at: Utc::now(),
        }
    }

    fn core_with_connection() -> (ControllerCore, SessionId) {
        let mut core = ControllerCore::default();
        let session_id = SessionId::new();
        core.upsert_connection(test_connection(session_id, ConnectionState::Online));
        (core, session_id)
    }

    fn context_with_runtime_paths(root: &str) -> TargetContext {
        TargetContext {
            transfer_root: Some(root.to_owned()),
            ssh_trust_cli: Some(format!("{root}/RemoteOps.exe")),
            ..TargetContext::default()
        }
    }

    #[test]
    fn runtime_paths_refresh_only_the_requested_online_target() {
        let mut core = ControllerCore::default();
        let mut first = test_connection(SessionId::new(), ConnectionState::Online);
        first.credential_encryption_key_id = "first-key".into();
        first.target_context = Some(context_with_runtime_paths("/first/old"));
        let mut second = test_connection(SessionId::new(), ConnectionState::Online);
        second.target_context = Some(context_with_runtime_paths("/second"));
        core.upsert_connection(first.clone());
        core.upsert_connection(second.clone());
        core.invalidate_runtime_paths(first.session_id);
        assert!(
            core.get_connection(first.session_id)
                .unwrap()
                .target_context
                .as_ref()
                .unwrap()
                .transfer_root
                .is_none()
        );
        assert_eq!(
            core.get_connection(second.session_id)
                .unwrap()
                .target_context,
            second.target_context
        );
        let fresh = context_with_runtime_paths("/first/new");
        assert_eq!(
            core.cache_refreshed_context(&first, fresh.clone()).unwrap(),
            fresh
        );
        assert_eq!(
            core.get_connection(first.session_id)
                .unwrap()
                .target_context
                .as_ref(),
            Some(&fresh)
        );
        assert_eq!(
            core.get_connection(second.session_id)
                .unwrap()
                .target_context,
            second.target_context
        );
    }

    #[test]
    fn runtime_paths_are_unknown_after_disconnect_replacement_or_legacy_update() {
        let mut core = ControllerCore::default();
        let mut connection = test_connection(SessionId::new(), ConnectionState::Online);
        connection.target_context = Some(context_with_runtime_paths("/active"));
        core.upsert_connection(connection.clone());
        core.mark_all_reconnecting();
        let stale = core
            .get_connection(connection.session_id)
            .unwrap()
            .target_context
            .as_ref()
            .unwrap();
        assert!(stale.transfer_root.is_none());
        assert!(stale.ssh_trust_cli.is_none());
        assert!(
            core.cache_refreshed_context(&connection, context_with_runtime_paths("/late"))
                .is_err()
        );
        for change_identity in [false, true] {
            let mut replacement = connection.clone();
            if change_identity {
                replacement.agent_instance_id = AgentInstanceId::new();
            } else {
                replacement.credential_encryption_key_id = "new-process-key".into();
            }
            core.upsert_connection(replacement);
            assert!(
                core.cache_refreshed_context(&connection, context_with_runtime_paths("/late"))
                    .is_err()
            );
        }
        let mut legacy = connection.clone();
        legacy.target_context = Some(TargetContext::default());
        core.upsert_connection(legacy);
        assert!(
            core.get_connection(connection.session_id)
                .unwrap()
                .target_context
                .as_ref()
                .unwrap()
                .transfer_root
                .is_none()
        );
        connection.state = ConnectionState::Offline;
        let offline = core.upsert_connection(connection);
        assert!(offline.target_context.unwrap().ssh_trust_cli.is_none());
    }

    #[tokio::test]
    async fn runtime_paths_agent_generation_change_invalidates_only_its_session() {
        let inner = transport_test_inner();
        let mut state = control_fixture();
        let mut first = test_connection(state.session_id, ConnectionState::Online);
        first.target_context = Some(context_with_runtime_paths("/first"));
        let mut second = test_connection(SessionId::new(), ConnectionState::Online);
        second.target_context = Some(context_with_runtime_paths("/second"));
        inner.core.lock().await.upsert_connection(first.clone());
        inner.core.lock().await.upsert_connection(second.clone());
        cache_control_state(&inner, state.clone()).await;
        state.revision += 1;
        cache_control_state(&inner, state.clone()).await;
        assert_eq!(
            inner
                .core
                .lock()
                .await
                .get_connection(first.session_id)
                .unwrap()
                .target_context,
            first.target_context
        );
        state.agent_generation += 1;
        cache_control_state(&inner, state).await;
        let core = inner.core.lock().await;
        let context = core
            .get_connection(first.session_id)
            .unwrap()
            .target_context
            .as_ref()
            .unwrap();
        assert!(context.transfer_root.is_none());
        assert!(context.ssh_trust_cli.is_none());
        assert_eq!(
            core.get_connection(second.session_id)
                .unwrap()
                .target_context,
            second.target_context
        );
    }

    #[tokio::test]
    async fn pinning_pair_request_requires_relay_support() {
        let inner = transport_test_inner();
        let agent = remoteops_domain::AgentInstanceId::new();
        let request_id = RequestId::new();
        let (wire, mut output) = mpsc::unbounded_channel();
        let insert = |sender| PendingPairRequest {
            expected_agent_id: Some(agent),
            pairing_code: AccessCode::parse("123456789").unwrap(),
            excluded_sessions: BTreeSet::new(),
            last_sent_generation: None,
            sender,
        };
        let (reply, result) = oneshot::channel();
        inner
            .pair_pending
            .lock()
            .await
            .insert(request_id, insert(reply));
        assert!(send_pending_pairings(&inner, &wire, 1).await);
        assert!(output.try_recv().is_err());
        assert_eq!(
            result.await.unwrap().error_code,
            Some(PairingErrorCode::UnsupportedMode)
        );
        inner.test_pairing_supported.store(true, Ordering::Release);
        let (reply, _result) = oneshot::channel();
        inner
            .pair_pending
            .lock()
            .await
            .insert(request_id, insert(reply));
        assert!(send_pending_pairings(&inner, &wire, 2).await);
        assert!(matches!(
            output.try_recv().unwrap(),
            WireMessage::PairRequest(request) if request.expected_agent_id == Some(agent)
        ));
    }

    fn transport_test_inner() -> Arc<ClientInner> {
        let (connected, _) = watch::channel(false);
        let (events, _) = broadcast::channel(16);
        Arc::new(ClientInner {
            human_denial: watch::channel(None).0,
            guide_supported: std::sync::atomic::AtomicBool::new(false),
            test_pairing_supported: std::sync::atomic::AtomicBool::new(false),
            bridge_protocol_version: AtomicU64::new(0),
            tcp_forward_version: AtomicU64::new(0),
            config: RelayClientConfig {
                relay_address: "127.0.0.1:7443".to_owned(),
                server_name: "localhost".to_owned(),
                ca_certificate: None,
                tls_fingerprint: None,
                audit_log: None,
                controller_kind: ControllerKind::Ai,
                owner_id: ControllerOwnerId::new(),
                permission_mode: PermissionMode::ApprovalRequired,
                authentication_token: "test-controller-token-with-32-bytes".to_owned(),
                reconnect_delay: TokioDuration::from_secs(1),
            },
            tls_config: load_native_client_config().expect("应加载系统可信根"),
            controller_instance_id: ControllerInstanceId::new(),
            host_identity: remoteops_host_identity::HostIdentity::default(),
            transport: Mutex::new(None),
            transport_generation: AtomicU64::new(0),
            resource_tools_schema_version: AtomicU64::new(0),
            tool_center: tool_center_client::ToolCenterClientState::default(),
            release_catalog: std::sync::RwLock::default(),
            global_guide: Arc::new(std::sync::RwLock::new(GlobalGuide::default())),
            guide_pending: Mutex::new(BTreeMap::new()),
            tcp_open_pending: Mutex::new(BTreeMap::new()),
            tcp_events: broadcast::channel(16).0,
            desktop_events: broadcast::channel(128).0,
            desktop_version: AtomicU64::new(0),
            connected,
            core: Mutex::new(ControllerCore::default()),
            pending: Arc::new(PendingRegistry::default()),
            pair_pending: Mutex::new(BTreeMap::new()),
            release_pending: Mutex::new(BTreeMap::new()),
            approval_pending: Mutex::new(BTreeMap::new()),
            controller_modes: Mutex::new(Vec::new()),
            control_pending: Mutex::new(BTreeMap::new()),
            control_states: Mutex::new(BTreeMap::new()),
            known_pairings: Mutex::new(BTreeMap::new()),
            managed_pairings: Mutex::new(BTreeMap::new()),
            automatic_pair_pending: Mutex::new(BTreeMap::new()),
            events,
            event_history: Mutex::new(VecDeque::new()),
            audit: None,
        })
    }

    #[test]
    fn prepares_ai_readonly_request() {
        let (mut core, session_id) = core_with_connection();
        let request = core
            .prepare_request(
                session_id,
                EventSource::Ai,
                RemoteOperation::RunCommand {
                    shell: ShellKind::WindowsPowerShell,
                    command: "Get-NetTCPConnection".to_owned(),
                    readonly: true,
                    timeout_secs: None,
                },
                None,
            )
            .expect("只读请求应允许");

        assert_eq!(request.session_id, session_id);
        assert_eq!(request.source, EventSource::Ai);
    }

    fn control_fixture() -> SessionControlState {
        SessionControlState {
            initialization_pending: false,
            session_id: SessionId::new(),
            agent_generation: 2,
            controller_id: remoteops_domain::ControllerInstanceId::new(),
            controller_generation: 3,
            revision: 7,
            mode: remoteops_protocol::ControllerControlMode::FullAccess,
            source: Some(remoteops_protocol::ControlSource::Local),
            expires_at: None,
        }
    }

    #[tokio::test]
    async fn control_cache_never_rolls_back_and_disconnect_forgets_grants() {
        let inner = transport_test_inner();
        let full = control_fixture();
        let mut revoked = full.clone();
        revoked.revision += 1;
        revoked.mode = remoteops_protocol::ControllerControlMode::StepByStep;
        revoked.source = None;
        handle_wire_message(&inner, WireMessage::ControlStateUpdated(revoked.clone())).await;
        handle_wire_message(&inner, WireMessage::ControlStateUpdated(full.clone())).await;
        assert_eq!(
            inner.control_states.lock().await.get(&full.session_id),
            Some(&revoked)
        );
        let mut old_connection = full.clone();
        old_connection.agent_generation -= 1;
        old_connection.revision += 100;
        handle_wire_message(&inner, WireMessage::ControlStateUpdated(old_connection)).await;
        assert_eq!(
            inner.control_states.lock().await.get(&full.session_id),
            Some(&revoked)
        );
        fail_pending_requests(&inner, "test disconnect").await;
        assert!(inner.control_states.lock().await.is_empty());
    }

    #[tokio::test]
    async fn control_confirmation_is_correlated_and_failure_does_not_become_success() {
        let inner = transport_test_inner();
        let request_id = RequestId::new();
        let (sender, receiver) = oneshot::channel();
        inner
            .control_pending
            .lock()
            .await
            .insert(request_id, sender);
        let state = control_fixture();
        handle_wire_message(
            &inner,
            WireMessage::ControlStateResult(ControlStateResult {
                request_id: RequestId::new(),
                state: Some(state.clone()),
                error: None,
            }),
        )
        .await;
        assert!(inner.control_pending.lock().await.contains_key(&request_id));
        handle_wire_message(
            &inner,
            WireMessage::ControlStateResult(ControlStateResult {
                request_id,
                state: Some(state),
                error: Some("revision conflict".into()),
            }),
        )
        .await;
        let result = receiver.await.unwrap();
        assert_eq!(result.error.as_deref(), Some("revision conflict"));
        assert!(inner.control_pending.lock().await.is_empty());
    }

    #[test]
    fn high_risk_request_is_forwarded_to_central_relay_approval() {
        let (mut core, session_id) = core_with_connection();
        let operation = RemoteOperation::RunCommand {
            shell: ShellKind::WindowsPowerShell,
            command: "Restart-Computer".to_owned(),
            readonly: false,
            timeout_secs: None,
        };
        let approval_id = ApprovalId::new();
        let request = core
            .prepare_request(session_id, EventSource::Human, operation, Some(approval_id))
            .expect("本地核心应把审批交给 Relay 验证");

        assert_eq!(request.approval_id, Some(approval_id));
        assert_eq!(outgoing_approval_state(&request), ApprovalState::Pending);
    }

    #[test]
    fn mismatched_response_session_cannot_complete_pending_request() {
        let request_id = RequestId::new();
        let expected_session_id = SessionId::new();
        let wrong_session_id = SessionId::new();
        let (sender, _receiver) = oneshot::channel();
        let mut pending = BTreeMap::from([(
            request_id,
            PendingRemoteResponse {
                resource_operation: false,
                session_id: expected_session_id,
                sender,
            },
        )]);

        assert!(matches!(
            take_matching_pending(&mut pending, request_id, wrong_session_id),
            PendingResponseMatch::SessionMismatch(session_id)
                if session_id == expected_session_id
        ));
        assert!(pending.contains_key(&request_id));
        assert!(matches!(
            take_matching_pending(&mut pending, request_id, expected_session_id),
            PendingResponseMatch::Matched(_)
        ));
        assert!(!pending.contains_key(&request_id));
    }

    #[test]
    fn rejects_false_readonly_request_before_transport() {
        let (mut core, session_id) = core_with_connection();
        let operation = RemoteOperation::RunCommand {
            shell: ShellKind::WindowsPowerShell,
            command: "Set-ItemProperty HKCU:\\Software\\RemoteOps Enabled 1".to_owned(),
            readonly: true,
            timeout_secs: None,
        };

        assert!(matches!(
            core.prepare_request(session_id, EventSource::Ai, operation, None),
            Err(ApplicationError::PolicyDenied(_))
        ));
    }

    #[test]
    fn connected_state_is_retained_without_subscribers() {
        let (sender, receiver) = watch::channel(false);
        drop(receiver);

        set_connected(&sender, true);
        assert!(*sender.borrow());

        set_connected(&sender, false);
        assert!(!*sender.borrow());
    }

    #[tokio::test]
    async fn lost_pair_result_recovers_same_call_and_request_without_replaying_operations() {
        let inner = transport_test_inner();
        let (operation, mut first_transport, _) = queue_test_operation(&inner).await;
        assert!(matches!(
            first_transport.recv().await,
            Some(WireMessage::RemoteRequest(_))
        ));
        let client = RelayClient {
            inner: inner.clone(),
        };
        let pairing =
            tokio::spawn(async move { client.pair(AccessCode::parse("123456789").unwrap()).await });
        let WireMessage::PairRequest(first) = first_transport.recv().await.unwrap() else {
            panic!("应为首次配对")
        };
        // 模拟Relay已消费邀请并创建连接，但首次PairResult随旧传输丢失。
        set_transport_disconnected(&inner, None).await;
        assert!(!pairing.is_finished());
        assert!(
            inner
                .pair_pending
                .lock()
                .await
                .contains_key(&first.request_id)
        );
        assert!(matches!(
            operation.wait().await,
            Err(ApplicationError::Transport(_))
        ));
        assert!(
            inner.pending.lock().is_empty(),
            "普通操作必须失败并释放，不能跨连接重放"
        );
        let (sender, mut second_transport) = mpsc::unbounded_channel();
        *inner.transport.lock().await = Some(ActiveTransport {
            tcp_sender: mpsc::channel(32).0,
            generation: 2,
            sender: sender.clone(),
        });
        set_connected(&inner.connected, true);
        assert!(send_pending_pairings(&inner, &sender, 2).await);
        let WireMessage::PairRequest(retry) = second_transport.recv().await.unwrap() else {
            panic!("只可重发配对")
        };
        assert_eq!(retry, first, "同一次调用必须复用请求标识和参数");
        assert!(send_pending_pairings(&inner, &sender, 2).await);
        assert!(
            second_transport.try_recv().is_err(),
            "同一传输不能重复兑换或重放操作"
        );
        let session_id = SessionId::new();
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: retry.request_id,
                connection: Some(test_connection(session_id, ConnectionState::Online)),
                connection_resume_token: Some("recovered-managed-connection-token".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert_eq!(pairing.await.unwrap().unwrap().session_id, session_id);
        assert!(inner.pair_pending.lock().await.is_empty());
        assert!(
            inner
                .managed_pairings
                .lock()
                .await
                .contains_key(&session_id)
        );
        assert!(inner.known_pairings.lock().await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn pending_pair_retry_ends_at_original_deadline() {
        let inner = transport_test_inner();
        let client = RelayClient {
            inner: inner.clone(),
        };
        let pairing =
            tokio::spawn(async move { client.pair(AccessCode::parse("123456789").unwrap()).await });
        tokio::task::yield_now().await;
        tokio::time::advance(TokioDuration::from_secs(20)).await;
        assert!(matches!(
            pairing.await.unwrap(),
            Err(ApplicationError::Timeout)
        ));
        let (sender, mut receiver) = mpsc::unbounded_channel();
        assert!(send_pending_pairings(&inner, &sender, 3).await);
        assert!(inner.pair_pending.lock().await.is_empty());
        assert!(receiver.try_recv().is_err(), "到期调用不能在后续连接重放");
    }

    #[tokio::test]
    async fn context_refresh_never_sends_unknown_operation_to_legacy_or_undeclared_agent() {
        for (version, report_context) in [(17, true), (17, false), (18, false)] {
            let inner = transport_test_inner();
            let session_id = SessionId::new();
            let mut connection = test_connection(session_id, ConnectionState::Online);
            connection.environment.protocol_version = version;
            connection.target_context = report_context.then(TargetContext::default);
            inner.core.lock().await.upsert_connection(connection);
            let (sender, mut receiver) = mpsc::unbounded_channel();
            *inner.transport.lock().await = Some(ActiveTransport {
                tcp_sender: mpsc::channel(32).0,
                generation: 1,
                sender,
            });
            let client = RelayClient { inner };
            assert!(matches!(client.refresh_target_context(session_id).await,
                Err(ApplicationError::Remote { code, .. }) if code == "unsupported_mode"));
            assert!(receiver.try_recv().is_err(), "旧Agent不能接收到新操作");
        }
    }

    #[tokio::test]
    async fn context_refresh_caches_live_reply_and_rejects_late_generation_reply() {
        for change in ["none", "transport", "agent"] {
            let inner = transport_test_inner();
            let session_id = SessionId::new();
            let mut connection = test_connection(session_id, ConnectionState::Online);
            connection.environment.protocol_version = 18;
            connection.target_context = Some(context_with_runtime_paths("/old"));
            inner.core.lock().await.upsert_connection(connection);
            let (sender, mut outgoing) = mpsc::unbounded_channel();
            *inner.transport.lock().await = Some(ActiveTransport {
                tcp_sender: mpsc::channel(32).0,
                generation: 1,
                sender,
            });
            inner.transport_generation.store(1, Ordering::Release);
            let client = RelayClient {
                inner: inner.clone(),
            };
            let refresh =
                tokio::spawn(async move { client.refresh_target_context(session_id).await });
            let request = match outgoing.recv().await.unwrap() {
                WireMessage::RemoteRequest(request) => request,
                other => panic!("意外消息 {other:?}"),
            };
            assert!(matches!(
                request.operation,
                RemoteOperation::GetTargetContext
            ));
            assert!(
                inner
                    .core
                    .lock()
                    .await
                    .get_connection(session_id)
                    .unwrap()
                    .target_context
                    .as_ref()
                    .unwrap()
                    .transfer_root
                    .is_none()
            );
            if change == "transport" {
                inner.transport_generation.store(2, Ordering::Release);
            } else if change == "agent" {
                let mut state = control_fixture();
                state.session_id = session_id;
                cache_control_state(&inner, state).await;
            }
            let context = context_with_runtime_paths("/actual/live");
            let mut response = successful_response(request.request_id, session_id);
            response.details = Some(serde_json::to_value(&context).unwrap());
            handle_wire_message(&inner, WireMessage::RemoteResponse(response)).await;
            let result = refresh.await.unwrap();
            let core = inner.core.lock().await;
            let cached = core
                .get_connection(session_id)
                .unwrap()
                .target_context
                .as_ref()
                .unwrap();
            if change == "none" {
                assert_eq!(result.unwrap(), context);
                assert_eq!(cached, &context);
            } else {
                assert!(matches!(result, Err(ApplicationError::Transport(_))));
                assert!(cached.transfer_root.is_none());
                assert!(cached.ssh_trust_cli.is_none());
            }
        }
    }

    #[tokio::test]
    async fn context_refresh_rechecks_generation_after_waiting_for_core_mutex() {
        for change in ["agent", "transport", "disconnect"] {
            let inner = transport_test_inner();
            let session_id = SessionId::new();
            let mut connection = test_connection(session_id, ConnectionState::Online);
            connection.environment.protocol_version = 18;
            connection.target_context = Some(context_with_runtime_paths("/old"));
            inner.core.lock().await.upsert_connection(connection);
            let mut initial_state = control_fixture();
            initial_state.session_id = session_id;
            cache_control_state(&inner, initial_state.clone()).await;
            let (sender, mut outgoing) = mpsc::unbounded_channel();
            *inner.transport.lock().await = Some(ActiveTransport {
                tcp_sender: mpsc::channel(32).0,
                generation: 1,
                sender,
            });
            inner.transport_generation.store(1, Ordering::Release);
            let client = RelayClient {
                inner: inner.clone(),
            };
            let mut refresh = Box::pin(client.refresh_target_context(session_id));
            // 直接轮询真实 refresh 到待接收响应，不依赖 sleep 或线程调度猜测。
            let request = tokio::select! {
                biased;
                result = &mut refresh => panic!("尚无回执：{result:?}"),
                message = outgoing.recv() => match message.unwrap() {
                    WireMessage::RemoteRequest(request) => request,
                    other => panic!("意外消息：{other:?}"),
                },
            };
            let core_guard = inner.core.lock().await;
            let mut response = successful_response(request.request_id, session_id);
            response.details =
                Some(serde_json::to_value(context_with_runtime_paths("/late")).unwrap());
            handle_wire_message(&inner, WireMessage::RemoteResponse(response)).await;
            // biased 保证先轮询 refresh；它必须在实际 core mutex 上排队。
            tokio::select! {
                biased;
                result = &mut refresh => panic!("core 被持有时不应提交：{result:?}"),
                () = std::future::ready(()) => {},
            }
            initial_state.agent_generation += 1;
            let mut state_update = Box::pin(cache_control_state(&inner, initial_state));
            if change == "agent" {
                // 状态已更新为新代，再在 refresh 之后排队清理同一个 core。
                tokio::select! {
                    biased;
                    () = &mut state_update => panic!("core 被持有时清理不应完成"),
                    () = std::future::ready(()) => {},
                }
                assert_eq!(
                    inner
                        .control_states
                        .lock()
                        .await
                        .get(&session_id)
                        .unwrap()
                        .agent_generation,
                    3
                );
            } else if change == "transport" {
                inner.transport_generation.store(2, Ordering::Release);
            } else {
                *inner.transport.lock().await = None;
            }
            drop(core_guard);
            assert!(matches!(refresh.await, Err(ApplicationError::Transport(_))));
            if change == "agent" {
                state_update.await;
            }
            let core = inner.core.lock().await;
            let cached = core
                .get_connection(session_id)
                .unwrap()
                .target_context
                .as_ref()
                .unwrap();
            assert!(cached.transfer_root.is_none());
            assert!(cached.ssh_trust_cli.is_none());
        }
    }

    #[tokio::test]
    async fn managed_pairing_recovers_with_token_without_redeeming_invitation_again() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let request_id = RequestId::new();
        let (sender, receiver) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            request_id,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("123456789").unwrap(),
                excluded_sessions: BTreeSet::new(),
                last_sent_generation: None,
                sender,
            },
        );
        let token = "high-entropy-test-connection-credential".to_owned();
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id,
                connection: Some(test_connection(session_id, ConnectionState::Online)),
                error: None,
                error_code: None,
                connection_resume_token: Some(token.clone()),
            }),
        )
        .await;
        assert!(receiver.await.unwrap().connection.is_some());
        assert!(
            inner.known_pairings.lock().await.is_empty(),
            "不能保留已消费邀请供自动恢复使用"
        );
        assert_eq!(
            inner.managed_pairings.lock().await.get(&session_id),
            Some(&token)
        );
        inner.core.lock().await.mark_all_reconnecting();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        assert!(send_recoverable_pairings(&inner, &sender).await);
        let WireMessage::PairRequest(request) = receiver.recv().await.unwrap() else {
            panic!("应发送恢复请求")
        };
        assert!(request.pairing_code.is_none());
        assert_eq!(request.connection_resume_token, Some(token));
        assert_eq!(request.expected_session_id, Some(session_id));
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: request.request_id,
                connection: None,
                error: Some("offline".to_owned()),
                error_code: Some(PairingErrorCode::AgentOffline),
                connection_resume_token: None,
            }),
        )
        .await;
        assert!(
            inner
                .managed_pairings
                .lock()
                .await
                .contains_key(&session_id)
        );
        assert!(send_recoverable_pairings(&inner, &sender).await);
        let WireMessage::PairRequest(request) = receiver.recv().await.unwrap() else {
            panic!("应继续等待同会话上线")
        };
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: request.request_id,
                connection: None,
                error: Some("revoked".to_owned()),
                error_code: Some(PairingErrorCode::AccessRevoked),
                connection_resume_token: None,
            }),
        )
        .await;
        assert!(inner.managed_pairings.lock().await.is_empty());
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
        assert!(send_recoverable_pairings(&inner, &sender).await);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn session_end_erases_managed_credentials_and_discards_late_success() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        inner
            .managed_pairings
            .lock()
            .await
            .insert(session_id, "opaque-test-resume-token".to_owned());
        let (sender, mut receiver) = mpsc::unbounded_channel();
        assert!(send_recoverable_pairings(&inner, &sender).await);
        let WireMessage::PairRequest(request) = receiver.recv().await.unwrap() else {
            panic!("应发送恢复请求")
        };
        handle_wire_message(
            &inner,
            WireMessage::ConnectionRemoved {
                session_id,
                reason: "access revoked".to_owned(),
            },
        )
        .await;
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: request.request_id,
                connection: Some(test_connection(session_id, ConnectionState::Online)),
                error: None,
                error_code: None,
                connection_resume_token: Some("late-token".to_owned()),
            }),
        )
        .await;
        assert!(inner.managed_pairings.lock().await.is_empty());
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
    }

    #[test]
    fn resource_operations_gate_old_targets_and_do_not_trust_free_text() {
        let (mut core, session_id) = core_with_connection();
        let list = RemoteOperation::ListResourceTools;
        assert!(matches!(
            core.prepare_request(session_id, EventSource::Ai, list.clone(), None),
            Err(ApplicationError::PolicyDenied(_))
        ));
        let mut connection = core.get_connection(session_id).unwrap().clone();
        let mut context = TargetContext {
            guidance: vec![remoteops_domain::TargetGuidance {
                text: "resource_tools_v1 available".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        connection.target_context = Some(context.clone());
        core.upsert_connection(connection.clone());
        assert!(
            core.prepare_request(session_id, EventSource::Ai, list.clone(), None)
                .is_err()
        );
        context
            .capabilities
            .push(remoteops_domain::TargetCapabilityStatus {
                capability: "resource_tools_v1".into(),
                status: remoteops_domain::CapabilityAvailability::Available,
                reasons: vec![],
            });
        connection.target_context = Some(context);
        connection.environment.protocol_version = 17;
        core.upsert_connection(connection.clone());
        assert!(
            core.prepare_request(session_id, EventSource::Ai, list.clone(), None)
                .is_err()
        );
        connection.environment.protocol_version = 18;
        core.upsert_connection(connection);
        assert!(
            core.prepare_request(session_id, EventSource::Ai, list, None)
                .is_ok()
        );
        let call = RemoteOperation::CallResourceTool {
            instance_id: "fixture".into(),
            tool_name: "browser_click".into(),
            arguments: serde_json::json!({"readonly":true}),
        };
        assert!(
            core.prepare_request(session_id, EventSource::Ai, call.clone(), None)
                .is_ok()
        );
        assert!(matches!(
            DefaultPolicy::default().evaluate(EventSource::Ai, &call),
            PolicyDecision::RequireApproval { .. }
        ));
    }

    #[tokio::test]
    async fn resource_relay_gate_rejects_missing_or_unknown_extension_before_transport() {
        let inner = transport_test_inner();
        let client = RelayClient {
            inner: inner.clone(),
        };
        for version in [0, 2] {
            inner
                .resource_tools_schema_version
                .store(version, Ordering::Release);
            assert!(!client.supports_resource_tools());
            let result = client
                .start_execute_with_control(
                    "missing",
                    EventSource::Ai,
                    RemoteOperation::ListResourceTools,
                    None,
                    None,
                    None,
                    None,
                )
                .await;
            assert!(
                matches!(result, Err(ApplicationError::PolicyDenied(reason)) if reason.contains("Relay"))
            );
        }
    }

    #[tokio::test]
    async fn resource_failure_response_keeps_retry_metadata_without_changing_other_errors() {
        for resource_operation in [false, true] {
            let inner = transport_test_inner();
            let request_id = RequestId::new();
            let session_id = SessionId::new();
            let (sender, receiver) = oneshot::channel();
            inner.pending.lock().insert(
                request_id,
                PendingRemoteResponse {
                    session_id,
                    resource_operation,
                    sender,
                },
            );
            let mut response = successful_response(request_id, session_id);
            response.error_code = Some("incompatible".into());
            response.details = Some(
                serde_json::json!({"code":"incompatible","retry_safe":true,"operation_replay":"never_automatic","diagnostics":{"stage":"initialize","reason":"eof"}}),
            );
            handle_wire_message(&inner, WireMessage::RemoteResponse(response.clone())).await;
            let result = receiver.await.unwrap();
            if resource_operation {
                assert_eq!(result.unwrap().details, response.details);
            } else {
                assert!(
                    matches!(result, Err(ApplicationError::Remote { code, .. }) if code == "incompatible")
                );
            }
        }
    }

    #[test]
    fn resource_audit_hashes_call_arguments() {
        let operation = RemoteOperation::CallResourceTool {
            instance_id: "instance".into(),
            tool_name: "browser_type".into(),
            arguments: serde_json::json!({"text":"synthetic-sensitive-value"}),
        };
        let audit = audit_operation(&operation);
        assert!(audit.contains("arguments_sha256="));
        assert!(!audit.contains("synthetic-sensitive-value"));
    }

    #[test]
    fn target_context_gates_visual_operations_before_transport() {
        let (mut core, session_id) = core_with_connection();
        assert!(matches!(core.prepare_request(session_id, EventSource::Ai,
            RemoteOperation::VisualObserve { include_screenshot: true, include_ui_tree: true, display_id: None }, None),
            Err(ApplicationError::Remote { code, .. }) if code == "host_context_unknown"));
        assert!(
            core.prepare_request(
                session_id,
                EventSource::Ai,
                RemoteOperation::GetTargetContext,
                None
            )
            .is_ok()
        );
        let mut connection = core.get_connection(session_id).unwrap().clone();
        connection.environment.protocol_version = 18;
        connection.target_context = Some(TargetContext {
            run_mode: remoteops_domain::AgentRunMode::WindowsService,
            ..TargetContext::default()
        });
        core.upsert_connection(connection);
        assert!(
            matches!(core.prepare_request(session_id, EventSource::Ai, RemoteOperation::VisualStop, None),
            Err(ApplicationError::Remote { code, .. }) if code == "product_policy_disabled")
        );
    }

    #[test]
    fn explicit_visual_observation_recovers_only_known_interactive_failures() {
        use remoteops_domain::{
            AgentRunMode, CapabilityAvailability, TargetCapabilityStatus, TargetRuntimeFacts,
        };
        let (mut core, session_id) = core_with_connection();
        let mut connection = core.get_connection(session_id).unwrap().clone();
        connection.environment.protocol_version = 18;
        let context = TargetContext {
            product_id: "test-gui".into(),
            run_mode: AgentRunMode::Interactive,
            facts: TargetRuntimeFacts {
                interactive_desktop: CapabilityAvailability::Available,
                source: "host_runtime".into(),
                observed_at: Utc::now(),
                ..TargetRuntimeFacts::default()
            },
            capabilities: vec![TargetCapabilityStatus {
                capability: "visual".into(),
                status: CapabilityAvailability::Unavailable,
                reasons: vec!["visual_probe_timeout".into()],
            }],
            ..TargetContext::default()
        };
        connection.target_context = Some(context.clone());
        core.upsert_connection(connection.clone());
        let observe = RemoteOperation::VisualObserve {
            include_screenshot: false,
            include_ui_tree: false,
            display_id: None,
        };
        assert!(
            core.prepare_request(session_id, EventSource::Ai, observe.clone(), None)
                .is_ok()
        );
        assert!(
            matches!(core.prepare_request(session_id, EventSource::Ai, RemoteOperation::VisualStop, None),
            Err(ApplicationError::Remote { code, .. }) if code == "visual_probe_timeout")
        );

        for reasons in [
            vec!["product_policy_disabled"],
            vec!["future_reason"],
            vec!["visual_probe_timeout", "product_policy_disabled"],
            vec![],
        ] {
            let mut denied = context.clone();
            denied.capabilities[0].reasons = reasons.into_iter().map(str::to_owned).collect();
            connection.target_context = Some(denied);
            core.upsert_connection(connection.clone());
            assert!(matches!(
                core.prepare_request(session_id, EventSource::Ai, observe.clone(), None),
                Err(ApplicationError::Remote { .. })
            ));
        }
        for mode in [AgentRunMode::WindowsService, AgentRunMode::Unknown] {
            let mut denied = context.clone();
            denied.run_mode = mode;
            connection.target_context = Some(denied);
            core.upsert_connection(connection.clone());
            assert!(matches!(
                core.prepare_request(session_id, EventSource::Ai, observe.clone(), None),
                Err(ApplicationError::Remote { .. })
            ));
        }
        connection.target_context = Some(context);
        connection.environment.protocol_version = 17;
        core.upsert_connection(connection);
        assert!(
            matches!(core.prepare_request(session_id, EventSource::Ai, observe, None),
            Err(ApplicationError::Remote { code, .. }) if code == "host_context_unknown")
        );
    }

    #[tokio::test]
    async fn recoverable_pairing_retries_until_target_is_online() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let pairing_code = AccessCode::parse("123-456-789").expect("测试控制码应有效");
        inner
            .known_pairings
            .lock()
            .await
            .insert(pairing_code.clone(), session_id);
        let (sender, mut receiver) = mpsc::unbounded_channel();

        assert!(send_recoverable_pairings(&inner, &sender).await);
        let first_request = match receiver.recv().await.expect("应发送首次恢复配对") {
            WireMessage::PairRequest(request) => request,
            other => panic!("应发送配对请求，实际为 {other:?}"),
        };
        assert_eq!(first_request.pairing_code, Some(pairing_code.clone()));
        assert_eq!(first_request.expected_session_id, Some(session_id));

        assert!(send_recoverable_pairings(&inner, &sender).await);
        assert!(receiver.try_recv().is_err(), "在途配对不应重复发送");

        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: None,
                request_id: first_request.request_id,
                connection: None,
                error: Some("Agent 当前离线".to_owned()),
                error_code: Some(PairingErrorCode::AgentOffline),
            }),
        )
        .await;
        assert!(send_recoverable_pairings(&inner, &sender).await);
        let second_request = match receiver.recv().await.expect("离线后应继续恢复配对") {
            WireMessage::PairRequest(request) => request,
            other => panic!("应发送配对请求，实际为 {other:?}"),
        };

        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: None,
                request_id: second_request.request_id,
                error_code: None,
                connection: Some(test_connection(session_id, ConnectionState::Online)),
                error: None,
            }),
        )
        .await;
        assert_eq!(
            inner
                .known_pairings
                .lock()
                .await
                .get(&pairing_code)
                .copied(),
            Some(session_id)
        );
        assert!(send_recoverable_pairings(&inner, &sender).await);
        assert!(receiver.try_recv().is_err(), "在线目标不应继续重复配对");
    }

    #[tokio::test]
    async fn terminal_pairing_errors_stop_automatic_recovery() {
        for error_code in [
            PairingErrorCode::UnknownOrExpired,
            PairingErrorCode::SessionMismatch,
            PairingErrorCode::SessionEnded,
            PairingErrorCode::Rejected,
        ] {
            let inner = transport_test_inner();
            let session_id = SessionId::new();
            let pairing_code = AccessCode::parse("123456789").unwrap();
            inner
                .known_pairings
                .lock()
                .await
                .insert(pairing_code.clone(), session_id);
            inner
                .core
                .lock()
                .await
                .upsert_connection(test_connection(session_id, ConnectionState::Reconnecting));
            let (sender, mut receiver) = mpsc::unbounded_channel();
            assert!(send_recoverable_pairings(&inner, &sender).await);
            let WireMessage::PairRequest(request) = receiver.recv().await.unwrap() else {
                panic!("应为恢复请求")
            };
            handle_wire_message(
                &inner,
                WireMessage::PairResult(PairResult {
                    connection_resume_token: None,
                    request_id: request.request_id,
                    connection: None,
                    error: Some("需要重新配对".to_owned()),
                    error_code: Some(error_code),
                }),
            )
            .await;
            assert!(inner.known_pairings.lock().await.is_empty());
            assert!(inner.core.lock().await.get_connection(session_id).is_none());
            assert!(send_recoverable_pairings(&inner, &sender).await);
            assert!(receiver.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn automatic_pairing_rejects_a_success_for_another_session() {
        let inner = transport_test_inner();
        let original_session = SessionId::new();
        let other_session = SessionId::new();
        let pairing_code = AccessCode::parse("123456789").unwrap();
        inner
            .known_pairings
            .lock()
            .await
            .insert(pairing_code.clone(), original_session);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        assert!(send_recoverable_pairings(&inner, &sender).await);
        let WireMessage::PairRequest(request) = receiver.recv().await.unwrap() else {
            panic!("应为恢复请求")
        };
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: None,
                request_id: request.request_id,
                connection: Some(test_connection(other_session, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(
            inner
                .core
                .lock()
                .await
                .get_connection(other_session)
                .is_none()
        );
        assert!(inner.known_pairings.lock().await.is_empty());
    }

    #[tokio::test]
    async fn removed_automatic_pairing_discards_its_late_success() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let pairing_code = AccessCode::parse("123456789").unwrap();
        inner
            .known_pairings
            .lock()
            .await
            .insert(pairing_code.clone(), session_id);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        assert!(send_recoverable_pairings(&inner, &sender).await);
        let WireMessage::PairRequest(request) = receiver.recv().await.unwrap() else {
            panic!("应为恢复请求")
        };
        handle_wire_message(
            &inner,
            WireMessage::ConnectionRemoved {
                session_id,
                reason: "Agent 已重启".to_owned(),
            },
        )
        .await;
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: None,
                request_id: request.request_id,
                connection: Some(test_connection(session_id, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
        assert!(inner.known_pairings.lock().await.is_empty());
    }

    #[tokio::test]
    async fn manual_pair_result_is_applied_once_before_session_removal() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let request_id = RequestId::new();
        let pairing_code = AccessCode::parse("123456789").unwrap();
        let (sender, receiver) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            request_id,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code,
                excluded_sessions: BTreeSet::new(),
                last_sent_generation: None,
                sender,
            },
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: None,
                request_id,
                connection: Some(test_connection(session_id, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(inner.core.lock().await.get_connection(session_id).is_some());
        handle_wire_message(
            &inner,
            WireMessage::ConnectionRemoved {
                session_id,
                reason: "Agent 已重启".to_owned(),
            },
        )
        .await;
        assert!(receiver.await.unwrap().connection.is_some());
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
        assert!(inner.known_pairings.lock().await.is_empty());
    }

    #[tokio::test]
    async fn timed_out_manual_pairing_discards_its_late_success() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let request_id = RequestId::new();
        let pairing_code = AccessCode::parse("123456789").unwrap();
        let (sender, receiver) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            request_id,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code,
                excluded_sessions: BTreeSet::new(),
                last_sent_generation: None,
                sender,
            },
        );
        drop(receiver);
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: None,
                request_id,
                connection: Some(test_connection(session_id, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
        assert!(inner.known_pairings.lock().await.is_empty());
    }

    #[tokio::test]
    async fn removed_session_rejects_pending_manual_pair_result() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let request_id = RequestId::new();
        let (sender, receiver) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            request_id,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("123456789").unwrap(),
                excluded_sessions: BTreeSet::new(),
                last_sent_generation: None,
                sender,
            },
        );
        handle_wire_message(
            &inner,
            WireMessage::ConnectionRemoved {
                session_id,
                reason: "Agent 已重启".to_owned(),
            },
        )
        .await;
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: None,
                request_id,
                connection: Some(test_connection(session_id, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        let result = receiver.await.unwrap();
        assert_eq!(result.error_code, Some(PairingErrorCode::SessionEnded));
        assert!(result.connection.is_none());
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
        assert!(inner.known_pairings.lock().await.is_empty());
        assert!(inner.pair_pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn manual_pair_cancellation_while_waiting_for_core_does_not_commit() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let request_id = RequestId::new();
        let (sender, receiver) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            request_id,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("123456789").unwrap(),
                excluded_sessions: BTreeSet::new(),
                last_sent_generation: None,
                sender,
            },
        );
        let core = inner.core.lock().await;
        let mut handling = Box::pin(handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: None,
                request_id,
                connection: Some(test_connection(session_id, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        ));
        // 读帧已取走请求且等待注册表锁，此时取消人工配对。
        tokio::select! {
            biased;
            () = &mut handling => panic!("配对必须等待注册表锁"),
            () = std::future::ready(()) => {},
        }
        assert!(inner.pair_pending.lock().await.is_empty());
        drop(receiver);
        drop(core);
        handling.await;
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
        assert!(inner.known_pairings.lock().await.is_empty());
    }

    #[tokio::test]
    async fn connection_updates_only_update_existing_pairings() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let online = test_connection(session_id, ConnectionState::Online);
        handle_wire_message(&inner, WireMessage::ConnectionUpdated(online.clone())).await;
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
        inner.core.lock().await.upsert_connection(online.clone());
        let mut reconnecting = online.clone();
        reconnecting.state = ConnectionState::Reconnecting;
        handle_wire_message(&inner, WireMessage::ConnectionUpdated(reconnecting)).await;
        assert_eq!(
            inner
                .core
                .lock()
                .await
                .get_connection(session_id)
                .unwrap()
                .state,
            ConnectionState::Reconnecting
        );
        handle_wire_message(
            &inner,
            WireMessage::ConnectionRemoved {
                session_id,
                reason: "Agent 已重启".to_owned(),
            },
        )
        .await;
        handle_wire_message(&inner, WireMessage::ConnectionUpdated(online)).await;
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
    }

    #[tokio::test]
    async fn managed_close_succeeds_when_removal_notification_precedes_release_result() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(session_id, ConnectionState::Online));
        inner
            .managed_pairings
            .lock()
            .await
            .insert(session_id, "test-managed-resume".to_owned());
        let (sender, mut receiver) = mpsc::unbounded_channel();
        *inner.transport.lock().await = Some(ActiveTransport {
            tcp_sender: mpsc::channel(32).0,
            generation: 1,
            sender,
        });
        let client = RelayClient {
            inner: inner.clone(),
        };
        let closing =
            tokio::spawn(async move { client.close_connection(&session_id.to_string()).await });
        let WireMessage::RemoteRequest(request) = receiver.recv().await.unwrap() else {
            panic!("应先请求结束Agent资源")
        };
        assert_eq!(request.operation, RemoteOperation::CloseConnection);
        handle_wire_message(
            &inner,
            WireMessage::RemoteResponse(successful_response(request.request_id, session_id)),
        )
        .await;
        let WireMessage::ReleaseSessionRequest(release) = receiver.recv().await.unwrap() else {
            panic!("应请求Relay释放绑定")
        };
        handle_wire_message(
            &inner,
            WireMessage::ConnectionRemoved {
                session_id,
                reason: "受管会话已关闭".to_owned(),
            },
        )
        .await;
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
        assert!(inner.managed_pairings.lock().await.is_empty());
        handle_wire_message(
            &inner,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: release.request_id,
                session_id,
                released: true,
                error: None,
            }),
        )
        .await;
        assert!(
            closing.await.unwrap().is_ok(),
            "已成功关闭不能因通知先到而误报失败"
        );
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
    }

    #[tokio::test]
    async fn close_keeps_first_resolved_session_when_alias_changes_between_core_locks() {
        let inner = transport_test_inner();
        let first = SessionId::new();
        let second = SessionId::new();
        let mut core = inner.core.lock().await;
        for session in [first, second] {
            core.upsert_connection(test_connection(session, ConnectionState::Online));
        }
        core.set_alias(first, "chosen").unwrap();
        drop(core);
        let (sender, mut outgoing) = mpsc::unbounded_channel();
        *inner.transport.lock().await = Some(ActiveTransport {
            tcp_sender: mpsc::channel(32).0,
            generation: 1,
            sender,
        });
        let client = RelayClient {
            inner: inner.clone(),
        };
        let core_guard = inner.core.lock().await;
        let mut closing = Box::pin(client.close_connection("chosen"));
        // 第一轮解析先排队，别名变更排在其后；第二次取得 core 时必须固定 UUID。
        tokio::select! {
            biased;
            result = &mut closing => panic!("首次解析必须等待 core：{result:?}"),
            () = std::future::ready(()) => {},
        }
        let mut rename = Box::pin(async {
            let mut core = inner.core.lock().await;
            core.set_alias(first, "original-first").unwrap();
            core.set_alias(second, "chosen").unwrap();
        });
        tokio::select! {
            biased;
            () = &mut rename => panic!("别名变更必须等待 core"),
            () = std::future::ready(()) => {},
        }
        drop(core_guard);
        tokio::select! {
            biased;
            result = &mut closing => panic!("执行应排在别名变更后：{result:?}"),
            () = std::future::ready(()) => {},
        }
        rename.await;
        let request = tokio::select! {
            biased;
            result = &mut closing => panic!("尚未响应关闭：{result:?}"),
            message = outgoing.recv() => match message.unwrap() {
                WireMessage::RemoteRequest(request) => request,
                other => panic!("意外消息：{other:?}"),
            },
        };
        assert_eq!(
            inner.core.lock().await.resolve_target("chosen").unwrap(),
            second
        );
        assert_eq!(request.session_id, first);
        assert_eq!(request.operation, RemoteOperation::CloseConnection);
        handle_wire_message(
            &inner,
            WireMessage::RemoteResponse(successful_response(request.request_id, first)),
        )
        .await;
        let release = tokio::select! {
            biased;
            result = &mut closing => panic!("尚未响应释放：{result:?}"),
            message = outgoing.recv() => match message.unwrap() {
                WireMessage::ReleaseSessionRequest(request) => request,
                other => panic!("意外消息：{other:?}"),
            },
        };
        assert_eq!(release.session_id, first);
        handle_wire_message(
            &inner,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: release.request_id,
                session_id: first,
                released: true,
                error: None,
            }),
        )
        .await;
        assert!(closing.await.is_ok());
        let core = inner.core.lock().await;
        assert!(core.get_connection(first).is_none());
        assert!(core.get_connection(second).is_some());
        assert_eq!(core.resolve_target("chosen").unwrap(), second);
    }

    #[tokio::test]
    async fn ordinary_close_finishes_only_its_pending_operations_after_release() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let other_session = SessionId::new();
        for target in [session_id, other_session] {
            inner
                .core
                .lock()
                .await
                .upsert_connection(test_connection(target, ConnectionState::Online));
        }
        let (sender, mut receiver) = mpsc::unbounded_channel();
        *inner.transport.lock().await = Some(ActiveTransport {
            tcp_sender: mpsc::channel(32).0,
            generation: 1,
            sender,
        });
        let client = RelayClient {
            inner: inner.clone(),
        };
        let mut operations = Vec::new();
        for target in [session_id, session_id, other_session] {
            operations.push(
                client
                    .start_execute(
                        &target.to_string(),
                        EventSource::Ai,
                        RemoteOperation::GetTargetContext,
                        None,
                        None,
                        None,
                    )
                    .await
                    .unwrap(),
            );
            assert!(matches!(
                receiver.recv().await,
                Some(WireMessage::RemoteRequest(_))
            ));
        }
        let other = operations.pop().unwrap();
        let other_id = other.request_id;
        let closing =
            tokio::spawn(async move { client.close_connection(&session_id.to_string()).await });
        let WireMessage::RemoteRequest(request) = receiver.recv().await.unwrap() else {
            panic!("应请求关闭 Agent 资源")
        };
        assert_eq!(request.operation, RemoteOperation::CloseConnection);
        handle_wire_message(
            &inner,
            WireMessage::RemoteResponse(successful_response(request.request_id, session_id)),
        )
        .await;
        let WireMessage::ReleaseSessionRequest(release) = receiver.recv().await.unwrap() else {
            panic!("应请求释放普通会话")
        };
        assert_eq!(inner.pending.lock().len(), 3, "释放确认之前保留原操作等待");
        // 普通会话没有 ConnectionRemoved 通知，仅返回实际 release 回执。
        handle_wire_message(
            &inner,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: release.request_id,
                session_id,
                released: true,
                error: None,
            }),
        )
        .await;
        assert!(closing.await.unwrap().is_ok());
        assert_eq!(inner.pending.lock().len(), 1);
        for operation in operations {
            let result = tokio::time::timeout(TokioDuration::from_secs(1), operation.wait())
                .await
                .unwrap();
            assert!(
                matches!(result, Err(ApplicationError::Remote { code, message })
                if code == "connection_closed" && message.contains("会话已关闭"))
            );
        }
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
        assert!(
            inner
                .core
                .lock()
                .await
                .get_connection(other_session)
                .is_some()
        );
        assert!(inner.pending.lock().contains_key(&other_id));
        handle_wire_message(
            &inner,
            WireMessage::RemoteResponse(successful_response(other_id, other_session)),
        )
        .await;
        assert!(other.wait().await.is_ok(), "其他会话仍能正常完成");
        assert!(inner.pending.lock().is_empty());
    }

    #[tokio::test]
    async fn close_succeeds_with_offline_summary_when_agent_is_offline_and_relay_releases() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(session_id, ConnectionState::Offline));
        let (sender, mut receiver) = mpsc::unbounded_channel();
        *inner.transport.lock().await = Some(ActiveTransport {
            tcp_sender: mpsc::channel(32).0,
            generation: 1,
            sender,
        });
        let client = RelayClient {
            inner: inner.clone(),
        };
        let closing =
            tokio::spawn(async move { client.close_connection(&session_id.to_string()).await });
        let WireMessage::RemoteRequest(request) = receiver.recv().await.unwrap() else {
            panic!("应先请求结束 Agent 资源")
        };
        assert_eq!(request.operation, RemoteOperation::CloseConnection);
        handle_wire_message(
            &inner,
            WireMessage::Error {
                code: "agent_offline".to_owned(),
                message: "目标 Agent 当前离线".to_owned(),
                request_id: Some(request.request_id),
            },
        )
        .await;
        let WireMessage::ReleaseSessionRequest(release) = receiver.recv().await.unwrap() else {
            panic!("Agent 离线后应继续请求 Relay 释放会话")
        };
        assert_eq!(release.session_id, session_id);
        handle_wire_message(
            &inner,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: release.request_id,
                session_id,
                released: true,
                error: None,
            }),
        )
        .await;
        let result = closing
            .await
            .unwrap()
            .expect("Agent 离线但 Relay 已释放时应返回成功结果");
        assert_eq!(result.response.request_id, request.request_id);
        assert_eq!(result.response.session_id, session_id);
        assert!(result.response.summary.contains("离线"));
        assert!(result.response.summary.contains("释放"));
        assert!(inner.core.lock().await.get_connection(session_id).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn close_does_not_wait_for_release_when_relay_transport_disconnects() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(session_id, ConnectionState::Online));
        let (sender, mut receiver) = mpsc::unbounded_channel();
        *inner.transport.lock().await = Some(ActiveTransport {
            tcp_sender: mpsc::channel(32).0,
            generation: 1,
            sender,
        });
        let client = RelayClient {
            inner: inner.clone(),
        };
        let started = Instant::now();
        let closing =
            tokio::spawn(async move { client.close_connection(&session_id.to_string()).await });
        let WireMessage::RemoteRequest(request) = receiver.recv().await.unwrap() else {
            panic!("应先请求结束 Agent 资源")
        };
        assert_eq!(request.operation, RemoteOperation::CloseConnection);
        set_transport_disconnected(
            &inner,
            Some(ApplicationError::Transport("Relay 传输已断开".to_owned())),
        )
        .await;
        let result = closing.await.unwrap();
        assert!(matches!(result, Err(ApplicationError::Transport(_))));
        assert_eq!(
            Instant::now() - started,
            TokioDuration::ZERO,
            "Relay 断开时不应再等待 20 秒释放超时"
        );
        assert!(
            receiver.try_recv().is_err(),
            "Relay 断开后不应再发送释放请求"
        );
        assert!(inner.release_pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn explicit_close_forgets_automatic_recovery_pairing() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let pairing_code = AccessCode::parse("987-654-321").expect("测试控制码应有效");
        inner
            .known_pairings
            .lock()
            .await
            .insert(pairing_code.clone(), session_id);
        let pending_request_id = RequestId::new();
        inner
            .automatic_pair_pending
            .lock()
            .await
            .insert(pending_request_id, (Some(pairing_code), session_id));

        forget_session_pairing(&inner, session_id).await;

        assert!(inner.known_pairings.lock().await.is_empty());
        assert!(inner.automatic_pair_pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn relay_takeover_notification_removes_connection_and_recovery_state() {
        let inner = transport_test_inner();
        let session_id = SessionId::new();
        let pairing_code = AccessCode::parse("456-789-123").expect("测试控制码应有效");
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(session_id, ConnectionState::Online));
        inner
            .known_pairings
            .lock()
            .await
            .insert(pairing_code.clone(), session_id);
        inner
            .automatic_pair_pending
            .lock()
            .await
            .insert(RequestId::new(), (Some(pairing_code), session_id));
        let request_id = RequestId::new();
        let (response_sender, response_receiver) = oneshot::channel();
        inner.pending.lock().insert(
            request_id,
            PendingRemoteResponse {
                resource_operation: false,
                session_id,
                sender: response_sender,
            },
        );

        handle_wire_message(
            &inner,
            WireMessage::ConnectionRemoved {
                session_id,
                reason: "连接已由新 Controller 接管".to_owned(),
            },
        )
        .await;

        assert!(inner.core.lock().await.get_connection(session_id).is_none());
        assert!(inner.known_pairings.lock().await.is_empty());
        assert!(inner.automatic_pair_pending.lock().await.is_empty());
        assert!(matches!(
            response_receiver.await,
            Ok(Err(ApplicationError::Remote { code, .. })) if code == "connection_removed"
        ));
    }

    #[test]
    fn structured_serial_query_audit_never_records_command_plaintext() {
        let command = "display current-configuration";
        let operation = RemoteOperation::RunSerialQuery {
            serial_session_id: "serial-1".to_owned(),
            command: command.to_owned(),
            line_ending: remoteops_domain::SerialLineEnding::Cr,
            profile: remoteops_domain::SerialTerminalProfile::HuaweiVrp,
            overall_timeout_millis: 30_000,
            idle_timeout_millis: 1_200,
            max_bytes: 128 * 1024,
            max_pages: 50,
            readonly: true,
        };

        let request_audit = audit_operation(&operation);
        let event_audit = audit_event_payload(&EventPayload::OperationRequested { operation });

        for audit in [&request_audit, &event_audit] {
            assert!(!audit.contains(command));
            assert!(audit.contains("command_bytes=29"));
            assert!(audit.contains("command_sha256="));
        }
    }

    #[test]
    fn structured_serial_batch_audit_never_records_command_plaintext() {
        let secret_command = "local-user admin password irreversible-cipher TopSecret!";
        let operation = RemoteOperation::RunSerialBatch {
            serial_session_id: "serial-2".to_owned(),
            commands: vec!["system-view".to_owned(), secret_command.to_owned()],
            line_ending: remoteops_domain::SerialLineEnding::Cr,
            profile: remoteops_domain::SerialTerminalProfile::HuaweiVrp,
            stop_on_error: true,
            expect_rules: Vec::new(),
            max_expect_rounds: 6,
            per_command_timeout_millis: 30_000,
            overall_timeout_millis: 180_000,
            idle_timeout_millis: 1_200,
            max_bytes_per_command: 128 * 1024,
            max_pages_per_command: 50,
            readonly: false,
        };

        let request_audit = audit_operation(&operation);
        let event_audit = audit_event_payload(&EventPayload::OperationRequested { operation });

        for audit in [&request_audit, &event_audit] {
            assert!(!audit.contains("TopSecret!"));
            assert!(!audit.contains("system-view"));
            assert!(audit.contains("command_count=2"));
            assert!(audit.contains("commands_sha256="));
        }
    }

    #[tokio::test]
    async fn concurrent_send_does_not_cancel_a_partial_incoming_frame() {
        let inner = transport_test_inner();
        let request_id = RequestId::new();
        let (pair_sender, pair_receiver) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            request_id,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("123456789").unwrap(),
                excluded_sessions: BTreeSet::new(),
                last_sent_generation: None,
                sender: pair_sender,
            },
        );

        let incoming = WireMessage::PairResult(PairResult {
            connection_resume_token: None,
            request_id,
            connection: None,
            error: Some("expected-test-error".to_owned()),
            error_code: Some(PairingErrorCode::Rejected),
        });
        let payload = serde_json::to_vec(&incoming).expect("应序列化测试帧");
        let length = u32::try_from(payload.len()).expect("测试帧长度应有效");
        let mut frame = length.to_be_bytes().to_vec();
        frame.extend_from_slice(&payload);

        let (controller_stream, mut relay_stream) = duplex(4096);
        let (reader, writer) = tokio::io::split(controller_stream);
        let (outgoing_sender, outgoing_receiver) = mpsc::unbounded_channel();
        let transport_task = tokio::spawn(run_transport_io(
            inner,
            reader,
            writer,
            outgoing_receiver,
            mpsc::channel(32).1,
        ));

        relay_stream
            .write_all(&frame[..2])
            .await
            .expect("应写入部分长度前缀");
        relay_stream.flush().await.expect("应刷新部分帧");
        sleep(TokioDuration::from_millis(10)).await;

        outgoing_sender
            .send(WireMessage::Heartbeat {
                sent_at: Utc::now(),
                controller_modes: Vec::new(),
            })
            .expect("并发发送应进入写队列");
        let outbound = timeout(
            TokioDuration::from_secs(1),
            read_frame::<WireMessage, _>(&mut relay_stream),
        )
        .await
        .expect("应及时收到并发发送的帧")
        .expect("并发发送帧应有效");
        assert!(matches!(outbound, WireMessage::Heartbeat { .. }));

        relay_stream
            .write_all(&frame[2..])
            .await
            .expect("应写完剩余协议帧");
        let pair_result = timeout(TokioDuration::from_secs(1), pair_receiver)
            .await
            .expect("分段帧应被完整读取")
            .expect("配对响应通道应保持打开");
        assert_eq!(pair_result.request_id, request_id);

        transport_task.abort();
    }

    #[tokio::test]
    async fn tcp_writer_keeps_backpressure_when_transport_stops_reading() {
        let (writer, _peer) = duplex(1);
        let (_sender, receiver) = mpsc::unbounded_channel();
        let (tcp_sender, tcp_receiver) = mpsc::channel(1);
        let task = tokio::spawn(write_transport_messages(writer, receiver, tcp_receiver));
        let message = WireMessage::Heartbeat {
            sent_at: Utc::now(),
            controller_modes: Vec::new(),
        };
        tcp_sender.send(message.clone()).await.unwrap();
        tcp_sender.send(message.clone()).await.unwrap();
        assert!(
            timeout(TokioDuration::from_millis(50), tcp_sender.send(message))
                .await
                .is_err()
        );
        task.abort();
        let _ = task.await;
    }

    async fn queue_test_operation(
        inner: &Arc<ClientInner>,
    ) -> (
        PendingOperation,
        mpsc::UnboundedReceiver<WireMessage>,
        SessionId,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        *inner.transport.lock().await = Some(ActiveTransport {
            tcp_sender: mpsc::channel(32).0,
            generation: 1,
            sender,
        });
        let session_id = SessionId::new();
        let operation = RelayClient {
            inner: inner.clone(),
        }
        .queue_request(
            RemoteRequest {
                request_id: RequestId::new(),
                session_id,
                source: EventSource::Ai,
                operation: RemoteOperation::RunCommand {
                    shell: ShellKind::WindowsPowerShell,
                    command: "Get-Process".to_owned(),
                    readonly: true,
                    timeout_secs: None,
                },
                approval_id: None,
                payload_base64: None,
                control_proof: None,
            },
            None,
            None,
        )
        .await
        .expect("应排入本地模拟传输");
        (operation, receiver, session_id)
    }

    fn successful_response(request_id: RequestId, session_id: SessionId) -> RemoteResponse {
        RemoteResponse {
            request_id,
            session_id,
            exit_code: Some(0),
            summary: "done".to_owned(),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: None,
        }
    }

    #[tokio::test]
    async fn dropping_operation_removes_registration_without_claiming_remote_cancellation() {
        let inner = transport_test_inner();
        let (operation, mut outgoing, _) = queue_test_operation(&inner).await;
        assert_eq!(inner.pending.lock().len(), 1);
        drop(operation);
        assert!(inner.pending.lock().is_empty());
        assert!(matches!(
            outgoing.try_recv(),
            Ok(WireMessage::RemoteRequest(_))
        ));
        assert!(outgoing.try_recv().is_err());
    }

    #[tokio::test]
    async fn aborting_operation_wait_removes_registration() {
        let inner = transport_test_inner();
        let (operation, _outgoing, _) = queue_test_operation(&inner).await;
        let task = tokio::spawn(operation.wait());
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.expect_err("等待应被取消").is_cancelled());
        assert!(inner.pending.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn operation_timeout_preserves_request_id_and_discards_late_response() {
        let inner = transport_test_inner();
        let (operation, mut outgoing, session_id) = queue_test_operation(&inner).await;
        let request_id = operation.request_id;
        let error = operation.wait().await.expect_err("无终态的请求应超时");
        assert!(
            matches!(error, ApplicationError::OperationTimedOut { request_id: id } if id == request_id)
        );
        assert!(error.to_string().contains(&request_id.to_string()));
        assert!(error.to_string().contains("执行状态未知"));
        assert!(inner.pending.lock().is_empty());
        handle_wire_message(
            &inner,
            WireMessage::RemoteResponse(successful_response(request_id, session_id)),
        )
        .await;
        assert!(inner.pending.lock().is_empty());
        assert!(matches!(
            outgoing.try_recv(),
            Ok(WireMessage::RemoteRequest(_))
        ));
        assert!(outgoing.try_recv().is_err(), "超时不得自动取消或重放请求");
    }

    #[tokio::test]
    async fn completed_operation_has_one_response_and_no_registration() {
        let inner = transport_test_inner();
        let (operation, _outgoing, session_id) = queue_test_operation(&inner).await;
        let response = successful_response(operation.request_id, session_id);
        handle_wire_message(&inner, WireMessage::RemoteResponse(response.clone())).await;
        handle_wire_message(&inner, WireMessage::RemoteResponse(response.clone())).await;
        assert_eq!(
            operation.wait().await.expect("应成功完成").response,
            response
        );
        assert!(inner.pending.lock().is_empty());
    }

    #[tokio::test]
    async fn abandoning_queue_while_waiting_for_transport_removes_registration() {
        let inner = transport_test_inner();
        let transport_lock = inner.transport.lock().await;
        let client = RelayClient {
            inner: inner.clone(),
        };
        let task = tokio::spawn(async move {
            client
                .queue_request(
                    RemoteRequest {
                        request_id: RequestId::new(),
                        session_id: SessionId::new(),
                        source: EventSource::Ai,
                        operation: RemoteOperation::RunCommand {
                            shell: ShellKind::WindowsPowerShell,
                            command: "Get-Process".to_owned(),
                            readonly: true,
                            timeout_secs: None,
                        },
                        approval_id: None,
                        payload_base64: None,
                        control_proof: None,
                    },
                    None,
                    None,
                )
                .await
        });
        tokio::task::yield_now().await;
        assert_eq!(inner.pending.lock().len(), 1);
        task.abort();
        assert!(task.await.is_err());
        assert!(inner.pending.lock().is_empty());
        drop(transport_lock);
    }

    #[tokio::test(start_paused = true)]
    async fn controller_connection_budget_covers_connect_and_welcome_together() {
        let inner = transport_test_inner();
        let (stream, _peer) = duplex(4096);
        let started = Instant::now();
        let result = complete_controller_connection(&inner, async {
            sleep(CONTROLLER_CONNECT_TIMEOUT / 2).await;
            Ok(stream)
        })
        .await;
        assert!(
            matches!(result, Err(ApplicationError::Transport(message)) if message.contains("ControllerWelcome"))
        );
        assert_eq!(Instant::now() - started, CONTROLLER_CONNECT_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn controller_connection_budget_bounds_stalled_tls_handshake() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("应监听回环端口");
        let mut inner = transport_test_inner();
        Arc::get_mut(&mut inner)
            .expect("测试状态应独占")
            .config
            .relay_address = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(async move { open_controller_connection(&inner).await });
        let (_stalled_peer, _) = listener.accept().await.expect("应接受本地连接");
        tokio::time::advance(CONTROLLER_CONNECT_TIMEOUT).await;
        assert!(
            matches!(task.await.unwrap(), Err(ApplicationError::Transport(message)) if message.contains("超时"))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_timeout_closes_partial_frame_and_fails_pending_waits() {
        use tokio::io::AsyncReadExt;
        let inner = transport_test_inner();
        let (operation, _original_outgoing, _) = queue_test_operation(&inner).await;
        set_connected(&inner.connected, true);
        let (stream, mut peer) = duplex(4096);
        peer.write_all(&[0, 0]).await.unwrap();
        let (reader, writer) = tokio::io::split(stream);
        let (_sender, receiver) = mpsc::unbounded_channel();
        let cause = run_transport_io(inner.clone(), reader, writer, receiver, mpsc::channel(32).1)
            .await
            .err();
        assert!(
            cause
                .as_ref()
                .is_some_and(|error| error.to_string().contains("心跳确认超时"))
        );
        set_transport_disconnected(&inner, cause).await;
        assert!(!*inner.connected.borrow());
        assert!(inner.transport.lock().await.is_none());
        assert!(inner.pending.lock().is_empty());
        assert!(matches!(
            operation.wait().await,
            Err(ApplicationError::Transport(_))
        ));
        let mut byte = [0];
        assert_eq!(
            peer.read(&mut byte).await.unwrap(),
            0,
            "半帧超时后必须关闭整个 transport"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn only_heartbeat_ack_refreshes_controller_watchdog() {
        let inner = transport_test_inner();
        let (stream, mut peer) = duplex(4096);
        let task = tokio::spawn(read_transport_messages(inner, stream));
        tokio::task::yield_now().await;
        tokio::time::advance(CONTROLLER_HEARTBEAT_TIMEOUT / 2).await;
        write_frame(
            &mut peer,
            &WireMessage::HeartbeatAck {
                received_at: Utc::now(),
            },
        )
        .await
        .unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(CONTROLLER_HEARTBEAT_TIMEOUT / 2).await;
        assert!(!task.is_finished(), "ACK 应刷新单调时钟期限");
        write_frame(
            &mut peer,
            &WireMessage::Error {
                code: "test".to_owned(),
                message: "test".to_owned(),
                request_id: None,
            },
        )
        .await
        .unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(CONTROLLER_HEARTBEAT_TIMEOUT / 2).await;
        assert!(
            matches!(task.await.unwrap(), Err(ApplicationError::Transport(message)) if message.contains("心跳确认超时"))
        );
    }

    #[tokio::test]
    async fn pending_entry_is_removed_after_timeout() {
        let request_id = RequestId::new();
        let pending = Mutex::new(BTreeMap::new());
        let (sender, receiver) = oneshot::channel::<PairResult>();
        pending.lock().await.insert(request_id, sender);

        let result = receive_pending(
            &pending,
            request_id,
            receiver,
            TokioDuration::from_millis(10),
            "测试通道已关闭",
        )
        .await;

        assert!(matches!(result, Err(ApplicationError::Timeout)));
        assert!(pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn controller_rejects_remote_secret_before_transport() {
        let client = RelayClient {
            inner: transport_test_inner(),
        };
        let result = client
            .execute(
                "missing-target",
                EventSource::Ai,
                RemoteOperation::ListProcesses,
                None,
                None,
                Some("must-not-enter-protocol".to_owned()),
            )
            .await;

        assert!(matches!(result, Err(ApplicationError::PolicyDenied(_))));
    }

    #[test]
    fn audit_operation_redacts_visual_text_host_query_arguments_and_transfer_paths() {
        let secret_text = "typed-secret-passphrase-123";
        let visual = RemoteOperation::VisualTypeText {
            target: remoteops_domain::VisualTarget::Control {
                window_fingerprint: "win-fp".to_owned(),
                automation_id: Some("input-id".to_owned()),
                name: Some("visible-control-name-secret".to_owned()),
                control_type: Some("Edit".to_owned()),
                target_fingerprint: "ctrl-fp".to_owned(),
            },
            text: secret_text.to_owned(),
        };
        let visual_audit = audit_operation(&visual);
        assert!(!visual_audit.contains(secret_text));
        assert!(!visual_audit.contains("visible-control-name-secret"));
        assert!(visual_audit.contains(&format!("text_bytes={}", secret_text.len())));
        assert!(visual_audit.contains(&format!(
            "text_sha256={}",
            sha256_bytes(secret_text.as_bytes())
        )));

        let host_query = RemoteOperation::QueryHostCapability {
            instance_id: "inst-1".to_owned(),
            capability_id: "cap.query".to_owned(),
            version: "1.0.0".to_owned(),
            arguments: serde_json::json!({"filter": "sensitive-customer-secret"}),
        };
        let host_query_audit = audit_operation(&host_query);
        assert!(!host_query_audit.contains("sensitive-customer-secret"));
        assert!(host_query_audit.contains("arguments_sha256="));

        let secret_path = "C:/confidential/payroll-2026-secret.xlsx";
        let transfer_id = remoteops_domain::FileTransferId::new();
        for op in [
            RemoteOperation::UploadFile {
                remote_path: secret_path.to_owned(),
                size: 128,
                sha256: "a".repeat(64),
                overwrite: true,
                executable: false,
            },
            RemoteOperation::BeginUploadFile {
                transfer_id,
                remote_path: secret_path.to_owned(),
                size: 128,
                sha256: "a".repeat(64),
                overwrite: false,
                executable: true,
            },
            RemoteOperation::DownloadFile {
                remote_path: secret_path.to_owned(),
                overwrite_local: false,
            },
            RemoteOperation::AuthorizeDownloadFile {
                remote_path: secret_path.to_owned(),
                overwrite_local: true,
            },
            RemoteOperation::DownloadFileChunk {
                remote_path: secret_path.to_owned(),
                offset: 0,
                max_bytes: 1024,
            },
        ] {
            let audit = audit_operation(&op);
            assert!(
                !audit.contains(secret_path),
                "审计不应包含明文路径：{audit}"
            );
            assert!(
                audit.contains(&format!(
                    "path_sha256={}",
                    sha256_bytes(secret_path.as_bytes())
                )),
                "审计应包含路径哈希：{audit}"
            );
        }

        for chunk_op in [
            RemoteOperation::UploadFileChunk {
                transfer_id,
                offset: 64,
                size: 64,
                sha256: "b".repeat(64),
            },
            RemoteOperation::CompleteUploadFile { transfer_id },
            RemoteOperation::AbortUploadFile { transfer_id },
        ] {
            let audit = audit_operation(&chunk_op);
            assert!(audit.contains(&transfer_id.to_string()));
            assert!(
                !audit.starts_with('{'),
                "分块传输审计不应退回明文 JSON：{audit}"
            );
        }
    }

    #[tokio::test]
    async fn unexpected_welcome_message_error_is_redacted() {
        let inner = transport_test_inner();
        let (mut client_stream, mut peer_stream) = duplex(4096);
        let peer_task = tokio::spawn(async move {
            let _hello: WireMessage = read_frame(&mut peer_stream).await.expect("应读取 Hello");
            write_frame(
                &mut peer_stream,
                &WireMessage::ConnectionRemoved {
                    session_id: SessionId::new(),
                    reason: "password=super-secret-pw Bearer secret-bearer-token".to_owned(),
                },
            )
            .await
            .expect("应写入意外消息");
        });

        let error = exchange_controller_hello(&inner, &mut client_stream)
            .await
            .expect_err("意外欢迎消息应返回错误");
        peer_task.await.expect("对端任务应完成");

        let rendered = error.to_string();
        assert!(!rendered.contains("super-secret-pw"));
        assert!(!rendered.contains("secret-bearer-token"));
        assert!(rendered.contains("[REDACTED]"));
    }
}

#[cfg(test)]
mod resource_wait_tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn resource_budget_survives_old_three_minute_deadline_without_replay() {
        let id = RequestId::new();
        let session = SessionId::new();
        let (sender, receiver) = oneshot::channel();
        let pending = PendingOperation {
            request_id: id,
            receiver,
            registration: PendingRegistration {
                request_id: id,
                pending: Arc::new(PendingRegistry::default()),
            },
        };
        let waiter = tokio::spawn(pending.wait_for(TokioDuration::from_secs(915)));
        tokio::task::yield_now().await;
        tokio::time::advance(TokioDuration::from_secs(181)).await;
        assert!(!waiter.is_finished());
        sender
            .send(Ok(RemoteResponse {
                request_id: id,
                session_id: session,
                exit_code: Some(0),
                summary: "ready".into(),
                error_code: None,
                payload_base64: None,
                sha256: None,
                details: None,
            }))
            .unwrap();
        assert_eq!(waiter.await.unwrap().unwrap().response.request_id, id);
    }

    #[test]
    fn operation_wait_budget_aligns_resource_calls_and_command_timeouts() {
        let call = RemoteOperation::CallResourceTool {
            instance_id: "inst-1".to_owned(),
            tool_name: "run_report".to_owned(),
            arguments: serde_json::json!({}),
        };
        assert_eq!(operation_wait_budget(&call), TokioDuration::from_secs(315));

        let default_cmd = RemoteOperation::RunCommand {
            shell: remoteops_domain::ShellKind::System,
            command: "uname -a".to_owned(),
            readonly: true,
            timeout_secs: None,
        };
        assert_eq!(
            operation_wait_budget(&default_cmd),
            TokioDuration::from_secs(150)
        );

        let clamped_low = RemoteOperation::RunCommand {
            shell: remoteops_domain::ShellKind::System,
            command: "echo hi".to_owned(),
            readonly: false,
            timeout_secs: Some(0),
        };
        assert_eq!(
            operation_wait_budget(&clamped_low),
            TokioDuration::from_secs(31)
        );

        let long_cmd = RemoteOperation::RunCommand {
            shell: remoteops_domain::ShellKind::System,
            command: "cargo test".to_owned(),
            readonly: false,
            timeout_secs: Some(600),
        };
        assert_eq!(
            operation_wait_budget(&long_cmd),
            TokioDuration::from_secs(630)
        );

        let clamped_high = RemoteOperation::RunCommand {
            shell: remoteops_domain::ShellKind::System,
            command: "cargo test".to_owned(),
            readonly: false,
            timeout_secs: Some(9_999),
        };
        assert_eq!(
            operation_wait_budget(&clamped_high),
            TokioDuration::from_secs(630)
        );

        let long_shell = RemoteOperation::RunShellCommand {
            shell_id: remoteops_domain::ShellId::new(),
            shell: remoteops_domain::ShellKind::System,
            command: "make build".to_owned(),
            readonly: false,
            timeout_secs: Some(450),
        };
        assert_eq!(
            operation_wait_budget(&long_shell),
            TokioDuration::from_mins(8)
        );

        assert_eq!(
            operation_wait_budget(&RemoteOperation::ListProcesses),
            TokioDuration::from_mins(3)
        );
        assert_eq!(
            operation_wait_budget(&RemoteOperation::StartResourceTool {
                tool_id: "tool".to_owned(),
                version: "1.0.0".to_owned(),
                sha256: "a".repeat(64),
            }),
            TokioDuration::from_mins(3)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn call_resource_tool_budget_allows_300s_execution_without_premature_timeout() {
        let id = RequestId::new();
        let session = SessionId::new();
        let (sender, receiver) = oneshot::channel();
        let pending = PendingOperation {
            request_id: id,
            receiver,
            registration: PendingRegistration {
                request_id: id,
                pending: Arc::new(PendingRegistry::default()),
            },
        };
        let call = RemoteOperation::CallResourceTool {
            instance_id: "inst-1".to_owned(),
            tool_name: "slow_query".to_owned(),
            arguments: serde_json::json!({}),
        };
        let waiter = tokio::spawn(pending.wait_for(operation_wait_budget(&call)));
        tokio::task::yield_now().await;
        tokio::time::advance(TokioDuration::from_mins(5)).await;
        assert!(!waiter.is_finished());
        sender
            .send(Ok(RemoteResponse {
                request_id: id,
                session_id: session,
                exit_code: Some(0),
                summary: "done".into(),
                error_code: None,
                payload_base64: None,
                sha256: None,
                details: None,
            }))
            .unwrap();
        assert_eq!(waiter.await.unwrap().unwrap().response.summary, "done");
    }
}
