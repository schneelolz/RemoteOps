use chrono::{DateTime, Utc};
use remoteops_domain::{
    AccessCode, AgentBootId, AgentInstanceId, ApprovalId, ApprovalState, CapabilitySet,
    ConnectionDescriptor, ControllerInstanceId, ControllerOwnerId, EnvironmentProfile, EventSource,
    PermissionMode, RemoteEvent, RemoteOperation, RequestId, SessionId,
};
use serde::{Deserialize, Serialize};

/// 当前线协议版本。
pub const PROTOCOL_VERSION: u16 = 20;
/// 长控制码和宿主业务扩展使用的显式协商版本。
pub const BRIDGE_PROTOCOL_VERSION: u16 = 22;
/// 仅用于已显式启用测试控制码的 Agent，旧 Relay 会在登记前拒绝。
pub const TEST_PAIRING_AGENT_PROTOCOL_VERSION: u16 = 21;
/// 保留启动边界语义的旧版交互客户协议。
pub const LEGACY_PROTOCOL_VERSION: u16 = 17;

/// 判断 Relay 是否能够读取该客户端的握手。
#[must_use]
pub const fn supports_protocol_version(version: u16) -> bool {
    version == PROTOCOL_VERSION
        || version == BRIDGE_PROTOCOL_VERSION
        || version == 19
        || version == 18
        || version == LEGACY_PROTOCOL_VERSION
}

/// Agent 控制码签发模式。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingMode {
    /// 每次启动由 Relay 签发 UUID v4 长控制码。
    LongPerBoot,
    /// 旧版交互 Agent 每次启动签发控制码。
    #[default]
    AutoPerBoot,
    /// 受管 Agent 由授权门户按需签发一次性邀请。
    ManagedOnDemand,
    /// 双轨受管模式：保留受管登记用于门户按需发码，同时签发原生控制码供直连 MCP 与人工桌面使用。
    HybridManaged,
    /// 无法识别的模式必须拒绝。
    #[serde(other)]
    Unknown,
}

impl PairingMode {
    /// 是否需要携带并校验受管部署登记凭据。
    #[must_use]
    pub const fn uses_managed_enrollment(self) -> bool {
        matches!(self, Self::ManagedOnDemand | Self::HybridManaged)
    }

    /// 是否在启动时由 Relay 签发原生配对控制码。
    #[must_use]
    pub const fn issues_native_code(self) -> bool {
        matches!(
            self,
            Self::AutoPerBoot | Self::LongPerBoot | Self::HybridManaged
        )
    }
}

/// 受管 Agent 部署时获得的身份凭据，不得写入公开上下文。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ManagedAgentEnrollment {
    /// 授权门户中稳定的目标标识。
    pub target_id: String,
    /// 部署凭据，只用于 Relay 注册认证。
    pub token: String,
}

impl std::fmt::Debug for ManagedAgentEnrollment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedAgentEnrollment")
            .field("target_id", &self.target_id)
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Controller 的受信任调用身份。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControllerKind {
    /// 由人工直接操作的控制端。
    Human,
    /// 由 AI 工具调用的控制端。
    Ai,
}

impl ControllerKind {
    /// 返回进入策略和审计层的可信来源。
    #[must_use]
    pub const fn event_source(self) -> EventSource {
        match self {
            Self::Human => EventSource::Human,
            Self::Ai => EventSource::Ai,
        }
    }
}

/// Agent 建立传输连接时的身份和能力声明。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentHello {
    /// 协议版本。
    pub protocol_version: u16,
    /// 跨进程启动保留的 Agent 安装实例标识。
    pub agent_instance_id: AgentInstanceId,
    /// 本次运行标识；同一进程断线重连时保持不变。
    pub boot_id: AgentBootId,
    /// 可选测试密钥摘要，用于查找已认证设备的测试租约。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_key_fingerprint: Option<String>,
    /// 当前启动的产品上下文；协议17客户可不提供。
    #[serde(default)]
    pub target_context: Option<remoteops_domain::TargetContext>,
    /// 控制码签发模式；缺省保持旧版每次启动签发。
    #[serde(default)]
    pub pairing_mode: PairingMode,
    /// 受管部署认证信息，不得出现在配对结果和普通日志。
    #[serde(default)]
    pub managed_enrollment: Option<ManagedAgentEnrollment>,
    /// Relay 上次签发的恢复令牌。
    pub resume_token: Option<String>,
    /// Agent 主机名。
    pub hostname: String,
    /// 操作系统说明。
    pub operating_system: String,
    /// 当前启用能力。
    pub capabilities: CapabilitySet,
    /// 启动后自动采集的脱敏环境画像。
    pub environment: EnvironmentProfile,
    /// 当前 Agent 进程用于 SSH 密码端到端加密的 HPKE 公钥。
    pub credential_encryption_public_key: String,
    /// 当前 HPKE 公钥的 SHA-256 标识。
    pub credential_encryption_key_id: String,
    /// Agent 主机的高置信度 MAC 地址；无法可靠判断时为空。
    #[serde(default)]
    pub mac_address: Option<String>,
    /// 能否接收大小写通用的九位字母数字短码；旧 Agent 缺省使用数字码。
    #[serde(default)]
    pub supports_mixed_pairing_code: bool,
    /// 是否支持由 Relay 管理员远程请求 Agent 优雅退出。
    #[serde(default)]
    pub supports_agent_shutdown: bool,
}

impl std::fmt::Debug for AgentHello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentHello")
            .field("protocol_version", &self.protocol_version)
            .field("agent_instance_id", &self.agent_instance_id)
            .field("boot_id", &self.boot_id)
            .field("test_key_fingerprint", &self.test_key_fingerprint)
            .field("target_context", &self.target_context)
            .field("pairing_mode", &self.pairing_mode)
            .field("managed_enrollment", &self.managed_enrollment)
            .field(
                "resume_token",
                &self.resume_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("hostname", &self.hostname)
            .field("operating_system", &self.operating_system)
            .field("capabilities", &self.capabilities)
            .field("environment", &self.environment)
            .field(
                "credential_encryption_public_key",
                &self.credential_encryption_public_key,
            )
            .field(
                "credential_encryption_key_id",
                &self.credential_encryption_key_id,
            )
            .field("mac_address", &self.mac_address)
            .field(
                "supports_mixed_pairing_code",
                &self.supports_mixed_pairing_code,
            )
            .field("supports_agent_shutdown", &self.supports_agent_shutdown)
            .finish()
    }
}

/// Controller 建立传输连接时的身份声明。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ControllerHello {
    /// 协议版本。
    pub protocol_version: u16,
    /// 控制端实例标识。
    pub controller_instance_id: ControllerInstanceId,
    /// Human 与 AI Controller 共同使用的稳定 Owner 标识。
    pub owner_id: ControllerOwnerId,
    /// Relay 配置中对应的控制端身份。
    pub kind: ControllerKind,
    /// Relay 独立配置的控制端认证令牌。
    pub auth_token: String,
    /// Controller 所在计算机名；旧客户端未提供时为空。
    #[serde(default)]
    pub hostname: Option<String>,
    /// Controller 主机的高置信度 MAC 地址；旧客户端未提供时为空。
    #[serde(default)]
    pub mac_address: Option<String>,
}

