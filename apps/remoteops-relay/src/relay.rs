#[path = "relay_control.rs"]
mod control;
#[path = "relay_desktop.rs"]
mod desktop;
#[path = "relay_portal.rs"]
mod portal_access;
#[path = "relay_tcp_forward.rs"]
mod tcp;
#[path = "relay_tools.rs"]
mod tools;
#[path = "relay_visual_context.rs"]
mod visual_context;
use control::broadcast_control_state;
#[cfg(test)]
use control::refresh_control_state;
use remoteops_protocol::{
    ControlBasis, ControlSource, ControlStateRequest, ControlStateResult, SessionControlState,
};

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::OpenOptions,
    io::Write,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, anyhow, bail};
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use chrono::{DateTime, Duration, Utc};
use rand::Rng;
use remoteops_domain::{
    AccessCode, AgentBootId, AgentInstanceId, ApprovalId, ApprovalState, ConnectionDescriptor,
    ConnectionState, ControllerInstanceId, ControllerOwnerId, EventSource, PairingLease,
    PermissionMode, RemoteOperation, RequestId, SessionId, SessionRole,
};
use remoteops_enrollment_store::{EnrollmentStore, StoreError};
use remoteops_policy::{DefaultPolicy, PolicyDecision, RiskLevel, approval_operations_match};
use remoteops_portal::PortalStore;
use remoteops_protocol::{
    AgentHello, AgentLeaseRenewed, AgentResumeCommitted, AgentWelcome, ApprovalDecision,
    ApprovalRequest, ApprovalResult, AuthorizedRemoteRequest, ClientHello, ControllerBinding,
    ControllerControlMode, ControllerControlModeUpdate, ControllerHello, ControllerKind,
    GlobalGuide, PROTOCOL_VERSION, PairRequest, PairResult, PairingErrorCode, PairingMode,
    RelayAuthorization, ReleaseSessionRequest, ReleaseSessionResult, RemoteRequest, RemoteResponse,
    WireMessage, read_frame, read_frame_with_limit, write_frame,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Mutex, Notify, mpsc, oneshot},
    time,
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::admin::{
    AdminActionOutcome, AdminAgent, AdminController, AdminControllerBinding, AdminIdentity,
    AdminOverview, AdminSession, AdminSnapshot,
};

const OUTBOUND_QUEUE_CAPACITY: usize = 256;
const CLIENT_HELLO_TIMEOUT: time::Duration = time::Duration::from_secs(10);
const CLIENT_HELLO_MAX_FRAME_SIZE: usize = 256 * 1024;
const AGENT_READ_IDLE_TIMEOUT: time::Duration = time::Duration::from_secs(90);
const CONTROLLER_IDLE_TIMEOUT: time::Duration = time::Duration::from_secs(45);
/// 受管门户连接失联后的默认恢复宽限期（秒）。
pub(crate) const DEFAULT_PORTAL_DISCONNECT_GRACE_SECONDS: u64 = 90;
/// 生产允许配置的最小门户断线宽限期（秒），须覆盖客户端 45 秒心跳看门狗及重连握手。
pub(crate) const MIN_PORTAL_DISCONNECT_GRACE_SECONDS: u64 = 60;
/// 生产允许配置的最大门户断线宽限期（秒）。
pub(crate) const MAX_PORTAL_DISCONNECT_GRACE_SECONDS: u64 = 600;
const AGENT_WELCOME_ACK_TIMEOUT: Duration = Duration::seconds(30);
const AGENT_REGISTRATION_WINDOW: time::Duration = time::Duration::from_mins(1);
const MAX_NEW_AGENT_REGISTRATIONS_PER_IP_PER_MINUTE: usize = 60;
const MAX_AGENT_REGISTRATION_LIMIT_PEERS: usize = 2_048;
const MAX_REGISTERED_AGENTS: usize = 1024;
const TEST_PAIRING_RETENTION: Duration = Duration::hours(2);
const UNPAIRED_AGENT_RETENTION: Duration = Duration::hours(24);
const MAX_AUDIT_EVENTS: usize = 1_000;
// 未完成令牌交接时限制连续启动次数，防止退役标识无限积累。
const MAX_UNCONFIRMED_BOOTS: usize = 64;

/// 有界出站队列。队列耗尽表示客户端持续消费过慢，连接任务会主动结束。
#[derive(Clone)]
struct Sender {
    channel: mpsc::Sender<WireMessage>,
    slow_consumer: Arc<Notify>,
}

impl Sender {
    fn send(&self, message: WireMessage) -> Result<(), ()> {
        match self.channel.try_send(message) {
            Ok(()) => Ok(()),
            Err(error) => {
                if matches!(error, mpsc::error::TrySendError::Full(_)) {
                    self.slow_consumer.notify_one();
                }
                Err(())
            }
        }
    }
}

fn outbound_channel() -> (Sender, mpsc::Receiver<WireMessage>, Arc<Notify>) {
    let (channel, receiver) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
    let slow_consumer = Arc::new(Notify::new());
    (
        Sender {
            channel,
            slow_consumer: slow_consumer.clone(),
        },
        receiver,
        slow_consumer,
    )
}

async fn read_client_hello<R>(
    reader: &mut R,
    timeout: time::Duration,
) -> anyhow::Result<WireMessage>
where
    R: AsyncRead + Unpin,
{
    time::timeout(
        timeout,
        read_frame_with_limit(reader, CLIENT_HELLO_MAX_FRAME_SIZE),
    )
    .await
    .context("等待客户端 Hello 超时")?
    .context("读取客户端 Hello 失败")
}

#[derive(Clone)]
// 握手确认、在线及历史启动状态是互相独立的持久事实。
#[allow(clippy::struct_excessive_bools)]
struct AgentRecord {
    // 单条 Agent 连接的实时报备，不写入握手或持久化状态。
    visual_context: visual_context::VisualContext,
    hello: AgentHello,
    lease: PairingLease,
    test_pairing: Option<TestPairingLease>,
    resume_token: Option<String>,
    previous_resume_token: Option<PreviousResumeToken>,
    pending_resume: Option<PendingResume>,
    managed_target_id: Option<String>,
    // 旧格式尚未确认启动边界，首次认证恢复时必须轮换会话。
    legacy_boot: bool,
    // 恢复令牌容错窗口内禁止旧启动重新抢占当前身份。
    retired_boots: BTreeSet<AgentBootId>,
    connection_generation: u64,
    ready: bool,
    session_id: SessionId,
    sender: Option<Sender>,
    last_seen: DateTime<Utc>,
    /// 最近一次确认写入状态文件的租约截止时间。
    persisted_lease_expires_at: DateTime<Utc>,
    /// 是否至少成功建立过一次 Controller 配对。
    ever_paired: bool,
    /// 在线租约是否已经过期；恢复身份仍保留等待有效令牌重连。
    lease_expired: bool,
    /// Agent 本地用户选择的会话级权限，不持久化。
    permission_mode: PermissionMode,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct TestPairingLease {
    fingerprint: String,
    code: AccessCode,
    expires_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum PreviousResumeToken {
    Absent,
    Token(String),
}

#[derive(Clone)]
struct PendingResume {
    token: String,
    authenticated_token: Option<String>,
}

struct ControllerRecord {
    protocol_version: u16,
    peer_ip: Option<std::net::IpAddr>,
    /// Durable MCP credential; legacy token connections have no installation.
    installation_id: Option<Uuid>,
    sender: Sender,
    last_seen: time::Instant,
    sessions: BTreeSet<SessionId>,
    owner_id: ControllerOwnerId,
    kind: ControllerKind,
    connection_generation: u64,
    hostname: Option<String>,
    mac_address: Option<String>,
}

#[derive(Clone)]
struct SessionBinding {
    // 本次配对时核验的安装授权，不跨配对缓存。
    installation_grant: Option<bool>,
    controller_id: ControllerInstanceId,
    owner_id: ControllerOwnerId,
    controller_kind: ControllerKind,
    controller_generation: u64,
    /// 当前角色请求的最高权限，由 Agent 权限上限进一步裁剪。
    permission_mode: PermissionMode,
    binding_token: String,
    // MCP 本地控制模式，仅用于界面展示。
    controller_control_mode: Option<ControllerControlMode>,
    // Relay 权威授权，断线时清除且不持久化。
    control_state: Option<SessionControlState>,
}

/// 会话内的 3 个独立控制通道槽位：每个通道最多允许 1 个活跃连接且权限互相独立。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BindingSlot {
    /// 通道 1：RemoteOps 原生控制码（含测试码/长码）接入的 AI MCP 通道。
    NativeAi,
    /// 通道 2：OpsCenter 门户控制码接入的受管控制通道（WebAPI / MCP）。
    PortalAi,
    /// 通道 3：人工运维远程桌面通道。
    Human,
}

impl BindingSlot {
    pub(super) const AI_SLOTS: [Self; 2] = [Self::NativeAi, Self::PortalAi];

    pub(super) const fn is_ai(self) -> bool {
        matches!(self, Self::NativeAi | Self::PortalAi)
    }
}

/// 人工显式接管期间单个 AI 通道的挂起状态。
#[derive(Clone, Debug, Default)]
pub(super) enum TakeoverSuspension {
    /// 未被接管挂起；显式设置的只读状态不会被自动提权。
    #[default]
    None,
    /// 接管前处于非只读模式，解除接管后按快照恢复。
    Restorable(SessionControlState),
    /// 在人工接管期间新配对，解除接管后按基础权限恢复默认模式。
    PairedDuringTakeover,
}

#[derive(Default)]
struct SessionBindings {
    owner_id: Option<ControllerOwnerId>,
    /// Agent 本地用户选择的权限上限。
    agent_permission_mode: PermissionMode,
    /// 通道 3：人工运维远程桌面绑定。
    human: Option<SessionBinding>,
    /// 通道 1：原生控制码 AI MCP 绑定。
    ai: Option<SessionBinding>,
    /// 通道 2：OpsCenter 门户控制码绑定。
    portal_ai: Option<SessionBinding>,
    human_takeover: bool,
    // 桌面输入授权由当前媒体流持有，流关闭时独立释放。
    desktop_takeover: bool,
    // 人工显式接管期间暂停的原生 AI 会话级授权，解除接管后按当前有效性恢复。
    suspended_ai_control_state: TakeoverSuspension,
    // 人工显式接管期间暂停的门户 AI 会话级授权，与原生 AI 完全独立。
    suspended_portal_ai_control_state: TakeoverSuspension,
    // 人工交还后，AI 必须在本次绑定中取得一份新的现场观察。
    visual_handoff: VisualHandoff,
    managed_connection_id: Option<Uuid>,
}

#[derive(Default)]
enum VisualHandoff {
    #[default]
    Ready,
    ObserveAgain,
    Waiting(RequestId),
}

impl SessionBindings {
    fn taken_over(&self) -> bool {
        // 仅显式人工接管或急停才暂停 AI；远程桌面观察/键鼠控制不影响 MCP 权限。
        self.human_takeover
    }

    fn base_permission_mode_for_slot(&self, slot: BindingSlot) -> PermissionMode {
        self.get_slot(slot)
            .map_or(PermissionMode::ApprovalRequired, |binding| {
                minimum_permission_mode(binding.permission_mode, self.agent_permission_mode)
            })
    }

    fn permission_mode_for_slot(&self, slot: BindingSlot) -> PermissionMode {
        let permission_mode = self.base_permission_mode_for_slot(slot);
        if slot.is_ai() && self.taken_over() {
            PermissionMode::ReadOnly
        } else {
            permission_mode
        }
    }

    fn permission_mode(&self) -> PermissionMode {
        self.active_slot()
            .map_or(self.agent_permission_mode, |slot| {
                self.permission_mode_for_slot(slot)
            })
    }

    fn permission_mode_for(&self, kind: ControllerKind) -> PermissionMode {
        match kind {
            ControllerKind::Human => self.permission_mode_for_slot(BindingSlot::Human),
            ControllerKind::Ai => {
                let slot = if self.ai.is_some() {
                    BindingSlot::NativeAi
                } else {
                    BindingSlot::PortalAi
                };
                self.permission_mode_for_slot(slot)
            }
        }
    }

    fn active_slot(&self) -> Option<BindingSlot> {
        if self.taken_over() && self.human.is_some() {
            Some(BindingSlot::Human)
        } else if self.ai.is_some() {
            Some(BindingSlot::NativeAi)
        } else if self.portal_ai.is_some() {
            Some(BindingSlot::PortalAi)
        } else if self.human.is_some() {
            Some(BindingSlot::Human)
        } else {
            None
        }
    }

    fn role_for_slot(&self, slot: BindingSlot) -> SessionRole {
        match slot {
            BindingSlot::Human => SessionRole::HumanControl,
            BindingSlot::NativeAi | BindingSlot::PortalAi => {
                if self.permission_mode_for_slot(slot) == PermissionMode::ReadOnly {
                    SessionRole::AiReadOnly
                } else {
                    SessionRole::AiControl
                }
            }
        }
    }

    fn role(&self) -> SessionRole {
        self.active_slot()
            .map_or(SessionRole::HumanControl, |slot| self.role_for_slot(slot))
    }

    fn get_slot(&self, slot: BindingSlot) -> Option<&SessionBinding> {
        match slot {
            BindingSlot::Human => self.human.as_ref(),
            BindingSlot::NativeAi => self.ai.as_ref(),
            BindingSlot::PortalAi => self.portal_ai.as_ref(),
        }
    }

    fn get_slot_mut(&mut self, slot: BindingSlot) -> Option<&mut SessionBinding> {
        match slot {
            BindingSlot::Human => self.human.as_mut(),
            BindingSlot::NativeAi => self.ai.as_mut(),
            BindingSlot::PortalAi => self.portal_ai.as_mut(),
        }
    }

    fn suspended_state_mut(&mut self, slot: BindingSlot) -> Option<&mut TakeoverSuspension> {
        match slot {
            BindingSlot::NativeAi => Some(&mut self.suspended_ai_control_state),
            BindingSlot::PortalAi => Some(&mut self.suspended_portal_ai_control_state),
            BindingSlot::Human => None,
        }
    }

    fn slot_for_controller(
        &self,
        controller_id: ControllerInstanceId,
        controller_generation: u64,
    ) -> Option<BindingSlot> {
        self.all_with_slots().find_map(|(slot, binding)| {
            (binding.controller_id == controller_id
                && binding.controller_generation == controller_generation)
                .then_some(slot)
        })
    }

    fn slot_for_controller_id(&self, controller_id: ControllerInstanceId) -> Option<BindingSlot> {
        self.all_with_slots()
            .find_map(|(slot, binding)| (binding.controller_id == controller_id).then_some(slot))
    }

    fn get_owned(
        &self,
        kind: ControllerKind,
        controller_id: ControllerInstanceId,
        controller_generation: u64,
    ) -> Option<(BindingSlot, &SessionBinding)> {
        self.all_with_slots().find(|(_, binding)| {
            binding.controller_kind == kind
                && binding.controller_id == controller_id
                && binding.controller_generation == controller_generation
        })
    }

    fn insert_slot(&mut self, slot: BindingSlot, binding: SessionBinding) {
        match slot {
            BindingSlot::Human => self.human = Some(binding),
            BindingSlot::NativeAi => self.ai = Some(binding),
            BindingSlot::PortalAi => self.portal_ai = Some(binding),
        }
    }

    fn remove_slot(
        &mut self,
        slot: BindingSlot,
        controller_id: ControllerInstanceId,
        controller_generation: u64,
    ) -> Option<SessionBinding> {
        let target = match slot {
            BindingSlot::Human => &mut self.human,
            BindingSlot::NativeAi => &mut self.ai,
            BindingSlot::PortalAi => &mut self.portal_ai,
        };
        if target.as_ref().is_some_and(|binding| {
            binding.controller_id == controller_id
                && binding.controller_generation == controller_generation
        }) {
            let removed = target.take();
            match slot {
                BindingSlot::NativeAi => self.suspended_ai_control_state = TakeoverSuspension::None,
                BindingSlot::PortalAi => {
                    self.suspended_portal_ai_control_state = TakeoverSuspension::None;
                    self.managed_connection_id = None;
                }
                BindingSlot::Human => {}
            }
            removed
        } else {
            None
        }
    }

    fn remove_owned(
        &mut self,
        kind: ControllerKind,
        controller_id: ControllerInstanceId,
        controller_generation: u64,
    ) -> Option<(BindingSlot, SessionBinding)> {
        let slots: &[BindingSlot] = match kind {
            ControllerKind::Human => &[BindingSlot::Human],
            ControllerKind::Ai => &BindingSlot::AI_SLOTS,
        };
        for &slot in slots {
            if let Some(binding) = self.remove_slot(slot, controller_id, controller_generation) {
                return Some((slot, binding));
            }
        }
        None
    }

    fn is_empty(&self) -> bool {
        self.human.is_none() && self.ai.is_none() && self.portal_ai.is_none()
    }

    fn all_with_slots(&self) -> impl Iterator<Item = (BindingSlot, &SessionBinding)> {
        [
            self.human.as_ref().map(|b| (BindingSlot::Human, b)),
            self.ai.as_ref().map(|b| (BindingSlot::NativeAi, b)),
            self.portal_ai.as_ref().map(|b| (BindingSlot::PortalAi, b)),
        ]
        .into_iter()
        .flatten()
    }

    fn all(&self) -> impl Iterator<Item = &SessionBinding> {
        self.all_with_slots().map(|(_, binding)| binding)
    }

    fn ai_bindings_mut(&mut self) -> impl Iterator<Item = (BindingSlot, &mut SessionBinding)> {
        [
            self.ai.as_mut().map(|b| (BindingSlot::NativeAi, b)),
            self.portal_ai.as_mut().map(|b| (BindingSlot::PortalAi, b)),
        ]
        .into_iter()
        .flatten()
    }
}

fn minimum_permission_mode(left: PermissionMode, right: PermissionMode) -> PermissionMode {
    match (left, right) {
        (PermissionMode::ReadOnly, _) | (_, PermissionMode::ReadOnly) => PermissionMode::ReadOnly,
        (PermissionMode::ControllerApproved, _) | (_, PermissionMode::ControllerApproved) => {
            PermissionMode::ControllerApproved
        }
        (PermissionMode::ApprovalRequired, _) | (_, PermissionMode::ApprovalRequired) => {
            PermissionMode::ApprovalRequired
        }
        (PermissionMode::FullAccess, PermissionMode::FullAccess) => PermissionMode::FullAccess,
    }
}

struct RelayApprovalRecord {
    session_id: SessionId,
    owner_id: ControllerOwnerId,
    operation: RemoteOperation,
    approval_id: ApprovalId,
    state: ApprovalState,
    expires_at: DateTime<Utc>,
    controller_id: ControllerInstanceId,
    controller_generation: u64,
    controller_kind: ControllerKind,
}

#[derive(Clone)]
struct InFlightRequest {
    // GetTargetContext 的现场连接代次与查询序号。
    context_query: Option<(u64, u64)>,
    binding_token: String,
    agent_id: AgentInstanceId,
    session_id: SessionId,
    controller_id: ControllerInstanceId,
    owner_id: ControllerOwnerId,
    controller_generation: u64,
    controller_kind: ControllerKind,
    source: EventSource,
    approval: ApprovalState,
    previous_takeover: Option<bool>,
    // 成功操作仅续期发起时仍有效的授权版本。
    control_state: Option<SessionControlState>,
}

struct AgentRegistration {
    welcome: AgentWelcome,
    connection_generation: u64,
}

#[derive(Default)]
struct RelayState {
    tcp: tcp::TcpState,
    desktops: BTreeMap<SessionId, desktop::Stream>,
    global_guide: GlobalGuide,
    tool_state: tools::ToolRelayState,
    agents: BTreeMap<AgentInstanceId, AgentRecord>,
    pairing_index: BTreeMap<AccessCode, AgentInstanceId>,
    controllers: BTreeMap<ControllerInstanceId, ControllerRecord>,
    session_bindings: BTreeMap<SessionId, SessionBindings>,
    approvals: BTreeMap<ApprovalId, RelayApprovalRecord>,
    in_flight: BTreeMap<RequestId, InFlightRequest>,
    next_controller_generation: u64,
    pairing_limits: portal_access::PairingLimits,
    // 失联受管门户连接的累计在线失联计时器，仅存内存，免疫墙钟跳变且不改动 SQLite 表结构。
    portal_disconnects: BTreeMap<Uuid, portal_access::PortalDisconnectTracker>,
    // 内存索引：受管 Agent 当前活动门户连接 (boot_id, session_id, connection_id)，供断线/恢复瞬间零查库暂停与续计。
    portal_active_by_agent: BTreeMap<AgentInstanceId, (AgentBootId, SessionId, Uuid)>,
    // 已被凭据吊销但门户库偶发写失败的强制回收集合（0 秒宽限补偿）。
    portal_force_close: BTreeSet<Uuid>,
    // 已被吊销但门户库偶发写失败待补偿的 MCP 安装身份集合。
    portal_revoked_installations: BTreeSet<Uuid>,
    // 禁用旧 AI Token 后门户库偶发写失败待补偿标记。
    portal_revoke_legacy_pending: bool,
    // 门户对账遇 SQLite 忙或存储故障时的指数退避状态（下次重试时刻, 当前退避时长）。
    portal_reconcile_backoff: Option<(time::Instant, time::Duration)>,
    // 回收或轮换后若状态文件落盘偶发失败则置位，下次清理周期补写。
    state_dirty: bool,
    audit_log: Vec<AdminAuditEvent>,
    admin_password_hash: Option<AdminPasswordHash>,
}

/// 管理页面密码哈希。`algorithm` 缺省时表示可迁移的旧 SHA-256 格式；新值使用 Argon2id。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct AdminPasswordHash {
    #[serde(default)]
    algorithm: Option<String>,
    salt: String,
    digest: String,
}

/// 管理审计事件。仅保存操作摘要，不保存认证令牌或绑定令牌。
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AdminAuditEvent {
    pub id: u64,
    pub timestamp: DateTime<Utc>,
    pub action: String,
    pub target: Option<String>,
    pub success: bool,
    pub source: String,
    pub summary: String,
}

/// Relay 重启后需要恢复的最小 Agent 租约状态。
#[derive(Debug, Deserialize, Serialize)]
struct PersistedAgent {
    /// Agent 身份和能力快照。
    hello: AgentHello,
    #[serde(default)]
    managed_target_id: Option<String>,
    /// 控制码和逻辑会话的租约。
    lease: PairingLease,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    test_pairing: Option<TestPairingLease>,
    /// 最近一次已经确认的 Agent 恢复令牌。
    resume_token: Option<String>,
    /// 恢复令牌两阶段确认期间仍可接受的上一个令牌。
    #[serde(default)]
    previous_resume_token: Option<PreviousResumeToken>,
    #[serde(default)]
    legacy_boot: bool,
    #[serde(default)]
    retired_boots: BTreeSet<AgentBootId>,
    /// 跨 Relay 重启保持不变的逻辑会话标识。
    session_id: SessionId,
    /// 传输连接代次。
    connection_generation: u64,
    /// 是否至少成功建立过一次 Controller 配对。
    #[serde(default = "legacy_agent_was_paired")]
    ever_paired: bool,
}

/// Relay 状态文件格式。
#[derive(Debug, Deserialize, Serialize)]
struct PersistedRelayState {
    #[serde(default)]
    tcp_forward_policy: remoteops_protocol::tcp_forward::TcpForwardPolicy,
    /// 当前状态文件格式版本。
    version: u16,
    /// 已登记的 Agent。
    agents: Vec<PersistedAgent>,
    #[serde(default)]
    audit_log: Vec<AdminAuditEvent>,
    #[serde(default)]
    admin_password_hash: Option<AdminPasswordHash>,
    #[serde(default)]
    global_guide: GlobalGuide,
}

/// Relay 的并发安全业务入口。
type ShutdownWaiter = (
    AgentInstanceId,
    u64,
    oneshot::Sender<remoteops_protocol::AgentShutdownResult>,
);
type ShutdownWaiters = Arc<Mutex<BTreeMap<RequestId, ShutdownWaiter>>>;

/// 管理后台读取与保存客户端版本目录时返回的快照。
#[derive(Clone, Debug, Serialize)]
pub(crate) struct AdminReleaseCatalogSnapshot {
    pub schema_version: u16,
    pub releases: Vec<remoteops_protocol::release::ReleaseEntry>,
    pub persisted: bool,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Default)]
struct ReleaseCatalogState {
    path: Option<PathBuf>,
    catalog: Option<remoteops_protocol::release::ReleaseCatalog>,
    last_modified: Option<std::time::SystemTime>,
    updated_at: Option<DateTime<Utc>>,
}

pub struct Relay {
    rtc_turn: Option<crate::turn::Issuer>,
    release_catalog: std::sync::RwLock<ReleaseCatalogState>,
    state: Arc<Mutex<RelayState>>,
    state_path: Option<PathBuf>,
    tool_center: Option<Arc<remoteops_tool_center::ToolCenter>>,
    tool_telemetry: std::sync::OnceLock<Option<tools::ToolTelemetryRuntime>>,
    tool_catalog_started: std::sync::atomic::AtomicBool,
    tool_management_leases: tools::ManagementLeases,
    enrollment_store: Option<Arc<EnrollmentStore>>,
    human_store: Option<Arc<EnrollmentStore>>,
    human_changes: tokio::sync::watch::Sender<()>,
    portal_store: Option<Arc<PortalStore>>,
    /// Serializes credential validation + registration against durable revoke + disconnect.
    enrollment_gate: Mutex<()>,
    agent_registration_limits: Mutex<BTreeMap<IpAddr, VecDeque<time::Instant>>>,
    lease_lifetime: Duration,
    approval_lifetime: Duration,
    heartbeat_seconds: u64,
    portal_disconnect_grace: time::Duration,
    controller_owner_id: ControllerOwnerId,
    human_controller_token: String,
    ai_controller_token: String,
    policy: DefaultPolicy,
    started_at: DateTime<Utc>,
    shutdown_waiters: ShutdownWaiters,
}

impl Relay {
    pub(crate) fn with_turn(mut self, issuer: Option<crate::turn::Issuer>) -> Self {
        self.rtc_turn = issuer;
        self
    }

    /// 配置受管门户连接断线后的恢复宽限期。
    pub(crate) fn with_portal_disconnect_grace(mut self, grace: time::Duration) -> Self {
        self.portal_disconnect_grace = grace;
        self
    }

    #[allow(dead_code)]
    pub(crate) fn with_release_catalog(
        self,
        catalog: Option<remoteops_protocol::release::ReleaseCatalog>,
    ) -> Self {
        self.with_release_catalog_path(None, catalog)
    }

    pub(crate) fn with_release_catalog_path(
        self,
        path: Option<PathBuf>,
        catalog: Option<remoteops_protocol::release::ReleaseCatalog>,
    ) -> Self {
        let last_modified = path
            .as_deref()
            .and_then(|file| std::fs::metadata(file).ok())
            .and_then(|meta| meta.modified().ok());
        let updated_at = last_modified
            .map(DateTime::<Utc>::from)
            .or_else(|| catalog.as_ref().map(|_| Utc::now()));
        if let Ok(mut guard) = self.release_catalog.write() {
            if let Some(path) = path {
                guard.path = Some(path);
            }
            if catalog.is_some() {
                guard.catalog = catalog;
                guard.last_modified = last_modified;
                guard.updated_at = updated_at;
            }
        }
        self
    }

    /// 读取当前生效的客户端版本目录；若磁盘上的 `release-catalog.json` 已更新则自动热加载。
    pub(crate) fn current_release_catalog(
        &self,
    ) -> Option<remoteops_protocol::release::ReleaseCatalog> {
        let (path, cached_mtime, cached_catalog) = {
            let guard = self
                .release_catalog
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                guard.path.clone(),
                guard.last_modified,
                guard.catalog.clone(),
            )
        };
        let Some(path) = path else {
            return cached_catalog;
        };
        let Ok(metadata) = std::fs::metadata(&path) else {
            return cached_catalog;
        };
        let current_mtime = metadata.modified().ok();
        if current_mtime.is_some() && current_mtime == cached_mtime {
            return cached_catalog;
        }
        if metadata.len() > 131_072 {
            warn!(path = %path.display(), "版本目录文件超过 128 KiB，保留上一次有效缓存");
            return cached_catalog;
        }
        let loaded = std::fs::read(&path)
            .ok()
            .and_then(|bytes| {
                serde_json::from_slice::<remoteops_protocol::release::ReleaseCatalog>(&bytes).ok()
            })
            .filter(|catalog| catalog.validate().is_ok());
        let Some(loaded) = loaded else {
            warn!(path = %path.display(), "热加载版本目录失败或校验未通过，保留上一次有效缓存");
            return cached_catalog;
        };
        let mut guard = self
            .release_catalog
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.catalog = Some(loaded.clone());
        guard.last_modified = current_mtime;
        guard.updated_at = current_mtime
            .map(DateTime::<Utc>::from)
            .or_else(|| Some(Utc::now()));
        Some(loaded)
    }

    /// 返回管理后台使用的版本目录只读快照。
    pub(crate) fn admin_release_catalog(&self) -> AdminReleaseCatalogSnapshot {
        let current = self.current_release_catalog();
        let guard = self
            .release_catalog
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        AdminReleaseCatalogSnapshot {
            schema_version: current.as_ref().map_or(1, |catalog| catalog.schema_version),
            releases: current.map_or_else(Vec::new, |catalog| catalog.releases),
            persisted: guard.path.is_some(),
            updated_at: guard.updated_at,
        }
    }

    /// 管理员更新客户端版本公告目录；校验合法后原子落盘并立即对后续握手生效。
    pub(crate) async fn admin_set_release_catalog(
        &self,
        actor: &str,
        releases: Vec<remoteops_protocol::release::ReleaseEntry>,
    ) -> anyhow::Result<AdminReleaseCatalogSnapshot> {
        let catalog = remoteops_protocol::release::ReleaseCatalog {
            schema_version: 1,
            releases,
        };
        catalog
            .validate()
            .map_err(|reason| anyhow!("release_catalog_invalid：{reason}"))?;
        let target_path = self
            .release_catalog
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .path
            .clone();
        let bytes = serde_json::to_vec_pretty(&catalog).context("序列化版本目录失败")?;
        anyhow::ensure!(
            bytes.len() <= 131_072,
            "release_catalog_invalid：版本目录超过 128 KiB 上限"
        );
        let persisted_mtime = if let Some(path) = target_path.as_deref() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).context("创建版本目录所在文件夹失败")?;
            }
            let temporary = path.with_extension("json.tmp");
            std::fs::write(&temporary, &bytes).context("写入临时版本目录文件失败")?;
            if let Ok(file) = std::fs::OpenOptions::new().read(true).open(&temporary) {
                let _ = file.sync_all();
            }
            #[cfg(windows)]
            if path.exists() {
                std::fs::remove_file(path).context("替换旧版本目录文件失败")?;
            }
            std::fs::rename(&temporary, path).context("原子替换版本目录文件失败")?;
            std::fs::metadata(path)
                .ok()
                .and_then(|meta| meta.modified().ok())
        } else {
            None
        };
        let now = Utc::now();
        {
            let mut guard = self
                .release_catalog
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.catalog = Some(catalog.clone());
            guard.last_modified = persisted_mtime;
            guard.updated_at = Some(now);
        }
        {
            let summary = format!(
                "已更新客户端版本公告目录（共 {} 条）",
                catalog.releases.len()
            );
            let mut state = self.state.lock().await;
            append_audit(
                &mut state,
                "release_catalog_update",
                None,
                true,
                actor,
                &summary,
            );
            if let Err(error) = self.persist_state_locked(&state) {
                warn!(error = %error, "无法持久化版本目录更新审计事件");
            }
        }
        Ok(AdminReleaseCatalogSnapshot {
            schema_version: catalog.schema_version,
            releases: catalog.releases,
            persisted: target_path.is_some(),
            updated_at: Some(now),
        })
    }

    /// 返回当前 `RemoteOps` 全局操作指引的只读快照。
    pub async fn global_guide(&self) -> GlobalGuide {
        self.state.lock().await.global_guide.clone()
    }

    /// 管理员更新 `RemoteOps` 全局操作指引，并以独立修订号发布。
    pub async fn admin_set_global_guide(
        &self,
        actor: &str,
        markdown: String,
        expected_revision: u64,
    ) -> anyhow::Result<GlobalGuide> {
        let mut state = self.state.lock().await;
        let mut guide = state.global_guide.clone();
        if expected_revision != guide.revision {
            bail!("global_guide_conflict：指引已更新，请重新读取并合并");
        }
        if markdown == guide.markdown {
            return Ok(guide);
        }
        guide.revision = guide
            .revision
            .checked_add(1)
            .context("全局指引修订号耗尽")?;
        guide.markdown = markdown;
        guide.updated_at = Some(Utc::now());
        validate_global_guide(&guide)?;
        let previous = std::mem::replace(&mut state.global_guide, guide.clone());
        let previous_audit = state.audit_log.clone();
        append_audit(
            &mut state,
            "global_guide_update",
            None,
            true,
            actor,
            if guide.markdown.is_empty() {
                "已清空 RemoteOps 全局操作指引"
            } else {
                "已更新 RemoteOps 全局操作指引"
            },
        );
        if let Err(error) = self.persist_state_locked(&state) {
            state.global_guide = previous;
            state.audit_log = previous_audit;
            return Err(error);
        }
        Ok(guide)
    }

    /// 创建 Relay。
    #[must_use]
    pub fn new(
        lease_lifetime: Duration,
        heartbeat_seconds: u64,
        controller_owner_id: ControllerOwnerId,
        human_controller_token: String,
        ai_controller_token: String,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(RelayState::default())),
            state_path: None,
            tool_center: None,
            tool_telemetry: std::sync::OnceLock::new(),
            tool_catalog_started: std::sync::atomic::AtomicBool::new(false),
            tool_management_leases: Arc::default(),
            enrollment_store: None,
            human_store: None,
            human_changes: tokio::sync::watch::channel(()).0,
            portal_store: None,
            enrollment_gate: Mutex::new(()),
            agent_registration_limits: Mutex::new(BTreeMap::new()),
            lease_lifetime: if lease_lifetime <= Duration::zero() {
                Duration::seconds(1)
            } else {
                lease_lifetime
            },
            approval_lifetime: Duration::minutes(5),
            heartbeat_seconds: heartbeat_seconds.max(1),
            portal_disconnect_grace: time::Duration::from_secs(
                DEFAULT_PORTAL_DISCONNECT_GRACE_SECONDS,
            ),
            controller_owner_id,
            human_controller_token,
            ai_controller_token,
            policy: DefaultPolicy::default(),
            started_at: Utc::now(),
            rtc_turn: None,
            release_catalog: std::sync::RwLock::default(),
            shutdown_waiters: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// 返回管理页面使用的脱敏快照。
    #[allow(clippy::too_many_lines)]
    pub async fn admin_snapshot(&self) -> AdminSnapshot {
        let state = self.state.lock().await;
        let now = Utc::now();
        let agents = state
            .agents
            .values()
            .map(|agent| {
                let mcp_control_mode =
                    state
                        .session_bindings
                        .get(&agent.session_id)
                        .and_then(|bindings| {
                            bindings
                                .ai
                                .as_ref()
                                .and_then(|binding| binding.controller_control_mode)
                                .or_else(|| {
                                    bindings
                                        .portal_ai
                                        .as_ref()
                                        .and_then(|binding| binding.controller_control_mode)
                                })
                        });
                AdminAgent {
                    agent_instance_id: agent.hello.agent_instance_id,
                    session_id: agent.session_id,
                    hostname: agent.hello.hostname.clone(),
                    mac_address: agent.hello.mac_address.clone(),
                    operating_system: agent.hello.operating_system.clone(),
                    state: if agent.ready && agent.sender.is_some() {
                        "online"
                    } else if agent.lease.is_valid_at(now) {
                        "reconnecting"
                    } else {
                        "offline"
                    }
                    .to_owned(),
                    pairing_code_configured: agent.lease.is_valid_at(now),
                    lease_expires_at: agent.lease.expires_at,
                    last_seen: agent.last_seen,
                    connection_generation: agent.connection_generation,
                    ready: agent.ready,
                    ever_paired: agent.ever_paired,
                    permission_mode: agent.permission_mode,
                    mcp_control_mode,
                    supports_agent_shutdown: agent.hello.supports_agent_shutdown,
                }
            })
            .collect::<Vec<_>>();
        let controllers = state
            .controllers
            .iter()
            .map(|(id, controller)| AdminController {
                controller_instance_id: *id,
                kind: format!("{:?}", controller.kind).to_lowercase(),
                owner_id: controller.owner_id,
                connection_generation: controller.connection_generation,
                session_ids: controller.sessions.iter().copied().collect(),
                hostname: controller.hostname.clone(),
                mac_address: controller.mac_address.clone(),
            })
            .collect::<Vec<_>>();
        let sessions = state
            .agents
            .values()
            .map(|agent| {
                let bindings = state.session_bindings.get(&agent.session_id);
                let controller_bindings = bindings
                    .map(|bindings| {
                        bindings
                            .all_with_slots()
                            .map(|(slot, binding)| AdminControllerBinding {
                                controller_instance_id: binding.controller_id,
                                kind: format!("{:?}", binding.controller_kind).to_lowercase(),
                                owner_id: binding.owner_id,
                                permission_mode: bindings.permission_mode_for_slot(slot),
                                mcp_control_mode: binding.controller_control_mode,
                                controller_hostname: state
                                    .controllers
                                    .get(&binding.controller_id)
                                    .and_then(|controller| controller.hostname.clone()),
                                controller_mac_address: state
                                    .controllers
                                    .get(&binding.controller_id)
                                    .and_then(|controller| controller.mac_address.clone()),
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                AdminSession {
                    session_id: agent.session_id,
                    agent_instance_id: agent.hello.agent_instance_id,
                    hostname: agent.hello.hostname.clone(),
                    mac_address: agent.hello.mac_address.clone(),
                    operating_system: agent.hello.operating_system.clone(),
                    state: if agent.ready && agent.sender.is_some() {
                        "online"
                    } else if agent.lease.is_valid_at(now) {
                        "reconnecting"
                    } else {
                        "offline"
                    }
                    .to_owned(),
                    role: bindings.map_or("unbound".to_owned(), |value| {
                        format!("{:?}", value.role()).to_lowercase()
                    }),
                    permission_mode: bindings
                        .map_or(agent.permission_mode, SessionBindings::permission_mode),
                    mcp_control_mode: bindings
                        .and_then(|value| value.ai.as_ref())
                        .and_then(|binding| binding.controller_control_mode),
                    owner_id: bindings.and_then(|value| value.owner_id),
                    controller_bindings,
                    pending_approvals: state
                        .approvals
                        .values()
                        .filter(|approval| {
                            approval.session_id == agent.session_id
                                && approval.state == ApprovalState::Pending
                        })
                        .count(),
                    in_flight_requests: state
                        .in_flight
                        .values()
                        .filter(|request| request.session_id == agent.session_id)
                        .count(),
                    lease_expires_at: agent.lease.expires_at,
                    last_seen: agent.last_seen,
                    connection_generation: agent.connection_generation,
                }
            })
            .collect::<Vec<_>>();
        let identity = AdminIdentity {
            owner_id: self.controller_owner_id,
            human_token_configured: !self.human_controller_token.is_empty(),
            ai_token_configured: !self.ai_controller_token.is_empty(),
            allow_legacy_token: self.allow_legacy_token().unwrap_or(false),
            ai_token_fingerprint: token_fingerprint(&self.ai_controller_token),
        };
        let overview = AdminOverview {
            owner_id: self.controller_owner_id,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            uptime_seconds: u64::try_from((now - self.started_at).num_seconds().max(0))
                .unwrap_or_default(),
            online_agents: agents
                .iter()
                .filter(|agent| agent.state == "online")
                .count(),
            active_sessions: sessions
                .iter()
                .filter(|session| {
                    session.state == "online" && !session.controller_bindings.is_empty()
                })
                .count(),
            connected_controllers: controllers.len(),
            pending_approvals: state
                .approvals
                .values()
                .filter(|approval| approval.state == ApprovalState::Pending)
                .count(),
            in_flight_requests: state.in_flight.len(),
        };
        AdminSnapshot {
            overview,
            identity,
            agents,
            controllers,
            sessions,
            audit: state.audit_log.clone(),
        }
    }

    /// 记录管理 API 认证失败，不保存提交的 Token。
    pub async fn admin_auth_failure(&self, source: &str) {
        let mut state = self.state.lock().await;
        append_audit(
            &mut state,
            "admin_login",
            Some("relay_admin".to_owned()),
            false,
            source,
            "管理凭据校验失败",
        );
        // 失败请求来自未认证的调用方；保留有界内存审计，避免每次尝试同步重写完整状态文件。
    }

    /// 记录管理页面登录成功，不保存密码或 Session Cookie。
    pub async fn admin_auth_success(&self, username: &str) {
        let mut state = self.state.lock().await;
        append_audit(
            &mut state,
            "admin_login",
            Some("relay_admin".to_owned()),
            true,
            username,
            "管理页面登录成功",
        );
        if let Err(error) = self.persist_state_locked(&state) {
            warn!(error = %error, "无法持久化管理登录成功审计事件");
        }
    }

    /// 管理员关闭 Session，释放全部 Controller 绑定并清理相关状态。
    #[allow(clippy::too_many_lines)]
    pub async fn admin_close_session(
        &self,
        session_id: SessionId,
        source: &str,
    ) -> AdminActionOutcome {
        let (revocations, removals, failures, found) =
            {
                let mut state = self.state.lock().await;
                if state.agents.values().any(|agent| {
                    agent.session_id == session_id && agent.managed_target_id.is_some()
                }) {
                    let result = self.close_managed_target(&mut state, session_id);
                    return AdminActionOutcome {
                        success: result.is_ok(),
                        changed: result.is_ok(),
                        message: if result.is_ok() {
                            "受管 Session 已关闭".to_owned()
                        } else {
                            "受管授权撤销失败，请重试".to_owned()
                        },
                    };
                }
                let Some(bindings) = state.session_bindings.remove(&session_id) else {
                    let exists = state
                        .agents
                        .values()
                        .any(|agent| agent.session_id == session_id);
                    append_audit(
                        &mut state,
                        "session_close",
                        Some(session_id.to_string()),
                        exists,
                        source,
                        if exists {
                            "Session 已经没有活动绑定"
                        } else {
                            "Session 不存在"
                        },
                    );
                    let _ = self.persist_state_locked(&state);
                    return AdminActionOutcome {
                        success: exists,
                        changed: false,
                        message: if exists {
                            "Session 已经关闭".to_owned()
                        } else {
                            "Session 不存在".to_owned()
                        },
                    };
                };
                let mut revocations = Vec::new();
                let mut removals = Vec::new();
                for binding in bindings.all() {
                    if let Some(agent_sender) = state
                        .agents
                        .values()
                        .find(|agent| agent.session_id == session_id && agent.ready)
                        .and_then(|agent| agent.sender.clone())
                    {
                        revocations.push((agent_sender, session_id, binding.binding_token.clone()));
                    }
                    if let Some(controller) = state.controllers.get_mut(&binding.controller_id) {
                        controller.sessions.remove(&session_id);
                        removals.push((controller.sender.clone(), session_id));
                    }
                }
                let abandoned = state
                    .in_flight
                    .iter()
                    .filter(|(_, request)| request.session_id == session_id)
                    .map(|(id, request)| (*id, request.clone()))
                    .collect::<Vec<_>>();
                let mut failures = Vec::new();
                for (request_id, request) in abandoned {
                    state.in_flight.remove(&request_id);
                    if let Some(controller) = state.controllers.get(&request.controller_id) {
                        failures.push((controller.sender.clone(), request_id));
                    }
                }
                state
                    .approvals
                    .retain(|_, approval| approval.session_id != session_id);
                append_audit(
                    &mut state,
                    "session_close",
                    Some(session_id.to_string()),
                    true,
                    source,
                    "管理员关闭 Session",
                );
                let _ = self.persist_state_locked(&state);
                (revocations, removals, failures, true)
            };
        for (sender, session_id, binding_token) in revocations {
            let _ = sender.send(WireMessage::ControllerBindingRevoked {
                session_id,
                binding_token,
            });
        }
        for (sender, session_id) in removals {
            let _ = sender.send(WireMessage::ConnectionRemoved {
                session_id,
                reason: "管理员关闭 Session".to_owned(),
            });
        }
        for (sender, request_id) in failures {
            let _ = sender.send(WireMessage::Error {
                code: "session_closed".to_owned(),
                message: "Session 已被管理员关闭".to_owned(),
                request_id: Some(request_id),
            });
        }
        AdminActionOutcome {
            success: found,
            changed: true,
            message: "Session 已关闭".to_owned(),
        }
    }

    /// 清理已关闭且长期离线的 Agent 身份记录；在线 Agent 身份始终保留。
    pub async fn admin_purge_closed_sessions(&self, source: &str) -> AdminActionOutcome {
        let mut state = self.state.lock().await;
        let removable_ids = state
            .agents
            .iter()
            .filter(|(_, agent)| {
                agent.lease_expired
                    && agent.sender.is_none()
                    && !state.session_bindings.contains_key(&agent.session_id)
            })
            .map(|(agent_id, _)| *agent_id)
            .collect::<Vec<_>>();
        let removed = removable_ids.len();
        for agent_id in removable_ids {
            if let Some(agent) = state.agents.remove(&agent_id) {
                remove_pairing_index(&mut state, agent.lease.pairing_code.as_ref());
            }
        }
        append_audit(
            &mut state,
            "session_purge_closed",
            None,
            true,
            source,
            &format!("清理 {removed} 条已关闭且离线的 Session 记录"),
        );
        if removed > 0
            && let Err(error) = self.persist_state_locked(&state)
        {
            warn!(error = %error, "无法持久化已关闭 Session 清理结果");
        }
        AdminActionOutcome {
            success: true,
            changed: removed > 0,
            message: format!("已清理 {removed} 条已关闭 Session 记录"),
        }
    }

    /// 管理员请求 Agent 紧急停止当前任务。
    #[allow(clippy::too_many_lines)]
    pub async fn admin_emergency_stop(
        &self,
        session_id: SessionId,
        source: &str,
    ) -> AdminActionOutcome {
        let mut state = self.state.lock().await;
        let Some(agent) = state
            .agents
            .values()
            .find(|agent| agent.session_id == session_id && agent.ready && agent.sender.is_some())
            .cloned()
        else {
            append_audit(
                &mut state,
                "emergency_stop",
                Some(session_id.to_string()),
                false,
                source,
                "Agent 不在线",
            );
            let _ = self.persist_state_locked(&state);
            return AdminActionOutcome {
                success: false,
                changed: false,
                message: "Agent 不在线".to_owned(),
            };
        };
        let Some(bindings) = state.session_bindings.get(&session_id) else {
            append_audit(
                &mut state,
                "emergency_stop",
                Some(session_id.to_string()),
                false,
                source,
                "Session 没有活动 Controller 绑定",
            );
            let _ = self.persist_state_locked(&state);
            return AdminActionOutcome {
                success: false,
                changed: false,
                message: "Session 没有活动 Controller 绑定".to_owned(),
            };
        };
        let Some((slot, binding)) = bindings
            .all_with_slots()
            .next()
            .map(|(slot, binding)| (slot, binding.clone()))
        else {
            return AdminActionOutcome {
                success: false,
                changed: false,
                message: "Session 没有活动 Controller 绑定".to_owned(),
            };
        };

        // 1. 立即关闭该会话的实时桌面流与持续 TCP 转发，并清空待审批记录。
        desktop::close(&mut state, session_id);
        tcp::close_session(&mut state, session_id, "Relay 管理员已紧急停止会话");
        state
            .approvals
            .retain(|_, approval| approval.session_id != session_id);

        // 2. 中断并通知该会话全部在途请求的所属 Controller，避免干等至超时。
        let stopped_ids = state
            .in_flight
            .iter()
            .filter(|(_, request)| request.session_id == session_id)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for stopped_id in stopped_ids {
            if let Some(in_flight) = state.in_flight.remove(&stopped_id)
                && let Some(target_controller) = active_controller(
                    &state,
                    in_flight.controller_id,
                    in_flight.controller_generation,
                )
            {
                let _ =
                    target_controller
                        .sender
                        .send(WireMessage::RemoteResponse(RemoteResponse {
                            request_id: stopped_id,
                            session_id,
                            exit_code: None,
                            summary: "该请求已被 Relay 管理员的紧急停止中断".to_owned(),
                            error_code: Some("emergency_stopped".to_owned()),
                            payload_base64: None,
                            sha256: None,
                            details: None,
                        }));
            }
        }

        // 3. 按与人工急停一致的状态机将全部槽位安全降级为 ReadOnly 并冻结挂起态。
        if let Some(bindings) = state.session_bindings.get_mut(&session_id) {
            for slot_binding in [
                &mut bindings.human,
                &mut bindings.ai,
                &mut bindings.portal_ai,
            ]
            .into_iter()
            .flatten()
            {
                slot_binding.permission_mode = PermissionMode::ReadOnly;
                if slot_binding.controller_kind == ControllerKind::Ai {
                    slot_binding.control_state = None;
                }
            }
            bindings.human_takeover = true;
            bindings.suspended_ai_control_state = TakeoverSuspension::None;
            bindings.suspended_portal_ai_control_state = TakeoverSuspension::None;
        }
        let updated_ai_controls = control::refresh_all_control_states(&mut state, session_id);
        let binding_messages = state
            .session_bindings
            .get(&session_id)
            .map(|bindings| {
                bindings
                    .all_with_slots()
                    .map(|(binding_slot, slot_binding)| {
                        WireMessage::ControllerBinding(controller_binding(
                            session_id,
                            slot_binding,
                            bindings.permission_mode_for_slot(binding_slot),
                        ))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let refreshed_control_state = state
            .session_bindings
            .get(&session_id)
            .and_then(|bindings| bindings.get_slot(slot))
            .and_then(|slot_binding| slot_binding.control_state.clone());

        let request_id = RequestId::new();
        let request = RemoteRequest {
            control_proof: None,
            request_id,
            session_id,
            source: binding.controller_kind.event_source(),
            operation: RemoteOperation::EmergencyStop,
            approval_id: None,
            payload_base64: None,
        };
        let authorized = AuthorizedRemoteRequest {
            request,
            authorization: RelayAuthorization {
                controller_instance_id: binding.controller_id,
                owner_id: binding.owner_id,
                controller_kind: binding.controller_kind,
                permission_mode: PermissionMode::ReadOnly,
                binding_token: binding.binding_token.clone(),
                approval: ApprovalState::NotRequired,
            },
        };
        let sender = agent.sender.clone().expect("在线 Agent 必须有发送器");
        state.in_flight.insert(
            request_id,
            InFlightRequest {
                context_query: None,
                binding_token: binding.binding_token.clone(),
                control_state: refreshed_control_state,
                agent_id: agent.hello.agent_instance_id,
                session_id,
                controller_id: binding.controller_id,
                owner_id: binding.owner_id,
                controller_generation: binding.controller_generation,
                controller_kind: binding.controller_kind,
                source: binding.controller_kind.event_source(),
                approval: ApprovalState::NotRequired,
                previous_takeover: None,
            },
        );

        // 4. 在同一状态锁内按序下发降级后的绑定、急停指令以及最新连接/控制状态广播。
        for message in binding_messages {
            let _ = sender.send(message);
        }
        let _ = sender.send(WireMessage::AuthorizedRemoteRequest(authorized));
        send_session_connection_update(&state, session_id, None);
        for (_, updated) in &updated_ai_controls {
            control::broadcast_control_state(&state, updated);
        }
        append_audit(
            &mut state,
            "emergency_stop",
            Some(session_id.to_string()),
            true,
            source,
            "已向 Agent 发送紧急停止请求并完成会话清理与权限降级",
        );
        let _ = self.persist_state_locked(&state);
        AdminActionOutcome {
            success: true,
            changed: true,
            message: "已向 Agent 发送紧急停止请求".to_owned(),
        }
    }

    /// 管理员请求指定 Agent 优雅退出，并等待 Agent 清理资源后的确认。
    #[allow(clippy::too_many_lines)]
    pub async fn admin_shutdown_agent(
        &self,
        agent_id: AgentInstanceId,
        expected_generation: u64,
        source: &str,
    ) -> AdminActionOutcome {
        let (sender, generation, request_id, receiver) = {
            let mut state = self.state.lock().await;
            let Some(agent) = state.agents.get(&agent_id).cloned() else {
                append_audit(
                    &mut state,
                    "agent_shutdown",
                    Some(agent_id.to_string()),
                    false,
                    source,
                    "Agent 不存在",
                );
                return AdminActionOutcome {
                    success: false,
                    changed: false,
                    message: "Agent 不存在".to_owned(),
                };
            };
            if !agent.ready || agent.sender.is_none() {
                append_audit(
                    &mut state,
                    "agent_shutdown",
                    Some(agent_id.to_string()),
                    false,
                    source,
                    "Agent 不在线",
                );
                return AdminActionOutcome {
                    success: false,
                    changed: false,
                    message: "Agent 不在线".to_owned(),
                };
            }
            if agent.connection_generation != expected_generation {
                append_audit(
                    &mut state,
                    "agent_shutdown",
                    Some(agent_id.to_string()),
                    false,
                    source,
                    "Agent 连接代次已变化，请刷新后重试",
                );
                return AdminActionOutcome {
                    success: false,
                    changed: false,
                    message: "Agent 连接代次已变化，请刷新页面后重试".to_owned(),
                };
            }
            if !agent.hello.supports_agent_shutdown {
                append_audit(
                    &mut state,
                    "agent_shutdown",
                    Some(agent_id.to_string()),
                    false,
                    source,
                    "Agent 版本不支持优雅退出",
                );
                return AdminActionOutcome {
                    success: false,
                    changed: false,
                    message: "该 Agent 版本不支持关闭指令".to_owned(),
                };
            }
            let sender = agent.sender.clone().expect("在线 Agent 必须有发送器");
            let request_id = RequestId::new();
            let (tx, rx) = oneshot::channel();
            self.shutdown_waiters
                .lock()
                .await
                .insert(request_id, (agent_id, agent.connection_generation, tx));
            append_audit(
                &mut state,
                "agent_shutdown",
                Some(agent_id.to_string()),
                true,
                source,
                "已发送 Agent 优雅退出请求",
            );
            let _ = self.persist_state_locked(&state);
            (sender, agent.connection_generation, request_id, rx)
        };

        let sent = sender
            .send(WireMessage::AgentShutdownRequest(
                remoteops_protocol::AgentShutdownRequest {
                    request_id,
                    agent_instance_id: agent_id,
                    connection_generation: generation,
                    reason: "管理员请求关闭 Agent".to_owned(),
                },
            ))
            .is_ok();
        if !sent {
            self.shutdown_waiters.lock().await.remove(&request_id);
            let mut state = self.state.lock().await;
            append_audit(
                &mut state,
                "agent_shutdown",
                Some(agent_id.to_string()),
                false,
                source,
                "无法发送 Agent 关闭指令",
            );
            let _ = self.persist_state_locked(&state);
            return AdminActionOutcome {
                success: false,
                changed: false,
                message: "无法发送 Agent 关闭指令".to_owned(),
            };
        }
        let result = time::timeout(time::Duration::from_secs(10), receiver).await;
        match result {
            Ok(Ok(result)) if result.success => {
                let session_id = {
                    let state = self.state.lock().await;
                    state.agents.get(&agent_id).map(|agent| agent.session_id)
                };
                self.mark_agent_disconnected(agent_id, generation).await;
                {
                    let mut state = self.state.lock().await;
                    if let Some(agent) = state.agents.get_mut(&agent_id)
                        && agent.connection_generation == generation
                    {
                        agent.lease.expires_at = Utc::now();
                        agent.lease_expired = true;
                    }
                }
                if let Some(session_id) = session_id {
                    let _ = self.admin_close_session(session_id, source).await;
                }
                let mut state = self.state.lock().await;
                append_audit(
                    &mut state,
                    "agent_shutdown",
                    Some(agent_id.to_string()),
                    true,
                    source,
                    "Agent 已确认优雅退出",
                );
                let _ = self.persist_state_locked(&state);
                AdminActionOutcome {
                    success: true,
                    changed: true,
                    message: "Agent 已优雅退出".to_owned(),
                }
            }
            Ok(Ok(result)) => {
                let mut state = self.state.lock().await;
                append_audit(
                    &mut state,
                    "agent_shutdown",
                    Some(agent_id.to_string()),
                    false,
                    source,
                    &format!("Agent 拒绝关闭：{}", result.message),
                );
                let _ = self.persist_state_locked(&state);
                AdminActionOutcome {
                    success: false,
                    changed: false,
                    message: result.message,
                }
            }
            _ => {
                self.shutdown_waiters.lock().await.remove(&request_id);
                let mut state = self.state.lock().await;
                append_audit(
                    &mut state,
                    "agent_shutdown",
                    Some(agent_id.to_string()),
                    false,
                    source,
                    "等待 Agent 关闭确认超时",
                );
                let _ = self.persist_state_locked(&state);
                AdminActionOutcome {
                    success: false,
                    changed: false,
                    message: "等待 Agent 关闭确认超时，未确认 Agent 已退出".to_owned(),
                }
            }
        }
    }

    /// 创建带有持久化状态文件的 Relay。
    ///
    /// 只持久化 Agent 身份、控制码租约、逻辑 `session_id` 和恢复令牌；
    /// Controller 连接、在途请求和审批不会跨进程恢复。
    ///
    /// # Errors
    ///
    /// 当状态文件无法读取、解析或包含无效租约时返回错误。
    pub fn new_with_state_path(
        lease_lifetime: Duration,
        heartbeat_seconds: u64,
        controller_owner_id: ControllerOwnerId,
        human_controller_token: String,
        ai_controller_token: String,
        state_path: impl Into<PathBuf>,
    ) -> anyhow::Result<Self> {
        let state_path = state_path.into();
        let mut relay = Self::new(
            lease_lifetime,
            heartbeat_seconds,
            controller_owner_id,
            human_controller_token,
            ai_controller_token,
        );
        relay.state_path = Some(state_path.clone());
        if let Ok(mut guard) = relay.release_catalog.write() {
            guard.path = Some(state_path.with_file_name("release-catalog.json"));
        }
        relay.tool_center = Some(Arc::new(remoteops_tool_center::ToolCenter::open(
            state_path
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("tool-center"),
        )?));
        let mut restored = RelayState::default();
        load_persisted_state(&state_path, &mut restored)?;
        save_persisted_state(&state_path, &restored)?;
        relay.enrollment_store = Some(Arc::new(EnrollmentStore::open(
            enrollment_database_path(&state_path),
            controller_owner_id,
        )?));
        let mut human_path = state_path.as_os_str().to_owned();
        human_path.push(".human.sqlite3");
        relay.human_store = Some(Arc::new(EnrollmentStore::open_human(
            PathBuf::from(human_path),
            controller_owner_id,
        )?));
        relay.portal_store = Some(Arc::new(PortalStore::open(
            portal_access::portal_database_path(&state_path),
            controller_owner_id,
        )?));
        relay.reconcile_portal_admin_operations(&mut restored)?;
        relay.reconcile_portal_enrollment_revocations_locked(&mut restored)?;
        relay.state = Arc::new(Mutex::new(restored));
        Ok(relay)
    }

    fn persist_state_locked(&self, state: &RelayState) -> anyhow::Result<()> {
        let Some(path) = self.state_path.as_deref() else {
            return Ok(());
        };
        save_persisted_state(path, state)
    }

    /// 使用环境变量初始化或强制重置管理页面密码。
    pub async fn initialize_admin_password(
        &self,
        configured_password: Option<&str>,
        force_reset: bool,
    ) -> anyhow::Result<()> {
        let Some(password) = configured_password.filter(|value| !value.is_empty()) else {
            return Ok(());
        };
        self.validate_admin_password(password, "")
            .map_err(anyhow::Error::msg)?;
        let mut state = self.state.lock().await;
        if force_reset || state.admin_password_hash.is_none() {
            state.admin_password_hash = Some(hash_admin_password(password));
            self.persist_state_locked(&state)?;
        }
        Ok(())
    }

    /// 验证管理页面密码。
    pub async fn admin_password_matches(&self, password: &str) -> bool {
        if self.validate_admin_password(password, "").is_err() {
            return false;
        }
        let Some(stored) = self.state.lock().await.admin_password_hash.clone() else {
            return false;
        };
        let password = password.to_owned();
        let valid = tokio::task::spawn_blocking({
            let stored = stored.clone();
            let password = password.clone();
            move || verify_admin_password(&password, &stored)
        })
        .await
        .unwrap_or(false);
        if valid && stored.algorithm.is_none() {
            let migrated = tokio::task::spawn_blocking(move || hash_admin_password(&password))
                .await
                .ok();
            if let Some(migrated) = migrated {
                let mut state = self.state.lock().await;
                if state
                    .admin_password_hash
                    .as_ref()
                    .is_some_and(|current| current.algorithm.is_none())
                {
                    state.admin_password_hash = Some(migrated);
                    if let Err(error) = self.persist_state_locked(&state) {
                        warn!(error = %error, "无法持久化管理密码 Argon2id 迁移");
                    }
                }
            } else {
                warn!("无法在工作线程中生成管理密码 Argon2id 迁移");
            }
        }
        valid
    }

    /// 判断是否已经存在持久化的管理密码哈希。
    pub async fn admin_password_configured(&self) -> bool {
        self.state.lock().await.admin_password_hash.is_some()
    }

    /// 更新管理页面密码并持久化哈希。
    pub async fn admin_change_password(
        &self,
        current_password: &str,
        new_password: &str,
        source: &str,
        fallback_password: Option<&str>,
        admin_token: &str,
    ) -> AdminActionOutcome {
        let stored = self.state.lock().await.admin_password_hash.clone();
        let fallback = fallback_password.map(str::to_owned);
        let current = current_password.to_owned();
        let valid = if let Some(stored) = stored.clone() {
            tokio::task::spawn_blocking(move || verify_admin_password(&current, &stored))
                .await
                .unwrap_or(false)
        } else {
            fallback.is_some_and(|configured| {
                constant_time_bytes_eq(current_password.as_bytes(), configured.as_bytes())
            })
        };
        if !valid
            || self
                .validate_admin_password(current_password, admin_token)
                .is_err()
        {
            let mut state = self.state.lock().await;
            append_audit(
                &mut state,
                "admin_password_change",
                Some("relay_admin".to_owned()),
                false,
                source,
                "当前管理密码校验失败",
            );
            let _ = self.persist_state_locked(&state);
            return AdminActionOutcome {
                success: false,
                changed: false,
                message: "当前密码不正确".to_owned(),
            };
        }
        if let Err(error) = self.validate_admin_password(new_password, admin_token) {
            let mut state = self.state.lock().await;
            append_audit(
                &mut state,
                "admin_password_change",
                Some("relay_admin".to_owned()),
                false,
                source,
                error,
            );
            let _ = self.persist_state_locked(&state);
            return AdminActionOutcome {
                success: false,
                changed: false,
                message: error.to_owned(),
            };
        }
        let new_password_owned = new_password.to_owned();
        let Ok(new_hash) =
            tokio::task::spawn_blocking(move || hash_admin_password(&new_password_owned)).await
        else {
            return AdminActionOutcome {
                success: false,
                changed: false,
                message: "密码修改失败，无法生成安全密码哈希".to_owned(),
            };
        };
        let mut state = self.state.lock().await;
        if state.admin_password_hash != stored {
            return AdminActionOutcome {
                success: false,
                changed: false,
                message: "管理密码已被并发修改，请重试".to_owned(),
            };
        }
        state.admin_password_hash = Some(new_hash);
        append_audit(
            &mut state,
            "admin_password_change",
            Some("relay_admin".to_owned()),
            true,
            source,
            "管理页面密码已修改，所有登录 Session 已失效",
        );
        if let Err(error) = self.persist_state_locked(&state) {
            state.admin_password_hash = stored;
            warn!(error = %error, "无法持久化管理密码修改");
            return AdminActionOutcome {
                success: false,
                changed: false,
                message: "密码修改失败，无法写入 Relay 状态文件".to_owned(),
            };
        }
        AdminActionOutcome {
            success: true,
            changed: true,
            message: "密码修改成功，请使用新密码重新登录".to_owned(),
        }
    }

    /// 启动过期租约清理任务。
    pub fn spawn_cleanup(self: Arc<Self>) {
        tokio::spawn(async move {
            let mut ticker = time::interval(time::Duration::from_secs(1));
            loop {
                ticker.tick().await;
                self.cleanup_expired().await;
            }
        });
    }

    /// 处理一个已完成 TLS 握手的客户端。
    #[cfg(test)]
    pub async fn handle_client<S>(&self, stream: S) -> anyhow::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        self.handle_client_from(stream, None).await
    }

    /// 处理业务连接并记录真实传输对端，仅用于配对限流。
    pub async fn handle_client_from<S>(
        &self,
        stream: S,
        peer: Option<std::net::IpAddr>,
    ) -> anyhow::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let hello = read_client_hello(&mut reader, CLIENT_HELLO_TIMEOUT).await?;
        if let WireMessage::DesktopMedia(ticket) = hello {
            return self.attach_desktop_media(ticket, reader, writer).await;
        }
        let (sender, mut receiver, connection_closed) = outbound_channel();
        let writer_closed = connection_closed.clone();
        let mut writer_task = tokio::spawn(async move {
            while let Some(message) = receiver.recv().await {
                if write_frame(&mut writer, &message).await.is_err() {
                    break;
                }
            }
            writer_closed.notify_one();
        });

        let result = match hello {
            WireMessage::Hello(ClientHello::Agent(hello)) => {
                self.handle_agent(hello, sender, connection_closed, &mut reader, peer)
                    .await
            }
            WireMessage::Hello(ClientHello::Controller(hello)) => {
                self.handle_controller(hello, sender, connection_closed, &mut reader, peer)
                    .await
            }
            _ => Err(anyhow!("第一条消息必须是 Agent 或 Controller Hello")),
        };
        // 身份拒绝只有一帧。给写任务交付该帧的机会，再关闭连接。
        if result
            .as_ref()
            .err()
            .is_some_and(|e| e.downcast_ref::<StoreError>().is_some())
            && time::timeout(time::Duration::from_secs(1), &mut writer_task)
                .await
                .is_ok()
        {
            return result;
        }
        writer_task.abort();
        let _ = writer_task.await;
        result
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_agent<R>(
        &self,
        hello: AgentHello,
        sender: Sender,
        connection_closed: Arc<Notify>,
        reader: &mut R,
        peer: Option<IpAddr>,
    ) -> anyhow::Result<()>
    where
        R: AsyncRead + Unpin,
    {
        let test_pairing = hello.test_key_fingerprint.is_some();
        if if test_pairing {
            hello.protocol_version != remoteops_protocol::TEST_PAIRING_AGENT_PROTOCOL_VERSION
        } else {
            !remoteops_protocol::supports_protocol_version(hello.protocol_version)
        } {
            bail!("Agent 协议版本不兼容：{}", hello.protocol_version);
        }
        let agent_id = hello.agent_instance_id;
        let central_tools = hello.protocol_version >= 19;
        let package_busy = Arc::new(tokio::sync::Semaphore::new(1));
        let registration = self
            .register_agent_from(hello, sender.clone(), peer)
            .await?;
        let connection_generation = registration.connection_generation;
        sender
            .send(WireMessage::AgentWelcome(registration.welcome))
            .map_err(|()| anyhow!("Agent 连接已关闭"))?;
        info!(
            agent_instance_id = %agent_id,
            connection_generation,
            "Agent 已注册，等待恢复令牌确认"
        );
        let idle_timeout = time::Duration::from_secs(
            self.heartbeat_seconds
                .saturating_mul(3)
                .max(AGENT_READ_IDLE_TIMEOUT.as_secs()),
        );

        loop {
            let message = tokio::select! {
                biased;
                () = connection_closed.notified() => {
                    warn!(agent_instance_id = %agent_id, "Agent 写连接已关闭或消费过慢");
                    break;
                }
                result = time::timeout(idle_timeout, read_frame::<WireMessage, _>(reader)) => {
                    let Ok(frame) = result else {
                        warn!(
                            agent_instance_id = %agent_id,
                            idle_timeout_seconds = idle_timeout.as_secs(),
                            "Agent 连接空闲超时，开始执行断线清理"
                        );
                        break;
                    };
                    frame
                },
            };
            match message {
                Ok(WireMessage::AgentWelcomeAck(ack))
                    if ack.connection_generation == connection_generation =>
                {
                    if self
                        .commit_agent_resume(agent_id, connection_generation)
                        .await
                    {
                        let _ =
                            sender.send(WireMessage::AgentResumeCommitted(AgentResumeCommitted {
                                connection_generation,
                            }));
                    }
                }
                Ok(WireMessage::AgentResumeCommitAck(ack))
                    if ack.connection_generation == connection_generation =>
                {
                    if let Some(update) = self
                        .finalize_agent_resume(agent_id, connection_generation)
                        .await
                    {
                        self.forward_connection_update(update).await;
                        info!(
                            agent_instance_id = %agent_id,
                            connection_generation,
                            "Agent 恢复令牌已确认，连接可用"
                        );
                    } else if self
                        .state
                        .lock()
                        .await
                        .agents
                        .get(&agent_id)
                        .is_some_and(|agent| {
                            agent.connection_generation == connection_generation
                                && agent.managed_target_id.is_some()
                                && !agent.ready
                        })
                    {
                        bail!("无法持久确认受管登记，请携带恢复令牌重连");
                    }
                }
                Ok(WireMessage::Heartbeat { .. }) => {
                    if let Some(lease_expires_at) =
                        self.renew_agent(agent_id, connection_generation).await
                    {
                        let _ = sender.send(WireMessage::AgentLeaseRenewed(AgentLeaseRenewed {
                            lease_expires_at,
                        }));
                        let _ = sender.send(WireMessage::HeartbeatAck {
                            received_at: Utc::now(),
                        });
                        self.sync_agent_control_state(agent_id, connection_generation)
                            .await;
                    }
                }
                Ok(WireMessage::ControlStateRequest(request)) => {
                    self.handle_agent_control_state(
                        agent_id,
                        connection_generation,
                        request,
                        &sender,
                    )
                    .await;
                }
                Ok(WireMessage::ControllerBindingRevoked {
                    session_id,
                    binding_token,
                }) => {
                    self.disconnect_binding_from_agent(
                        agent_id,
                        connection_generation,
                        session_id,
                        &binding_token,
                    )
                    .await;
                }
                Ok(WireMessage::ControlInitializationComplete { state }) => {
                    self.complete_control_initialization(agent_id, connection_generation, state)
                        .await;
                }
                Ok(WireMessage::ToolCatalogApplied { revision, error }) if central_tools => {
                    self.record_catalog_applied(agent_id, connection_generation, revision, error)
                        .await;
                }
                Ok(WireMessage::ToolPackageRequest {
                    request_id,
                    sha256,
                    offset,
                }) if central_tools => {
                    self.send_tool_package(
                        agent_id,
                        connection_generation,
                        request_id,
                        sha256,
                        offset,
                        sender.clone(),
                        package_busy.clone(),
                    );
                }
                Ok(WireMessage::Desktop(event)) => {
                    self.desktop_agent(agent_id, connection_generation, event)
                        .await;
                }
                Ok(WireMessage::TcpForwardV2(frame)) => {
                    self.tcp_from_agent(agent_id, connection_generation, frame)
                        .await;
                }
                Ok(WireMessage::AgentPermissionModeChanged(update)) => {
                    self.update_agent_permission_mode(
                        agent_id,
                        connection_generation,
                        update.permission_mode,
                    )
                    .await;
                }
                Ok(WireMessage::AgentShutdownResult(result)) => {
                    self.complete_agent_shutdown(result, connection_generation)
                        .await;
                    break;
                }
                Ok(message @ (WireMessage::RemoteEvent(_) | WireMessage::RemoteResponse(_))) => {
                    self.forward_agent_message(agent_id, connection_generation, message)
                        .await;
                }
                Ok(WireMessage::Error {
                    code,
                    message,
                    request_id,
                }) => {
                    self.forward_agent_message(
                        agent_id,
                        connection_generation,
                        WireMessage::Error {
                            code,
                            message,
                            request_id,
                        },
                    )
                    .await;
                }
                Ok(_) => {
                    warn!(agent_instance_id = %agent_id, "忽略 Agent 不允许发送的消息");
                }
                Err(_) => break,
            }
        }
        self.mark_agent_disconnected(agent_id, connection_generation)
            .await;
        info!(
            agent_instance_id = %agent_id,
            connection_generation,
            "Agent 传输连接已断开，等待租约内恢复"
        );
        Ok(())
    }

    async fn complete_agent_shutdown(
        &self,
        result: remoteops_protocol::AgentShutdownResult,
        connection_generation: u64,
    ) {
        let waiter = self
            .shutdown_waiters
            .lock()
            .await
            .remove(&result.request_id);
        let Some((agent_id, expected_generation, sender)) = waiter else {
            return;
        };
        if agent_id != result.agent_instance_id || expected_generation != connection_generation {
            return;
        }
        let _ = sender.send(result);
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_controller<R>(
        &self,
        hello: ControllerHello,
        sender: Sender,
        connection_closed: Arc<Notify>,
        reader: &mut R,
        peer: Option<std::net::IpAddr>,
    ) -> anyhow::Result<()>
    where
        R: AsyncRead + Unpin,
    {
        if !remoteops_protocol::supports_protocol_version(hello.protocol_version) {
            bail!("Controller 协议版本不兼容：{}", hello.protocol_version);
        }
        let controller_id = hello.controller_instance_id;
        let owner_id = hello.owner_id;
        let controller_kind = hello.kind;
        let changes = self.human_changes.subscribe();
        let connection_generation = match self
            .authenticate_and_register_controller(&hello, sender.clone())
            .await
        {
            Ok(generation) => generation,
            Err(error) => {
                if let Some(failure) = error.downcast_ref::<StoreError>()
                    && hello.kind == ControllerKind::Human
                {
                    let (code, message) = match failure {
                        StoreError::Expired => (
                            "human_expired",
                            "设备授权已到期，请联系管理员续期后重新连接",
                        ),
                        StoreError::Revoked => {
                            ("human_revoked", "设备授权已撤销，请导入新的授权串")
                        }
                        _ => (
                            "human_auth_failed",
                            "无法验证设备授权，请检查配置或联系管理员",
                        ),
                    };
                    let _ = sender.send(WireMessage::Error {
                        code: code.into(),
                        message: message.into(),
                        request_id: None,
                    });
                }
                return Err(error);
            }
        };
        let human_id = (hello.kind == ControllerKind::Human)
            .then(|| hello.auth_token.strip_prefix("roh1."))
            .flatten()
            .and_then(|value| value.split_once('.'))
            .and_then(|(id, _)| id.parse().ok());
        let expiry = self.wait_human_expiry(human_id, changes);
        tokio::pin!(expiry);
        if let Some(controller) = self.state.lock().await.controllers.get_mut(&controller_id) {
            controller.peer_ip = peer;
        }
        if sender
            .send(WireMessage::ControllerWelcome {
                test_pairing_supported: true,
                bridge_protocol_version: Some(remoteops_protocol::BRIDGE_PROTOCOL_VERSION),
                tcp_forward_version: Some(remoteops_protocol::tcp_forward::TCP_FORWARD_VERSION),
                desktop_version: Some(1),
                resource_tools_schema_version: Some(1),
                tool_center_schema_version: (hello.protocol_version >= 19).then_some(1),
                tool_feedback_schema_version: (self.tool_center.is_some()
                    && hello.protocol_version >= 19)
                    .then_some(1),
                protocol_version: hello.protocol_version,
                global_guide: Some(self.global_guide().await),
                release_catalog: self.current_release_catalog(),
            })
            .is_err()
        {
            self.remove_controller(controller_id, connection_generation)
                .await;
            bail!("Controller 连接已关闭");
        }
        let tool_management_busy = Arc::new(tokio::sync::Semaphore::new(1));
        info!(
            controller_instance_id = %controller_id,
            owner_id = %owner_id,
            ?controller_kind,
            connection_generation,
            "Controller 已认证并连接"
        );

        loop {
            let message = tokio::select! {
                biased;
                () = &mut expiry => break,
                () = connection_closed.notified() => {
                    warn!(controller_instance_id = %controller_id, "Controller 写连接已关闭或消费过慢");
                    break;
                }
                result = read_frame::<WireMessage, _>(reader) => result,
            };
            if message.is_ok()
                && !self
                    .touch_controller(controller_id, connection_generation)
                    .await
            {
                break;
            }
            match message {
                Ok(WireMessage::GlobalGuideRequest { request_id }) => {
                    let guide = self.global_guide().await;
                    let _ = sender.send(WireMessage::GlobalGuideResponse {
                        request_id,
                        guide: Some(guide),
                        error: None,
                    });
                }
                Ok(WireMessage::TcpForwardPolicyRequest {
                    request_id,
                    session_id,
                }) => {
                    self.query_tcp_policy(
                        controller_id,
                        connection_generation,
                        request_id,
                        session_id,
                        &sender,
                    )
                    .await;
                }
                Ok(WireMessage::Desktop(event)) => {
                    self.desktop_controller(controller_id, connection_generation, event, &sender)
                        .await;
                }
                Ok(WireMessage::TcpForwardV2(frame)) => {
                    self.tcp_from_controller(controller_id, connection_generation, frame)
                        .await;
                }
                Ok(WireMessage::ToolCenterRequest {
                    request_id,
                    request,
                }) if hello.protocol_version >= 19 => {
                    self.dispatch_tool_management(
                        controller_id,
                        connection_generation,
                        request_id,
                        request,
                        sender.clone(),
                        tool_management_busy.clone(),
                    )
                    .await;
                }
                Ok(WireMessage::ToolFeedbackRequest {
                    request_id,
                    feedback,
                }) if hello.protocol_version >= 19 => {
                    self.dispatch_tool_feedback(
                        controller_id,
                        connection_generation,
                        request_id,
                        feedback,
                        sender.clone(),
                    )
                    .await;
                }
                Ok(WireMessage::ControlStateRequest(request)) => {
                    self.handle_controller_control_state(
                        controller_id,
                        connection_generation,
                        request,
                        &sender,
                    )
                    .await;
                }
                Ok(WireMessage::PairRequest(request)) => {
                    let result = self
                        .pair_controller(controller_id, connection_generation, request)
                        .await;
                    let _ = sender.send(WireMessage::PairResult(result));
                }
                Ok(WireMessage::TcpForwardOpen {
                    request_id,
                    session_id,
                    target_host,
                    target_port,
                    ..
                }) => {
                    let _ = sender.send(WireMessage::TcpForwardOpened {
                        request_id,
                        forward_id: request_id,
                        connection_id: None,
                        session_id,
                        target_host,
                        target_port,
                        error: Some("旧 TCP 扩展已停用，请更新 MCP/Agent 使用授权转发 v2".into()),
                    });
                }
                Ok(WireMessage::ReleaseSessionRequest(request)) => {
                    let result = self
                        .release_controller_session(controller_id, connection_generation, request)
                        .await;
                    let _ = sender.send(WireMessage::ReleaseSessionResult(result));
                }
                Ok(WireMessage::ApprovalRequest(request)) => {
                    let result = self
                        .request_approval(controller_id, connection_generation, request)
                        .await;
                    let _ = sender.send(WireMessage::ApprovalResult(result));
                }
                Ok(WireMessage::ApprovalDecision(decision)) => {
                    let result = self
                        .decide_approval(controller_id, connection_generation, decision)
                        .await;
                    let _ = sender.send(WireMessage::ApprovalResult(result));
                }
                Ok(WireMessage::RemoteRequest(request)) => {
                    self.forward_controller_request(
                        controller_id,
                        connection_generation,
                        request,
                        &sender,
                    )
                    .await;
                }
                Ok(WireMessage::Heartbeat {
                    controller_modes, ..
                }) => {
                    self.update_controller_control_modes(
                        controller_id,
                        connection_generation,
                        controller_modes,
                    )
                    .await;
                    let _ = sender.send(WireMessage::HeartbeatAck {
                        received_at: Utc::now(),
                    });
                }
                Ok(_) => {
                    warn!(controller_instance_id = %controller_id, "忽略 Controller 不允许发送的消息");
                }
                Err(_) => break,
            }
        }
        self.remove_controller(controller_id, connection_generation)
            .await;
        info!(
            controller_instance_id = %controller_id,
            connection_generation,
            "Controller 已断开"
        );
        Ok(())
    }

    fn authenticate_controller(&self, hello: &ControllerHello) -> anyhow::Result<Option<Uuid>> {
        if hello.owner_id != self.controller_owner_id {
            bail!("Controller Owner 身份不匹配");
        }
        if hello.kind == ControllerKind::Human {
            if hello.auth_token.starts_with("roh1.") {
                self.human_store()?
                    .authenticate_human(&hello.auth_token, Utc::now())?;
                return Ok(None);
            }
            // 人工控制端的凭据与旧 MCP 接入策略相互独立。
            if !self.human_controller_token.is_empty()
                && constant_time_eq(
                    hello.auth_token.as_bytes(),
                    self.human_controller_token.as_bytes(),
                )
            {
                return Ok(None);
            }
            bail!("Controller 认证失败");
        }
        if !self.ai_controller_token.is_empty()
            && constant_time_eq(
                hello.auth_token.as_bytes(),
                self.ai_controller_token.as_bytes(),
            )
        {
            if self.allow_legacy_token()? {
                return Ok(None);
            }
            bail!("旧 AI Token 接入已禁用，请使用设置码或设置文件重新配置 MCP");
        }
        if hello.auth_token.starts_with("roc1.") {
            let identity = self
                .enrollment_store()?
                .authenticate_token(&hello.auth_token, Utc::now())?;
            if identity.owner_id != self.controller_owner_id {
                bail!("Controller Owner 身份不匹配");
            }
            return Ok(Some(identity.installation_id));
        }
        bail!("Controller 认证失败");
    }

    pub(crate) fn human_store(&self) -> Result<&EnrollmentStore, StoreError> {
        self.human_store.as_deref().ok_or(StoreError::NotConfigured)
    }

    pub(crate) fn human_authorization_changed(&self) {
        self.human_changes.send_replace(());
    }

    async fn allow_new_agent_registration(&self, peer: IpAddr) -> bool {
        let now = time::Instant::now();
        let mut limits = self.agent_registration_limits.lock().await;
        limits.retain(|_, timestamps| {
            while timestamps
                .front()
                .is_some_and(|ts| now.saturating_duration_since(*ts) >= AGENT_REGISTRATION_WINDOW)
            {
                let _ = timestamps.pop_front();
            }
            !timestamps.is_empty()
        });
        if !limits.contains_key(&peer)
            && limits.len() >= MAX_AGENT_REGISTRATION_LIMIT_PEERS
            && let Some(oldest) = limits
                .iter()
                .min_by_key(|(_, timestamps)| timestamps.back().copied())
                .map(|(ip, _)| *ip)
        {
            limits.remove(&oldest);
        }
        let timestamps = limits.entry(peer).or_default();
        if timestamps.len() >= MAX_NEW_AGENT_REGISTRATIONS_PER_IP_PER_MINUTE {
            return false;
        }
        timestamps.push_back(now);
        true
    }

    async fn wait_human_expiry(
        &self,
        id: Option<Uuid>,
        mut changes: tokio::sync::watch::Receiver<()>,
    ) {
        let Some(id) = id else {
            return std::future::pending::<()>().await;
        };
        loop {
            changes.borrow_and_update();
            match self.human_store().and_then(|store| store.device_until(id)) {
                Err(_) => return,
                Ok(Some(end)) => {
                    let Ok(delay) = (end - Utc::now()).to_std() else {
                        return;
                    };
                    tokio::select! { () = time::sleep(delay.min(time::Duration::from_hours(1))) => {}, _ = changes.changed() => {} }
                }
                Ok(None) => {
                    if changes.changed().await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    pub(crate) fn enrollment_store(&self) -> Result<&EnrollmentStore, StoreError> {
        self.enrollment_store
            .as_deref()
            .ok_or(StoreError::NotConfigured)
    }

    /// The gate remains held until the newly authenticated connection is visible to revoke.
    async fn authenticate_and_register_controller(
        &self,
        hello: &ControllerHello,
        sender: Sender,
    ) -> anyhow::Result<u64> {
        let _gate = self.enrollment_gate.lock().await;
        let installation_id = self.authenticate_controller(hello)?;
        self.register_controller_record(
            hello.controller_instance_id,
            ControllerRecord {
                protocol_version: hello.protocol_version,
                peer_ip: None,
                installation_id,
                sender,
                last_seen: time::Instant::now(),
                sessions: BTreeSet::new(),
                owner_id: hello.owner_id,
                kind: hello.kind,
                connection_generation: 0,
                hostname: hello.hostname.clone(),
                mac_address: hello.mac_address.clone(),
            },
        )
        .await
    }

    /// 返回旧共享 Token 接入策略；无持久化存储的嵌入模式兼容历史行为。
    pub(crate) fn allow_legacy_token(&self) -> Result<bool, StoreError> {
        self.enrollment_store
            .as_ref()
            .map_or(Ok(true), |store| store.allow_legacy_token())
    }

    /// 保存策略后，在同一认证门锁内移除全部旧 AI 连接及其绑定、审批与受管门户授权。
    pub(crate) async fn set_allow_legacy_token(&self, allow: bool) -> Result<(), StoreError> {
        let _gate = self.enrollment_gate.lock().await;
        let mut state = self.state.lock().await;
        if allow {
            // 从禁用切回启用（含重启后场景）或仍有历史待补偿标记时，必须先强制核销门户库旧 AI 连接。
            let currently_disabled = !self.enrollment_store()?.allow_legacy_token()?;
            if let Err(error) =
                self.flush_pending_legacy_portal_revocation_locked(&mut state, currently_disabled)
            {
                warn!(error = %error, "重新启用旧 AI Token 前无法完成历史门户撤权补偿");
                return Err(StoreError::Storage(
                    "待补偿的旧 AI 门户撤权尚未完成".to_owned(),
                ));
            }
            self.enrollment_store()?.set_allow_legacy_token(true)?;
            return Ok(());
        }
        // 提交后到清理完成之间不 await，避免请求取消留下已经禁止的连接。
        self.enrollment_store()?.set_allow_legacy_token(false)?;
        let connections = state
            .controllers
            .iter()
            .filter(|(_, controller)| {
                controller.kind == ControllerKind::Ai && controller.installation_id.is_none()
            })
            .map(|(id, controller)| (*id, controller.connection_generation))
            .collect::<Vec<_>>();
        let mut removed_portal_ids = Vec::new();
        for (id, generation) in connections {
            removed_portal_ids.extend(remove_controller_locked(
                &mut state,
                id,
                generation,
                None,
                self.tool_telemetry(),
            ));
        }
        self.revoke_portal_connections_for_legacy_locked(&mut state, &removed_portal_ids);
        Ok(())
    }

    /// Include recent activity of live connections without writing `SQLite` on every heartbeat.
    pub(crate) async fn mcp_clients(
        &self,
    ) -> Result<Vec<remoteops_enrollment::ClientSummary>, StoreError> {
        let mut clients = self.enrollment_store()?.list_clients()?;
        let state = self.state.lock().await;
        let now = Utc::now();
        for client in &mut clients {
            for controller in state
                .controllers
                .values()
                .filter(|controller| controller.installation_id == Some(client.installation_id))
            {
                if let Ok(elapsed) = Duration::from_std(controller.last_seen.elapsed()) {
                    let last_seen = now - elapsed;
                    if client.last_seen.is_none_or(|saved| saved < last_seen) {
                        client.last_seen = Some(last_seen);
                    }
                }
            }
        }
        Ok(clients)
    }

    /// Commit revocation before removing every live connection under the same registration gate.
    pub(crate) async fn revoke_mcp_client(
        &self,
        installation_id: Uuid,
    ) -> Result<bool, StoreError> {
        let _gate = self.enrollment_gate.lock().await;
        self.cancel_tool_management(installation_id).await;
        // Acquire the state lock before committing. No await may intervene between the durable
        // revoke and live cleanup, even if the requesting HTTP connection gets cancelled.
        let mut state = self.state.lock().await;
        let changed = self.enrollment_store()?.revoke_client(installation_id)?;
        let connections = state
            .controllers
            .iter()
            .filter(|(_, controller)| controller.installation_id == Some(installation_id))
            .map(|(id, controller)| (*id, controller.connection_generation))
            .collect::<Vec<_>>();
        let mut removed_portal_ids = Vec::new();
        for (id, generation) in connections {
            removed_portal_ids.extend(remove_controller_locked(
                &mut state,
                id,
                generation,
                None,
                self.tool_telemetry(),
            ));
        }
        // 即使重复吊销（changed == false），仍确保该安装名下无残留活动门户连接。
        self.revoke_portal_connections_for_installation_locked(
            &mut state,
            installation_id,
            &removed_portal_ids,
        );
        Ok(changed)
    }

    #[cfg(test)]
    async fn register_controller(
        &self,
        controller_id: ControllerInstanceId,
        owner_id: ControllerOwnerId,
        kind: ControllerKind,
        hostname: Option<String>,
        mac_address: Option<String>,
        sender: Sender,
    ) -> anyhow::Result<u64> {
        self.register_controller_record(
            controller_id,
            ControllerRecord {
                protocol_version: PROTOCOL_VERSION,
                peer_ip: None,
                installation_id: None,
                sender,
                last_seen: time::Instant::now(),
                sessions: BTreeSet::new(),
                owner_id,
                kind,
                connection_generation: 0,
                hostname,
                mac_address,
            },
        )
        .await
    }

    async fn register_controller_record(
        &self,
        controller_id: ControllerInstanceId,
        mut controller: ControllerRecord,
    ) -> anyhow::Result<u64> {
        let mut state = self.state.lock().await;
        if state.controllers.contains_key(&controller_id) {
            bail!("相同 controller_instance_id 已有活动连接");
        }
        state.next_controller_generation = state
            .next_controller_generation
            .checked_add(1)
            .ok_or_else(|| anyhow!("Controller 连接代次已经耗尽"))?;
        let connection_generation = state.next_controller_generation;
        controller.connection_generation = connection_generation;
        state.controllers.insert(controller_id, controller);
        Ok(connection_generation)
    }

    fn normalize_session_operation(
        &self,
        state: &RelayState,
        session: SessionId,
        mut operation: RemoteOperation,
    ) -> RemoteOperation {
        if matches!(
            operation,
            RemoteOperation::RunCommand { .. }
                | RemoteOperation::RunShellCommand { .. }
                | RemoteOperation::OpenShell { .. }
        ) && state.agents.values().any(|agent| {
            agent.session_id == session && agent.hello.environment.os_family == "windows"
        }) {
            operation.resolve_windows_shell();
        }
        normalize_operation(&self.policy, operation)
    }

    #[allow(clippy::too_many_lines)]
    async fn request_approval(
        &self,
        controller_id: ControllerInstanceId,
        controller_generation: u64,
        request: ApprovalRequest,
    ) -> ApprovalResult {
        let mut state = self.state.lock().await;
        let Some(controller) = active_controller(&state, controller_id, controller_generation)
        else {
            return approval_failure(
                request.request_id,
                request.session_id,
                request.operation,
                "Controller 连接已经关闭或被替换",
            );
        };
        if !controller.sessions.contains(&request.session_id) {
            return approval_failure(
                request.request_id,
                request.session_id,
                request.operation,
                "Controller 未绑定该 session_id",
            );
        }
        let controller_kind = controller.kind;
        let controller_owner_id = controller.owner_id;
        control::refresh_all_control_states(&mut state, request.session_id);
        let Some((slot, binding)) =
            state
                .session_bindings
                .get(&request.session_id)
                .and_then(|bindings| {
                    bindings.get_owned(controller_kind, controller_id, controller_generation)
                })
        else {
            return approval_failure(
                request.request_id,
                request.session_id,
                request.operation,
                "Controller 的角色绑定不存在或已经被替换",
            );
        };
        if binding.owner_id != controller_owner_id {
            return approval_failure(
                request.request_id,
                request.session_id,
                request.operation,
                "Controller 的角色绑定已经被替换",
            );
        }
        let operation =
            self.normalize_session_operation(&state, request.session_id, request.operation);
        let permission_mode = state
            .session_bindings
            .get(&request.session_id)
            .map_or(PermissionMode::ApprovalRequired, |bindings| {
                bindings.permission_mode_for_slot(slot)
            });
        if controller_kind == ControllerKind::Ai
            && state
                .session_bindings
                .get(&request.session_id)
                .is_some_and(SessionBindings::taken_over)
            && !ai_operation_allowed_after_takeover(&self.policy, &operation)
        {
            return approval_failure(
                request.request_id,
                request.session_id,
                operation,
                "人工已接管该会话，AI 只能继续执行只读操作",
            );
        }
        if controller_kind == ControllerKind::Ai
            && matches!(operation, RemoteOperation::HumanTakeover)
        {
            return approval_failure(
                request.request_id,
                request.session_id,
                operation,
                "只有人工 Controller 可以接管会话",
            );
        }
        match self.policy.evaluate_with_mode(
            permission_mode,
            controller_kind.event_source(),
            &operation,
        ) {
            PolicyDecision::Allow => ApprovalResult {
                request_id: request.request_id,
                session_id: request.session_id,
                operation,
                approval_id: None,
                state: ApprovalState::NotRequired,
                reason: "该操作不需要人工审批".to_owned(),
                expires_at: None,
            },
            PolicyDecision::Deny { reason } => ApprovalResult {
                request_id: request.request_id,
                session_id: request.session_id,
                operation,
                approval_id: None,
                state: ApprovalState::Rejected,
                reason,
                expires_at: None,
            },
            PolicyDecision::RequireApproval { reason, .. } => {
                let approval_id = ApprovalId::new();
                let expires_at = Utc::now() + self.approval_lifetime;
                state.approvals.insert(
                    approval_id,
                    RelayApprovalRecord {
                        session_id: request.session_id,
                        owner_id: controller_owner_id,
                        operation: operation.clone(),
                        approval_id,
                        state: ApprovalState::Pending,
                        expires_at,
                        controller_id,
                        controller_generation,
                        controller_kind,
                    },
                );
                ApprovalResult {
                    request_id: request.request_id,
                    session_id: request.session_id,
                    operation,
                    approval_id: Some(approval_id),
                    state: ApprovalState::Pending,
                    reason,
                    expires_at: Some(expires_at),
                }
            }
        }
    }

    async fn decide_approval(
        &self,
        controller_id: ControllerInstanceId,
        controller_generation: u64,
        decision: ApprovalDecision,
    ) -> ApprovalResult {
        let mut state = self.state.lock().await;
        let Some(controller) = active_controller(&state, controller_id, controller_generation)
        else {
            return approval_failure(
                decision.request_id,
                decision.session_id,
                decision.operation,
                "Controller 连接已经关闭或被替换",
            );
        };
        if controller.kind != ControllerKind::Human {
            return approval_failure(
                decision.request_id,
                decision.session_id,
                decision.operation,
                "只有已认证的人工 Controller 可以作出审批决定",
            );
        }
        let controller_owner_id = controller.owner_id;
        if !controller.sessions.contains(&decision.session_id) {
            return approval_failure(
                decision.request_id,
                decision.session_id,
                decision.operation,
                "人工 Controller 未绑定该 session_id",
            );
        }
        let human_binding_matches = state
            .session_bindings
            .get(&decision.session_id)
            .and_then(|bindings| bindings.get_slot(BindingSlot::Human))
            .is_some_and(|binding| {
                binding.controller_id == controller_id
                    && binding.controller_generation == controller_generation
                    && binding.owner_id == controller_owner_id
            });
        if !human_binding_matches {
            return approval_failure(
                decision.request_id,
                decision.session_id,
                decision.operation,
                "人工 Controller 的角色绑定不存在或已经被替换",
            );
        }
        let normalized_operation =
            self.normalize_session_operation(&state, decision.session_id, decision.operation);
        let Some(record) = state.approvals.get_mut(&decision.approval_id) else {
            return approval_failure(
                decision.request_id,
                decision.session_id,
                normalized_operation,
                "审批不存在、已过期或已经消费",
            );
        };
        if record.session_id != decision.session_id || record.operation != normalized_operation {
            return approval_failure(
                decision.request_id,
                decision.session_id,
                normalized_operation,
                "审批与 session_id 或操作不匹配",
            );
        }
        if record.owner_id != controller_owner_id {
            return approval_failure(
                decision.request_id,
                decision.session_id,
                normalized_operation,
                "审批与当前 Controller Owner 不匹配",
            );
        }
        let now = Utc::now();
        if record.expires_at <= now {
            record.state = ApprovalState::Expired;
        } else if record.state == ApprovalState::Pending {
            record.state = if decision.approved {
                ApprovalState::Approved
            } else {
                ApprovalState::Rejected
            };
        }
        ApprovalResult {
            request_id: decision.request_id,
            session_id: record.session_id,
            operation: record.operation.clone(),
            approval_id: Some(record.approval_id),
            state: record.state,
            reason: match record.state {
                ApprovalState::Approved => "人工已批准该操作".to_owned(),
                ApprovalState::Rejected => "人工已拒绝该操作".to_owned(),
                ApprovalState::Expired => "审批已经过期".to_owned(),
                ApprovalState::Pending => "审批仍在等待人工决定".to_owned(),
                ApprovalState::NotRequired => "该操作不需要审批".to_owned(),
            },
            expires_at: Some(record.expires_at),
        }
    }

    #[cfg(test)]
    async fn register_agent(
        &self,
        hello: AgentHello,
        sender: Sender,
    ) -> anyhow::Result<AgentRegistration> {
        self.register_agent_from(hello, sender, None).await
    }

    #[allow(clippy::too_many_lines)]
    async fn register_agent_from(
        &self,
        hello: AgentHello,
        sender: Sender,
        peer: Option<IpAddr>,
    ) -> anyhow::Result<AgentRegistration> {
        let now = Utc::now();
        let mut state = self.state.lock().await;
        let agent_id = hello.agent_instance_id;
        if let Some(fingerprint) = &hello.test_key_fingerprint
            && (hello.pairing_mode != PairingMode::AutoPerBoot
                || fingerprint.len() != 64
                || !fingerprint
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()))
        {
            bail!("测试密钥摘要或 Agent 模式无效");
        }
        reclaim_expired_test_codes(&mut state, now);
        if let Some(original) = state.agents.get(&agent_id).cloned() {
            if original.retired_boots.contains(&hello.boot_id) {
                bail!("Agent 启动标识已经退役");
            }
            if original.hello.pairing_mode != hello.pairing_mode {
                bail!("已登记 Agent 不能切换配对授权模式");
            }
            let managed_target_id = self.validate_managed_agent(&hello)?;
            if original.managed_target_id != managed_target_id {
                bail!("受管目标登记归属不一致");
            }
            // 登记证明只恢复尚未交接完成的首次身份，不替代已完成注册的恢复令牌。
            let managed_bootstrap = managed_target_id.is_some()
                && hello.resume_token.is_none()
                && !original.ready
                && !original.ever_paired
                && (original.resume_token.is_none()
                    || matches!(
                        original.previous_resume_token,
                        Some(PreviousResumeToken::Absent)
                    ));
            if !managed_bootstrap && !resume_token_matches(&original, hello.resume_token.as_ref()) {
                bail!("Agent 恢复令牌无效");
            }
            let new_boot = original.legacy_boot || original.hello.boot_id != hello.boot_id;
            if new_boot
                && !managed_bootstrap
                && hello.resume_token.as_ref().is_none_or(String::is_empty)
            {
                bail!("新启动必须提供已签发的 Agent 恢复令牌");
            }
            if !new_boot && original.hello.test_key_fingerprint != hello.test_key_fingerprint {
                bail!("同一次 Agent 启动不能切换测试密钥");
            }
            let mut replacement = original.clone();
            if managed_bootstrap {
                replacement.resume_token = None;
                replacement.previous_resume_token = None;
            }
            if new_boot {
                if replacement.retired_boots.len() >= MAX_UNCONFIRMED_BOOTS {
                    bail!("Agent 未完成的启动切换次数过多，请恢复当前启动的握手");
                }
                replacement.retired_boots.insert(original.hello.boot_id);
            }
            let incompatible_code = !hello.supports_mixed_pairing_code
                && original
                    .lease
                    .pairing_code
                    .as_ref()
                    .is_some_and(AccessCode::is_mixed_short);
            let new_session = new_boot
                || incompatible_code
                || (hello.pairing_mode == PairingMode::LongPerBoot
                    && !original.lease.is_valid_at(now))
                || (hello.test_key_fingerprint.is_some() && original.test_pairing.is_none());
            if new_session {
                (replacement.lease, replacement.test_pairing) =
                    self.lease_for_start(&state, &hello, replacement.test_pairing, now)?;
                replacement.session_id = SessionId::new();
                replacement.permission_mode = PermissionMode::ApprovalRequired;
            } else {
                replacement.lease.renew(now, self.lease_lifetime);
                if hello.test_key_fingerprint.is_some()
                    && let Some(test) = replacement.test_pairing.as_mut()
                {
                    test.expires_at = now + TEST_PAIRING_RETENTION;
                }
            }
            replacement.connection_generation = original
                .connection_generation
                .checked_add(1)
                .ok_or_else(|| anyhow!("Agent 连接代次已经耗尽"))?;
            replacement.sender = Some(sender);
            replacement.visual_context = visual_context::VisualContext::default();
            replacement.hello = hello;
            replacement.managed_target_id = managed_target_id;
            replacement.legacy_boot = false;
            replacement.last_seen = now;
            replacement.lease_expired = false;
            replacement.ready = false;
            let proposed_resume_token = new_secret_token();
            replacement.pending_resume = Some(PendingResume {
                token: proposed_resume_token.clone(),
                authenticated_token: replacement.hello.resume_token.clone(),
            });
            let allow_agent_disconnect = replacement.managed_target_id.is_none()
                || replacement.hello.pairing_mode == PairingMode::HybridManaged;
            let welcome = AgentWelcome {
                release_catalog: self.current_release_catalog(),
                allow_agent_ai_disconnect: allow_agent_disconnect,
                allow_agent_human_disconnect: allow_agent_disconnect,
                test_key_accepted: replacement.hello.test_key_fingerprint.is_some(),
                pairing_code: replacement.lease.pairing_code.clone(),
                pairing_mode: replacement.hello.pairing_mode,
                managed_target_id: replacement.managed_target_id.clone(),
                lease_expires_at: replacement.lease.expires_at,
                resume_token: proposed_resume_token,
                connection_generation: replacement.connection_generation,
                heartbeat_interval_seconds: self.heartbeat_seconds,
            };
            replacement.persisted_lease_expires_at = replacement.lease.expires_at;
            let connection_generation = replacement.connection_generation;
            if new_session {
                remove_pairing_index(&mut state, original.lease.pairing_code.as_ref());
                insert_pairing_index(
                    &mut state,
                    replacement.lease.pairing_code.as_ref(),
                    agent_id,
                );
            }
            state.agents.insert(agent_id, replacement);
            if let Err(error) = self.persist_state_locked(&state) {
                if new_session {
                    remove_pairing_index(&mut state, welcome.pairing_code.as_ref());
                    insert_pairing_index(
                        &mut state,
                        original.lease.pairing_code.as_ref(),
                        agent_id,
                    );
                }
                state.agents.insert(agent_id, original);
                return Err(error.context("保存 Agent 恢复状态失败"));
            }
            if new_session {
                end_restarted_session(&mut state, original.session_id);
            } else if let Some((active_boot, active_session, conn_id)) =
                state.portal_active_by_agent.get(&agent_id).copied()
                && active_boot == state.agents[&agent_id].hello.boot_id
                && active_session == state.agents[&agent_id].session_id
                && state.agents[&agent_id].lease.is_valid_at(now)
            {
                // 同 boot/session 的 Agent 抢先建立新连接并置 ready=false 时，旧连接断线会因代次不符被跳过；
                // 必须在此刻即暂停失联宽限计时，直到新传输完成 finalize_agent_resume 再续计。
                let now_instant = time::Instant::now();
                if let Some(tracker) = state.portal_disconnects.get_mut(&conn_id) {
                    tracker.pause(now_instant);
                }
            }
            if original.managed_target_id.is_some() {
                self.reconcile_managed_boot(agent_id, state.agents[&agent_id].hello.boot_id)?;
            }
            if let Some(previous_sender) = original.sender {
                let _ = previous_sender.send(WireMessage::Error {
                    code: "connection_superseded".into(),
                    message: "Agent 已建立更新的传输连接".into(),
                    request_id: None,
                });
                previous_sender.slow_consumer.notify_one();
            }
            return Ok(AgentRegistration {
                welcome,
                connection_generation,
            });
        }
        // 仅在真正进入未知 Agent 新建分支时做每 IP 限流，防止伪造 resume_token 绕过限流。
        if hello.managed_enrollment.is_none()
            && let Some(peer_ip) = peer
            && !self.allow_new_agent_registration(peer_ip).await
        {
            let _ = sender.send(WireMessage::Error {
                code: "agent_registration_rate_limited".to_owned(),
                message: "新建 Agent 注册过于频繁，请稍后重试".to_owned(),
                request_id: None,
            });
            bail!("来源 {peer_ip} 的新建 Agent 注册触发速率限制");
        }
        ensure_agent_capacity(state.agents.len())?;
        // 新登记没有旧设备的恢复凭据，不能继承曾使用同一 UUID 的设备授权。
        if let Some(store) = &self.enrollment_store {
            store.forget_device_grants(agent_id.as_uuid())?;
        }
        let managed_target_id = self.validate_managed_agent(&hello)?;
        let (lease, test_pairing) = self.lease_for_start(&state, &hello, None, now)?;
        let resume_token = new_secret_token();
        let allow_agent_disconnect =
            managed_target_id.is_none() || hello.pairing_mode == PairingMode::HybridManaged;
        let welcome = AgentWelcome {
            release_catalog: self.current_release_catalog(),
            allow_agent_ai_disconnect: allow_agent_disconnect,
            allow_agent_human_disconnect: allow_agent_disconnect,
            test_key_accepted: test_pairing.is_some(),
            pairing_code: lease.pairing_code.clone(),
            pairing_mode: hello.pairing_mode,
            managed_target_id: managed_target_id.clone(),
            lease_expires_at: lease.expires_at,
            resume_token: resume_token.clone(),
            connection_generation: 1,
            heartbeat_interval_seconds: self.heartbeat_seconds,
        };
        insert_pairing_index(&mut state, lease.pairing_code.as_ref(), agent_id);
        state.agents.insert(
            agent_id,
            AgentRecord {
                visual_context: visual_context::VisualContext::default(),
                hello,
                managed_target_id,
                lease: lease.clone(),
                test_pairing,
                resume_token: None,
                previous_resume_token: None,
                legacy_boot: false,
                retired_boots: BTreeSet::new(),
                pending_resume: Some(PendingResume {
                    token: resume_token,
                    authenticated_token: None,
                }),
                connection_generation: 1,
                ready: false,
                session_id: SessionId::new(),
                sender: Some(sender),
                last_seen: now,
                persisted_lease_expires_at: lease.expires_at,
                ever_paired: false,
                lease_expired: false,
                permission_mode: PermissionMode::ApprovalRequired,
            },
        );
        if let Err(error) = self.persist_state_locked(&state) {
            state.agents.remove(&agent_id);
            remove_pairing_index(&mut state, welcome.pairing_code.as_ref());
            return Err(error.context("保存新 Agent 注册状态失败"));
        }
        Ok(AgentRegistration {
            welcome,
            connection_generation: 1,
        })
    }

    fn lease_for_start(
        &self,
        state: &RelayState,
        hello: &AgentHello,
        reserved: Option<TestPairingLease>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<(PairingLease, Option<TestPairingLease>)> {
        let agent_id = hello.agent_instance_id;
        let Some(fingerprint) = hello.test_key_fingerprint.as_ref() else {
            return Ok((self.lease_for_agent(state, hello, now)?, reserved));
        };
        let mixed = hello.supports_mixed_pairing_code;
        let code = match reserved.filter(|lease| {
            &lease.fingerprint == fingerprint && (mixed || !lease.code.is_mixed_short())
        }) {
            Some(lease) => lease.code,
            None => unique_pairing_code(state, self.portal_store.as_deref(), mixed)?,
        };
        let lease = PairingLease::new(agent_id, code.clone(), now, self.lease_lifetime);
        Ok((
            lease,
            Some(TestPairingLease {
                fingerprint: fingerprint.clone(),
                code,
                expires_at: now + TEST_PAIRING_RETENTION,
            }),
        ))
    }

    fn lease_for_agent(
        &self,
        state: &RelayState,
        hello: &AgentHello,
        now: DateTime<Utc>,
    ) -> anyhow::Result<PairingLease> {
        let agent_id = hello.agent_instance_id;
        let mode = hello.pairing_mode;
        if mode.issues_native_code() {
            Ok(PairingLease::new(
                agent_id,
                if mode == PairingMode::LongPerBoot {
                    AccessCode::random_long()
                } else {
                    unique_pairing_code(
                        state,
                        self.portal_store.as_deref(),
                        hello.supports_mixed_pairing_code,
                    )?
                },
                now,
                self.lease_lifetime,
            ))
        } else {
            Ok(PairingLease::without_code(
                agent_id,
                now,
                self.lease_lifetime,
            ))
        }
    }

    async fn commit_agent_resume(
        &self,
        agent_id: AgentInstanceId,
        connection_generation: u64,
    ) -> bool {
        let mut state = self.state.lock().await;
        let (original_previous, original_resume) = {
            let Some(agent) = state.agents.get_mut(&agent_id) else {
                return false;
            };
            if agent.connection_generation != connection_generation || agent.ready {
                return false;
            }
            let Some(pending) = agent.pending_resume.as_ref() else {
                return false;
            };
            let original_previous = agent.previous_resume_token.clone();
            let original_resume = agent.resume_token.clone();
            agent.previous_resume_token = Some(match pending.authenticated_token.clone() {
                Some(token) => PreviousResumeToken::Token(token),
                None => PreviousResumeToken::Absent,
            });
            agent.resume_token = Some(pending.token.clone());
            (original_previous, original_resume)
        };
        if let Err(error) = self.persist_state_locked(&state) {
            if let Some(agent) = state.agents.get_mut(&agent_id)
                && agent.connection_generation == connection_generation
            {
                agent.previous_resume_token = original_previous;
                agent.resume_token = original_resume;
            }
            warn!(
                agent_instance_id = %agent_id,
                connection_generation,
                error = %error,
                "Relay 无法持久化恢复令牌，拒绝确认 Agent 恢复"
            );
            return false;
        }
        true
    }

    async fn finalize_agent_resume(
        &self,
        agent_id: AgentInstanceId,
        connection_generation: u64,
    ) -> Option<ConnectionDescriptor> {
        let mut state = self.state.lock().await;
        let original_managed = state
            .agents
            .get(&agent_id)
            .filter(|agent| agent.managed_target_id.is_some())
            .cloned();
        let (session_id, mut update) = {
            let agent = state.agents.get_mut(&agent_id)?;
            if agent.connection_generation != connection_generation
                || agent.pending_resume.is_none()
                || !option_secret_eq(
                    agent.resume_token.as_deref(),
                    agent
                        .pending_resume
                        .as_ref()
                        .map(|pending| pending.token.as_str()),
                )
            {
                return None;
            }
            agent.previous_resume_token = None;
            agent.retired_boots.clear();
            agent.pending_resume = None;
            agent.ready = true;
            (agent.session_id, descriptor(agent, ConnectionState::Online))
        };
        if let Err(error) = self.persist_state_locked(&state) {
            if let Some(original) = original_managed {
                state.agents.insert(agent_id, original);
                warn!(agent_instance_id = %agent_id, error = %error,
                    "受管登记未持久完成，拒绝标记就绪并等待认证重连");
                return None;
            }
            warn!(
                agent_instance_id = %agent_id,
                connection_generation,
                error = %error,
                "Relay 无法清理已完成恢复握手的旧令牌；当前连接仍保持可用"
            );
        }
        self.reinitialize_ai_control_after_resume(&mut state, agent_id, session_id);
        let resume_conn_id = state
            .portal_active_by_agent
            .get(&agent_id)
            .and_then(|&(boot_id, tracked_session, conn_id)| {
                let agent = state.agents.get(&agent_id)?;
                (agent.hello.boot_id == boot_id && tracked_session == session_id).then_some(conn_id)
            })
            .or_else(|| {
                let target_id = state
                    .agents
                    .get(&agent_id)
                    .and_then(|agent| agent.managed_target_id.as_deref())?;
                self.portal_store
                    .as_deref()?
                    .active_connection_for_target(target_id)
                    .ok()
                    .flatten()
                    .filter(|conn| conn.target.session_id == session_id)
                    .map(|conn| conn.connection_id)
            });
        if let Some(conn_id) = resume_conn_id
            && let Some(tracker) = state.portal_disconnects.get_mut(&conn_id)
        {
            // 受管 Agent 离线恢复到同一会话时，从离线暂停处继续累计失联时长，绝不归零历史累计。
            tracker.resume(time::Instant::now());
        }
        if let Some(bindings) = state.session_bindings.get(&session_id) {
            apply_session_bindings(&mut update, bindings);
            // 恢复快照与后续模式更新共用状态锁入队，避免旧快照覆盖新模式或解绑。
            if let Some(sender) = state
                .agents
                .get(&agent_id)
                .and_then(|agent| agent.sender.as_ref())
            {
                for (slot, binding) in bindings.all_with_slots() {
                    let _ = sender.send(WireMessage::ControllerBinding(controller_binding(
                        session_id,
                        binding,
                        bindings.permission_mode_for_slot(slot),
                    )));
                }
            }
        }
        self.send_tool_catalog(&state, agent_id);
        Some(update)
    }

    fn reinitialize_ai_control_after_resume(
        &self,
        state: &mut RelayState,
        agent_id: AgentInstanceId,
        session_id: SessionId,
    ) {
        let initializes_control = state.agents.get(&agent_id).is_some_and(|agent| {
            agent.hello.target_context.as_ref().is_some_and(|context| {
                context.capabilities.iter().any(|capability| {
                    capability.capability == "control_initialization_v1"
                        && capability.status == remoteops_domain::CapabilityAvailability::Available
                })
            })
        });
        let supports_grants = state
            .agents
            .get(&agent_id)
            .is_some_and(|agent| supports_installation_grants(&agent.hello));
        let ai_installation_grant = state
            .session_bindings
            .get(&session_id)
            .and_then(|bindings| {
                let ai = bindings.ai.as_ref()?;
                Some(supports_grants.then(|| {
                    state
                        .controllers
                        .get(&ai.controller_id)
                        .filter(|controller| {
                            controller.connection_generation == ai.controller_generation
                        })
                        .and_then(|controller| controller.installation_id)
                        .is_some_and(|id| {
                            self.enrollment_store()
                                .and_then(|store| store.has_device_grant(id, agent_id.as_uuid()))
                                .unwrap_or(false)
                        })
                }))
            });
        if let Some(grant) = ai_installation_grant
            && let Some(bindings) = state.session_bindings.get_mut(&session_id)
            && let Some(ai) = bindings.ai.as_mut()
        {
            ai.installation_grant = grant;
        }
        control::refresh_all_control_states(state, session_id);
        if initializes_control
            && let Some(bindings) = state.session_bindings.get_mut(&session_id)
            && !bindings.taken_over()
        {
            for slot in BindingSlot::AI_SLOTS {
                if let Some(control_state) = bindings
                    .get_slot_mut(slot)
                    .and_then(|binding| binding.control_state.as_mut())
                    && control_state.mode == ControllerControlMode::StepByStep
                {
                    control_state.initialization_pending = true;
                }
            }
        }
    }

    async fn renew_agent(
        &self,
        agent_id: AgentInstanceId,
        connection_generation: u64,
    ) -> Option<DateTime<Utc>> {
        let now = Utc::now();
        let mut state = self.state.lock().await;
        let minimum_interval = Duration::seconds(
            i64::try_from((self.heartbeat_seconds / 2).max(1)).unwrap_or(i64::MAX),
        );
        let (
            original_last_seen,
            original_lease,
            original_lease_expired,
            original_test_pairing,
            should_persist,
            lease_expires_at,
        ) = {
            let agent = state.agents.get_mut(&agent_id)?;
            if agent.connection_generation != connection_generation || !agent.ready {
                return None;
            }
            if agent.hello.pairing_mode == PairingMode::LongPerBoot && !agent.lease.is_valid_at(now)
            {
                return None;
            }
            if now - agent.last_seen < minimum_interval {
                return None;
            }
            let original_last_seen = agent.last_seen;
            let original_lease = agent.lease.clone();
            let original_lease_expired = agent.lease_expired;
            let original_test_pairing = agent.test_pairing.clone();
            let testing = agent.hello.test_key_fingerprint.is_some();
            if testing {
                let test = agent
                    .test_pairing
                    .as_mut()
                    .filter(|test| test.expires_at > now)?;
                test.expires_at = now + TEST_PAIRING_RETENTION;
            }
            agent.last_seen = now;
            agent.lease.renew(now, self.lease_lifetime);
            agent.lease_expired = false;
            let lease_expires_at = agent.lease.expires_at;
            let persistence_reserve = self.lease_lifetime / 2;
            let should_persist =
                testing || agent.persisted_lease_expires_at - now <= persistence_reserve;
            (
                original_last_seen,
                original_lease,
                original_lease_expired,
                original_test_pairing,
                should_persist,
                lease_expires_at,
            )
        };
        if !should_persist {
            return Some(lease_expires_at);
        }
        if let Err(error) = self.persist_state_locked(&state) {
            if let Some(agent) = state.agents.get_mut(&agent_id)
                && agent.connection_generation == connection_generation
            {
                agent.last_seen = original_last_seen;
                agent.lease = original_lease;
                agent.lease_expired = original_lease_expired;
                agent.test_pairing = original_test_pairing;
            }
            warn!(
                agent_instance_id = %agent_id,
                connection_generation,
                error = %error,
                "Relay 无法持久化心跳租约，拒绝确认续租"
            );
            return None;
        }
        if let Some(agent) = state.agents.get_mut(&agent_id)
            && agent.connection_generation == connection_generation
        {
            agent.persisted_lease_expires_at = agent.lease.expires_at;
        }
        Some(lease_expires_at)
    }

    #[allow(clippy::too_many_lines)]
    async fn pair_controller(
        &self,
        controller_id: ControllerInstanceId,
        controller_generation: u64,
        request: PairRequest,
    ) -> PairResult {
        let mut state = self.state.lock().await;
        let now = Utc::now();
        let now_instant = time::Instant::now();
        if active_controller(&state, controller_id, controller_generation).is_none() {
            return portal_access::reject_pair(
                &mut state,
                controller_id,
                request.request_id,
                PairingErrorCode::Rejected,
                "Controller 连接已经关闭或被替换",
            );
        }
        let (agent_id, connection_resume_token, managed_connection_id) = match self
            .resolve_pairing_target(&state, controller_id, &request, now, now_instant)
        {
            Ok(value) => value,
            Err((code, message)) => {
                // 仅当自动恢复失败明确证明属于当前 PortalAi 受管授权失效时，复用完整按连接清理函数摘槽，
                // 防止误摘 NativeAi/Human/新换绑连接，也避免遗漏 TCP、审批、在途请求与工具遥测。
                if let Some(expected_session) = request.expected_session_id
                    && let Some(connection_id) = self.should_detach_portal_slot_on_recovery_failure(
                        &state,
                        expected_session,
                        controller_id,
                        controller_generation,
                        &request,
                        code,
                        now_instant,
                    )
                {
                    portal_access::end_portal_binding_for_connection(
                        &mut state,
                        expected_session,
                        connection_id,
                        "受管恢复已终止，绑定已解除",
                        self.tool_telemetry(),
                    );
                    let agent_online = state
                        .agents
                        .values()
                        .find(|agent| agent.session_id == expected_session)
                        .is_some_and(|agent| agent.ready && agent.sender.is_some());
                    state
                        .portal_disconnects
                        .entry(connection_id)
                        .or_insert_with(|| {
                            portal_access::PortalDisconnectTracker::new(now_instant, agent_online)
                        });
                }
                return portal_access::reject_pair(
                    &mut state,
                    controller_id,
                    request.request_id,
                    code,
                    message,
                );
            }
        };
        let Some(agent) = state.agents.get(&agent_id) else {
            return PairResult {
                request_id: request.request_id,
                connection: None,
                connection_resume_token: None,
                error_code: Some(PairingErrorCode::Rejected),
                error: Some("Agent 不存在".to_owned()),
            };
        };
        if request
            .expected_session_id
            .is_some_and(|expected| expected != agent.session_id)
        {
            return PairResult {
                request_id: request.request_id,
                connection: None,
                connection_resume_token: None,
                error: Some("原会话已结束，控制码当前属于其他会话".to_owned()),
                error_code: Some(PairingErrorCode::SessionMismatch),
            };
        }
        if !agent.lease.is_valid_at(now) {
            return PairResult {
                request_id: request.request_id,
                connection: None,
                connection_resume_token: None,
                error_code: Some(if request.expected_session_id.is_some() {
                    PairingErrorCode::AgentOffline
                } else {
                    PairingErrorCode::UnknownOrExpired
                }),
                error: Some("控制码租约已经过期".to_owned()),
            };
        }
        if agent.sender.is_none() || !agent.ready {
            return PairResult {
                request_id: request.request_id,
                connection: None,
                connection_resume_token: None,
                error_code: Some(PairingErrorCode::AgentOffline),
                error: Some("Agent 当前离线，仍在等待恢复".to_owned()),
            };
        }
        let session_id = agent.session_id;
        let agent_permission_mode = agent.permission_mode;
        let agent_generation = agent.connection_generation;
        let mut connection = descriptor(agent, ConnectionState::Online);
        let agent_sender = agent.sender.clone();
        let Some(controller) = state.controllers.get(&controller_id) else {
            return PairResult {
                request_id: request.request_id,
                connection: None,
                connection_resume_token: None,
                error_code: Some(PairingErrorCode::Rejected),
                error: Some("Controller 连接已经关闭".to_owned()),
            };
        };
        if controller.connection_generation != controller_generation {
            return PairResult {
                request_id: request.request_id,
                connection: None,
                connection_resume_token: None,
                error_code: Some(PairingErrorCode::Rejected),
                error: Some("Controller 连接已经被替换".to_owned()),
            };
        }
        let controller_kind = controller.kind;
        let owner_id = controller.owner_id;
        if request.permission_mode == PermissionMode::ControllerApproved
            && controller_kind != ControllerKind::Ai
        {
            return PairResult {
                request_id: request.request_id,
                connection: None,
                connection_resume_token: None,
                error_code: Some(PairingErrorCode::Rejected),
                error: Some("ControllerApproved 只允许已认证 AI Controller 使用".to_owned()),
            };
        }
        let initializes_control = state.agents.get(&agent_id).is_some_and(|agent| {
            agent.hello.target_context.as_ref().is_some_and(|context| {
                context.capabilities.iter().any(|capability| {
                    capability.capability == "control_initialization_v1"
                        && capability.status == remoteops_domain::CapabilityAvailability::Available
                })
            })
        });
        let installation_grant = (controller_kind == ControllerKind::Ai
            && supports_installation_grants(&agent.hello))
        .then(|| {
            request.pairing_code.is_some()
                && managed_connection_id.is_none()
                && controller.installation_id.is_some_and(|id| {
                    self.enrollment_store()
                        .and_then(|store| store.has_device_grant(id, agent_id.as_uuid()))
                        .unwrap_or(false)
                })
        });
        let target_slot = match controller_kind {
            ControllerKind::Human => BindingSlot::Human,
            ControllerKind::Ai if managed_connection_id.is_some() => BindingSlot::PortalAi,
            ControllerKind::Ai => BindingSlot::NativeAi,
        };
        let (binding_messages, replaced_binding) = {
            let bindings = state.session_bindings.entry(session_id).or_default();
            if bindings
                .slot_for_controller_id(controller_id)
                .is_some_and(|existing_slot| existing_slot != target_slot)
            {
                return PairResult {
                    request_id: request.request_id,
                    connection: None,
                    connection_resume_token: None,
                    error: Some("同一控制端不能在同一会话重复占用多个通道".into()),
                    error_code: Some(PairingErrorCode::Rejected),
                };
            }
            if managed_connection_id.is_some() {
                // 通道 2（OpsCenter 门户控制通道）只与同通道内其他连接互斥，
                // 不阻塞通道 1（原生 AI MCP）与通道 3（人工运维远程桌面）。
                if bindings
                    .portal_ai
                    .as_ref()
                    .is_some_and(|binding| binding.controller_id != controller_id)
                {
                    return PairResult {
                        request_id: request.request_id,
                        connection: None,
                        connection_resume_token: None,
                        error: Some("受管目标门户通道已有其他控制连接".into()),
                        error_code: Some(PairingErrorCode::Rejected),
                    };
                }
                bindings.managed_connection_id = managed_connection_id;
            }
            if bindings
                .owner_id
                .is_some_and(|bound_owner_id| bound_owner_id != owner_id)
            {
                return PairResult {
                    request_id: request.request_id,
                    connection: None,
                    connection_resume_token: None,
                    error_code: Some(PairingErrorCode::Rejected),
                    error: Some("该 Agent Session 已绑定其他 Controller Owner".to_owned()),
                };
            }
            if bindings.owner_id.is_none() {
                bindings.owner_id = Some(owner_id);
                bindings.agent_permission_mode = agent_permission_mode;
            }

            let replaced_binding = bindings
                .get_slot(target_slot)
                .filter(|existing| {
                    existing.controller_id != controller_id
                        || existing.controller_generation != controller_generation
                        || existing.owner_id != owner_id
                })
                .cloned();
            if let Some(existing) = &replaced_binding {
                let _ = bindings.remove_slot(
                    target_slot,
                    existing.controller_id,
                    existing.controller_generation,
                );
                if target_slot == BindingSlot::PortalAi {
                    bindings.managed_connection_id = managed_connection_id;
                }
            }
            let new_binding = bindings.get_slot(target_slot).is_none();
            if new_binding {
                bindings.insert_slot(
                    target_slot,
                    SessionBinding {
                        installation_grant,
                        controller_id,
                        owner_id,
                        controller_kind,
                        controller_generation,
                        permission_mode: request.permission_mode,
                        binding_token: new_secret_token(),
                        controller_control_mode: None,
                        control_state: None,
                    },
                );
            } else if let Some(binding) = bindings.get_slot_mut(target_slot) {
                binding.permission_mode = request.permission_mode;
            }

            control::initialize_binding_state(bindings, session_id, agent_generation);
            if new_binding
                && initializes_control
                && target_slot.is_ai()
                && let Some(current) = bindings
                    .get_slot_mut(target_slot)
                    .and_then(|binding| binding.control_state.as_mut())
            {
                current.initialization_pending = true;
            }
            (
                bindings
                    .all_with_slots()
                    .map(|(slot, binding)| {
                        WireMessage::ControllerBinding(controller_binding(
                            session_id,
                            binding,
                            bindings.permission_mode_for_slot(slot),
                        ))
                    })
                    .collect::<Vec<_>>(),
                replaced_binding,
            )
        };
        let replaced_controller_sender = replaced_binding.as_ref().and_then(|binding| {
            let controller = state.controllers.get_mut(&binding.controller_id)?;
            if controller.connection_generation != binding.controller_generation {
                return None;
            }
            controller.sessions.remove(&session_id);
            Some(controller.sender.clone())
        });
        if let Some(binding) = &replaced_binding {
            state.approvals.retain(|_, approval| {
                approval.session_id != session_id
                    || approval.controller_id != binding.controller_id
                    || approval.controller_generation != binding.controller_generation
            });
            // 其他通道仍绑定时 Agent 保留已开始操作，不能提前遗忘原归属。
            let another_channel_remains =
                state
                    .session_bindings
                    .get(&session_id)
                    .is_some_and(|bindings| {
                        bindings
                            .all_with_slots()
                            .any(|(slot, _)| slot != target_slot)
                    });
            if !another_channel_remains {
                let dropped_requests: Vec<RequestId> = state
                    .in_flight
                    .iter()
                    .filter(|(_, request)| {
                        request.session_id == session_id
                            && request.controller_id == binding.controller_id
                            && request.controller_generation == binding.controller_generation
                    })
                    .map(|(req_id, _)| *req_id)
                    .collect();
                for req_id in &dropped_requests {
                    state.in_flight.remove(req_id);
                }
                if !dropped_requests.is_empty() {
                    tools::clear_requests(
                        self.tool_telemetry(),
                        &mut state.tool_state,
                        &dropped_requests,
                        "controller_replaced",
                        "控制连接已被替换",
                    );
                }
            }
        }
        if let Some(bindings) = state.session_bindings.get(&session_id) {
            apply_binding_descriptor(&mut connection, bindings, target_slot);
        }
        state
            .controllers
            .get_mut(&controller_id)
            .expect("Controller 已在同一锁内验证")
            .sessions
            .insert(session_id);
        if let Some(connection_id) = managed_connection_id {
            state.portal_disconnects.remove(&connection_id);
            if let Some(boot_id) = state.agents.get(&agent_id).map(|agent| agent.hello.boot_id) {
                state
                    .portal_active_by_agent
                    .insert(agent_id, (boot_id, session_id, connection_id));
            }
        }
        send_session_connection_update(
            &state,
            session_id,
            Some((controller_id, controller_generation)),
        );
        if let Some(agent) = state.agents.get_mut(&agent_id) {
            agent.ever_paired = true;
        }
        if let Err(error) = self.persist_state_locked(&state) {
            warn!(agent_instance_id = %agent_id, error = %error, "Relay 无法持久化 Agent 已配对标记");
        }
        if let Some(sender) = agent_sender {
            if let Some(binding) = &replaced_binding {
                let _ = sender.send(WireMessage::ControllerBindingRevoked {
                    session_id,
                    binding_token: binding.binding_token.clone(),
                });
            }
            for message in binding_messages {
                let _ = sender.send(message);
            }
            self.send_tool_catalog(&state, agent_id);
        }
        if let Some(sender) = replaced_controller_sender {
            let _ = sender.send(WireMessage::ConnectionRemoved {
                session_id,
                reason: "连接已由同一 Owner 的新 Controller 实例接管".to_owned(),
            });
        }
        PairResult {
            request_id: request.request_id,
            connection: Some(connection),
            connection_resume_token,
            error_code: None,
            error: None,
        }
    }

    // 现场只能释放本 Agent 当前会话的 AI 槽位；令牌区分同一控制端在同一代次的重新配对。
    async fn disconnect_binding_from_agent(
        &self,
        agent_id: AgentInstanceId,
        generation: u64,
        session: SessionId,
        token: &str,
    ) {
        let mut state = self.state.lock().await;
        let Some(agent_sender) = state
            .agents
            .get(&agent_id)
            .filter(|agent| {
                agent.ready
                    && agent.connection_generation == generation
                    && agent.session_id == session
                    && (agent.managed_target_id.is_none()
                        || agent.hello.pairing_mode == PairingMode::HybridManaged)
            })
            .and_then(|agent| agent.sender.clone())
        else {
            return;
        };
        let Some(bindings) = state.session_bindings.get_mut(&session) else {
            return;
        };
        // 仅允许现场断开通道 1（原生 AI）与通道 3（人工桌面），通道 2（受管门户）继续由门户控制。
        let binding = if bindings
            .ai
            .as_ref()
            .is_some_and(|b| constant_time_eq(b.binding_token.as_bytes(), token.as_bytes()))
        {
            bindings.suspended_ai_control_state = TakeoverSuspension::None;
            bindings.ai.take()
        } else if bindings
            .human
            .as_ref()
            .is_some_and(|b| constant_time_eq(b.binding_token.as_bytes(), token.as_bytes()))
        {
            bindings.human_takeover = false;
            bindings.human.take()
        } else {
            return;
        }
        .expect("已核对本代绑定");
        let human = binding.controller_kind == ControllerKind::Human;
        if bindings.is_empty() {
            state.session_bindings.remove(&session);
        }
        if human {
            desktop::close(&mut state, session);
            control::sync_ai_control_after_takeover(&mut state, session);
        }
        if let Some(controller) = state.controllers.get_mut(&binding.controller_id)
            && controller.connection_generation == binding.controller_generation
        {
            controller.sessions.remove(&session);
            let reason = if human {
                "现场人员已断开人工运维"
            } else {
                "现场人员已断开 AI 工程师连接"
            };
            let _ = controller.sender.send(WireMessage::ConnectionRemoved {
                session_id: session,
                reason: reason.into(),
            });
        }
        state.approvals.retain(|_, approval| {
            approval.session_id != session
                || approval.controller_id != binding.controller_id
                || approval.controller_generation != binding.controller_generation
        });
        let dropped_requests: Vec<RequestId> = state
            .in_flight
            .iter()
            .filter(|(_, request)| {
                request.session_id == session
                    && constant_time_eq(request.binding_token.as_bytes(), token.as_bytes())
            })
            .map(|(req_id, _)| *req_id)
            .collect();
        for req_id in &dropped_requests {
            state.in_flight.remove(req_id);
        }
        if !dropped_requests.is_empty() {
            tools::clear_requests(
                self.tool_telemetry(),
                &mut state.tool_state,
                &dropped_requests,
                "agent_disconnected_controller",
                "现场人员已断开连接",
            );
        }
        let _ = agent_sender.send(WireMessage::ControllerBindingRevoked {
            session_id: session,
            binding_token: binding.binding_token,
        });
        send_session_connection_update(&state, session, None);
    }

    #[allow(clippy::too_many_lines)]
    async fn release_controller_session(
        &self,
        controller_id: ControllerInstanceId,
        controller_generation: u64,
        request: ReleaseSessionRequest,
    ) -> ReleaseSessionResult {
        let mut state = self.state.lock().await;
        let Some(controller) = active_controller(&state, controller_id, controller_generation)
        else {
            return ReleaseSessionResult {
                request_id: request.request_id,
                session_id: request.session_id,
                released: false,
                error: Some("Controller 连接已经关闭或被替换".to_owned()),
            };
        };
        let controller_kind = controller.kind;
        let controller_snapshot = ControllerRecord {
            protocol_version: controller.protocol_version,
            peer_ip: controller.peer_ip,
            installation_id: controller.installation_id,
            sender: controller.sender.clone(),
            last_seen: controller.last_seen,
            sessions: BTreeSet::new(),
            owner_id: controller.owner_id,
            kind: controller.kind,
            connection_generation: controller.connection_generation,
            hostname: None,
            mac_address: None,
        };
        let current_slot = state
            .session_bindings
            .get(&request.session_id)
            .and_then(|bindings| {
                bindings.slot_for_controller(controller_id, controller_generation)
            });
        let owned_portal_connection = (current_slot == Some(BindingSlot::PortalAi))
            .then(|| {
                state
                    .session_bindings
                    .get(&request.session_id)
                    .and_then(|bindings| bindings.managed_connection_id)
            })
            .flatten();
        if let Some(connection_id) = owned_portal_connection {
            let result = self.close_managed_connection_by_id(&mut state, connection_id);
            if result.is_err() {
                // 首次关闭门户库写失败时，立即摘除本控制端已核实的 PortalAi 槽位并登记 0 秒强制补救，
                // 防止孤儿释放发后即忘、控制端继续发心跳导致该授权永久被判活。
                portal_access::end_portal_binding_for_connection(
                    &mut state,
                    request.session_id,
                    connection_id,
                    "受管远程访问已解绑，等待后台补救清理",
                    self.tool_telemetry(),
                );
                state.portal_force_close.insert(connection_id);
            }
            return ReleaseSessionResult {
                request_id: request.request_id,
                session_id: request.session_id,
                released: result.is_ok(),
                error: result.err().map(|_| "受管授权撤销失败，请重试".to_owned()),
            };
        }
        // 仅当控制端当前未占用该会话任何槽位（例如重连换代后尚未恢复绑槽）时，才按精确消费者身份兜底释放门户连接；
        // Hybrid 下持有 NativeAi / Human 槽位的控制端必须直接走普通解绑，绝不被通道 2 门户连接拦截。
        if current_slot.is_none() && controller_kind == ControllerKind::Ai {
            match self.release_unrebound_portal_connection_locked(
                &mut state,
                request.session_id,
                controller_id,
                &controller_snapshot,
            ) {
                Ok(portal_access::UnreboundPortalRelease::Closed) => {
                    return ReleaseSessionResult {
                        request_id: request.request_id,
                        session_id: request.session_id,
                        released: true,
                        error: None,
                    };
                }
                Ok(portal_access::UnreboundPortalRelease::OwnedByOther) => {
                    return ReleaseSessionResult {
                        request_id: request.request_id,
                        session_id: request.session_id,
                        released: false,
                        error: Some("当前控制端未持有该受管会话授权".to_owned()),
                    };
                }
                Ok(portal_access::UnreboundPortalRelease::NotApplicable) => {}
                Err(_) => {
                    return ReleaseSessionResult {
                        request_id: request.request_id,
                        session_id: request.session_id,
                        released: false,
                        error: Some("受管授权撤销失败，请重试".to_owned()),
                    };
                }
            }
        }
        let removed_binding = state
            .session_bindings
            .get_mut(&request.session_id)
            .and_then(|bindings| {
                bindings.remove_owned(controller_kind, controller_id, controller_generation)
            });
        if let Some(controller) = state.controllers.get_mut(&controller_id)
            && controller.connection_generation == controller_generation
        {
            controller.sessions.remove(&request.session_id);
        }
        if let Some((removed_slot, binding)) = &removed_binding {
            // 在同一状态锁内经非阻塞队列向 Agent 投递旧撤销，防止后续快速重绑超车。
            if let Some(agent_sender) = state
                .agents
                .values()
                .find(|agent| agent.session_id == request.session_id && agent.ready)
                .and_then(|agent| agent.sender.clone())
            {
                let _ = agent_sender.send(WireMessage::ControllerBindingRevoked {
                    session_id: request.session_id,
                    binding_token: binding.binding_token.clone(),
                });
            }
            if let Some(bindings) = state.session_bindings.get_mut(&request.session_id) {
                if *removed_slot == BindingSlot::Human {
                    bindings.human_takeover = false;
                }
                if bindings.is_empty() {
                    state.session_bindings.remove(&request.session_id);
                    let dropped_requests: Vec<RequestId> = state
                        .in_flight
                        .iter()
                        .filter(|(_, entry)| entry.session_id == request.session_id)
                        .map(|(req_id, _)| *req_id)
                        .collect();
                    for req_id in &dropped_requests {
                        state.in_flight.remove(req_id);
                    }
                    if !dropped_requests.is_empty() {
                        tools::clear_requests(
                            self.tool_telemetry(),
                            &mut state.tool_state,
                            &dropped_requests,
                            "connection_closed",
                            "会话已释放",
                        );
                    }
                }
            }
            if *removed_slot == BindingSlot::Human {
                desktop::close(&mut state, request.session_id);
                control::sync_ai_control_after_takeover(&mut state, request.session_id);
            }
            // 另一通道仍绑定时，解绑只撤销本通道执行权；在途归属保留至 Agent 终态。
            send_session_connection_update(&state, request.session_id, None);
        }
        state.approvals.retain(|_, approval| {
            approval.session_id != request.session_id
                || approval.controller_id != controller_id
                || approval.controller_generation != controller_generation
        });
        ReleaseSessionResult {
            request_id: request.request_id,
            session_id: request.session_id,
            released: true,
            error: None,
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn update_agent_permission_mode(
        &self,
        agent_id: AgentInstanceId,
        connection_generation: u64,
        permission_mode: PermissionMode,
    ) {
        let (agent_sender, binding_messages, controller_updates) = {
            let mut state = self.state.lock().await;
            let (session_id, agent_sender, initializes_control) = {
                let Some(agent) = state.agents.get_mut(&agent_id) else {
                    return;
                };
                if agent.connection_generation != connection_generation || !agent.ready {
                    return;
                }
                if agent.permission_mode == permission_mode {
                    return;
                }
                agent.permission_mode = permission_mode;
                let initializes_control =
                    agent.hello.target_context.as_ref().is_some_and(|context| {
                        context.capabilities.iter().any(|capability| {
                            capability.capability == "control_initialization_v1"
                                && capability.status
                                    == remoteops_domain::CapabilityAvailability::Available
                        })
                    });
                (agent.session_id, agent.sender.clone(), initializes_control)
            };
            desktop::close(&mut state, session_id);
            let previous_states = state
                .session_bindings
                .get(&session_id)
                .map(|bindings| {
                    BindingSlot::AI_SLOTS
                        .into_iter()
                        .map(|slot| {
                            (
                                slot,
                                bindings
                                    .get_slot(slot)
                                    .and_then(|binding| binding.control_state.clone()),
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if let Some(bindings) = state.session_bindings.get_mut(&session_id) {
                bindings.agent_permission_mode = permission_mode;
                // 仅在降级为 ReadOnly / ApprovalRequired 时由 initialize_slot_state 裁剪模式；
                // 升级放宽上限时不粗暴清空 control_state，避免抹掉接管挂起或初始化状态。
                if matches!(
                    permission_mode,
                    PermissionMode::ControllerApproved | PermissionMode::FullAccess
                ) && !bindings.taken_over()
                {
                    for (_, binding) in bindings.ai_bindings_mut() {
                        if let Some(current) = binding.control_state.as_mut()
                            && current.mode == ControllerControlMode::ExternalApproval
                        {
                            current.mode = ControllerControlMode::StepByStep;
                            current.source = None;
                            current.expires_at = None;
                            if initializes_control {
                                current.initialization_pending = true;
                            }
                            current.revision = control::next_revision();
                        }
                    }
                }
            }
            let updated_states = control::refresh_all_control_states(&mut state, session_id);
            let changed_controls = updated_states
                .into_iter()
                .filter_map(|(slot, updated)| {
                    let previous = previous_states
                        .iter()
                        .find(|(candidate, _)| *candidate == slot)
                        .and_then(|(_, state)| state.as_ref());
                    previous
                        .is_none_or(|old| {
                            !control::control_versions_match(old, &updated)
                                || old.initialization_pending != updated.initialization_pending
                        })
                        .then_some(updated)
                })
                .collect::<Vec<_>>();
            let binding_messages = state
                .session_bindings
                .get(&session_id)
                .map(|bindings| {
                    bindings
                        .all_with_slots()
                        .map(|(slot, binding)| {
                            WireMessage::ControllerBinding(controller_binding(
                                session_id,
                                binding,
                                bindings.permission_mode_for_slot(slot),
                            ))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let base_update = descriptor(
                state.agents.get(&agent_id).expect("Agent 应在同一锁内存在"),
                ConnectionState::Online,
            );
            let controller_updates = state
                .session_bindings
                .get(&session_id)
                .map(|bindings| {
                    bindings
                        .all_with_slots()
                        .filter_map(|(slot, binding)| {
                            state
                                .controllers
                                .get(&binding.controller_id)
                                .filter(|controller| {
                                    controller.connection_generation
                                        == binding.controller_generation
                                })
                                .map(|controller| {
                                    let mut update = base_update.clone();
                                    apply_binding_descriptor(&mut update, bindings, slot);
                                    (controller.sender.clone(), update)
                                })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if let Some(agent_sender) = &agent_sender {
                for message in &binding_messages {
                    let _ = agent_sender.send(message.clone());
                }
            }
            for (controller_sender, update) in &controller_updates {
                let _ = controller_sender.send(WireMessage::ConnectionUpdated(update.clone()));
            }
            for updated in &changed_controls {
                broadcast_control_state(&state, updated);
            }
            (agent_sender, binding_messages, controller_updates)
        };
        let _ = (agent_sender, binding_messages, controller_updates);
    }

    async fn update_controller_control_modes(
        &self,
        controller_id: ControllerInstanceId,
        connection_generation: u64,
        updates: Vec<ControllerControlModeUpdate>,
    ) {
        let mut state = self.state.lock().await;
        let Some(controller) = state.controllers.get(&controller_id) else {
            return;
        };
        if controller.connection_generation != connection_generation
            || controller.kind != ControllerKind::Ai
        {
            return;
        }
        let sessions = controller.sessions.iter().copied().collect::<Vec<_>>();
        for session_id in sessions {
            let slot = state
                .session_bindings
                .get(&session_id)
                .and_then(|bindings| {
                    bindings.slot_for_controller(controller_id, connection_generation)
                })
                .filter(|slot| slot.is_ai());
            if let Some(slot) = slot
                && let Some(current) =
                    control::refresh_control_state_for_slot(&mut state, session_id, slot)
            {
                broadcast_control_state(&state, &current);
            }
        }
        for update in updates {
            let Some(bindings) = state.session_bindings.get_mut(&update.session_id) else {
                continue;
            };
            let Some(slot) = bindings
                .slot_for_controller(controller_id, connection_generation)
                .filter(|slot| slot.is_ai())
            else {
                continue;
            };
            let permission_mode = bindings.permission_mode_for_slot(slot);
            let Some(binding) = bindings.get_slot_mut(slot) else {
                continue;
            };
            if binding.controller_control_mode == Some(update.mode) {
                continue;
            }
            binding.controller_control_mode = Some(update.mode);
            let message = WireMessage::ControllerBinding(controller_binding(
                update.session_id,
                binding,
                permission_mode,
            ));
            // 在同一状态锁内入队，避免旧模式通知越过后续更新或解绑。
            if let Some(sender) = state
                .agents
                .values()
                .find(|agent| agent.session_id == update.session_id && agent.ready)
                .and_then(|agent| agent.sender.as_ref())
            {
                let _ = sender.send(message);
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn forward_controller_request(
        &self,
        controller_id: ControllerInstanceId,
        controller_generation: u64,
        mut request: RemoteRequest,
        controller_sender: &Sender,
    ) {
        let mut state = self.state.lock().await;
        let Some(controller) = active_controller(&state, controller_id, controller_generation)
        else {
            send_request_error(
                controller_sender,
                &request,
                "controller_connection_replaced",
                "Controller 连接已经关闭或被替换",
            );
            return;
        };
        if !controller.sessions.contains(&request.session_id) {
            send_request_error(
                controller_sender,
                &request,
                "session_not_owned",
                "Controller 未绑定该 session_id",
            );
            return;
        }
        if !self.managed_request_allowed(
            &state,
            request.session_id,
            controller_id,
            controller_generation,
        ) {
            send_request_error(
                controller_sender,
                &request,
                "access_revoked",
                "当前目标访问授权已结束",
            );
            return;
        }
        if matches!(
            request.operation,
            RemoteOperation::ValidateResourceTool { .. }
                | RemoteOperation::PrepareBrowserPassword { .. }
                | RemoteOperation::FillBrowserPassword { .. }
        ) && (controller.protocol_version < 20
            || !state.agents.values().any(|agent| {
                agent.session_id == request.session_id && agent.hello.protocol_version >= 20
            }))
        {
            send_request_error(
                controller_sender,
                &request,
                "resource_tools_v2_unsupported",
                "该操作需要协议20的MCP、Relay和Agent",
            );
            return;
        }
        if let Err((code, message)) = self.check_tool_request(&state, &request) {
            tools::record_tool_rejected(
                self.tool_telemetry(),
                &state,
                &request,
                controller.kind,
                code,
                message,
            );
            send_request_error(controller_sender, &request, code, message);
            return;
        }
        if matches!(
            request.operation,
            RemoteOperation::DescribeHostCapabilities | RemoteOperation::QueryHostCapability { .. }
        ) && !state.agents.values().any(|agent| {
            agent.session_id == request.session_id && supports_host_business(&agent.hello)
        }) {
            send_request_error(
                controller_sender,
                &request,
                "host_business_unsupported",
                "目标未声明协议22及宿主业务能力，拒绝向旧Agent发送新操作",
            );
            return;
        }
        if request.operation.is_resource_tool()
            && !state
                .agents
                .values()
                .find(|agent| agent.session_id == request.session_id)
                .is_some_and(|agent| {
                    agent.hello.protocol_version >= 18
                        && agent.hello.target_context.as_ref().is_some_and(|context| {
                            context.schema_version == 1
                                && context.capabilities.iter().any(|status| {
                                    status.capability == "resource_tools_v1"
                                        && status.status
                                            == remoteops_domain::CapabilityAvailability::Available
                                })
                        })
                })
        {
            send_request_error(
                controller_sender,
                &request,
                "resource_tools_unsupported",
                "目标未启用资源工具协议v1",
            );
            return;
        }
        if request.operation.is_visual()
            && let Some(reason) = state
                .agents
                .values()
                .find(|agent| agent.session_id == request.session_id)
                .and_then(|agent| {
                    agent
                        .visual_context
                        .disabled_reason(agent.hello.target_context.as_ref())
                })
        {
            send_request_error(
                controller_sender,
                &request,
                reason,
                "目标产品或当前运行环境不允许图形操作",
            );
            return;
        }
        let controller_kind = controller.kind;
        let controller_owner_id = controller.owner_id;
        let Some((binding_slot, binding)) = state
            .session_bindings
            .get(&request.session_id)
            .and_then(|bindings| {
                bindings
                    .get_owned(controller_kind, controller_id, controller_generation)
                    .map(|(slot, binding)| (slot, binding.clone()))
            })
        else {
            send_request_error(
                controller_sender,
                &request,
                "binding_missing",
                "session_id 当前没有对应角色的 Controller 授权绑定或已经被替换",
            );
            return;
        };
        if binding.owner_id != controller_owner_id {
            send_request_error(
                controller_sender,
                &request,
                "binding_replaced",
                "Controller 授权绑定已经被替换",
            );
            return;
        }
        let Some(session_bindings) = state.session_bindings.get(&request.session_id) else {
            send_request_error(
                controller_sender,
                &request,
                "binding_missing",
                "session_id 当前没有 Controller Owner 绑定",
            );
            return;
        };
        if session_bindings.owner_id != Some(controller_owner_id) {
            send_request_error(
                controller_sender,
                &request,
                "owner_mismatch",
                "Controller Owner 与 Agent Session 绑定不匹配",
            );
            return;
        }
        if controller_kind == ControllerKind::Ai
            && !session_bindings.taken_over()
            && !matches!(session_bindings.visual_handoff, VisualHandoff::Ready)
            && matches!(
                request.operation,
                RemoteOperation::VisualInvoke { .. }
                    | RemoteOperation::VisualTypeText { .. }
                    | RemoteOperation::VisualSendInput { .. }
                    | RemoteOperation::VisualFocusWindow { .. }
            )
        {
            send_request_error(
                controller_sender,
                &request,
                "fresh_visual_observation_required",
                "人工已交还控制。请重新观察截图或控件树，再操作当前画面。",
            );
            return;
        }
        let mut permission_mode = session_bindings.permission_mode_for_slot(binding_slot);
        if state.in_flight.contains_key(&request.request_id) {
            send_request_error(
                controller_sender,
                &request,
                "request_id_in_use",
                "request_id 已经存在尚未完成的请求",
            );
            return;
        }

        if matches!(request.operation, RemoteOperation::EmergencyStop)
            && controller_kind == ControllerKind::Ai
        {
            send_request_error(
                controller_sender,
                &request,
                "human_only",
                "只有人工 Controller 可以接管、释放或紧急停止会话",
            );
            return;
        }

        if matches!(request.operation, RemoteOperation::EmergencyStop) {
            desktop::close(&mut state, request.session_id);
            tcp::close_session(&mut state, request.session_id, "会话已紧急停止");
            state
                .approvals
                .retain(|_, approval| approval.session_id != request.session_id);
            let stopped_request_ids: Vec<_> = state
                .in_flight
                .iter()
                .filter(|(_, in_flight)| {
                    in_flight.session_id == request.session_id
                        && in_flight.owner_id == controller_owner_id
                })
                .map(|(request_id, _)| *request_id)
                .collect();
            for stopped_request_id in stopped_request_ids {
                if let Some(in_flight) = state.in_flight.remove(&stopped_request_id)
                    && let Some(target_controller) = state.controllers.get(&in_flight.controller_id)
                {
                    let _ = target_controller.sender.send(WireMessage::Error {
                        code: "emergency_stopped".to_owned(),
                        message: "该请求已被 Human Owner 的紧急停止中断".to_owned(),
                        request_id: Some(stopped_request_id),
                    });
                }
            }
            let bindings = state
                .session_bindings
                .get_mut(&request.session_id)
                .expect("Controller Owner 绑定已在同一锁内验证");
            for binding in [
                &mut bindings.human,
                &mut bindings.ai,
                &mut bindings.portal_ai,
            ]
            .into_iter()
            .flatten()
            {
                binding.permission_mode = PermissionMode::ReadOnly;
                if binding.controller_kind == ControllerKind::Ai {
                    binding.control_state = None;
                }
            }
            bindings.human_takeover = true;
            bindings.suspended_ai_control_state = TakeoverSuspension::None;
            bindings.suspended_portal_ai_control_state = TakeoverSuspension::None;
            permission_mode = PermissionMode::ReadOnly;
        }

        request.source = controller_kind.event_source();
        request.operation =
            self.normalize_session_operation(&state, request.session_id, request.operation);
        if controller_kind == ControllerKind::Ai
            && matches!(
                &request.operation,
                RemoteOperation::HumanTakeover | RemoteOperation::ReleaseHumanTakeover
            )
        {
            send_request_error(
                controller_sender,
                &request,
                "human_only",
                "只有人工 Controller 可以接管、释放或紧急停止会话",
            );
            return;
        }
        let human_takeover = state
            .session_bindings
            .get(&request.session_id)
            .is_some_and(SessionBindings::taken_over);
        if controller_kind == ControllerKind::Ai
            && human_takeover
            && !ai_operation_allowed_after_takeover(&self.policy, &request.operation)
        {
            send_request_error(
                controller_sender,
                &request,
                "ai_write_suspended",
                "人工已接管该会话，AI 只能继续执行只读操作",
            );
            return;
        }
        if let RemoteOperation::CancelRequest {
            request_id: target_request_id,
        } = &request.operation
        {
            let Some(target) = state.in_flight.get(target_request_id) else {
                send_request_error(
                    controller_sender,
                    &request,
                    "cancel_target_not_found",
                    "目标请求不存在或已经完成",
                );
                return;
            };
            if target.session_id != request.session_id {
                send_request_error(
                    controller_sender,
                    &request,
                    "cancel_target_session_mismatch",
                    "不能取消其他 session_id 的请求",
                );
                return;
            }
            let owns_target = target.controller_id == controller_id
                && target.controller_generation == controller_generation;
            if target.owner_id != controller_owner_id {
                send_request_error(
                    controller_sender,
                    &request,
                    "cancel_target_owner_mismatch",
                    "不能取消其他 Controller Owner 的请求",
                );
                return;
            }
            if controller_kind == ControllerKind::Ai && !owns_target {
                send_request_error(
                    controller_sender,
                    &request,
                    "cancel_target_not_owned",
                    "AI 只能取消自己发起的请求",
                );
                return;
            }
            if controller_kind == ControllerKind::Human
                && target.controller_kind != ControllerKind::Ai
                && !owns_target
            {
                send_request_error(
                    controller_sender,
                    &request,
                    "cancel_target_not_owned",
                    "人工 Controller 只能取消自己的请求或同会话 AI 请求",
                );
                return;
            }
        }

        if controller_kind == ControllerKind::Ai
            && control::requires_control_proof(&self.policy, &request.operation)
        {
            match control::validate_control_proof(&binding, permission_mode, &request) {
                Ok(mode) => permission_mode = mode,
                Err(reason) => {
                    send_request_error(
                        controller_sender,
                        &request,
                        "control_authorization_required",
                        reason,
                    );
                    return;
                }
            }
        }
        let approval = match self.policy.evaluate_with_mode(
            permission_mode,
            request.source,
            &request.operation,
        ) {
            PolicyDecision::Allow => {
                request.approval_id = None;
                ApprovalState::NotRequired
            }
            PolicyDecision::Deny { reason } => {
                send_request_error(controller_sender, &request, "policy_denied", &reason);
                return;
            }
            PolicyDecision::RequireApproval { reason, .. } => {
                let Some(approval_id) = request.approval_id else {
                    send_request_error(controller_sender, &request, "approval_required", &reason);
                    return;
                };
                let Some(record) = state.approvals.get(&approval_id) else {
                    send_request_error(
                        controller_sender,
                        &request,
                        "approval_not_granted",
                        "审批不存在、已过期或已经消费",
                    );
                    return;
                };
                if record.state != ApprovalState::Approved
                    || record.expires_at <= Utc::now()
                    || record.session_id != request.session_id
                    || !approval_operations_match(&record.operation, &request.operation)
                    || record.controller_id != controller_id
                    || record.owner_id != controller_owner_id
                    || record.controller_generation != controller_generation
                    || record.controller_kind != controller_kind
                {
                    send_request_error(
                        controller_sender,
                        &request,
                        "approval_not_granted",
                        "审批未批准、已过期或与请求及 Controller 身份不匹配",
                    );
                    return;
                }
                state.approvals.remove(&approval_id);
                ApprovalState::Approved
            }
        };

        let Some((agent_id, agent_sender)) = state
            .agents
            .iter()
            .find(|(_, agent)| agent.session_id == request.session_id && agent.ready)
            .and_then(|(agent_id, agent)| agent.sender.clone().map(|sender| (*agent_id, sender)))
        else {
            send_request_error(
                controller_sender,
                &request,
                "agent_offline",
                "Agent 当前离线",
            );
            return;
        };

        if matches!(request.operation, RemoteOperation::CloseConnection) {
            let has_other_bindings =
                state
                    .session_bindings
                    .get(&request.session_id)
                    .is_some_and(|bindings| {
                        [
                            BindingSlot::Human,
                            BindingSlot::NativeAi,
                            BindingSlot::PortalAi,
                        ]
                        .into_iter()
                        .any(|slot| slot != binding_slot && bindings.get_slot(slot).is_some())
                    });
            if has_other_bindings {
                // Hybrid 多通道共存时绝不关闭其他通道桌面或向 Agent 转发整会话 CloseConnection；
                // 直接返回成功响应，由紧随其后的 ReleaseSessionRequest 按当前绑定令牌隔离撤销。
                let _ = controller_sender.send(WireMessage::RemoteResponse(RemoteResponse {
                    request_id: request.request_id,
                    session_id: request.session_id,
                    exit_code: Some(0),
                    summary: "多通道会话已转为仅解绑当前控制端，保留同会话其他控制端资源"
                        .to_owned(),
                    error_code: None,
                    payload_base64: None,
                    sha256: None,
                    details: None,
                }));
                return;
            }
            desktop::close(&mut state, request.session_id);
        }
        if matches!(request.operation, RemoteOperation::ReleaseHumanTakeover) {
            desktop::release_input(&mut state, request.session_id);
        }
        let takeover_state = match &request.operation {
            RemoteOperation::HumanTakeover => Some(true),
            RemoteOperation::ReleaseHumanTakeover => Some(false),
            _ => None,
        };
        let connection_state_changed = takeover_state.is_some()
            || matches!(&request.operation, RemoteOperation::EmergencyStop);
        let previous_takeover = if let Some(next_state) = takeover_state {
            let bindings = state
                .session_bindings
                .get_mut(&request.session_id)
                .expect("Controller 角色绑定已在同一锁内验证");
            let previous = bindings.human_takeover;
            bindings.human_takeover = next_state;
            if previous != next_state {
                bindings.visual_handoff = VisualHandoff::ObserveAgain;
            }
            Some(previous)
        } else {
            None
        };
        let previous_ai_controls = state
            .session_bindings
            .get(&request.session_id)
            .map(|bindings| {
                BindingSlot::AI_SLOTS
                    .into_iter()
                    .map(|slot| {
                        (
                            slot,
                            bindings
                                .get_slot(slot)
                                .and_then(|binding| binding.control_state.clone()),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let updated_ai_controls =
            control::refresh_all_control_states(&mut state, request.session_id);
        if controller_kind == ControllerKind::Ai
            && matches!(
                request.operation,
                RemoteOperation::VisualObserve {
                    include_screenshot: true,
                    ..
                } | RemoteOperation::VisualObserve {
                    include_ui_tree: true,
                    ..
                }
            )
            && let Some(bindings) = state.session_bindings.get_mut(&request.session_id)
            && !bindings.taken_over()
            && !matches!(bindings.visual_handoff, VisualHandoff::Ready)
        {
            bindings.visual_handoff = VisualHandoff::Waiting(request.request_id);
        }
        let context_query = if matches!(request.operation, RemoteOperation::GetTargetContext)
            && let Some(agent) = state.agents.get_mut(&agent_id)
        {
            agent
                .visual_context
                .begin(agent.hello.target_context.as_ref())
                .map(|sequence| (agent.connection_generation, sequence))
        } else {
            None
        };
        {
            let state_ref = &mut *state;
            tools::track_tool_start(
                &mut state_ref.tool_state,
                state_ref.agents.get(&agent_id),
                &request,
                controller_kind,
            );
        }
        state.in_flight.insert(
            request.request_id,
            InFlightRequest {
                context_query,
                binding_token: binding.binding_token.clone(),
                control_state: binding.control_state.clone(),
                agent_id,
                session_id: request.session_id,
                controller_id,
                owner_id: controller_owner_id,
                controller_generation,
                controller_kind,
                source: request.source,
                approval,
                previous_takeover,
            },
        );
        let binding_messages = if matches!(
            request.operation,
            RemoteOperation::EmergencyStop
                | RemoteOperation::HumanTakeover
                | RemoteOperation::ReleaseHumanTakeover
        ) {
            state
                .session_bindings
                .get(&request.session_id)
                .map(|bindings| {
                    bindings
                        .all_with_slots()
                        .map(|(slot, binding)| {
                            WireMessage::ControllerBinding(controller_binding(
                                request.session_id,
                                binding,
                                bindings.permission_mode_for_slot(slot),
                            ))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        } else {
            vec![WireMessage::ControllerBinding(controller_binding(
                request.session_id,
                &binding,
                permission_mode,
            ))]
        };
        let tcp_rules = if matches!(request.operation, RemoteOperation::CreateTcpForward { .. }) {
            match Self::register_tcp_forward(
                &mut state,
                controller_id,
                controller_generation,
                &request,
            ) {
                Ok(rules) => Some(rules),
                Err(error) => {
                    state.in_flight.remove(&request.request_id);
                    send_request_error(controller_sender, &request, "tcp_forward_rejected", &error);
                    return;
                }
            }
        } else {
            None
        };
        let authorized = AuthorizedRemoteRequest {
            request: request.clone(),
            authorization: RelayAuthorization {
                controller_instance_id: controller_id,
                owner_id: controller_owner_id,
                controller_kind,
                permission_mode,
                binding_token: binding.binding_token,
                approval,
            },
        };
        let request_message = tcp_rules.map_or_else(
            || WireMessage::AuthorizedRemoteRequest(authorized.clone()),
            |rules| WireMessage::TcpForwardAuthorized {
                authorized: authorized.clone(),
                rules,
            },
        );
        let binding_failed = binding_messages
            .into_iter()
            .any(|message| agent_sender.send(message).is_err());
        if binding_failed || agent_sender.send(request_message).is_err() {
            tools::track_tool_send_failed(
                self.tool_telemetry(),
                &mut state.tool_state,
                request.request_id,
            );
            tcp::close(&mut state, request.request_id, "Agent 转发授权发送失败");
            state.in_flight.remove(&request.request_id);
            if let Some(previous_takeover) = previous_takeover {
                state
                    .session_bindings
                    .get_mut(&request.session_id)
                    .expect("Controller 角色绑定已在同一锁内验证")
                    .human_takeover = previous_takeover;
                control::sync_ai_control_after_takeover(&mut state, request.session_id);
            }
            send_request_error(
                controller_sender,
                &request,
                "agent_disconnected",
                "Agent 传输连接已经断开",
            );
            return;
        }
        if connection_state_changed {
            send_session_connection_update(&state, request.session_id, None);
            for (slot, updated) in &updated_ai_controls {
                let previous = previous_ai_controls
                    .iter()
                    .find(|(candidate, _)| candidate == slot)
                    .and_then(|(_, state)| state.as_ref());
                if previous.is_none_or(|old| {
                    !control::control_versions_match(old, updated)
                        || old.initialization_pending != updated.initialization_pending
                }) {
                    control::broadcast_control_state(&state, updated);
                }
            }
        }
        info!(
            request_id = %request.request_id,
            session_id = %request.session_id,
            ?controller_kind,
            "Relay 已记录请求归属并转发授权请求"
        );
    }

    #[allow(clippy::too_many_lines)]
    async fn forward_agent_message(
        &self,
        agent_id: AgentInstanceId,
        connection_generation: u64,
        message: WireMessage,
    ) {
        let senders = {
            let mut state = self.state.lock().await;
            let Some(agent) = state.agents.get(&agent_id) else {
                return;
            };
            if agent.connection_generation != connection_generation || !agent.ready {
                return;
            }
            let session_id = agent.session_id;
            let Some((request_id, terminal)) = agent_message_request(&message) else {
                warn!(agent_instance_id = %agent_id, "丢弃没有 request_id 的 Agent 业务消息");
                return;
            };
            let Some(in_flight) = state.in_flight.get(&request_id).cloned() else {
                warn!(
                    agent_instance_id = %agent_id,
                    %request_id,
                    "丢弃未知或已完成请求的 Agent 消息"
                );
                return;
            };
            if in_flight.agent_id != agent_id || in_flight.session_id != session_id {
                warn!(
                    agent_instance_id = %agent_id,
                    %request_id,
                    "丢弃跨 Agent 或跨 session_id 的 Agent 消息"
                );
                return;
            }
            if let WireMessage::RemoteEvent(event) = &message
                && (event.session_id != session_id
                    || event.source != in_flight.source
                    || event.approval != in_flight.approval)
            {
                warn!(
                    agent_instance_id = %agent_id,
                    %request_id,
                    "丢弃来源、审批或 session_id 不匹配的 Agent 事件"
                );
                return;
            }
            if let WireMessage::RemoteResponse(response) = &message
                && response.session_id != session_id
            {
                warn!(
                    agent_instance_id = %agent_id,
                    %request_id,
                    "丢弃跨 session_id 的 Agent 响应"
                );
                return;
            }
            tools::track_tool_response(self.tool_telemetry(), &mut state.tool_state, &message);
            if matches!(&message, WireMessage::Error { .. })
                || matches!(&message,WireMessage::RemoteResponse(response) if response.error_code.is_some() || response.exit_code!=Some(0))
            {
                tcp::close(&mut state, request_id, "Agent 未成功建立转发授权");
            }
            let original_binding_active = in_flight_binding_is_active(&state, &in_flight);
            if original_binding_active
                && terminal
                && let Some((generation, sequence)) = in_flight.context_query
                && generation == connection_generation
                && let Some(agent) = state.agents.get_mut(&agent_id)
            {
                agent.visual_context.finish(
                    sequence,
                    agent.hello.target_context.as_ref(),
                    &message,
                );
            }
            let mut senders = Vec::new();
            if original_binding_active
                && let Some(controller) = state.controllers.get(&in_flight.controller_id)
                && controller.connection_generation == in_flight.controller_generation
                && controller.kind == in_flight.controller_kind
                && (controller.protocol_version >= 20
                    || !matches!(&message, WireMessage::RemoteEvent(event) if matches!(event.payload, remoteops_domain::EventPayload::ResourceToolProgress { .. } | remoteops_domain::EventPayload::OperationRequested { operation: RemoteOperation::ValidateResourceTool { .. } | RemoteOperation::PrepareBrowserPassword { .. } | RemoteOperation::FillBrowserPassword { .. } })))
            {
                senders.push(controller.sender.clone());
            }
            if in_flight.controller_kind == ControllerKind::Ai
                && let Some(human_binding) = state
                    .session_bindings
                    .get(&session_id)
                    .and_then(|bindings| bindings.get_slot(BindingSlot::Human))
                && human_binding.controller_id != in_flight.controller_id
                && human_binding.owner_id == in_flight.owner_id
                && let Some(human_controller) = state
                    .controllers
                    .get(&human_binding.controller_id)
                    .filter(|controller| {
                        controller.connection_generation == human_binding.controller_generation
                            && (controller.protocol_version >= 20 || !matches!(&message, WireMessage::RemoteEvent(event) if matches!(event.payload, remoteops_domain::EventPayload::ResourceToolProgress { .. } | remoteops_domain::EventPayload::OperationRequested { operation: RemoteOperation::ValidateResourceTool { .. } | RemoteOperation::PrepareBrowserPassword { .. } | RemoteOperation::FillBrowserPassword { .. } })))
                    })
            {
                senders.push(human_controller.sender.clone());
            }
            if terminal && let Some(completed) = state.in_flight.remove(&request_id) {
                if original_binding_active {
                    if completed.controller_kind == ControllerKind::Ai
                        && let WireMessage::RemoteResponse(response) = &message
                        && let Some(bindings) = state.session_bindings.get_mut(&session_id)
                        && !bindings.taken_over()
                        && matches!(bindings.visual_handoff, VisualHandoff::Waiting(id) if id == request_id)
                    {
                        let observed = response.error_code.is_none()
                            && response.details.as_ref().is_some_and(|v| {
                                v.get("state").and_then(|s| s.as_str()) == Some("ready")
                                    && (v
                                        .get("screenshot_base64")
                                        .and_then(|s| s.as_str())
                                        .is_some_and(|s| !s.is_empty())
                                        || v.pointer("/ui_tree/available")
                                            .and_then(serde_json::Value::as_bool)
                                            == Some(true))
                            });
                        bindings.visual_handoff = if observed {
                            VisualHandoff::Ready
                        } else {
                            VisualHandoff::ObserveAgain
                        };
                    }
                    control::renew_after_success(&mut state, &completed, &message);
                }
                let failed = matches!(
                    &message,
                    WireMessage::RemoteResponse(response)
                        if response.error_code.is_some()
                );
                if failed
                    && original_binding_active
                    && let Some(previous_takeover) = completed.previous_takeover
                    && let Some(bindings) = state.session_bindings.get_mut(&session_id)
                {
                    bindings.human_takeover = previous_takeover;
                    control::sync_ai_control_after_takeover(&mut state, session_id);
                    send_session_connection_update(&state, session_id, None);
                }
            }
            senders
        };
        for sender in senders {
            let _ = sender.send(message.clone());
        }
    }

    async fn forward_connection_update(&self, update: ConnectionDescriptor) {
        let deliveries = {
            let state = self.state.lock().await;
            let Some(bindings) = state.session_bindings.get(&update.session_id) else {
                return;
            };
            bindings
                .all_with_slots()
                .filter_map(|(slot, binding)| {
                    state
                        .controllers
                        .get(&binding.controller_id)
                        .filter(|controller| {
                            controller.connection_generation == binding.controller_generation
                        })
                        .map(|controller| {
                            let mut per_channel = update.clone();
                            apply_binding_descriptor(&mut per_channel, bindings, slot);
                            (controller.sender.clone(), per_channel)
                        })
                })
                .collect::<Vec<_>>()
        };
        for (sender, per_channel) in deliveries {
            let _ = sender.send(WireMessage::ConnectionUpdated(per_channel));
        }
    }

    async fn mark_agent_disconnected(&self, agent_id: AgentInstanceId, connection_generation: u64) {
        let (update, failures) = {
            let mut state = self.state.lock().await;
            let now_instant = time::Instant::now();
            let now_utc = Utc::now();
            let disconnected_meta = if let Some(agent) = state.agents.get_mut(&agent_id) {
                if agent.connection_generation == connection_generation {
                    agent.sender = None;
                    agent.ready = false;
                    let session_id = agent.session_id;
                    let boot_id = agent.hello.boot_id;
                    let lease_valid = agent.lease.is_valid_at(now_utc);
                    let update = descriptor(agent, ConnectionState::Reconnecting);
                    if let Some(bindings) = state.session_bindings.get_mut(&session_id) {
                        for (_, binding) in bindings.ai_bindings_mut() {
                            binding.controller_control_mode = None;
                            binding.control_state = None;
                        }
                    }
                    Some((boot_id, session_id, lease_valid, update))
                } else {
                    None
                }
            } else {
                None
            };
            // Agent 断线瞬间若租约仍有效，立即暂停同 boot/session 活动门户连接的失联宽限累计，
            // 不依赖后台周期扫描，防止 SQLite 退避期间把离线时长误计入宽限期。
            if let Some((boot_id, session_id, true, _)) = &disconnected_meta
                && let Some(&(tracked_boot, tracked_session, conn_id)) =
                    state.portal_active_by_agent.get(&agent_id)
                && tracked_boot == *boot_id
                && tracked_session == *session_id
                && let Some(tracker) = state.portal_disconnects.get_mut(&conn_id)
            {
                tracker.pause(now_instant);
            }
            let update = disconnected_meta.map(|(_, _, _, update)| update);
            let mut failures = Vec::new();
            if let Some(descriptor) = &update {
                tools::clear_session(
                    self.tool_telemetry(),
                    &mut state.tool_state,
                    descriptor.session_id,
                );
                let abandoned: Vec<_> = state
                    .in_flight
                    .iter()
                    .filter(|(_, request)| request.agent_id == agent_id)
                    .map(|(request_id, request)| (*request_id, request.clone()))
                    .collect();
                for (request_id, request) in abandoned {
                    state.in_flight.remove(&request_id);
                    if let Some(controller) = state.controllers.get(&request.controller_id)
                        && controller.connection_generation == request.controller_generation
                        && controller.kind == request.controller_kind
                    {
                        failures.push((controller.sender.clone(), request_id));
                    }
                }
            }
            (update, failures)
        };
        if let Some(update) = update {
            self.forward_connection_update(update).await;
        }
        for (sender, request_id) in failures {
            let _ = sender.send(WireMessage::Error {
                code: "agent_disconnected".to_owned(),
                message: "Agent 传输连接已经断开，尚未完成的请求已终止".to_owned(),
                request_id: Some(request_id),
            });
        }
    }

    async fn touch_controller(&self, controller_id: ControllerInstanceId, generation: u64) -> bool {
        let mut state = self.state.lock().await;
        let Some(controller) = state.controllers.get_mut(&controller_id) else {
            return false;
        };
        if controller.connection_generation != generation {
            return false;
        }
        controller.last_seen = time::Instant::now();
        true
    }

    async fn remove_controller(
        &self,
        controller_id: ControllerInstanceId,
        connection_generation: u64,
    ) {
        self.remove_controller_before(controller_id, connection_generation, None)
            .await;
    }

    async fn remove_controller_before(
        &self,
        controller_id: ControllerInstanceId,
        connection_generation: u64,
        stale_before: Option<time::Instant>,
    ) {
        let mut state = self.state.lock().await;
        let _ = remove_controller_locked(
            &mut state,
            controller_id,
            connection_generation,
            stale_before,
            self.tool_telemetry(),
        );
    }

    async fn cleanup_stale_controllers(&self) {
        let stale_before = time::Instant::now() - CONTROLLER_IDLE_TIMEOUT;
        let stale = {
            let state = self.state.lock().await;
            state
                .controllers
                .iter()
                .filter(|(_, controller)| controller.last_seen <= stale_before)
                .map(|(id, controller)| (*id, controller.connection_generation))
                .collect::<Vec<_>>()
        };
        for (id, generation) in stale {
            // 在删除锁内再次检查活性，防止与刚收到的心跳或新代次竞态。
            self.remove_controller_before(id, generation, Some(stale_before))
                .await;
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn cleanup_expired(&self) {
        self.cleanup_stale_controllers().await;
        {
            let mut state = self.state.lock().await;
            self.prune_desktops(&mut state);
            self.prune_tcp_locked(&mut state);
        }
        let now = Utc::now();
        let (notifications, failures) = {
            let mut state = self.state.lock().await;
            state
                .approvals
                .retain(|_, approval| approval.expires_at > now);
            let reclaimed_tests = reclaim_expired_test_codes(&mut state, now);
            // 未完成恢复令牌交接的连接只保留很短时间，避免占用在线槽位和注册配额。
            let pending_ids = state
                .agents
                .iter()
                .filter(|(_, agent)| {
                    !agent.ready && now - agent.last_seen >= AGENT_WELCOME_ACK_TIMEOUT
                })
                .map(|(agent_id, _)| *agent_id)
                .collect::<Vec<_>>();
            let mut removed_unconfirmed = false;
            for agent_id in pending_ids {
                // 首次握手未完成 AgentResumeCommitAck（含刚写完 resume_token 但 previous 为 Absent）同样回收，
                // 避免半握手连接跳过 30 秒回收长期占槽。
                let discard_unconfirmed = state.agents.get(&agent_id).is_some_and(|agent| {
                    (agent.resume_token.is_none()
                        || matches!(
                            agent.previous_resume_token,
                            Some(PreviousResumeToken::Absent)
                        ))
                        && !agent.ever_paired
                        && !state.session_bindings.contains_key(&agent.session_id)
                });
                if discard_unconfirmed {
                    if let Some(mut agent) = state.agents.remove(&agent_id) {
                        if let Some(sender) = agent.sender.take() {
                            sender.slow_consumer.notify_one();
                        }
                        remove_pairing_index(&mut state, agent.lease.pairing_code.as_ref());
                        removed_unconfirmed = true;
                        info!(
                            agent_instance_id = %agent_id,
                            "已回收超时未确认恢复令牌的新建 Agent 注册"
                        );
                    }
                } else if let Some(agent) = state.agents.get_mut(&agent_id) {
                    if let Some(sender) = agent.sender.take() {
                        sender.slow_consumer.notify_one();
                    }
                    agent.pending_resume = None;
                }
            }
            let expired_ids: Vec<_> = state
                .agents
                .iter()
                .filter(|(_, agent)| !agent.lease.is_valid_at(now) && !agent.lease_expired)
                .map(|(agent_id, _)| *agent_id)
                .collect();
            let mut notifications = Vec::new();
            let mut failures = Vec::new();
            for agent_id in expired_ids {
                let Some((session_id, update)) = state.agents.get_mut(&agent_id).map(|agent| {
                    if let Some(sender) = agent.sender.take() {
                        sender.slow_consumer.notify_one();
                    }
                    agent.ready = false;
                    agent.lease_expired = true;
                    (
                        agent.session_id,
                        descriptor(agent, ConnectionState::Offline),
                    )
                }) else {
                    continue;
                };
                if let Some(bindings) = state.session_bindings.get_mut(&session_id) {
                    for (_, binding) in bindings.ai_bindings_mut() {
                        binding.controller_control_mode = None;
                        binding.control_state = None;
                    }
                }
                if let Some(bindings) = state.session_bindings.get(&session_id) {
                    for (slot, binding) in bindings.all_with_slots() {
                        if let Some(controller) = state.controllers.get(&binding.controller_id)
                            && controller.connection_generation == binding.controller_generation
                        {
                            let mut per_channel = update.clone();
                            apply_binding_descriptor(&mut per_channel, bindings, slot);
                            notifications.push((controller.sender.clone(), per_channel));
                        }
                    }
                }
                state
                    .approvals
                    .retain(|_, approval| approval.session_id != session_id);
                let abandoned = state
                    .in_flight
                    .iter()
                    .filter(|(_, request)| request.session_id == session_id)
                    .map(|(request_id, request)| (*request_id, request.clone()))
                    .collect::<Vec<_>>();
                for (request_id, request) in abandoned {
                    state.in_flight.remove(&request_id);
                    if let Some(controller) = state.controllers.get(&request.controller_id)
                        && controller.connection_generation == request.controller_generation
                    {
                        failures.push((controller.sender.clone(), request_id));
                    }
                }
                info!(
                    agent_instance_id = %agent_id,
                    session_id = %session_id,
                    "Agent 在线租约已过期，恢复身份继续保留"
                );
            }
            let removable_ids = state
                .agents
                .iter()
                .filter(|(_, agent)| {
                    agent.lease_expired
                        && agent.sender.is_none()
                        && !agent.ever_paired
                        && !state.session_bindings.contains_key(&agent.session_id)
                        && now - agent.lease.expires_at >= UNPAIRED_AGENT_RETENTION
                })
                .map(|(agent_id, _)| *agent_id)
                .collect::<Vec<_>>();
            let removed_any = !removable_ids.is_empty();
            for agent_id in removable_ids {
                if let Some(agent) = state.agents.remove(&agent_id) {
                    remove_pairing_index(&mut state, agent.lease.pairing_code.as_ref());
                    info!(agent_instance_id = %agent_id, "已回收长期过期且未配对的 Agent 身份");
                }
            }
            if (removed_any || removed_unconfirmed || reclaimed_tests || state.state_dirty)
                && self.persist_state_locked(&state).is_ok()
            {
                state.state_dirty = false;
            } else if removed_any || removed_unconfirmed || reclaimed_tests {
                state.state_dirty = true;
                warn!("Relay 无法持久化租约清理结果，将在后续周期重试");
            }
            self.reconcile_portal_connections_locked(&mut state, time::Instant::now(), now);
            (notifications, failures)
        };
        for (sender, descriptor) in notifications {
            let _ = sender.send(WireMessage::ConnectionUpdated(descriptor));
        }
        for (sender, request_id) in failures {
            let _ = sender.send(WireMessage::Error {
                code: "agent_lease_expired".to_owned(),
                message: "Agent 在线租约已过期，尚未完成的请求已终止".to_owned(),
                request_id: Some(request_id),
            });
        }
    }
}

const PERSISTED_STATE_VERSION: u16 = 3;

fn append_audit(
    state: &mut RelayState,
    action: &str,
    target: Option<String>,
    success: bool,
    source: &str,
    summary: &str,
) {
    let id = state
        .audit_log
        .last()
        .map_or(1, |event| event.id.saturating_add(1));
    state.audit_log.push(AdminAuditEvent {
        id,
        timestamp: Utc::now(),
        action: action.to_owned(),
        target,
        success,
        source: source.to_owned(),
        summary: summary.to_owned(),
    });
    if state.audit_log.len() > MAX_AUDIT_EVENTS {
        let remove = state.audit_log.len() - MAX_AUDIT_EVENTS;
        state.audit_log.drain(0..remove);
    }
}

/// The existing disconnect cleanup, shared with atomic installation revocation.
/// 在同一状态锁内经非阻塞出站队列投递 `ControllerBindingRevoked`，避免快速重连的新绑定超车旧撤销，
/// 同时返回并登记被解绑的受管门户连接标识以启动单调时钟宽限计时。
fn remove_controller_locked(
    state: &mut RelayState,
    controller_id: ControllerInstanceId,
    connection_generation: u64,
    stale_before: Option<time::Instant>,
    tool_telemetry: Option<&tools::ToolTelemetryRuntime>,
) -> Vec<Uuid> {
    if state
        .controllers
        .get(&controller_id)
        .is_none_or(|controller| {
            controller.connection_generation != connection_generation
                || stale_before.is_some_and(|deadline| controller.last_seen > deadline)
        })
    {
        return Vec::new();
    }
    let now_instant = time::Instant::now();
    let controller = state
        .controllers
        .remove(&controller_id)
        .expect("Controller 已在同一锁内验证");
    controller.sender.slow_consumer.notify_one();
    let mut removed_portal_ids = Vec::new();
    for session_id in controller.sessions {
        let managed_connection_id = state
            .session_bindings
            .get(&session_id)
            .and_then(|bindings| bindings.managed_connection_id);
        let removed_binding = state
            .session_bindings
            .get_mut(&session_id)
            .and_then(|bindings| {
                bindings.remove_owned(controller.kind, controller_id, connection_generation)
            });
        if let Some((removed_slot, binding)) = removed_binding {
            if removed_slot == BindingSlot::PortalAi
                && let Some(connection_id) = managed_connection_id
            {
                let agent_online = state
                    .agents
                    .values()
                    .find(|agent| agent.session_id == session_id)
                    .is_some_and(|agent| agent.ready && agent.sender.is_some());
                state
                    .portal_disconnects
                    .entry(connection_id)
                    .or_insert_with(|| {
                        portal_access::PortalDisconnectTracker::new(now_instant, agent_online)
                    });
                removed_portal_ids.push(connection_id);
            }
            if let Some(agent_sender) = state
                .agents
                .values()
                .find(|agent| agent.session_id == session_id && agent.ready)
                .and_then(|agent| agent.sender.clone())
            {
                let _ = agent_sender.send(WireMessage::ControllerBindingRevoked {
                    session_id,
                    binding_token: binding.binding_token,
                });
            }
            if let Some(bindings) = state.session_bindings.get_mut(&session_id) {
                if removed_slot == BindingSlot::Human {
                    bindings.human_takeover = false;
                }
                if bindings.is_empty() {
                    state.session_bindings.remove(&session_id);
                    // 最后一个绑定被撤销时，沿用 Agent 的整 session 清理边界并同步清理工具遥测。
                    let dropped_requests: Vec<RequestId> = state
                        .in_flight
                        .iter()
                        .filter(|(_, request)| request.session_id == session_id)
                        .map(|(req_id, _)| *req_id)
                        .collect();
                    for req_id in &dropped_requests {
                        state.in_flight.remove(req_id);
                    }
                    if !dropped_requests.is_empty() {
                        tools::clear_requests(
                            tool_telemetry,
                            &mut state.tool_state,
                            &dropped_requests,
                            "controller_disconnected",
                            "控制端已断开连接",
                        );
                    }
                }
            }
            if removed_slot == BindingSlot::Human {
                desktop::close(state, session_id);
                control::sync_ai_control_after_takeover(state, session_id);
            }
            send_session_connection_update(state, session_id, None);
        }
    }
    state.approvals.retain(|_, approval| {
        approval.controller_id != controller_id
            || approval.controller_generation != connection_generation
    });
    // 保留在途请求的原代次；断线不等于 Agent 已确认取消。
    removed_portal_ids
}

/// Append to the complete JSON filename, including its extension, so arbitrary legacy
/// state filenames cannot collide with the separate enrollment database.
fn enrollment_database_path(state_path: &Path) -> PathBuf {
    let mut filename = state_path.as_os_str().to_os_string();
    filename.push(".mcp.sqlite3");
    PathBuf::from(filename)
}

fn token_fingerprint(token: &str) -> Option<String> {
    if token.is_empty() {
        return None;
    }
    Some(hex::encode(Sha256::digest(token.as_bytes())))
}

impl Relay {
    pub(crate) fn validate_admin_password(
        &self,
        value: &str,
        admin_token: &str,
    ) -> Result<(), &'static str> {
        crate::admin_credentials::password(
            value,
            &[
                &self.ai_controller_token,
                &self.human_controller_token,
                admin_token,
            ],
        )
    }
}

fn hash_admin_password(password: &str) -> AdminPasswordHash {
    let salt = SaltString::generate(&mut rand::rngs::OsRng);
    let digest = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .expect("Argon2id 密码哈希生成不应失败")
        .to_string();
    AdminPasswordHash {
        algorithm: Some("argon2id".to_owned()),
        salt: salt.to_string(),
        digest,
    }
}

fn verify_admin_password(password: &str, stored: &AdminPasswordHash) -> bool {
    match stored.algorithm.as_deref() {
        Some("argon2id") => PasswordHash::new(&stored.digest).is_ok_and(|hash| {
            Argon2::default()
                .verify_password(password.as_bytes(), &hash)
                .is_ok()
        }),
        None => constant_time_bytes_eq(
            password_digest(password, &stored.salt).as_bytes(),
            stored.digest.as_bytes(),
        ),
        _ => false,
    }
}

fn password_digest(password: &str, salt: &str) -> String {
    hex::encode(Sha256::digest(
        format!("remoteops-admin-password-v1:{salt}:{password}").as_bytes(),
    ))
}

fn constant_time_bytes_eq(left: &[u8], right: &[u8]) -> bool {
    let maximum = left.len().max(right.len());
    let mut difference = left.len() ^ right.len();
    for index in 0..maximum {
        difference |= usize::from(left.get(index).copied().unwrap_or_default())
            ^ usize::from(right.get(index).copied().unwrap_or_default());
    }
    difference == 0
}

fn legacy_agent_was_paired() -> bool {
    true
}

fn validate_global_guide(guide: &GlobalGuide) -> anyhow::Result<()> {
    if guide.markdown.len() > 32 * 1024 || guide.markdown.contains('\0') {
        bail!("RemoteOps 全局操作指引最多 32 KiB，且不能包含 NUL 字符");
    }
    Ok(())
}

// 旧磁盘格式的迁移只作用于状态快照，不放宽在线 AgentHello 的必填字段。
fn decode_persisted_state(contents: &str) -> anyhow::Result<PersistedRelayState> {
    let mut value: serde_json::Value = serde_json::from_str(contents)?;
    let version = value
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .context("Relay 状态文件缺少版本")?;
    if version == 1 {
        let agents = value
            .get_mut("agents")
            .and_then(serde_json::Value::as_array_mut)
            .context("旧 Relay 状态缺少 Agent 列表")?;
        for agent in agents {
            let record = agent.as_object_mut().context("旧 Agent 状态必须是对象")?;
            let hello = record
                .get_mut("hello")
                .and_then(serde_json::Value::as_object_mut)
                .context("旧 Agent 状态缺少身份快照")?;
            hello.insert(
                "boot_id".to_owned(),
                serde_json::to_value(AgentBootId::new())?,
            );
            record.insert("legacy_boot".to_owned(), true.into());
            record.insert("retired_boots".to_owned(), serde_json::json!([]));
        }
        value["version"] = PERSISTED_STATE_VERSION.into();
    } else if version == 2 {
        value["version"] = PERSISTED_STATE_VERSION.into();
    } else if version != u64::from(PERSISTED_STATE_VERSION) {
        bail!("Relay 状态文件版本 {version} 不受支持，当前版本为 {PERSISTED_STATE_VERSION}");
    }
    Ok(serde_json::from_value(value)?)
}

fn load_persisted_state(path: &Path, state: &mut RelayState) -> anyhow::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let contents = std::fs::read_to_string(path)
        .with_context(|| format!("无法读取 Relay 状态文件 {}", path.display()))?;
    let persisted = decode_persisted_state(&contents)
        .with_context(|| format!("Relay 状态文件格式无效：{}", path.display()))?;
    if persisted
        .admin_password_hash
        .as_ref()
        .and_then(|hash| hash.algorithm.as_deref())
        .is_some_and(|algorithm| algorithm != "argon2id")
    {
        bail!("Relay 状态文件包含无法识别的管理密码哈希格式，请重置密码");
    }
    if persisted.version != PERSISTED_STATE_VERSION {
        bail!(
            "Relay 状态文件版本 {} 不受支持，当前版本为 {}",
            persisted.version,
            PERSISTED_STATE_VERSION
        );
    }
    let now = Utc::now();
    state.audit_log = persisted.audit_log;
    state.admin_password_hash = persisted.admin_password_hash;
    state.global_guide = persisted.global_guide;
    persisted
        .tcp_forward_policy
        .validate()
        .map_err(anyhow::Error::msg)?;
    state.tcp.policy = persisted.tcp_forward_policy;
    validate_global_guide(&state.global_guide)?;
    let mut session_ids = BTreeSet::new();
    ensure_agent_capacity(persisted.agents.len().saturating_sub(1))?;
    for persisted_agent in persisted.agents {
        if persisted_agent.hello.agent_instance_id != persisted_agent.lease.agent_instance_id {
            bail!("Relay 状态文件中的 Agent 身份与租约不一致");
        }
        if persisted_agent
            .resume_token
            .as_deref()
            .is_some_and(str::is_empty)
        {
            bail!("Relay 状态文件中的恢复令牌不能为空字符串");
        }
        if persisted_agent.connection_generation == 0 {
            bail!("Relay 状态文件中的连接代次必须大于零");
        }
        if persisted_agent.retired_boots.len() > MAX_UNCONFIRMED_BOOTS
            || persisted_agent
                .retired_boots
                .contains(&persisted_agent.hello.boot_id)
        {
            bail!("Relay 状态文件中的 Agent 启动边界无效");
        }
        let agent_id = persisted_agent.hello.agent_instance_id;
        let pairing_code = persisted_agent.lease.pairing_code.clone();
        if state.agents.contains_key(&agent_id)
            || pairing_code
                .as_ref()
                .is_some_and(|code| state.pairing_index.contains_key(code))
        {
            bail!("Relay 状态文件包含重复的 Agent 或控制码");
        }
        if !session_ids.insert(persisted_agent.session_id) {
            bail!("Relay 状态文件包含重复的 session_id");
        }
        let mut hello = persisted_agent.hello;
        // 恢复令牌只用于当前握手，不重复写回内存快照。
        hello.resume_token = None;
        hello.managed_enrollment = None;
        insert_pairing_index(state, pairing_code.as_ref(), agent_id);
        let lease_expired = !persisted_agent.lease.is_valid_at(now);
        let persisted_lease_expires_at = persisted_agent.lease.expires_at;
        state.agents.insert(
            agent_id,
            AgentRecord {
                visual_context: visual_context::VisualContext::default(),
                hello,
                lease: persisted_agent.lease,
                test_pairing: persisted_agent.test_pairing,
                resume_token: persisted_agent.resume_token,
                previous_resume_token: persisted_agent.previous_resume_token,
                legacy_boot: persisted_agent.legacy_boot,
                retired_boots: persisted_agent.retired_boots,
                pending_resume: None,
                managed_target_id: persisted_agent.managed_target_id,
                connection_generation: persisted_agent.connection_generation,
                ready: false,
                session_id: persisted_agent.session_id,
                sender: None,
                last_seen: now,
                persisted_lease_expires_at,
                ever_paired: persisted_agent.ever_paired,
                lease_expired,
                permission_mode: PermissionMode::ApprovalRequired,
            },
        );
    }
    reclaim_expired_test_codes(state, now);
    validate_persisted_test_codes(state)
}

fn validate_persisted_test_codes(state: &RelayState) -> anyhow::Result<()> {
    let mut test_codes = BTreeSet::new();
    for (agent_id, agent) in &state.agents {
        if let Some(test) = &agent.test_pairing
            && (!test_codes.insert(test.code.clone())
                || state.pairing_index.get(&test.code).is_some_and(|owner| {
                    owner != agent_id
                        || agent.hello.test_key_fingerprint.as_ref() != Some(&test.fingerprint)
                }))
        {
            bail!("Relay 状态文件包含重复的测试控制码");
        }
    }
    Ok(())
}

fn save_persisted_state(path: &Path, state: &RelayState) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .with_context(|| format!("无法创建 Relay 状态目录 {}", parent.display()))?;
    let agents = state
        .agents
        .values()
        .map(|agent| {
            let mut hello = agent.hello.clone();
            hello.resume_token = None;
            hello.managed_enrollment = None;
            PersistedAgent {
                hello,
                managed_target_id: agent.managed_target_id.clone(),
                lease: agent.lease.clone(),
                test_pairing: agent.test_pairing.clone(),
                resume_token: agent.resume_token.clone(),
                previous_resume_token: agent.previous_resume_token.clone(),
                legacy_boot: agent.legacy_boot,
                retired_boots: agent.retired_boots.clone(),
                session_id: agent.session_id,
                connection_generation: agent.connection_generation,
                ever_paired: agent.ever_paired,
            }
        })
        .collect::<Vec<_>>();
    let contents = serde_json::to_vec_pretty(&PersistedRelayState {
        tcp_forward_policy: state.tcp.policy.clone(),
        version: PERSISTED_STATE_VERSION,
        agents,
        audit_log: state.audit_log.clone(),
        admin_password_hash: state.admin_password_hash.clone(),
        global_guide: state.global_guide.clone(),
    })?;
    let file_name = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .context("Relay 状态文件名无效")?;
    let temporary_path = parent.join(format!(
        ".{file_name}.tmp-{}-{}",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write_and_commit = || -> anyhow::Result<()> {
        {
            let mut file = options.open(&temporary_path).with_context(|| {
                format!("无法创建 Relay 状态临时文件 {}", temporary_path.display())
            })?;
            file.write_all(&contents)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        std::fs::rename(&temporary_path, path)
            .with_context(|| format!("无法提交 Relay 状态文件 {}", path.display()))?;
        Ok(())
    };
    if let Err(error) = write_and_commit() {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(error);
    }
    #[cfg(unix)]
    OpenOptions::new()
        .read(true)
        .open(parent)
        .with_context(|| format!("无法打开 Relay 状态目录 {}", parent.display()))?
        .sync_all()
        .with_context(|| format!("无法同步 Relay 状态目录 {}", parent.display()))?;
    Ok(())
}

fn active_controller(
    state: &RelayState,
    controller_id: ControllerInstanceId,
    connection_generation: u64,
) -> Option<&ControllerRecord> {
    state
        .controllers
        .get(&controller_id)
        .filter(|controller| controller.connection_generation == connection_generation)
}

fn approval_failure(
    request_id: remoteops_domain::RequestId,
    session_id: SessionId,
    operation: RemoteOperation,
    reason: &str,
) -> ApprovalResult {
    ApprovalResult {
        request_id,
        session_id,
        operation,
        approval_id: None,
        state: ApprovalState::Rejected,
        reason: reason.to_owned(),
        expires_at: None,
    }
}

fn normalize_operation(policy: &DefaultPolicy, mut operation: RemoteOperation) -> RemoteOperation {
    set_operation_readonly(&mut operation, false);
    let readonly = policy.classify(&operation) == RiskLevel::ReadOnly;
    set_operation_readonly(&mut operation, readonly);
    operation
}

fn ai_operation_allowed_after_takeover(
    policy: &DefaultPolicy,
    operation: &RemoteOperation,
) -> bool {
    !matches!(
        operation,
        RemoteOperation::HumanTakeover | RemoteOperation::ReleaseHumanTakeover
    ) && policy.classify(operation) == RiskLevel::ReadOnly
}

fn in_flight_binding_is_active(state: &RelayState, request: &InFlightRequest) -> bool {
    state
        .session_bindings
        .get(&request.session_id)
        .and_then(|bindings| {
            bindings.get_owned(
                request.controller_kind,
                request.controller_id,
                request.controller_generation,
            )
        })
        .is_some_and(|(_, binding)| {
            binding.owner_id == request.owner_id
                && constant_time_eq(
                    binding.binding_token.as_bytes(),
                    request.binding_token.as_bytes(),
                )
        })
}

fn agent_message_request(message: &WireMessage) -> Option<(RequestId, bool)> {
    match message {
        WireMessage::RemoteResponse(response) => Some((response.request_id, true)),
        WireMessage::RemoteEvent(event) => event.request_id.map(|request_id| (request_id, false)),
        WireMessage::Error {
            request_id: Some(request_id),
            ..
        } => Some((*request_id, true)),
        _ => None,
    }
}

fn set_operation_readonly(operation: &mut RemoteOperation, readonly: bool) {
    match operation {
        RemoteOperation::RunCommand {
            readonly: declared, ..
        }
        | RemoteOperation::RunShellCommand {
            readonly: declared, ..
        }
        | RemoteOperation::RunSsh {
            readonly: declared, ..
        }
        | RemoteOperation::RunSerialQuery {
            readonly: declared, ..
        }
        | RemoteOperation::RunSerialBatch {
            readonly: declared, ..
        } => *declared = readonly,
        _ => {}
    }
}

fn send_request_error(sender: &Sender, request: &RemoteRequest, code: &str, message: &str) {
    let _ = sender.send(WireMessage::Error {
        code: code.to_owned(),
        message: message.to_owned(),
        request_id: Some(request.request_id),
    });
}

// 新运行结束旧协助；通知与状态修改共用锁，迟到恢复结果不能重新建立旧会话。
fn end_restarted_session(state: &mut RelayState, session_id: SessionId) {
    end_session(
        state,
        session_id,
        "Agent 已重新启动，请获取新控制码后重新配对",
    );
}

fn end_session(state: &mut RelayState, session_id: SessionId, reason: &str) {
    desktop::close(state, session_id);
    state.session_bindings.remove(&session_id);
    state
        .approvals
        .retain(|_, approval| approval.session_id != session_id);
    let abandoned = state
        .in_flight
        .iter()
        .filter(|(_, request)| request.session_id == session_id)
        .map(|(id, request)| (*id, request.clone()))
        .collect::<Vec<_>>();
    for (request_id, request) in abandoned {
        state.in_flight.remove(&request_id);
        if let Some(controller) = state.controllers.get(&request.controller_id)
            && controller.connection_generation == request.controller_generation
        {
            let _ = controller.sender.send(WireMessage::Error {
                code: "session_ended".to_owned(),
                message: "Agent 已重新启动，原会话请求已结束".to_owned(),
                request_id: Some(request_id),
            });
        }
    }
    for controller in state.controllers.values_mut() {
        if controller.sessions.remove(&session_id) {
            let _ = controller.sender.send(WireMessage::ConnectionRemoved {
                session_id,
                reason: reason.to_owned(),
            });
        }
    }
}

fn option_secret_eq(expected: Option<&str>, supplied: Option<&str>) -> bool {
    match (expected, supplied) {
        (None, None) => true,
        (Some(left), Some(right)) => constant_time_eq(left.as_bytes(), right.as_bytes()),
        _ => false,
    }
}

fn resume_token_matches(agent: &AgentRecord, supplied: Option<&String>) -> bool {
    option_secret_eq(agent.resume_token.as_deref(), supplied.map(String::as_str))
        || agent
            .previous_resume_token
            .as_ref()
            .is_some_and(|previous| match previous {
                PreviousResumeToken::Absent => supplied.is_none(),
                PreviousResumeToken::Token(token) => {
                    option_secret_eq(Some(token.as_str()), supplied.map(String::as_str))
                }
            })
}

fn supports_installation_grants(hello: &AgentHello) -> bool {
    hello.target_context.as_ref().is_some_and(|context| {
        context.capabilities.iter().any(|cap| {
            cap.capability == "managed_install_grant_v1"
                && cap.status == remoteops_domain::CapabilityAvailability::Available
        })
    })
}

fn controller_binding(
    session_id: SessionId,
    binding: &SessionBinding,
    permission_mode: PermissionMode,
) -> ControllerBinding {
    ControllerBinding {
        installation_grant: binding.installation_grant,
        session_id,
        controller_instance_id: binding.controller_id,
        owner_id: binding.owner_id,
        controller_kind: binding.controller_kind,
        permission_mode,
        binding_token: binding.binding_token.clone(),
        controller_control_mode: binding.controller_control_mode,
        control_state: binding.control_state.clone(),
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let maximum = left.len().max(right.len());
    let mut difference = left.len() ^ right.len();
    for index in 0..maximum {
        difference |= usize::from(left.get(index).copied().unwrap_or_default())
            ^ usize::from(right.get(index).copied().unwrap_or_default());
    }
    difference == 0
}

fn descriptor(agent: &AgentRecord, state: ConnectionState) -> ConnectionDescriptor {
    let mut environment = agent.hello.environment.clone();
    // 兼容判断使用握手协议，不能由环境摘要覆盖。
    environment.protocol_version = agent.hello.protocol_version;
    ConnectionDescriptor {
        session_id: agent.session_id,
        agent_instance_id: agent.hello.agent_instance_id,
        display_index: 0,
        alias: None,
        hostname: agent.hello.hostname.clone(),
        operating_system: agent.hello.operating_system.clone(),
        capabilities: agent.hello.capabilities.clone(),
        target_context: agent.hello.target_context.clone(),
        environment,
        credential_encryption_public_key: agent.hello.credential_encryption_public_key.clone(),
        credential_encryption_key_id: agent.hello.credential_encryption_key_id.clone(),
        mac_address: agent.hello.mac_address.clone(),
        state,
        role: SessionRole::HumanControl,
        permission_mode: agent.permission_mode,
        updated_at: Utc::now(),
    }
}

fn apply_session_bindings(descriptor: &mut ConnectionDescriptor, bindings: &SessionBindings) {
    descriptor.role = bindings.role();
    descriptor.permission_mode = bindings.permission_mode();
}

/// 按单个通道槽位计算对应的角色与权限：
/// - `permission_mode` 严格反映本通道自身权限（人工只读查看绝不污染 AI 通道，也不被 AI 权限覆盖）；
/// - `role` 对人工端保持会话级观测视图（便于识别是否有 AI 在活动或已人工接管），对 AI 端反映本 AI 通道角色。
fn apply_binding_descriptor(
    descriptor: &mut ConnectionDescriptor,
    bindings: &SessionBindings,
    slot: BindingSlot,
) {
    descriptor.role = match slot {
        BindingSlot::Human => bindings.role(),
        BindingSlot::NativeAi | BindingSlot::PortalAi => bindings.role_for_slot(slot),
    };
    descriptor.permission_mode = bindings.permission_mode_for_slot(slot);
}

fn send_session_connection_update(
    state: &RelayState,
    session_id: SessionId,
    excluded_controller: Option<(ControllerInstanceId, u64)>,
) {
    let Some(agent) = state
        .agents
        .values()
        .find(|agent| agent.session_id == session_id)
    else {
        return;
    };
    let Some(bindings) = state.session_bindings.get(&session_id) else {
        return;
    };
    let connection_state = if agent.ready && agent.sender.is_some() {
        ConnectionState::Online
    } else if agent.lease.is_valid_at(Utc::now()) {
        ConnectionState::Reconnecting
    } else {
        ConnectionState::Offline
    };
    let base_update = descriptor(agent, connection_state);
    for (slot, binding) in bindings.all_with_slots() {
        if excluded_controller.is_some_and(|(controller_id, generation)| {
            binding.controller_id == controller_id && binding.controller_generation == generation
        }) {
            continue;
        }
        if let Some(controller) = state.controllers.get(&binding.controller_id)
            && controller.connection_generation == binding.controller_generation
        {
            let mut per_channel = base_update.clone();
            apply_binding_descriptor(&mut per_channel, bindings, slot);
            let _ = controller
                .sender
                .send(WireMessage::ConnectionUpdated(per_channel));
        }
    }
}

fn supports_host_business(hello: &AgentHello) -> bool {
    hello.protocol_version == remoteops_protocol::BRIDGE_PROTOCOL_VERSION
        && hello.target_context.as_ref().is_some_and(|context| {
            context.capabilities.iter().any(|status| {
                status.capability == "host_business_v1"
                    && status.status == remoteops_domain::CapabilityAvailability::Available
            })
        })
}

fn remove_pairing_index(state: &mut RelayState, code: Option<&AccessCode>) {
    if let Some(code) = code {
        state.pairing_index.remove(code);
    }
}
fn insert_pairing_index(
    state: &mut RelayState,
    code: Option<&AccessCode>,
    agent_id: AgentInstanceId,
) {
    if let Some(code) = code {
        state.pairing_index.insert(code.clone(), agent_id);
    }
}

fn reclaim_expired_test_codes(state: &mut RelayState, now: DateTime<Utc>) -> bool {
    let mut reclaimed = false;
    for agent in state.agents.values_mut() {
        if agent
            .test_pairing
            .as_ref()
            .is_some_and(|test| test.expires_at <= now)
        {
            let test = agent.test_pairing.take().expect("刚确认测试租约存在");
            if agent.lease.pairing_code.as_ref() == Some(&test.code) {
                state.pairing_index.remove(&test.code);
                agent.lease.pairing_code = None;
                agent.lease.expires_at = agent.lease.expires_at.min(now);
            }
            reclaimed = true;
        }
    }
    reclaimed
}

fn unique_pairing_code(
    state: &RelayState,
    portal: Option<&PortalStore>,
    mixed: bool,
) -> anyhow::Result<AccessCode> {
    // 保留 L、0、1；签发时避开容易与数字混淆的 I 和 O。
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut rng = rand::thread_rng();
    for _ in 0..100 {
        let value = if mixed {
            let candidate: String = (0..9)
                .map(|_| char::from(ALPHABET[rng.gen_range(0..ALPHABET.len())]))
                .collect();
            if !candidate.bytes().any(|b| b.is_ascii_digit())
                || !candidate.bytes().any(|b| b.is_ascii_uppercase())
            {
                continue;
            }
            candidate
        } else {
            format!("{:09}", rng.gen_range(0_u32..1_000_000_000))
        };
        let code = AccessCode::parse(value).map_err(|error| anyhow!(error))?;
        if !state.pairing_index.contains_key(&code)
            && !state.agents.values().any(|agent| {
                agent
                    .test_pairing
                    .as_ref()
                    .is_some_and(|test| test.code == code)
            })
            && !portal
                .map(|store| store.code_reserved(code.as_str(), Utc::now()))
                .transpose()?
                .unwrap_or(false)
        {
            return Ok(code);
        }
    }
    Err(anyhow!("无法生成唯一配对码"))
}

fn ensure_agent_capacity(current_count: usize) -> anyhow::Result<()> {
    if current_count >= MAX_REGISTERED_AGENTS {
        bail!("Relay 已达到 Agent 登记上限 {MAX_REGISTERED_AGENTS}");
    }
    Ok(())
}

fn new_secret_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    include!("relay_control_tests.rs");
    include!("relay_visual_context_tests.rs");
    include!("relay_tcp_tests.rs");
    include!("relay_enrollment_tests.rs");
    include!("relay_tool_tests.rs");
    include!("relay_tool_transfer_tests.rs");
    include!("relay_boot_tests.rs");
    include!("relay_bridge_tests.rs");
    include!("relay_portal_tests.rs");
    use std::path::PathBuf;

    use remoteops_domain::{
        Capability, CapabilitySet, EventPayload, EventSource, RequestId, ShellKind,
    };
    use remoteops_protocol::{AgentHello, AuthorizedRemoteRequest, ControllerHello};

    use super::*;

    const HUMAN_TOKEN: &str = "human-controller-token-32-bytes-minimum";
    const AI_TOKEN: &str = "ai-controller-token-value-32-bytes-min";

    fn test_channel() -> (Sender, mpsc::Receiver<WireMessage>) {
        let (sender, receiver, _) = outbound_channel();
        (sender, receiver)
    }

    struct TestStateFile {
        root: PathBuf,
        path: PathBuf,
    }

    impl TestStateFile {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "remoteops-relay-{name}-{}",
                Uuid::new_v4().simple()
            ));
            Self {
                path: root.join("relay-state.json"),
                root,
            }
        }
    }

    impl Drop for TestStateFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn relay(lease_lifetime: Duration) -> Relay {
        Relay::new(
            lease_lifetime,
            15,
            test_owner_id(),
            HUMAN_TOKEN.to_owned(),
            AI_TOKEN.to_owned(),
        )
    }

    fn persisted_relay(path: &Path, lease_lifetime: Duration) -> anyhow::Result<Relay> {
        Relay::new_with_state_path(
            lease_lifetime,
            15,
            test_owner_id(),
            HUMAN_TOKEN.to_owned(),
            AI_TOKEN.to_owned(),
            path,
        )
    }

    fn test_owner_id() -> ControllerOwnerId {
        ControllerOwnerId::from_uuid(Uuid::from_u128(1))
    }

    fn other_owner_id() -> ControllerOwnerId {
        ControllerOwnerId::from_uuid(Uuid::from_u128(2))
    }

    fn hello(agent_instance_id: AgentInstanceId, resume_token: Option<String>) -> AgentHello {
        AgentHello {
            test_key_fingerprint: None,
            target_context: None,
            pairing_mode: PairingMode::AutoPerBoot,
            managed_enrollment: None,
            protocol_version: PROTOCOL_VERSION,
            agent_instance_id,
            boot_id: AgentBootId::from_uuid(agent_instance_id.as_uuid()),
            resume_token,
            hostname: "LAB-WIN-A".to_owned(),
            operating_system: "Windows 11".to_owned(),
            capabilities: CapabilitySet::new([Capability::Cmd]),
            environment: remoteops_domain::EnvironmentProfile::empty(),
            credential_encryption_public_key: "test-public-key".to_owned(),
            credential_encryption_key_id: "test-key-id".to_owned(),
            mac_address: Some("00:11:22:33:44:55".to_owned()),
            supports_mixed_pairing_code: false,
            supports_agent_shutdown: true,
        }
    }

    async fn ready_agent(
        relay: &Relay,
        agent_id: AgentInstanceId,
        resume_token: Option<String>,
    ) -> (AgentRegistration, mpsc::Receiver<WireMessage>, SessionId) {
        let (sender, receiver) = test_channel();
        let registration = relay
            .register_agent(hello(agent_id, resume_token), sender)
            .await
            .expect("Agent 注册应成功");
        assert!(
            relay
                .commit_agent_resume(agent_id, registration.connection_generation)
                .await
        );
        let descriptor = relay
            .finalize_agent_resume(agent_id, registration.connection_generation)
            .await
            .expect("Agent 恢复令牌应完成确认");
        (registration, receiver, descriptor.session_id)
    }

    #[tokio::test]
    async fn new_agent_connects_without_pre_shared_secret_but_resume_still_requires_token() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (registration, _receiver, _session_id) = ready_agent(&relay, agent_id, None).await;
        let resumed = hello(agent_id, Some(registration.welcome.resume_token));
        let (resume_sender, _resume_receiver) = test_channel();
        assert!(relay.register_agent(resumed, resume_sender).await.is_ok());

        let invalid = hello(agent_id, Some("invalid-resume-token".to_owned()));
        let (invalid_sender, _invalid_receiver) = test_channel();
        assert!(relay.register_agent(invalid, invalid_sender).await.is_err());
    }

    #[tokio::test]
    async fn admin_snapshot_includes_agent_and_controller_host_identity() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (_registration, _receiver, _session_id) = ready_agent(&relay, agent_id, None).await;
        let controller_id = ControllerInstanceId::new();
        let (sender, _receiver) = test_channel();
        relay
            .register_controller(
                controller_id,
                test_owner_id(),
                ControllerKind::Ai,
                Some("MCP-CONSOLE-01".to_owned()),
                Some("00:AA:BB:CC:DD:EE".to_owned()),
                sender,
            )
            .await
            .expect("Controller 注册应成功");

        let snapshot = relay.admin_snapshot().await;
        assert_eq!(
            snapshot.agents[0].mac_address.as_deref(),
            Some("00:11:22:33:44:55")
        );
        assert_eq!(
            snapshot.controllers[0].hostname.as_deref(),
            Some("MCP-CONSOLE-01")
        );
        assert_eq!(
            snapshot.controllers[0].mac_address.as_deref(),
            Some("00:AA:BB:CC:DD:EE")
        );
    }

    async fn register_controller(
        relay: &Relay,
        kind: ControllerKind,
    ) -> (ControllerInstanceId, u64, mpsc::Receiver<WireMessage>) {
        register_controller_for_owner(relay, test_owner_id(), kind).await
    }

    async fn register_controller_for_owner(
        relay: &Relay,
        owner_id: ControllerOwnerId,
        kind: ControllerKind,
    ) -> (ControllerInstanceId, u64, mpsc::Receiver<WireMessage>) {
        let controller_id = ControllerInstanceId::new();
        let (sender, receiver) = test_channel();
        let generation = relay
            .register_controller(controller_id, owner_id, kind, None, None, sender)
            .await
            .expect("Controller 注册应成功");
        (controller_id, generation, receiver)
    }

    #[tokio::test]
    async fn control_mode_updates_notify_agent_only_for_current_ai_binding_changes() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let (ai_id, generation, _controller_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let result = relay
            .pair_controller(
                ai_id,
                generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code.clone(),
                    permission_mode: PermissionMode::FullAccess,
                },
            )
            .await;
        assert!(result.error.is_none());
        let initial_binding = match try_recv_legacy(&mut receiver).expect("配对应下发绑定") {
            WireMessage::ControllerBinding(binding) => binding,
            other => panic!("预期绑定，实际为 {other:?}"),
        };
        assert_eq!(initial_binding.controller_control_mode, None);
        while try_recv_legacy(&mut receiver).is_ok() {}

        let (other_ai, other_generation, _other_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let (human, human_generation, _human_receiver) =
            register_controller(&relay, ControllerKind::Human).await;
        for (controller_id, connection_generation) in [
            (ai_id, generation + 1),
            (other_ai, other_generation),
            (human, human_generation),
        ] {
            relay
                .update_controller_control_modes(
                    controller_id,
                    connection_generation,
                    vec![ControllerControlModeUpdate {
                        session_id,
                        mode: ControllerControlMode::FullAccess,
                    }],
                )
                .await;
            assert!(try_recv_legacy(&mut receiver).is_err());
        }

        for mode in [
            ControllerControlMode::StepByStep,
            ControllerControlMode::FullAccess,
            ControllerControlMode::Expired,
        ] {
            for duplicate in [false, true] {
                relay
                    .update_controller_control_modes(
                        ai_id,
                        generation,
                        vec![ControllerControlModeUpdate { session_id, mode }],
                    )
                    .await;
                if duplicate {
                    assert!(try_recv_legacy(&mut receiver).is_err());
                } else {
                    let WireMessage::ControllerBinding(binding) =
                        try_recv_legacy(&mut receiver).expect("模式变化应通知 Agent")
                    else {
                        panic!("预期 ControllerBinding");
                    };
                    assert_eq!(binding.controller_control_mode, Some(mode));
                    assert_eq!(binding.binding_token, initial_binding.binding_token);
                    assert_eq!(binding.permission_mode, initial_binding.permission_mode);
                }
            }
        }
    }

    #[tokio::test]
    async fn agent_resume_orders_snapshot_before_control_mode_updates_and_release() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, _receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let (ai_id, generation, _controller_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let result = relay
            .pair_controller(
                ai_id,
                generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code.clone(),
                    permission_mode: PermissionMode::FullAccess,
                },
            )
            .await;
        assert!(result.error.is_none());

        relay
            .mark_agent_disconnected(agent_id, agent.connection_generation)
            .await;
        let (sender, mut resumed_receiver) = test_channel();
        let resumed = relay
            .register_agent(hello(agent_id, Some(agent.welcome.resume_token)), sender)
            .await
            .expect("Agent 重连应成功");
        assert!(
            relay
                .commit_agent_resume(agent_id, resumed.connection_generation)
                .await
        );
        assert!(
            relay
                .finalize_agent_resume(agent_id, agent.connection_generation)
                .await
                .is_none()
        );
        assert!(try_recv_legacy(&mut resumed_receiver).is_err());
        relay
            .finalize_agent_resume(agent_id, resumed.connection_generation)
            .await
            .expect("Agent 恢复应成功");
        // 暂不消费恢复快照，随后模式更新必须排在快照之后，重复心跳不应追加消息。
        for _ in 0..2 {
            relay
                .update_controller_control_modes(
                    ai_id,
                    generation,
                    vec![ControllerControlModeUpdate {
                        session_id,
                        mode: ControllerControlMode::FullAccess,
                    }],
                )
                .await;
        }
        for expected_mode in [None, Some(ControllerControlMode::FullAccess)] {
            let WireMessage::ControllerBinding(binding) =
                try_recv_legacy(&mut resumed_receiver).expect("恢复和模式更新应按顺序下发")
            else {
                panic!("预期 ControllerBinding");
            };
            assert_eq!(binding.controller_control_mode, expected_mode);
        }
        assert!(try_recv_legacy(&mut resumed_receiver).is_err());
        assert!(
            relay
                .release_controller_session(
                    ai_id,
                    generation,
                    ReleaseSessionRequest {
                        request_id: RequestId::new(),
                        session_id,
                    },
                )
                .await
                .released
        );
        assert!(matches!(
            try_recv_legacy(&mut resumed_receiver).expect("恢复后解绑应通知 Agent"),
            WireMessage::ControllerBindingRevoked { session_id: revoked_session, .. }
                if revoked_session == session_id
        ));
        relay
            .update_controller_control_modes(
                ai_id,
                generation,
                vec![ControllerControlModeUpdate {
                    session_id,
                    mode: ControllerControlMode::StepByStep,
                }],
            )
            .await;
        assert!(try_recv_legacy(&mut resumed_receiver).is_err());
    }

    #[tokio::test]
    async fn agent_resume_snapshot_includes_latest_reported_control_mode() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, _receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let (ai_id, generation, _controller_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(
                    ai_id,
                    generation,
                    PairRequest {
                        expected_agent_id: None,
                        connection_resume_token: None,
                        expected_session_id: None,
                        request_id: RequestId::new(),
                        pairing_code: agent.welcome.pairing_code,
                        permission_mode: PermissionMode::FullAccess,
                    },
                )
                .await
                .error
                .is_none()
        );
        relay
            .mark_agent_disconnected(agent_id, agent.connection_generation)
            .await;
        let (sender, mut resumed_receiver) = test_channel();
        let resumed = relay
            .register_agent(hello(agent_id, Some(agent.welcome.resume_token)), sender)
            .await
            .expect("Agent 重连应成功");
        relay
            .update_controller_control_modes(
                ai_id,
                generation,
                vec![ControllerControlModeUpdate {
                    session_id,
                    mode: ControllerControlMode::StepByStep,
                }],
            )
            .await;
        assert!(
            relay
                .commit_agent_resume(agent_id, resumed.connection_generation)
                .await
        );
        relay
            .finalize_agent_resume(agent_id, resumed.connection_generation)
            .await
            .expect("Agent 恢复应成功");
        let WireMessage::ControllerBinding(binding) =
            resumed_receiver.try_recv().expect("恢复应下发绑定")
        else {
            panic!("预期 ControllerBinding");
        };
        assert!(resumed_receiver.try_recv().is_err());
        assert_eq!(
            binding.controller_control_mode,
            Some(ControllerControlMode::StepByStep)
        );
    }

    async fn controller_sender(relay: &Relay, controller_id: ControllerInstanceId) -> Sender {
        relay
            .state
            .lock()
            .await
            .controllers
            .get(&controller_id)
            .expect("Controller 应存在")
            .sender
            .clone()
    }

    async fn ai_sender(relay: &Relay, controller_id: ControllerInstanceId) -> Sender {
        controller_sender(relay, controller_id).await
    }

    include!("relay_desktop_tests.rs");

    async fn human_sender(relay: &Relay, controller_id: ControllerInstanceId) -> Sender {
        controller_sender(relay, controller_id).await
    }

    fn run_command(command: &str, readonly: bool) -> RemoteOperation {
        RemoteOperation::RunCommand {
            shell: ShellKind::WindowsPowerShell,
            command: command.to_owned(),
            readonly,
            timeout_secs: None,
        }
    }

    fn serial_query(command: &str, readonly: bool) -> RemoteOperation {
        RemoteOperation::RunSerialQuery {
            serial_session_id: "serial-1".to_owned(),
            command: command.to_owned(),
            line_ending: remoteops_domain::SerialLineEnding::Cr,
            profile: remoteops_domain::SerialTerminalProfile::HuaweiVrp,
            overall_timeout_millis: 30_000,
            idle_timeout_millis: 1_200,
            max_bytes: 128 * 1024,
            max_pages: 50,
            readonly,
        }
    }

    fn ssh_command(command: &str, readonly: bool) -> RemoteOperation {
        RemoteOperation::RunSsh {
            host: "192.0.2.10".to_owned(),
            port: 22,
            username: "operator".to_owned(),
            identity_file: None,
            known_hosts_file: None,
            command: command.to_owned(),
            readonly,
        }
    }

    #[test]
    fn serial_query_readonly_is_recomputed_from_the_command() {
        let policy = DefaultPolicy::default();

        let normalized = normalize_operation(&policy, serial_query("display version", false));
        assert!(matches!(
            normalized,
            RemoteOperation::RunSerialQuery { readonly: true, .. }
        ));

        let normalized = normalize_operation(&policy, serial_query("system-view", true));
        assert!(matches!(
            normalized,
            RemoteOperation::RunSerialQuery {
                readonly: false,
                ..
            }
        ));
        assert!(matches!(
            policy.evaluate(EventSource::Ai, &normalized),
            PolicyDecision::RequireApproval { .. }
        ));
    }

    #[test]
    fn serial_batch_readonly_is_recomputed_from_all_commands() {
        let policy = DefaultPolicy::default();

        let pure_display = RemoteOperation::RunSerialBatch {
            serial_session_id: "serial-1".to_owned(),
            commands: vec![
                "display version".to_owned(),
                "display ip interface brief".to_owned(),
            ],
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
        let normalized = normalize_operation(&policy, pure_display);
        assert!(matches!(
            normalized,
            RemoteOperation::RunSerialBatch { readonly: true, .. }
        ));
        assert_eq!(
            policy.evaluate(EventSource::Ai, &normalized),
            PolicyDecision::Allow
        );

        let mixed = RemoteOperation::RunSerialBatch {
            serial_session_id: "serial-1".to_owned(),
            commands: vec!["display version".to_owned(), "system-view".to_owned()],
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
            readonly: true,
        };
        let normalized = normalize_operation(&policy, mixed);
        assert!(matches!(
            normalized,
            RemoteOperation::RunSerialBatch {
                readonly: false,
                ..
            }
        ));
        assert!(matches!(
            policy.evaluate(EventSource::Ai, &normalized),
            PolicyDecision::RequireApproval {
                risk: RiskLevel::Mutating,
                ..
            }
        ));
    }

    #[test]
    fn ssh_readonly_is_recomputed_from_the_command() {
        let policy = DefaultPolicy::default();

        let normalized = normalize_operation(&policy, ssh_command("display version", false));
        assert!(matches!(
            normalized,
            RemoteOperation::RunSsh { readonly: true, .. }
        ));

        let normalized = normalize_operation(&policy, ssh_command("system-view", true));
        assert!(matches!(
            normalized,
            RemoteOperation::RunSsh {
                readonly: false,
                ..
            }
        ));
        assert!(matches!(
            policy.evaluate(EventSource::Ai, &normalized),
            PolicyDecision::RequireApproval {
                risk: RiskLevel::High,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn outbound_queue_is_bounded_and_signals_slow_consumer() {
        let (sender, _receiver, slow_consumer) = outbound_channel();
        for _ in 0..OUTBOUND_QUEUE_CAPACITY {
            sender
                .send(WireMessage::Heartbeat {
                    sent_at: Utc::now(),
                    controller_modes: Vec::new(),
                })
                .expect("容量内消息应入队");
        }
        assert!(
            sender
                .send(WireMessage::Heartbeat {
                    sent_at: Utc::now(),
                    controller_modes: Vec::new(),
                })
                .is_err(),
            "队列满时必须拒绝继续增长"
        );
        time::timeout(time::Duration::from_millis(50), slow_consumer.notified())
            .await
            .expect("队列满时必须唤醒连接关闭任务");
    }

    #[tokio::test]
    async fn client_hello_has_a_deadline() {
        let (_client, mut server) = tokio::io::duplex(64);
        let result = read_client_hello(&mut server, time::Duration::from_millis(10)).await;
        assert!(
            result
                .expect_err("没有首帧的客户端必须超时")
                .to_string()
                .contains("等待客户端 Hello 超时")
        );
    }

    #[test]
    fn agent_registry_has_a_hard_capacity() {
        assert!(ensure_agent_capacity(MAX_REGISTERED_AGENTS - 1).is_ok());
        assert!(ensure_agent_capacity(MAX_REGISTERED_AGENTS).is_err());
    }

    #[tokio::test]
    async fn rapid_agent_heartbeat_does_not_extend_lease() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (registration, _, _) = ready_agent(&relay, agent_id, None).await;
        {
            let mut state = relay.state.lock().await;
            state
                .agents
                .get_mut(&agent_id)
                .expect("Agent 应存在")
                .last_seen = Utc::now() - Duration::seconds(30);
        }
        assert!(
            relay
                .renew_agent(agent_id, registration.connection_generation)
                .await
                .is_some()
        );
        let renewed_expiry = relay
            .state
            .lock()
            .await
            .agents
            .get(&agent_id)
            .expect("Agent 应存在")
            .lease
            .expires_at;
        assert!(
            relay
                .renew_agent(agent_id, registration.connection_generation)
                .await
                .is_none(),
            "小于最小心跳间隔的请求不得再次续租"
        );
        assert_eq!(
            relay
                .state
                .lock()
                .await
                .agents
                .get(&agent_id)
                .expect("Agent 应存在")
                .lease
                .expires_at,
            renewed_expiry
        );
    }

    #[tokio::test]
    async fn accepted_heartbeat_does_not_always_advance_persisted_lease() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (registration, _, _) = ready_agent(&relay, agent_id, None).await;
        let persisted_expiry = {
            let mut state = relay.state.lock().await;
            let agent = state.agents.get_mut(&agent_id).expect("Agent 应存在");
            agent.last_seen = Utc::now() - Duration::seconds(30);
            agent.persisted_lease_expires_at
        };
        assert!(
            relay
                .renew_agent(agent_id, registration.connection_generation)
                .await
                .is_some()
        );
        let state = relay.state.lock().await;
        let agent = state.agents.get(&agent_id).expect("Agent 应存在");
        assert!(agent.lease.expires_at > persisted_expiry);
        assert_eq!(agent.persisted_lease_expires_at, persisted_expiry);
    }

    #[tokio::test]
    async fn accepted_heartbeat_returns_current_lease_expiry_for_agent_notification() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (registration, _, _) = ready_agent(&relay, agent_id, None).await;
        {
            let mut state = relay.state.lock().await;
            state
                .agents
                .get_mut(&agent_id)
                .expect("Agent 应存在")
                .last_seen = Utc::now() - Duration::seconds(30);
        }
        let renewed_expiry = relay
            .renew_agent(agent_id, registration.connection_generation)
            .await
            .expect("接受的心跳必须返回新的租约到期时间");
        let state = relay.state.lock().await;
        assert_eq!(
            renewed_expiry,
            state
                .agents
                .get(&agent_id)
                .expect("Agent 应存在")
                .lease
                .expires_at
        );
    }

    #[tokio::test]
    async fn cleanup_reclaims_only_long_expired_unpaired_agents() {
        let relay = relay(Duration::minutes(10));
        let unpaired_id = AgentInstanceId::new();
        let paired_id = AgentInstanceId::new();
        let (unpaired, _, _) = ready_agent(&relay, unpaired_id, None).await;
        let (paired, _, _) = ready_agent(&relay, paired_id, None).await;
        {
            let mut state = relay.state.lock().await;
            for (agent_id, generation, ever_paired) in [
                (unpaired_id, unpaired.connection_generation, false),
                (paired_id, paired.connection_generation, true),
            ] {
                let agent = state.agents.get_mut(&agent_id).expect("Agent 应存在");
                assert_eq!(agent.connection_generation, generation);
                agent.sender = None;
                agent.ready = false;
                agent.lease_expired = true;
                agent.ever_paired = ever_paired;
                agent.lease.expires_at = Utc::now() - Duration::hours(25);
            }
        }
        relay.cleanup_expired().await;
        let state = relay.state.lock().await;
        assert!(!state.agents.contains_key(&unpaired_id));
        assert!(state.agents.contains_key(&paired_id));
    }

    fn try_recv_legacy(
        receiver: &mut mpsc::Receiver<WireMessage>,
    ) -> Result<WireMessage, mpsc::error::TryRecvError> {
        loop {
            match receiver.try_recv()? {
                WireMessage::ControlStateUpdated(_) => {}
                message => return Ok(message),
            }
        }
    }

    async fn test_control_proof(
        relay: &Relay,
        session_id: SessionId,
        basis: ControlBasis,
    ) -> Option<remoteops_protocol::ControlProof> {
        let mut state = relay.state.lock().await;
        Some(remoteops_protocol::ControlProof {
            state: refresh_control_state(&mut state, session_id).expect("测试应有当前AI授权"),
            basis,
        })
    }

    async fn recv_authorized(
        receiver: &mut mpsc::Receiver<WireMessage>,
    ) -> AuthorizedRemoteRequest {
        loop {
            match receiver.recv().await.expect("Agent 应收到 Relay 消息") {
                WireMessage::AuthorizedRemoteRequest(request) => return request,
                WireMessage::ControllerBinding(_) | WireMessage::ControlStateUpdated(_) => {}
                other => panic!("Agent 应收到授权请求，实际为 {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn reconnect_keeps_pairing_code_and_session() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (first, _, first_session) = ready_agent(&relay, agent_id, None).await;
        let first_token = first.welcome.resume_token.clone();
        let (second, _, second_session) =
            ready_agent(&relay, agent_id, Some(first_token.clone())).await;

        assert_eq!(first.welcome.pairing_code, second.welcome.pairing_code);
        assert_eq!(first_session, second_session);
        assert_ne!(first_token, second.welcome.resume_token);

        let (sender, _receiver) = test_channel();
        assert!(
            relay
                .register_agent(hello(agent_id, Some(first_token)), sender)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn relay_restart_preserves_pairing_code_session_and_resume_token() {
        let state_file = TestStateFile::new("restart");
        let agent_id = AgentInstanceId::new();
        let (first_pairing_code, first_session_id, first_resume_token) = {
            let relay =
                persisted_relay(&state_file.path, Duration::minutes(10)).expect("Relay 应启动");
            let (registration, _, session_id) = ready_agent(&relay, agent_id, None).await;
            let persisted: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(&state_file.path).expect("状态文件应存在"),
            )
            .expect("状态文件应为 JSON");
            assert!(
                persisted["agents"][0]["hello"]["resume_token"].is_null(),
                "握手中的恢复令牌不得重复保存在 AgentHello 快照"
            );
            assert_eq!(
                persisted["agents"][0]["resume_token"].as_str(),
                Some(registration.welcome.resume_token.as_str())
            );
            (
                registration.welcome.pairing_code,
                session_id,
                registration.welcome.resume_token,
            )
        };

        let relay =
            persisted_relay(&state_file.path, Duration::minutes(10)).expect("Relay 应恢复状态");
        {
            let state = relay.state.lock().await;
            let agent = state.agents.get(&agent_id).expect("Agent 应从状态恢复");
            assert_eq!(agent.lease.pairing_code, first_pairing_code);
            assert_eq!(agent.session_id, first_session_id);
            assert_eq!(
                agent.resume_token.as_deref(),
                Some(first_resume_token.as_str())
            );
            assert!(!agent.ready);
            assert!(agent.sender.is_none());
        }

        let (sender, _receiver) = test_channel();
        let resumed = relay
            .register_agent(hello(agent_id, Some(first_resume_token)), sender)
            .await
            .expect("Agent 应使用已确认令牌恢复");
        assert_eq!(resumed.welcome.pairing_code, first_pairing_code);
        assert!(
            relay
                .commit_agent_resume(agent_id, resumed.connection_generation)
                .await
        );
        let descriptor = relay
            .finalize_agent_resume(agent_id, resumed.connection_generation)
            .await
            .expect("恢复握手应完成");
        assert_eq!(descriptor.session_id, first_session_id);
    }

    #[tokio::test]
    async fn relay_restart_during_resume_commit_accepts_previous_agent_token() {
        let state_file = TestStateFile::new("resume-commit");
        let agent_id = AgentInstanceId::new();
        let (pairing_code, session_id) = {
            let relay =
                persisted_relay(&state_file.path, Duration::minutes(10)).expect("Relay 应启动");
            let (sender, _receiver) = test_channel();
            let registration = relay
                .register_agent(hello(agent_id, None), sender)
                .await
                .expect("首次注册应成功");
            assert!(
                relay
                    .commit_agent_resume(agent_id, registration.connection_generation)
                    .await
            );
            let state = relay.state.lock().await;
            let agent = state.agents.get(&agent_id).expect("Agent 应存在");
            assert!(matches!(
                agent.previous_resume_token,
                Some(PreviousResumeToken::Absent)
            ));
            (registration.welcome.pairing_code, agent.session_id)
        };

        let relay =
            persisted_relay(&state_file.path, Duration::minutes(10)).expect("Relay 应恢复状态");
        let (sender, _receiver) = test_channel();
        let registration = relay
            .register_agent(hello(agent_id, None), sender)
            .await
            .expect("Relay 崩溃在确认消息发送前时仍应接受上一个令牌");
        assert_eq!(registration.welcome.pairing_code, pairing_code);
        assert!(
            relay
                .commit_agent_resume(agent_id, registration.connection_generation)
                .await
        );
        let descriptor = relay
            .finalize_agent_resume(agent_id, registration.connection_generation)
            .await
            .expect("恢复握手应完成");
        assert_eq!(descriptor.session_id, session_id);
    }

    #[tokio::test]
    async fn expired_persisted_lease_remains_recoverable() {
        let state_file = TestStateFile::new("expired");
        let agent_id = AgentInstanceId::new();
        let (pairing_code, session_id, resume_token) = {
            let relay = persisted_relay(&state_file.path, Duration::milliseconds(20))
                .expect("Relay 应启动");
            let (registration, _, session_id) = ready_agent(&relay, agent_id, None).await;
            (
                registration.welcome.pairing_code,
                session_id,
                registration.welcome.resume_token,
            )
        };
        time::sleep(time::Duration::from_millis(40)).await;

        let relay =
            persisted_relay(&state_file.path, Duration::minutes(10)).expect("Relay 应恢复过期身份");
        {
            let state = relay.state.lock().await;
            let agent = state.agents.get(&agent_id).expect("过期身份仍应保留");
            assert!(agent.lease_expired);
            assert_eq!(agent.session_id, session_id);
            assert_eq!(agent.lease.pairing_code, pairing_code);
            assert!(!agent.ready);
            assert!(agent.sender.is_none());
        }
        let persisted: PersistedRelayState = serde_json::from_str(
            &std::fs::read_to_string(&state_file.path).expect("状态文件应存在"),
        )
        .expect("状态文件应为 JSON");
        assert_eq!(persisted.agents.len(), 1);

        let (_, _, resumed_session_id) = ready_agent(&relay, agent_id, Some(resume_token)).await;
        assert_eq!(resumed_session_id, session_id);
        let state = relay.state.lock().await;
        let agent = state.agents.get(&agent_id).expect("Agent 应恢复在线");
        assert!(!agent.lease_expired);
        assert!(agent.ready);
    }

    #[test]
    fn corrupted_persisted_state_refuses_startup() {
        let state_file = TestStateFile::new("corrupted");
        std::fs::create_dir_all(&state_file.root).expect("应创建测试目录");
        std::fs::write(&state_file.path, b"{not-json").expect("应写入损坏状态");

        assert!(
            persisted_relay(&state_file.path, Duration::minutes(10)).is_err(),
            "损坏状态文件必须拒绝启动"
        );
    }

    #[tokio::test]
    async fn duplicate_agent_or_pairing_code_in_state_refuses_startup() {
        let state_file = TestStateFile::new("duplicate");
        {
            let relay =
                persisted_relay(&state_file.path, Duration::minutes(10)).expect("Relay 应启动");
            let _ = ready_agent(&relay, AgentInstanceId::new(), None).await;
        }
        let mut persisted: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&state_file.path).expect("状态文件应存在"),
        )
        .expect("状态文件应为 JSON");
        let duplicate = persisted["agents"][0].clone();
        persisted["agents"]
            .as_array_mut()
            .expect("agents 应为数组")
            .push(duplicate);
        std::fs::write(
            &state_file.path,
            serde_json::to_vec_pretty(&persisted).expect("应编码重复状态"),
        )
        .expect("应写入重复状态");

        assert!(
            persisted_relay(&state_file.path, Duration::minutes(10)).is_err(),
            "重复 Agent 或控制码必须拒绝启动"
        );
    }

    #[tokio::test]
    async fn resume_token_is_committed_only_after_confirmation() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (sender, _receiver) = test_channel();
        let first = relay
            .register_agent(hello(agent_id, None), sender)
            .await
            .expect("首次注册应成功");
        assert!(
            relay
                .state
                .lock()
                .await
                .agents
                .get(&agent_id)
                .expect("Agent 应存在")
                .resume_token
                .is_none()
        );

        let (sender, _receiver) = test_channel();
        let second = relay
            .register_agent(hello(agent_id, None), sender)
            .await
            .expect("Welcome 未确认时仍应接受原始空令牌");
        assert_ne!(first.welcome.resume_token, second.welcome.resume_token);
        assert!(
            relay
                .commit_agent_resume(agent_id, second.connection_generation)
                .await
        );
        assert_eq!(
            relay
                .state
                .lock()
                .await
                .agents
                .get(&agent_id)
                .expect("Agent 应存在")
                .resume_token
                .as_deref(),
            Some(second.welcome.resume_token.as_str())
        );
        relay
            .finalize_agent_resume(agent_id, second.connection_generation)
            .await
            .expect("最终确认应成功");

        let (sender, _receiver) = test_channel();
        assert!(
            relay
                .register_agent(hello(agent_id, Some(first.welcome.resume_token)), sender,)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn stale_agent_disconnect_cannot_clear_new_connection() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (first_sender, _first_receiver) = test_channel();
        let first = relay
            .register_agent(hello(agent_id, None), first_sender)
            .await
            .expect("首次注册应成功");
        assert!(
            relay
                .commit_agent_resume(agent_id, first.connection_generation)
                .await
        );
        relay
            .finalize_agent_resume(agent_id, first.connection_generation)
            .await
            .expect("首次确认应成功");

        let (invalid_sender, _invalid_receiver) = test_channel();
        assert!(
            relay
                .register_agent(hello(agent_id, None), invalid_sender)
                .await
                .is_err(),
            "首次确认后空恢复令牌必须失效"
        );

        let current_token = first.welcome.resume_token.clone();
        let (second_sender, _second_receiver) = test_channel();
        let second = relay
            .register_agent(hello(agent_id, Some(current_token)), second_sender)
            .await
            .expect("新连接应恢复成功");
        assert!(
            relay
                .commit_agent_resume(agent_id, second.connection_generation)
                .await
        );
        relay
            .finalize_agent_resume(agent_id, second.connection_generation)
            .await
            .expect("新连接确认应成功");

        relay
            .mark_agent_disconnected(agent_id, first.connection_generation)
            .await;
        let state = relay.state.lock().await;
        let agent = state.agents.get(&agent_id).expect("Agent 应存在");
        assert_eq!(agent.connection_generation, second.connection_generation);
        assert!(agent.sender.is_some());
        assert!(agent.ready);
    }

    #[tokio::test]
    async fn controller_authentication_preserves_human_token_and_rejects_shared_ai_token() {
        let (relay, _, _) = enrolled_relay();
        relay.set_allow_legacy_token(false).await.unwrap();
        let controller_id = ControllerInstanceId::new();
        assert!(
            relay
                .authenticate_controller(&ControllerHello {
                    protocol_version: PROTOCOL_VERSION,
                    controller_instance_id: controller_id,
                    owner_id: test_owner_id(),
                    kind: ControllerKind::Human,
                    auth_token: HUMAN_TOKEN.to_owned(),
                    hostname: None,
                    mac_address: None,
                })
                .is_ok()
        );
        assert!(
            relay
                .authenticate_controller(&ControllerHello {
                    protocol_version: PROTOCOL_VERSION,
                    controller_instance_id: controller_id,
                    owner_id: test_owner_id(),
                    kind: ControllerKind::Ai,
                    auth_token: HUMAN_TOKEN.to_owned(),
                    hostname: None,
                    mac_address: None,
                })
                .is_err()
        );
        assert!(
            relay
                .authenticate_controller(&ControllerHello {
                    protocol_version: PROTOCOL_VERSION,
                    controller_instance_id: controller_id,
                    owner_id: test_owner_id(),
                    kind: ControllerKind::Human,
                    auth_token: AI_TOKEN.to_owned(),
                    hostname: None,
                    mac_address: None,
                })
                .is_err()
        );
        assert!(
            relay
                .authenticate_controller(&ControllerHello {
                    protocol_version: PROTOCOL_VERSION,
                    controller_instance_id: controller_id,
                    owner_id: test_owner_id(),
                    kind: ControllerKind::Ai,
                    auth_token: AI_TOKEN.to_owned(),
                    hostname: None,
                    mac_address: None,
                })
                .is_err()
        );
        assert!(
            relay
                .authenticate_controller(&ControllerHello {
                    protocol_version: PROTOCOL_VERSION,
                    controller_instance_id: controller_id,
                    owner_id: other_owner_id(),
                    kind: ControllerKind::Human,
                    auth_token: HUMAN_TOKEN.to_owned(),
                    hostname: None,
                    mac_address: None,
                })
                .is_err()
        );
    }

    #[tokio::test]
    async fn session_accepts_same_owner_human_and_ai_but_rejects_other_owner() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, _agent_receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        relay
            .update_agent_permission_mode(
                agent_id,
                agent.connection_generation,
                PermissionMode::FullAccess,
            )
            .await;
        let pairing_code = agent.welcome.pairing_code.clone();
        let (human_id, human_generation, _) =
            register_controller(&relay, ControllerKind::Human).await;
        let human_result = relay
            .pair_controller(
                human_id,
                human_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: pairing_code.clone(),
                    permission_mode: PermissionMode::FullAccess,
                },
            )
            .await;
        assert!(human_result.error.is_none());
        assert_eq!(
            human_result.connection.expect("Human 配对应返回连接").role,
            SessionRole::HumanControl
        );

        let (ai_id, ai_generation, _) = register_controller(&relay, ControllerKind::Ai).await;
        let ai_result = relay
            .pair_controller(
                ai_id,
                ai_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: pairing_code.clone(),
                    permission_mode: PermissionMode::ReadOnly,
                },
            )
            .await;
        assert!(ai_result.error.is_none());
        let ai_connection = ai_result.connection.expect("AI 配对应返回连接");
        assert_eq!(ai_connection.role, SessionRole::AiReadOnly);
        assert_eq!(ai_connection.permission_mode, PermissionMode::ReadOnly);

        let (other_ai_id, other_ai_generation, _) =
            register_controller_for_owner(&relay, other_owner_id(), ControllerKind::Ai).await;
        let other_result = relay
            .pair_controller(
                other_ai_id,
                other_ai_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code,
                    permission_mode: PermissionMode::FullAccess,
                },
            )
            .await;
        assert!(other_result.error.is_some());

        let state = relay.state.lock().await;
        let bindings = state
            .session_bindings
            .get(&session_id)
            .expect("Session 应保存 Owner 绑定");
        assert_eq!(bindings.owner_id, Some(test_owner_id()));
        assert_eq!(
            bindings.permission_mode_for(ControllerKind::Human),
            PermissionMode::FullAccess
        );
        assert_eq!(
            bindings.permission_mode_for(ControllerKind::Ai),
            PermissionMode::ReadOnly
        );
        assert_eq!(bindings.permission_mode(), PermissionMode::ReadOnly);
        assert!(bindings.human.is_some());
        assert!(bindings.ai.is_some());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn agent_permission_mode_controls_effective_session_access() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let (ai_id, ai_generation, mut ai_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let result = relay
            .pair_controller(
                ai_id,
                ai_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code,
                    permission_mode: PermissionMode::FullAccess,
                },
            )
            .await;
        assert_eq!(
            result
                .connection
                .as_ref()
                .expect("配对应返回连接")
                .permission_mode,
            PermissionMode::ApprovalRequired
        );
        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControllerBinding(binding))
                if binding.session_id == session_id
                    && binding.permission_mode == PermissionMode::ApprovalRequired
        ));

        relay
            .update_agent_permission_mode(
                agent_id,
                agent.connection_generation,
                PermissionMode::FullAccess,
            )
            .await;

        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControllerBinding(binding))
                if binding.session_id == session_id
                    && binding.permission_mode == PermissionMode::FullAccess
        ));
        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControlStateUpdated(state))
                if state.session_id == session_id
                    && state.mode == ControllerControlMode::StepByStep
        ));
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.session_id == session_id
                    && connection.permission_mode == PermissionMode::FullAccess
        ));
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ControlStateUpdated(state))
                if state.session_id == session_id
                    && state.mode == ControllerControlMode::StepByStep
        ));
        assert_eq!(
            relay
                .state
                .lock()
                .await
                .session_bindings
                .get(&session_id)
                .expect("Session 绑定应存在")
                .permission_mode(),
            PermissionMode::FullAccess
        );

        relay
            .update_agent_permission_mode(
                agent_id,
                agent.connection_generation,
                PermissionMode::ApprovalRequired,
            )
            .await;

        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControllerBinding(binding))
                if binding.session_id == session_id
                    && binding.permission_mode == PermissionMode::ApprovalRequired
        ));
        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControlStateUpdated(state))
                if state.session_id == session_id
                    && state.mode == ControllerControlMode::ExternalApproval
        ));
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.session_id == session_id
                    && connection.permission_mode == PermissionMode::ApprovalRequired
        ));
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ControlStateUpdated(state))
                if state.session_id == session_id
                    && state.mode == ControllerControlMode::ExternalApproval
        ));
        assert_eq!(
            relay
                .state
                .lock()
                .await
                .session_bindings
                .get(&session_id)
                .expect("Session 绑定应存在")
                .permission_mode(),
            PermissionMode::ApprovalRequired
        );

        relay
            .mark_agent_disconnected(agent_id, agent.connection_generation)
            .await;
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.session_id == session_id
                    && connection.state == ConnectionState::Reconnecting
                    && connection.permission_mode == PermissionMode::ApprovalRequired
        ));
    }

    #[tokio::test]
    async fn ai_controller_approved_mode_is_not_downgraded_by_agent_approval_default() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, _) = ready_agent(&relay, agent_id, None).await;
        let (ai_id, ai_generation, _) = register_controller(&relay, ControllerKind::Ai).await;
        let result = relay
            .pair_controller(
                ai_id,
                ai_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code,
                    permission_mode: PermissionMode::ControllerApproved,
                },
            )
            .await;

        assert_eq!(
            result.connection.expect("配对应成功").permission_mode,
            PermissionMode::ControllerApproved
        );
        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControllerBinding(binding))
                if binding.permission_mode == PermissionMode::ControllerApproved
        ));
    }

    #[tokio::test]
    async fn onsite_disconnect_removes_only_current_ai_and_notifies_both_ends() {
        let relay = relay(Duration::minutes(10));
        let id = AgentInstanceId::new();
        let (agent, mut arx, session) = ready_agent(&relay, id, None).await;
        assert!(agent.welcome.allow_agent_ai_disconnect);
        let generation = agent.connection_generation;
        let pair = || PairRequest {
            request_id: RequestId::new(),
            pairing_code: agent.welcome.pairing_code.clone(),
            expected_session_id: None,
            expected_agent_id: None,
            connection_resume_token: None,
            permission_mode: PermissionMode::ApprovalRequired,
        };
        let (ai, ag, mut ai_rx) = register_controller(&relay, ControllerKind::Ai).await;
        let (human, hg, mut human_rx) = register_controller(&relay, ControllerKind::Human).await;
        for (controller, gen_id) in [(ai, ag), (human, hg)] {
            assert!(
                relay
                    .pair_controller(controller, gen_id, pair())
                    .await
                    .connection
                    .is_some()
            );
        }
        let (at, ht) = {
            let state = relay.state.lock().await;
            let bindings = &state.session_bindings[&session];
            (
                bindings.ai.as_ref().unwrap().binding_token.clone(),
                bindings.human.as_ref().unwrap().binding_token.clone(),
            )
        };
        for (agent_id, g, s, token) in [
            (id, generation + 1, session, &at),
            (AgentInstanceId::new(), generation, session, &at),
            (id, generation, SessionId::new(), &at),
            (id, generation + 1, session, &ht),
        ] {
            relay
                .disconnect_binding_from_agent(agent_id, g, s, token)
                .await;
        }
        assert!(
            relay.state.lock().await.session_bindings[&session]
                .ai
                .is_some()
        );
        while ai_rx.try_recv().is_ok() {}
        while human_rx.try_recv().is_ok() {}
        while arx.try_recv().is_ok() {}
        relay
            .disconnect_binding_from_agent(id, generation, session, &at)
            .await;
        assert!(
            matches!(ai_rx.try_recv(), Ok(WireMessage::ConnectionRemoved { session_id, .. }) if session_id == session)
        );
        assert!(
            matches!(arx.try_recv(), Ok(WireMessage::ControllerBindingRevoked { binding_token, .. }) if binding_token == at)
        );
        assert!(matches!(
            human_rx.try_recv(),
            Ok(WireMessage::ConnectionUpdated(_))
        ));
        {
            let state = relay.state.lock().await;
            assert!(state.session_bindings[&session].ai.is_none());
            assert!(state.controllers[&human].sessions.contains(&session));
            assert!(!state.controllers[&ai].sessions.contains(&session));
        }
        assert!(
            relay
                .pair_controller(ai, ag, pair())
                .await
                .connection
                .is_some()
        );
        relay
            .disconnect_binding_from_agent(id, generation, session, &at)
            .await;
        assert!(
            relay.state.lock().await.session_bindings[&session]
                .ai
                .is_some()
        );
        relay
            .disconnect_binding_from_agent(id, generation, session, &ht)
            .await;
        let state = relay.state.lock().await;
        assert!(state.session_bindings[&session].human.is_none());
        assert!(state.session_bindings[&session].ai.is_some());
        assert!(state.controllers[&ai].sessions.contains(&session));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn ai_permission_survives_later_human_pairing_takeover_and_release() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let pairing_code = agent.welcome.pairing_code.clone();
        let (ai_id, ai_generation, mut ai_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let ai_result = relay
            .pair_controller(
                ai_id,
                ai_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: pairing_code.clone(),
                    permission_mode: PermissionMode::ControllerApproved,
                },
            )
            .await;
        let ai_connection = ai_result.connection.expect("AI 配对应成功");
        assert_eq!(ai_connection.role, SessionRole::AiControl);
        assert_eq!(
            ai_connection.permission_mode,
            PermissionMode::ControllerApproved
        );
        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControllerBinding(binding))
                if binding.controller_kind == ControllerKind::Ai
                    && binding.permission_mode == PermissionMode::ControllerApproved
        ));

        let (human_id, human_generation, mut human_receiver) =
            register_controller(&relay, ControllerKind::Human).await;
        let human_result = relay
            .pair_controller(
                human_id,
                human_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
            )
            .await;
        let human_connection = human_result.connection.expect("Human 配对应成功");
        assert_eq!(human_connection.role, SessionRole::AiControl);
        assert_eq!(
            human_connection.permission_mode,
            PermissionMode::ApprovalRequired
        );
        let mut ai_binding_permission = None;
        let mut human_binding_permission = None;
        for _ in 0..2 {
            let Some(WireMessage::ControllerBinding(binding)) = agent_receiver.recv().await else {
                panic!("Agent 应收到两个角色的独立绑定");
            };
            match binding.controller_kind {
                ControllerKind::Ai => ai_binding_permission = Some(binding.permission_mode),
                ControllerKind::Human => human_binding_permission = Some(binding.permission_mode),
            }
        }
        assert_eq!(
            ai_binding_permission,
            Some(PermissionMode::ControllerApproved)
        );
        assert_eq!(
            human_binding_permission,
            Some(PermissionMode::ApprovalRequired)
        );
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.role == SessionRole::AiControl
                    && connection.permission_mode == PermissionMode::ControllerApproved
        ));

        let takeover_request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Ai,
            operation: RemoteOperation::HumanTakeover,
            approval_id: None,
            payload_base64: None,
        };
        relay
            .forward_controller_request(
                human_id,
                human_generation,
                takeover_request,
                &human_sender(&relay, human_id).await,
            )
            .await;
        let takeover = recv_authorized(&mut agent_receiver).await;
        assert_eq!(
            takeover.authorization.permission_mode,
            PermissionMode::ApprovalRequired
        );
        assert!(matches!(
            human_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.role == SessionRole::HumanControl
                    && connection.permission_mode == PermissionMode::ApprovalRequired
        ));
        assert!(matches!(
            human_receiver.recv().await,
            Some(WireMessage::ControlStateUpdated(state))
                if state.mode == ControllerControlMode::ReadOnly
        ));
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.role == SessionRole::AiReadOnly
                    && connection.permission_mode == PermissionMode::ReadOnly
        ));
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ControlStateUpdated(state))
                if state.mode == ControllerControlMode::ReadOnly
        ));

        let ai_read_request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Human,
            operation: run_command("Get-Host", true),
            approval_id: None,
            payload_base64: None,
        };
        relay
            .forward_controller_request(
                ai_id,
                ai_generation,
                ai_read_request,
                &ai_sender(&relay, ai_id).await,
            )
            .await;
        assert_eq!(
            recv_authorized(&mut agent_receiver)
                .await
                .authorization
                .permission_mode,
            PermissionMode::ReadOnly
        );

        let release_request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Ai,
            operation: RemoteOperation::ReleaseHumanTakeover,
            approval_id: None,
            payload_base64: None,
        };
        relay
            .forward_controller_request(
                human_id,
                human_generation,
                release_request,
                &human_sender(&relay, human_id).await,
            )
            .await;
        assert_eq!(
            recv_authorized(&mut agent_receiver)
                .await
                .authorization
                .permission_mode,
            PermissionMode::ApprovalRequired
        );
        assert!(matches!(
            human_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.role == SessionRole::AiControl
                    && connection.permission_mode == PermissionMode::ApprovalRequired
        ));
        assert!(matches!(
            human_receiver.recv().await,
            Some(WireMessage::ControlStateUpdated(state))
                if state.mode == ControllerControlMode::StepByStep
        ));
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.role == SessionRole::AiControl
                    && connection.permission_mode == PermissionMode::ControllerApproved
        ));
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ControlStateUpdated(state))
                if state.mode == ControllerControlMode::StepByStep
        ));

        let ai_write_request = RemoteRequest {
            control_proof: test_control_proof(&relay, session_id, ControlBasis::SingleApproval)
                .await,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Human,
            operation: run_command("Set-Content C:\\temp\\relay-test.txt ok", false),
            approval_id: None,
            payload_base64: None,
        };
        relay
            .forward_controller_request(
                ai_id,
                ai_generation,
                ai_write_request,
                &ai_sender(&relay, ai_id).await,
            )
            .await;
        assert_eq!(
            recv_authorized(&mut agent_receiver)
                .await
                .authorization
                .permission_mode,
            PermissionMode::ControllerApproved
        );

        let state = relay.state.lock().await;
        let bindings = state
            .session_bindings
            .get(&session_id)
            .expect("Session 绑定应存在");
        assert_eq!(
            bindings.permission_mode_for(ControllerKind::Ai),
            PermissionMode::ControllerApproved
        );
        assert_eq!(
            bindings.permission_mode_for(ControllerKind::Human),
            PermissionMode::ApprovalRequired
        );
        assert!(!bindings.human_takeover);
    }

    #[test]
    fn controller_approved_overrides_agent_default_but_not_readonly() {
        assert_eq!(
            minimum_permission_mode(
                PermissionMode::ControllerApproved,
                PermissionMode::ApprovalRequired
            ),
            PermissionMode::ControllerApproved
        );
        assert_eq!(
            minimum_permission_mode(PermissionMode::ControllerApproved, PermissionMode::ReadOnly),
            PermissionMode::ReadOnly
        );
    }

    #[tokio::test]
    async fn human_controller_cannot_request_controller_approved_mode() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, _, _) = ready_agent(&relay, agent_id, None).await;
        let (human_id, human_generation, _) =
            register_controller(&relay, ControllerKind::Human).await;
        let result = relay
            .pair_controller(
                human_id,
                human_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code,
                    permission_mode: PermissionMode::ControllerApproved,
                },
            )
            .await;

        assert!(result.error.is_some());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines, reason = "验证同一会话中急停前后的状态")]
    async fn human_emergency_stop_aborts_owner_requests_and_downgrades_session() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        relay
            .update_agent_permission_mode(
                agent_id,
                agent.connection_generation,
                PermissionMode::FullAccess,
            )
            .await;
        let (human_id, human_generation, _) =
            register_controller(&relay, ControllerKind::Human).await;
        relay
            .pair_controller(
                human_id,
                human_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code.clone(),
                    permission_mode: PermissionMode::FullAccess,
                },
            )
            .await;
        let (ai_id, ai_generation, mut ai_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        relay
            .pair_controller(
                ai_id,
                ai_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code,
                    permission_mode: PermissionMode::FullAccess,
                },
            )
            .await;

        let stopped_request_id = RequestId::new();
        relay.state.lock().await.in_flight.insert(
            stopped_request_id,
            InFlightRequest {
                context_query: None,
                binding_token: String::new(),
                control_state: None,
                agent_id,
                session_id,
                controller_id: ai_id,
                owner_id: test_owner_id(),
                controller_generation: ai_generation,
                controller_kind: ControllerKind::Ai,
                source: EventSource::Ai,
                approval: ApprovalState::NotRequired,
                previous_takeover: None,
            },
        );

        let emergency_request_id = RequestId::new();
        let human_sender = human_sender(&relay, human_id).await;
        relay
            .forward_controller_request(
                human_id,
                human_generation,
                RemoteRequest {
                    control_proof: None,
                    request_id: emergency_request_id,
                    session_id,
                    source: EventSource::Ai,
                    operation: RemoteOperation::EmergencyStop,
                    approval_id: None,
                    payload_base64: None,
                },
                &human_sender,
            )
            .await;

        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::Error {
                ref code,
                request_id: Some(request_id),
                ..
            }) if code == "emergency_stopped" && request_id == stopped_request_id
        ));
        let authorized = recv_authorized(&mut agent_receiver).await;
        assert_eq!(authorized.request.request_id, emergency_request_id);
        assert_eq!(authorized.request.source, EventSource::Human);
        assert_eq!(
            authorized.authorization.permission_mode,
            PermissionMode::ReadOnly
        );

        let state = relay.state.lock().await;
        assert!(!state.in_flight.contains_key(&stopped_request_id));
        let bindings = state
            .session_bindings
            .get(&session_id)
            .expect("Session 绑定应存在");
        assert_eq!(bindings.permission_mode(), PermissionMode::ReadOnly);
        assert!(bindings.human_takeover);
    }

    #[tokio::test]
    async fn ai_emergency_stop_is_rejected_without_side_effects() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let (ai_id, ai_generation, mut ai_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        relay
            .pair_controller(
                ai_id,
                ai_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code,
                    permission_mode: PermissionMode::FullAccess,
                },
            )
            .await;
        let stopped_request_id = RequestId::new();
        relay.state.lock().await.in_flight.insert(
            stopped_request_id,
            InFlightRequest {
                context_query: None,
                binding_token: String::new(),
                control_state: None,
                agent_id,
                session_id,
                controller_id: ai_id,
                owner_id: test_owner_id(),
                controller_generation: ai_generation,
                controller_kind: ControllerKind::Ai,
                source: EventSource::Ai,
                approval: ApprovalState::NotRequired,
                previous_takeover: None,
            },
        );
        let before = relay.state.lock().await;
        let before_in_flight = before.in_flight.len();
        let before_mode = before
            .session_bindings
            .get(&session_id)
            .expect("Session 绑定应存在")
            .permission_mode();
        let before_takeover = before
            .session_bindings
            .get(&session_id)
            .expect("Session 绑定应存在")
            .human_takeover;
        drop(before);
        while agent_receiver.try_recv().is_ok() {}

        relay
            .forward_controller_request(
                ai_id,
                ai_generation,
                RemoteRequest {
                    control_proof: None,
                    request_id: RequestId::new(),
                    session_id,
                    source: EventSource::Ai,
                    operation: RemoteOperation::EmergencyStop,
                    approval_id: None,
                    payload_base64: None,
                },
                &ai_sender(&relay, ai_id).await,
            )
            .await;

        assert!(
            matches!(ai_receiver.recv().await, Some(WireMessage::Error { ref code, .. }) if code == "human_only")
        );
        assert!(
            agent_receiver.try_recv().is_err(),
            "拒绝的 AI 请求不得转发到 Agent"
        );
        let state = relay.state.lock().await;
        assert_eq!(state.in_flight.len(), before_in_flight);
        assert!(state.in_flight.contains_key(&stopped_request_id));
        assert_eq!(
            state
                .session_bindings
                .get(&session_id)
                .unwrap()
                .permission_mode(),
            before_mode
        );
        assert_eq!(
            state
                .session_bindings
                .get(&session_id)
                .unwrap()
                .human_takeover,
            before_takeover
        );
    }

    #[derive(Clone, Copy)]
    enum DetachTest {
        Disconnect,
        Release,
        Replace,
        Reconnect,
        Repair,
    }

    fn test_remote_request(session_id: SessionId, operation: RemoteOperation) -> RemoteRequest {
        RemoteRequest {
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Ai,
            operation,
            approval_id: None,
            payload_base64: None,
            control_proof: None,
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn check_detached_ai_remains_cancellable(detach: DetachTest) {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let (ai_id, ai_generation, mut ai_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let (human_id, human_generation, mut human_receiver) =
            register_controller(&relay, ControllerKind::Human).await;
        for (id, generation) in [(ai_id, ai_generation), (human_id, human_generation)] {
            assert!(
                relay
                    .pair_controller(
                        id,
                        generation,
                        PairRequest {
                            expected_agent_id: None,
                            connection_resume_token: None,
                            expected_session_id: None,
                            request_id: RequestId::new(),
                            pairing_code: agent.welcome.pairing_code.clone(),
                            permission_mode: PermissionMode::ApprovalRequired,
                        }
                    )
                    .await
                    .error
                    .is_none()
            );
        }
        while agent_receiver.try_recv().is_ok() {}
        while ai_receiver.try_recv().is_ok() {}
        while human_receiver.try_recv().is_ok() {}
        let ai_request = test_remote_request(session_id, run_command("Get-Process", true));
        let human_request = test_remote_request(session_id, run_command("Get-Process", true));
        for (id, generation, request) in [
            (ai_id, ai_generation, ai_request.clone()),
            (human_id, human_generation, human_request.clone()),
        ] {
            relay
                .forward_controller_request(id, generation, request, &ai_sender(&relay, id).await)
                .await;
            let _ = recv_authorized(&mut agent_receiver).await;
        }
        let mut replacement_receiver = None;
        match detach {
            DetachTest::Disconnect => relay.remove_controller(ai_id, ai_generation).await,
            DetachTest::Release | DetachTest::Repair => {
                assert!(
                    relay
                        .release_controller_session(
                            ai_id,
                            ai_generation,
                            ReleaseSessionRequest {
                                request_id: RequestId::new(),
                                session_id,
                            }
                        )
                        .await
                        .released
                );
                if matches!(detach, DetachTest::Repair) {
                    assert!(
                        relay
                            .pair_controller(
                                ai_id,
                                ai_generation,
                                PairRequest {
                                    expected_agent_id: None,
                                    connection_resume_token: None,
                                    expected_session_id: None,
                                    request_id: RequestId::new(),
                                    pairing_code: agent.welcome.pairing_code.clone(),
                                    permission_mode: PermissionMode::ApprovalRequired,
                                }
                            )
                            .await
                            .error
                            .is_none()
                    );
                }
            }
            DetachTest::Replace | DetachTest::Reconnect => {
                let (new_id, new_generation, mut receiver) =
                    if matches!(detach, DetachTest::Reconnect) {
                        relay.remove_controller(ai_id, ai_generation).await;
                        let (sender, receiver) = test_channel();
                        let generation = relay
                            .register_controller(
                                ai_id,
                                test_owner_id(),
                                ControllerKind::Ai,
                                None,
                                None,
                                sender,
                            )
                            .await
                            .unwrap();
                        (ai_id, generation, receiver)
                    } else {
                        register_controller(&relay, ControllerKind::Ai).await
                    };
                assert!(
                    relay
                        .pair_controller(
                            new_id,
                            new_generation,
                            PairRequest {
                                expected_agent_id: None,
                                connection_resume_token: None,
                                expected_session_id: None,
                                request_id: RequestId::new(),
                                pairing_code: agent.welcome.pairing_code.clone(),
                                permission_mode: PermissionMode::ApprovalRequired,
                            }
                        )
                        .await
                        .error
                        .is_none()
                );
                while receiver.try_recv().is_ok() {}
                relay
                    .forward_controller_request(
                        new_id,
                        new_generation,
                        test_remote_request(
                            session_id,
                            RemoteOperation::CancelRequest {
                                request_id: ai_request.request_id,
                            },
                        ),
                        &ai_sender(&relay, new_id).await,
                    )
                    .await;
                assert!(
                    matches!(receiver.try_recv(), Ok(WireMessage::Error { code, .. }) if code == "cancel_target_not_owned")
                );
                replacement_receiver = Some(receiver);
            }
        }
        assert!(
            relay
                .state
                .lock()
                .await
                .in_flight
                .contains_key(&ai_request.request_id)
        );
        assert!(
            relay
                .state
                .lock()
                .await
                .in_flight
                .contains_key(&human_request.request_id)
        );
        assert!(agent_receiver.try_recv().is_ok(), "解绑必须通知 Agent");
        while agent_receiver.try_recv().is_ok() {}
        while ai_receiver.try_recv().is_ok() {}
        while human_receiver.try_recv().is_ok() {}
        let cancel = test_remote_request(
            session_id,
            RemoteOperation::CancelRequest {
                request_id: ai_request.request_id,
            },
        );
        relay
            .forward_controller_request(
                human_id,
                human_generation,
                cancel,
                &ai_sender(&relay, human_id).await,
            )
            .await;
        let authorized = recv_authorized(&mut agent_receiver).await;
        assert!(
            matches!(authorized.request.operation, RemoteOperation::CancelRequest { request_id } if request_id == ai_request.request_id)
        );
        assert_eq!(
            authorized.authorization.controller_kind,
            ControllerKind::Human
        );
        let completed = WireMessage::RemoteResponse(remoteops_protocol::RemoteResponse {
            request_id: ai_request.request_id,
            session_id,
            exit_code: Some(0),
            summary: "done".to_owned(),
            error_code: None,
            payload_base64: None,
            sha256: None,
            details: None,
        });
        relay
            .forward_agent_message(agent_id, agent.connection_generation + 1, completed.clone())
            .await;
        assert!(
            relay
                .state
                .lock()
                .await
                .in_flight
                .contains_key(&ai_request.request_id)
        );
        relay
            .forward_agent_message(agent_id, agent.connection_generation, completed.clone())
            .await;
        relay
            .forward_agent_message(agent_id, agent.connection_generation, completed)
            .await;
        assert!(
            matches!(human_receiver.try_recv(), Ok(WireMessage::RemoteResponse(response)) if response.request_id == ai_request.request_id)
        );
        assert!(human_receiver.try_recv().is_err(), "原请求终态只能交付一次");
        assert!(
            ai_receiver.try_recv().is_err(),
            "已解绑 Controller 不得收到旧响应"
        );
        if let Some(receiver) = &mut replacement_receiver {
            assert!(receiver.try_recv().is_err(), "新 AI 绑定不得继承旧请求响应");
        }
        assert!(
            !relay
                .state
                .lock()
                .await
                .in_flight
                .contains_key(&ai_request.request_id)
        );
        assert!(
            relay
                .state
                .lock()
                .await
                .in_flight
                .contains_key(&human_request.request_id)
        );
        relay
            .forward_controller_request(
                human_id,
                human_generation,
                test_remote_request(
                    session_id,
                    RemoteOperation::CancelRequest {
                        request_id: ai_request.request_id,
                    },
                ),
                &ai_sender(&relay, human_id).await,
            )
            .await;
        assert!(
            matches!(human_receiver.try_recv(), Ok(WireMessage::Error { code, .. }) if code == "cancel_target_not_found")
        );
        relay
            .mark_agent_disconnected(agent_id, agent.connection_generation)
            .await;
        assert!(relay.state.lock().await.in_flight.is_empty());
    }

    #[tokio::test]
    async fn disconnected_ai_request_remains_cancellable_by_human() {
        check_detached_ai_remains_cancellable(DetachTest::Disconnect).await;
    }

    #[tokio::test]
    async fn released_ai_request_remains_cancellable_by_human() {
        check_detached_ai_remains_cancellable(DetachTest::Release).await;
    }

    #[tokio::test]
    async fn replaced_ai_request_remains_owned_by_original_generation() {
        check_detached_ai_remains_cancellable(DetachTest::Replace).await;
    }

    #[tokio::test]
    async fn reconnected_instance_cannot_inherit_prior_generation_requests() {
        check_detached_ai_remains_cancellable(DetachTest::Reconnect).await;
    }

    #[tokio::test]
    async fn same_generation_repair_does_not_reactivate_old_binding_results() {
        check_detached_ai_remains_cancellable(DetachTest::Repair).await;
    }

    #[tokio::test(start_paused = true)]
    async fn controller_idle_cleanup_revokes_binding_and_allows_new_generation() {
        let relay = relay(Duration::minutes(10));
        let (agent, mut agent_receiver, session_id) =
            ready_agent(&relay, AgentInstanceId::new(), None).await;
        let (id, generation, _receiver) = register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(
                    id,
                    generation,
                    PairRequest {
                        expected_agent_id: None,
                        connection_resume_token: None,
                        expected_session_id: None,
                        request_id: RequestId::new(),
                        pairing_code: agent.welcome.pairing_code,
                        permission_mode: PermissionMode::ApprovalRequired,
                    }
                )
                .await
                .error
                .is_none()
        );
        while agent_receiver.try_recv().is_ok() {}
        tokio::time::advance(CONTROLLER_IDLE_TIMEOUT).await;
        relay.cleanup_stale_controllers().await;
        assert!(!relay.state.lock().await.controllers.contains_key(&id));
        assert!(
            !relay
                .state
                .lock()
                .await
                .session_bindings
                .contains_key(&session_id)
        );
        assert!(matches!(
            agent_receiver.try_recv(),
            Ok(WireMessage::ControllerBindingRevoked { .. })
        ));
        let (sender, _receiver) = test_channel();
        let next = relay
            .register_controller(id, test_owner_id(), ControllerKind::Ai, None, None, sender)
            .await
            .unwrap();
        assert!(next > generation);
        assert!(!relay.touch_controller(id, generation).await);
        relay.remove_controller(id, generation).await;
        assert!(relay.state.lock().await.controllers.contains_key(&id));
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_racing_idle_cleanup_preserves_active_controller() {
        let relay = relay(Duration::minutes(10));
        let (id, generation, _receiver) = register_controller(&relay, ControllerKind::Ai).await;
        tokio::time::advance(CONTROLLER_IDLE_TIMEOUT).await;
        let stale_before = time::Instant::now() - CONTROLLER_IDLE_TIMEOUT;
        assert!(relay.touch_controller(id, generation).await);
        relay
            .remove_controller_before(id, generation, Some(stale_before))
            .await;
        assert!(relay.state.lock().await.controllers.contains_key(&id));
        relay.cleanup_stale_controllers().await;
        assert!(relay.state.lock().await.controllers.contains_key(&id));
    }

    #[tokio::test(start_paused = true)]
    async fn stale_controller_partial_frame_is_closed_without_reusing_transport() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (relay, _, token) = enrolled_relay();
        let relay = Arc::new(relay);
        let (stream, mut peer) = tokio::io::duplex(4096);
        let controller_id = ControllerInstanceId::new();
        write_frame(
            &mut peer,
            &WireMessage::Hello(ClientHello::Controller(ControllerHello {
                protocol_version: PROTOCOL_VERSION,
                controller_instance_id: controller_id,
                owner_id: test_owner_id(),
                kind: ControllerKind::Ai,
                auth_token: token,
                hostname: None,
                mac_address: None,
            })),
        )
        .await
        .unwrap();
        let server = relay.clone();
        let task = tokio::spawn(async move { server.handle_client(stream).await });
        assert!(matches!(
            read_frame::<WireMessage, _>(&mut peer).await.unwrap(),
            WireMessage::ControllerWelcome { .. }
        ));
        peer.write_all(&[0, 0]).await.unwrap();
        tokio::time::advance(CONTROLLER_IDLE_TIMEOUT).await;
        relay.cleanup_stale_controllers().await;
        assert!(task.await.unwrap().is_ok());
        let mut byte = [0];
        assert_eq!(peer.read(&mut byte).await.unwrap(), 0);
        assert!(
            !relay
                .state
                .lock()
                .await
                .controllers
                .contains_key(&controller_id)
        );
    }

    #[tokio::test]
    async fn duplicate_controller_instance_is_rejected() {
        let relay = relay(Duration::minutes(10));
        let controller_id = ControllerInstanceId::new();
        let (sender, _receiver) = test_channel();
        relay
            .register_controller(
                controller_id,
                test_owner_id(),
                ControllerKind::Human,
                None,
                None,
                sender,
            )
            .await
            .expect("首次 Controller 连接应成功");
        let (sender, _receiver) = test_channel();

        assert!(
            relay
                .register_controller(
                    controller_id,
                    test_owner_id(),
                    ControllerKind::Human,
                    None,
                    None,
                    sender
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn stale_controller_disconnect_cannot_remove_new_generation() {
        let relay = relay(Duration::minutes(10));
        let controller_id = ControllerInstanceId::new();
        let (sender, _receiver) = test_channel();
        let first_generation = relay
            .register_controller(
                controller_id,
                test_owner_id(),
                ControllerKind::Human,
                None,
                None,
                sender,
            )
            .await
            .expect("首次 Controller 连接应成功");
        relay
            .remove_controller(controller_id, first_generation)
            .await;
        let (sender, _receiver) = test_channel();
        let second_generation = relay
            .register_controller(
                controller_id,
                test_owner_id(),
                ControllerKind::Human,
                None,
                None,
                sender,
            )
            .await
            .expect("旧连接移除后应允许重新连接");

        relay
            .remove_controller(controller_id, first_generation)
            .await;

        assert!(
            relay
                .state
                .lock()
                .await
                .controllers
                .get(&controller_id)
                .is_some_and(|controller| {
                    controller.connection_generation == second_generation
                })
        );
    }

    #[tokio::test]
    async fn pairing_with_same_owner_replaces_stale_same_role_controller() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, _) = ready_agent(&relay, agent_id, None).await;
        let pairing_code = agent.welcome.pairing_code.clone();
        let (first_id, first_generation, mut first_receiver) =
            register_controller(&relay, ControllerKind::Human).await;
        let (second_id, second_generation, _) =
            register_controller(&relay, ControllerKind::Human).await;

        let first = relay
            .pair_controller(
                first_id,
                first_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: pairing_code.clone(),
                    permission_mode: PermissionMode::ApprovalRequired,
                },
            )
            .await;
        let second = relay
            .pair_controller(
                second_id,
                second_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: pairing_code.clone(),
                    permission_mode: PermissionMode::ApprovalRequired,
                },
            )
            .await;

        assert!(first.connection.is_some());
        let first_binding = match agent_receiver.recv().await {
            Some(WireMessage::ControllerBinding(binding)) => binding,
            other => panic!("Agent 应收到首次绑定，实际为 {other:?}"),
        };
        assert!(second.connection.is_some());
        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControllerBindingRevoked {
                session_id: _,
                ref binding_token,
            }) if binding_token == &first_binding.binding_token
        ));
        let second_binding = match agent_receiver.recv().await {
            Some(WireMessage::ControllerBinding(binding)) => binding,
            other => panic!("Agent 应收到新绑定，实际为 {other:?}"),
        };
        assert_ne!(first_binding.binding_token, second_binding.binding_token);
        assert!(matches!(
            first_receiver.recv().await,
            Some(WireMessage::ConnectionRemoved { session_id: removed, .. })
                if removed == second_binding.session_id
        ));
        assert!(
            relay
                .state
                .lock()
                .await
                .controllers
                .get(&first_id)
                .is_some_and(|controller| !controller
                    .sessions
                    .contains(&second_binding.session_id))
        );
    }

    #[tokio::test]
    async fn explicit_session_release_is_confirmed_and_allows_immediate_repair() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let pairing_code = agent.welcome.pairing_code.clone();
        let (first_id, first_generation, _) = register_controller(&relay, ControllerKind::Ai).await;
        let first = relay
            .pair_controller(
                first_id,
                first_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: pairing_code.clone(),
                    permission_mode: PermissionMode::ApprovalRequired,
                },
            )
            .await;
        assert!(first.connection.is_some());
        let first_binding = match agent_receiver.recv().await {
            Some(WireMessage::ControllerBinding(binding)) => binding,
            other => panic!("Agent 应收到首次绑定，实际为 {other:?}"),
        };

        let release = relay
            .release_controller_session(
                first_id,
                first_generation,
                ReleaseSessionRequest {
                    request_id: RequestId::new(),
                    session_id,
                },
            )
            .await;
        assert!(release.released);
        assert!(release.error.is_none());
        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControllerBindingRevoked {
                session_id: revoked,
                ref binding_token,
            }) if revoked == session_id && binding_token == &first_binding.binding_token
        ));

        let (second_id, second_generation, _) =
            register_controller(&relay, ControllerKind::Ai).await;
        let second = relay
            .pair_controller(
                second_id,
                second_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code,
                    permission_mode: PermissionMode::ApprovalRequired,
                },
            )
            .await;
        assert!(second.connection.is_some());
        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControllerBinding(_))
        ));
    }

    #[tokio::test]
    async fn system_shell_uses_the_target_platform_before_readonly_classification() {
        let relay = relay(Duration::minutes(10));
        let id = AgentInstanceId::new();
        let (_, _receiver, session) = ready_agent(&relay, id, None).await;
        let mut state = relay.state.lock().await;
        for (family, command, shell, readonly) in [
            ("windows", "ver", ShellKind::Cmd, true),
            ("windows", "uname -a", ShellKind::Cmd, false),
            ("linux", "uname -a", ShellKind::System, true),
        ] {
            state
                .agents
                .get_mut(&id)
                .unwrap()
                .hello
                .environment
                .os_family = family.into();
            let command = command.to_owned();
            let operation = RemoteOperation::RunCommand {
                shell: ShellKind::System,
                command: command.clone(),
                readonly: !readonly,
                timeout_secs: None,
            };
            assert_eq!(
                relay.normalize_session_operation(&state, session, operation),
                RemoteOperation::RunCommand {
                    shell,
                    command,
                    readonly,
                    timeout_secs: None,
                }
            );
        }
    }

    #[tokio::test]
    async fn relay_overrides_source_and_readonly_before_forwarding() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let (controller_id, generation, _controller_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        relay
            .pair_controller(
                controller_id,
                generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code.clone(),
                    permission_mode: PermissionMode::ApprovalRequired,
                },
            )
            .await;
        assert!(matches!(
            agent_receiver.recv().await,
            Some(WireMessage::ControllerBinding(_))
        ));
        let (error_sender, mut error_receiver) = test_channel();
        let request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Human,
            operation: run_command("Get-Process", false),
            approval_id: Some(ApprovalId::new()),
            payload_base64: Some("opaque-hpke-envelope".to_owned()),
        };
        relay
            .forward_controller_request(controller_id, generation, request, &error_sender)
            .await;

        let authorized = recv_authorized(&mut agent_receiver).await;
        assert_eq!(authorized.request.source, EventSource::Ai);
        assert!(matches!(
            authorized.request.operation,
            RemoteOperation::RunCommand { readonly: true, .. }
        ));
        assert!(authorized.request.approval_id.is_none());
        assert_eq!(
            authorized.request.payload_base64.as_deref(),
            Some("opaque-hpke-envelope")
        );
        assert_eq!(
            authorized.authorization.approval,
            ApprovalState::NotRequired
        );
        assert!(error_receiver.try_recv().is_err());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn approval_is_human_only_exact_and_single_use() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let (ai_id, ai_generation, mut ai_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        relay
            .pair_controller(
                ai_id,
                ai_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code.clone(),
                    permission_mode: PermissionMode::ApprovalRequired,
                },
            )
            .await;
        let _ = agent_receiver.recv().await;
        let operation = run_command("Remove-Item C:\\temp\\a.txt", true);
        let approval = relay
            .request_approval(
                ai_id,
                ai_generation,
                ApprovalRequest {
                    request_id: RequestId::new(),
                    session_id,
                    operation: operation.clone(),
                },
            )
            .await;
        assert_eq!(approval.state, ApprovalState::Pending);
        assert!(matches!(
            approval.operation,
            RemoteOperation::RunCommand {
                readonly: false,
                ..
            }
        ));
        let approval_id = approval.approval_id.expect("应签发审批标识");

        let denied = relay
            .decide_approval(
                ai_id,
                ai_generation,
                ApprovalDecision {
                    request_id: RequestId::new(),
                    session_id,
                    operation: operation.clone(),
                    approval_id,
                    approved: true,
                },
            )
            .await;
        assert_eq!(denied.state, ApprovalState::Rejected);

        let (human_id, human_generation, _) =
            register_controller(&relay, ControllerKind::Human).await;
        relay
            .pair_controller(
                human_id,
                human_generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code.clone(),
                    permission_mode: PermissionMode::ApprovalRequired,
                },
            )
            .await;
        let _ = agent_receiver.recv().await;
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.role == SessionRole::AiControl
                    && connection.permission_mode == PermissionMode::ApprovalRequired
        ));
        let approved = relay
            .decide_approval(
                human_id,
                human_generation,
                ApprovalDecision {
                    request_id: RequestId::new(),
                    session_id,
                    operation: operation.clone(),
                    approval_id,
                    approved: true,
                },
            )
            .await;
        assert_eq!(approved.state, ApprovalState::Approved);

        let request = RemoteRequest {
            control_proof: test_control_proof(&relay, session_id, ControlBasis::ExternalApproval)
                .await,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Human,
            operation: operation.clone(),
            approval_id: Some(approval_id),
            payload_base64: None,
        };
        let ai_sender = relay
            .state
            .lock()
            .await
            .controllers
            .get(&ai_id)
            .expect("AI Controller 应存在")
            .sender
            .clone();
        relay
            .forward_controller_request(ai_id, ai_generation, request.clone(), &ai_sender)
            .await;
        let authorized = recv_authorized(&mut agent_receiver).await;
        assert_eq!(authorized.request.source, EventSource::Ai);
        assert_eq!(authorized.authorization.approval, ApprovalState::Approved);

        relay
            .forward_agent_message(
                agent_id,
                agent.connection_generation,
                WireMessage::RemoteResponse(remoteops_protocol::RemoteResponse {
                    request_id: request.request_id,
                    session_id,
                    exit_code: Some(0),
                    summary: "done".to_owned(),
                    error_code: None,
                    payload_base64: None,
                    sha256: None,
                    details: None,
                }),
            )
            .await;
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::RemoteResponse(_))
        ));
        relay
            .forward_controller_request(ai_id, ai_generation, request, &ai_sender)
            .await;
        let replay_error = ai_receiver.recv().await.expect("重放必须返回错误");
        assert!(matches!(
            replay_error,
            WireMessage::Error { ref code, .. } if code == "approval_not_granted"
        ));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn human_and_ai_share_session_and_human_takeover_blocks_ai_writes() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_receiver, session_id) = ready_agent(&relay, agent_id, None).await;
        let (human_id, human_generation, mut human_receiver) =
            register_controller(&relay, ControllerKind::Human).await;
        let (ai_id, ai_generation, mut ai_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        for (controller_id, generation) in [(human_id, human_generation), (ai_id, ai_generation)] {
            let result = relay
                .pair_controller(
                    controller_id,
                    generation,
                    PairRequest {
                        expected_agent_id: None,
                        connection_resume_token: None,
                        expected_session_id: None,
                        request_id: RequestId::new(),
                        pairing_code: agent.welcome.pairing_code.clone(),
                        permission_mode: PermissionMode::ApprovalRequired,
                    },
                )
                .await;
            assert!(result.connection.is_some());
            assert!(matches!(
                agent_receiver.recv().await,
                Some(WireMessage::ControllerBinding(_))
            ));
        }
        assert!(matches!(
            human_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.role == SessionRole::AiControl
        ));

        let ai_read_request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Human,
            operation: run_command("Get-Process", false),
            approval_id: None,
            payload_base64: None,
        };
        let ai_read_request_id = ai_read_request.request_id;
        relay
            .forward_controller_request(
                ai_id,
                ai_generation,
                ai_read_request,
                &ai_sender(&relay, ai_id).await,
            )
            .await;
        let authorized = recv_authorized(&mut agent_receiver).await;
        assert_eq!(authorized.authorization.controller_kind, ControllerKind::Ai);
        let event = WireMessage::RemoteEvent(remoteops_domain::RemoteEvent {
            sequence: 1,
            session_id,
            request_id: Some(ai_read_request_id),
            source: EventSource::Ai,
            approval: ApprovalState::NotRequired,
            payload: EventPayload::OperationStarted,
            occurred_at: Utc::now(),
        });
        relay
            .forward_agent_message(agent_id, agent.connection_generation, event)
            .await;
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::RemoteEvent(_))
        ));
        assert!(matches!(
            human_receiver.recv().await,
            Some(WireMessage::RemoteEvent(_))
        ));

        let human_sender = human_sender(&relay, human_id).await;
        let takeover_request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Ai,
            operation: RemoteOperation::HumanTakeover,
            approval_id: None,
            payload_base64: None,
        };
        relay
            .forward_controller_request(human_id, human_generation, takeover_request, &human_sender)
            .await;
        let takeover = recv_authorized(&mut agent_receiver).await;
        assert_eq!(
            takeover.authorization.controller_kind,
            ControllerKind::Human
        );
        assert!(matches!(
            human_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.role == SessionRole::HumanControl
        ));
        assert!(matches!(
            human_receiver.recv().await,
            Some(WireMessage::ControlStateUpdated(state))
                if state.mode == ControllerControlMode::ReadOnly
        ));
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ConnectionUpdated(connection))
                if connection.role == SessionRole::AiReadOnly
                    && connection.permission_mode == PermissionMode::ReadOnly
        ));
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::ControlStateUpdated(state))
                if state.mode == ControllerControlMode::ReadOnly
        ));

        let ai_write = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Human,
            operation: run_command("Remove-Item C:\\temp\\a.txt", false),
            approval_id: None,
            payload_base64: None,
        };
        relay
            .forward_controller_request(
                ai_id,
                ai_generation,
                ai_write,
                &ai_sender(&relay, ai_id).await,
            )
            .await;
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::Error { ref code, .. }) if code == "ai_write_suspended"
        ));

        let release_request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Ai,
            operation: RemoteOperation::ReleaseHumanTakeover,
            approval_id: None,
            payload_base64: None,
        };
        relay
            .forward_controller_request(human_id, human_generation, release_request, &human_sender)
            .await;
        let release = recv_authorized(&mut agent_receiver).await;
        assert_eq!(release.authorization.controller_kind, ControllerKind::Human);
        for receiver in [&mut human_receiver, &mut ai_receiver] {
            assert!(matches!(
                receiver.recv().await,
                Some(WireMessage::ConnectionUpdated(connection))
                    if connection.role == SessionRole::AiControl
            ));
            assert!(matches!(
                receiver.recv().await,
                Some(WireMessage::ControlStateUpdated(state))
                    if state.mode == ControllerControlMode::ExternalApproval
            ));
        }

        let ai_write_after_release = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Human,
            operation: run_command("Remove-Item C:\\temp\\a.txt", false),
            approval_id: None,
            payload_base64: None,
        };
        relay
            .forward_controller_request(
                ai_id,
                ai_generation,
                ai_write_after_release,
                &ai_sender(&relay, ai_id).await,
            )
            .await;
        assert!(matches!(
            ai_receiver.recv().await,
            Some(WireMessage::Error { ref code, .. }) if code == "control_authorization_required"
        ));

        let ai_read_after_takeover = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Human,
            operation: run_command("Get-Host", false),
            approval_id: None,
            payload_base64: None,
        };
        let ai_read_after_takeover_id = ai_read_after_takeover.request_id;
        relay
            .forward_controller_request(
                ai_id,
                ai_generation,
                ai_read_after_takeover,
                &ai_sender(&relay, ai_id).await,
            )
            .await;
        let _ = recv_authorized(&mut agent_receiver).await;

        let cancel = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Ai,
            operation: RemoteOperation::CancelRequest {
                request_id: ai_read_after_takeover_id,
            },
            approval_id: None,
            payload_base64: None,
        };
        relay
            .forward_controller_request(human_id, human_generation, cancel, &human_sender)
            .await;
        let cancel_authorized = recv_authorized(&mut agent_receiver).await;
        assert_eq!(
            cancel_authorized.authorization.controller_kind,
            ControllerKind::Human
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn agent_messages_are_bound_to_original_agent_session_source_and_approval() {
        let relay = relay(Duration::minutes(10));
        let first_agent_id = AgentInstanceId::new();
        let second_agent_id = AgentInstanceId::new();
        let (first_agent, mut first_agent_receiver, first_session) =
            ready_agent(&relay, first_agent_id, None).await;
        let (second_agent, mut second_agent_receiver, second_session) =
            ready_agent(&relay, second_agent_id, None).await;
        let (controller_id, generation, mut controller_receiver) =
            register_controller(&relay, ControllerKind::Human).await;
        for pairing_code in [
            first_agent.welcome.pairing_code.clone(),
            second_agent.welcome.pairing_code.clone(),
        ] {
            let result = relay
                .pair_controller(
                    controller_id,
                    generation,
                    PairRequest {
                        expected_agent_id: None,
                        connection_resume_token: None,
                        expected_session_id: None,
                        request_id: RequestId::new(),
                        pairing_code,
                        permission_mode: PermissionMode::ApprovalRequired,
                    },
                )
                .await;
            assert!(result.connection.is_some());
        }
        assert!(matches!(
            first_agent_receiver.recv().await,
            Some(WireMessage::ControllerBinding(_))
        ));
        assert!(matches!(
            second_agent_receiver.recv().await,
            Some(WireMessage::ControllerBinding(_))
        ));
        let sender = relay
            .state
            .lock()
            .await
            .controllers
            .get(&controller_id)
            .expect("Controller 应存在")
            .sender
            .clone();
        let request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id: first_session,
            source: EventSource::Human,
            operation: run_command("hostname", false),
            approval_id: None,
            payload_base64: None,
        };
        let request_id = request.request_id;
        relay
            .forward_controller_request(controller_id, generation, request, &sender)
            .await;
        let _ = recv_authorized(&mut first_agent_receiver).await;

        relay
            .forward_agent_message(
                second_agent_id,
                second_agent.connection_generation,
                WireMessage::RemoteResponse(remoteops_protocol::RemoteResponse {
                    request_id,
                    session_id: first_session,
                    exit_code: Some(0),
                    summary: "forged cross-agent response".to_owned(),
                    error_code: None,
                    payload_base64: None,
                    sha256: None,
                    details: None,
                }),
            )
            .await;
        assert!(controller_receiver.try_recv().is_err());

        for (source, approval) in [
            (EventSource::System, ApprovalState::NotRequired),
            (EventSource::Human, ApprovalState::Approved),
        ] {
            relay
                .forward_agent_message(
                    first_agent_id,
                    first_agent.connection_generation,
                    WireMessage::RemoteEvent(remoteops_domain::RemoteEvent {
                        sequence: 1,
                        session_id: first_session,
                        request_id: Some(request_id),
                        source,
                        approval,
                        payload: EventPayload::OperationStarted,
                        occurred_at: Utc::now(),
                    }),
                )
                .await;
            assert!(controller_receiver.try_recv().is_err());
        }

        relay
            .forward_agent_message(
                first_agent_id,
                first_agent.connection_generation,
                WireMessage::RemoteResponse(remoteops_protocol::RemoteResponse {
                    request_id,
                    session_id: first_session,
                    exit_code: Some(0),
                    summary: "valid response".to_owned(),
                    error_code: None,
                    payload_base64: None,
                    sha256: None,
                    details: None,
                }),
            )
            .await;
        assert!(matches!(
            controller_receiver.recv().await,
            Some(WireMessage::RemoteResponse(response))
                if response.request_id == request_id && response.session_id == first_session
        ));
        assert_ne!(first_session, second_session);
    }

    #[tokio::test]
    async fn expired_pairing_code_is_retained_for_authenticated_recovery() {
        let relay = relay(Duration::milliseconds(20));
        let agent_id = AgentInstanceId::new();
        let (registration, _, session_id) = ready_agent(&relay, agent_id, None).await;
        let resume_token = registration.welcome.resume_token.clone();
        relay
            .mark_agent_disconnected(agent_id, registration.connection_generation)
            .await;
        time::sleep(time::Duration::from_millis(30)).await;
        relay.cleanup_expired().await;

        {
            let state = relay.state.lock().await;
            let agent = state.agents.get(&agent_id).expect("恢复身份应保留");
            assert!(agent.lease_expired);
            assert!(
                state
                    .pairing_index
                    .contains_key(registration.welcome.pairing_code.as_ref().unwrap())
            );
        }

        let (_, _, resumed_session_id) = ready_agent(&relay, agent_id, Some(resume_token)).await;
        assert_eq!(resumed_session_id, session_id);
    }

    #[tokio::test]
    async fn admin_password_hash_persists_and_can_be_changed() {
        let state_file = TestStateFile::new("admin-password");
        let initial = "initial-admin-password-123";
        let replacement = "replacement-admin-password-456";
        let relay = persisted_relay(&state_file.path, Duration::minutes(10)).expect("Relay 应启动");
        relay
            .initialize_admin_password(Some(initial), false)
            .await
            .expect("应初始化管理密码");
        assert!(relay.admin_password_matches(initial).await);
        assert!(!relay.admin_password_matches(replacement).await);

        let outcome = relay
            .admin_change_password(initial, replacement, "test", None, "")
            .await;
        assert!(outcome.success);
        assert!(!relay.admin_password_matches(initial).await);
        assert!(relay.admin_password_matches(replacement).await);
        drop(relay);

        let restored =
            persisted_relay(&state_file.path, Duration::minutes(10)).expect("Relay 应恢复");
        assert!(restored.admin_password_matches(replacement).await);
        assert!(!restored.admin_password_matches(initial).await);
    }

    #[tokio::test]
    async fn legacy_sha256_password_is_migrated_after_successful_login() {
        let state_file = TestStateFile::new("legacy-admin-password");
        let password = "legacy-admin-password-123";
        let relay = persisted_relay(&state_file.path, Duration::minutes(10)).expect("Relay 应启动");
        {
            let mut state = relay.state.lock().await;
            let salt = "legacy-salt".to_owned();
            let digest = password_digest(password, &salt);
            state.admin_password_hash = Some(AdminPasswordHash {
                algorithm: None,
                salt,
                digest,
            });
            relay
                .persist_state_locked(&state)
                .expect("旧密码应能写入状态");
        }
        assert!(relay.admin_password_matches(password).await);
        let state = relay.state.lock().await;
        assert_eq!(
            state
                .admin_password_hash
                .as_ref()
                .unwrap()
                .algorithm
                .as_deref(),
            Some("argon2id")
        );
        drop(state);
        assert!(!relay.admin_password_matches("wrong-password-123").await);
    }

    #[tokio::test]
    async fn existing_example_password_requires_explicit_reset_and_cannot_be_restored() {
        let relay = relay(Duration::minutes(10));
        let example = "replace-with-a-long-random-password";
        let replacement = "independent-fixture-secret-new";
        relay.state.lock().await.admin_password_hash = Some(hash_admin_password(example));
        assert!(!relay.admin_password_matches(example).await);
        assert!(
            relay
                .initialize_admin_password(Some(example), true)
                .await
                .is_err()
        );
        relay
            .initialize_admin_password(Some(replacement), true)
            .await
            .unwrap();
        assert!(relay.admin_password_matches(replacement).await);
        assert!(
            !relay
                .admin_change_password(replacement, example, "test", None, "")
                .await
                .success
        );
        assert!(
            !relay
                .admin_change_password(
                    replacement,
                    "fixture-management-token",
                    "test",
                    None,
                    "fixture-management-token"
                )
                .await
                .success
        );
    }

    #[tokio::test]
    async fn release_catalog_hot_reloads_and_persists_via_admin_api() {
        let dir =
            std::env::temp_dir().join(format!("remoteops-release-catalog-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let state_path = dir.join("relay-state.json");
        let catalog_path = dir.join("release-catalog.json");
        let relay = Relay::new_with_state_path(
            Duration::minutes(10),
            30,
            ControllerOwnerId::new(),
            "human-token".to_owned(),
            "ai-token".to_owned(),
            &state_path,
        )
        .expect("创建持久化 Relay");

        // 1) 通过管理接口保存并落盘，立即可见
        let snapshot = relay
            .admin_set_release_catalog(
                "admin",
                vec![
                    remoteops_protocol::release::ReleaseEntry {
                        product: "remoteops-mcp".to_owned(),
                        os: "windows".to_owned(),
                        arch: "x86_64".to_owned(),
                        version: "0.2.0-preview.40".to_owned(),
                    },
                    remoteops_protocol::release::ReleaseEntry {
                        product: "remoteops-agent".to_owned(),
                        os: "windows".to_owned(),
                        arch: "x86_64".to_owned(),
                        version: "0.2.0-preview.45".to_owned(),
                    },
                ],
            )
            .await
            .expect("保存合法版本目录应成功");
        assert!(snapshot.persisted);
        assert_eq!(snapshot.releases.len(), 2);
        assert!(catalog_path.is_file());

        // 2) 非法 SemVer 或重复条目被拒绝，且不影响已保存缓存
        let invalid = relay
            .admin_set_release_catalog(
                "admin",
                vec![remoteops_protocol::release::ReleaseEntry {
                    product: "remoteops-mcp".to_owned(),
                    os: "windows".to_owned(),
                    arch: "x86_64".to_owned(),
                    version: "not-a-semver".to_owned(),
                }],
            )
            .await;
        assert!(invalid.is_err());
        assert_eq!(
            relay
                .current_release_catalog()
                .expect("旧缓存应保留")
                .releases
                .len(),
            2
        );

        // 3) 外部更新磁盘上的 release-catalog.json 后自动热加载
        let updated_json = r#"{
            "schema_version": 1,
            "releases": [
                { "product": "remoteops-mcp", "os": "windows", "arch": "x86_64", "version": "0.2.0-preview.99" }
            ]
        }"#;
        std::fs::write(&catalog_path, updated_json).expect("更新磁盘版本目录");
        if let Ok(mut guard) = relay.release_catalog.write() {
            guard.last_modified = None;
        }
        let reloaded = relay.current_release_catalog().expect("应热加载最新目录");
        assert_eq!(reloaded.releases.len(), 1);
        assert_eq!(reloaded.releases[0].version, "0.2.0-preview.99");

        // 4) 磁盘文件损坏时保留上次合法缓存，不中断服务
        std::fs::write(&catalog_path, "{ invalid json").expect("写入损坏文件");
        if let Ok(mut guard) = relay.release_catalog.write() {
            guard.last_modified = None;
        }
        let fallback = relay
            .current_release_catalog()
            .expect("损坏时应回退上次合法缓存");
        assert_eq!(fallback.releases[0].version, "0.2.0-preview.99");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn admin_emergency_stop_cleans_desktop_tcp_approvals_in_flight_and_downgrades_bindings() {
        use remoteops_protocol::{
            desktop::{Action as DesktopAction, DesktopEvent},
            tcp_forward::{TcpForwardFrame, TcpForwardPolicy, TcpForwardRule},
        };

        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_rx, session_id) = ready_agent(&relay, agent_id, None).await;
        {
            let mut state = relay.state.lock().await;
            let record = state.agents.get_mut(&agent_id).expect("Agent 应存在");
            record.hello.capabilities =
                CapabilitySet::new([Capability::Cmd, Capability::TcpForward]);
            record
                .hello
                .environment
                .tools
                .push(remoteops_domain::ToolProfile {
                    name: "remoteops-desktop-v1".into(),
                    available: true,
                    version: None,
                });
            let mut context = remoteops_domain::TargetContext::default();
            context
                .capabilities
                .push(remoteops_domain::TargetCapabilityStatus {
                    capability: "tcp_forward_v2".into(),
                    status: remoteops_domain::CapabilityAvailability::Available,
                    reasons: Vec::new(),
                });
            record.hello.target_context = Some(context);
        }
        relay
            .update_agent_permission_mode(
                agent_id,
                agent.connection_generation,
                PermissionMode::FullAccess,
            )
            .await;

        let (human_id, human_gen, mut human_rx) =
            register_controller(&relay, ControllerKind::Human).await;
        let (ai_id, ai_gen, mut ai_rx) = register_controller(&relay, ControllerKind::Ai).await;
        for (controller_id, generation, mode) in [
            (human_id, human_gen, PermissionMode::FullAccess),
            (ai_id, ai_gen, PermissionMode::ControllerApproved),
        ] {
            let paired = relay
                .pair_controller(
                    controller_id,
                    generation,
                    PairRequest {
                        expected_agent_id: None,
                        connection_resume_token: None,
                        expected_session_id: None,
                        request_id: RequestId::new(),
                        pairing_code: agent.welcome.pairing_code.clone(),
                        permission_mode: mode,
                    },
                )
                .await;
            assert!(paired.error.is_none());
        }

        // 将 AI 通道升级为 FullAccess，并创建一条活跃 TCP 转发与一条实时桌面流。
        let initial_control = {
            let mut state = relay.state.lock().await;
            refresh_control_state(&mut state, session_id).expect("AI 授权状态应存在")
        };
        let (ctrl_tx, mut ctrl_rx) = test_channel();
        relay
            .handle_controller_control_state(
                ai_id,
                ai_gen,
                ControlStateRequest {
                    request_id: RequestId::new(),
                    session_id,
                    expected: Some(initial_control),
                    mode: Some(ControllerControlMode::FullAccess),
                    source: Some(ControlSource::Mcp),
                },
                &ctrl_tx,
            )
            .await;
        let full_control = match ctrl_rx.try_recv().expect("应返回授权结果") {
            WireMessage::ControlStateResult(result) => result.state.expect("应成功开启完全控制"),
            other => panic!("意外授权响应：{other:?}"),
        };

        relay
            .update_tcp_policy(
                "test",
                0,
                TcpForwardPolicy {
                    rules: vec![TcpForwardRule {
                        id: "diag-web".into(),
                        host: "127.0.0.1".into(),
                        port: 8080,
                        agent_id: Some(agent_id),
                        installation_id: None,
                        purpose: "隔离急停测试".into(),
                        expires_at: None,
                    }],
                    ..Default::default()
                },
            )
            .await
            .expect("更新 TCP 策略应成功");

        let ai_sender_handle = ai_sender(&relay, ai_id).await;
        let forward_id = RequestId::new();
        relay
            .forward_controller_request(
                ai_id,
                ai_gen,
                RemoteRequest {
                    request_id: forward_id,
                    session_id,
                    source: EventSource::Ai,
                    operation: RemoteOperation::CreateTcpForward {
                        host: "127.0.0.1".into(),
                        port: 8080,
                        local_address: "127.0.0.1:18089".into(),
                    },
                    approval_id: None,
                    payload_base64: None,
                    control_proof: Some(remoteops_protocol::ControlProof {
                        state: full_control.clone(),
                        basis: ControlBasis::FullAccess,
                    }),
                },
                &ai_sender_handle,
            )
            .await;

        let human_sender_handle = human_sender(&relay, human_id).await;
        relay
            .desktop_controller(
                human_id,
                human_gen,
                DesktopEvent {
                    close_reason: None,
                    session: session_id,
                    stream: RequestId::new(),
                    action: DesktopAction::Open,
                },
                &human_sender_handle,
            )
            .await;

        // 注入待审批条目（含其他会话的隔离条目）和一条在途 AI 请求。
        let target_approval_id = ApprovalId::new();
        let other_approval_id = ApprovalId::new();
        let stopped_request_id = RequestId::new();
        {
            let mut state = relay.state.lock().await;
            assert!(state.desktops.contains_key(&session_id));
            state.approvals.insert(
                target_approval_id,
                RelayApprovalRecord {
                    session_id,
                    owner_id: test_owner_id(),
                    operation: RemoteOperation::DeleteFile {
                        remote_path: "demo.txt".into(),
                    },
                    approval_id: target_approval_id,
                    state: ApprovalState::Pending,
                    expires_at: Utc::now() + Duration::minutes(5),
                    controller_id: ai_id,
                    controller_generation: ai_gen,
                    controller_kind: ControllerKind::Ai,
                },
            );
            state.approvals.insert(
                other_approval_id,
                RelayApprovalRecord {
                    session_id: SessionId::new(),
                    owner_id: test_owner_id(),
                    operation: RemoteOperation::DeleteFile {
                        remote_path: "other.txt".into(),
                    },
                    approval_id: other_approval_id,
                    state: ApprovalState::Pending,
                    expires_at: Utc::now() + Duration::minutes(5),
                    controller_id: ai_id,
                    controller_generation: ai_gen,
                    controller_kind: ControllerKind::Ai,
                },
            );
            state.in_flight.insert(
                stopped_request_id,
                InFlightRequest {
                    context_query: None,
                    binding_token: String::new(),
                    control_state: Some(full_control),
                    agent_id,
                    session_id,
                    controller_id: ai_id,
                    owner_id: test_owner_id(),
                    controller_generation: ai_gen,
                    controller_kind: ControllerKind::Ai,
                    source: EventSource::Ai,
                    approval: ApprovalState::NotRequired,
                    previous_takeover: None,
                },
            );
        }

        while agent_rx.try_recv().is_ok() {}
        while human_rx.try_recv().is_ok() {}
        while ai_rx.try_recv().is_ok() {}

        let outcome = relay.admin_emergency_stop(session_id, "admin_test").await;
        assert!(outcome.success && outcome.changed);

        let drain = |rx: &mut mpsc::Receiver<WireMessage>| {
            let mut out = Vec::new();
            while let Ok(message) = rx.try_recv() {
                out.push(message);
            }
            out
        };
        let agent_messages = drain(&mut agent_rx);
        let human_messages = drain(&mut human_rx);
        let ai_messages = drain(&mut ai_rx);

        assert!(
            agent_messages.iter().any(|message| matches!(
                message,
                WireMessage::Desktop(DesktopEvent {
                    session,
                    action: DesktopAction::Closed,
                    ..
                }) if *session == session_id
            )),
            "Agent 应收到实时桌面关闭通知"
        );
        assert!(
            human_messages.iter().any(|message| matches!(
                message,
                WireMessage::Desktop(DesktopEvent {
                    session,
                    action: DesktopAction::Closed,
                    ..
                }) if *session == session_id
            )),
            "Human 控制端应收到实时桌面关闭通知"
        );
        assert!(
            agent_messages.iter().any(|message| matches!(
                message,
                WireMessage::TcpForwardV2(TcpForwardFrame::Stop { forward_id: id, .. })
                    if *id == forward_id
            )),
            "Agent 应收到 TCP 转发关闭帧"
        );
        assert!(
            ai_messages.iter().any(|message| matches!(
                message,
                WireMessage::TcpForwardV2(TcpForwardFrame::Stop { forward_id: id, .. })
                    if *id == forward_id
            )),
            "AI 控制端应收到 TCP 转发关闭帧"
        );
        assert!(
            ai_messages.iter().any(|message| matches!(
                message,
                WireMessage::RemoteResponse(response)
                    if response.request_id == stopped_request_id
                        && response.session_id == session_id
                        && response.error_code.as_deref() == Some("emergency_stopped")
            )),
            "被中断的在途请求必须向所属 Controller 返回 emergency_stopped 响应"
        );
        assert!(
            agent_messages.iter().any(|message| matches!(
                message,
                WireMessage::ControllerBinding(binding)
                    if binding.session_id == session_id
                        && binding.permission_mode == PermissionMode::ReadOnly
            )),
            "Agent 应收到降级为 ReadOnly 的绑定广播"
        );
        assert!(
            agent_messages.iter().any(|message| matches!(
                message,
                WireMessage::AuthorizedRemoteRequest(authorized)
                    if authorized.request.operation == RemoteOperation::EmergencyStop
                        && authorized.authorization.permission_mode == PermissionMode::ReadOnly
            )),
            "Agent 应收到 ReadOnly 权限下的 EmergencyStop 指令"
        );
        assert!(
            ai_messages.iter().any(|message| matches!(
                message,
                WireMessage::ControlStateUpdated(state)
                    if state.session_id == session_id
                        && state.mode == ControllerControlMode::ReadOnly
            )),
            "AI 控制端应收到 ReadOnly 控制状态广播"
        );
        assert!(
            human_messages.iter().any(|message| matches!(
                message,
                WireMessage::ConnectionUpdated(desc)
                    if desc.session_id == session_id
                        && desc.permission_mode == PermissionMode::ReadOnly
            )),
            "Human 控制端应收到降级后的连接更新"
        );

        {
            let state = relay.state.lock().await;
            assert!(!state.desktops.contains_key(&session_id));
            assert!(!state.approvals.contains_key(&target_approval_id));
            assert!(
                state.approvals.contains_key(&other_approval_id),
                "其他会话的审批记录不应被误删"
            );
            assert!(!state.in_flight.contains_key(&stopped_request_id));
            let bindings = state
                .session_bindings
                .get(&session_id)
                .expect("Session 绑定应存在");
            assert_eq!(bindings.permission_mode(), PermissionMode::ReadOnly);
            assert!(bindings.human_takeover);
            assert_eq!(
                bindings
                    .ai
                    .as_ref()
                    .and_then(|binding| binding.control_state.as_ref())
                    .map(|control| control.mode),
                Some(ControllerControlMode::ReadOnly)
            );
        }

        // 急停后原 AI 控制端立即发写操作必须被拒绝，不能透传到 Agent。
        relay
            .forward_controller_request(
                ai_id,
                ai_gen,
                RemoteRequest {
                    request_id: RequestId::new(),
                    session_id,
                    source: EventSource::Ai,
                    operation: RemoteOperation::DeleteFile {
                        remote_path: "should-not-delete.txt".into(),
                    },
                    approval_id: None,
                    payload_base64: None,
                    control_proof: None,
                },
                &ai_sender_handle,
            )
            .await;
        assert!(matches!(
            ai_rx.try_recv(),
            Ok(WireMessage::Error { ref code, .. })
                if code == "ai_write_suspended" || code == "policy_denied"
        ));
        assert!(
            agent_rx.try_recv().is_err(),
            "急停后被拒绝的写操作不得转发给 Agent"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn human_emergency_stop_clears_session_approvals_and_tcp_forwards() {
        use remoteops_protocol::tcp_forward::{TcpForwardFrame, TcpForwardPolicy, TcpForwardRule};

        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, mut agent_rx, session_id) = ready_agent(&relay, agent_id, None).await;
        {
            let mut state = relay.state.lock().await;
            let record = state.agents.get_mut(&agent_id).expect("Agent 应存在");
            record.hello.capabilities =
                CapabilitySet::new([Capability::Cmd, Capability::TcpForward]);
            let mut context = remoteops_domain::TargetContext::default();
            context
                .capabilities
                .push(remoteops_domain::TargetCapabilityStatus {
                    capability: "tcp_forward_v2".into(),
                    status: remoteops_domain::CapabilityAvailability::Available,
                    reasons: Vec::new(),
                });
            record.hello.target_context = Some(context);
        }
        relay
            .update_agent_permission_mode(
                agent_id,
                agent.connection_generation,
                PermissionMode::FullAccess,
            )
            .await;
        let (human_id, human_gen, _human_rx) =
            register_controller(&relay, ControllerKind::Human).await;
        let (ai_id, ai_gen, mut ai_rx) = register_controller(&relay, ControllerKind::Ai).await;
        for (controller_id, generation, mode) in [
            (human_id, human_gen, PermissionMode::FullAccess),
            (ai_id, ai_gen, PermissionMode::ControllerApproved),
        ] {
            let paired = relay
                .pair_controller(
                    controller_id,
                    generation,
                    PairRequest {
                        expected_agent_id: None,
                        connection_resume_token: None,
                        expected_session_id: None,
                        request_id: RequestId::new(),
                        pairing_code: agent.welcome.pairing_code.clone(),
                        permission_mode: mode,
                    },
                )
                .await;
            assert!(paired.error.is_none());
        }
        let initial_control = {
            let mut state = relay.state.lock().await;
            refresh_control_state(&mut state, session_id).expect("AI 授权状态应存在")
        };
        let (ctrl_tx, mut ctrl_rx) = test_channel();
        relay
            .handle_controller_control_state(
                ai_id,
                ai_gen,
                ControlStateRequest {
                    request_id: RequestId::new(),
                    session_id,
                    expected: Some(initial_control),
                    mode: Some(ControllerControlMode::FullAccess),
                    source: Some(ControlSource::Mcp),
                },
                &ctrl_tx,
            )
            .await;
        let full_control = match ctrl_rx.try_recv().expect("应返回授权结果") {
            WireMessage::ControlStateResult(result) => result.state.expect("应成功开启完全控制"),
            other => panic!("意外授权响应：{other:?}"),
        };
        relay
            .update_tcp_policy(
                "test",
                0,
                TcpForwardPolicy {
                    rules: vec![TcpForwardRule {
                        id: "human-stop-tcp".into(),
                        host: "127.0.0.1".into(),
                        port: 8081,
                        agent_id: Some(agent_id),
                        installation_id: None,
                        purpose: "测试人工急停清理 TCP".into(),
                        expires_at: None,
                    }],
                    ..Default::default()
                },
            )
            .await
            .expect("更新 TCP 策略应成功");
        let forward_id = RequestId::new();
        let ai_sender_handle = ai_sender(&relay, ai_id).await;
        relay
            .forward_controller_request(
                ai_id,
                ai_gen,
                RemoteRequest {
                    request_id: forward_id,
                    session_id,
                    source: EventSource::Ai,
                    operation: RemoteOperation::CreateTcpForward {
                        host: "127.0.0.1".into(),
                        port: 8081,
                        local_address: "127.0.0.1:18090".into(),
                    },
                    approval_id: None,
                    payload_base64: None,
                    control_proof: Some(remoteops_protocol::ControlProof {
                        state: full_control,
                        basis: ControlBasis::FullAccess,
                    }),
                },
                &ai_sender_handle,
            )
            .await;
        let approval_id = ApprovalId::new();
        relay.state.lock().await.approvals.insert(
            approval_id,
            RelayApprovalRecord {
                session_id,
                owner_id: test_owner_id(),
                operation: RemoteOperation::DeleteFile {
                    remote_path: "pending.txt".into(),
                },
                approval_id,
                state: ApprovalState::Pending,
                expires_at: Utc::now() + Duration::minutes(5),
                controller_id: ai_id,
                controller_generation: ai_gen,
                controller_kind: ControllerKind::Ai,
            },
        );
        while agent_rx.try_recv().is_ok() {}
        while ai_rx.try_recv().is_ok() {}

        let human_sender_handle = human_sender(&relay, human_id).await;
        relay
            .forward_controller_request(
                human_id,
                human_gen,
                RemoteRequest {
                    request_id: RequestId::new(),
                    session_id,
                    source: EventSource::Human,
                    operation: RemoteOperation::EmergencyStop,
                    approval_id: None,
                    payload_base64: None,
                    control_proof: None,
                },
                &human_sender_handle,
            )
            .await;

        assert!(
            !relay
                .state
                .lock()
                .await
                .approvals
                .contains_key(&approval_id)
        );
        let mut saw_ai_stop = false;
        while let Ok(message) = ai_rx.try_recv() {
            if matches!(
                message,
                WireMessage::TcpForwardV2(TcpForwardFrame::Stop { forward_id: id, .. })
                    if id == forward_id
            ) {
                saw_ai_stop = true;
            }
        }
        assert!(saw_ai_stop, "人工急停应立即向 AI 发送 TCP 转发关闭帧");
    }

    #[tokio::test]
    async fn update_agent_permission_mode_uses_global_revision_without_collision() {
        let relay = relay(Duration::minutes(10));
        let agent_id = AgentInstanceId::new();
        let (agent, _agent_rx, session_id) = ready_agent(&relay, agent_id, None).await;
        relay
            .update_agent_permission_mode(
                agent_id,
                agent.connection_generation,
                PermissionMode::ApprovalRequired,
            )
            .await;
        let (ai_id, ai_gen, _ai_rx) = register_controller(&relay, ControllerKind::Ai).await;
        let paired = relay
            .pair_controller(
                ai_id,
                ai_gen,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code.clone(),
                    permission_mode: PermissionMode::FullAccess,
                },
            )
            .await;
        assert!(paired.error.is_none());

        let before = {
            let mut state = relay.state.lock().await;
            refresh_control_state(&mut state, session_id).expect("AI 授权状态应存在")
        };
        assert_eq!(before.mode, ControllerControlMode::ExternalApproval);

        // 模拟其他会话消耗全局修订号；如果此处使用 saturating_add(1)，将与并发修订号碰撞或倒退。
        let concurrent_revision = control::next_revision();
        assert!(concurrent_revision > before.revision);

        relay
            .update_agent_permission_mode(
                agent_id,
                agent.connection_generation,
                PermissionMode::FullAccess,
            )
            .await;

        let after = {
            let mut state = relay.state.lock().await;
            refresh_control_state(&mut state, session_id).expect("AI 授权状态应存在")
        };
        assert_eq!(after.mode, ControllerControlMode::StepByStep);
        assert!(
            after.revision > concurrent_revision,
            "update_agent_permission_mode 必须使用全局单调修订号，不得与并发修订号碰撞"
        );
    }

    #[test]
    fn save_persisted_state_removes_temp_file_when_rename_fails() {
        let dir =
            std::env::temp_dir().join(format!("remoteops-state-cleanup-test-{}", Uuid::new_v4()));
        // 将目标路径预先建为非空目录，使跨平台 rename 必定失败。
        let target_dir = dir.join("relay-state.json");
        std::fs::create_dir_all(&target_dir).expect("创建占位目录");
        std::fs::write(target_dir.join("keep"), b"x").expect("写入占位文件");

        let state = RelayState::default();
        assert!(save_persisted_state(&target_dir, &state).is_err());

        let leftover_temps = std::fs::read_dir(&dir)
            .expect("读取父目录")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .count();
        assert_eq!(leftover_temps, 0, "保存失败时不得残留 .tmp-* 临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_token_matches_uses_constant_time_comparison() {
        let agent_id = AgentInstanceId::new();
        let mut agent = AgentRecord {
            visual_context: visual_context::VisualContext::default(),
            hello: hello(agent_id, None),
            lease: PairingLease::new(
                agent_id,
                AccessCode::parse("123456789").unwrap(),
                Utc::now(),
                Duration::minutes(10),
            ),
            test_pairing: None,
            resume_token: Some("current-secret-token-value".to_owned()),
            previous_resume_token: Some(PreviousResumeToken::Token(
                "previous-secret-token-value".to_owned(),
            )),
            pending_resume: None,
            managed_target_id: None,
            legacy_boot: false,
            retired_boots: BTreeSet::new(),
            connection_generation: 1,
            ready: true,
            session_id: SessionId::new(),
            sender: None,
            last_seen: Utc::now(),
            persisted_lease_expires_at: Utc::now(),
            ever_paired: false,
            lease_expired: false,
            permission_mode: PermissionMode::ApprovalRequired,
        };

        let current = "current-secret-token-value".to_owned();
        let previous = "previous-secret-token-value".to_owned();
        let wrong = "current-secret-token-valuX".to_owned();
        let shorter = "current-secret".to_owned();

        assert!(resume_token_matches(&agent, Some(&current)));
        assert!(resume_token_matches(&agent, Some(&previous)));
        assert!(!resume_token_matches(&agent, Some(&wrong)));
        assert!(!resume_token_matches(&agent, Some(&shorter)));
        assert!(!resume_token_matches(&agent, None));

        agent.previous_resume_token = Some(PreviousResumeToken::Absent);
        assert!(resume_token_matches(&agent, None));
    }
}
