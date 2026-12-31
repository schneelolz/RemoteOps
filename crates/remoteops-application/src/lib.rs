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
        atomic::{AtomicBool, AtomicU64, Ordering},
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
const MAX_ABANDONED_PAIR_REQUESTS: usize = 256;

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

type ClosingLateReleaseSender = mpsc::UnboundedSender<(SessionId, Option<String>)>;
type UnackedOrphanReleaseMap = BTreeMap<RequestId, (u64, oneshot::Receiver<ReleaseSessionResult>)>;

/// 自动恢复在途目标：同时绑定原控制码/受管凭据与发起时的本地绑定代次，防止旧恢复失败抹除换绑后的普通或受管连接。
#[derive(Clone, Debug)]
struct AutomaticPairTarget {
    pairing_code: Option<AccessCode>,
    session_id: SessionId,
    resume_token: Option<String>,
    binding_epoch: Option<u64>,
}

/// 同会话在途释放的终态分类：严格区分 Relay 真实确认与旧绑定作废跳过，防止新绑定复用“未发包”的成功。
#[derive(Clone, Debug, PartialEq, Eq)]
enum InFlightReleaseOutcome {
    ConfirmedReleased,
    SkippedStale,
    Failed(String),
}

#[derive(Clone)]
struct InFlightReleaseEntry {
    expected: ExpectedBinding,
    receiver: watch::Receiver<Option<InFlightReleaseOutcome>>,
}

/// 关闭或释放请求发起时快照的本地绑定标识，防止旧释放误伤同一 `session_id` 上随后建立的新绑定（受管或普通）。
#[derive(Clone, Debug, PartialEq, Eq)]
struct ExpectedBinding {
    epoch: Option<u64>,
    managed_token: Option<String>,
    /// 关停阶段已提前提取受管表，仍必须向 Relay 发送释放请求。
    force_send: bool,
}

impl ExpectedBinding {
    fn matches_same_binding(&self, other: &Self) -> bool {
        if self.epoch.is_some() || other.epoch.is_some() {
            return self.epoch == other.epoch && self.managed_token == other.managed_token;
        }
        self.managed_token == other.managed_token
    }
}

/// 持久延迟孤儿记录：同时保存产生该孤儿时的传输代次与当时遮挡它的旧本地绑定代次，
/// 仅当该精确凭据被接受或出现更高新绑定代次时才消除，避免在旧恢复 `AgentOffline` 重试间隔或 `ConnectionUpdated(Online)` 后丢弃新门户孤儿。
#[derive(Clone, Copy, Debug)]
struct DeferredOrphanEntry {
    generation: u64,
    shadowed_epoch: Option<u64>,
    reverify_shadowed: bool,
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
    // 进入关停阶段时立即阻止新配对与自动恢复，同时保持现有传输可用以等待释放回执。
    closing: AtomicBool,
    // 并发调用 shutdown() 时共享同一有界关停任务，防止二次调用提前中断首轮释放。
    shutdown_state: Mutex<Option<watch::Receiver<Option<usize>>>>,
    // 关停期间接收晚到受管配对结果并纳入统一释放截止时间。
    closing_late_releases: std::sync::Mutex<Option<ClosingLateReleaseSender>>,
    // 追踪当前正在等待回执的显式会话释放数量，便于新配对按因果顺序等待其完成。
    active_releases: watch::Sender<usize>,
    // 配对登记入队与显式/延迟孤儿释放发包的互斥边界，消除检查释放计数与发起配对之间的乱序窗口。
    wire_pair_release_gate: Mutex<()>,
    // 同会话在途显式释放结果表（带原绑定身份，随释放完成自动移除，不持续增长），供并发 shutdown 按身份复用。
    in_flight_releases: Mutex<BTreeMap<SessionId, InFlightReleaseEntry>>,
    // 本地会话绑定单调代次（受管与普通绑定均递增，ConnectionRemoved 或释放即清除），避免旧关闭误伤新绑定。
    next_binding_epoch: AtomicU64,
    session_binding_epochs: std::sync::Mutex<BTreeMap<SessionId, u64>>,
    // 持久登记的延迟孤儿待释放目标（(session_id, resume_token) -> DeferredOrphanEntry），
    // 仅当同一凭据已被接受、新代次已接管或旧恢复终态释放后才消除。
    deferred_orphan_releases: std::sync::Mutex<BTreeMap<(SessionId, String), DeferredOrphanEntry>>,
    // 常态孤儿释放在 wire_pair_release_gate 内先登记 release_pending 与本表再同步入队，读循环不等待；
    // 收到 ReleaseSessionResult 或断线时清理，并发关停在共享截止时间内接手未确认项，防止慢 writer 丢包。
    unacked_orphan_releases: std::sync::Mutex<UnackedOrphanReleaseMap>,
    // 正在处理中的 PairResult 计数，消除 pair_pending 移除到 core/managed 提交之间的空窗。
    handling_pair_results: std::sync::atomic::AtomicUsize,
    // pair_pending / abandoned / handling_pair_results 变化时唤醒关停与延迟孤儿检查。
    pair_pending_notify: Arc<tokio::sync::Notify>,
    // 全部释放完成后触发，通知后台 supervisor 与传输任务立即退出，避免泄漏后台任务。
    shutdown: watch::Sender<bool>,
    // 后台 connection_supervisor 退出时置为 true，便于 shutdown 观察实际结束。
    supervisor_done: watch::Sender<bool>,
    core: Mutex<ControllerCore>,
    pending: Arc<PendingRegistry>,
    pair_pending: Mutex<BTreeMap<RequestId, PendingPairRequest>>,
    // 记录已发出但因超时或取消被移除的配对请求及其传输代次，捕获迟到成功回执并主动释放孤儿绑定。
    abandoned_pair_requests: Mutex<BTreeMap<RequestId, u64>>,
    release_pending: Mutex<BTreeMap<RequestId, oneshot::Sender<ReleaseSessionResult>>>,
    approval_pending: Mutex<BTreeMap<RequestId, oneshot::Sender<ApprovalResult>>>,
    controller_modes: Mutex<Vec<ControllerControlModeUpdate>>,
    control_pending: Mutex<BTreeMap<RequestId, oneshot::Sender<ControlStateResult>>>,
    control_states: Mutex<BTreeMap<SessionId, SessionControlState>>,
    known_pairings: Mutex<BTreeMap<AccessCode, SessionId>>,
    // 受管连接不保留已兑换的一次码，凭据仅存在本Controller进程。
    managed_pairings: Mutex<BTreeMap<SessionId, String>>,
    // 自动恢复请求记录发送时的访问码、会话号与受管恢复令牌，防止旧恢复失败误删新绑定。
    automatic_pair_pending: Mutex<BTreeMap<RequestId, AutomaticPairTarget>>,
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
    // 单次配对调用的绝对截止时间；首次发包与后台重放在实际入队前均须校验未超期。
    deadline: Instant,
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

/// `RelayClient::connect` 在握手等待期间被取消或失败时自动终止后台 supervisor。
struct ConnectCancelGuard {
    inner: Arc<ClientInner>,
    armed: bool,
}

impl Drop for ConnectCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.inner.closing.store(true, Ordering::Release);
            self.inner.shutdown.send_replace(true);
        }
    }
}

/// 保证显式会话释放异常退出或被取消时清理 `release_pending` 条目。
struct ReleasePendingGuard {
    inner: Arc<ClientInner>,
    request_id: RequestId,
    armed: bool,
}

impl Drop for ReleasePendingGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Ok(mut pending) = self.inner.release_pending.try_lock() {
            pending.remove(&self.request_id);
        } else {
            let inner = self.inner.clone();
            let request_id = self.request_id;
            tokio::spawn(async move {
                inner.release_pending.lock().await.remove(&request_id);
            });
        }
    }
}

/// 记录在途显式释放数量，供同客户端新配对按顺序等待释放完成。
struct ActiveReleaseGuard {
    inner: Arc<ClientInner>,
}

impl ActiveReleaseGuard {
    fn enter(inner: &Arc<ClientInner>) -> Self {
        inner.active_releases.send_modify(|count| *count += 1);
        Self {
            inner: inner.clone(),
        }
    }
}

impl Drop for ActiveReleaseGuard {
    fn drop(&mut self) {
        self.inner
            .active_releases
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

/// 配对 future 被调用方直接取消（Drop）时转入孤儿追踪、通知等待者并触发延迟孤儿复核。
struct PairPendingGuard {
    inner: Arc<ClientInner>,
    request_id: RequestId,
    armed: bool,
}

impl Drop for PairPendingGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let inner = self.inner.clone();
        let request_id = self.request_id;
        if let (Ok(mut pending), Ok(mut abandoned)) = (
            inner.pair_pending.try_lock(),
            inner.abandoned_pair_requests.try_lock(),
        ) {
            if let Some(entry) = pending.remove(&request_id)
                && let Some(sent_generation) = entry.last_sent_generation
            {
                push_abandoned_locked(&mut abandoned, request_id, sent_generation);
            }
            drop(abandoned);
            drop(pending);
            inner.pair_pending_notify.notify_waiters();
            if !inner
                .deferred_orphan_releases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
            {
                let flush_inner = inner.clone();
                tokio::spawn(async move {
                    flush_deferred_orphan_releases(&flush_inner).await;
                });
            }
        } else {
            tokio::spawn(async move {
                {
                    let mut pending = inner.pair_pending.lock().await;
                    let mut abandoned = inner.abandoned_pair_requests.lock().await;
                    if let Some(entry) = pending.remove(&request_id)
                        && let Some(sent_generation) = entry.last_sent_generation
                    {
                        push_abandoned_locked(&mut abandoned, request_id, sent_generation);
                    }
                }
                inner.pair_pending_notify.notify_waiters();
                flush_deferred_orphan_releases(&inner).await;
            });
        }
    }
}

/// 标记 `WireMessage::PairResult` 正在处理中，消除从 `pair_pending` 移出到提交 `core` 的空窗。
struct HandlingPairResultGuard<'a> {
    inner: &'a ClientInner,
}

impl<'a> HandlingPairResultGuard<'a> {
    fn enter(inner: &'a ClientInner) -> Self {
        inner.handling_pair_results.fetch_add(1, Ordering::SeqCst);
        Self { inner }
    }
}

impl Drop for HandlingPairResultGuard<'_> {
    fn drop(&mut self) {
        self.inner
            .handling_pair_results
            .fetch_sub(1, Ordering::SeqCst);
        self.inner.pair_pending_notify.notify_waiters();
    }
}

/// 保证同会话在途释放登记在返回或被取消时自动移除，避免锁表只增不减并通知共享等待者。
struct InFlightReleaseGuard {
    inner: Arc<ClientInner>,
    session_id: SessionId,
    sender: Option<watch::Sender<Option<InFlightReleaseOutcome>>>,
}

impl InFlightReleaseGuard {
    fn finish(mut self, outcome: InFlightReleaseOutcome) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(Some(outcome));
        }
        let inner = self.inner.clone();
        let session_id = self.session_id;
        if let Ok(mut map) = inner.in_flight_releases.try_lock() {
            map.remove(&session_id);
        } else {
            tokio::spawn(async move {
                inner.in_flight_releases.lock().await.remove(&session_id);
            });
        }
    }
}

impl Drop for InFlightReleaseGuard {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(Some(InFlightReleaseOutcome::Failed(
                "会话释放已取消".to_owned(),
            )));
            let inner = self.inner.clone();
            let session_id = self.session_id;
            if let Ok(mut map) = inner.in_flight_releases.try_lock() {
                map.remove(&session_id);
            } else {
                tokio::spawn(async move {
                    inner.in_flight_releases.lock().await.remove(&session_id);
                });
            }
        }
    }
}

/// 标记后台 `connection_supervisor` 任务实际结束。
struct SupervisorDoneGuard(Arc<ClientInner>);

impl Drop for SupervisorDoneGuard {
    fn drop(&mut self) {
        self.0.supervisor_done.send_replace(true);
    }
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
        let (shutdown, _) = watch::channel(false);
        let (supervisor_done, _) = watch::channel(false);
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
            closing: AtomicBool::new(false),
            shutdown_state: Mutex::new(None),
            closing_late_releases: std::sync::Mutex::new(None),
            active_releases: watch::channel(0).0,
            wire_pair_release_gate: Mutex::new(()),
            in_flight_releases: Mutex::new(BTreeMap::new()),
            next_binding_epoch: AtomicU64::new(0),
            session_binding_epochs: std::sync::Mutex::new(BTreeMap::new()),
            deferred_orphan_releases: std::sync::Mutex::new(BTreeMap::new()),
            unacked_orphan_releases: std::sync::Mutex::new(BTreeMap::new()),
            handling_pair_results: std::sync::atomic::AtomicUsize::new(0),
            pair_pending_notify: Arc::new(tokio::sync::Notify::new()),
            shutdown,
            supervisor_done,
            core: Mutex::new(ControllerCore::default()),
            pending: Arc::new(PendingRegistry::default()),
            pair_pending: Mutex::new(BTreeMap::new()),
            abandoned_pair_requests: Mutex::new(BTreeMap::new()),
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
        // 若 connect() 在握手等待期间被调用方取消或失败，Drop 立即通知后台 supervisor 停止，避免孤儿心跳。
        let mut cancel_guard = ConnectCancelGuard {
            inner: inner.clone(),
            armed: true,
        };
        tokio::spawn(connection_supervisor(inner.clone(), initial_sender));
        initial_receiver
            .await
            .map_err(|_| ApplicationError::Transport("Controller 连接任务意外退出".to_owned()))??;
        cancel_guard.armed = false;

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