impl std::fmt::Debug for ControllerHello {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControllerHello")
            .field("protocol_version", &self.protocol_version)
            .field("controller_instance_id", &self.controller_instance_id)
            .field("owner_id", &self.owner_id)
            .field("kind", &self.kind)
            .field("auth_token", &"[REDACTED]")
            .field("hostname", &self.hostname)
            .field("mac_address", &self.mac_address)
            .finish()
    }
}

/// Relay 维护的 `RemoteOps` 全局操作指引。内容仅提供模型上下文，不授予权限。
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct GlobalGuide {
    /// 内容修订号，空内容也有稳定修订号。
    #[serde(default)]
    pub revision: u64,
    /// UTF-8 Markdown 正文，最多由 Relay 侧限制为 32 KiB。
    #[serde(default)]
    pub markdown: String,
    /// 最近一次成功更新的时间。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<DateTime<Utc>>,
}

/// 客户端发出的第一条消息。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum ClientHello {
    /// Agent 客户端。
    Agent(AgentHello),
    /// Controller 客户端。
    Controller(ControllerHello),
}

/// Relay 接受 Agent 后颁发的信息。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentWelcome {
    /// 已发布组件的版本目录，旧 Relay 可以省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_catalog: Option<crate::release::ReleaseCatalog>,
    /// 当前 Relay 允许现场撤销本设备的 AI 配对；旧版本缺省关闭。
    #[serde(default)]
    pub allow_agent_ai_disconnect: bool,
    /// Relay 允许现场按绑定独立断开人工运维。
    #[serde(default)]
    pub allow_agent_human_disconnect: bool,
    /// Relay 已为本次启动启用测试控制码。
    #[serde(default)]
    pub test_key_accepted: bool,
    /// 租约有效期内不变的配对码。
    pub pairing_code: Option<AccessCode>,
    /// Relay 确认的控制码签发模式。
    #[serde(default)]
    pub pairing_mode: PairingMode,
    /// 受管目标标识；普通交互 Agent 为空。
    #[serde(default)]
    pub managed_target_id: Option<String>,
    /// 租约到期时间。
    pub lease_expires_at: DateTime<Utc>,
    /// 只用于恢复和传输鉴权的随机令牌。
    pub resume_token: String,
    /// 当前 Agent 传输连接的单调递增代次。
    pub connection_generation: u64,
    /// 心跳建议间隔。
    pub heartbeat_interval_seconds: u64,
}

impl std::fmt::Debug for AgentWelcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentWelcome")
            .field("release_catalog", &self.release_catalog)
            .field("allow_agent_ai_disconnect", &self.allow_agent_ai_disconnect)
            .field(
                "allow_agent_human_disconnect",
                &self.allow_agent_human_disconnect,
            )
            .field("test_key_accepted", &self.test_key_accepted)
            .field(
                "pairing_code",
                &self.pairing_code.as_ref().map(|_| "[REDACTED]"),
            )
            .field("pairing_mode", &self.pairing_mode)
            .field("managed_target_id", &self.managed_target_id)
            .field("lease_expires_at", &self.lease_expires_at)
            .field("resume_token", &"[REDACTED]")
            .field("connection_generation", &self.connection_generation)
            .field(
                "heartbeat_interval_seconds",
                &self.heartbeat_interval_seconds,
            )
            .finish()
    }
}

/// Agent 确认已经安全收到新的恢复令牌。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentWelcomeAck {
    /// 当前 Agent 传输连接代次。
    pub connection_generation: u64,
}

/// Relay 确认恢复令牌已经提交。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentResumeCommitted {
    /// 当前 Agent 传输连接代次。
    pub connection_generation: u64,
}

/// Agent 确认已经切换到 Relay 提交的恢复令牌。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentResumeCommitAck {
    /// 当前 Agent 传输连接代次。
    pub connection_generation: u64,
}

/// Relay 接受 Agent 心跳后通知新的租约到期时间。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentLeaseRenewed {
    /// 当前控制码租约到期时间。
    pub lease_expires_at: DateTime<Utc>,
}

/// Agent 本地用户更新当前进程的权限上限。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentPermissionModeChanged {
    /// Agent 本地选择的权限模式。
    pub permission_mode: PermissionMode,
}

/// MCP 在本机维护的会话控制模式，仅用于控制模式展示，不参与授权判断。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControllerControlMode {
    StepByStep,
    FullAccess,
    ReadOnly,
    ExternalApproval,
    Expired,
}

/// Controller 向 Relay 上报一个会话的本地控制模式。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ControllerControlModeUpdate {
    pub session_id: SessionId,
    pub mode: ControllerControlMode,
}

/// Relay 管理员请求 Agent 优雅退出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentShutdownRequest {
    pub request_id: RequestId,
    pub agent_instance_id: AgentInstanceId,
    pub connection_generation: u64,
    pub reason: String,
}

/// Agent 确认已开始优雅退出。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentShutdownResult {
    pub request_id: RequestId,
    pub agent_instance_id: AgentInstanceId,
    pub success: bool,
    pub message: String,
}

/// Controller 请求配对 Agent。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PairRequest {
    /// 请求标识。
    pub request_id: RequestId,
    /// 人工输入的控制码。
    pub pairing_code: Option<AccessCode>,
    /// 自动恢复时必须匹配的原会话；人工输入控制码时为空。
    pub expected_session_id: Option<SessionId>,
    /// 配对前必须匹配的设备身份。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_agent_id: Option<AgentInstanceId>,
    /// 自动恢复受管连接的高熵凭据；此时不再提交一次性控制码。
    #[serde(default)]
    pub connection_resume_token: Option<String>,
    /// Human 首次绑定或重新配对时请求的会话权限。
    pub permission_mode: PermissionMode,
}

impl std::fmt::Debug for PairRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PairRequest")
            .field("request_id", &self.request_id)
            .field(
                "pairing_code",
                &self.pairing_code.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expected_session_id", &self.expected_session_id)
            .field("expected_agent_id", &self.expected_agent_id)
            .field(
                "connection_resume_token",
                &self.connection_resume_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("permission_mode", &self.permission_mode)
            .finish()
    }
}

/// 配对失败的结构化原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairingErrorCode {
    /// 控制码不存在或已经过期，无法继续恢复。
    UnknownOrExpired,
    /// 原会话的 Agent 暂时离线，可以稍后重试。
    AgentOffline,
    /// 控制码当前指向另一个会话，必须重新人工配对。
    SessionMismatch,
    /// 原会话已经结束，必须重新人工配对。
    SessionEnded,
    /// 当前协议或目标模式不支持此操作。
    UnsupportedMode,
    /// 一次性邀请已经到期。
    InvitationExpired,
    /// 一次性邀请已经兑换。
    AlreadyRedeemed,
    /// 会话或受管访问权已被撤销。
    AccessRevoked,
    /// 配对被认证、权限或绑定策略拒绝。
    Rejected,
    /// 当前组件无法识别的失败原因，停止自动恢复。
    #[serde(other)]
    Unknown,
}

/// Relay 返回配对结果。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PairResult {
    /// 受管会话的高熵恢复凭据；仅交给发起配对的 Controller。
    #[serde(default)]
    pub connection_resume_token: Option<String>,
    /// 对应请求。
    pub request_id: RequestId,
    /// 配对成功后的连接；失败时为空。
    pub connection: Option<ConnectionDescriptor>,
    /// 失败时可展示的信息。
    pub error: Option<String>,
    /// 失败的结构化原因；成功时为空。
    pub error_code: Option<PairingErrorCode>,
}

impl std::fmt::Debug for PairResult {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PairResult")
            .field(
                "connection_resume_token",
                &self.connection_resume_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("request_id", &self.request_id)
            .field("connection", &self.connection)
            .field("error", &self.error)
            .field("error_code", &self.error_code)
            .finish()
    }
}

/// Controller 请求 Relay 释放当前实例持有的会话绑定。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReleaseSessionRequest {
    /// 请求标识。
    pub request_id: RequestId,
    /// 要释放的逻辑会话。
    pub session_id: SessionId,
}

/// Relay 返回会话释放结果。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReleaseSessionResult {
    /// 对应请求。
    pub request_id: RequestId,
    /// 请求释放的逻辑会话。
    pub session_id: SessionId,
    /// Relay 是否已经确认当前 Controller 不再持有该会话绑定。
    pub released: bool,
    /// 释放失败时可安全展示的信息。
    pub error: Option<String>,
}

/// Relay 向 Agent 声明当前唯一有权发送请求的 Controller 绑定。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ControllerBinding {
    /// Relay 核实本次配对的 MCP 安装与设备授权；旧 Relay 省略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_grant: Option<bool>,
    /// 绑定的逻辑会话。
    pub session_id: SessionId,
    /// Controller 实例标识。
    pub controller_instance_id: ControllerInstanceId,
    /// Relay 认证后的 Owner 标识。
    pub owner_id: ControllerOwnerId,
    /// Relay 已认证的 Controller 身份。
    pub controller_kind: ControllerKind,
    /// Relay 当前强制执行的会话权限。
    pub permission_mode: PermissionMode,
    /// Controller 上报的控制模式，仅供展示，不参与授权判断。
    #[serde(default)]
    pub controller_control_mode: Option<ControllerControlMode>,
    /// Relay 确认的会话授权；旧展示模式不作为授权依据。
    #[serde(default)]
    pub control_state: Option<crate::SessionControlState>,
    /// 只在 Relay 与 Agent 之间传输的随机绑定令牌。
    pub binding_token: String,
}

impl std::fmt::Debug for ControllerBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControllerBinding")
            .field("installation_grant", &self.installation_grant)
            .field("session_id", &self.session_id)
            .field("controller_instance_id", &self.controller_instance_id)
            .field("owner_id", &self.owner_id)
            .field("controller_kind", &self.controller_kind)
            .field("permission_mode", &self.permission_mode)
            .field("controller_control_mode", &self.controller_control_mode)
            .field("control_state", &self.control_state)
            .field("binding_token", &"[REDACTED]")
            .finish()
    }
}

/// Relay 对单次远程请求给出的可信授权声明。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct RelayAuthorization {
    /// Controller 实例标识。
    pub controller_instance_id: ControllerInstanceId,
    /// Relay 认证后的 Owner 标识。
    pub owner_id: ControllerOwnerId,
    /// Relay 已认证的 Controller 身份。
    pub controller_kind: ControllerKind,
    /// Relay 当前强制执行的会话权限。
    pub permission_mode: PermissionMode,
    /// 与 Agent 当前绑定完全匹配的随机令牌。
    pub binding_token: String,
    /// Relay 策略层确认的审批状态。
    pub approval: ApprovalState,
}

impl std::fmt::Debug for RelayAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayAuthorization")
            .field("controller_instance_id", &self.controller_instance_id)
            .field("owner_id", &self.owner_id)
            .field("controller_kind", &self.controller_kind)
            .field("permission_mode", &self.permission_mode)
            .field("binding_token", &"[REDACTED]")
            .field("approval", &self.approval)
            .finish()
    }
}

/// 只有 Relay 可以发往 Agent 的已授权远程请求。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuthorizedRemoteRequest {
    /// 已由 Relay 覆盖来源并规范化只读声明的请求。
    pub request: RemoteRequest,
    /// Relay 生成的可信授权声明。
    pub authorization: RelayAuthorization,
}

/// Controller 为一项精确操作申请人工审批。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    /// 本次申请的请求标识。
    pub request_id: RequestId,
    /// 目标会话。
    pub session_id: SessionId,
    /// 需要审批的完整操作。
    pub operation: RemoteOperation,
}

/// 已认证人工 Controller 对审批作出决定。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ApprovalDecision {
    /// 本次决定的请求标识。
    pub request_id: RequestId,
    /// 目标会话。
    pub session_id: SessionId,
    /// 必须与申请完全一致的操作。
    pub operation: RemoteOperation,
    /// Relay 签发的审批标识。
    pub approval_id: ApprovalId,
    /// 是否批准。
    pub approved: bool,
}

/// Relay 返回审批申请或决定的当前结果。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ApprovalResult {
    /// 对应申请或决定请求。
    pub request_id: RequestId,
    /// 目标会话。
    pub session_id: SessionId,
    /// 审批绑定的完整操作。
    pub operation: RemoteOperation,
    /// 不需要审批或申请失败时为空。
    pub approval_id: Option<ApprovalId>,
    /// Relay 保存的可信审批状态。
    pub state: ApprovalState,
    /// 可安全展示的原因。
    pub reason: String,
    /// 审批到期时间；不需要审批时为空。
    pub expires_at: Option<DateTime<Utc>>,
}

/// Controller 发往 Agent 的受控请求。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteRequest {
    /// 请求标识。
    pub request_id: RequestId,
    /// 不可变目标会话。
    pub session_id: SessionId,
    /// 来源。
    pub source: EventSource,
    /// 受策略约束的操作。
    pub operation: RemoteOperation,
    /// 已由人工批准的审批标识。
    pub approval_id: Option<ApprovalId>,
    /// 文件等二进制内容使用的 Base64 负载；Relay 不解析。
    pub payload_base64: Option<String>,
    /// 修改操作使用的精确绑定及授权依据。
    #[serde(default)]
    pub control_proof: Option<crate::ControlProof>,
}

/// Agent 完成一次请求后的结构化结果。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteResponse {
    /// 请求标识。
    pub request_id: RequestId,
    /// 目标会话。
    pub session_id: SessionId,
    /// 进程退出码。
    pub exit_code: Option<i32>,
    /// 成功摘要。
    pub summary: String,
    /// 稳定错误码。
    pub error_code: Option<String>,
    /// 下载文件等二进制结果使用的 Base64 负载。
    pub payload_base64: Option<String>,
    /// 结果文件的 SHA-256。
    pub sha256: Option<String>,
    /// 可选结构化明细。
    pub details: Option<serde_json::Value>,
}