    /// 优雅关闭客户端：阻断新配对与自动恢复，在有界总超时内并发释放全部受管门户会话并等待回执，
    /// 并将关停竞态中迟到的受管配对成功也纳入同一截止时间释放，最后终止后台传输与重连任务并等待 supervisor 收尾。
    /// 多次或并发调用共享单次后台关停任务；即使调用方 future 被取消，关停任务仍会在后台完成释放与收尾。
    pub async fn shutdown(&self, release_timeout: TokioDuration) -> usize {
        let mut state_rx = {
            let mut state = self.inner.shutdown_state.lock().await;
            if let Some(existing_rx) = state.as_ref() {
                existing_rx.clone()
            } else {
                let (result_tx, result_rx) = watch::channel(None);
                *state = Some(result_rx.clone());
                let inner = self.inner.clone();
                tokio::spawn(async move {
                    let released = execute_client_shutdown(inner, release_timeout).await;
                    let _ = result_tx.send(Some(released));
                });
                result_rx
            }
        };
        if let Some(count) = *state_rx.borrow() {
            return count;
        }
        while state_rx.changed().await.is_ok() {
            if let Some(count) = *state_rx.borrow() {
                return count;
            }
        }
        0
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
    #[allow(clippy::too_many_lines)]
    pub async fn pair_for_agent(
        &self,
        pairing_code: impl Into<remoteops_domain::AccessCode>,
        expected_agent_id: Option<remoteops_domain::AgentInstanceId>,
    ) -> Result<ConnectionDescriptor, ApplicationError> {
        if self.inner.closing.load(Ordering::Acquire) || *self.inner.shutdown.borrow() {
            return Err(ApplicationError::Transport(
                "Controller 客户端正在关闭".to_owned(),
            ));
        }
        let pairing_code = pairing_code.into();
        let deadline = Instant::now() + TokioDuration::from_secs(20);
        // 循环等待在途显式释放归零，并在同一 deadline 约束下获取 wire_pair_release_gate，
        // 实际入队前再次核对截止时钟，超时直接返回 Timeout 绝不继续发包。
        let mut release_rx = self.inner.active_releases.subscribe();
        let (request_id, mut pair_guard, receiver) = loop {
            if Instant::now() >= deadline {
                return Err(ApplicationError::Timeout);
            }
            if *release_rx.borrow() > 0 {
                timeout_at(deadline, release_rx.wait_for(|&count| count == 0))
                    .await
                    .map_err(|_| ApplicationError::Timeout)?
                    .map_err(|_| {
                        ApplicationError::Transport("Controller 客户端正在关闭".to_owned())
                    })?;
            }
            let _gate = timeout_at(deadline, self.inner.wire_pair_release_gate.lock())
                .await
                .map_err(|_| ApplicationError::Timeout)?;
            if *release_rx.borrow() > 0 {
                continue;
            }
            if Instant::now() >= deadline {
                return Err(ApplicationError::Timeout);
            }
            if self.inner.closing.load(Ordering::Acquire) || *self.inner.shutdown.borrow() {
                return Err(ApplicationError::Transport(
                    "Controller 客户端正在关闭".to_owned(),
                ));
            }
            let request_id = RequestId::new();
            let (sender, receiver) = oneshot::channel();
            timeout_at(deadline, self.inner.pair_pending.lock())
                .await
                .map_err(|_| ApplicationError::Timeout)?
                .insert(
                    request_id,
                    PendingPairRequest {
                        expected_agent_id,
                        pairing_code: pairing_code.clone(),
                        excluded_sessions: BTreeSet::new(),
                        deadline,
                        last_sent_generation: None,
                        sender,
                    },
                );
            let pair_guard = PairPendingGuard {
                inner: self.inner.clone(),
                request_id,
                armed: true,
            };
            // 未收到结果的兑换请求跨传输保留；在同一互斥门与同一 deadline 内入队发送，超期绝不再发包。
            if Instant::now() < deadline {
                let transport = timeout_at(deadline, self.inner.transport.lock())
                    .await
                    .ok()
                    .and_then(|guard| guard.clone());
                if let Some(transport) = transport
                    && Instant::now() < deadline
                {
                    let _ = send_pending_pairings_locked(
                        &self.inner,
                        &transport.sender,
                        transport.generation,
                        Some(deadline),
                    )
                    .await;
                }
            }
            break (request_id, pair_guard, receiver);
        };
        let result = match timeout_at(deadline, receiver).await {
            Ok(Ok(result)) => {
                pair_guard.armed = false;
                self.inner.pair_pending_notify.notify_waiters();
                result
            }
            Ok(Err(_)) => {
                // 保持 pair_guard.armed = true，由 Drop 立即交接清理与孤儿冲刷，避免尾部无界等待内部锁。
                return Err(ApplicationError::Transport(
                    "Relay 配对响应通道已关闭".to_owned(),
                ));
            }
            Err(_) => {
                // 保持 pair_guard.armed = true，由 Drop 立即尝试或异步转入孤儿追踪，确保到达截止时间立刻返回 Timeout。
                return Err(ApplicationError::Timeout);
            }
        };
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
    #[allow(clippy::too_many_lines)]
    pub async fn close_connection(
        &self,
        target: &str,
    ) -> Result<OperationResult, ApplicationError> {
        // 在同一锁序临界区（managed_pairings -> core -> session_binding_epochs）原子捕获目标会话、
        // 受管令牌与绑定代次，绝不拼出“旧令牌 + 新代次”。
        let (session_id, expected_binding) = {
            let managed = self.inner.managed_pairings.lock().await;
            let core = self.inner.core.lock().await;
            let session_id = core.resolve_target(target)?;
            let managed_token = managed.get(&session_id).cloned();
            let epoch = self
                .inner
                .session_binding_epochs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&session_id)
                .copied();
            (
                session_id,
                ExpectedBinding {
                    epoch,
                    managed_token,
                    force_send: false,
                },
            )
        };
        let close_deadline = Instant::now() + TokioDuration::from_secs(20);
        // 首包 CloseConnection 同样先等待先发在途配对结算，再在 wire_pair_release_gate 内复核绑定代次后入队，
        // 防止旧关闭首包在换绑后转发给新绑定并关闭其终端/串口/资源。
        let Some(pending) = self
            .start_close_connection_for_binding(session_id, &expected_binding, close_deadline)
            .await?
        else {
            return Ok(OperationResult {
                response: RemoteResponse {
                    request_id: RequestId::new(),
                    session_id,
                    exit_code: Some(0),
                    summary: "原会话绑定已结束或换绑，已跳过关闭".to_owned(),
                    error_code: None,
                    payload_base64: None,
                    sha256: None,
                    details: None,
                },
            });
        };
        let request_id = pending.request_id;
        match pending.wait().await {
            Ok(result) => {
                release_session_until_deadline_with_token(
                    &self.inner,
                    session_id,
                    Instant::now() + TokioDuration::from_secs(20),
                    expected_binding,
                )
                .await?;
                Ok(result)
            }
            // Relay 已通过 ConnectionRemoved 或其他并发释放移除原会话时，绝不再补发第二条释放请求，
            // 防止误伤同一会话上随后建立的新绑定。
            Err(ApplicationError::Remote { code, .. })
                if code == "connection_removed" || code == "connection_closed" =>
            {
                cleanup_session_local_state_if_unreplaced(
                    &self.inner,
                    session_id,
                    &expected_binding,
                )
                .await;
                Ok(OperationResult {
                    response: RemoteResponse {
                        request_id,
                        session_id,
                        exit_code: Some(0),
                        summary: "会话已由 Relay 移除或关闭".to_owned(),
                        error_code: None,
                        payload_base64: None,
                        sha256: None,
                        details: None,
                    },
                })
            }
            Err(
                error @ (ApplicationError::Remote { .. }
                | ApplicationError::OperationTimedOut { .. }
                | ApplicationError::Timeout),
            ) => match release_session_until_deadline_with_token(
                &self.inner,
                session_id,
                Instant::now() + TokioDuration::from_secs(20),
                expected_binding,
            )
            .await
            {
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

    /// 受 `wire_pair_release_gate` 与绑定代次保护的 `CloseConnection` 首包入队：
    /// 先放锁等待同传输先发配对结算，再在门内复核本地绑定未被移除或换绑，确认有效后才审计并入队发送。
    async fn start_close_connection_for_binding(
        &self,
        session_id: SessionId,
        expected: &ExpectedBinding,
        deadline: Instant,
    ) -> Result<Option<PendingOperation>, ApplicationError> {
        loop {
            if Instant::now() >= deadline {
                return Err(ApplicationError::Timeout);
            }
            let notified = self.inner.pair_pending_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if has_live_sent_manual_pairs_on_current_transport(&self.inner).await {
                timeout_at(deadline, &mut notified)
                    .await
                    .map_err(|_| ApplicationError::Timeout)?;
                continue;
            }
            let _gate = timeout_at(deadline, self.inner.wire_pair_release_gate.lock())
                .await
                .map_err(|_| ApplicationError::Timeout)?;
            if Instant::now() >= deadline {
                return Err(ApplicationError::Timeout);
            }
            if has_live_sent_manual_pairs_on_current_transport(&self.inner).await {
                continue;
            }
            let request = {
                let managed = timeout_at(deadline, self.inner.managed_pairings.lock())
                    .await
                    .map_err(|_| ApplicationError::Timeout)?;
                let mut core = timeout_at(deadline, self.inner.core.lock())
                    .await
                    .map_err(|_| ApplicationError::Timeout)?;
                let current_epoch = self
                    .inner
                    .session_binding_epochs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(&session_id)
                    .copied();
                if binding_was_replaced_or_removed(
                    expected,
                    current_epoch,
                    managed.get(&session_id),
                    core.get_connection(session_id).is_some(),
                ) {
                    return Ok(None);
                }
                core.prepare_request(
                    session_id,
                    EventSource::Human,
                    RemoteOperation::CloseConnection,
                    None,
                )?
            };
            if Instant::now() >= deadline {
                return Err(ApplicationError::Timeout);
            }
            let pending = self.queue_request(request, None, None).await?;
            return Ok(Some(pending));
        }
    }

    /// 仅解除发起方的临时配对，保留其他角色的终端和串口。
    pub async fn release_binding(&self, session_id: SessionId) -> Result<(), ApplicationError> {
        // 将“受管禁释检查 + 绑定代次快照”合并在单次锁范围内，防止两次取锁之间发生换绑。
        let expected_binding = {
            let managed = self.inner.managed_pairings.lock().await;
            if managed.contains_key(&session_id) {
                return Err(ApplicationError::Transport(
                    "此受管授权需要通过管理端结束".into(),
                ));
            }
            let epoch = self
                .inner
                .session_binding_epochs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&session_id)
                .copied();
            ExpectedBinding {
                epoch,
                managed_token: None,
                force_send: false,
            }
        };
        release_session_until_deadline_with_token(
            &self.inner,
            session_id,
            Instant::now() + TokioDuration::from_secs(20),
            expected_binding,
        )
        .await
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

#[cfg(test)]
async fn snapshot_expected_binding(inner: &ClientInner, session_id: SessionId) -> ExpectedBinding {
    let managed = inner.managed_pairings.lock().await;
    let managed_token = managed.get(&session_id).cloned();
    let epoch = inner
        .session_binding_epochs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&session_id)
        .copied();
    ExpectedBinding {
        epoch,
        managed_token,
        force_send: false,
    }
}

fn binding_was_replaced_or_removed(
    expected: &ExpectedBinding,
    current_epoch: Option<u64>,
    current_managed: Option<&String>,
    core_has_connection: bool,
) -> bool {
    if expected.force_send {
        return false;
    }
    if expected.epoch.is_some() {
        return current_epoch != expected.epoch;
    }
    current_epoch.is_some()
        || !core_has_connection
        || (current_managed.is_some() && current_managed != expected.managed_token.as_ref())
}

async fn has_in_flight_wire_pairs_on_current_transport(inner: &ClientInner) -> bool {
    let Some(current_gen) = inner
        .transport
        .lock()
        .await
        .as_ref()
        .map(|transport| transport.generation)
    else {
        return false;
    };
    // 严格按与写端（handling += 1 -> pair_pending.remove -> commit -> handling -= 1）相反的顺序读取：
    // 先查 pair_pending / abandoned，最后再以 SeqCst 复查 handling_pair_results，数学上彻底消除“先读 0 再移表”的空窗。
    {
        let pending = inner.pair_pending.lock().await;
        if pending
            .values()
            .any(|entry| entry.last_sent_generation == Some(current_gen))
        {
            return true;
        }
        let abandoned = inner.abandoned_pair_requests.lock().await;
        if abandoned
            .values()
            .any(|&generation| generation == current_gen)
        {
            return true;
        }
    }
    inner.handling_pair_results.load(Ordering::SeqCst) > 0
}

async fn has_live_sent_manual_pairs_on_current_transport(inner: &ClientInner) -> bool {
    let Some(current_gen) = inner
        .transport
        .lock()
        .await
        .as_ref()
        .map(|transport| transport.generation)
    else {
        return false;
    };
    {
        let pending = inner.pair_pending.lock().await;
        if pending.values().any(|entry| {
            !entry.sender.is_closed() && entry.last_sent_generation == Some(current_gen)
        }) {
            return true;
        }
    }
    inner.handling_pair_results.load(Ordering::SeqCst) > 0
}

/// 执行单次共享的客户端优雅关停：在 `wire_pair_release_gate` 互斥保护下置位 closing 并开启迟到释放通道，
/// 提取全部受管会话与延迟孤儿并发释放，同时在共享总截止时间内等待当前传输上已发出但尚未返回结果的配对与迟到受管结果结算并等待真实回执，
/// 最后通知后台传输退出并等待 supervisor 结束。
#[allow(clippy::too_many_lines)]
async fn execute_client_shutdown(inner: Arc<ClientInner>, release_timeout: TokioDuration) -> usize {
    let (late_tx, mut late_rx) = mpsc::unbounded_channel::<(SessionId, Option<String>)>();
    let (current_gen, managed_entries, unacked_orphans) = {
        // 与新配对/重放/孤儿冲刷共享 wire_pair_release_gate：
        // 先安装迟到通道再发布 closing=true，确保任何观测到 closing=true 的孤儿都能准确移交关停并等待回执。
        let _gate = inner.wire_pair_release_gate.lock().await;
        {
            *inner
                .closing_late_releases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(late_tx);
        }
        inner.closing.store(true, Ordering::Release);
        let current_gen = inner
            .transport
            .lock()
            .await
            .as_ref()
            .map(|transport| transport.generation);
        let mut managed = inner.managed_pairings.lock().await;
        let mut auto = inner.automatic_pair_pending.lock().await;
        let epochs = inner
            .session_binding_epochs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut entries: Vec<(SessionId, Option<u64>, Option<String>)> =
            std::mem::take(&mut *managed)
                .into_iter()
                .map(|(sid, token)| (sid, epochs.get(&sid).copied(), Some(token)))
                .collect();
        drop(epochs);
        if !entries.is_empty() {
            auto.retain(|_, target| !entries.iter().any(|(sid, _, _)| *sid == target.session_id));
        }
        // 把尚未发包的延迟孤儿也一并纳入关停释放。
        let deferred = std::mem::take(
            &mut *inner
                .deferred_orphan_releases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for ((sid, token), entry) in deferred {
            if Some(entry.generation) == current_gen
                && !entries.iter().any(|(target, _, _)| *target == sid)
            {
                entries.push((sid, None, Some(token)));
            }
        }
        // 接手关停前常态孤儿冲刷已登记并入队、但尚未收到回执的释放请求，确保在共享截止时间内等真实回执再停 writer。
        let unacked: Vec<(RequestId, oneshot::Receiver<ReleaseSessionResult>)> = std::mem::take(
            &mut *inner
                .unacked_orphan_releases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_iter()
        .filter_map(|(request_id, (generation, rx))| {
            (Some(generation) == current_gen).then_some((request_id, rx))
        })
        .collect();
        (current_gen, entries, unacked)
    };
    let mut released_count = 0;
    let connected = *inner.connected.borrow();
    if connected && !release_timeout.is_zero() {
        let deadline = Instant::now() + release_timeout;
        let mut tasks = tokio::task::JoinSet::new();
        let spawn_shutdown_release = |tasks: &mut tokio::task::JoinSet<bool>,
                                      session_id: SessionId,
                                      epoch: Option<u64>,
                                      token: Option<String>| {
            let task_inner = inner.clone();
            tasks.spawn(async move {
                release_session_until_deadline_with_token(
                    &task_inner,
                    session_id,
                    deadline,
                    ExpectedBinding {
                        epoch,
                        managed_token: token,
                        force_send: true,
                    },
                )
                .await
                .is_ok()
            });
        };
        for (session_id, epoch, token) in managed_entries {
            spawn_shutdown_release(&mut tasks, session_id, epoch, token);
        }
        for (request_id, rx) in unacked_orphans {
            let task_inner = inner.clone();
            tasks.spawn(async move {
                let mut pending_guard = ReleasePendingGuard {
                    inner: task_inner,
                    request_id,
                    armed: true,
                };
                match timeout_at(deadline, rx).await {
                    Ok(Ok(result)) => {
                        pending_guard.armed = false;
                        result.released && result.error.is_none()
                    }
                    Ok(Err(_)) | Err(_) => false,
                }
            });
        }
        loop {
            while let Ok((late_sid, late_token)) = late_rx.try_recv() {
                spawn_shutdown_release(&mut tasks, late_sid, None, late_token);
            }
            // 同步吸纳刚由读循环写入 deferred_orphan_releases 的取消孤儿，确保不走裸发而等待真实回执。
            {
                let deferred = std::mem::take(
                    &mut *inner
                        .deferred_orphan_releases
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                for ((sid, token), entry) in deferred {
                    if Some(entry.generation) == current_gen {
                        spawn_shutdown_release(&mut tasks, sid, None, Some(token));
                    }
                }
            }
            if Instant::now() >= deadline {
                break;
            }
            if tasks.is_empty() {
                let notified = inner.pair_pending_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !has_in_flight_wire_pairs_on_current_transport(&inner).await {
                    let mut spawned_any = false;
                    while let Ok((late_sid, late_token)) = late_rx.try_recv() {
                        spawn_shutdown_release(&mut tasks, late_sid, None, late_token);
                        spawned_any = true;
                    }
                    let deferred = std::mem::take(
                        &mut *inner
                            .deferred_orphan_releases
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
                    for ((sid, token), entry) in deferred {
                        if Some(entry.generation) == current_gen {
                            spawn_shutdown_release(&mut tasks, sid, None, Some(token));
                            spawned_any = true;
                        }
                    }
                    if spawned_any {
                        continue;
                    }
                    break;
                }
                tokio::select! {
                    biased;
                    Some((late_sid, late_token)) = late_rx.recv() => {
                        spawn_shutdown_release(&mut tasks, late_sid, None, late_token);
                    }
                    () = &mut notified => {}
                    () = tokio::time::sleep_until(deadline) => {
                        break;
                    }
                }
                continue;
            }
            tokio::select! {
                biased;
                Some(joined) = tasks.join_next() => {
                    if matches!(joined, Ok(true)) {
                        released_count += 1;
                    }
                }
                Some((late_sid, late_token)) = late_rx.recv() => {
                    spawn_shutdown_release(&mut tasks, late_sid, None, late_token);
                }
                () = tokio::time::sleep_until(deadline) => {
                    break;
                }
            }
        }
        // 在 wire_pair_release_gate 内封闭迟到通道后再排空一次边界消息与延迟孤儿，并在剩余 deadline 内汇合。
        {
            let _gate = timeout_at(deadline, inner.wire_pair_release_gate.lock()).await;
            *inner
                .closing_late_releases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        if Instant::now() < deadline {
            while let Ok((late_sid, late_token)) = late_rx.try_recv() {
                spawn_shutdown_release(&mut tasks, late_sid, None, late_token);
            }
            let deferred = std::mem::take(
                &mut *inner
                    .deferred_orphan_releases
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            for ((sid, token), entry) in deferred {
                if Some(entry.generation) == current_gen {
                    spawn_shutdown_release(&mut tasks, sid, None, Some(token));
                }
            }
        }
        while !tasks.is_empty() {
            match timeout_at(deadline, tasks.join_next()).await {
                Ok(Some(joined)) => {
                    if matches!(joined, Ok(true)) {
                        released_count += 1;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                    break;
                }
            }
        }
    } else {
        *inner
            .closing_late_releases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        if !unacked_orphans.is_empty() {
            let mut release_pending = inner.release_pending.lock().await;
            for (request_id, _) in unacked_orphans {
                release_pending.remove(&request_id);
            }
        }
    }
    inner.shutdown.send_replace(true);
    let mut done_rx = inner.supervisor_done.subscribe();
    let _ = timeout(
        TokioDuration::from_millis(500),
        wait_for_shutdown(&mut done_rx),
    )
    .await;
    released_count
}

/// 按统一锁序原子比对并清理本地会话状态；若 `session_id` 已换绑新连接（受管或普通）则完整保留新状态。
async fn cleanup_session_local_state_if_unreplaced(
    inner: &ClientInner,
    session_id: SessionId,
    expected: &ExpectedBinding,
) {
    let current_generation = inner
        .transport
        .lock()
        .await
        .as_ref()
        .map(|transport| transport.generation);
    let should_fail_pending = {
        let mut known = inner.known_pairings.lock().await;
        let mut managed = inner.managed_pairings.lock().await;
        let mut auto = inner.automatic_pair_pending.lock().await;
        let mut abandoned = inner.abandoned_pair_requests.lock().await;
        let mut core = inner.core.lock().await;
        let mut control_states = inner.control_states.lock().await;
        let mut epochs = inner
            .session_binding_epochs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_epoch = epochs.get(&session_id).copied();
        let current_managed = managed.get(&session_id);
        let core_has = core.get_connection(session_id).is_some();
        let replaced = if expected.force_send {
            false
        } else if expected.epoch.is_some() {
            current_epoch != expected.epoch
        } else {
            current_epoch.is_some()
                || (current_managed.is_some() && current_managed != expected.managed_token.as_ref())
        };
        if replaced
            || (!expected.force_send
                && expected.epoch.is_none()
                && !core_has
                && current_managed.is_none())
        {
            false
        } else {
            known.retain(|_, paired| *paired != session_id);
            managed.remove(&session_id);
            auto.retain(|req_id, target| {
                if target.session_id == session_id {
                    if target.pairing_code.is_none()
                        && let Some(generation) = current_generation
                    {
                        push_abandoned_locked(&mut abandoned, *req_id, generation);
                    }
                    return false;
                }
                true
            });
            let _ = core.remove_connection(session_id);
            control_states.remove(&session_id);
            epochs.remove(&session_id);
            true
        }
    };
    if should_fail_pending {
        fail_session_pending(
            inner,
            session_id,
            "connection_closed",
            "会话已关闭，未完成操作不再等待远端结果",
        );
    }
}

#[allow(clippy::too_many_lines)]
async fn release_session_until_deadline_with_token(
    inner: &Arc<ClientInner>,
    session_id: SessionId,
    deadline: Instant,
    expected: ExpectedBinding,
) -> Result<(), ApplicationError> {
    // 按绑定身份复用同会话在途释放结果，并严格区分“Relay 真实确认”与“旧代次作废跳过”；
    // 若在途旧释放未发包即作废（或属于不同绑定），新调用方在原 deadline 内复核并亲自发包。
    let in_flight_guard = loop {
        if Instant::now() >= deadline {
            return Err(ApplicationError::Timeout);
        }
        let existing_entry = {
            let mut in_flight = timeout_at(deadline, inner.in_flight_releases.lock())
                .await
                .map_err(|_| ApplicationError::Timeout)?;
            if let Some(entry) = in_flight.get(&session_id) {
                Some(entry.clone())
            } else {
                let (tx, rx) = watch::channel(None);
                in_flight.insert(
                    session_id,
                    InFlightReleaseEntry {
                        expected: expected.clone(),
                        receiver: rx,
                    },
                );
                break InFlightReleaseGuard {
                    inner: inner.clone(),
                    session_id,
                    sender: Some(tx),
                };
            }
        };
        if let Some(mut entry) = existing_entry {
            let waited = timeout_at(deadline, entry.receiver.wait_for(Option::is_some))
                .await
                .map_err(|_| ApplicationError::Timeout)?;
            if let Ok(guard) = waited {
                // 先区分绑定身份：异代绑定的三类结果（ConfirmedReleased / SkippedStale / Failed）
                // 一律不复用也不透传，让新绑定在原 deadline 内重新核验并自行发包。
                let same_binding = entry.expected.matches_same_binding(&expected);
                match guard.as_ref() {
                    Some(InFlightReleaseOutcome::ConfirmedReleased) if same_binding => {
                        return Ok(());
                    }
                    Some(InFlightReleaseOutcome::Failed(message))
                        if same_binding && !(expected.force_send && Instant::now() < deadline) =>
                    {
                        return Err(ApplicationError::Transport(message.clone()));
                    }
                    _ => {}
                }
            }
        }
    };
    let result = release_session_once_until_deadline(inner, session_id, deadline, expected).await;
    let outcome = match &result {
        Ok(true) => InFlightReleaseOutcome::ConfirmedReleased,
        Ok(false) => InFlightReleaseOutcome::SkippedStale,
        Err(error) => InFlightReleaseOutcome::Failed(error.to_string()),
    };
    in_flight_guard.finish(outcome);
    result.map(|_| ())
}

/// 返回 `Ok(true)` 表示 Relay 已返回真实释放确认；返回 `Ok(false)` 表示绑定代次已过期/换绑而安全跳过发包。
#[allow(clippy::too_many_lines)]
async fn release_session_once_until_deadline(
    inner: &Arc<ClientInner>,
    session_id: SessionId,
    deadline: Instant,
    expected: ExpectedBinding,
) -> Result<bool, ApplicationError> {
    if Instant::now() >= deadline {
        return Err(ApplicationError::Timeout);
    }
    let request_id = RequestId::new();
    let (sender, receiver) = oneshot::channel();
    let mut pending_guard = ReleasePendingGuard {
        inner: inner.clone(),
        request_id,
        armed: false,
    };
    let _active_guard = loop {
        if Instant::now() >= deadline {
            return Err(ApplicationError::Timeout);
        }
        // 非关停的显式释放发包前，若当前传输已有先发出的手工配对在途，先放锁等其结算再复核绑定代次，
        // 避免“B 已发未回时旧 A 释放排到 B 之后误解绑 B”。
        if !expected.force_send {
            let notified = inner.pair_pending_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if has_live_sent_manual_pairs_on_current_transport(inner).await {
                timeout_at(deadline, &mut notified)
                    .await
                    .map_err(|_| ApplicationError::Timeout)?;
                continue;
            }
        }
        // 在 wire_pair_release_gate 内原子复查在途配对、绑定代次并入队发送，全程受同一 deadline 约束。
        let _gate = timeout_at(deadline, inner.wire_pair_release_gate.lock())
            .await
            .map_err(|_| ApplicationError::Timeout)?;
        if Instant::now() >= deadline {
            return Err(ApplicationError::Timeout);
        }
        if !expected.force_send && has_live_sent_manual_pairs_on_current_transport(inner).await {
            continue;
        }
        {
            let managed = timeout_at(deadline, inner.managed_pairings.lock())
                .await
                .map_err(|_| ApplicationError::Timeout)?;
            let core = timeout_at(deadline, inner.core.lock())
                .await
                .map_err(|_| ApplicationError::Timeout)?;
            let current_epoch = inner
                .session_binding_epochs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&session_id)
                .copied();
            if binding_was_replaced_or_removed(
                &expected,
                current_epoch,
                managed.get(&session_id),
                core.get_connection(session_id).is_some(),
            ) {
                return Ok(false);
            }
        }
        if Instant::now() >= deadline {
            return Err(ApplicationError::Timeout);
        }
        let active_guard = ActiveReleaseGuard::enter(inner);
        timeout_at(deadline, inner.release_pending.lock())
            .await
            .map_err(|_| ApplicationError::Timeout)?
            .insert(request_id, sender);
        pending_guard.armed = true;
        let transport = timeout_at(deadline, inner.transport.lock())
            .await
            .map_err(|_| ApplicationError::Timeout)?
            .clone();
        if Instant::now() >= deadline {
            inner.release_pending.lock().await.remove(&request_id);
            pending_guard.armed = false;
            return Err(ApplicationError::Timeout);
        }
        let send_result = match transport {
            Some(transport) => transport
                .sender
                .send(WireMessage::ReleaseSessionRequest(ReleaseSessionRequest {
                    request_id,
                    session_id,
                }))
                .map_err(|_| ApplicationError::Transport("Relay 发送通道已关闭".to_owned())),
            None => Err(ApplicationError::Transport("尚未连接 Relay".to_owned())),
        };
        if let Err(error) = send_result {
            inner.release_pending.lock().await.remove(&request_id);
            pending_guard.armed = false;
            return Err(error);
        }
        break active_guard;
    };
    let release = match timeout_at(deadline, receiver).await {
        Ok(Ok(result)) => {
            pending_guard.armed = false;
            result
        }
        Ok(Err(_)) => {
            inner.release_pending.lock().await.remove(&request_id);
            pending_guard.armed = false;
            return Err(ApplicationError::Transport(
                "Relay 会话释放响应通道已关闭".to_owned(),
            ));
        }
        Err(_) => {
            inner.release_pending.lock().await.remove(&request_id);
            pending_guard.armed = false;
            return Err(ApplicationError::Timeout);
        }
    };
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
    cleanup_session_local_state_if_unreplaced(inner, session_id, &expected).await;
    Ok(true)
}

fn push_deferred_orphan(
    inner: &ClientInner,
    session_id: SessionId,
    resume_token: String,
    generation: u64,
    shadowed_epoch: Option<u64>,
) {
    let mut deferred = inner
        .deferred_orphan_releases
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if deferred.len() >= MAX_ABANDONED_PAIR_REQUESTS {
        deferred.pop_first();
    }
    deferred.insert(
        (session_id, resume_token),
        DeferredOrphanEntry {
            generation,
            shadowed_epoch,
            reverify_shadowed: true,
        },
    );
}

/// 当所有在途手工配对与 `PairResult` 提交全部收敛后，在 `wire_pair_release_gate` 互斥保护下
/// 统一复核持久登记的延迟孤儿：
/// - 若已进入 `closing`，绝不裸发无回执释放，一律移交 `closing_late_releases` 由关停任务等真实回执；
/// - 若仍被登记时的同一旧绑定代次遮挡（含 `AgentOffline` 重试间隔无 `auto_pending` 的窗口），保留直至旧绑定终态清理后释放；
/// - 常态发包也在门内先登记 `release_pending` 与 `unacked_orphan_releases` 再零 `.await` 同步投递，
///   读循环不等待，且并发关停可立即接手未确认项等待真实回执。
#[allow(clippy::too_many_lines)]
async fn flush_deferred_orphan_releases(inner: &ClientInner) {
    if inner
        .deferred_orphan_releases
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_empty()
    {
        return;
    }
    let _gate = inner.wire_pair_release_gate.lock().await;
    // 先取稳定发送句柄再判定与出队，确保出队到发送之间零 .await、取消绝对不丢孤儿。
    let Some(transport) = inner.transport.lock().await.clone() else {
        return;
    };
    let current_generation = transport.generation;
    // 关停阶段统一把所有待释放孤儿移交关停任务等待真实回执；仅在无活跃关停任务（如单测直接置 closing）时退回直发。
    if inner.closing.load(Ordering::Acquire) {
        let entries = std::mem::take(
            &mut *inner
                .deferred_orphan_releases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let fallback_sessions: Vec<SessionId> = {
            let late_guard = inner
                .closing_late_releases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut fallbacks = BTreeSet::new();
            for ((session_id, token), entry) in entries {
                if entry.generation != current_generation {
                    continue;
                }
                let handed = late_guard
                    .as_ref()
                    .is_some_and(|tx| tx.send((session_id, Some(token))).is_ok());
                if !handed {
                    fallbacks.insert(session_id);
                }
            }
            fallbacks.into_iter().collect()
        };
        for session_id in fallback_sessions {
            let _ =
                transport
                    .sender
                    .send(WireMessage::ReleaseSessionRequest(ReleaseSessionRequest {
                        request_id: RequestId::new(),
                        session_id,
                    }));
        }
        return;
    }
    // 按反序先查 pair_pending，最后用 SeqCst 复查 handling_pair_results，消除移出到提交的快照窗口。
    {
        let pending = inner.pair_pending.lock().await;
        if pending.values().any(|entry| !entry.sender.is_closed()) {
            return;
        }
    }
    if inner.handling_pair_results.load(Ordering::SeqCst) > 0 {
        return;
    }
    {
        let known = inner.known_pairings.lock().await;
        let managed = inner.managed_pairings.lock().await;
        let auto_pending = inner.automatic_pair_pending.lock().await;
        let core = inner.core.lock().await;
        let mut release_pending = inner.release_pending.lock().await;
        let epochs = inner
            .session_binding_epochs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut deferred = inner
            .deferred_orphan_releases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut unacked = inner
            .unacked_orphan_releases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = std::mem::take(&mut *deferred);
        let mut release_sessions = BTreeSet::new();
        for ((session_id, orphan_token), entry) in entries {
            if entry.generation != current_generation {
                continue;
            }
            // 仅当这一精确受管凭据已被本地接受时，才直接消除孤儿记录。
            if managed.get(&session_id) == Some(&orphan_token) {
                continue;
            }
            let current_epoch = epochs.get(&session_id).copied();
            let core_conn = core.get_connection(session_id);
            let has_auto = auto_pending
                .values()
                .any(|target| target.session_id == session_id);
            let unheld = core_conn.is_none()
                && !managed.contains_key(&session_id)
                && !known.values().any(|&paired| paired == session_id)
                && !has_auto;
            if unheld {
                release_sessions.insert(session_id);
                continue;
            }
            // 若新代次已明确接管该会话，安全消除旧孤儿记录避免误伤新绑定。
            if core_conn.is_some()
                && current_epoch.is_some()
                && current_epoch != entry.shadowed_epoch
            {
                continue;
            }
            // 仍被登记时的同一旧绑定遮挡（包括 AgentOffline 重试间隔 auto_pending 为空）或旧自动恢复仍在途：
            // 持续保留候选，待旧绑定终态清理后立刻释放。
            deferred.insert((session_id, orphan_token), entry);
        }
        // 此处零 .await：在同一门与状态临界区内按 request_id 登记回执表并同步投递，
        // 读循环不等待，且并发关停可立即接手未确认释放请求等待真实回执。
        for session_id in release_sessions {
            let request_id = RequestId::new();
            let (tx, rx) = oneshot::channel();
            if unacked.len() >= MAX_ABANDONED_PAIR_REQUESTS
                && let Some((evicted_id, _)) = unacked.pop_first()
            {
                release_pending.remove(&evicted_id);
            }
            release_pending.insert(request_id, tx);
            unacked.insert(request_id, (current_generation, rx));
            if transport
                .sender
                .send(WireMessage::ReleaseSessionRequest(ReleaseSessionRequest {
                    request_id,
                    session_id,
                }))
                .is_err()
            {
                release_pending.remove(&request_id);
                unacked.remove(&request_id);
            }
        }
    }
}

fn push_abandoned_locked(
    abandoned: &mut BTreeMap<RequestId, u64>,
    request_id: RequestId,
    generation: u64,
) {
    if abandoned.len() >= MAX_ABANDONED_PAIR_REQUESTS {
        abandoned.pop_first();
    }
    abandoned.insert(request_id, generation);
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

async fn connection_supervisor(
    inner: Arc<ClientInner>,
    initial_sender: oneshot::Sender<Result<(), ApplicationError>>,
) {
    let _done_guard = SupervisorDoneGuard(inner.clone());
    let mut initial_sender = Some(initial_sender);
    let mut shutdown_rx = inner.shutdown.subscribe();
    loop {
        if *shutdown_rx.borrow() {
            if let Some(sender) = initial_sender.take() {
                let _ = sender.send(Err(ApplicationError::Transport(
                    "Controller 客户端已关闭".to_owned(),
                )));
            }
            return;
        }
        let connection = tokio::select! {
            biased;
            () = wait_for_shutdown(&mut shutdown_rx) => return,
            result = open_controller_connection(&inner) => result,
        };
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
                let delay = inner
                    .config
                    .reconnect_delay
                    .max(TokioDuration::from_millis(250));
                tokio::select! {
                    biased;
                    () = wait_for_shutdown(&mut shutdown_rx) => return,
                    () = sleep(delay) => {}
                }
                continue;
            }
        };

        let result = run_transport(inner.clone(), stream, initial_sender.take()).await;
        set_transport_disconnected(&inner, result.err()).await;
        if *shutdown_rx.borrow() {
            return;
        }
        let delay = inner
            .config
            .reconnect_delay
            .max(TokioDuration::from_millis(250));
        tokio::select! {
            biased;
            () = wait_for_shutdown(&mut shutdown_rx) => return,
            () = sleep(delay) => {}
        }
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
    if let Some(sender) = initial_sender
        && sender.send(Ok(())).is_err()
    {
        // connect() 调用方已取消等待，立即停止后台任务不再启动心跳与重连。
        inner.closing.store(true, Ordering::Release);
        inner.shutdown.send_replace(true);
        return Ok(());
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
    // 后台重放与显式释放、关停共享同一 wire_pair_release_gate，避免在途释放期间乱序重发配对。
    let _gate = inner.wire_pair_release_gate.lock().await;
    if *inner.active_releases.borrow() > 0 {
        return !inner.closing.load(Ordering::Acquire) && !*inner.shutdown.borrow();
    }
    send_pending_pairings_locked(inner, sender, generation, None).await
}

async fn send_pending_pairings_locked(
    inner: &ClientInner,
    sender: &mpsc::UnboundedSender<WireMessage>,
    generation: u64,
    lock_deadline: Option<Instant>,
) -> bool {
    if inner.closing.load(Ordering::Acquire) || *inner.shutdown.borrow() {
        return false;
    }
    let mut pending = if let Some(deadline) = lock_deadline {
        let Ok(guard) = timeout_at(deadline, inner.pair_pending.lock()).await else {
            return true;
        };
        guard
    } else {
        inner.pair_pending.lock().await
    };
    {
        let mut abandoned = if let Some(deadline) = lock_deadline {
            let Ok(guard) = timeout_at(deadline, inner.abandoned_pair_requests.lock()).await else {
                return true;
            };
            guard
        } else {
            inner.abandoned_pair_requests.lock().await
        };
        pending.retain(|request_id, request| {
            if request.sender.is_closed() {
                if let Some(sent_gen) = request.last_sent_generation {
                    push_abandoned_locked(&mut abandoned, *request_id, sent_gen);
                }
                return false;
            }
            true
        });
    }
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
    let mut send_ok = true;
    for (request_id, request) in pending.iter_mut() {
        // 实际发包前逐条核验单项 deadline，防止首次等锁或后台重放把已过 20 秒的配对发出兑换。
        if request.last_sent_generation == Some(generation) || Instant::now() >= request.deadline {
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
            send_ok = false;
            break;
        }
        request.last_sent_generation = Some(generation);
    }
    send_ok
}

async fn send_recoverable_pairings(
    inner: &ClientInner,
    sender: &mpsc::UnboundedSender<WireMessage>,
) -> bool {
    let _gate = inner.wire_pair_release_gate.lock().await;
    if inner.closing.load(Ordering::Acquire) || *inner.shutdown.borrow() {
        return false;
    }
    if *inner.active_releases.borrow() > 0 {
        return true;
    }
    let current_generation = inner
        .transport
        .lock()
        .await
        .as_ref()
        .map(|transport| transport.generation);
    // 同一锁序覆盖缓存、凭据、绑定代次、延迟孤儿和在途目标，结束或换绑会话后不会再误删新连接。
    let known = inner.known_pairings.lock().await;
    let managed = inner.managed_pairings.lock().await;
    let mut pending = inner.automatic_pair_pending.lock().await;
    let core = inner.core.lock().await;
    let epochs = inner
        .session_binding_epochs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let deferred = inner
        .deferred_orphan_releases
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let targets = known
        .iter()
        .map(|(code, session)| (Some(code.clone()), *session, None))
        .chain(
            managed
                .iter()
                .map(|(session, token)| (None, *session, Some(token.clone()))),
        );
    for (pairing_code, session_id, connection_resume_token) in targets {
        let current_epoch = epochs.get(&session_id).copied();
        // 同传输、同遮挡代次存在异凭据延迟孤儿时，即使因其他通道加入收到 ConnectionUpdated(Online)，
        // 也必须继续核验旧凭据，避免旧绑定永不触发终态清理而使新门户孤儿长期占槽。
        let has_shadowed_orphan = current_generation.is_some()
            && deferred.iter().any(|((orphan_sid, orphan_token), entry)| {
                *orphan_sid == session_id
                    && entry.reverify_shadowed
                    && Some(entry.generation) == current_generation
                    && entry.shadowed_epoch == current_epoch
                    && connection_resume_token.as_deref() != Some(orphan_token.as_str())
            });
        if pending
            .values()
            .any(|target| target.session_id == session_id)
            || (!has_shadowed_orphan
                && core
                    .get_connection(session_id)
                    .is_some_and(|connection| connection.state == ConnectionState::Online))
        {
            continue;
        }
        let request_id = RequestId::new();
        pending.insert(
            request_id,
            AutomaticPairTarget {
                pairing_code: pairing_code.clone(),
                session_id,
                resume_token: connection_resume_token.clone(),
                binding_epoch: epochs.get(&session_id).copied(),
            },
        );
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
    let current_generation = inner
        .transport
        .lock()
        .await
        .as_ref()
        .map(|transport| transport.generation);
    inner
        .known_pairings
        .lock()
        .await
        .retain(|_, paired| *paired != session_id);
    inner.managed_pairings.lock().await.remove(&session_id);
    let mut auto = inner.automatic_pair_pending.lock().await;
    let mut abandoned = inner.abandoned_pair_requests.lock().await;
    auto.retain(|request_id, target| {
        if target.session_id == session_id {
            // 受管自动恢复在途被遗忘时转入孤儿追踪，确保迟到的受管恢复成功回执被主动释放。
            if target.pairing_code.is_none()
                && let Some(generation) = current_generation
            {
                push_abandoned_locked(&mut abandoned, *request_id, generation);
            }
            return false;
        }
        true
    });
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
    let mut shutdown_rx = inner.shutdown.subscribe();
    let mut reader_task = tokio::spawn(read_transport_messages(inner, reader));
    let mut writer_task = tokio::spawn(write_transport_messages(writer, receiver, tcp_receiver));

    tokio::select! {
        biased;
        () = wait_for_shutdown(&mut shutdown_rx) => {
            reader_task.abort();
            writer_task.abort();
            let _ = reader_task.await;
            let _ = writer_task.await;
            Ok(())
        }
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
    inner.abandoned_pair_requests.lock().await.clear();
    inner
        .deferred_orphan_releases
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    inner
        .unacked_orphan_releases
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
    inner.pair_pending_notify.notify_waiters();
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
async fn handle_wire_message(inner: &Arc<ClientInner>, message: WireMessage) {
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
            let handling_guard = HandlingPairResultGuard::enter(inner);
            let current_generation = inner
                .transport
                .lock()
                .await
                .as_ref()
                .map(|transport| transport.generation);
            let manual = inner.pair_pending.lock().await.remove(&result.request_id);
            {
                // 先释放 pair_pending 再进入核心锁序（known -> managed -> automatic -> abandoned -> core -> control_states），
                // 既避免持 pair_pending 等 core 锁，又与 forget_session_pairing 保持同锁序消除转存空窗与关停快照竞态。
                let mut known = inner.known_pairings.lock().await;
                let mut managed = inner.managed_pairings.lock().await;
                let mut automatic_pending = inner.automatic_pair_pending.lock().await;
                let mut abandoned = inner.abandoned_pair_requests.lock().await;
                let automatic = if manual.is_none() {
                    automatic_pending.remove(&result.request_id)
                } else {
                    None
                };
                let abandoned_gen = if manual.is_none() && automatic.is_none() {
                    abandoned.remove(&result.request_id)
                } else {
                    None
                };
                let is_closing = inner.closing.load(Ordering::Acquire);
                // 统一所有孤儿先按精确受管凭据与当前遮挡代次登记到 deferred_orphan_releases，
                // 绝不在门外裸发无回执释放；随后在 wire_pair_release_gate 内决定移交关停等待回执、保留等待旧恢复或立即释放。
                let record_managed_orphan =
                    |managed: &BTreeMap<SessionId, String>,
                     sid: SessionId,
                     resume_token: Option<String>| {
                        let Some(token) = resume_token else {
                            return;
                        };
                        if managed.get(&sid) == Some(&token) {
                            return;
                        }
                        if let Some(generation) = current_generation {
                            let shadowed_epoch = inner
                                .session_binding_epochs
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .get(&sid)
                                .copied();
                            push_deferred_orphan(inner, sid, token, generation, shadowed_epoch);
                        }
                    };
                if let Some(pending_entry) = manual {
                    if result.error.is_none()
                        && result.error_code.is_none()
                        && let Some(mut connection) = result.connection.clone()
                    {
                        let sid = connection.session_id;
                        let resume_token = result.connection_resume_token.clone();
                        if is_closing {
                            record_managed_orphan(&managed, sid, resume_token);
                            result.connection = None;
                            result.connection_resume_token = None;
                            result.error = Some("Controller 客户端正在关闭".to_owned());
                            result.error_code = Some(PairingErrorCode::Rejected);
                            let _ = pending_entry.sender.send(result);
                        } else if pending_entry.excluded_sessions.contains(&sid) {
                            record_managed_orphan(&managed, sid, resume_token);
                            result.connection = None;
                            result.error =
                                Some("Agent 会话已经结束，请使用新控制码重新配对".to_owned());
                            result.error_code = Some(PairingErrorCode::SessionEnded);
                            let _ = pending_entry.sender.send(result);
                        } else {
                            let mut core = inner.core.lock().await;
                            if pending_entry.sender.is_closed() {
                                record_managed_orphan(&managed, sid, resume_token);
                            } else {
                                // 先在副本中分配序号和别名；接收端仍在等待时才同步提交连接、绑定代次和恢复目标。
                                let mut registry = core.registry.clone();
                                if connection.state != ConnectionState::Online {
                                    clear_runtime_paths(&mut connection);
                                }
                                result.connection = Some(registry.upsert(connection.clone()));
                                if pending_entry.sender.send(result).is_ok() {
                                    core.registry = registry;
                                    let epoch =
                                        inner.next_binding_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                                    inner
                                        .session_binding_epochs
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .insert(sid, epoch);
                                    if let Some(token) = resume_token {
                                        known.retain(|_, paired| *paired != sid);
                                        managed.insert(sid, token);
                                    } else {
                                        // 普通重绑原子替换同会话的旧受管与旧普通映射，防止旧自动恢复失败误删新绑定。
                                        managed.remove(&sid);
                                        known.retain(|_, paired| *paired != sid);
                                        known.insert(pending_entry.pairing_code, sid);
                                    }
                                } else {
                                    record_managed_orphan(&managed, sid, resume_token);
                                }
                            }
                        }
                    } else {
                        let _ = pending_entry.sender.send(result);
                    }
                } else if let Some(target) = automatic {
                    let current_epoch = inner
                        .session_binding_epochs
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .get(&target.session_id)
                        .copied();
                    let still_expected = !is_closing
                        && current_epoch == target.binding_epoch
                        && match &target.pairing_code {
                            Some(code) => known.get(code) == Some(&target.session_id),
                            None => {
                                target.resume_token.is_some()
                                    && managed.get(&target.session_id)
                                        == target.resume_token.as_ref()
                            }
                        };
                    if !still_expected {
                        if result.error.is_none()
                            && result.error_code.is_none()
                            && let Some(connection) = result.connection
                        {
                            record_managed_orphan(
                                &managed,
                                connection.session_id,
                                result.connection_resume_token,
                            );
                        }
                    } else if result.error.is_none()
                        && result.error_code.is_none()
                        && let Some(connection) = result.connection
                        && connection.session_id == target.session_id
                    {
                        inner.core.lock().await.upsert_connection(connection);
                        if target.pairing_code.is_none()
                            && let Some(token) = result.connection_resume_token
                        {
                            managed.insert(target.session_id, token);
                        }
                        // 旧绑定已在本代传输上真实复核通过，取消对该遮挡代次的强制重验标志，避免无限轮询。
                        let mut deferred = inner
                            .deferred_orphan_releases
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        for ((orphan_sid, _), entry) in deferred.iter_mut() {
                            if *orphan_sid == target.session_id
                                && Some(entry.generation) == current_generation
                                && entry.shadowed_epoch == target.binding_epoch
                            {
                                entry.reverify_shadowed = false;
                            }
                        }
                    } else if result.error_code != Some(PairingErrorCode::AgentOffline) {
                        // 仅当凭据与绑定代次均仍匹配原请求时才清理，旧自动恢复失败绝不擦除已换绑的新普通/受管记录。
                        if let Some(code) = target.pairing_code {
                            known.remove(&code);
                        }
                        managed.remove(&target.session_id);
                        let _ = inner.core.lock().await.remove_connection(target.session_id);
                        inner.control_states.lock().await.remove(&target.session_id);
                        inner
                            .session_binding_epochs
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&target.session_id);
                    }
                } else if result.error.is_none()
                    && result.error_code.is_none()
                    && let Some(connection) = result.connection
                    && abandoned_gen.is_some()
                    && abandoned_gen == current_generation
                {
                    record_managed_orphan(
                        &managed,
                        connection.session_id,
                        result.connection_resume_token,
                    );
                }
            }
            drop(handling_guard);
            // 全部状态锁已释放且所有孤儿均已落表；统一在 wire_pair_release_gate 内决定移交关停、保留或释放。
            flush_deferred_orphan_releases(inner).await;
        }
        WireMessage::ReleaseSessionResult(result) => {
            let request_id = result.request_id;
            if let Some(sender) = inner.release_pending.lock().await.remove(&request_id) {
                let _ = sender.send(result);
            }
            inner
                .unacked_orphan_releases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&request_id);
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
                let mut abandoned = inner.abandoned_pair_requests.lock().await;
                pending.retain(|request_id, request| {
                    if request.sender.is_closed() {
                        // 移除别的已取消请求前保留其已发代次，防止晚到的受管成功结果沦为无主孤儿。
                        if let Some(sent_gen) = request.last_sent_generation {
                            push_abandoned_locked(&mut abandoned, *request_id, sent_gen);
                        }
                        return false;
                    }
                    true
                });
                for request in pending.values_mut() {
                    request.excluded_sessions.insert(session_id);
                }
            }
            inner.pair_pending_notify.notify_waiters();
            inner.control_states.lock().await.remove(&session_id);
            inner
                .session_binding_epochs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&session_id);
            forget_session_pairing(inner, session_id).await;
            let _ = inner.core.lock().await.remove_connection(session_id);
            fail_session_pending(inner, session_id, "connection_removed", &reason);
            flush_deferred_orphan_releases(inner).await;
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
            deadline: Instant::now() + TokioDuration::from_secs(20),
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
            closing: AtomicBool::new(false),
            shutdown_state: Mutex::new(None),
            closing_late_releases: std::sync::Mutex::new(None),
            active_releases: watch::channel(0).0,
            wire_pair_release_gate: Mutex::new(()),
            in_flight_releases: Mutex::new(BTreeMap::new()),
            next_binding_epoch: AtomicU64::new(0),
            session_binding_epochs: std::sync::Mutex::new(BTreeMap::new()),
            deferred_orphan_releases: std::sync::Mutex::new(BTreeMap::new()),
            unacked_orphan_releases: std::sync::Mutex::new(BTreeMap::new()),
            handling_pair_results: std::sync::atomic::AtomicUsize::new(0),
            pair_pending_notify: Arc::new(tokio::sync::Notify::new()),
            shutdown: watch::channel(false).0,
            supervisor_done: watch::channel(true).0,
            core: Mutex::new(ControllerCore::default()),
            pending: Arc::new(PendingRegistry::default()),
            pair_pending: Mutex::new(BTreeMap::new()),
            abandoned_pair_requests: Mutex::new(BTreeMap::new()),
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
                deadline: Instant::now() + TokioDuration::from_secs(20),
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
                deadline: Instant::now() + TokioDuration::from_secs(20),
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
                deadline: Instant::now() + TokioDuration::from_secs(20),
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
                deadline: Instant::now() + TokioDuration::from_secs(20),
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
                deadline: Instant::now() + TokioDuration::from_secs(20),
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
        inner.connected.send_replace(true);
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
        inner.automatic_pair_pending.lock().await.insert(
            pending_request_id,
            AutomaticPairTarget {
                pairing_code: Some(pairing_code),
                session_id,
                resume_token: None,
                binding_epoch: None,
            },
        );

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
        inner.automatic_pair_pending.lock().await.insert(
            RequestId::new(),
            AutomaticPairTarget {
                pairing_code: Some(pairing_code),
                session_id,
                resume_token: None,
                binding_epoch: None,
            },
        );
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
                deadline: Instant::now() + TokioDuration::from_secs(20),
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

    #[tokio::test(start_paused = true)]
    async fn shutdown_releases_only_managed_sessions_waits_for_receipt_and_stops_new_pairs() {
        let inner = transport_test_inner();
        let managed_a = SessionId::new();
        let managed_b = SessionId::new();
        let ordinary_c = SessionId::new();
        {
            let mut core = inner.core.lock().await;
            core.upsert_connection(test_connection(managed_a, ConnectionState::Online));
            core.upsert_connection(test_connection(managed_b, ConnectionState::Online));
            core.upsert_connection(test_connection(ordinary_c, ConnectionState::Online));
        }
        {
            let mut managed = inner.managed_pairings.lock().await;
            managed.insert(managed_a, "resume-a".to_owned());
            managed.insert(managed_b, "resume-b".to_owned());
        }
        inner
            .known_pairings
            .lock()
            .await
            .insert(AccessCode::parse("123456789").unwrap(), ordinary_c);
        let (sender, mut outgoing) = mpsc::unbounded_channel();
        *inner.transport.lock().await = Some(ActiveTransport {
            tcp_sender: mpsc::channel(32).0,
            generation: 1,
            sender,
        });
        inner.connected.send_replace(true);
        let client = RelayClient {
            inner: inner.clone(),
        };

        // 模拟 Relay 在 200ms 后返回 managed_a 回执，而 managed_b 永不回执（触发共享截止超时并清理 release_pending）。
        let peer_inner = inner.clone();
        let peer = tokio::spawn(async move {
            let mut seen_sessions = BTreeSet::new();
            for _ in 0..2 {
                let Some(WireMessage::ReleaseSessionRequest(req)) = outgoing.recv().await else {
                    panic!("仅应发送受管会话的 ReleaseSessionRequest");
                };
                seen_sessions.insert(req.session_id);
                if req.session_id == managed_a {
                    tokio::time::sleep(TokioDuration::from_millis(200)).await;
                    handle_wire_message(
                        &peer_inner,
                        WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                            request_id: req.request_id,
                            session_id: req.session_id,
                            released: true,
                            error: None,
                        }),
                    )
                    .await;
                }
            }
            seen_sessions
        });

        let mut shutdown_rx = inner.shutdown.subscribe();
        let released = client.shutdown(TokioDuration::from_secs(1)).await;
        let seen = peer.await.unwrap();
        assert_eq!(released, 1, "仅收到回执的 managed_a 计为已确认释放");
        assert!(seen.contains(&managed_a));
        assert!(seen.contains(&managed_b));
        assert!(
            !seen.contains(&ordinary_c),
            "普通 known_pairings 不得发送释放"
        );
        assert!(inner.closing.load(Ordering::Acquire));
        assert!(*shutdown_rx.borrow_and_update());
        assert!(inner.managed_pairings.lock().await.is_empty());
        assert!(
            inner.release_pending.lock().await.is_empty(),
            "超时未回执的 release_pending 条目必须已清理"
        );
        // 退出后拒绝任何新的配对请求。
        assert!(matches!(
            client.pair(AccessCode::parse("123456789").unwrap()).await,
            Err(ApplicationError::Transport(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn orphan_managed_pair_results_release_without_blocking_reader_and_protect_active_sessions()
     {
        let inner = transport_test_inner();
        let (sender, mut outgoing) = mpsc::unbounded_channel();
        *inner.transport.lock().await = Some(ActiveTransport {
            tcp_sender: mpsc::channel(32).0,
            generation: 7,
            sender,
        });

        // 1. 真实超时路径（pair_for_agent 超时写入 abandoned_pair_requests），晚到的受管成功结果立即异步释放且不阻塞读循环。
        let abandoned_req = RequestId::new();
        let orphan_session = SessionId::new();
        inner
            .abandoned_pair_requests
            .lock()
            .await
            .insert(abandoned_req, 7);
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: Some("orphan-resume-token".to_owned()),
                request_id: abandoned_req,
                connection: Some(test_connection(orphan_session, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        // 紧接着处理 HeartbeatAck，证明读循环完全没有被释放等待阻塞。
        handle_wire_message(
            &inner,
            WireMessage::HeartbeatAck {
                received_at: Utc::now(),
            },
        )
        .await;
        let WireMessage::ReleaseSessionRequest(release_msg) = outgoing.try_recv().unwrap() else {
            panic!("超时孤儿受管配对结果必须立即入队 ReleaseSessionRequest");
        };
        assert_eq!(release_msg.session_id, orphan_session);
        assert!(
            inner
                .core
                .lock()
                .await
                .get_connection(orphan_session)
                .is_none()
        );
        assert!(inner.managed_pairings.lock().await.is_empty());

        // 2. excluded_sessions 分支触发孤儿释放。
        let excluded_req = RequestId::new();
        let excluded_session = SessionId::new();
        let (tx_ex, rx_ex) = oneshot::channel();
        let mut excluded = BTreeSet::new();
        excluded.insert(excluded_session);
        inner.pair_pending.lock().await.insert(
            excluded_req,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("123456789").unwrap(),
                excluded_sessions: excluded,
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(7),
                sender: tx_ex,
            },
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: Some("excluded-resume-token".to_owned()),
                request_id: excluded_req,
                connection: Some(test_connection(excluded_session, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        let ex_res = rx_ex.await.unwrap();
        assert!(ex_res.connection.is_none());
        let WireMessage::ReleaseSessionRequest(ex_release) = outgoing.try_recv().unwrap() else {
            panic!("excluded_sessions 拒绝的受管连接必须入队 ReleaseSessionRequest");
        };
        assert_eq!(ex_release.session_id, excluded_session);

        // 3. 重复配对超时保护：如果同一会话已活跃持有在 core + managed_pairings，晚到的孤儿回执绝不得误杀存活会话。
        let active_session = SessionId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(active_session, ConnectionState::Online));
        inner
            .managed_pairings
            .lock()
            .await
            .insert(active_session, "live-resume-token".to_owned());
        let dup_req = RequestId::new();
        inner
            .abandoned_pair_requests
            .lock()
            .await
            .insert(dup_req, 7);
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: Some("dup-resume-token".to_owned()),
                request_id: dup_req,
                connection: Some(test_connection(active_session, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(
            outgoing.try_recv().is_err(),
            "正在使用的存活受管会话绝不得被重复配对的孤儿回执误释放"
        );
        assert!(
            inner
                .core
                .lock()
                .await
                .get_connection(active_session)
                .is_some()
        );
        assert!(
            inner
                .managed_pairings
                .lock()
                .await
                .contains_key(&active_session)
        );
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn real_pair_timeout_cross_session_cancel_closing_and_ordinary_guard_work() {
        let inner = transport_test_inner();
        let (sender, mut outgoing) = mpsc::unbounded_channel();
        *inner.transport.lock().await = Some(ActiveTransport {
            tcp_sender: mpsc::channel(32).0,
            generation: 9,
            sender,
        });
        inner.connected.send_replace(true);
        let client = RelayClient {
            inner: inner.clone(),
        };

        // 1. 真实走 pair_for_agent 20s 超时路径：超时后写入 abandoned_pair_requests，晚到受管成功触发释放。
        let pair_fut = tokio::spawn({
            let client = client.clone();
            async move { client.pair(AccessCode::parse("123456789").unwrap()).await }
        });
        let WireMessage::PairRequest(sent_pair) = outgoing.recv().await.unwrap() else {
            panic!("应发出 PairRequest");
        };
        tokio::time::advance(TokioDuration::from_secs(21)).await;
        assert!(matches!(
            pair_fut.await.unwrap(),
            Err(ApplicationError::Timeout)
        ));
        let timed_out_session = SessionId::new();
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: Some("late-timeout-resume".to_owned()),
                request_id: sent_pair.request_id,
                connection: Some(test_connection(timed_out_session, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        let WireMessage::ReleaseSessionRequest(rel1) = outgoing.try_recv().unwrap() else {
            panic!("真实超时后晚到的受管成功结果必须入队释放");
        };
        assert_eq!(rel1.session_id, timed_out_session);

        // 2. 取消待配对 B 后，另一会话 A 收到 ConnectionRemoved：B 的记录必须转入 abandoned，迟到成功仍准确释放且不阻塞心跳。
        let req_b = RequestId::new();
        let (tx_b, rx_b) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_b,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("234567891").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(9),
                sender: tx_b,
            },
        );
        drop(rx_b);
        handle_wire_message(
            &inner,
            WireMessage::ConnectionRemoved {
                session_id: SessionId::new(),
                reason: "unrelated session A closed".to_owned(),
            },
        )
        .await;
        let session_b = SessionId::new();
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: Some("cancelled-b-resume".to_owned()),
                request_id: req_b,
                connection: Some(test_connection(session_b, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        handle_wire_message(
            &inner,
            WireMessage::HeartbeatAck {
                received_at: Utc::now(),
            },
        )
        .await;
        let WireMessage::ReleaseSessionRequest(release_b) = outgoing.try_recv().unwrap() else {
            panic!("被其他会话 ConnectionRemoved 清理的已取消受管请求 B 迟到成功必须释放");
        };
        assert_eq!(release_b.session_id, session_b);
        assert!(outgoing.try_recv().is_err(), "只应释放 B 一次");

        // 3. 普通非受管配对（无 connection_resume_token）取消后晚到，不得盲发 ReleaseSessionRequest 误伤并发普通配对。
        let req_ord = RequestId::new();
        inner
            .abandoned_pair_requests
            .lock()
            .await
            .insert(req_ord, 9);
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: None,
                request_id: req_ord,
                connection: Some(test_connection(SessionId::new(), ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(
            outgoing.try_recv().is_err(),
            "普通非受管孤儿配对不得盲发 ReleaseSessionRequest"
        );

        // 4. shutdown 已启动（closing=true）期间到达的受管配对成功，不得落盘到 managed_pairings，应立即触发释放。
        let req_closing = RequestId::new();
        let (tx_c, rx_c) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_closing,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("345678912").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(9),
                sender: tx_c,
            },
        );
        inner.closing.store(true, Ordering::Release);
        let session_c = SessionId::new();
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                connection_resume_token: Some("closing-race-resume".to_owned()),
                request_id: req_closing,
                connection: Some(test_connection(session_c, ConnectionState::Online)),
                error: None,
                error_code: None,
            }),
        )
        .await;
        let res_c = rx_c.await.unwrap();
        assert!(res_c.connection.is_none());
        assert!(inner.managed_pairings.lock().await.is_empty());
        let WireMessage::ReleaseSessionRequest(release_c) = outgoing.try_recv().unwrap() else {
            panic!("关停期间晚到的受管成功结果必须立刻释放");
        };
        assert_eq!(release_c.session_id, session_c);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn round3_stale_recovery_close_removed_and_shutdown_concurrency_boundaries() {
        // 1. 旧自动恢复失败绝不得擦除同一 session_id 上已换绑的新受管连接。
        let inner = transport_test_inner();
        let (tx, mut outgoing) = mpsc::unbounded_channel();
        let (tcp_tx, _tcp_rx) = mpsc::channel(8);
        *inner.transport.lock().await = Some(ActiveTransport {
            generation: 11,
            sender: tx,
            tcp_sender: tcp_tx,
        });
        set_connected(&inner.connected, true);

        let session_rebound = SessionId::new();
        let req_stale_auto = RequestId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(session_rebound, ConnectionState::Online));
        inner
            .managed_pairings
            .lock()
            .await
            .insert(session_rebound, "new-token-B".to_owned());
        inner.automatic_pair_pending.lock().await.insert(
            req_stale_auto,
            AutomaticPairTarget {
                pairing_code: None,
                session_id: session_rebound,
                resume_token: Some("old-token-A".to_owned()),
                binding_epoch: None,
            },
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_stale_auto,
                connection: None,
                connection_resume_token: None,
                error: Some("old authorization ended".to_owned()),
                error_code: Some(PairingErrorCode::SessionEnded),
            }),
        )
        .await;
        assert_eq!(
            inner
                .managed_pairings
                .lock()
                .await
                .get(&session_rebound)
                .map(String::as_str),
            Some("new-token-B"),
            "旧自动恢复失败绝不得擦除新绑定的受管令牌"
        );
        assert!(
            inner
                .core
                .lock()
                .await
                .get_connection(session_rebound)
                .is_some(),
            "旧自动恢复失败绝不得移除已换绑的新连接"
        );

        // 2. close_connection 收到 connection_removed 时不得补发多余的 ReleaseSessionRequest，
        // 且若期间同一 session_id 换绑了新令牌则保留新记录。
        let client = RelayClient {
            inner: inner.clone(),
        };
        let session_close = SessionId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(session_close, ConnectionState::Online));
        inner
            .managed_pairings
            .lock()
            .await
            .insert(session_close, "close-token-A".to_owned());
        let close_client = client.clone();
        let close_task = tokio::spawn(async move {
            close_client
                .close_connection(&session_close.to_string())
                .await
        });
        let WireMessage::RemoteRequest(close_req) = outgoing.recv().await.unwrap() else {
            panic!("close_connection 应先发送 CloseConnection");
        };
        assert_eq!(close_req.operation, RemoteOperation::CloseConnection);
        handle_wire_message(
            &inner,
            WireMessage::ConnectionRemoved {
                session_id: session_close,
                reason: "Relay 已主动移除旧绑定".to_owned(),
            },
        )
        .await;
        let close_result = close_task
            .await
            .unwrap()
            .expect("connection_removed 应视为已移除");
        assert_eq!(close_result.response.session_id, session_close);
        assert!(
            outgoing.try_recv().is_err(),
            "收到 connection_removed 后绝不得再补发第二条 ReleaseSessionRequest"
        );

        // 3. 孤儿受管成功结果到达时若恰有其他手工配对在途，先延后判断：
        // 若在途配对绑定了异会话，孤儿被及时释放；若绑定了同会话，则不误释放新绑定。
        let orphan_diff = SessionId::new();
        let req_orphan_1 = RequestId::new();
        let req_inflight_other = RequestId::new();
        let (tx_other, rx_other) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_inflight_other,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("555666777").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(11),
                sender: tx_other,
            },
        );
        inner
            .abandoned_pair_requests
            .lock()
            .await
            .insert(req_orphan_1, 11);
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_orphan_1,
                connection: Some(test_connection(orphan_diff, ConnectionState::Online)),
                connection_resume_token: Some("orphan-diff-resume".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(
            outgoing.try_recv().is_err(),
            "有在途手工配对时应先延后释放，等待在途配对收敛"
        );
        let other_sid = SessionId::new();
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_inflight_other,
                connection: Some(test_connection(other_sid, ConnectionState::Online)),
                connection_resume_token: Some("other-live-resume".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(rx_other.await.unwrap().connection.is_some());
        let deferred_msg = timeout(TokioDuration::from_secs(1), outgoing.recv())
            .await
            .unwrap()
            .unwrap();
        let WireMessage::ReleaseSessionRequest(rel_diff) = deferred_msg else {
            panic!("异会话在途配对完成后，原孤儿会话必须被释放");
        };
        assert_eq!(rel_diff.session_id, orphan_diff);

        // 3b. 同一会话在途配对绑定成功后，延后复查发现已持有，不得误发 ReleaseSessionRequest 杀掉新绑定。
        let shared_sid = SessionId::new();
        let req_orphan_same = RequestId::new();
        let req_inflight_same = RequestId::new();
        let (tx_same, rx_same) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_inflight_same,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("666777888").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(11),
                sender: tx_same,
            },
        );
        inner
            .abandoned_pair_requests
            .lock()
            .await
            .insert(req_orphan_same, 11);
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_orphan_same,
                connection: Some(test_connection(shared_sid, ConnectionState::Online)),
                connection_resume_token: Some("orphan-same-old".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_inflight_same,
                connection: Some(test_connection(shared_sid, ConnectionState::Online)),
                connection_resume_token: Some("live-same-new".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(rx_same.await.unwrap().connection.is_some());
        tokio::time::sleep(TokioDuration::from_millis(25)).await;
        assert!(
            outgoing.try_recv().is_err(),
            "同会话已被在途新配对绑定后，延后复查绝不得误发 ReleaseSessionRequest"
        );

        // 4. 并发双 shutdown + 关停期间晚到受管配对成功：共享单次关停任务并把迟到受管连接纳入同一截止时间等待真实回执。
        let inner_sd = transport_test_inner();
        let (tx_sd, mut outgoing_sd) = mpsc::unbounded_channel();
        let (tcp_tx_sd, _tcp_rx_sd) = mpsc::channel(8);
        *inner_sd.transport.lock().await = Some(ActiveTransport {
            generation: 21,
            sender: tx_sd,
            tcp_sender: tcp_tx_sd,
        });
        set_connected(&inner_sd.connected, true);

        let sid_1 = SessionId::new();
        inner_sd
            .core
            .lock()
            .await
            .upsert_connection(test_connection(sid_1, ConnectionState::Online));
        inner_sd
            .managed_pairings
            .lock()
            .await
            .insert(sid_1, "sd-token-1".to_owned());
        let req_late = RequestId::new();
        let (tx_late, rx_late) = oneshot::channel();
        inner_sd.pair_pending.lock().await.insert(
            req_late,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("777888999").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(21),
                sender: tx_late,
            },
        );

        let client_sd = RelayClient {
            inner: inner_sd.clone(),
        };
        let c1 = client_sd.clone();
        let c2 = client_sd.clone();
        let sd1 = tokio::spawn(async move { c1.shutdown(TokioDuration::from_secs(2)).await });
        let WireMessage::ReleaseSessionRequest(rel_1) =
            timeout(TokioDuration::from_secs(1), outgoing_sd.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("首轮 shutdown 应发送 sid_1 释放请求");
        };
        assert_eq!(rel_1.session_id, sid_1);

        // 并发第二次 shutdown 不得提前触发 inner.shutdown 停止传输！
        let sd2 = tokio::spawn(async move { c2.shutdown(TokioDuration::from_secs(2)).await });
        tokio::task::yield_now().await;
        assert!(
            !*inner_sd.shutdown.borrow(),
            "首轮释放未收齐回执前，并发第二次 shutdown 绝不得提前停止传输"
        );

        // 关停窗口内到达晚到受管成功结果 sid_2：纳入同一 shutdown 任务等待真实回执。
        let sid_2 = SessionId::new();
        handle_wire_message(
            &inner_sd,
            WireMessage::PairResult(PairResult {
                request_id: req_late,
                connection: Some(test_connection(sid_2, ConnectionState::Online)),
                connection_resume_token: Some("sd-late-token-2".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(rx_late.await.unwrap().connection.is_none());
        let WireMessage::ReleaseSessionRequest(rel_2) =
            timeout(TokioDuration::from_secs(1), outgoing_sd.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("关停窗口内的晚到受管结果应被纳入同一关停释放流程");
        };
        assert_eq!(rel_2.session_id, sid_2);

        // 回复两条真实回执，两个并发 shutdown 调用方应一致获得 released=2 且随后置 shutdown=true。
        handle_wire_message(
            &inner_sd,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: rel_1.request_id,
                session_id: sid_1,
                released: true,
                error: None,
            }),
        )
        .await;
        assert!(
            !*inner_sd.shutdown.borrow(),
            "迟到受管连接 sid_2 尚未收到回执前不得提前关闭传输"
        );
        handle_wire_message(
            &inner_sd,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: rel_2.request_id,
                session_id: sid_2,
                released: true,
                error: None,
            }),
        )
        .await;
        assert_eq!(sd1.await.unwrap(), 2);
        assert_eq!(sd2.await.unwrap(), 2);
        assert!(*inner_sd.shutdown.borrow());
        assert!(inner_sd.release_pending.lock().await.is_empty());
        assert!(inner_sd.in_flight_releases.lock().await.is_empty());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn round4_epoch_deferred_orphan_empty_shutdown_and_deadline_boundaries() {
        // 1. 同会话由受管 A 换绑为普通 B（或收到 ConnectionRemoved 后未换绑）：旧 A 的延迟释放按绑定代次作废，
        // 既不发 ReleaseSessionRequest 也不擦除普通 B。
        let inner = transport_test_inner();
        let (tx, mut outgoing) = mpsc::unbounded_channel();
        let (tcp_tx, _tcp_rx) = mpsc::channel(8);
        *inner.transport.lock().await = Some(ActiveTransport {
            generation: 31,
            sender: tx,
            tcp_sender: tcp_tx,
        });
        set_connected(&inner.connected, true);

        let shared_sid = SessionId::new();
        let req_a = RequestId::new();
        let (tx_a, rx_a) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_a,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("111222333").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(31),
                sender: tx_a,
            },
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_a,
                connection: Some(test_connection(shared_sid, ConnectionState::Online)),
                connection_resume_token: Some("managed-A".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(rx_a.await.unwrap().connection.is_some());
        let expected_a = snapshot_expected_binding(&inner, shared_sid).await;
        assert!(expected_a.epoch.is_some());

        // 模拟期间收到 ConnectionRemoved 并迅速以普通控制码重绑为 B（非受管）。
        handle_wire_message(
            &inner,
            WireMessage::ConnectionRemoved {
                session_id: shared_sid,
                reason: "门户已替换".to_owned(),
            },
        )
        .await;
        let code_b = AccessCode::parse("222333444").unwrap();
        let req_b = RequestId::new();
        let (tx_b, rx_b) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_b,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: code_b.clone(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(31),
                sender: tx_b,
            },
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_b,
                connection: Some(test_connection(shared_sid, ConnectionState::Online)),
                connection_resume_token: None,
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(rx_b.await.unwrap().connection.is_some());

        // 迟到的旧 A 释放任务续跑：必须直接作废，0 发包且完整保留普通绑定 B。
        release_session_until_deadline_with_token(
            &inner,
            shared_sid,
            Instant::now() + TokioDuration::from_secs(2),
            expected_a,
        )
        .await
        .unwrap();
        assert!(
            outgoing.try_recv().is_err(),
            "旧绑定代次已失效/换绑，绝不得向 Relay 补发 ReleaseSessionRequest 误关 B"
        );
        assert!(inner.core.lock().await.get_connection(shared_sid).is_some());
        assert_eq!(
            inner.known_pairings.lock().await.get(&code_b),
            Some(&shared_sid),
            "普通新绑定 B 的本地记录必须完整保留"
        );

        // 2. 延迟孤儿跨 B -> C 交错：孤儿 A 等 B 期间插入 C；B 先结束时 A 留在持久队列不丢失；
        // C 失败后立即补释 A；若 C（未填 expected_agent_id）成功绑定 A 则不误释。
        let orphan_a = SessionId::new();
        let req_orphan = RequestId::new();
        let req_other_b = RequestId::new();
        let req_follow_c = RequestId::new();
        let (tx_ob, rx_ob) = oneshot::channel();
        let (tx_fc, rx_fc) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_other_b,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("333444555").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(31),
                sender: tx_ob,
            },
        );
        inner
            .abandoned_pair_requests
            .lock()
            .await
            .insert(req_orphan, 31);
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_orphan,
                connection: Some(test_connection(orphan_a, ConnectionState::Online)),
                connection_resume_token: Some("orphan-a-tok".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(outgoing.try_recv().is_err());
        // 在 B 完成前插入新的在途请求 C。
        inner.pair_pending.lock().await.insert(
            req_follow_c,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("444555666").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(31),
                sender: tx_fc,
            },
        );
        // B 先完成（异会话）：C 仍在途，A 必须保留在 deferred_orphan_releases 不发包也不丢弃。
        let other_b_sid = SessionId::new();
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_other_b,
                connection: Some(test_connection(other_b_sid, ConnectionState::Online)),
                connection_resume_token: Some("live-b-tok".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(rx_ob.await.unwrap().connection.is_some());
        assert!(outgoing.try_recv().is_err());
        assert!(
            inner
                .deferred_orphan_releases
                .lock()
                .unwrap()
                .keys()
                .any(|(sid, _)| *sid == orphan_a),
            "C 仍在途时延迟孤儿 A 必须持续保留"
        );
        // C 随后失败：在途手工配对全部清空，A 必须立刻被冲刷释放。
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_follow_c,
                connection: None,
                connection_resume_token: None,
                error: Some("invalid code".to_owned()),
                error_code: Some(PairingErrorCode::Rejected),
            }),
        )
        .await;
        assert!(rx_fc.await.unwrap().error.is_some());
        let WireMessage::ReleaseSessionRequest(release_orphan_a) = outgoing.try_recv().unwrap()
        else {
            panic!("C 失败后延迟孤儿 A 必须被立即释放，不能永久占槽");
        };
        assert_eq!(release_orphan_a.session_id, orphan_a);
        assert!(inner.deferred_orphan_releases.lock().unwrap().is_empty());

        // 3. 空受管快照关停：首个已发在途配对在 Relay 刚兑换、回包未到时，shutdown 在总截止内等待结算并释放。
        let inner_empty = transport_test_inner();
        let (tx_e, mut outgoing_e) = mpsc::unbounded_channel();
        let (tcp_tx_e, _tcp_rx_e) = mpsc::channel(8);
        *inner_empty.transport.lock().await = Some(ActiveTransport {
            generation: 41,
            sender: tx_e,
            tcp_sender: tcp_tx_e,
        });
        set_connected(&inner_empty.connected, true);
        let req_first = RequestId::new();
        let (tx_first, rx_first) = oneshot::channel();
        inner_empty.pair_pending.lock().await.insert(
            req_first,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("555777999").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(41),
                sender: tx_first,
            },
        );
        let client_empty = RelayClient {
            inner: inner_empty.clone(),
        };
        let empty_sd =
            tokio::spawn(async move { client_empty.shutdown(TokioDuration::from_secs(2)).await });
        tokio::time::sleep(TokioDuration::from_millis(20)).await;
        assert!(
            !*inner_empty.shutdown.borrow(),
            "存在当前传输已发在途配对时，空受管快照关停不得立刻掐断传输"
        );
        let sid_first = SessionId::new();
        handle_wire_message(
            &inner_empty,
            WireMessage::PairResult(PairResult {
                request_id: req_first,
                connection: Some(test_connection(sid_first, ConnectionState::Online)),
                connection_resume_token: Some("first-in-flight-tok".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(rx_first.await.unwrap().connection.is_none());
        let WireMessage::ReleaseSessionRequest(release_first_session) =
            timeout(TokioDuration::from_secs(1), outgoing_e.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("空快照关停必须接住首个在途受管配对并发送释放");
        };
        assert_eq!(release_first_session.session_id, sid_first);
        handle_wire_message(
            &inner_empty,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: release_first_session.request_id,
                session_id: sid_first,
                released: true,
                error: None,
            }),
        )
        .await;
        assert_eq!(empty_sd.await.unwrap(), 1);
        assert!(*inner_empty.shutdown.borrow());

        // 4. 关停总时限约束 + 复用同会话在途释放 + in_flight_releases 不泄漏。
        let inner_dl = transport_test_inner();
        let (tx_dl, mut outgoing_dl) = mpsc::unbounded_channel();
        let (tcp_tx_dl, _tcp_rx_dl) = mpsc::channel(8);
        *inner_dl.transport.lock().await = Some(ActiveTransport {
            generation: 51,
            sender: tx_dl,
            tcp_sender: tcp_tx_dl,
        });
        set_connected(&inner_dl.connected, true);
        let sid_dl = SessionId::new();
        inner_dl
            .core
            .lock()
            .await
            .upsert_connection(test_connection(sid_dl, ConnectionState::Online));
        inner_dl
            .managed_pairings
            .lock()
            .await
            .insert(sid_dl, "dl-tok".to_owned());
        // 模拟显式释放先发起并占用同会话在途槽（超时 20s），且 Relay 暂不回包。
        let exp_inner = inner_dl.clone();
        let explicit_rel = tokio::spawn(async move {
            release_session_until_deadline_with_token(
                &exp_inner,
                sid_dl,
                Instant::now() + TokioDuration::from_secs(20),
                ExpectedBinding {
                    epoch: None,
                    managed_token: Some("dl-tok".to_owned()),
                    force_send: false,
                },
            )
            .await
        });
        let WireMessage::ReleaseSessionRequest(first_rel_req) =
            timeout(TokioDuration::from_secs(1), outgoing_dl.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("显式释放应已发送首包");
        };
        assert_eq!(first_rel_req.session_id, sid_dl);

        // 此时以 80ms 预算触发 shutdown：必须严格在预算内返回、绝不苦等 20s 且不重复发第二包。
        let client_dl = RelayClient {
            inner: inner_dl.clone(),
        };
        let started = Instant::now();
        let sd_released = client_dl.shutdown(TokioDuration::from_millis(80)).await;
        assert_eq!(sd_released, 0);
        assert!(
            started.elapsed() < TokioDuration::from_secs(1),
            "shutdown 必须严格受自身 deadline 约束，不得被同会话 20s 显式释放拖死"
        );
        assert!(
            outgoing_dl.try_recv().is_err(),
            "复用在途释放且已超时后，绝不得补发第二条 ReleaseSessionRequest"
        );
        explicit_rel.abort();
        let _ = explicit_rel.await;
        tokio::task::yield_now().await;
        assert!(
            inner_dl.in_flight_releases.lock().await.is_empty(),
            "in_flight_releases 随释放结束/取消自动清理，不得只增不减"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn round5_final_timing_and_identity_boundaries() {
        // 1. 新门户孤儿 B 取消回包时本地仍有旧 A 及其自动恢复：必须按凭据保留 B，待旧 A 恢复失败后立即释放 B。
        let inner = transport_test_inner();
        let (tx, mut outgoing) = mpsc::unbounded_channel();
        let (tcp_tx, _tcp_rx) = mpsc::channel(8);
        *inner.transport.lock().await = Some(ActiveTransport {
            generation: 61,
            sender: tx,
            tcp_sender: tcp_tx,
        });
        set_connected(&inner.connected, true);

        let sid_hybrid = SessionId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(sid_hybrid, ConnectionState::Reconnecting));
        inner
            .managed_pairings
            .lock()
            .await
            .insert(sid_hybrid, "old-portal-A".to_owned());
        inner
            .session_binding_epochs
            .lock()
            .unwrap()
            .insert(sid_hybrid, 1);
        let req_auto_a = RequestId::new();
        inner.automatic_pair_pending.lock().await.insert(
            req_auto_a,
            AutomaticPairTarget {
                pairing_code: None,
                session_id: sid_hybrid,
                resume_token: Some("old-portal-A".to_owned()),
                binding_epoch: Some(1),
            },
        );
        let req_cancelled_b = RequestId::new();
        inner
            .abandoned_pair_requests
            .lock()
            .await
            .insert(req_cancelled_b, 61);
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_cancelled_b,
                connection: Some(test_connection(sid_hybrid, ConnectionState::Online)),
                connection_resume_token: Some("new-portal-B".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(
            outgoing.try_recv().is_err(),
            "旧 A 仍在自动恢复时，暂缓释放新门户孤儿 B"
        );
        assert!(
            inner
                .deferred_orphan_releases
                .lock()
                .unwrap()
                .contains_key(&(sid_hybrid, "new-portal-B".to_owned())),
            "新门户孤儿 B 必须按精确凭据保留在延迟孤儿队列，不得被旧 A 掩盖丢弃"
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_auto_a,
                connection: None,
                connection_resume_token: None,
                error: Some("old portal revoked".to_owned()),
                error_code: Some(PairingErrorCode::AccessRevoked),
            }),
        )
        .await;
        let WireMessage::ReleaseSessionRequest(release_orphan_b) = outgoing.try_recv().unwrap()
        else {
            panic!("旧 A 恢复失败清理后，必须立即释放同会话孤儿 B，绝不永久占槽");
        };
        assert_eq!(release_orphan_b.session_id, sid_hybrid);
        assert!(inner.deferred_orphan_releases.lock().unwrap().is_empty());

        // 2. 断线未收到 ConnectionRemoved 时先以普通 NativeAi 重绑同 sid：
        // 普通提交必须原子清掉旧 managed 并递增 epoch，随后旧 PortalAi 恢复遭 Rejected 绝不得抹除新普通绑定。
        let sid_ordinary = SessionId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(sid_ordinary, ConnectionState::Reconnecting));
        inner
            .managed_pairings
            .lock()
            .await
            .insert(sid_ordinary, "stale-portal-tok".to_owned());
        inner
            .session_binding_epochs
            .lock()
            .unwrap()
            .insert(sid_ordinary, 10);
        let req_stale_portal_auto = RequestId::new();
        inner.automatic_pair_pending.lock().await.insert(
            req_stale_portal_auto,
            AutomaticPairTarget {
                pairing_code: None,
                session_id: sid_ordinary,
                resume_token: Some("stale-portal-tok".to_owned()),
                binding_epoch: Some(10),
            },
        );
        let native_code = AccessCode::parse("123-789-456").unwrap();
        let req_native_rebind = RequestId::new();
        let (tx_nr, rx_nr) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_native_rebind,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: native_code.clone(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(61),
                sender: tx_nr,
            },
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_native_rebind,
                connection: Some(test_connection(sid_ordinary, ConnectionState::Online)),
                connection_resume_token: None,
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(rx_nr.await.unwrap().connection.is_some());
        assert!(
            !inner
                .managed_pairings
                .lock()
                .await
                .contains_key(&sid_ordinary)
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_stale_portal_auto,
                connection: None,
                connection_resume_token: None,
                error: Some("rejected".to_owned()),
                error_code: Some(PairingErrorCode::Rejected),
            }),
        )
        .await;
        assert!(
            inner
                .core
                .lock()
                .await
                .get_connection(sid_ordinary)
                .is_some(),
            "旧受管自动恢复遭拒绝不得抹除未收到移除通知就重绑的普通 NativeAi 连接"
        );
        assert_eq!(
            inner.known_pairings.lock().await.get(&native_code),
            Some(&sid_ordinary)
        );

        // 3. 普通 A 释放发包前若同传输已有先发在途配对 B：A 先等 B 结算并复核 epoch，B 提交后 A 作废不发包。
        let sid_race = SessionId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(sid_race, ConnectionState::Online));
        inner
            .session_binding_epochs
            .lock()
            .unwrap()
            .insert(sid_race, 20);
        let expected_old = snapshot_expected_binding(&inner, sid_race).await;
        let req_prior_b = RequestId::new();
        let (tx_pb, rx_pb) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_prior_b,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("654-321-987").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(61),
                sender: tx_pb,
            },
        );
        let rel_inner = inner.clone();
        let old_release_task = tokio::spawn(async move {
            release_session_until_deadline_with_token(
                &rel_inner,
                sid_race,
                Instant::now() + TokioDuration::from_secs(2),
                expected_old,
            )
            .await
        });
        tokio::time::sleep(TokioDuration::from_millis(20)).await;
        assert!(
            outgoing.try_recv().is_err(),
            "存在先发在途配对 B 时，旧 A 释放必须放锁等待 B 结算，不得抢先排在 B 之后发包"
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_prior_b,
                connection: Some(test_connection(sid_race, ConnectionState::Online)),
                connection_resume_token: None,
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(rx_pb.await.unwrap().connection.is_some());
        old_release_task.await.unwrap().unwrap();
        assert!(
            outgoing.try_recv().is_err(),
            "B 提交并递增 epoch 后，旧 A 释放必须作废且 0 发包"
        );
        assert!(inner.core.lock().await.get_connection(sid_race).is_some());

        // 4. 空快照关停卡在“读循环已移出最后一条 pending 但尚未拿到 core 提交”的屏障窗口：
        // 关停按反序最后复查 handling_pair_results，绝不过早停 I/O，等提交入队后完整拿到真实回执。
        let inner_bar = transport_test_inner();
        let (tx_bar, mut outgoing_bar) = mpsc::unbounded_channel();
        let (tcp_tx_bar, _tcp_rx_bar) = mpsc::channel(8);
        *inner_bar.transport.lock().await = Some(ActiveTransport {
            generation: 71,
            sender: tx_bar,
            tcp_sender: tcp_tx_bar,
        });
        set_connected(&inner_bar.connected, true);
        let req_bar = RequestId::new();
        let (tx_rbar, rx_rbar) = oneshot::channel();
        inner_bar.pair_pending.lock().await.insert(
            req_bar,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("888-777-666").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(71),
                sender: tx_rbar,
            },
        );
        let sid_bar = SessionId::new();
        let core_barrier = inner_bar.core.lock().await;
        let reader_inner = inner_bar.clone();
        let reader_task = tokio::spawn(async move {
            handle_wire_message(
                &reader_inner,
                WireMessage::PairResult(PairResult {
                    request_id: req_bar,
                    connection: Some(test_connection(sid_bar, ConnectionState::Online)),
                    connection_resume_token: Some("barrier-tok".to_owned()),
                    error: None,
                    error_code: None,
                }),
            )
            .await;
        });
        for _ in 0..50 {
            if inner_bar.pair_pending.lock().await.is_empty()
                && inner_bar.handling_pair_results.load(Ordering::SeqCst) == 1
            {
                break;
            }
            tokio::time::sleep(TokioDuration::from_millis(5)).await;
        }
        assert!(inner_bar.pair_pending.lock().await.is_empty());
        assert_eq!(inner_bar.handling_pair_results.load(Ordering::SeqCst), 1);
        let client_bar = RelayClient {
            inner: inner_bar.clone(),
        };
        let shutdown_bar =
            tokio::spawn(async move { client_bar.shutdown(TokioDuration::from_secs(2)).await });
        tokio::time::sleep(TokioDuration::from_millis(25)).await;
        assert!(
            !*inner_bar.shutdown.borrow(),
            "读循环已移出 pending 尚未提交时，空快照关停绝不得过早掐断传输"
        );
        drop(core_barrier);
        reader_task.await.unwrap();
        let _ = rx_rbar.await;
        let WireMessage::ReleaseSessionRequest(release_bar) =
            timeout(TokioDuration::from_secs(1), outgoing_bar.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("放开屏障后关停必须接住迟到受管结果并发送释放");
        };
        assert_eq!(release_bar.session_id, sid_bar);
        handle_wire_message(
            &inner_bar,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: release_bar.request_id,
                session_id: sid_bar,
                released: true,
                error: None,
            }),
        )
        .await;
        assert_eq!(shutdown_bar.await.unwrap(), 1);
        assert!(*inner_bar.shutdown.borrow());

        // 5. 不同绑定不得复用无发包的 SkippedStale：旧 A 释放作废后，同 sid 的新 B 关停必须亲自发包拿回执。
        let inner_dup = transport_test_inner();
        let (tx_dup, mut outgoing_dup) = mpsc::unbounded_channel();
        let (tcp_tx_dup, _tcp_rx_dup) = mpsc::channel(8);
        *inner_dup.transport.lock().await = Some(ActiveTransport {
            generation: 81,
            sender: tx_dup,
            tcp_sender: tcp_tx_dup,
        });
        set_connected(&inner_dup.connected, true);
        let sid_dup = SessionId::new();
        inner_dup
            .core
            .lock()
            .await
            .upsert_connection(test_connection(sid_dup, ConnectionState::Online));
        inner_dup
            .managed_pairings
            .lock()
            .await
            .insert(sid_dup, "new-B-tok".to_owned());
        inner_dup
            .session_binding_epochs
            .lock()
            .unwrap()
            .insert(sid_dup, 2);
        let gate_hold = inner_dup.wire_pair_release_gate.lock().await;
        let stale_inner = inner_dup.clone();
        let stale_a = tokio::spawn(async move {
            release_session_until_deadline_with_token(
                &stale_inner,
                sid_dup,
                Instant::now() + TokioDuration::from_secs(2),
                ExpectedBinding {
                    epoch: Some(1),
                    managed_token: Some("old-A-tok".to_owned()),
                    force_send: false,
                },
            )
            .await
        });
        for _ in 0..50 {
            if inner_dup
                .in_flight_releases
                .lock()
                .await
                .contains_key(&sid_dup)
            {
                break;
            }
            tokio::time::sleep(TokioDuration::from_millis(5)).await;
        }
        assert!(
            inner_dup
                .in_flight_releases
                .lock()
                .await
                .contains_key(&sid_dup)
        );
        let new_b_inner = inner_dup.clone();
        let new_b_shutdown = tokio::spawn(async move {
            release_session_until_deadline_with_token(
                &new_b_inner,
                sid_dup,
                Instant::now() + TokioDuration::from_secs(2),
                ExpectedBinding {
                    epoch: Some(2),
                    managed_token: Some("new-B-tok".to_owned()),
                    force_send: true,
                },
            )
            .await
        });
        tokio::time::sleep(TokioDuration::from_millis(15)).await;
        drop(gate_hold);
        stale_a.await.unwrap().unwrap();
        let WireMessage::ReleaseSessionRequest(release_new_b) =
            timeout(TokioDuration::from_secs(1), outgoing_dup.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!(
                "旧 A 作废跳过后，新 B 释放绝不得复用无发包结果，必须亲自发送 ReleaseSessionRequest"
            );
        };
        assert_eq!(release_new_b.session_id, sid_dup);
        handle_wire_message(
            &inner_dup,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: release_new_b.request_id,
                session_id: sid_dup,
                released: true,
                error: None,
            }),
        )
        .await;
        new_b_shutdown.await.unwrap().unwrap();
        assert!(inner_dup.in_flight_releases.lock().await.is_empty());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn round6_final_zero_finding_boundaries() {
        // 1. 旧恢复 AgentOffline 重试间隔（无 auto_pending）遇到被取消的新门户孤儿 B：
        // 必须按 shadowed_epoch 保留 B，待旧 A 再次重试遭 AccessRevoked 清理后立即释放 B。
        let inner = transport_test_inner();
        let (tx, mut outgoing) = mpsc::unbounded_channel();
        let (tcp_tx, _tcp_rx) = mpsc::channel(8);
        *inner.transport.lock().await = Some(ActiveTransport {
            generation: 91,
            sender: tx,
            tcp_sender: tcp_tx,
        });
        set_connected(&inner.connected, true);

        let sid_gap = SessionId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(sid_gap, ConnectionState::Reconnecting));
        inner
            .managed_pairings
            .lock()
            .await
            .insert(sid_gap, "old-A-gap".to_owned());
        inner
            .session_binding_epochs
            .lock()
            .unwrap()
            .insert(sid_gap, 5);
        // 先让旧 A 恢复返回 AgentOffline：auto_pending 随即为空，core/managed 仍保留 A。
        let req_a_retry1 = RequestId::new();
        inner.automatic_pair_pending.lock().await.insert(
            req_a_retry1,
            AutomaticPairTarget {
                pairing_code: None,
                session_id: sid_gap,
                resume_token: Some("old-A-gap".to_owned()),
                binding_epoch: Some(5),
            },
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_a_retry1,
                connection: None,
                connection_resume_token: None,
                error: Some("offline".to_owned()),
                error_code: Some(PairingErrorCode::AgentOffline),
            }),
        )
        .await;
        assert!(inner.automatic_pair_pending.lock().await.is_empty());
        // 下次重试前（此时无 auto_pending！），同 sid 新码 B 取消后回包：必须保留在 deferred_orphan_releases。
        let req_b_gap = RequestId::new();
        inner
            .abandoned_pair_requests
            .lock()
            .await
            .insert(req_b_gap, 91);
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_b_gap,
                connection: Some(test_connection(sid_gap, ConnectionState::Online)),
                connection_resume_token: Some("new-B-gap".to_owned()),
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(outgoing.try_recv().is_err());
        assert!(
            inner
                .deferred_orphan_releases
                .lock()
                .unwrap()
                .contains_key(&(sid_gap, "new-B-gap".to_owned())),
            "AgentOffline 重试间隔无 auto_pending 时，被旧代次遮挡的新门户孤儿 B 必须持续保留"
        );
        // 即使在下次重试前因 Human/NativeAi 加入收到 ConnectionUpdated(Online)，
        // 生产 send_recoverable_pairings 仍必须核验旧凭据并在终态清理后立即释放孤儿 B。
        handle_wire_message(
            &inner,
            WireMessage::ConnectionUpdated(test_connection(sid_gap, ConnectionState::Online)),
        )
        .await;
        assert_eq!(
            inner
                .core
                .lock()
                .await
                .get_connection(sid_gap)
                .expect("旧 A 仍在本地 core 中")
                .state,
            ConnectionState::Online
        );
        let recovery_sender = inner
            .transport
            .lock()
            .await
            .as_ref()
            .unwrap()
            .sender
            .clone();
        assert!(send_recoverable_pairings(&inner, &recovery_sender).await);
        let WireMessage::PairRequest(retry_a_req) = outgoing.try_recv().unwrap() else {
            panic!(
                "收到 ConnectionUpdated(Online) 后，存在同代遮挡孤儿时 send_recoverable_pairings 仍必须核验旧 A"
            );
        };
        assert_eq!(retry_a_req.expected_session_id, Some(sid_gap));
        assert_eq!(
            retry_a_req.connection_resume_token.as_deref(),
            Some("old-A-gap")
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: retry_a_req.request_id,
                connection: None,
                connection_resume_token: None,
                error: Some("revoked".to_owned()),
                error_code: Some(PairingErrorCode::AccessRevoked),
            }),
        )
        .await;
        let WireMessage::ReleaseSessionRequest(release_b_gap) = outgoing.try_recv().unwrap() else {
            panic!("旧 A 终态失败清理后必须立即释放重试间隔期滞留的新门户孤儿 B");
        };
        assert_eq!(release_b_gap.session_id, sid_gap);
        assert!(inner.deferred_orphan_releases.lock().unwrap().is_empty());
        assert!(
            inner
                .release_pending
                .lock()
                .await
                .contains_key(&release_b_gap.request_id),
            "常态孤儿释放也必须先按 request_id 登记回执表"
        );
        assert!(
            inner
                .unacked_orphan_releases
                .lock()
                .unwrap()
                .contains_key(&release_b_gap.request_id)
        );
        handle_wire_message(
            &inner,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: release_b_gap.request_id,
                session_id: sid_gap,
                released: true,
                error: None,
            }),
        )
        .await;
        assert!(inner.release_pending.lock().await.is_empty());
        assert!(inner.unacked_orphan_releases.lock().unwrap().is_empty());

        // 2. 旧关闭首包 CloseConnection 防误伤：旧 A 快照后同 sid 换绑 B（或 B 在途），
        // 首包必须等待在途 B 结算并按代次跳过，0 条 CloseConnection / ReleaseSessionRequest 发往线缆。
        let sid_close1 = SessionId::new();
        inner
            .core
            .lock()
            .await
            .upsert_connection(test_connection(sid_close1, ConnectionState::Online));
        inner
            .session_binding_epochs
            .lock()
            .unwrap()
            .insert(sid_close1, 30);
        let expected_old_a = snapshot_expected_binding(&inner, sid_close1).await;
        let req_rebind_b = RequestId::new();
        let (tx_rb, rx_rb) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_rebind_b,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("147-258-369").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(91),
                sender: tx_rb,
            },
        );
        let client_close1 = RelayClient {
            inner: inner.clone(),
        };
        let start_close_task = tokio::spawn(async move {
            client_close1
                .start_close_connection_for_binding(
                    sid_close1,
                    &expected_old_a,
                    Instant::now() + TokioDuration::from_secs(2),
                )
                .await
        });
        tokio::time::sleep(TokioDuration::from_millis(20)).await;
        assert!(
            outgoing.try_recv().is_err(),
            "有先发在途配对 B 时，旧关闭首包 CloseConnection 必须等待 B 结算"
        );
        handle_wire_message(
            &inner,
            WireMessage::PairResult(PairResult {
                request_id: req_rebind_b,
                connection: Some(test_connection(sid_close1, ConnectionState::Online)),
                connection_resume_token: None,
                error: None,
                error_code: None,
            }),
        )
        .await;
        assert!(rx_rb.await.unwrap().connection.is_some());
        assert!(
            start_close_task.await.unwrap().unwrap().is_none(),
            "B 换绑成功后，旧 A 的 CloseConnection 首包必须作废返回 None"
        );
        assert!(
            outgoing.try_recv().is_err(),
            "首包作废后绝不得向 Relay/Agent 发送 CloseConnection 误关 B 的终端与串口"
        );

        // 3. 取消回包与关停交错：读循环已取 is_closing=false 并卡在 core，此时丢弃 rx 并启动 shutdown，
        // 放开 core 后取消孤儿绝不裸发，必须移交关停任务登记 release_pending 并等真实回执后才停传输。
        let inner_cancel_sd = transport_test_inner();
        let (tx_csd, mut outgoing_csd) = mpsc::unbounded_channel();
        let (tcp_tx_csd, _tcp_rx_csd) = mpsc::channel(8);
        *inner_cancel_sd.transport.lock().await = Some(ActiveTransport {
            generation: 101,
            sender: tx_csd,
            tcp_sender: tcp_tx_csd,
        });
        set_connected(&inner_cancel_sd.connected, true);
        let req_csd = RequestId::new();
        let (tx_rcsd, rx_rcsd) = oneshot::channel();
        inner_cancel_sd.pair_pending.lock().await.insert(
            req_csd,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("963-852-741").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() + TokioDuration::from_secs(20),
                last_sent_generation: Some(101),
                sender: tx_rcsd,
            },
        );
        let sid_csd = SessionId::new();
        let core_guard = inner_cancel_sd.core.lock().await;
        let reader_csd = inner_cancel_sd.clone();
        let reader_csd_task = tokio::spawn(async move {
            handle_wire_message(
                &reader_csd,
                WireMessage::PairResult(PairResult {
                    request_id: req_csd,
                    connection: Some(test_connection(sid_csd, ConnectionState::Online)),
                    connection_resume_token: Some("cancel-sd-tok".to_owned()),
                    error: None,
                    error_code: None,
                }),
            )
            .await;
        });
        for _ in 0..50 {
            if inner_cancel_sd.pair_pending.lock().await.is_empty()
                && inner_cancel_sd.handling_pair_results.load(Ordering::SeqCst) == 1
            {
                break;
            }
            tokio::time::sleep(TokioDuration::from_millis(5)).await;
        }
        drop(rx_rcsd);
        let client_csd = RelayClient {
            inner: inner_cancel_sd.clone(),
        };
        let sd_csd_task =
            tokio::spawn(async move { client_csd.shutdown(TokioDuration::from_secs(2)).await });
        tokio::time::sleep(TokioDuration::from_millis(20)).await;
        assert!(!*inner_cancel_sd.shutdown.borrow());
        drop(core_guard);
        reader_csd_task.await.unwrap();
        let WireMessage::ReleaseSessionRequest(release_csd) =
            timeout(TokioDuration::from_secs(1), outgoing_csd.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("取消孤儿遇并发关停必须发送受跟踪的释放请求");
        };
        assert_eq!(release_csd.session_id, sid_csd);
        assert!(
            inner_cancel_sd
                .release_pending
                .lock()
                .await
                .contains_key(&release_csd.request_id),
            "取消孤儿在关停期必须登记 release_pending 并等待真实回执，绝不得裸发"
        );
        assert!(
            !*inner_cancel_sd.shutdown.borrow(),
            "收到真实 ReleaseSessionResult 前绝不得提前取消 writer 停传输"
        );
        handle_wire_message(
            &inner_cancel_sd,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: release_csd.request_id,
                session_id: sid_csd,
                released: true,
                error: None,
            }),
        )
        .await;
        assert_eq!(sd_csd_task.await.unwrap(), 1);
        assert!(*inner_cancel_sd.shutdown.borrow());

        // 4. PendingPairRequest 超期后，即使后台重放或首次发包执行也不得再把过期请求发往线缆。
        let req_expired = RequestId::new();
        let (tx_exp, _rx_exp) = oneshot::channel();
        inner.pair_pending.lock().await.insert(
            req_expired,
            PendingPairRequest {
                expected_agent_id: None,
                pairing_code: AccessCode::parse("159-753-486").unwrap(),
                excluded_sessions: BTreeSet::new(),
                deadline: Instant::now() - TokioDuration::from_secs(1),
                last_sent_generation: None,
                sender: tx_exp,
            },
        );
        let transport_sender = inner
            .transport
            .lock()
            .await
            .as_ref()
            .unwrap()
            .sender
            .clone();
        assert!(send_pending_pairings(&inner, &transport_sender, 91).await);
        assert!(
            outgoing.try_recv().is_err(),
            "超过单项 deadline 的配对请求绝不得再发往线缆兑换"
        );
        inner.pair_pending.lock().await.remove(&req_expired);

        // 5. 异代非强制显式释放不得透传旧 A 的取消/失败结果：取消旧 A 后新 B 必须亲自发包拿回执。
        let inner_iso = transport_test_inner();
        let (tx_iso, mut outgoing_iso) = mpsc::unbounded_channel();
        let (tcp_tx_iso, _tcp_rx_iso) = mpsc::channel(8);
        *inner_iso.transport.lock().await = Some(ActiveTransport {
            generation: 111,
            sender: tx_iso,
            tcp_sender: tcp_tx_iso,
        });
        set_connected(&inner_iso.connected, true);
        let sid_iso = SessionId::new();
        inner_iso
            .core
            .lock()
            .await
            .upsert_connection(test_connection(sid_iso, ConnectionState::Online));
        inner_iso
            .session_binding_epochs
            .lock()
            .unwrap()
            .insert(sid_iso, 2);
        let gate_iso = inner_iso.wire_pair_release_gate.lock().await;
        let old_a_iso = inner_iso.clone();
        let task_old_a = tokio::spawn(async move {
            release_session_until_deadline_with_token(
                &old_a_iso,
                sid_iso,
                Instant::now() + TokioDuration::from_secs(2),
                ExpectedBinding {
                    epoch: Some(1),
                    managed_token: None,
                    force_send: false,
                },
            )
            .await
        });
        for _ in 0..50 {
            if inner_iso
                .in_flight_releases
                .lock()
                .await
                .contains_key(&sid_iso)
            {
                break;
            }
            tokio::time::sleep(TokioDuration::from_millis(5)).await;
        }
        let new_b_iso = inner_iso.clone();
        let task_new_b = tokio::spawn(async move {
            release_session_until_deadline_with_token(
                &new_b_iso,
                sid_iso,
                Instant::now() + TokioDuration::from_secs(2),
                ExpectedBinding {
                    epoch: Some(2),
                    managed_token: None,
                    force_send: false,
                },
            )
            .await
        });
        tokio::time::sleep(TokioDuration::from_millis(15)).await;
        task_old_a.abort();
        let _ = task_old_a.await;
        drop(gate_iso);
        let WireMessage::ReleaseSessionRequest(release_iso_b) =
            timeout(TokioDuration::from_secs(1), outgoing_iso.recv())
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("旧 A 取消失败不得透传给异代新 B，新 B 必须自行发送 ReleaseSessionRequest");
        };
        assert_eq!(release_iso_b.session_id, sid_iso);
        handle_wire_message(
            &inner_iso,
            WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: release_iso_b.request_id,
                session_id: sid_iso,
                released: true,
                error: None,
            }),
        )
        .await;
        task_new_b.await.unwrap().unwrap();
        assert!(inner_iso.in_flight_releases.lock().await.is_empty());
    }

    struct GatedSlowWriter<W> {
        inner: W,
        gate: Option<oneshot::Receiver<()>>,
    }

    impl<W: AsyncWrite + Unpin> AsyncWrite for GatedSlowWriter<W> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if let Some(gate) = self.gate.as_mut() {
                match std::pin::Pin::new(gate).poll(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(_) => self.gate = None,
                }
            }
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn round7_reverse_orphan_flush_shutdown_and_slow_writer_waits_for_receipt() {
        // 反向锁顺序 + 真实慢 writer：已转入 abandoned 的成功回包先进入 flush 拿 gate 等 core，
        // 此时启动 shutdown 卡在 gate 尚未置 closing；放开 core 后 flush 登记回执表并入队释放帧，
        // 关停接手后必须等慢 writer 真实刷出并收到 Relay 回执后才停传输。
        let inner = transport_test_inner();
        let (controller_stream, mut relay_stream) = tokio::io::duplex(16 * 1024);
        let (controller_read, controller_write) = tokio::io::split(controller_stream);
        let (allow_write_tx, allow_write_rx) = oneshot::channel();
        let slow_writer = GatedSlowWriter {
            inner: controller_write,
            gate: Some(allow_write_rx),
        };
        let (wire_tx, wire_rx) = mpsc::unbounded_channel();
        let (tcp_tx, tcp_rx) = mpsc::channel(8);
        *inner.transport.lock().await = Some(ActiveTransport {
            generation: 121,
            sender: wire_tx,
            tcp_sender: tcp_tx,
        });
        set_connected(&inner.connected, true);
        let io_inner = inner.clone();
        let io_task = tokio::spawn(async move {
            run_transport_io(io_inner, controller_read, slow_writer, wire_rx, tcp_rx).await
        });

        let req_rev = RequestId::new();
        let sid_rev = SessionId::new();
        inner
            .abandoned_pair_requests
            .lock()
            .await
            .insert(req_rev, 121);
        let core_guard = inner.core.lock().await;
        let reader_inner = inner.clone();
        let flush_reader_task = tokio::spawn(async move {
            handle_wire_message(
                &reader_inner,
                WireMessage::PairResult(PairResult {
                    request_id: req_rev,
                    connection: Some(test_connection(sid_rev, ConnectionState::Online)),
                    connection_resume_token: Some("rev-orphan-tok".to_owned()),
                    error: None,
                    error_code: None,
                }),
            )
            .await;
        });
        // 等待 flush 先拿到 wire_pair_release_gate 并停在 core 锁前。
        for _ in 0..100 {
            if inner
                .deferred_orphan_releases
                .lock()
                .unwrap()
                .contains_key(&(sid_rev, "rev-orphan-tok".to_owned()))
                && inner.wire_pair_release_gate.try_lock().is_err()
            {
                break;
            }
            tokio::time::sleep(TokioDuration::from_millis(5)).await;
        }
        assert!(
            inner.wire_pair_release_gate.try_lock().is_err(),
            "flush 必须先持有 wire_pair_release_gate 再触发并发 shutdown"
        );
        let client = RelayClient {
            inner: inner.clone(),
        };
        let shutdown_task =
            tokio::spawn(async move { client.shutdown(TokioDuration::from_secs(2)).await });
        tokio::time::sleep(TokioDuration::from_millis(20)).await;
        assert!(
            !inner.closing.load(Ordering::Acquire),
            "shutdown 卡在 gate 期间尚未发布 closing"
        );
        // 放开 core：flush 清表并同步登记 release_pending + unacked_orphan_releases 后入队释放帧。
        drop(core_guard);
        flush_reader_task.await.unwrap();
        // 慢 writer 仍然阻塞，shutdown 接手未确认孤儿后绝不得提前取消 writer 停传输。
        tokio::time::sleep(TokioDuration::from_millis(40)).await;
        assert!(
            !*inner.shutdown.borrow(),
            "慢 writer 尚未刷出并收到回执前，shutdown 绝不得提前停止传输"
        );
        assert!(!io_task.is_finished());
        assert_eq!(inner.release_pending.lock().await.len(), 1);
        // 放行慢 writer，在真实对端读取线缆上的 ReleaseSessionRequest。
        let _ = allow_write_tx.send(());
        let WireMessage::ReleaseSessionRequest(wire_rel) =
            timeout(TokioDuration::from_secs(1), read_frame(&mut relay_stream))
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("慢 writer 放行后必须真实写出已登记的孤儿 ReleaseSessionRequest");
        };
        assert_eq!(wire_rel.session_id, sid_rev);
        assert!(!*inner.shutdown.borrow());
        // 对端回写 ReleaseSessionResult：关停收到真实回执后计入释放数并正常停传输。
        write_frame(
            &mut relay_stream,
            &WireMessage::ReleaseSessionResult(ReleaseSessionResult {
                request_id: wire_rel.request_id,
                session_id: sid_rev,
                released: true,
                error: None,
            }),
        )
        .await
        .unwrap();
        assert_eq!(shutdown_task.await.unwrap(), 1);
        assert!(*inner.shutdown.borrow());
        assert!(io_task.await.unwrap().is_ok());
        assert!(inner.release_pending.lock().await.is_empty());
        assert!(inner.unacked_orphan_releases.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn round7_public_pair_returns_timeout_promptly_while_abandoned_lock_contended() {
        // 公开 pair() 接口在 abandoned_pair_requests 锁被持续占用跨过 20 秒截止时，
        // 必须立刻返回 Timeout 并将清理交由 PairPendingGuard 异步完成，不得尾部无界阻塞。
        let inner = transport_test_inner();
        let (wire_tx, mut outgoing) = mpsc::unbounded_channel();
        let (tcp_tx, _tcp_rx) = mpsc::channel(8);
        *inner.transport.lock().await = Some(ActiveTransport {
            generation: 131,
            sender: wire_tx,
            tcp_sender: tcp_tx,
        });
        set_connected(&inner.connected, true);
        let abandoned_guard = inner.abandoned_pair_requests.lock().await;
        let client = RelayClient {
            inner: inner.clone(),
        };
        let pair_task =
            tokio::spawn(
                async move { client.pair(AccessCode::parse("246-813-579").unwrap()).await },
            );
        tokio::task::yield_now().await;
        tokio::time::advance(TokioDuration::from_secs(19)).await;
        tokio::task::yield_now().await;
        assert!(!pair_task.is_finished());
        tokio::time::advance(TokioDuration::from_secs(2)).await;
        for _ in 0..10 {
            if pair_task.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            pair_task.is_finished(),
            "跨越 20 秒截止后即使 abandoned_pair_requests 锁仍被占用，pair() 也必须立即返回 Timeout"
        );
        assert!(matches!(
            pair_task.await.unwrap(),
            Err(ApplicationError::Timeout)
        ));
        assert!(
            outgoing.try_recv().is_err(),
            "超时前未能发包的过期配对请求绝不得发往线缆"
        );
        // 放开锁后，PairPendingGuard::drop 派生的异步清理应立即移除 pair_pending 条目。
        drop(abandoned_guard);
        for _ in 0..20 {
            if inner.pair_pending.lock().await.is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(inner.pair_pending.lock().await.is_empty());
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