/// TLS 连接上的完整消息集合。
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum WireMessage {
    /// 已配对控制链上的桌面生命周期和人工输入。
    Desktop(crate::desktop::DesktopEvent),
    /// 独立媒体 TLS 连接的首条消息。
    DesktopMedia(crate::desktop::Ticket),
    /// 已协商的 v2 数据和生命周期帧。
    TcpForwardV2(crate::tcp_forward::TcpForwardFrame),
    /// 当前绑定的只读 TCP 策略查询。
    TcpForwardPolicyRequest {
        request_id: RequestId,
        session_id: SessionId,
    },
    /// 仅返回本绑定可见的策略和申请步骤。
    TcpForwardPolicyResponse {
        request_id: RequestId,
        snapshot: Option<crate::tcp_forward::TcpForwardPolicySnapshot>,
        error: Option<String>,
    },
    /// Relay 向 Agent 传递已校验操作及固定目标规则。
    TcpForwardAuthorized {
        authorized: AuthorizedRemoteRequest,
        rules: Vec<crate::tcp_forward::TcpForwardRule>,
    },
    /// Agent 确认已完成本次绑定的本地默认权限核对。
    ControlInitializationComplete { state: crate::SessionControlState },
    /// Controller 请求创建一个固定目标的持续 TCP 转发。
    TcpForwardOpen {
        request_id: RequestId,
        session_id: SessionId,
        target_host: String,
        target_port: u16,
        max_connections: u16,
    },
    /// Relay/Agent 返回持续转发创建结果。
    TcpForwardOpened {
        request_id: RequestId,
        forward_id: RequestId,
        connection_id: Option<RequestId>,
        session_id: SessionId,
        target_host: String,
        target_port: u16,
        error: Option<String>,
    },
    /// 持续转发的数据帧。数据大小由各端在解码前限制。
    TcpForwardData {
        forward_id: RequestId,
        connection_id: RequestId,
        data_base64: String,
        eof: bool,
    },
    /// 关闭转发或其中一个本地连接。
    TcpForwardClose {
        forward_id: RequestId,
        connection_id: Option<RequestId>,
        reason: String,
    },
    /// Controller 请求重新读取 Relay 侧的全局操作指引。
    GlobalGuideRequest { request_id: RequestId },
    /// Relay 返回全局操作指引或脱敏错误。
    GlobalGuideResponse {
        request_id: RequestId,
        guide: Option<GlobalGuide>,
        error: Option<String>,
    },
    /// 工具中心能力声明，仅向协议 19 及以上连接发送。
    ToolCenterCapabilities { schema_version: u16 },
    /// 与目标会话无关的工具管理请求，外层执行独立安装权限校验。
    ToolCenterRequest {
        request_id: String,
        request: serde_json::Value,
    },
    /// 工具管理确认；请求不会在断线后自动重放。
    ToolCenterResponse {
        request_id: String,
        response: serde_json::Value,
    },
    /// 工具中心主动问题反馈请求（独立于工具管理权限，仅需已认证 AI 控制端）。
    ToolFeedbackRequest {
        request_id: String,
        feedback: serde_json::Value,
    },
    /// 工具中心主动问题反馈回执。
    ToolFeedbackResponse {
        request_id: String,
        response: serde_json::Value,
    },
    /// 中继权威工具目录及开关快照。
    ToolCatalog { catalog: serde_json::Value },
    /// Agent 确认实际应用的目录修订号。
    ToolCatalogApplied {
        revision: u64,
        error: Option<String>,
    },
    /// 每次请求一块包；下一个 offset 是对上一块的确认。
    ToolPackageRequest {
        request_id: String,
        sha256: String,
        offset: u64,
    },
    /// 有界包数据，最多 256 KiB；错误说明不得包含外链签名。
    ToolPackageChunk {
        request_id: String,
        offset: u64,
        data_base64: String,
        eof: bool,
        error: Option<String>,
    },
    /// 查询或变更共享授权。
    ControlStateRequest(crate::ControlStateRequest),
    /// 共享授权查询或变更的确认。
    ControlStateResult(crate::ControlStateResult),
    /// Relay 推送有效授权快照。
    ControlStateUpdated(crate::SessionControlState),
    /// 第一条角色声明消息。
    Hello(ClientHello),
    /// Agent 注册成功。
    AgentWelcome(AgentWelcome),
    /// Agent 确认收到新的恢复令牌。
    AgentWelcomeAck(AgentWelcomeAck),
    /// Relay 确认恢复令牌已经提交。
    AgentResumeCommitted(AgentResumeCommitted),
    /// Agent 确认已切换到提交后的恢复令牌。
    AgentResumeCommitAck(AgentResumeCommitAck),
    /// Relay 通知 Agent 心跳续租后的新到期时间。
    AgentLeaseRenewed(AgentLeaseRenewed),
    /// Controller 连接就绪。
    ControllerWelcome {
        /// Relay 当前发布的版本目录。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        release_catalog: Option<crate::release::ReleaseCatalog>,
        /// Relay 支持在配对前核对目标设备身份。
        #[serde(default)]
        test_pairing_supported: bool,
        /// 长授权码和宿主业务扩展版本，缺省时禁止发送新增能力。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bridge_protocol_version: Option<u16>,
        /// 持续转发扩展版本，缺省时禁止发送新转发消息。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tcp_forward_version: Option<u16>,
        /// 桌面传输扩展，旧 Relay 缺省关闭。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        desktop_version: Option<u16>,
        /// Relay 当前协议版本。
        protocol_version: u16,
        /// 可选资源工具协议版本，缺省表示 Relay 不支持。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resource_tools_schema_version: Option<u16>,
        /// 独立工具中心管理能力；缺省表示需要升级 Relay。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_center_schema_version: Option<u16>,
        /// 工具中心主动问题反馈能力；缺省表示旧 Relay 暂不支持。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_feedback_schema_version: Option<u16>,
        /// Relay 维护的产品级操作指引，旧客户端可忽略。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        global_guide: Option<GlobalGuide>,
    },
    /// Controller 请求配对。
    PairRequest(PairRequest),
    /// Relay 返回配对结果。
    PairResult(PairResult),
    /// Controller 请求释放当前实例持有的会话绑定。
    ReleaseSessionRequest(ReleaseSessionRequest),
    /// Relay 确认会话绑定已经释放。
    ReleaseSessionResult(ReleaseSessionResult),
    /// Controller 申请精确操作审批。
    ApprovalRequest(ApprovalRequest),
    /// 已认证人工 Controller 作出审批决定。
    ApprovalDecision(ApprovalDecision),
    /// Relay 返回审批状态。
    ApprovalResult(ApprovalResult),
    /// Agent 或 Controller 心跳。
    Heartbeat {
        /// 发送时间。
        sent_at: DateTime<Utc>,
        /// Controller 本地会话控制模式；Agent 心跳保持为空。
        #[serde(default)]
        controller_modes: Vec<ControllerControlModeUpdate>,
    },
    /// Agent 通知 Relay 本地用户选择的权限模式。
    AgentPermissionModeChanged(AgentPermissionModeChanged),
    /// Relay 确认心跳。
    HeartbeatAck {
        /// Relay 时间。
        received_at: DateTime<Utc>,
    },
    /// Controller 发出的远程请求。
    RemoteRequest(RemoteRequest),
    /// Relay 验证并授权后发往 Agent 的远程请求。
    AuthorizedRemoteRequest(AuthorizedRemoteRequest),
    /// Agent 返回的结构化结果。
    RemoteResponse(RemoteResponse),
    /// Agent、Relay 或 Controller 发出的统一事件。
    RemoteEvent(RemoteEvent),
    /// Relay 通知连接状态变化。
    ConnectionUpdated(ConnectionDescriptor),
    /// Relay 通知 Controller 该会话已被释放或由同 Owner 的新实例接管。
    ConnectionRemoved {
        /// 已移除的逻辑会话。
        session_id: SessionId,
        /// 可安全展示的移除原因。
        reason: String,
    },
    /// Relay 向 Agent 声明当前唯一 Controller 绑定。
    ControllerBinding(ControllerBinding),
    /// Relay 向 Agent 撤销 Controller 绑定。
    ControllerBindingRevoked {
        /// 被撤销的逻辑会话。
        session_id: SessionId,
        /// 被撤销的绑定令牌。
        binding_token: String,
    },
    /// Relay 管理员请求 Agent 优雅退出。
    AgentShutdownRequest(AgentShutdownRequest),
    /// Agent 返回优雅退出请求的确认。
    AgentShutdownResult(AgentShutdownResult),
    /// 对端发生协议或业务错误。
    Error {
        /// 稳定错误码。
        code: String,
        /// 可安全展示的信息。
        message: String,
        /// 可选关联请求。
        request_id: Option<RequestId>,
    },
}

impl std::fmt::Debug for WireMessage {
    #[allow(clippy::too_many_lines)]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Desktop(value) => f.debug_tuple("Desktop").field(value).finish(),
            Self::DesktopMedia(value) => f.debug_tuple("DesktopMedia").field(value).finish(),
            Self::TcpForwardV2(value) => f.debug_tuple("TcpForwardV2").field(value).finish(),
            Self::TcpForwardPolicyRequest {
                request_id,
                session_id,
            } => f
                .debug_struct("TcpForwardPolicyRequest")
                .field("request_id", request_id)
                .field("session_id", session_id)
                .finish(),
            Self::TcpForwardPolicyResponse {
                request_id,
                snapshot,
                error,
            } => f
                .debug_struct("TcpForwardPolicyResponse")
                .field("request_id", request_id)
                .field("snapshot", snapshot)
                .field("error", error)
                .finish(),
            Self::TcpForwardAuthorized { authorized, rules } => f
                .debug_struct("TcpForwardAuthorized")
                .field("authorized", authorized)
                .field("rules", rules)
                .finish(),
            Self::ControlInitializationComplete { state } => f
                .debug_struct("ControlInitializationComplete")
                .field("state", state)
                .finish(),
            Self::TcpForwardOpen {
                request_id,
                session_id,
                target_host,
                target_port,
                max_connections,
            } => f
                .debug_struct("TcpForwardOpen")
                .field("request_id", request_id)
                .field("session_id", session_id)
                .field("target_host", target_host)
                .field("target_port", target_port)
                .field("max_connections", max_connections)
                .finish(),
            Self::TcpForwardOpened {
                request_id,
                forward_id,
                connection_id,
                session_id,
                target_host,
                target_port,
                error,
            } => f
                .debug_struct("TcpForwardOpened")
                .field("request_id", request_id)
                .field("forward_id", forward_id)
                .field("connection_id", connection_id)
                .field("session_id", session_id)
                .field("target_host", target_host)
                .field("target_port", target_port)
                .field("error", error)
                .finish(),
            Self::TcpForwardData {
                forward_id,
                connection_id,
                data_base64,
                eof,
            } => f
                .debug_struct("TcpForwardData")
                .field("forward_id", forward_id)
                .field("connection_id", connection_id)
                .field("data_base64", data_base64)
                .field("eof", eof)
                .finish(),
            Self::TcpForwardClose {
                forward_id,
                connection_id,
                reason,
            } => f
                .debug_struct("TcpForwardClose")
                .field("forward_id", forward_id)
                .field("connection_id", connection_id)
                .field("reason", reason)
                .finish(),
            Self::GlobalGuideRequest { request_id } => f
                .debug_struct("GlobalGuideRequest")
                .field("request_id", request_id)
                .finish(),
            Self::GlobalGuideResponse {
                request_id,
                guide,
                error,
            } => f
                .debug_struct("GlobalGuideResponse")
                .field("request_id", request_id)
                .field("guide", guide)
                .field("error", error)
                .finish(),
            Self::ToolCenterCapabilities { schema_version } => f
                .debug_struct("ToolCenterCapabilities")
                .field("schema_version", schema_version)
                .finish(),
            Self::ToolCenterRequest {
                request_id,
                request,
            } => f
                .debug_struct("ToolCenterRequest")
                .field("request_id", request_id)
                .field("request", request)
                .finish(),
            Self::ToolCenterResponse {
                request_id,
                response,
            } => f
                .debug_struct("ToolCenterResponse")
                .field("request_id", request_id)
                .field("response", response)
                .finish(),
            Self::ToolFeedbackRequest {
                request_id,
                feedback,
            } => f
                .debug_struct("ToolFeedbackRequest")
                .field("request_id", request_id)
                .field("feedback", feedback)
                .finish(),
            Self::ToolFeedbackResponse {
                request_id,
                response,
            } => f
                .debug_struct("ToolFeedbackResponse")
                .field("request_id", request_id)
                .field("response", response)
                .finish(),
            Self::ToolCatalog { catalog } => f
                .debug_struct("ToolCatalog")
                .field("catalog", catalog)
                .finish(),
            Self::ToolCatalogApplied { revision, error } => f
                .debug_struct("ToolCatalogApplied")
                .field("revision", revision)
                .field("error", error)
                .finish(),
            Self::ToolPackageRequest {
                request_id,
                sha256,
                offset,
            } => f
                .debug_struct("ToolPackageRequest")
                .field("request_id", request_id)
                .field("sha256", sha256)
                .field("offset", offset)
                .finish(),
            Self::ToolPackageChunk {
                request_id,
                offset,
                data_base64,
                eof,
                error,
            } => f
                .debug_struct("ToolPackageChunk")
                .field("request_id", request_id)
                .field("offset", offset)
                .field("data_base64", data_base64)
                .field("eof", eof)
                .field("error", error)
                .finish(),
            Self::ControlStateRequest(value) => {
                f.debug_tuple("ControlStateRequest").field(value).finish()
            }
            Self::ControlStateResult(value) => {
                f.debug_tuple("ControlStateResult").field(value).finish()
            }
            Self::ControlStateUpdated(value) => {
                f.debug_tuple("ControlStateUpdated").field(value).finish()
            }
            Self::Hello(value) => f.debug_tuple("Hello").field(value).finish(),
            Self::AgentWelcome(value) => f.debug_tuple("AgentWelcome").field(value).finish(),
            Self::AgentWelcomeAck(value) => f.debug_tuple("AgentWelcomeAck").field(value).finish(),
            Self::AgentResumeCommitted(value) => {
                f.debug_tuple("AgentResumeCommitted").field(value).finish()
            }
            Self::AgentResumeCommitAck(value) => {
                f.debug_tuple("AgentResumeCommitAck").field(value).finish()
            }
            Self::AgentLeaseRenewed(value) => {
                f.debug_tuple("AgentLeaseRenewed").field(value).finish()
            }
            Self::ControllerWelcome {
                release_catalog,
                test_pairing_supported,
                bridge_protocol_version,
                tcp_forward_version,
                desktop_version,
                protocol_version,
                resource_tools_schema_version,
                tool_center_schema_version,
                tool_feedback_schema_version,
                global_guide,
            } => f
                .debug_struct("ControllerWelcome")
                .field("release_catalog", release_catalog)
                .field("test_pairing_supported", test_pairing_supported)
                .field("bridge_protocol_version", bridge_protocol_version)
                .field("tcp_forward_version", tcp_forward_version)
                .field("desktop_version", desktop_version)
                .field("protocol_version", protocol_version)
                .field(
                    "resource_tools_schema_version",
                    resource_tools_schema_version,
                )
                .field("tool_center_schema_version", tool_center_schema_version)
                .field("tool_feedback_schema_version", tool_feedback_schema_version)
                .field("global_guide", global_guide)
                .finish(),
            Self::PairRequest(value) => f.debug_tuple("PairRequest").field(value).finish(),
            Self::PairResult(value) => f.debug_tuple("PairResult").field(value).finish(),
            Self::ReleaseSessionRequest(value) => {
                f.debug_tuple("ReleaseSessionRequest").field(value).finish()
            }
            Self::ReleaseSessionResult(value) => {
                f.debug_tuple("ReleaseSessionResult").field(value).finish()
            }
            Self::ApprovalRequest(value) => f.debug_tuple("ApprovalRequest").field(value).finish(),
            Self::ApprovalDecision(value) => {
                f.debug_tuple("ApprovalDecision").field(value).finish()
            }
            Self::ApprovalResult(value) => f.debug_tuple("ApprovalResult").field(value).finish(),
            Self::Heartbeat {
                sent_at,
                controller_modes,
            } => f
                .debug_struct("Heartbeat")
                .field("sent_at", sent_at)
                .field("controller_modes", controller_modes)
                .finish(),
            Self::AgentPermissionModeChanged(value) => f
                .debug_tuple("AgentPermissionModeChanged")
                .field(value)
                .finish(),
            Self::HeartbeatAck { received_at } => f
                .debug_struct("HeartbeatAck")
                .field("received_at", received_at)
                .finish(),
            Self::RemoteRequest(value) => f.debug_tuple("RemoteRequest").field(value).finish(),
            Self::AuthorizedRemoteRequest(value) => f
                .debug_tuple("AuthorizedRemoteRequest")
                .field(value)
                .finish(),
            Self::RemoteResponse(value) => f.debug_tuple("RemoteResponse").field(value).finish(),
            Self::RemoteEvent(value) => f.debug_tuple("RemoteEvent").field(value).finish(),
            Self::ConnectionUpdated(value) => {
                f.debug_tuple("ConnectionUpdated").field(value).finish()
            }
            Self::ConnectionRemoved { session_id, reason } => f
                .debug_struct("ConnectionRemoved")
                .field("session_id", session_id)
                .field("reason", reason)
                .finish(),
            Self::ControllerBinding(value) => {
                f.debug_tuple("ControllerBinding").field(value).finish()
            }
            Self::ControllerBindingRevoked {
                session_id,
                binding_token: _,
            } => f
                .debug_struct("ControllerBindingRevoked")
                .field("session_id", session_id)
                .field("binding_token", &"[REDACTED]")
                .finish(),
            Self::AgentShutdownRequest(value) => {
                f.debug_tuple("AgentShutdownRequest").field(value).finish()
            }
            Self::AgentShutdownResult(value) => {
                f.debug_tuple("AgentShutdownResult").field(value).finish()
            }
            Self::Error {
                code,
                message,
                request_id,
            } => f
                .debug_struct("Error")
                .field("code", code)
                .field("message", message)
                .field("request_id", request_id)
                .finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn pairing_wire_debug_redacts_invitation_and_connection_credentials() {
        let code = "738291604";
        let secret = "test-managed-resume-secret-must-not-enter-debug";
        let request = WireMessage::PairRequest(PairRequest {
            expected_agent_id: None,
            request_id: RequestId::new(),
            pairing_code: Some(AccessCode::parse(code).unwrap()),
            expected_session_id: None,
            connection_resume_token: Some(secret.to_owned()),
            permission_mode: PermissionMode::ReadOnly,
        });
        let result = WireMessage::PairResult(PairResult {
            request_id: RequestId::new(),
            connection: None,
            connection_resume_token: Some(secret.to_owned()),
            error: None,
            error_code: None,
        });
        for message in [request, result] {
            let debug = format!("{message:?}");
            assert!(!debug.contains(secret));
            assert!(!debug.contains(code));
            assert!(!debug.contains("738-291-604"));
            assert!(debug.contains("[REDACTED]"));
            let json = serde_json::to_string(&message).unwrap();
            assert!(
                json.contains(secret),
                "脱敏只影响Debug，不改变必需的线协议凭据"
            );
            assert_eq!(serde_json::from_str::<WireMessage>(&json).unwrap(), message);
        }
    }

    #[test]
    fn resource_welcome_is_optional_for_legacy_controllers() {
        #[derive(serde::Deserialize)]
        struct OldWelcome {
            protocol_version: u16,
        }
        let legacy =
            serde_json::json!({"type":"controller_welcome", "payload":{"protocol_version":18}});
        let decoded: WireMessage = serde_json::from_value(legacy.clone()).unwrap();
        assert!(matches!(
            decoded,
            WireMessage::ControllerWelcome {
                resource_tools_schema_version: None,
                tool_center_schema_version: None,
                ..
            }
        ));
        let mut current = legacy;
        current["payload"]["resource_tools_schema_version"] = 1.into();
        let decoded: WireMessage = serde_json::from_value(current).unwrap();
        assert!(matches!(
            decoded,
            WireMessage::ControllerWelcome {
                resource_tools_schema_version: Some(1),
                tool_center_schema_version: None,
                ..
            }
        ));
        // 老控制器忽略新增字段，既有事件类型不因资源扩展而变化。
        let old: OldWelcome =
            serde_json::from_value(serde_json::to_value(decoded).unwrap()["payload"].clone())
                .unwrap();
        assert_eq!(old.protocol_version, 18);
    }

    #[test]
    fn global_guide_round_trips_and_old_welcome_defaults_to_empty() {
        let guide = GlobalGuide {
            revision: 3,
            markdown: "# RemoteOps\n按 Relay 指引执行".into(),
            updated_at: Some(chrono::Utc::now()),
        };
        let message = WireMessage::ControllerWelcome {
            test_pairing_supported: false,
            bridge_protocol_version: None,
            tcp_forward_version: Some(2),
            desktop_version: None,
            protocol_version: PROTOCOL_VERSION,
            resource_tools_schema_version: Some(1),
            tool_center_schema_version: Some(1),
            tool_feedback_schema_version: Some(1),
            release_catalog: None,
            global_guide: Some(guide.clone()),
        };
        let decoded: WireMessage =
            serde_json::from_slice(&serde_json::to_vec(&message).unwrap()).unwrap();
        assert!(
            matches!(decoded, WireMessage::ControllerWelcome { global_guide: Some(value), .. } if value == guide)
        );
        let legacy = serde_json::json!({
            "type": "controller_welcome",
            "payload": {"protocol_version": PROTOCOL_VERSION}
        });
        let decoded: WireMessage = serde_json::from_value(legacy).unwrap();
        assert!(matches!(
            decoded,
            WireMessage::ControllerWelcome {
                global_guide: None,
                tool_feedback_schema_version: None,
                ..
            }
        ));

        let feedback_req = WireMessage::ToolFeedbackRequest {
            request_id: "fb-1".into(),
            feedback: serde_json::json!({"tool_id": "db-query", "version": "1.0.0"}),
        };
        let decoded_req: WireMessage =
            serde_json::from_slice(&serde_json::to_vec(&feedback_req).unwrap()).unwrap();
        assert_eq!(decoded_req, feedback_req);

        let feedback_resp = WireMessage::ToolFeedbackResponse {
            request_id: "fb-1".into(),
            response: serde_json::json!({"accepted": true}),
        };
        let decoded_resp: WireMessage =
            serde_json::from_slice(&serde_json::to_vec(&feedback_resp).unwrap()).unwrap();
        assert_eq!(decoded_resp, feedback_resp);
    }

    #[test]
    fn current_and_legacy_protocols_have_explicit_modes_and_optional_codes() {
        assert!(super::supports_protocol_version(18));
        assert!(super::supports_protocol_version(17));
        assert!(!super::supports_protocol_version(16));
        let mode: super::PairingMode = serde_json::from_str("\"future_mode\"").unwrap();
        assert_eq!(mode, super::PairingMode::Unknown);
        let enrollment = super::ManagedAgentEnrollment {
            target_id: "service-a".into(),
            token: "do-not-print-this-token".into(),
        };
        assert!(!format!("{enrollment:?}").contains(&enrollment.token));
        let value = serde_json::to_value(super::AgentWelcome {
            release_catalog: None,
            allow_agent_ai_disconnect: false,
            allow_agent_human_disconnect: false,
            test_key_accepted: false,
            pairing_code: None,
            pairing_mode: super::PairingMode::ManagedOnDemand,
            managed_target_id: Some("service-a".into()),
            lease_expires_at: chrono::Utc::now(),
            resume_token: "test-resume".into(),
            connection_generation: 1,
            heartbeat_interval_seconds: 15,
        })
        .unwrap();
        assert!(value["pairing_code"].is_null());
        assert_eq!(value["pairing_mode"], "managed_on_demand");
    }

    use remoteops_domain::{ApprovalState, SessionId, ShellKind};

    use super::*;

    #[test]
    fn controller_binding_modes_round_trip_and_legacy_defaults_to_none() {
        let mut binding = ControllerBinding {
            installation_grant: None,
            session_id: SessionId::new(),
            controller_instance_id: ControllerInstanceId::new(),
            owner_id: ControllerOwnerId::new(),
            controller_kind: ControllerKind::Ai,
            permission_mode: PermissionMode::ApprovalRequired,
            controller_control_mode: None,
            control_state: None,
            binding_token: "binding-token".to_owned(),
        };
        for mode in [
            None,
            Some(ControllerControlMode::StepByStep),
            Some(ControllerControlMode::FullAccess),
            Some(ControllerControlMode::ReadOnly),
            Some(ControllerControlMode::ExternalApproval),
            Some(ControllerControlMode::Expired),
        ] {
            binding.controller_control_mode = mode;
            let message = WireMessage::ControllerBinding(binding.clone());
            let json = serde_json::to_vec(&message).expect("绑定应可编码");
            let decoded: WireMessage = serde_json::from_slice(&json).expect("绑定应可解码");
            assert_eq!(decoded, message);
        }
        let mut legacy = serde_json::to_value(&binding).expect("绑定应可编码");
        legacy
            .as_object_mut()
            .unwrap()
            .remove("controller_control_mode");
        let decoded: ControllerBinding = serde_json::from_value(legacy).expect("旧绑定应兼容");
        assert_eq!(decoded.controller_control_mode, None);
    }

    #[test]
    fn remote_request_round_trips_json() {
        let request = WireMessage::RemoteRequest(RemoteRequest {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            source: EventSource::Ai,
            operation: RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Get-ComputerInfo".to_owned(),
                readonly: true,
                timeout_secs: None,
            },
            approval_id: None,
            payload_base64: None,
            control_proof: None,
        });

        let json = serde_json::to_vec(&request).expect("协议消息应可编码");
        let decoded: WireMessage = serde_json::from_slice(&json).expect("协议消息应可解码");

        assert_eq!(decoded, request);
    }

    #[test]
    fn authorized_request_round_trips_json() {
        let controller_instance_id = ControllerInstanceId::new();
        let owner_id = ControllerOwnerId::new();
        let request = RemoteRequest {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            source: EventSource::Ai,
            operation: RemoteOperation::TestPort {
                host: "127.0.0.1".to_owned(),
                port: 22,
            },
            approval_id: None,
            payload_base64: None,
            control_proof: None,
        };
        let message = WireMessage::AuthorizedRemoteRequest(AuthorizedRemoteRequest {
            request,
            authorization: RelayAuthorization {
                controller_instance_id,
                owner_id,
                controller_kind: ControllerKind::Ai,
                permission_mode: PermissionMode::ApprovalRequired,
                binding_token: "binding-token".to_owned(),
                approval: ApprovalState::NotRequired,
            },
        });

        let json = serde_json::to_vec(&message).expect("授权消息应可编码");
        let decoded: WireMessage = serde_json::from_slice(&json).expect("授权消息应可解码");

        assert_eq!(decoded, message);
    }

    #[test]
    fn agent_lease_renewed_round_trips_json() {
        let message = WireMessage::AgentLeaseRenewed(AgentLeaseRenewed {
            lease_expires_at: Utc::now(),
        });
        let json = serde_json::to_vec(&message).expect("续租消息应可编码");
        let decoded: WireMessage = serde_json::from_slice(&json).expect("续租消息应可解码");
        assert_eq!(decoded, message);
    }

    #[test]
    fn legacy_heartbeat_defaults_controller_modes_to_empty() {
        let json = serde_json::json!({
            "type": "heartbeat",
            "payload": { "sent_at": Utc::now() }
        });
        let decoded: WireMessage = serde_json::from_value(json).expect("旧心跳应保持兼容");
        assert!(matches!(
            decoded,
            WireMessage::Heartbeat { controller_modes, .. } if controller_modes.is_empty()
        ));
    }

    #[test]
    fn agent_shutdown_messages_round_trip_json() {
        let agent_instance_id = AgentInstanceId::new();
        let request_id = RequestId::new();
        let request = WireMessage::AgentShutdownRequest(AgentShutdownRequest {
            request_id,
            agent_instance_id,
            connection_generation: 7,
            reason: "管理测试".to_owned(),
        });
        let encoded = serde_json::to_vec(&request).expect("关闭请求应可编码");
        assert_eq!(
            serde_json::from_slice::<WireMessage>(&encoded).expect("关闭请求应可解码"),
            request
        );

        let result = WireMessage::AgentShutdownResult(AgentShutdownResult {
            request_id,
            agent_instance_id,
            success: true,
            message: "已退出".to_owned(),
        });
        let encoded = serde_json::to_vec(&result).expect("关闭结果应可编码");
        assert_eq!(
            serde_json::from_slice::<WireMessage>(&encoded).expect("关闭结果应可解码"),
            result
        );
    }

    #[test]
    fn legacy_secret_field_is_discarded_and_never_forwarded() {
        let request = RemoteRequest {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            source: EventSource::Ai,
            operation: RemoteOperation::ListProcesses,
            approval_id: None,
            payload_base64: None,
            control_proof: None,
        };
        let mut value = serde_json::to_value(&request).expect("请求应可编码");
        value.as_object_mut().expect("请求应为 JSON 对象").insert(
            "secret".to_owned(),
            serde_json::Value::String("must-not-be-forwarded".to_owned()),
        );

        let decoded: RemoteRequest = serde_json::from_value(value).expect("旧请求应保持兼容");
        let forwarded = serde_json::to_string(&decoded).expect("请求应可重新编码");

        assert!(!forwarded.contains("secret"));
        assert!(!forwarded.contains("must-not-be-forwarded"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn wire_and_credential_structs_redact_tokens_in_debug() {
        let resume_secret = "resume-secret-token-must-not-leak";
        let auth_secret = "auth-secret-token-must-not-leak";
        let welcome_resume = "welcome-resume-secret-must-not-leak";
        let binding_secret = "binding-secret-token-must-not-leak";
        let authz_binding = "authz-binding-secret-must-not-leak";
        let revoked_binding = "revoked-binding-secret-must-not-leak";

        let agent_hello = AgentHello {
            protocol_version: PROTOCOL_VERSION,
            agent_instance_id: AgentInstanceId::new(),
            boot_id: AgentBootId::new(),
            test_key_fingerprint: None,
            target_context: None,
            pairing_mode: PairingMode::AutoPerBoot,
            managed_enrollment: None,
            resume_token: Some(resume_secret.to_owned()),
            hostname: "lab-host".to_owned(),
            operating_system: "Windows".to_owned(),
            capabilities: CapabilitySet::default(),
            environment: EnvironmentProfile::empty(),
            credential_encryption_public_key: String::new(),
            credential_encryption_key_id: String::new(),
            mac_address: None,
            supports_mixed_pairing_code: true,
            supports_agent_shutdown: true,
        };
        let controller_hello = ControllerHello {
            protocol_version: PROTOCOL_VERSION,
            controller_instance_id: ControllerInstanceId::new(),
            owner_id: ControllerOwnerId::new(),
            kind: ControllerKind::Ai,
            auth_token: auth_secret.to_owned(),
            hostname: None,
            mac_address: None,
        };
        let agent_welcome = AgentWelcome {
            release_catalog: None,
            allow_agent_ai_disconnect: false,
            allow_agent_human_disconnect: false,
            test_key_accepted: false,
            pairing_code: Some(AccessCode::parse("738291604").unwrap()),
            pairing_mode: PairingMode::AutoPerBoot,
            managed_target_id: None,
            lease_expires_at: Utc::now(),
            resume_token: welcome_resume.to_owned(),
            connection_generation: 1,
            heartbeat_interval_seconds: 15,
        };
        let controller_binding = ControllerBinding {
            installation_grant: None,
            session_id: SessionId::new(),
            controller_instance_id: ControllerInstanceId::new(),
            owner_id: ControllerOwnerId::new(),
            controller_kind: ControllerKind::Ai,
            permission_mode: PermissionMode::ApprovalRequired,
            controller_control_mode: None,
            control_state: None,
            binding_token: binding_secret.to_owned(),
        };
        let relay_auth = RelayAuthorization {
            controller_instance_id: ControllerInstanceId::new(),
            owner_id: ControllerOwnerId::new(),
            controller_kind: ControllerKind::Ai,
            permission_mode: PermissionMode::ApprovalRequired,
            binding_token: authz_binding.to_owned(),
            approval: ApprovalState::NotRequired,
        };
        let authorized_request = AuthorizedRemoteRequest {
            request: RemoteRequest {
                request_id: RequestId::new(),
                session_id: SessionId::new(),
                source: EventSource::Ai,
                operation: RemoteOperation::ListProcesses,
                approval_id: None,
                payload_base64: None,
                control_proof: None,
            },
            authorization: relay_auth.clone(),
        };

        let messages = [
            WireMessage::Hello(ClientHello::Agent(agent_hello.clone())),
            WireMessage::Hello(ClientHello::Controller(controller_hello.clone())),
            WireMessage::AgentWelcome(agent_welcome.clone()),
            WireMessage::ControllerBinding(controller_binding.clone()),
            WireMessage::AuthorizedRemoteRequest(authorized_request),
            WireMessage::ControllerBindingRevoked {
                session_id: SessionId::new(),
                binding_token: revoked_binding.to_owned(),
            },
        ];

        let all_secrets = [
            resume_secret,
            auth_secret,
            welcome_resume,
            binding_secret,
            authz_binding,
            revoked_binding,
            "738291604",
            "738-291-604",
        ];

        for debug in [
            format!("{agent_hello:?}"),
            format!("{controller_hello:?}"),
            format!("{agent_welcome:?}"),
            format!("{controller_binding:?}"),
            format!("{relay_auth:?}"),
        ]
        .into_iter()
        .chain(messages.iter().map(|message| format!("{message:?}")))
        {
            for secret in all_secrets {
                assert!(
                    !debug.contains(secret),
                    "Debug 输出不得包含敏感凭据 {secret}：{debug}"
                );
            }
            assert!(debug.contains("[REDACTED]"));
        }

        // 确保线协议 JSON 序列化不受 Debug 脱敏影响。
        for message in messages {
            let encoded = serde_json::to_vec(&message).expect("消息应可序列化");
            let decoded: WireMessage = serde_json::from_slice(&encoded).expect("消息应可反序列化");
            assert_eq!(decoded, message);
        }
    }
}
