//! 现场 Agent 的运行时实现。
//!
//! 该模块负责主动连接 Relay、验证远程请求、调用设备适配器并维护 Agent
//! 状态。GUI 和 Windows Service 只负责宿主生命周期与展示，不能绕过这里的
//! 权限、Session 和操作校验。

/// Redact host diagnostic text using the same public audit policy as operation logs.
#[must_use]
pub fn redact_diagnostic(text: &str) -> String {
    static REDACTOR: std::sync::OnceLock<remoteops_audit::Redactor> = std::sync::OnceLock::new();
    REDACTOR
        .get_or_init(remoteops_audit::Redactor::default)
        .redact(text)
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
mod console;
#[cfg(all(windows, feature = "desktop-pilot"))]
mod desktop;
mod host_business;
pub use host_business::{HostBusinessProvider, HostCapability, HostQuery, HostServiceDescription};
mod observation;
mod operation_log;
mod test_key;
pub use observation::{BoundedAgentEventReceiver, BoundedAgentEventSender, bounded_agent_events};
mod product;
mod runtime;
mod ssh_trust_cli;
mod tcp_forward;
mod tool_transport;
pub use console::{
    run_product_console, run_product_console_with_test_key, run_product_console_with_tools,
};
pub use remoteops_device::{BundledToolPaths, BundledTools, EmbeddedTool};
pub use remoteops_domain::AgentRunMode;
pub use remoteops_product::{EndpointPolicy, ProductProfile};
pub use runtime::{
    AgentCapabilityPolicy, AgentRuntimeOptions, AgentUiLanguage, VisualProviderFactory,
};
pub use ssh_trust_cli::{handle_ssh_trust_cli, handle_ssh_trust_cli_with_tools};
pub use test_key::{TestKeyAction, generate_test_key, split_test_key_args};

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::mpsc as std_mpsc,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::Instant,
};

use anyhow::{Context, anyhow, bail};
#[cfg(test)]
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, Utc};
use clap::Parser;
use remoteops_audit::sha256_bytes;
use remoteops_device::{
    CommandOutputChunk, FileCommitControl, FileTransferProvider, MAX_FILE_CHUNK_BYTES,
    PortProbeProvider, SerialProvider, ShellProvider, SshProvider, SystemDevice,
    SystemDuplexSerialSession, SystemFileUploadSession, SystemInteractiveShellSession,
    SystemProvider, TcpExchangeProvider,
};
use remoteops_domain::{
    AgentBootId, AgentInstanceId, ApprovalState, Capability, CapabilitySet, ControllerInstanceId,
    ControllerOwnerId, EnvironmentProfile, EventPayload, FileTransferId, PermissionMode,
    RemoteEvent, RemoteOperation, RequestId, SerialSessionId, SessionId, ShellId, ShellKind,
    ShellProfile, ToolProfile, VisualWaitCondition, normalize_visual_wait_timeout,
};
use remoteops_policy::{DefaultPolicy, PolicyDecision, RiskLevel};
use remoteops_protocol::{
    AgentHello, AgentLeaseRenewed, AgentPermissionModeChanged, AgentResumeCommitAck,
    AgentWelcomeAck, AuthorizedRemoteRequest, ClientHello, ControlBasis, ControlSource,
    ControlStateRequest, ControlStateResult, ControllerBinding, ControllerControlMode,
    CredentialEncryptionContext, CredentialEncryptionKeyPair, EncryptedCredentialPayload,
    PROTOCOL_VERSION, RemoteRequest, RemoteResponse, SessionControlState, WireMessage, connect_tls,
    load_client_config, load_native_client_config, normalize_certificate_fingerprint,
    open_credential, read_frame, write_frame,
};
use remoteops_serial::{
    SerialBatchPlan, SerialBatchRunner, SerialDirection, SerialObservedChunk, SerialQueryError,
    SerialQueryPlan, SerialQueryRunner, SerialQueryTransport, SerialTranscript,
};
use remoteops_visual::VisualProvider;
#[cfg(test)]
use remoteops_visual::default_visual_provider;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Mutex, Notify, mpsc, watch},
    task::JoinHandle,
    time::{Duration, interval, sleep, timeout},
};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

static NEXT_EVENT_EPOCH: AtomicU64 = AtomicU64::new(1);
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_TRANSFER_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_PENDING_TASKS: usize = 32;
const MAX_PENDING_TASKS_PER_SESSION: usize = 8;
const MAX_SHELL_SESSIONS: usize = 8;
const MAX_SHELL_SESSIONS_PER_SESSION: usize = 4;
const MAX_SERIAL_SESSIONS: usize = 8;
const MAX_SERIAL_SESSIONS_PER_SESSION: usize = 4;
const SERIAL_CLOSE_GRACE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_FILE_UPLOAD_SESSIONS: usize = 8;
const MAX_FILE_UPLOAD_SESSIONS_PER_SESSION: usize = 4;
const AGENT_CONFIG_FILE_NAME: &str = "agent-config.json";
const DEFAULT_RETRY_SECONDS: u64 = 3;
const AGENT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const AGENT_STABLE_SESSION_THRESHOLD: Duration = Duration::from_secs(30);
const AGENT_FRAME_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 可以安全写入普通 JSON 文件的 Agent 配置。
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AgentFileConfig {
    /// 本地显式配置的资源仓库与 HTTPS 下载来源；缺省关闭。
    #[serde(default)]
    pub resource_tools: remoteops_resources::ResourceConfig,
    /// 新绑定的默认控制偏好；旧配置保持逐项确认。
    #[serde(default)]
    pub default_full_control: bool,
    /// Relay TLS 地址，例如 `relay.example.com:7443`。
    pub relay: Option<String>,
    /// Relay 证书中的 DNS 名称或 IP；省略时从 Relay 地址推导。
    pub server_name: Option<String>,
    /// 可选的自签名 CA 证书路径。
    pub ca_cert: Option<PathBuf>,
    /// 用户确认并固定的 Relay 叶证书 SHA-256 指纹。
    pub tls_fingerprint: Option<String>,
    /// 断线重试间隔。
    pub retry_seconds: Option<u64>,
    /// 文件交换目录。
    pub transfer_root: Option<PathBuf>,
    /// Agent 身份和恢复令牌状态文件。
    pub state_file: Option<PathBuf>,
    /// 受保护的受管部署凭据文件；普通配置仅保存路径。
    #[serde(default)]
    pub managed_enrollment_file: Option<PathBuf>,
    /// 由 Agent 本地用户持久授权 `FullAccess` 的可信 Owner。
    #[serde(default)]
    pub trusted_full_access_owners: Vec<TrustedOwnerAuthorization>,
}

/// Agent 本地持久 `FullAccess` 授权记录。
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct TrustedOwnerAuthorization {
    /// Human 与 AI 共同使用的稳定 Owner 标识。
    pub owner_id: ControllerOwnerId,
    /// 本地用户最后确认该授权的时间。
    pub granted_at: DateTime<Utc>,
}

/// Agent 运行参数，由 CLI 和 GUI 共同使用。
#[derive(Clone, Debug)]
pub struct AgentConfig {
    /// 本地配置的公开工具资源；远程请求不能更改下载信任来源。
    pub resource_tools: remoteops_resources::ResourceConfig,
    /// 新绑定是否请求现场默认完全控制。
    pub default_full_control: bool,
    /// Relay TLS 地址。
    pub relay: String,
    /// Relay 证书中的 DNS 名称或 IP。
    pub server_name: String,
    /// 可选的自签名 CA 证书。
    pub ca_cert: Option<PathBuf>,
    /// 用户确认并固定的 Relay 叶证书 SHA-256 指纹。
    pub tls_fingerprint: Option<String>,
    /// 断线重试间隔。
    pub retry_seconds: u64,
    /// 文件交换目录。
    pub transfer_root: PathBuf,
    /// 测试时覆盖 Agent 实例标识。
    pub instance_id: Option<AgentInstanceId>,
    /// Agent 身份和恢复令牌状态文件。
    pub state_file: PathBuf,
    /// 受管模式专用登记凭据文件，不在普通配置保存凭据内容。
    pub managed_enrollment_file: Option<PathBuf>,
    /// 由配置文件持久授权 `FullAccess` 的可信 Owner 及变更时间。
    pub trusted_full_access_owners: BTreeMap<ControllerOwnerId, DateTime<Utc>>,
    /// 仅当前 Agent 进程生命周期授权 `FullAccess` 的 Owner。
    pub session_full_access_owners: BTreeSet<ControllerOwnerId>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            resource_tools: remoteops_resources::ResourceConfig::default(),
            default_full_control: false,
            relay: String::new(),
            server_name: String::new(),
            ca_cert: None,
            tls_fingerprint: None,
            retry_seconds: DEFAULT_RETRY_SECONDS,
            transfer_root: default_transfer_root(),
            instance_id: None,
            state_file: default_state_file(),
            managed_enrollment_file: None,
            trusted_full_access_owners: BTreeMap::new(),
            session_full_access_owners: BTreeSet::new(),
        }
    }
}

impl AgentConfig {
    /// 读取默认或显式指定的 JSON 配置文件；默认文件不存在时返回空白配置供参数覆盖。
    ///
    /// # Errors
    ///
    /// 显式配置文件不存在、无法读取或 JSON 格式无效时返回错误。
    pub fn load_file(config_path: Option<&Path>) -> anyhow::Result<Self> {
        Self::load_file_with_profile(config_path, &ProductProfile::default())
    }

    /// Load once, retaining the difference between absent and explicitly false preferences.
    /// # Errors
    /// Reports invalid JSON, paths, and fixed endpoint conflicts.
    pub fn load_file_with_profile(
        config_path: Option<&Path>,
        profile: &ProductProfile,
    ) -> anyhow::Result<Self> {
        Self::load_file_with_defaults(config_path, profile, Self::for_product(profile))
    }

    /// 从机器级配置目录加载服务产品，缺省身份与交换目录不落入登录用户目录。
    /// # Errors
    /// 配置读取、产品校验或 JSON 格式失败时返回错误。
    pub fn load_service_file_with_profile(
        path: &Path,
        profile: &ProductProfile,
    ) -> anyhow::Result<Self> {
        let mut defaults = Self::for_product(profile);
        let path = std::path::absolute(path).context("无法解析服务配置绝对路径")?;
        let directory = path.parent().context("服务配置路径缺少父目录")?;
        defaults.state_file = directory.join(&profile.state_file_name);
        defaults.transfer_root = directory.join("transfer");
        Self::load_file_with_defaults(Some(&path), profile, defaults)
    }

    fn load_file_with_defaults(
        config_path: Option<&Path>,
        profile: &ProductProfile,
        defaults: Self,
    ) -> anyhow::Result<Self> {
        profile.validate()?;
        let path = std::path::absolute(
            config_path.map_or_else(|| Self::product_config_path(profile), Path::to_path_buf),
        )
        .context("无法解析 Agent 配置绝对路径")?;
        if !path.exists() {
            if config_path.is_some() {
                bail!("Agent 配置文件不存在：{}", path.display());
            }
            return Ok(defaults);
        }

        let text = fs::read_to_string(&path)
            .with_context(|| format!("无法读取 Agent 配置文件 {}", path.display()))?;
        let stored: product::StoredAgentConfig = serde_json::from_str(&text)
            .with_context(|| format!("Agent 配置文件格式无效：{}", path.display()))?;
        let file_config = stored.config;
        let base_directory = path.parent().unwrap_or_else(|| Path::new("."));
        let mut config = defaults;
        config.resource_tools = file_config.resource_tools;
        if let Some(relay) = file_config.relay {
            if relay != config.relay && file_config.server_name.is_none() {
                config.server_name.clear();
            }
            config.relay = relay;
        }
        if let Some(server_name) = file_config.server_name {
            config.server_name = server_name;
        }
        config.ca_cert = file_config
            .ca_cert
            .map(|path| resolve_config_path(base_directory, path));
        config.default_full_control = stored
            .default_full_control
            .unwrap_or(profile.default_full_control);
        config.tls_fingerprint = file_config.tls_fingerprint;
        config.managed_enrollment_file = file_config
            .managed_enrollment_file
            .map(|path| resolve_config_path(base_directory, path));
        if let Some(retry_seconds) = file_config.retry_seconds {
            config.retry_seconds = retry_seconds;
        }
        if let Some(transfer_root) = file_config.transfer_root {
            config.transfer_root = resolve_config_path(base_directory, transfer_root);
        }
        if let Some(state_file) = file_config.state_file {
            config.state_file = resolve_config_path(base_directory, state_file);
        }
        for authorization in file_config.trusted_full_access_owners {
            if config
                .trusted_full_access_owners
                .insert(authorization.owner_id, authorization.granted_at)
                .is_some()
            {
                bail!(
                    "Agent 配置中的 trusted_full_access_owners 包含重复 Owner：{}",
                    authorization.owner_id
                );
            }
        }
        Ok(config)
    }

    /// 把当前非敏感运行配置保存到 JSON 文件。
    ///
    /// # Errors
    ///
    /// 当父目录无法创建、JSON 无法序列化或文件无法替换时返回错误。
    pub fn save_file(&self, path: &Path) -> anyhow::Result<()> {
        self.resource_tools.validate()?;
        let file_config = AgentFileConfig {
            resource_tools: self.resource_tools.clone(),
            default_full_control: self.default_full_control,
            relay: Some(self.relay.clone()),
            server_name: (!self.server_name.is_empty()).then(|| self.server_name.clone()),
            ca_cert: self.ca_cert.clone(),
            tls_fingerprint: self.tls_fingerprint.clone(),
            retry_seconds: Some(self.retry_seconds),
            transfer_root: Some(self.transfer_root.clone()),
            state_file: Some(self.state_file.clone()),
            managed_enrollment_file: self.managed_enrollment_file.clone(),
            trusted_full_access_owners: self
                .trusted_full_access_owners
                .iter()
                .map(|(owner_id, granted_at)| TrustedOwnerAuthorization {
                    owner_id: *owner_id,
                    granted_at: *granted_at,
                })
                .collect(),
        };
        let contents = serde_json::to_vec_pretty(&file_config).context("无法序列化 Agent 配置")?;
        replace_file_recoverably(path, &contents)
            .with_context(|| format!("无法保存 Agent 配置文件 {}", path.display()))
    }

    /// 校验连接配置并在需要时从 Relay 地址推导 TLS 服务名。
    ///
    /// # Errors
    ///
    /// Relay 地址为空、格式无效或重试间隔为零时返回错误。
    pub fn normalize_and_validate(mut self) -> anyhow::Result<Self> {
        self.resource_tools.validate()?;
        self.relay = self.relay.trim().to_owned();
        self.server_name = self.server_name.trim().to_owned();
        if self.relay.is_empty() {
            bail!(
                "未配置 Relay。请创建 {}，或使用 --relay / REMOTEOPS_RELAY",
                default_agent_config_path().display()
            );
        }
        if self.server_name.is_empty() {
            self.server_name = infer_server_name(&self.relay)?;
        }
        if let Some(fingerprint) = self.tls_fingerprint.take() {
            self.tls_fingerprint = Some(
                normalize_certificate_fingerprint(&fingerprint)
                    .context("Agent 配置中的 tls_fingerprint 无效")?,
            );
        }
        if self.retry_seconds == 0 {
            bail!("retry_seconds 必须大于 0");
        }
        Ok(self)
    }
}

/// 返回便携模式下与 Agent 可执行文件同级的配置文件路径。
#[must_use]
pub fn default_agent_config_path() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join(AGENT_CONFIG_FILE_NAME)
}

/// 返回旧版按用户保存 Agent 配置的路径。
#[must_use]
pub fn legacy_agent_config_path() -> PathBuf {
    env::var_os("LOCALAPPDATA").map_or_else(
        || PathBuf::from("RemoteOps").join(AGENT_CONFIG_FILE_NAME),
        |root| {
            PathBuf::from(root)
                .join("RemoteOps")
                .join(AGENT_CONFIG_FILE_NAME)
        },
    )
}

/// 返回当前应读取的 Agent 配置路径，并兼容旧版用户目录配置。
#[must_use]
pub fn active_agent_config_path() -> PathBuf {
    let portable = default_agent_config_path();
    let legacy = legacy_agent_config_path();
    select_agent_config_path(portable, legacy)
}

fn select_agent_config_path(portable: PathBuf, legacy: PathBuf) -> PathBuf {
    if portable.is_file() {
        portable
    } else if legacy.is_file() {
        legacy
    } else {
        portable
    }
}

fn replace_file_recoverably(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    // 先拒绝目录，避免 Windows 应用重定向把目标保存成另一路径的文件。
    if path.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            "配置文件路径不能是目录",
        ));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(contents)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn resolve_config_path(base_directory: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        base_directory.join(path)
    }
}

fn infer_server_name(relay: &str) -> anyhow::Result<String> {
    let relay = relay.trim();
    if let Some((host, _)) = relay
        .strip_prefix('[')
        .and_then(|value| value.split_once(']'))
    {
        return Ok(host.to_owned());
    }
    relay
        .rsplit_once(':')
        .map(|(host, _)| host.trim().to_owned())
        .filter(|host| !host.is_empty())
        .ok_or_else(|| anyhow!("Relay 地址必须使用 host:port 格式：{relay}"))
}

/// Agent 向表现层报告的生命周期事件。
#[derive(Clone, Debug)]
pub enum AgentEvent {
    /// A new transport epoch for opt-in presentation hosts.
    ConnectionEpoch(u64),
    /// Task events scoped to the transport that produced them.
    ScopedOperation { epoch: u64, event: Box<AgentEvent> },
    /// Relay 已确认或拒绝现场控制权限请求。
    ControlStateResult(ControlStateResult),
    /// 自动授权已发出，等待 Relay 确认。
    ControlStatePending(RequestId),
    /// 本地状态与设备能力已经初始化。
    Started {
        /// 跨进程保持不变的 Agent 标识。
        agent_instance_id: AgentInstanceId,
        /// 当前目标 Relay。
        relay: String,
        /// 文件交换目录。
        transfer_root: PathBuf,
        /// 当前检测到的远程能力。
        capabilities: CapabilitySet,
    },
    /// 正在建立 Relay 连接。
    Connecting,
    /// 已建立 Relay 连接并取得控制码。
    Connected {
        /// 同平台同产品有已发布更新时的最新版本。
        latest_update: Option<String>,
        /// 供工程师配对的临时控制码。
        pairing_code: String,
        /// 控制码租约到期时间。
        lease_expires_at: DateTime<Utc>,
    },
    /// 已登记受管目标，保持无码待命，等待门户邀请。
    Registered {
        /// 同平台同产品有已发布更新时的最新版本。
        latest_update: Option<String>,
        /// 门户稳定目标标识。
        managed_target_id: Option<String>,
    },
    /// Relay 接受心跳续租后更新控制码租约到期时间。
    LeaseRenewed {
        /// 控制码租约新的到期时间。
        lease_expires_at: DateTime<Utc>,
    },
    /// 当前已绑定的控制端数量发生变化。
    ControllerCountChanged {
        /// 当前活动 Controller 绑定数量。
        active_connections: usize,
    },
    /// 当前 Controller Owner、请求权限和 Agent 本地授权状态发生变化。
    ControllerBindingsChanged {
        /// 当前活动 Controller 绑定快照。
        bindings: Vec<AgentControllerBinding>,
    },
    /// 已授权操作的本地来源与资源信息，不含认证载荷。
    OperationContext {
        /// 对应的远程请求。
        request_id: RequestId,
        /// 操作类型。
        kind: AgentOperationKind,
        /// 控制端来源。
        source: remoteops_domain::EventSource,
        /// 可选的持久 Shell 或串口资源标识。
        resource_id: Option<String>,
        /// 已解析的真实命令解释器；SSH、串口及未知资源不借用命令正文猜测。
        shell: Option<ShellKind>,
    },
    /// 远程操作的本地展示日志。
    OperationLog(AgentOperationLog),
    /// 面向只读终端的结构化、已脱敏展示；不进入远程线协议。
    OperationPresentation {
        /// 完整请求标识，供并发任务关联。
        request_id: RequestId,
        /// 命令、输出或结果的语义颜色角色。
        role: AgentPresentationRole,
        /// 已经过现有完整行与凭据脱敏策略的正文。
        text: String,
        /// 本条是否为显示终态；标准错误输出为 false。
        terminal: bool,
    },
    /// 已聚合的完整串口输出；累计值不依赖显示队列是否丢帧。
    OperationOutputUpdate {
        /// 对应的串口打开请求。
        request_id: RequestId,
        /// 完整、已脱敏的输出正文。
        text: String,
        /// 稳定显示记录及累计次数。
        repetition: AgentOutputRepetition,
    },
    /// 远程请求的真实执行阶段发生变化，独立于输出日志级别。
    OperationStateChanged {
        /// 对应远程请求，便于区分并发操作。
        request_id: RequestId,
        /// 当前执行阶段。
        state: AgentOperationState,
    },
    /// 连接中断，等待自动重试。
    Reconnecting {
        /// 面向现场人员的简短原因。
        message: String,
        /// 下一次重试前的等待秒数。
        retry_seconds: u64,
    },
    /// Agent 已按用户要求停止。
    Stopped,
    /// Agent 无法继续启动或运行。
    Failed {
        /// 可用于现场排查的脱敏错误信息。
        message: String,
    },
}

/// 供本地表现层跟踪的远程请求执行阶段。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentOperationState {
    /// Request was explicitly cancelled.
    Cancelled,
    /// Transport or session ended before completion.
    Interrupted,
    /// 操作已经开始执行。
    Running,
    /// 操作已成功完成。
    Succeeded,
    /// 操作执行失败、被拒绝或被中断。
    Failed,
}

/// 本地只读观察窗的操作来源类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentOperationKind {
    /// 本机一次性或持久 Shell。
    Shell,
    /// 远端 SSH 命令。
    Ssh,
    /// 串口读取、写入或查询。
    Serial,
    /// 其他诊断操作。
    Other,
}

/// GUI 中显示的远程操作日志级别。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentPresentationRole {
    /// 实际命令或明确的操作说明。
    Command,
    /// 普通返回内容，不根据正文词语推断成败。
    Output,
    /// 已确认成功的结果。
    Success,
    /// 标准错误或失败结果，不据此推断任务终态。
    Error,
    /// 同一请求的资源准备进度，界面原位更新。
    Progress,
    /// 简短的过程说明。
    Info,
}

/// GUI 中显示的远程操作日志级别。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgentLogLevel {
    /// 操作正在执行。
    Running,
    /// 操作已成功完成。
    Success,
    /// 操作执行失败或被中断。
    Error,
    /// 普通状态信息。
    Info,
}

/// 本地显示旁路的重复记录标识；不进入远程线协议。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentOutputRepetition {
    /// 进程内唯一的记录标识。
    pub record_id: u64,
    /// 包含首次输出的累计次数。
    pub total: u64,
}

/// 一条供本地 GUI 展示的远程操作日志。
#[derive(Clone, Debug)]
pub struct AgentOperationLog {
    /// 连续串口输出的稳定记录及累计次数；普通日志为空。
    pub repetition: Option<AgentOutputRepetition>,
    /// 对应远程请求，便于区分并发操作。
    pub request_id: Option<RequestId>,
    /// 日志发生时间。
    pub occurred_at: DateTime<Utc>,
    /// 日志级别。
    pub level: AgentLogLevel,
    /// 已脱敏的日志内容。
    pub message: String,
}

/// Agent 向本地表现层公开的 Controller 绑定摘要。
#[derive(Clone, Debug)]
pub struct AgentControllerBinding {
    /// 中继对当前安装的设备授权；未启用该策略或旧中继未报告时为空。
    pub installation_grant: Option<bool>,
    /// 现场可撤销的当前 AI 绑定。旧中继和人工绑定为空。
    pub disconnect_target: Option<BindingDisconnectTarget>,
    /// Relay 确认的有效会话授权，缺失时不能视为已授权。
    pub control_state: Option<SessionControlState>,
    /// Controller 的稳定 Owner。
    pub owner_id: ControllerOwnerId,
    /// Human 或 AI Controller 类型。
    pub controller_kind: remoteops_protocol::ControllerKind,
    /// Relay 会话当前请求的权限。
    pub permission_mode: PermissionMode,
    /// Controller 上报的控制模式，仅供展示，不参与授权判断。
    pub controller_control_mode: Option<ControllerControlMode>,
    /// Agent 本地是否允许该 Owner 使用 `FullAccess`。
    pub full_access_authorized_locally: bool,
}

/// 仅用于撤销当前 AI 配对的句柄，调试输出不包含绑定凭据。
#[derive(Clone, PartialEq, Eq)]
pub struct BindingDisconnectTarget {
    session_id: SessionId,
    token: String,
    kind: remoteops_protocol::ControllerKind,
}

impl std::fmt::Debug for BindingDisconnectTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BindingDisconnectTarget")
    }
}

/// 标识同一控制端配对绑定的稳定键（跨 Agent 闪断重连保持不变，不依赖 `agent_generation`）。
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ControlBindingKey {
    session_id: SessionId,
    controller_id: ControllerInstanceId,
    controller_generation: u64,
}

impl ControlBindingKey {
    const fn from_state(state: &SessionControlState) -> Self {
        Self {
            session_id: state.session_id,
            controller_id: state.controller_id,
            controller_generation: state.controller_generation,
        }
    }
}

/// Agent 本地用户对当前进程选择的权限模式。
#[derive(Clone, Debug)]
pub struct AgentPermissionControl {
    /// 向 Agent 运行时广播权限模式变化。
    sender: watch::Sender<PermissionMode>,
    // 本地变更请求独立于旧 Owner 权限。
    control_requests: tokio::sync::broadcast::Sender<ControlStateRequest>,
    disconnect_requests: tokio::sync::broadcast::Sender<BindingDisconnectTarget>,
    disconnect_supported: Arc<AtomicBool>,
    human_disconnect_supported: Arc<AtomicBool>,
    default_full: Arc<AtomicBool>,
    // 按绑定维度隔离自动完全控制抑制，避免单通道降级波及其他通道或新配对。
    auto_suppressed_bindings: Arc<RwLock<BTreeSet<ControlBindingKey>>>,
    scoped_events: Arc<AtomicBool>,
    // 按 `(session_id, controller_id)` 隔离本地在途撤销闸门，拦截旧修订号写请求。
    locally_revoked: Arc<RwLock<BTreeMap<(SessionId, ControllerInstanceId), SessionControlState>>>,
}

impl AgentPermissionControl {
    /// 创建一个会话级权限控制器。
    #[must_use]
    pub fn new(permission_mode: PermissionMode) -> Self {
        let (sender, _) = watch::channel(permission_mode);
        Self {
            sender,
            control_requests: tokio::sync::broadcast::channel(16).0,
            disconnect_requests: tokio::sync::broadcast::channel(4).0,
            disconnect_supported: Arc::new(AtomicBool::new(false)),
            human_disconnect_supported: Arc::new(AtomicBool::new(false)),
            default_full: Arc::new(AtomicBool::new(false)),
            auto_suppressed_bindings: Arc::new(RwLock::new(BTreeSet::new())),
            scoped_events: Arc::new(AtomicBool::new(false)),
            locally_revoked: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    /// 根据 Agent 配置中的既有 Owner 授权确定初始模式。
    #[must_use]
    pub fn from_config(config: &AgentConfig) -> Self {
        let permission_mode = if config.trusted_full_access_owners.is_empty()
            && config.session_full_access_owners.is_empty()
        {
            PermissionMode::ApprovalRequired
        } else {
            PermissionMode::FullAccess
        };
        let control = Self::new(permission_mode);
        control.set_default_full_control(config.default_full_control);
        control
    }

    /// 更新已成功保存的默认偏好，不改变当前授权。
    pub fn set_default_full_control(&self, enabled: bool) {
        self.default_full.store(enabled, Ordering::SeqCst);
        if enabled {
            // 用户显式重新开启默认完全控制时，仅清除自动授权抑制；绝不清空在途写请求的本地撤销闸门。
            if let Ok(mut suppressed) = self.auto_suppressed_bindings.write() {
                suppressed.clear();
            }
        }
    }

    fn suppress_auto_full_control(&self, state: &SessionControlState) {
        if let Ok(mut suppressed) = self.auto_suppressed_bindings.write() {
            suppressed.insert(ControlBindingKey::from_state(state));
        }
    }

    fn clear_auto_full_control_suppression(&self, state: &SessionControlState) {
        if let Ok(mut suppressed) = self.auto_suppressed_bindings.write() {
            suppressed.remove(&ControlBindingKey::from_state(state));
        }
    }

    fn is_auto_full_control_suppressed(&self, state: &SessionControlState) -> bool {
        self.auto_suppressed_bindings
            .read()
            .is_ok_and(|suppressed| suppressed.contains(&ControlBindingKey::from_state(state)))
    }

    fn is_locally_revoked(&self, current: &SessionControlState) -> bool {
        self.locally_revoked.read().is_ok_and(|revoked| {
            revoked
                .get(&(current.session_id, current.controller_id))
                .is_some_and(|revoked| {
                    revoked.session_id == current.session_id
                        && revoked.controller_id == current.controller_id
                        && revoked.agent_generation == current.agent_generation
                        && revoked.controller_generation == current.controller_generation
                        && current.revision <= revoked.revision
                })
        })
    }

    /// 向运行中的 Agent 提交用户选中的 AI 绑定，结果由中继撤销通知确认。
    ///
    /// # Errors
    /// 当前连接不支持现场断开或已停止。
    pub fn disconnect_binding(&self, target: BindingDisconnectTarget) -> anyhow::Result<()> {
        self.disconnect_requests
            .send(target)
            .map(|_| ())
            .map_err(|_| anyhow!("Agent 未连接"))
    }

    /// 读取默认偏好。
    #[must_use]
    pub fn default_full_control(&self) -> bool {
        self.default_full.load(Ordering::SeqCst)
    }
    fn requests_full_on_pair(&self, binding: &ControllerBinding) -> bool {
        if !self.default_full_control()
            || binding.controller_kind != remoteops_protocol::ControllerKind::Ai
        {
            return false;
        }
        let Some(state) = binding.control_state.as_ref() else {
            return false;
        };
        if self.is_auto_full_control_suppressed(state) {
            return false;
        }
        if cfg!(feature = "managed-install-grant") {
            return binding.installation_grant == Some(true) && state.initialization_pending;
        }
        !cfg!(feature = "controller-approved-default")
    }

    /// 提交现场变更；逐项确认立即记录该绑定的自动授权抑制与在途撤销闸门，升回完全控制则解除抑制。
    ///
    /// # Errors
    ///
    /// Agent 尚未连接、运行时已停止或无法接收请求时返回错误。
    pub fn request_control(
        &self,
        state: SessionControlState,
        mode: ControllerControlMode,
    ) -> anyhow::Result<RequestId> {
        if mode == ControllerControlMode::StepByStep {
            self.suppress_auto_full_control(&state);
            if let Ok(mut revoked) = self.locally_revoked.write() {
                let key = (state.session_id, state.controller_id);
                let replace = revoked.get(&key).is_none_or(|existing| {
                    existing.agent_generation != state.agent_generation
                        || existing.controller_generation != state.controller_generation
                        || state.revision >= existing.revision
                });
                if replace {
                    revoked.insert(key, state.clone());
                }
            }
        }
        let binding_key = ControlBindingKey::from_state(&state);
        let request_id = RequestId::new();
        self.control_requests
            .send(ControlStateRequest {
                request_id,
                session_id: state.session_id,
                expected: Some(state),
                mode: Some(mode),
                source: Some(ControlSource::Local),
            })
            .map_err(|_| anyhow!("Agent 未连接"))?;
        if mode == ControllerControlMode::FullAccess
            && let Ok(mut suppressed) = self.auto_suppressed_bindings.write()
        {
            suppressed.remove(&binding_key);
        }
        Ok(request_id)
    }
    /// 返回当前本地权限模式。
    #[must_use]
    pub fn permission_mode(&self) -> PermissionMode {
        *self.sender.borrow()
    }

    /// 更新当前进程的本地权限模式。
    pub fn set_permission_mode(&self, permission_mode: PermissionMode) {
        self.sender.send_replace(permission_mode);
    }

    /// 订阅后续权限模式变化。
    fn subscribe(&self) -> watch::Receiver<PermissionMode> {
        self.sender.subscribe()
    }
}

impl Default for AgentPermissionControl {
    fn default() -> Self {
        Self::new(PermissionMode::ApprovalRequired)
    }
}

#[derive(Clone, Debug, Default)]
struct LocalPermissionPolicy {
    /// Agent GUI 或宿主为当前进程选择的权限模式。
    permission_control: AgentPermissionControl,
    /// 当前会话已经绑定的唯一 Owner。
    active_owner: Arc<RwLock<Option<ControllerOwnerId>>>,
    /// 配置文件中持久信任的 Owner。
    persistent_full_access_owners: BTreeSet<ControllerOwnerId>,
    /// 启动参数为当前进程信任的 Owner。
    session_full_access_owners: BTreeSet<ControllerOwnerId>,
    /// 宿主当前界面语言；缺省保持中文。
    ui_language: AgentUiLanguage,
}

impl LocalPermissionPolicy {
    fn from_config(config: &AgentConfig, permission_control: AgentPermissionControl) -> Self {
        Self {
            permission_control,
            active_owner: Arc::new(RwLock::new(None)),
            persistent_full_access_owners: config
                .trusted_full_access_owners
                .keys()
                .copied()
                .collect(),
            session_full_access_owners: config.session_full_access_owners.clone(),
            ui_language: AgentUiLanguage::default(),
        }
    }

    fn with_ui_language(mut self, ui_language: AgentUiLanguage) -> Self {
        self.ui_language = ui_language;
        self
    }

    fn english(&self) -> bool {
        self.ui_language.is_english()
    }

    fn allows(&self, owner_id: ControllerOwnerId, permission_mode: PermissionMode) -> bool {
        permission_mode != PermissionMode::FullAccess
            || self.persistent_full_access_owners.contains(&owner_id)
            || self.session_full_access_owners.contains(&owner_id)
            || (self.permission_control.permission_mode() == PermissionMode::FullAccess
                && self
                    .active_owner
                    .read()
                    .is_ok_and(|active_owner| *active_owner == Some(owner_id)))
    }

    fn set_active_owner(&self, owner_id: Option<ControllerOwnerId>) {
        if let Ok(mut active_owner) = self.active_owner.write() {
            *active_owner = owner_id;
        }
    }
}

/// Agent 生命周期事件发送端。
pub type AgentEventSender = std_mpsc::Sender<AgentEvent>;

#[derive(Clone)]
pub(crate) enum AgentEventSink {
    Legacy(AgentEventSender),
    Bounded(BoundedAgentEventSender),
}
impl AgentEventSink {
    fn send(&self, event: AgentEvent) {
        match self {
            Self::Legacy(sender) => {
                let _ = sender.send(event);
            }
            Self::Bounded(sender) => sender.send(event),
        }
    }
    fn bounded(&self) -> bool {
        matches!(self, Self::Bounded(_))
    }
}
fn redact_agent_event(event: &mut AgentEvent) {
    match event {
        AgentEvent::Reconnecting { message, .. } | AgentEvent::Failed { message } => {
            *message = redact_diagnostic(message);
        }
        AgentEvent::ScopedOperation { event, .. } => redact_agent_event(event),
        _ => {}
    }
}

fn emit_agent_event(sender: Option<&AgentEventSink>, mut event: AgentEvent) {
    redact_agent_event(&mut event);
    if let Some(sender) = sender {
        sender.send(event);
    }
}

/// Agent 本地身份和 Relay 恢复令牌。
#[derive(Deserialize, Serialize)]
struct AgentState {
    /// 跨进程保持不变的 Agent 实例标识。
    agent_instance_id: AgentInstanceId,
    /// Relay 最近确认的恢复令牌。
    resume_token: Option<String>,
    // 旧状态缺少此字段时，由恢复令牌是否存在推断登记结果。
    #[serde(default)]
    registration_completed: Option<bool>,
}

impl std::fmt::Debug for AgentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentState")
            .field("agent_instance_id", &self.agent_instance_id)
            .field(
                "resume_token",
                &self.resume_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("registration_completed", &self.registration_completed)
            .finish()
    }
}

#[derive(Clone)]
struct SerialRuntime {
    // 创建资源的控制端绑定。
    owner_binding: String,
    session_id: SessionId,
    port_name: String,
    writable: bool,
    port: Arc<dyn AgentSerialPort>,
    transcript: Arc<Mutex<SerialTranscript>>,
    activity: Arc<Notify>,
    operation_lock: Arc<Mutex<()>>,
    cancelled: Arc<AtomicBool>,
    reader_task: Arc<Mutex<Option<JoinHandle<()>>>>,
}

/// Agent 只依赖读写接口，生命周期测试无需真实串口设备。
#[async_trait::async_trait]
trait AgentSerialPort: Send + Sync {
    async fn read(&self, max_bytes: usize) -> Result<Vec<u8>, remoteops_device::DeviceError>;
    async fn write(&self, bytes: Vec<u8>) -> Result<usize, remoteops_device::DeviceError>;
}

#[async_trait::async_trait]
impl AgentSerialPort for SystemDuplexSerialSession {
    async fn read(&self, max_bytes: usize) -> Result<Vec<u8>, remoteops_device::DeviceError> {
        self.read(max_bytes).await
    }

    async fn write(&self, bytes: Vec<u8>) -> Result<usize, remoteops_device::DeviceError> {
        self.write(bytes).await
    }
}

struct AgentSerialQueryTransport {
    runtime: SerialRuntime,
}

#[async_trait::async_trait]
impl SerialQueryTransport for AgentSerialQueryTransport {
    async fn write_all(&self, bytes: &[u8]) -> Result<(), SerialQueryError> {
        if self.runtime.cancelled.load(Ordering::Acquire) {
            return Err(SerialQueryError::Transport("串口会话已关闭".to_owned()));
        }
        let written = match self.runtime.port.write(bytes.to_vec()).await {
            Ok(written) => written,
            Err(error) => {
                self.runtime.activity.notify_waiters();
                return Err(SerialQueryError::Transport(error.to_string()));
            }
        };
        if written != bytes.len() {
            return Err(SerialQueryError::Transport(format!(
                "期望写入 {} 字节，实际写入 {written} 字节",
                bytes.len()
            )));
        }
        self.runtime
            .transcript
            .lock()
            .await
            .push(SerialDirection::Transmit, bytes.to_vec());
        self.runtime.activity.notify_waiters();
        Ok(())
    }

    async fn latest_sequence(&self) -> Result<u64, SerialQueryError> {
        Ok(self.runtime.transcript.lock().await.latest_sequence())
    }

    async fn wait_for_chunks(
        &self,
        after_sequence: u64,
        wait: Duration,
    ) -> Result<Vec<SerialObservedChunk>, SerialQueryError> {
        loop {
            let notified = self.runtime.activity.notified();
            if self.runtime.cancelled.load(Ordering::Acquire) {
                return Err(SerialQueryError::Transport("串口会话已关闭".to_owned()));
            }
            let chunks = self
                .runtime
                .transcript
                .lock()
                .await
                .entries_after(after_sequence)
                .into_iter()
                .map(|entry| SerialObservedChunk {
                    sequence: entry.sequence,
                    direction: entry.direction,
                    bytes: entry.bytes,
                })
                .collect::<Vec<_>>();
            if !chunks.is_empty() {
                return Ok(chunks);
            }
            if tokio::time::timeout(wait, notified).await.is_err() {
                return Ok(Vec::new());
            }
        }
    }
}

#[derive(Clone)]
struct ShellRuntime {
    // 创建资源的控制端绑定。
    owner_binding: String,
    /// 所属远程逻辑会话。
    session_id: SessionId,
    /// 实际 Shell 类型。
    shell: ShellKind,
    /// 持久 Shell 子进程。
    session: SystemInteractiveShellSession,
    /// 每次登记的身份，防止旧任务移除后来登记的句柄。
    identity: Arc<()>,
}

#[derive(Debug)]
struct ShellOperationError {
    shell_id: ShellId,
    shell: ShellKind,
    shell_closed: bool,
    source: remoteops_device::DeviceError,
}

impl std::fmt::Display for ShellOperationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.source.fmt(formatter)
    }
}

impl std::error::Error for ShellOperationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Clone, Debug)]
struct FileUploadRuntime {
    /// 所属远程逻辑会话。
    session_id: SessionId,
    /// Agent 端受控临时上传会话。
    upload: SystemFileUploadSession,
    /// 创建会话时已由 Device 验证的目标相对路径，完成回执不能依赖 Controller 猜测。
    remote_path: String,
    /// 上传到 Unix/Linux 目标后是否赋予可执行权限位。
    executable: bool,
}

#[derive(Clone)]
struct RequestRuntimeState {
    /// 当前 Agent 握手声明的协议版本，用于凭据 AAD。
    protocol_version: u16,
    // 当前配对的最近一次已知桌面结束原因。
    desktop_close: Option<remoteops_domain::DesktopCloseReport>,
    // 此请求经 Relay 认证的绑定，资源按此归属独立释放。
    binding_token: String,
    // 本地观察器不参与协议和授权。
    log_observer: Option<Arc<std::sync::Mutex<operation_log::LogObserver>>>,
    /// 本次文件操作的取消与不可逆提交点。
    file_commit: FileCommitControl,
    /// 持久 Shell 会话。
    shell_sessions: Arc<Mutex<BTreeMap<ShellId, ShellRuntime>>>,
    /// 串口会话。
    serial_sessions: Arc<Mutex<BTreeMap<SerialSessionId, SerialRuntime>>>,
    /// 分块文件上传会话。
    file_uploads: Arc<Mutex<BTreeMap<FileTransferId, FileUploadRuntime>>>,
    /// 当前连接已经消费的加密凭据载荷标识。
    used_credential_envelopes: Arc<Mutex<BTreeSet<RequestId>>>,
    /// 当前用户 Session 的图形 Provider。
    visual_provider: Arc<dyn VisualProvider>,
    // 同一运行的产品上限与宿主事实，断线重连不能放宽。
    boundary: Arc<runtime::RuntimeBoundary>,
}

struct PendingTask {
    // 现场断开时只取消由该次配对创建的任务。
    binding_token: String,
    // 外部调用取消后不能把未知远端结果解释为尚未执行。
    resource_call: bool,
    /// 完成上传被取消时回收对应的暂存会话。
    file_transfer_id: Option<FileTransferId>,
    /// 文件请求必须与 blocking 提交协作取消，不能只 abort 外层 future。
    file_commit: Option<FileCommitControl>,
    /// 请求所属的逻辑会话，用于限制单会话并发。
    session_id: SessionId,
    /// Tokio 请求任务；取消时必须等待其底层资源完成清理。
    task: JoinHandle<()>,
    /// 请求唯一的原子终态提交点。
    terminal: Arc<AtomicTaskTerminal>,
    /// 持久 Shell 命令需要先中断底层进程，再结束 Rust 任务。
    interactive_shell: Option<SystemInteractiveShellSession>,
}

/// 请求任务的一次性终态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
enum TaskTerminal {
    /// 请求仍在执行。
    Running = 0,
    /// 请求已成功完成。
    Completed = 1,
    /// 请求已失败。
    Failed = 2,
    /// 请求已被人工取消。
    Cancelled = 3,
    /// 连接断开后静默终止。
    Aborted = 4,
}

impl TaskTerminal {
    /// 从原子整数恢复任务终态。
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Running,
            1 => Self::Completed,
            2 => Self::Failed,
            3 => Self::Cancelled,
            4 => Self::Aborted,
            _ => unreachable!("任务终态原子值不应超出枚举范围"),
        }
    }

    /// 是否已经产生面向控制端的业务终态。
    const fn is_reported(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// 保证每个请求只有一个终态提交者。
struct AtomicTaskTerminal {
    /// 当前任务终态。
    value: AtomicU8,
}

impl AtomicTaskTerminal {
    /// 创建运行中的任务终态。
    const fn running() -> Self {
        Self {
            value: AtomicU8::new(TaskTerminal::Running as u8),
        }
    }

    /// 读取当前任务终态。
    fn load(&self) -> TaskTerminal {
        TaskTerminal::from_u8(self.value.load(Ordering::Acquire))
    }

    /// 尝试从运行中提交唯一终态。
    fn try_commit(&self, terminal: TaskTerminal) -> Result<(), TaskTerminal> {
        debug_assert_ne!(terminal, TaskTerminal::Running);
        self.value
            .compare_exchange(
                TaskTerminal::Running as u8,
                terminal as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map(|_| ())
            .map_err(TaskTerminal::from_u8)
    }
}

/// 取消请求对目标任务的最终判定。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CancelTaskOutcome {
    /// 当前取消请求成功抢占终态。
    Cancelled,
    /// 目标已经完成或失败，不能再改写终态。
    Completed,
    /// 目标已经被其他取消请求中断。
    AlreadyCancelled,
    /// 当前连接不知道该目标请求。
    NotFound,
}

/// 已记录终态的请求归属，防止跨会话查询或越权取消。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RecentTaskTerminal {
    session_id: SessionId,
    terminal: TaskTerminal,
}

const MAX_RECENT_TASK_TERMINALS: usize = 1_024;

/// `RemoteOps` 现场 Agent（Windows / Linux）。
#[derive(Debug, Parser)]
#[command(
    version,
    about,
    after_help = "--gen-key 生成 GUID；--key GUID / --key-file PATH 启动测试模式"
)]
struct Args {
    /// Agent JSON 配置文件；默认读取用户本地 `RemoteOps` 目录。
    #[arg(long, env = "REMOTEOPS_AGENT_CONFIG")]
    config: Option<PathBuf>,
    /// Relay TLS 地址。
    #[arg(long, env = "REMOTEOPS_RELAY")]
    relay: Option<String>,
    /// Relay 证书中的 DNS 名称或 IP。
    #[arg(long, env = "REMOTEOPS_SERVER_NAME")]
    server_name: Option<String>,
    /// Relay 自签名 PEM 证书；不指定时使用操作系统可信根证书。
    #[arg(long, env = "REMOTEOPS_CA_CERT")]
    ca_cert: Option<PathBuf>,
    /// 已由本地用户确认的 Relay 叶证书 SHA-256 指纹。
    #[arg(long, env = "REMOTEOPS_TLS_FINGERPRINT")]
    tls_fingerprint: Option<String>,
    /// 断线后的重试间隔。
    #[arg(long, env = "REMOTEOPS_RETRY_SECONDS")]
    retry_seconds: Option<u64>,
    /// 文件上传、下载和 SSH 凭据允许访问的根目录。
    #[arg(long, env = "REMOTEOPS_TRANSFER_ROOT")]
    transfer_root: Option<PathBuf>,
    /// 测试时固定 Agent GUID；默认每次进程启动随机生成。
    #[arg(long)]
    instance_id: Option<AgentInstanceId>,
    /// Agent 身份和恢复令牌状态文件。
    #[arg(long, env = "REMOTEOPS_AGENT_STATE_FILE")]
    state_file: Option<PathBuf>,
    /// 仅本次 Agent 进程授权 `FullAccess` 的 Owner；可重复指定。
    #[arg(
        long = "session-full-access-owner",
        env = "REMOTEOPS_SESSION_FULL_ACCESS_OWNERS",
        value_delimiter = ';'
    )]
    session_full_access_owners: Vec<ControllerOwnerId>,
}

impl Args {
    fn into_config(self) -> anyhow::Result<AgentConfig> {
        let mut config = AgentConfig::load_file(self.config.as_deref())?;
        if let Some(relay) = self.relay {
            config.relay = relay;
        }
        if let Some(server_name) = self.server_name {
            config.server_name = server_name;
        }
        if let Some(ca_cert) = self.ca_cert {
            config.ca_cert = Some(ca_cert);
        }
        if let Some(tls_fingerprint) = self.tls_fingerprint {
            config.tls_fingerprint = Some(tls_fingerprint);
        }
        if let Some(retry_seconds) = self.retry_seconds {
            config.retry_seconds = retry_seconds;
        }
        if let Some(transfer_root) = self.transfer_root {
            config.transfer_root = transfer_root;
        }
        if let Some(state_file) = self.state_file {
            config.state_file = state_file;
        }
        config
            .session_full_access_owners
            .extend(self.session_full_access_owners);
        config.instance_id = self.instance_id;
        config.normalize_and_validate()
    }
}

/// 初始化 Agent 日志；重复调用不会导致进程崩溃。
pub fn initialize_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("remoteops_agent=info")),
        )
        .with_target(false)
        .compact()
        .try_init();
}

/// Wait for Ctrl+C or the Unix service stop signal.
///
/// # Errors
/// Returns an error if signal registration fails.
pub async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        tokio::select! { result = tokio::signal::ctrl_c() => result, _ = term.recv() => Ok(()) }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

/// 运行传统命令行 Agent。
///
/// # Errors
///
/// 当 Agent 初始化、信号处理或后台任务失败时返回错误。
pub async fn run_cli() -> anyhow::Result<()> {
    let (args, test_key) = split_test_key_args(std::env::args_os().collect())?;
    let args = Args::parse_from(args);
    let test_key_fingerprint = match test_key {
        TestKeyAction::Generate => {
            println!("{}", generate_test_key());
            return Ok(());
        }
        TestKeyAction::Use(fingerprint) => Some(fingerprint),
        TestKeyAction::Normal => None,
    };
    initialize_tracing();
    let config = args.into_config()?;
    let (event_sender, event_receiver) = std_mpsc::channel();
    let printer = std::thread::spawn(move || {
        while let Ok(event) = event_receiver.recv() {
            print_agent_event(&event);
        }
    });
    let (shutdown_sender, shutdown_receiver) = watch::channel(false);
    let permission_control = AgentPermissionControl::from_config(&config);
    let visual_enabled = cfg!(windows)
        && env::var("REMOTEOPS_VISUAL_PROVIDER_ENABLED")
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    let mut options =
        AgentRuntimeOptions::interactive(ProductProfile::default()).with_ssh_trust_cli();
    options.test_key_fingerprint = test_key_fingerprint;
    options.run_mode = AgentRunMode::Console;
    options.visual_enabled = visual_enabled;
    let mut task = tokio::spawn(run_agent_with_options(
        config,
        Some(event_sender),
        shutdown_receiver,
        permission_control,
        options,
    ));
    let result = tokio::select! {
        result = &mut task => result.context("Agent 运行任务异常结束")?,
        signal = shutdown_signal() => {
            signal.context("无法监听 Ctrl+C")?;
            let _ = shutdown_sender.send(true);
            if let Ok(result) = tokio::time::timeout(Duration::from_secs(5), &mut task).await {
                result.context("Agent 停止任务异常结束")?
            } else {
                task.abort();
                let _ = task.await;
                Ok(())
            }
        }
    };
    drop(shutdown_sender);
    let _ = printer.join();
    result
}

/// 运行可由 CLI 或 GUI 观察和停止的 Agent 生命周期。
///
/// # Errors
///
/// 当本地状态、证书、设备或 Relay 生命周期无法继续时返回错误。
#[allow(clippy::too_many_lines)]
pub async fn run_agent(
    config: AgentConfig,
    event_sender: Option<AgentEventSender>,
    shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let permission_control = AgentPermissionControl::from_config(&config);
    Box::pin(run_agent_with_permission_control(
        config,
        event_sender,
        shutdown,
        permission_control,
    ))
    .await
}

/// 使用表现层提供的动态本地权限控制器运行 Agent。
///
/// # Errors
///
/// 当本地状态、证书、设备或 Relay 生命周期无法继续时返回错误。
#[allow(clippy::too_many_lines)]
pub async fn run_agent_with_permission_control(
    config: AgentConfig,
    event_sender: Option<AgentEventSender>,
    shutdown: watch::Receiver<bool>,
    permission_control: AgentPermissionControl,
) -> anyhow::Result<()> {
    let visual_enabled = cfg!(windows)
        && env::var("REMOTEOPS_VISUAL_PROVIDER_ENABLED")
            .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    let mut options = AgentRuntimeOptions::interactive(ProductProfile::default());
    options.run_mode = AgentRunMode::Console;
    options.visual_enabled = visual_enabled;
    run_agent_with_options(config, event_sender, shutdown, permission_control, options).await
}

/// Run the existing runtime with transport-scoped task events for GUI consumers.
/// # Errors
/// Returns the same connection, device, and state errors as the default runtime.
pub async fn run_agent_with_scoped_events(
    config: AgentConfig,
    event_sender: Option<AgentEventSender>,
    shutdown: watch::Receiver<bool>,
    permission_control: AgentPermissionControl,
    visual_provider: Arc<dyn VisualProvider>,
    visual_enabled: bool,
) -> anyhow::Result<()> {
    permission_control
        .scoped_events
        .store(true, Ordering::SeqCst);
    Box::pin(run_agent_with_visual_provider(
        config,
        event_sender,
        shutdown,
        permission_control,
        visual_provider,
        visual_enabled,
    ))
    .await
}

/// 使用产品约束和传输代次事件运行 GUI Agent。
/// # Errors
/// 返回产品、设备、状态和 Relay 生命周期错误。
pub async fn run_agent_with_scoped_options(
    config: AgentConfig,
    event_sender: Option<AgentEventSender>,
    shutdown: watch::Receiver<bool>,
    permission_control: AgentPermissionControl,
    options: AgentRuntimeOptions,
) -> anyhow::Result<()> {
    permission_control
        .scoped_events
        .store(true, Ordering::SeqCst);
    run_agent_with_options(config, event_sender, shutdown, permission_control, options).await
}

/// 使用表现层显式提供的视觉 Provider 运行 Agent。
/// GUI 宿主通过此入口启用本机视觉能力，无需依赖进程环境变量。
///
/// # Errors
///
/// 当本地状态、证书、设备或 Relay 生命周期无法继续时返回错误。
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn run_agent_with_visual_provider(
    config: AgentConfig,
    event_sender: Option<AgentEventSender>,
    shutdown: watch::Receiver<bool>,
    permission_control: AgentPermissionControl,
    visual_provider: Arc<dyn VisualProvider>,
    visual_enabled: bool,
) -> anyhow::Result<()> {
    let mut options = AgentRuntimeOptions::interactive(ProductProfile::default());
    options.visual_enabled = visual_enabled;
    options.visual_provider_factory = Some(Arc::new(move || visual_provider.clone()));
    run_agent_with_options(config, event_sender, shutdown, permission_control, options).await
}

/// 使用可信宿主产品约束运行 Agent，图形工厂仅在能力边界允许时调用。
/// # Errors
/// 产品上下文、登记凭据、状态锁或 Relay 生命周期失败时返回错误。
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn run_agent_with_options(
    config: AgentConfig,
    event_sender: Option<AgentEventSender>,
    shutdown: watch::Receiver<bool>,
    permission_control: AgentPermissionControl,
    options: AgentRuntimeOptions,
) -> anyhow::Result<()> {
    run_agent_with_event_sink(
        config,
        event_sender.map(AgentEventSink::Legacy),
        shutdown,
        permission_control,
        options,
    )
    .await
}

/// 使用有界、按连接代次隔离的本地观察订阅运行 Agent。
///
/// # Errors
/// 当配置、设备或 Relay 生命周期失败时返回错误；宿主取消时应先关闭观察订阅。
pub async fn run_agent_with_bounded_scoped_options(
    config: AgentConfig,
    event_sender: BoundedAgentEventSender,
    shutdown: watch::Receiver<bool>,
    permission_control: AgentPermissionControl,
    options: AgentRuntimeOptions,
) -> anyhow::Result<()> {
    permission_control
        .scoped_events
        .store(true, Ordering::SeqCst);
    event_sender.attach_shutdown(shutdown.clone());
    run_agent_with_event_sink(
        config,
        Some(AgentEventSink::Bounded(event_sender)),
        shutdown,
        permission_control,
        options,
    )
    .await
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_agent_with_event_sink(
    config: AgentConfig,
    event_sender: Option<AgentEventSink>,
    mut shutdown: watch::Receiver<bool>,
    permission_control: AgentPermissionControl,
    options: AgentRuntimeOptions,
) -> anyhow::Result<()> {
    let mut config = config.resolve_product(&options.product, None)?;
    let startup_started = Instant::now();
    if options.capability_policy.read_only() {
        config.default_full_control = false;
        permission_control.set_permission_mode(PermissionMode::ReadOnly);
        permission_control
            .default_full
            .store(false, Ordering::SeqCst);
    }
    let _state_file_lock = lock_agent_state(&config.state_file)?;
    let managed_enrollment = load_managed_enrollment(&config, options.pairing_mode)?;
    let client_config = if let Some(certificate_path) = config.ca_cert.as_deref() {
        load_client_config(certificate_path)
            .with_context(|| format!("无法加载 Relay 证书 {}", certificate_path.display()))?
    } else if let Some(fingerprint) = config.tls_fingerprint.as_deref() {
        remoteops_protocol::pinned_client_config(fingerprint)
            .context("无法使用固定指纹验证 Relay 证书")?
    } else {
        load_native_client_config().context("无法加载操作系统可信根证书")?
    };
    let state =
        load_agent_state_for_mode(&config.state_file, config.instance_id, options.pairing_mode)?;
    let agent_instance_id = state.agent_instance_id;
    // 启动标识只属于这次运行，网络重连复用，下一次运行重新生成。
    let boot_id = AgentBootId::new();
    let device = Arc::new(
        SystemDevice::with_transfer_root(&config.transfer_root)
            .with_context(|| {
                format!(
                    "无法初始化 Agent 文件交换目录 {}",
                    config.transfer_root.display()
                )
            })?
            .with_bundled_tools(options.bundled_tools.clone()),
    );
    // 同一运行只使用 Device 创建并规范化后的根，后续展示不能重新按 CWD 推导。
    config.transfer_root = device.transfer_root().to_path_buf();
    startup_timing(
        event_sender.as_ref(),
        "identity_tls_configuration",
        startup_started,
    );
    let environment_started = Instant::now();
    let environment =
        detect_environment_profile_inner(device.as_ref(), false, options.capability_policy).await;
    startup_timing(
        event_sender.as_ref(),
        "environment_availability",
        environment_started,
    );
    let (mut boundary, visual_provider, capabilities) =
        runtime::prepare_deferred(&options, &environment, runtime::native_facts()).await?;
    let cache = config
        .state_file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("resource-cache");
    if options.capability_policy.allows("resource_tools") {
        boundary.resources = Some(Arc::new(
            remoteops_resources::ResourceManager::new_centralized(cache)?,
        ));
    }
    if let Some(provider) = &boundary.host_business {
        host_business::validate_description(&provider.describe())?;
    }
    if let Some(diagnostic) = boundary.visual_diagnostic() {
        let redacted = redact_diagnostic(&diagnostic);
        let message = if boundary.is_english() {
            format!("Visual probe: {redacted}")
        } else {
            format!("图形探测：{redacted}")
        };
        emit_agent_event(
            event_sender.as_ref(),
            AgentEvent::OperationLog(AgentOperationLog {
                repetition: None,
                request_id: None,
                occurred_at: Utc::now(),
                level: AgentLogLevel::Info,
                message,
            }),
        );
    }
    if cfg!(feature = "controller-approved-default") {
        boundary.session_approval_offer = Some(permission_control.default_full.clone());
    }
    let boundary = Arc::new(boundary);
    let environment = Arc::new(RwLock::new(environment));
    let enriched = environment.clone();
    let probe_device = device.clone();
    let probe_policy = options.capability_policy;
    let enrichment =
        tokio::task::spawn_blocking(move || {
            let profile = tokio::runtime::Handle::current().block_on(
                detect_environment_profile_inner(probe_device.as_ref(), true, probe_policy),
            );
            *enriched
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = profile;
        });
    let visual_boundary = boundary.clone();
    let background_visual = visual_provider.clone();
    let visual_preparation = tokio::spawn(async move {
        visual_boundary
            .refresh_visual(background_visual.as_ref())
            .await;
    });
    let host_identity = remoteops_host_identity::collect();
    let hostname = host_identity.hostname;
    let mac_address = host_identity.mac_address;
    let operating_system = format!("{} {}", std::env::consts::OS, std::env::consts::ARCH);
    let resume_token = Arc::new(Mutex::new(state.resume_token));
    let credential_encryption = Arc::new(CredentialEncryptionKeyPair::generate());
    let sequence = Arc::new(AtomicU64::new(1));
    let shell_sessions = Arc::new(Mutex::new(BTreeMap::<ShellId, ShellRuntime>::new()));
    let serial_sessions = Arc::new(Mutex::new(BTreeMap::<SerialSessionId, SerialRuntime>::new()));
    let local_permission_policy = Arc::new(
        LocalPermissionPolicy::from_config(&config, permission_control.clone())
            .with_ui_language(options.ui_language.clone()),
    );

    emit_agent_event(
        event_sender.as_ref(),
        AgentEvent::Started {
            agent_instance_id,
            relay: config.relay.clone(),
            transfer_root: PathBuf::from(remoteops_device::path_for_child_process(
                device.transfer_root(),
            )),
            capabilities: capabilities.clone(),
        },
    );

    let base_retry_seconds = config.retry_seconds.max(1);
    let mut consecutive_failures: u32 = 0;

    loop {
        if *shutdown.borrow() {
            break;
        }
        emit_agent_event(event_sender.as_ref(), AgentEvent::Connecting);
        let tls_started = Instant::now();
        let connect = tokio::select! {
            result = timeout(AGENT_HANDSHAKE_TIMEOUT, connect_tls(&config.relay, &config.server_name, client_config.clone())) => {
                match result {
                    Ok(inner) => inner.map_err(anyhow::Error::from),
                    Err(_) => Err(anyhow!(if boundary.is_english() {
                        "Timed out connecting to Relay"
                    } else {
                        "连接 Relay 超时"
                    })),
                }
            },
            () = wait_for_shutdown(&mut shutdown) => break,
        };
        let stream = match connect {
            Ok(stream) => stream,
            Err(error) => {
                let retry_seconds = reconnect_backoff_seconds(
                    base_retry_seconds,
                    consecutive_failures,
                    agent_instance_id,
                );
                consecutive_failures = consecutive_failures.saturating_add(1);
                let redacted_error = redact_diagnostic(&error.to_string());
                warn!(error = %redacted_error, retry_seconds, "连接 Relay 失败，将自动重试");
                let message = if boundary.is_english() {
                    format!("Unable to connect to Relay: {redacted_error}")
                } else {
                    format!("无法连接 Relay：{redacted_error}")
                };
                emit_agent_event(
                    event_sender.as_ref(),
                    AgentEvent::Reconnecting {
                        message,
                        retry_seconds,
                    },
                );
                tokio::select! {
                    () = sleep(Duration::from_secs(retry_seconds)) => {}
                    () = wait_for_shutdown(&mut shutdown) => break,
                }
                continue;
            }
        };
        let mut ready_at = None;
        let current_resume_token = resume_token.lock().await.clone();
        startup_timing(event_sender.as_ref(), "tls_connection", tls_started);
        startup_timing(
            event_sender.as_ref(),
            "initialization_to_transport",
            startup_started,
        );
        let connection_shutdown = shutdown.clone();
        let environment_snapshot = environment
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match Box::pin(run_connection(
            stream,
            agent_instance_id,
            boot_id,
            boundary.clone(),
            options.pairing_mode,
            options.test_key_fingerprint.clone(),
            managed_enrollment.clone(),
            current_resume_token,
            resume_token.clone(),
            config.state_file.clone(),
            hostname.clone(),
            mac_address.clone(),
            operating_system.clone(),
            capabilities.clone(),
            environment_snapshot,
            #[cfg(all(windows, feature = "desktop-pilot"))]
            (options.run_mode == remoteops_domain::AgentRunMode::Interactive
                && options.visual_enabled
                && options.capability_policy.visual_allowed()
                && options.product.endpoint.is_fixed()
                && options.product.endpoint.endpoint()
                    == (config.relay.as_str(), config.server_name.as_str()))
                .then(|| desktop::Endpoint {
                    address: config.relay.clone(),
                    name: config.server_name.clone(),
                    tls: client_config.clone(),
                }),
            visual_provider.clone(),
            device.clone(),
            sequence.clone(),
            shell_sessions.clone(),
            serial_sessions.clone(),
            local_permission_policy.clone(),
            credential_encryption.clone(),
            permission_control.subscribe(),
            event_sender.as_ref(),
            &mut ready_at,
            connection_shutdown,
        ))
        .await
        {
            Ok(()) => break,
            Err(error) => {
                consecutive_failures = effective_failure_count_for_retry(
                    consecutive_failures,
                    ready_at,
                    Instant::now(),
                );
                let retry_seconds = reconnect_backoff_seconds(
                    base_retry_seconds,
                    consecutive_failures,
                    agent_instance_id,
                );
                consecutive_failures = consecutive_failures.saturating_add(1);
                let redacted_error = redact_diagnostic(&error.to_string());
                error!(error = %redacted_error, retry_seconds, "Relay 连接中断");
                let message = if boundary.is_english() {
                    format!("Relay connection interrupted: {redacted_error}")
                } else {
                    format!("Relay 连接已中断：{redacted_error}")
                };
                emit_agent_event(
                    event_sender.as_ref(),
                    AgentEvent::Reconnecting {
                        message,
                        retry_seconds,
                    },
                );
                tokio::select! {
                    () = sleep(Duration::from_secs(retry_seconds)) => {}
                    () = wait_for_shutdown(&mut shutdown) => break,
                }
            }
        }
    }
    close_agent_resources(&shell_sessions, &serial_sessions).await;
    visual_preparation.abort();
    enrichment.abort();
    emit_agent_event(event_sender.as_ref(), AgentEvent::Stopped);
    Ok(())
}

/// 仅当应用层注册确认后持续稳定在线达到阈值时，才重置连续失败计数。
fn effective_failure_count_for_retry(
    consecutive_failures: u32,
    ready_at: Option<Instant>,
    now: Instant,
) -> u32 {
    if ready_at
        .is_some_and(|at| now.saturating_duration_since(at) >= AGENT_STABLE_SESSION_THRESHOLD)
    {
        0
    } else {
        consecutive_failures
    }
}

/// 结合 Relay 下发的心跳间隔动态放宽帧读取空闲超时下界。
fn agent_frame_idle_timeout(heartbeat_interval_seconds: u64) -> Duration {
    Duration::from_secs(
        heartbeat_interval_seconds
            .saturating_mul(3)
            .max(AGENT_FRAME_IDLE_TIMEOUT.as_secs()),
    )
}

/// 校验 Relay 返回的登记模式、受管目标与控制码组合，拒绝静默降级。
fn validate_welcome_pairing_mode(
    pairing_mode: remoteops_protocol::PairingMode,
    expected_target: Option<&str>,
    welcome: &remoteops_protocol::AgentWelcome,
) -> anyhow::Result<()> {
    if welcome.pairing_mode != pairing_mode
        || (pairing_mode == remoteops_protocol::PairingMode::LongPerBoot
            && !welcome
                .pairing_code
                .as_ref()
                .is_some_and(remoteops_domain::AccessCode::is_long))
        || (pairing_mode.uses_managed_enrollment()
            && welcome.managed_target_id.as_deref() != expected_target)
        || (pairing_mode == remoteops_protocol::PairingMode::ManagedOnDemand
            && welcome.pairing_code.is_some())
    {
        bail!("Relay 返回的登记模式或受管目标不匹配，拒绝降级");
    }
    Ok(())
}

/// 计算断线重连的指数退避秒数（含确定性抖动，避免大规模终端同时雪崩重连）。
fn reconnect_backoff_seconds(
    base_seconds: u64,
    consecutive_failures: u32,
    agent_instance_id: AgentInstanceId,
) -> u64 {
    let base = base_seconds.max(1);
    let max_delay = base.max(60);
    let shift = consecutive_failures.min(6);
    let exp = base.saturating_mul(1_u64 << shift).min(max_delay);
    if consecutive_failures == 0 {
        return exp;
    }
    let seed = u64::from(agent_instance_id.as_uuid().as_bytes()[0])
        .wrapping_add(u64::from(consecutive_failures));
    let jitter = seed % ((exp / 4).max(1) + 1);
    exp.saturating_add(jitter).min(max_delay)
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_connection<S>(
    mut stream: S,
    agent_instance_id: AgentInstanceId,
    boot_id: AgentBootId,
    boundary: Arc<runtime::RuntimeBoundary>,
    pairing_mode: remoteops_protocol::PairingMode,
    test_key_fingerprint: Option<String>,
    managed_enrollment: Option<remoteops_protocol::ManagedAgentEnrollment>,
    resume_token: Option<String>,
    resume_token_state: Arc<Mutex<Option<String>>>,
    state_file: PathBuf,
    hostname: String,
    mac_address: Option<String>,
    operating_system: String,
    capabilities: CapabilitySet,
    environment: EnvironmentProfile,
    #[cfg(all(windows, feature = "desktop-pilot"))] desktop_endpoint: Option<desktop::Endpoint>,
    visual_provider: Arc<dyn VisualProvider>,
    device: Arc<SystemDevice>,
    sequence: Arc<AtomicU64>,
    shell_sessions: Arc<Mutex<BTreeMap<ShellId, ShellRuntime>>>,
    serial_sessions: Arc<Mutex<BTreeMap<SerialSessionId, SerialRuntime>>>,
    local_permission_policy: Arc<LocalPermissionPolicy>,
    credential_encryption: Arc<CredentialEncryptionKeyPair>,
    mut permission_mode_updates: watch::Receiver<PermissionMode>,
    event_sender: Option<&AgentEventSink>,
    ready_at: &mut Option<Instant>,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let expected_target = managed_enrollment
        .as_ref()
        .map(|enrollment| enrollment.target_id.clone());
    #[cfg(all(windows, feature = "desktop-pilot"))]
    let environment = {
        let mut profile = environment;
        if desktop_endpoint.is_some() {
            profile.tools.push(remoteops_domain::ToolProfile {
                name: "remoteops-desktop-v1".into(),
                available: true,
                version: Some("1".into()),
            });
            #[cfg(feature = "paired-human-desktop")]
            if desktop::crossdesk_available() {
                profile.tools.push(remoteops_domain::ToolProfile {
                    name: "remoteops-crossdesk-v1".into(),
                    available: true,
                    version: Some("1".into()),
                });
            }
        }
        profile
    };
    let tcp_enabled = capabilities.contains(Capability::TcpForward);
    let test_pairing = test_key_fingerprint.is_some();
    let protocol_version = if pairing_mode == remoteops_protocol::PairingMode::LongPerBoot
        || boundary.host_business.is_some()
    {
        22
    } else if test_pairing {
        remoteops_protocol::TEST_PAIRING_AGENT_PROTOCOL_VERSION
    } else {
        PROTOCOL_VERSION
    };
    let hello = WireMessage::Hello(ClientHello::Agent(AgentHello {
        test_key_fingerprint,
        protocol_version,
        agent_instance_id,
        boot_id,
        target_context: Some(runtime_target_context(&boundary, device.as_ref())),
        pairing_mode,
        managed_enrollment,
        resume_token,
        hostname,
        operating_system,
        capabilities,
        environment,
        credential_encryption_public_key: credential_encryption.public_key_base64().to_owned(),
        credential_encryption_key_id: credential_encryption.key_id().to_owned(),
        mac_address,
        supports_mixed_pairing_code: true,
        supports_agent_shutdown: true,
    }));
    let registration_started = Instant::now();
    write_frame(&mut stream, &hello).await?;
    let response = timeout(
        AGENT_HANDSHAKE_TIMEOUT,
        read_frame::<WireMessage, _>(&mut stream),
    )
    .await
    .context("等待 Relay 握手响应超时")?;
    let response = if test_pairing {
        response.context("Relay 未确认测试控制码，请核对 Relay 是否支持该功能")?
    } else {
        response?
    };
    let welcome = match response {
        WireMessage::AgentWelcome(welcome) => welcome,
        WireMessage::Error { code, message, .. } => {
            bail!("{code}: {}", redact_diagnostic(&message))
        }
        other => bail!(
            "Relay 返回了意外消息：{}",
            redact_diagnostic(&format!("{other:?}"))
        ),
    };
    if welcome.test_key_accepted != test_pairing || (test_pairing && welcome.pairing_code.is_none())
    {
        bail!("Relay 未确认测试控制码，请核对 Relay 是否支持该功能");
    }
    validate_welcome_pairing_mode(pairing_mode, expected_target.as_deref(), &welcome)?;
    commit_agent_registration(
        &mut stream,
        agent_instance_id,
        &welcome,
        &resume_token_state,
        &state_file,
    )
    .await?;
    *ready_at = Some(Instant::now());
    startup_timing(
        event_sender,
        "registration_code_ready",
        registration_started,
    );
    let context = boundary.snapshot();
    let latest_update = welcome
        .release_catalog
        .as_ref()
        .and_then(|catalog| {
            catalog.compare(
                &context.product_id,
                std::env::consts::OS,
                std::env::consts::ARCH,
                &context.version,
            )
        })
        .and_then(|(latest, status)| (status == "update_available").then(|| latest.to_owned()));
    if let Some(latest) = &latest_update {
        let message = if boundary.is_english() {
            format!(
                "Agent is running v{}, update available: v{latest}",
                context.version
            )
        } else {
            format!("Agent 当前 v{}，可更新至 v{latest}", context.version)
        };
        emit_agent_event(
            event_sender,
            AgentEvent::OperationLog(AgentOperationLog {
                repetition: None,
                request_id: None,
                occurred_at: Utc::now(),
                level: AgentLogLevel::Info,
                message,
            }),
        );
    }
    if let Some(code) = &welcome.pairing_code {
        emit_agent_event(
            event_sender,
            AgentEvent::Connected {
                latest_update,
                pairing_code: code.display_grouped(),
                lease_expires_at: welcome.lease_expires_at,
            },
        );
    } else {
        emit_agent_event(
            event_sender,
            AgentEvent::Registered {
                latest_update,
                managed_target_id: welcome.managed_target_id.clone(),
            },
        );
    }
    emit_agent_event(
        event_sender,
        AgentEvent::ControllerCountChanged {
            active_connections: 0,
        },
    );

    let epoch = local_permission_policy
        .permission_control
        .scoped_events
        .load(Ordering::SeqCst)
        .then(|| NEXT_EVENT_EPOCH.fetch_add(1, Ordering::Relaxed));
    if let Some(epoch) = epoch {
        emit_agent_event(event_sender, AgentEvent::ConnectionEpoch(epoch));
    }
    let (reader, mut writer) = tokio::io::split(stream);
    let (sender, mut receiver) = mpsc::unbounded_channel::<WireMessage>();
    let (tcp_sender, mut tcp_receiver) = mpsc::channel(32);
    let temporary_root = state_file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("tmp");
    std::fs::create_dir_all(&temporary_root)?;
    let tool_transport = tool_transport::AgentToolTransport::attach_in(
        boundary.resources.clone(),
        sender.clone(),
        Some(temporary_root),
    );
    let _ = sender.send(WireMessage::AgentPermissionModeChanged(
        AgentPermissionModeChanged {
            permission_mode: if boundary.policy.read_only() {
                PermissionMode::ReadOnly
            } else {
                *permission_mode_updates.borrow_and_update()
            },
        },
    ));
    let log_observer = Arc::new(std::sync::Mutex::new(
        operation_log::LogObserver::with_sink(event_sender.cloned())
            .with_epoch(epoch)
            .with_ui_language(boundary.ui_language()),
    ));
    let writer_logs = log_observer.clone();
    let mut writer_task = tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                Some(message) = receiver.recv() => message,
                Some(frame) = tcp_receiver.recv() => WireMessage::TcpForwardV2(frame),
                else => break,
            };
            if let Ok(mut logs) = writer_logs.lock() {
                logs.observe(&message);
            }
            match write_frame(&mut writer, &message).await {
                Ok(()) => {}
                Err(error) => {
                    error!(error = %error, "Agent 写通道发送协议帧失败");
                    break;
                }
            }
        }
    });
    let tasks = Arc::new(Mutex::new(BTreeMap::<RequestId, PendingTask>::new()));
    let recent_task_terminals =
        Arc::new(Mutex::new(BTreeMap::<RequestId, RecentTaskTerminal>::new()));
    let used_credential_envelopes = Arc::new(Mutex::new(BTreeSet::<RequestId>::new()));
    let file_uploads = Arc::new(Mutex::new(
        BTreeMap::<FileTransferId, FileUploadRuntime>::new(),
    ));
    let tcp_forwards =
        tcp_forward::Manager::new(sender.clone(), tcp_sender, agent_instance_id, tcp_enabled);
    #[cfg(all(windows, feature = "desktop-pilot"))]
    let mut desktop =
        desktop::Manager::new(desktop_endpoint, sender.clone(), event_sender.cloned());
    let mut tcp_cleanup = interval(Duration::from_secs(1));
    let mut controller_bindings = BTreeMap::<ControllerInstanceId, ControllerBinding>::new();
    let mut default_queries = BTreeMap::<RequestId, (SessionControlState, Instant)>::new();
    let execution_bindings = Arc::new(RwLock::new(controller_bindings.clone()));
    let permission = &local_permission_policy.permission_control;
    permission
        .disconnect_supported
        .store(welcome.allow_agent_ai_disconnect, Ordering::SeqCst);
    permission
        .human_disconnect_supported
        .store(welcome.allow_agent_human_disconnect, Ordering::SeqCst);
    let mut disconnect_requests = permission.disconnect_requests.subscribe();
    let mut requested_disconnect = None;
    let mut control_requests = local_permission_policy
        .permission_control
        .control_requests
        .subscribe();
    let policy = DefaultPolicy::default();
    let heartbeat_sender = sender.clone();
    let heartbeat_seconds = welcome.heartbeat_interval_seconds.max(1);
    let frame_idle_timeout = agent_frame_idle_timeout(welcome.heartbeat_interval_seconds);
    let heartbeat_task = tokio::spawn(async move {
        let mut heartbeat = interval(Duration::from_secs(heartbeat_seconds));
        loop {
            heartbeat.tick().await;
            if heartbeat_sender
                .send(WireMessage::Heartbeat {
                    sent_at: Utc::now(),
                    controller_modes: Vec::new(),
                })
                .is_err()
            {
                break;
            }
        }
    });

    let mut graceful_shutdown = false;
    // 本地事件只能暂停读取，不能丢弃已经消费了部分帧的 future。
    let mut incoming_future = Box::pin(read_agent_frame(reader, frame_idle_timeout));
    let connection_error = loop {
        tcp_forwards.prune(&local_permission_policy, &controller_bindings);
        let incoming = tokio::select! {
            _ = tcp_cleanup.tick() => { continue; },
            result = &mut incoming_future => Some(result),
            target = disconnect_requests.recv() => {
                if let Ok(target) = target
                    && (match target.kind { remoteops_protocol::ControllerKind::Ai => welcome.allow_agent_ai_disconnect, remoteops_protocol::ControllerKind::Human => welcome.allow_agent_human_disconnect })
                    && controller_bindings.values().any(|binding| binding.controller_kind == target.kind
                        && binding.session_id == target.session_id && binding.binding_token == target.token)
                {
                    requested_disconnect = Some(target.token.clone());
                    let _ = sender.send(WireMessage::ControllerBindingRevoked {
                        session_id: target.session_id,
                        binding_token: target.token,
                    });
                }
                continue;
            },
            request = control_requests.recv() => {
                if let Ok(mut request) = request {
                    if boundary.policy.read_only() && request.mode.is_some() { request.mode = Some(ControllerControlMode::ReadOnly); }
                    let _ = sender.send(WireMessage::ControlStateRequest(request));
                }
                continue;
            },
            _changed = async {
                if permission_mode_updates.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            } => {
                #[cfg(all(windows, feature = "desktop-pilot"))]
                desktop.stop(if boundary.is_english() {
                    "Local permission mode changed"
                } else {
                    "现场权限发生变化"
                });
                let permission_mode = *permission_mode_updates.borrow_and_update();
                let permission_mode = if boundary.policy.read_only() { PermissionMode::ReadOnly } else { permission_mode };
                let _ = sender.send(WireMessage::AgentPermissionModeChanged(
                    AgentPermissionModeChanged { permission_mode },
                ));
                emit_controller_bindings(
                    event_sender,
                    &controller_bindings,
                    &local_permission_policy,
                );
                continue;
            },
            _ = &mut writer_task => {
                break Some(anyhow!("Agent 写通道已关闭"));
            },
            () = wait_for_shutdown(&mut shutdown) => None,
        };
        let Some((reader, incoming)) = incoming else {
            break None;
        };
        incoming_future = Box::pin(read_agent_frame(reader, frame_idle_timeout));
        match incoming {
            Ok(
                message @ (WireMessage::ToolCatalog { .. } | WireMessage::ToolPackageChunk { .. }),
            ) => {
                tool_transport.handle(message).await;
            }
            #[cfg(all(windows, feature = "desktop-pilot"))]
            Ok(WireMessage::Desktop(event)) => {
                let binding = controller_bindings.values().find(|b| {
                    b.session_id == event.session
                        && b.controller_kind == remoteops_protocol::ControllerKind::Human
                });
                desktop.handle(event, binding, *permission_mode_updates.borrow());
            }
            Ok(WireMessage::ControllerBinding(mut binding)) => {
                #[cfg(all(windows, feature = "desktop-pilot"))]
                if let Some(old) = controller_bindings.get(&binding.controller_instance_id)
                    && (old.binding_token != binding.binding_token
                        || old.permission_mode != binding.permission_mode)
                {
                    desktop.revoke(&old.binding_token);
                }
                info!(
                    session_id = %binding.session_id,
                    controller_instance_id = %binding.controller_instance_id,
                    "Agent 已更新 Controller 绑定"
                );
                if let Some(old) = controller_bindings.get(&binding.controller_instance_id)
                    && same_control_binding(
                        old.control_state.as_ref(),
                        binding.control_state.as_ref(),
                    )
                    && old.control_state.as_ref().is_some_and(|old_state| {
                        binding
                            .control_state
                            .as_ref()
                            .is_none_or(|new_state| new_state.revision < old_state.revision)
                    })
                {
                    binding.control_state = old.control_state.clone();
                }
                let new_binding = controller_bindings
                    .get(&binding.controller_instance_id)
                    .is_none_or(|old| {
                        !same_control_binding(
                            old.control_state.as_ref(),
                            binding.control_state.as_ref(),
                        )
                    });
                if new_binding
                    && local_permission_policy
                        .permission_control
                        .requests_full_on_pair(&binding)
                    && !boundary.policy.read_only()
                    && binding.controller_kind == remoteops_protocol::ControllerKind::Ai
                    && let Some(state) = &binding.control_state
                    && !matches!(
                        state.mode,
                        ControllerControlMode::ReadOnly | ControllerControlMode::ExternalApproval
                    )
                {
                    let request_id = RequestId::new();
                    let _ = sender.send(WireMessage::ControlStateRequest(ControlStateRequest {
                        request_id,
                        session_id: state.session_id,
                        expected: Some(state.clone()),
                        mode: None,
                        source: None,
                    }));
                    default_queries
                        .retain(|_, (_, started)| started.elapsed() < Duration::from_secs(5));
                    default_queries.insert(request_id, (state.clone(), Instant::now()));
                } else if new_binding
                    && let Some(state) = binding
                        .control_state
                        .as_ref()
                        .filter(|state| state.initialization_pending)
                {
                    let _ = sender.send(WireMessage::ControlInitializationComplete {
                        state: state.clone(),
                    });
                }
                if let Some(state) = &binding.control_state {
                    observe_control_transition(
                        &controller_bindings,
                        state,
                        &local_permission_policy.permission_control,
                    );
                }
                controller_bindings.insert(binding.controller_instance_id, binding);
                publish_execution_bindings(&execution_bindings, &controller_bindings);
                update_active_owner(&local_permission_policy, &controller_bindings);
                emit_agent_event(
                    event_sender,
                    AgentEvent::ControllerCountChanged {
                        active_connections: active_controller_owner_count(&controller_bindings),
                    },
                );
                emit_controller_bindings(
                    event_sender,
                    &controller_bindings,
                    &local_permission_policy,
                );
            }
            Ok(WireMessage::ControlStateUpdated(state)) => {
                observe_control_transition(
                    &controller_bindings,
                    &state,
                    &local_permission_policy.permission_control,
                );
                apply_control_state(&mut controller_bindings, &state);
                publish_execution_bindings(&execution_bindings, &controller_bindings);
                emit_controller_bindings(
                    event_sender,
                    &controller_bindings,
                    &local_permission_policy,
                );
            }
            Ok(WireMessage::ControlStateResult(result)) => {
                let default_query = default_queries.contains_key(&result.request_id);
                let mut default_requested = false;
                if let Some(state) = &result.state {
                    observe_control_transition(
                        &controller_bindings,
                        state,
                        &local_permission_policy.permission_control,
                    );
                    apply_control_state(&mut controller_bindings, state);
                    publish_execution_bindings(&execution_bindings, &controller_bindings);
                }
                emit_controller_bindings(
                    event_sender,
                    &controller_bindings,
                    &local_permission_policy,
                );
                if let Some((queried, started)) = default_queries.remove(&result.request_id)
                    && started.elapsed() < Duration::from_secs(5)
                    && result.error.is_none()
                    && let Some(state) = &result.state
                    && same_control_binding(Some(&queried), Some(state))
                    && controller_bindings
                        .get(&state.controller_id)
                        .is_some_and(|binding| {
                            binding.control_state.as_ref() == Some(state)
                                && local_permission_policy
                                    .permission_control
                                    .requests_full_on_pair(binding)
                        })
                    && !boundary.policy.read_only()
                    && matches!(
                        state.mode,
                        ControllerControlMode::StepByStep | ControllerControlMode::Expired
                    )
                {
                    let request_id = RequestId::new();
                    default_requested = true;
                    let _ = sender.send(WireMessage::ControlStateRequest(ControlStateRequest {
                        request_id,
                        session_id: state.session_id,
                        expected: Some(state.clone()),
                        mode: Some(ControllerControlMode::FullAccess),
                        source: Some(ControlSource::LocalDefault),
                    }));
                    emit_agent_event(event_sender, AgentEvent::ControlStatePending(request_id));
                }
                if default_query
                    && !default_requested
                    && let Some(state) = result
                        .state
                        .as_ref()
                        .filter(|state| state.initialization_pending)
                {
                    let _ = sender.send(WireMessage::ControlInitializationComplete {
                        state: state.clone(),
                    });
                }
                emit_agent_event(event_sender, AgentEvent::ControlStateResult(result));
            }
            Ok(WireMessage::AgentLeaseRenewed(AgentLeaseRenewed { lease_expires_at })) => {
                emit_agent_event(event_sender, AgentEvent::LeaseRenewed { lease_expires_at });
            }
            Ok(WireMessage::ControllerBindingRevoked {
                session_id,
                binding_token,
            }) => {
                #[cfg(all(windows, feature = "desktop-pilot"))]
                desktop.revoke(&binding_token);
                if revoke_controller_binding(&mut controller_bindings, session_id, &binding_token) {
                    publish_execution_bindings(&execution_bindings, &controller_bindings);
                    let locally_requested = requested_disconnect.as_ref() == Some(&binding_token);
                    if locally_requested {
                        requested_disconnect = None;
                    }
                    // 无论 Human 还是 AI 绑定被撤销（即使同会话尚存其他绑定），
                    // 均立即中止由该绑定发起的在途任务，防止被撤销端任务继续执行。
                    let interrupt_message = match (locally_requested, boundary.is_english()) {
                        (true, true) => "Controller disconnected locally; operation interrupted",
                        (true, false) => "现场已断开该控制端，操作已中断",
                        (false, true) => "Controller binding revoked; operation interrupted",
                        (false, false) => "控制端绑定已撤销，操作已中断",
                    };
                    abort_pending_tasks_for_session(
                        &tasks,
                        Some(&log_observer),
                        session_id,
                        Some(&binding_token),
                        interrupt_message,
                    )
                    .await;
                    close_owned_resources(
                        &shell_sessions,
                        &serial_sessions,
                        session_id,
                        Some(&binding_token),
                    )
                    .await;
                    if !controller_bindings
                        .values()
                        .any(|binding| binding.session_id == session_id)
                    {
                        abort_pending_tasks_for_session(
                            &tasks,
                            Some(&log_observer),
                            session_id,
                            None,
                            if boundary.is_english() {
                                "Controller session revoked; operation interrupted"
                            } else {
                                "Controller 会话已撤销，操作已中断"
                            },
                        )
                        .await;
                        close_file_uploads_for_session(&file_uploads, session_id).await;
                        let _ = visual_provider.stop(session_id).await;
                        if let Some(resources) = &boundary.resources
                            && let Err(error) =
                                resources.stop_session(&session_id.to_string()).await
                        {
                            record_resource_cleanup_error(
                                event_sender,
                                &error,
                                boundary.is_english(),
                            );
                        }
                        close_session_resources(&shell_sessions, &serial_sessions, session_id)
                            .await;
                    }
                    update_active_owner(&local_permission_policy, &controller_bindings);
                    emit_agent_event(
                        event_sender,
                        AgentEvent::ControllerCountChanged {
                            active_connections: active_controller_owner_count(&controller_bindings),
                        },
                    );
                    emit_controller_bindings(
                        event_sender,
                        &controller_bindings,
                        &local_permission_policy,
                    );
                }
            }
            Ok(WireMessage::AgentShutdownRequest(request)) => {
                if request.agent_instance_id != agent_instance_id
                    || request.connection_generation != welcome.connection_generation
                {
                    let _ = sender.send(WireMessage::AgentShutdownResult(
                        remoteops_protocol::AgentShutdownResult {
                            request_id: request.request_id,
                            agent_instance_id,
                            success: false,
                            message: "Agent 关闭请求身份或连接代次不匹配".to_owned(),
                        },
                    ));
                    continue;
                }
                abort_pending_tasks(
                    &tasks,
                    Some(&log_observer),
                    if boundary.is_english() {
                        "Operation interrupted during Agent shutdown"
                    } else {
                        "Agent 关闭时操作已中断"
                    },
                )
                .await;
                tcp_forwards.stop_all().await;
                stop_visual_sessions(
                    &visual_provider,
                    controller_bindings.values().map(|b| b.session_id).collect(),
                )
                .await;
                close_agent_resources(&shell_sessions, &serial_sessions).await;
                close_file_uploads(&file_uploads).await;
                let _ = sender.send(WireMessage::AgentShutdownResult(
                    remoteops_protocol::AgentShutdownResult {
                        request_id: request.request_id,
                        agent_instance_id,
                        success: true,
                        message: "Agent 已清理在途任务、Shell、串口和文件传输资源".to_owned(),
                    },
                ));
                graceful_shutdown = true;
                break None;
            }
            Ok(WireMessage::TcpForwardV2(frame)) => {
                tcp_forwards.handle(frame, &local_permission_policy, &controller_bindings);
            }
            Ok(WireMessage::TcpForwardAuthorized { authorized, rules }) => {
                let request = authorized.request.clone();
                let result = verify_authorized_request(
                    &policy,
                    &local_permission_policy,
                    &controller_bindings,
                    authorized.clone(),
                )
                .and_then(|_| boundary.check_for_dispatch(&request.operation))
                .and_then(|()| {
                    tcp_forwards
                        .register(authorized, rules)
                        .map_err(anyhow::Error::msg)
                });
                let error = result.err().map(|error| error.to_string());
                if error.is_none() {
                    if let Ok(mut observer) = log_observer.lock() {
                        observer.record_request(&request, None);
                    }
                    send_event(
                        &sender,
                        &sequence,
                        &request,
                        EventPayload::OperationRequested {
                            operation: request.operation.clone(),
                        },
                    );
                    send_event(
                        &sender,
                        &sequence,
                        &request,
                        EventPayload::OperationCompleted {
                            exit_code: Some(0),
                            summary: "已建立固定目标 TCP 转发授权，等待本地连接".into(),
                        },
                    );
                }
                let _=sender.send(WireMessage::RemoteResponse(RemoteResponse {
                    request_id:request.request_id,session_id:request.session_id,exit_code:error.is_none().then_some(0),
                    summary:error.clone().unwrap_or_else(||"Agent 已验证固定目标转发授权，等待本地连接".into()),
                    error_code:error.as_ref().map(|_|"tcp_forward_rejected".into()),payload_base64:None,sha256:None,
                    details:Some(serde_json::json!({"forward_id":request.request_id.to_string(),"extension_version":2})),
                }));
            }
            Ok(WireMessage::AuthorizedRemoteRequest(authorized)) => {
                let request_id = authorized.request.request_id;
                info!(
                    %request_id,
                    session_id = %authorized.request.session_id,
                    "Agent 已收到 Relay 授权请求"
                );
                let task_binding_token = authorized.authorization.binding_token.clone();
                let authorization_at_execution = authorized.clone();
                let request = match verify_authorized_request(
                    &policy,
                    &local_permission_policy,
                    &controller_bindings,
                    authorized,
                ) {
                    Ok(request) => request,
                    Err(error) => {
                        let _ = sender.send(WireMessage::Error {
                            code: "relay_authorization_invalid".to_owned(),
                            message: error.to_string(),
                            request_id: Some(request_id),
                        });
                        continue;
                    }
                };
                if let Err(error) = boundary.check_for_dispatch(&request.operation) {
                    let code = error
                        .downcast_ref::<runtime::RuntimeDenied>()
                        .map_or("product_policy_disabled", |denied| denied.code.as_str());
                    let _ = sender.send(WireMessage::Error {
                        code: code.to_owned(),
                        message: error.to_string(),
                        request_id: Some(request_id),
                    });
                    continue;
                }
                // 先释放异步资源锁，再进入同步观察器，避免让展示订阅持锁等待运行时。
                let shell = observed_request_shell(&request, &shell_sessions).await;
                if let Ok(mut observer) = log_observer.lock() {
                    observer.record_request(&request, shell);
                }
                if let RemoteOperation::CancelRequest {
                    request_id: target_request_id,
                } = &request.operation
                {
                    let (cancelled_upload, resource_call) = tasks
                        .lock()
                        .await
                        .get(target_request_id)
                        .filter(|task| task.session_id == request.session_id)
                        .map_or((None, false), |task| {
                            (task.file_transfer_id, task.resource_call)
                        });
                    let outcome = cancel_pending_task(
                        &tasks,
                        &recent_task_terminals,
                        request.session_id,
                        *target_request_id,
                    )
                    .await;
                    if outcome == CancelTaskOutcome::Cancelled
                        && let Some(transfer_id) = cancelled_upload
                        && let Some(runtime) = file_uploads.lock().await.remove(&transfer_id)
                    {
                        let _ = runtime.upload.abort().await;
                    }
                    prune_closed_shells(&shell_sessions).await;
                    if outcome == CancelTaskOutcome::Cancelled {
                        send_event(
                            &sender,
                            &sequence,
                            &request,
                            EventPayload::OperationCancelled,
                        );
                        let _ =
                            sender.send(WireMessage::RemoteResponse(cancelled_operation_response(
                                *target_request_id,
                                request.session_id,
                                resource_call,
                            )));
                    }
                    let _ = sender.send(WireMessage::RemoteResponse(RemoteResponse {
                        request_id: request.request_id,
                        session_id: request.session_id,
                        exit_code: Some(0),
                        summary: match (outcome, boundary.is_english()) {
                            (CancelTaskOutcome::Cancelled, true) => "Target request interrupted",
                            (CancelTaskOutcome::Cancelled, false) => "已中断目标请求",
                            (CancelTaskOutcome::Completed, true) => {
                                "Target request already completed"
                            }
                            (CancelTaskOutcome::Completed, false) => "目标请求已完成",
                            (CancelTaskOutcome::AlreadyCancelled, true) => {
                                "Target request already interrupted"
                            }
                            (CancelTaskOutcome::AlreadyCancelled, false) => "目标请求已中断",
                            (CancelTaskOutcome::NotFound, true) => "Target request not found",
                            (CancelTaskOutcome::NotFound, false) => "目标请求不存在",
                        }
                        .to_owned(),
                        error_code: None,
                        payload_base64: None,
                        sha256: None,
                        details: None,
                    }));
                    continue;
                }
                #[cfg(all(windows, feature = "desktop-pilot"))]
                if matches!(
                    request.operation,
                    RemoteOperation::EmergencyStop | RemoteOperation::CloseConnection
                ) {
                    desktop.stop(if boundary.is_english() {
                        "Emergency stop or disconnect received"
                    } else {
                        "收到急停或断开连接指令"
                    });
                }
                if matches!(request.operation, RemoteOperation::EmergencyStop) {
                    abort_pending_tasks(
                        &tasks,
                        Some(&log_observer),
                        if boundary.is_english() {
                            "Operation interrupted by emergency stop"
                        } else {
                            "紧急停止，操作已中断"
                        },
                    )
                    .await;
                    tcp_forwards.stop_all().await;
                    stop_visual_sessions(
                        &visual_provider,
                        controller_bindings
                            .values()
                            .map(|b| b.session_id)
                            .chain(std::iter::once(request.session_id))
                            .collect(),
                    )
                    .await;
                    close_agent_resources(&shell_sessions, &serial_sessions).await;
                    close_file_uploads(&file_uploads).await;
                    let cleanup_error = if let Some(resources) = &boundary.resources {
                        resources.stop_all().await.err()
                    } else {
                        None
                    };
                    if let Some(error) = &cleanup_error {
                        record_resource_cleanup_error(event_sender, error, boundary.is_english());
                    }
                    send_event(
                        &sender,
                        &sequence,
                        &request,
                        EventPayload::OperationCancelled,
                    );
                    let _ = sender.send(WireMessage::RemoteResponse(RemoteResponse {
                        request_id: request.request_id,
                        session_id: request.session_id,
                        exit_code: cleanup_error.is_none().then_some(0),
                        summary: cleanup_error.as_ref().map_or_else(
                            || {
                                if boundary.is_english() {
                                    "Emergency stop completed: aborted tasks and closed shells, serial ports, file uploads, TCP forwards, visual sessions, and resource tools"
                                } else {
                                    "已紧急停止全部任务并关闭 Shell、串口、文件上传、TCP 转发、图形会话和资源工具"
                                }
                                .to_owned()
                            },
                            |error| error.message.clone(),
                        ),
                        error_code: cleanup_error.as_ref().map(|error| error.code.clone()),
                        payload_base64: None,
                        sha256: None,
                        details: cleanup_error
                            .as_ref()
                            .map(|error| serde_json::json!({"code":error.code,"retry_safe":false})),
                    }));
                    continue;
                }
                {
                    let pending = tasks.lock().await;
                    let request_was_completed = recent_task_terminals
                        .lock()
                        .await
                        .contains_key(&request.request_id);
                    let session_tasks = pending
                        .values()
                        .filter(|task| task.session_id == request.session_id)
                        .count();
                    if ensure_task_capacity(
                        pending.len(),
                        session_tasks,
                        pending.contains_key(&request.request_id) || request_was_completed,
                    )
                    .is_err()
                    {
                        let _ = sender.send(WireMessage::RemoteResponse(RemoteResponse {
                            request_id: request.request_id,
                            session_id: request.session_id,
                            exit_code: None,
                            summary: "Agent 在途请求达到安全上限或 request_id 重复".to_owned(),
                            error_code: Some("agent_request_limit_reached".to_owned()),
                            payload_base64: None,
                            sha256: None,
                            details: None,
                        }));
                        continue;
                    }
                }
                let request_id = request.request_id;
                let request_session_id = request.session_id;
                let resource_call =
                    matches!(request.operation, RemoteOperation::CallResourceTool { .. });
                let device = device.clone();
                let sender_clone = sender.clone();
                let sequence_clone = sequence.clone();
                let tasks_clone = tasks.clone();
                let recent_task_terminals_clone = recent_task_terminals.clone();
                let credential_encryption = credential_encryption.clone();
                let file_transfer_id = match &request.operation {
                    RemoteOperation::CompleteUploadFile { transfer_id } => Some(*transfer_id),
                    _ => None,
                };
                let file_commit = matches!(
                    request.operation,
                    RemoteOperation::UploadFile { .. } | RemoteOperation::CompleteUploadFile { .. }
                )
                .then(FileCommitControl::default);
                let runtime_state = RequestRuntimeState {
                    protocol_version,
                    #[cfg(all(windows, feature = "desktop-pilot"))]
                    desktop_close: desktop.last_close(request.session_id),
                    #[cfg(not(all(windows, feature = "desktop-pilot")))]
                    desktop_close: None,
                    binding_token: task_binding_token.clone(),
                    log_observer: Some(log_observer.clone()),
                    file_commit: file_commit.clone().unwrap_or_default(),
                    shell_sessions: shell_sessions.clone(),
                    serial_sessions: serial_sessions.clone(),
                    file_uploads: file_uploads.clone(),
                    used_credential_envelopes: used_credential_envelopes.clone(),
                    visual_provider: visual_provider.clone(),
                    boundary: boundary.clone(),
                };
                let terminal = Arc::new(AtomicTaskTerminal::running());
                let interactive_shell = pending_interactive_shell(&request, &shell_sessions).await;
                let terminal_clone = terminal.clone();
                let (start_sender, start_receiver) = tokio::sync::oneshot::channel();
                let execution_bindings = execution_bindings.clone();
                let execution_policy = local_permission_policy.clone();
                let task = tokio::spawn(async move {
                    if start_receiver.await.is_err() {
                        return;
                    }
                    let validation = execution_bindings
                        .read()
                        .map_err(|_| anyhow!("控制状态锁不可用"))
                        .and_then(|snapshot| {
                            verify_authorized_request(
                                &DefaultPolicy::default(),
                                &execution_policy,
                                &snapshot,
                                authorization_at_execution,
                            )
                        });
                    if let Err(error) = validation {
                        let _ = sender_clone.send(WireMessage::Error {
                            code: "control_authorization_changed".into(),
                            message: error.to_string(),
                            request_id: Some(request_id),
                        });
                        tasks_clone.lock().await.remove(&request_id);
                        return;
                    }
                    let final_terminal = execute_request(
                        device.as_ref(),
                        &sender_clone,
                        &sequence_clone,
                        &runtime_state,
                        agent_instance_id,
                        credential_encryption.as_ref(),
                        request,
                        terminal_clone.as_ref(),
                    )
                    .await;
                    if final_terminal.is_reported() {
                        remember_task_terminal(
                            &recent_task_terminals_clone,
                            request_session_id,
                            request_id,
                            final_terminal,
                        )
                        .await;
                    }
                    tasks_clone.lock().await.remove(&request_id);
                });
                tasks.lock().await.insert(
                    request_id,
                    PendingTask {
                        binding_token: task_binding_token,
                        resource_call,
                        file_transfer_id,
                        file_commit,
                        session_id: request_session_id,
                        task,
                        terminal,
                        interactive_shell,
                    },
                );
                let _ = start_sender.send(());
            }
            Ok(WireMessage::Error { code, message, .. }) => {
                let redacted_message = redact_diagnostic(&message);
                if code == "connection_superseded" {
                    break Some(anyhow!("{code}: {redacted_message}"));
                }
                warn!(%code, message = %redacted_message, "Relay 返回错误");
            }
            Ok(WireMessage::RemoteRequest(request)) => {
                let _ = sender.send(WireMessage::Error {
                    code: "unauthorized_request".to_owned(),
                    message: if boundary.is_english() {
                        "Agent rejected request without Relay authorization"
                    } else {
                        "Agent 拒绝未携带 Relay 授权声明的请求"
                    }
                    .to_owned(),
                    request_id: Some(request.request_id),
                });
            }
            Ok(_) => {}
            Err(error) => {
                break Some(anyhow!(error));
            }
        }
    };
    #[cfg(all(windows, feature = "desktop-pilot"))]
    drop(desktop);
    tcp_forwards.stop_all().await;
    drop(tcp_forwards);
    tool_transport.close().await;
    heartbeat_task.abort();
    if graceful_shutdown {
        drop(sender);
        let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;
    } else {
        writer_task.abort();
    }
    abort_pending_tasks(
        &tasks,
        Some(&log_observer),
        if boundary.is_english() {
            "Connection lost; operation interrupted"
        } else {
            "连接已断开，操作已中断"
        },
    )
    .await;
    // 逻辑身份可以恢复，持久 Shell 和串口的事件通道只属于本次连接。
    // 先等待在途请求停止，再释放设备，避免重连后保留旧 sender 或重放写操作。
    close_agent_resources(&shell_sessions, &serial_sessions).await;
    close_file_uploads(&file_uploads).await;
    stop_visual_sessions(
        &visual_provider,
        controller_bindings.values().map(|b| b.session_id).collect(),
    )
    .await;
    if let Some(resources) = &boundary.resources
        && let Err(error) = resources.stop_all().await
    {
        record_resource_cleanup_error(event_sender, &error, boundary.is_english());
    }
    local_permission_policy.set_active_owner(None);
    emit_agent_event(
        event_sender,
        AgentEvent::ControllerCountChanged {
            active_connections: 0,
        },
    );
    match connection_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn read_agent_frame<R: AsyncRead + Unpin>(
    mut reader: R,
    idle_timeout: Duration,
) -> (R, Result<WireMessage, remoteops_protocol::FrameError>) {
    let message = match timeout(idle_timeout, read_frame(&mut reader)).await {
        Ok(message) => message,
        Err(_) => Err(remoteops_protocol::FrameError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "Agent 连接空闲超时",
        ))),
    };
    (reader, message)
}

// 在任何 await 之前发布已接收的撤销，避免等待清理时任务读取旧快照。
fn publish_execution_bindings(
    target: &RwLock<BTreeMap<ControllerInstanceId, ControllerBinding>>,
    current: &BTreeMap<ControllerInstanceId, ControllerBinding>,
) {
    if let Ok(mut snapshot) = target.write() {
        *snapshot = current.clone();
    }
}

fn observe_control_transition(
    bindings: &BTreeMap<ControllerInstanceId, ControllerBinding>,
    state: &SessionControlState,
    control: &AgentPermissionControl,
) {
    let Some(old) = bindings
        .values()
        .filter_map(|b| b.control_state.as_ref())
        .find(|old| same_control_binding(Some(old), Some(state)) && state.revision > old.revision)
    else {
        return;
    };
    if old.mode == ControllerControlMode::FullAccess
        && state.mode == ControllerControlMode::StepByStep
    {
        // 同一绑定显式降级为逐项确认（含 MCP 主动降级）时，按绑定维度抑制自动授权，
        // 避免网络闪断重连后静默拉回完全控制；其他通道或新配对仍按默认偏好处理。
        control.suppress_auto_full_control(state);
    } else if state.mode == ControllerControlMode::FullAccess {
        // 收到权威确认升级回完全控制时，清除该绑定对应的自动授权抑制，确保重连后保持完全控制。
        control.clear_auto_full_control_suppression(state);
    }
}

fn same_control_binding(
    left: Option<&SessionControlState>,
    right: Option<&SessionControlState>,
) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            left.session_id == right.session_id
                && left.controller_id == right.controller_id
                && left.agent_generation == right.agent_generation
                && left.controller_generation == right.controller_generation
        }
        _ => false,
    }
}

fn apply_control_state(
    bindings: &mut BTreeMap<ControllerInstanceId, ControllerBinding>,
    state: &SessionControlState,
) {
    if let Some(binding) = bindings.get_mut(&state.controller_id)
        && binding.session_id == state.session_id
        && binding.control_state.as_ref().is_some_and(|old| {
            old.agent_generation == state.agent_generation
                && old.controller_generation == state.controller_generation
                && old.revision <= state.revision
        })
    {
        binding.control_state = Some(state.clone());
    }
}

fn verify_control_proof(
    local_permission_policy: &LocalPermissionPolicy,
    binding: &ControllerBinding,
    request: &RemoteRequest,
) -> anyhow::Result<()> {
    let english = local_permission_policy.english();
    let proof = request.control_proof.as_ref().ok_or_else(|| {
        anyhow!(if english {
            "Modifying request is missing control authorization proof"
        } else {
            "修改请求缺少控制授权依据"
        })
    })?;
    let current = binding.control_state.as_ref().ok_or_else(|| {
        anyhow!(if english {
            "Control state is not synchronized yet"
        } else {
            "控制状态尚未同步"
        })
    })?;
    if current.initialization_pending {
        bail!(if english {
            "Local permission mode is still initializing"
        } else {
            "现场权限仍在初始化"
        });
    }
    if local_permission_policy
        .permission_control
        .is_locally_revoked(current)
    {
        bail!(if english {
            "Local authorization has been revoked; wait for synchronization and confirm again"
        } else {
            "现场已撤销当前授权，请等待同步后重新确认"
        });
    }
    let mut expected = proof.state.clone();
    expected.expires_at = current.expires_at;
    if &expected != current {
        bail!(if english {
            "Control authorization has changed; please confirm the operation again"
        } else {
            "控制授权已变更，请重新确认操作"
        });
    }
    if proof.basis == ControlBasis::FullAccess
        && (current.mode != ControllerControlMode::FullAccess
            || current
                .expires_at
                .is_some_and(|expiry| expiry <= Utc::now()))
    {
        bail!(if english {
            "Full control authorization has been revoked or expired"
        } else {
            "完全控制授权已撤销或到期"
        });
    }
    if current.mode == ControllerControlMode::ReadOnly {
        bail!(if english {
            "Read-only mode forbids modifying operations"
        } else {
            "只读模式禁止修改操作"
        });
    }
    if current.mode == ControllerControlMode::ExternalApproval
        && proof.basis != ControlBasis::ExternalApproval
    {
        bail!(if english {
            "Independent external approval is required"
        } else {
            "必须使用独立外部审批"
        });
    }
    if proof.basis == ControlBasis::ExternalApproval
        && (request.approval_id.is_none()
            || binding.permission_mode == PermissionMode::ControllerApproved)
    {
        bail!(if english {
            "External approval requires a valid approval ID and cannot use ControllerApproved mode"
        } else {
            "外部审批模式必须携带有效审批标识，且不得使用免审批通道"
        });
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn verify_authorized_request(
    policy: &DefaultPolicy,
    local_permission_policy: &LocalPermissionPolicy,
    bindings: &BTreeMap<ControllerInstanceId, ControllerBinding>,
    authorized: AuthorizedRemoteRequest,
) -> anyhow::Result<RemoteRequest> {
    let english = local_permission_policy.english();
    let binding = bindings
        .get(&authorized.authorization.controller_instance_id)
        .ok_or_else(|| {
            anyhow!(if english {
                "Target controller has no active binding"
            } else {
                "目标 Controller 没有活动绑定"
            })
        })?;
    if binding.session_id != authorized.request.session_id
        || binding.owner_id != authorized.authorization.owner_id
        || binding.controller_kind != authorized.authorization.controller_kind
        || binding.permission_mode != authorized.authorization.permission_mode
        || !constant_time_eq(
            binding.binding_token.as_bytes(),
            authorized.authorization.binding_token.as_bytes(),
        )
    {
        bail!(if english {
            "Relay authorization claim does not match the Agent's active controller binding"
        } else {
            "Relay 授权声明与 Agent 当前 Controller 绑定不匹配"
        });
    }

    let mut request = authorized.request;
    if cfg!(windows) {
        request.operation.resolve_windows_shell();
    }
    if request.source != binding.controller_kind.event_source() {
        bail!(if english {
            "Request source does not match the controller identity authenticated by Relay"
        } else {
            "请求来源与 Relay 已认证的 Controller 身份不匹配"
        });
    }
    let is_upload_commit = matches!(
        request.operation,
        RemoteOperation::UploadFileChunk { .. } | RemoteOperation::CompleteUploadFile { .. }
    );
    let modifying = matches!(
        policy.evaluate_with_mode(
            PermissionMode::ApprovalRequired,
            request.source,
            &request.operation
        ),
        PolicyDecision::RequireApproval { .. }
    ) || is_upload_commit;
    let blocked_in_read_only = is_upload_commit
        || !matches!(
            policy.evaluate_with_mode(PermissionMode::ReadOnly, request.source, &request.operation),
            PolicyDecision::Allow
        );
    if local_permission_policy.permission_control.permission_mode() == PermissionMode::ReadOnly
        && (modifying || blocked_in_read_only)
    {
        bail!(if english {
            "Agent is in local read-only mode; modifying operation rejected"
        } else {
            "Agent 本地处于只读模式，已拒绝修改操作"
        });
    }
    if authorized.authorization.permission_mode == PermissionMode::ReadOnly && is_upload_commit {
        bail!(if english {
            "Session is in read-only mode; file upload write operation rejected"
        } else {
            "当前会话处于只读模式，已拒绝文件上传写入操作"
        });
    }
    if binding.controller_kind == remoteops_protocol::ControllerKind::Ai && modifying {
        verify_control_proof(local_permission_policy, binding, &request)?;
    }
    if !local_permission_policy.allows(binding.owner_id, binding.permission_mode) {
        if english {
            bail!(
                "Owner {} is not authorized for FullAccess locally; use ApprovalRequired or grant session/persistent FullAccess on the Agent",
                binding.owner_id
            );
        }
        bail!(
            "Owner {} 尚未由 Agent 本地用户授权 FullAccess；请改用 ApprovalRequired，或在 Agent 本地配置会话级/持久授权",
            binding.owner_id
        );
    }
    if normalize_operation(policy, request.operation.clone()) != request.operation {
        bail!(if english {
            "Read-only declaration in request does not match Relay policy evaluation"
        } else {
            "请求中的只读声明不是 Relay 策略计算结果"
        });
    }
    match policy.evaluate_with_mode(
        authorized.authorization.permission_mode,
        request.source,
        &request.operation,
    ) {
        PolicyDecision::Allow => {
            if authorized.authorization.approval != ApprovalState::NotRequired
                || request.approval_id.is_some()
            {
                bail!(if english {
                    "Unapproved request carries an untrusted approval claim"
                } else {
                    "无需审批的请求携带了不可信审批声明"
                });
            }
        }
        PolicyDecision::RequireApproval { .. } => {
            if authorized.authorization.approval != ApprovalState::Approved
                || request.approval_id.is_none()
            {
                bail!(if english {
                    "Operation requires Relay-approved authorization"
                } else {
                    "需要审批的请求没有 Relay 已批准授权"
                });
            }
        }
        PolicyDecision::Deny { reason } => {
            if english {
                bail!("Agent policy denied request: {reason}");
            }
            bail!("Agent 策略拒绝请求：{reason}");
        }
    }
    Ok(request)
}

// 停止路径也保留固定脱敏诊断，不能将未清理状态记为成功。
fn record_resource_cleanup_error(
    event_sender: Option<&AgentEventSink>,
    error: &remoteops_resources::ResourceError,
    english: bool,
) {
    let redacted = redact_diagnostic(&error.message);
    warn!(code = %error.code, "资源工具临时状态清理未完成");
    let message = if english {
        format!(
            "Resource tool cleanup incomplete [{}]: {redacted}",
            error.code
        )
    } else {
        format!("资源工具清理未完成 [{}]：{redacted}", error.code)
    };
    emit_agent_event(
        event_sender,
        AgentEvent::OperationLog(AgentOperationLog {
            repetition: None,
            request_id: None,
            occurred_at: Utc::now(),
            level: AgentLogLevel::Error,
            message,
        }),
    );
}

async fn stop_visual_sessions(
    visual_provider: &Arc<dyn VisualProvider>,
    sessions: BTreeSet<SessionId>,
) {
    if sessions.is_empty() {
        let _ = visual_provider.stop(SessionId::new()).await;
        return;
    }
    for session_id in sessions {
        let _ = visual_provider.stop(session_id).await;
    }
}

fn emit_controller_bindings(
    event_sender: Option<&AgentEventSink>,
    bindings: &BTreeMap<ControllerInstanceId, ControllerBinding>,
    local_permission_policy: &LocalPermissionPolicy,
) {
    let bindings = bindings
        .values()
        .map(|binding| AgentControllerBinding {
            installation_grant: if cfg!(feature = "managed-install-grant") {
                binding.installation_grant
            } else {
                None
            },
            disconnect_target: match binding.controller_kind {
                remoteops_protocol::ControllerKind::Ai => {
                    &local_permission_policy
                        .permission_control
                        .disconnect_supported
                }
                remoteops_protocol::ControllerKind::Human => {
                    &local_permission_policy
                        .permission_control
                        .human_disconnect_supported
                }
            }
            .load(Ordering::SeqCst)
            .then(|| BindingDisconnectTarget {
                kind: binding.controller_kind,
                session_id: binding.session_id,
                token: binding.binding_token.clone(),
            }),
            owner_id: binding.owner_id,
            controller_kind: binding.controller_kind,
            permission_mode: binding.permission_mode,
            controller_control_mode: binding.controller_control_mode,
            control_state: binding.control_state.clone(),
            full_access_authorized_locally: local_permission_policy
                .allows(binding.owner_id, PermissionMode::FullAccess),
        })
        .collect();
    emit_agent_event(
        event_sender,
        AgentEvent::ControllerBindingsChanged { bindings },
    );
}

fn update_active_owner(
    local_permission_policy: &LocalPermissionPolicy,
    bindings: &BTreeMap<ControllerInstanceId, ControllerBinding>,
) {
    let active_owner = bindings.values().next().map(|binding| binding.owner_id);
    local_permission_policy.set_active_owner(active_owner);
}

fn active_controller_owner_count(
    bindings: &BTreeMap<ControllerInstanceId, ControllerBinding>,
) -> usize {
    bindings
        .values()
        .map(|binding| binding.owner_id)
        .collect::<BTreeSet<_>>()
        .len()
}

fn revoke_controller_binding(
    bindings: &mut BTreeMap<ControllerInstanceId, ControllerBinding>,
    session_id: SessionId,
    binding_token: &str,
) -> bool {
    let before = bindings.len();
    bindings.retain(|_, binding| {
        binding.session_id != session_id
            || !constant_time_eq(binding.binding_token.as_bytes(), binding_token.as_bytes())
    });
    bindings.len() != before
}

fn normalize_operation(policy: &DefaultPolicy, mut operation: RemoteOperation) -> RemoteOperation {
    set_operation_readonly(&mut operation, false);
    let readonly = policy.classify(&operation) == RiskLevel::ReadOnly;
    set_operation_readonly(&mut operation, readonly);
    operation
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

async fn wait_for_visual_condition(
    provider: &dyn VisualProvider,
    request_id: RequestId,
    session_id: SessionId,
    condition: &str,
    timeout_millis: u64,
) -> anyhow::Result<remoteops_domain::VisualObservation> {
    let condition = VisualWaitCondition::parse(condition).map_err(|error| anyhow!(error))?;
    let timeout_millis =
        normalize_visual_wait_timeout(Some(timeout_millis)).map_err(|error| anyhow!(error))?;
    let deadline = Instant::now() + Duration::from_millis(timeout_millis);
    let include_screenshot = matches!(condition, VisualWaitCondition::Hash { .. });
    let include_ui_tree = matches!(
        condition,
        VisualWaitCondition::Text { .. } | VisualWaitCondition::Control { .. }
    );
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("图形等待超时（{timeout_millis} 毫秒）");
        }
        let observation = timeout(
            remaining,
            provider.observe(
                request_id,
                session_id,
                include_screenshot,
                include_ui_tree,
                None,
            ),
        )
        .await
        .map_err(|_| anyhow!("图形观察超出等待截止时间"))?
        .map_err(|error| anyhow!(error.to_string()))?;
        if observation.request_id != request_id {
            bail!("图形观察 request_id 与等待请求不匹配");
        }
        if observation.session_id != session_id {
            bail!("图形观察 session_id 与等待请求不匹配");
        }
        if condition.matches(&observation) {
            return Ok(observation);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("图形等待超时（{timeout_millis} 毫秒）");
        }
        sleep(Duration::from_millis(250).min(remaining)).await;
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

#[allow(clippy::too_many_arguments)]
async fn execute_request(
    device: &SystemDevice,
    sender: &mpsc::UnboundedSender<WireMessage>,
    sequence: &Arc<AtomicU64>,
    runtime_state: &RequestRuntimeState,
    agent_instance_id: AgentInstanceId,
    credential_encryption: &CredentialEncryptionKeyPair,
    request: RemoteRequest,
    terminal: &AtomicTaskTerminal,
) -> TaskTerminal {
    send_event(sender, sequence, &request, EventPayload::OperationStarted);
    let result = execute_operation(
        device,
        device,
        &request,
        runtime_state,
        agent_instance_id,
        credential_encryption,
        sender,
        sequence,
    )
    .await;
    let final_terminal = if result.is_ok() {
        TaskTerminal::Completed
    } else {
        TaskTerminal::Failed
    };
    if terminal.try_commit(final_terminal).is_err() {
        return terminal.load();
    }
    match result {
        Ok(mut response) => {
            if matches!(request.operation, RemoteOperation::GetTargetContext)
                && response.summary.starts_with("图形探测：")
            {
                send_event(
                    sender,
                    sequence,
                    &request,
                    EventPayload::OutputChunk {
                        stderr: false,
                        text: response.summary.clone(),
                    },
                );
            }
            // 图形观察与输入响应体包含整屏截图或 UIA 树，已在 RemoteResponse.details 完整返回；
            // 不再重复序列化转义写入 OutputChunk，避免双倍大帧流量冲击连接。
            if should_emit_details_output_chunk(&request.operation)
                && let Some(details) = &response.details
            {
                send_response_event(
                    sender,
                    sequence,
                    runtime_state,
                    &request,
                    &response,
                    EventPayload::OutputChunk {
                        stderr: false,
                        text: details.to_string(),
                    },
                );
            }
            send_response_event(
                sender,
                sequence,
                runtime_state,
                &request,
                &response,
                EventPayload::OperationCompleted {
                    exit_code: response.exit_code,
                    summary: response.summary.clone(),
                },
            );
            response.request_id = request.request_id;
            response.session_id = request.session_id;
            let _ = sender.send(WireMessage::RemoteResponse(response));
        }
        Err(error) => {
            let response = operation_error_response(&request, &error);
            send_response_event(
                sender,
                sequence,
                runtime_state,
                &request,
                &response,
                EventPayload::OperationFailed {
                    code: response.error_code.clone().expect("错误响应必须包含错误码"),
                    message: response.summary.clone(),
                },
            );
            let _ = sender.send(WireMessage::RemoteResponse(response));
        }
    }
    final_terminal
}

fn should_emit_details_output_chunk(operation: &RemoteOperation) -> bool {
    !operation.is_visual()
}

fn cancelled_operation_response(
    request_id: RequestId,
    session_id: SessionId,
    resource_call: bool,
) -> RemoteResponse {
    RemoteResponse {
        request_id, session_id, exit_code: None,
        summary: if resource_call { "资源调用已中断，操作可能已提交，结果未知；禁止自动重放或切换后端重试" } else { "远程请求已被人工中断" }.into(),
        error_code: Some(if resource_call { "result_unknown" } else { "cancelled" }.into()),
        payload_base64: None, sha256: None,
        details: resource_call.then(|| serde_json::json!({ "execution_state":"unknown", "retry_safe":false, "operation_replay":"never_automatic", "cancelled":true })),
    }
}

fn operation_error_response(request: &RemoteRequest, error: &anyhow::Error) -> RemoteResponse {
    let error_code = error
        .downcast_ref::<runtime::RuntimeDenied>()
        .map_or("agent_operation_failed", |denied| denied.code.as_str())
        .to_owned();
    let mut details = error.downcast_ref::<ShellOperationError>().map(|error| {
        serde_json::json!({
            "shell_id": error.shell_id.to_string(),
            "shell": format!("{:?}", error.shell),
            "shell_closed": error.shell_closed,
        })
    });
    let error_code = if let Some(resource_error) =
        error.downcast_ref::<remoteops_resources::ResourceError>()
    {
        details = Some(
            serde_json::json!({ "code": resource_error.code, "retry_safe": resource_error.retry_safe, "operation_replay": "never_automatic", "diagnostics": resource_error.diagnostics }),
        );
        resource_error.code.clone()
    } else {
        error_code
    };
    RemoteResponse {
        request_id: request.request_id,
        session_id: request.session_id,
        exit_code: None,
        summary: error.to_string(),
        error_code: Some(error_code),
        payload_base64: None,
        sha256: None,
        details,
    }
}

// 本地表现层只转换这里明确产生的响应元数据；wire消息与真正stdout保持原样。
fn send_response_event(
    sender: &mpsc::UnboundedSender<WireMessage>,
    sequence: &Arc<AtomicU64>,
    runtime_state: &RequestRuntimeState,
    request: &RemoteRequest,
    response: &RemoteResponse,
    payload: EventPayload,
) {
    let event = RemoteEvent {
        sequence: sequence.fetch_add(1, Ordering::Relaxed),
        session_id: request.session_id,
        request_id: Some(request.request_id),
        source: request.source,
        approval: if request.approval_id.is_some() {
            ApprovalState::Approved
        } else {
            ApprovalState::NotRequired
        },
        payload,
        occurred_at: Utc::now(),
    };
    if let Some(observer) = runtime_state.log_observer.as_ref()
        && let Ok(mut observer) = observer.lock()
    {
        observer.annotate_response_event(request, response, &event);
    }
    // 不跨发送保留观察器锁；失败时清掉该请求尚未消费的标注。
    if sender.send(WireMessage::RemoteEvent(event)).is_err()
        && let Some(observer) = runtime_state.log_observer.as_ref()
        && let Ok(mut observer) = observer.lock()
    {
        observer.discard_response_events(request.session_id, request.request_id);
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn execute_operation(
    device: &SystemDevice,
    ssh_provider: &dyn SshProvider,
    request: &RemoteRequest,
    runtime_state: &RequestRuntimeState,
    agent_instance_id: AgentInstanceId,
    credential_encryption: &CredentialEncryptionKeyPair,
    sender: &mpsc::UnboundedSender<WireMessage>,
    sequence: &Arc<AtomicU64>,
) -> anyhow::Result<RemoteResponse> {
    // 只有已认证的只读观察请求能重试临时失败；输入和控件操作仍先拒绝。
    if matches!(request.operation, RemoteOperation::VisualObserve { .. }) {
        runtime_state
            .boundary
            .refresh_visual(runtime_state.visual_provider.as_ref())
            .await;
    }
    runtime_state.boundary.check_current(&request.operation)?;
    let shell_sessions = &runtime_state.shell_sessions;
    let serial_sessions = &runtime_state.serial_sessions;
    let file_uploads = &runtime_state.file_uploads;
    let mut response = RemoteResponse {
        request_id: request.request_id,
        session_id: request.session_id,
        exit_code: Some(0),
        summary: String::new(),
        error_code: None,
        payload_base64: None,
        sha256: None,
        details: None,
    };
    match &request.operation {
        RemoteOperation::DescribeHostCapabilities => {
            let provider = runtime_state
                .boundary
                .host_business
                .as_ref()
                .context("host_business_unavailable")?;
            let description = provider.describe();
            host_business::validate_description(&description)?;
            response.details = Some(serde_json::to_value(description)?);
            response.summary = "宿主服务与只读能力清单".into();
        }
        RemoteOperation::QueryHostCapability {
            instance_id,
            capability_id,
            version,
            arguments,
        } => {
            let provider = runtime_state
                .boundary
                .host_business
                .as_ref()
                .context("host_business_unavailable")?;
            response.details = Some(
                host_business::query(
                    provider,
                    HostQuery {
                        request_id: request.request_id,
                        session_id: request.session_id,
                        instance_id: instance_id.clone(),
                        capability_id: capability_id.clone(),
                        version: version.clone(),
                        arguments: arguments.clone(),
                    },
                )
                .await?,
            );
            response.summary = "宿主只读业务查询完成".into();
        }
        RemoteOperation::CreateTcpForward { .. } => {
            bail!("TCP 创建必须通过带固定目标规则的授权扩展执行");
        }
        RemoteOperation::ListResourceTools => {
            let resources = runtime_state
                .boundary
                .resources
                .as_ref()
                .context("资源工具未在目标本地启用")?;
            let (guide_markdown, tools) = resources.list_catalog().await?;
            response.details = Some(
                serde_json::json!({ "schema_version": 1, "guide_markdown": guide_markdown, "tools": tools.iter().map(|tool| serde_json::json!({
                "compatible": tool.compatible(), "compatibility_reason": tool.platform_assessment().reason, "platform": tool.platform_assessment(), "tool": tool
            })).collect::<Vec<_>>() }),
            );
            "资源工具候选清单".clone_into(&mut response.summary);
        }
        RemoteOperation::StartResourceTool {
            tool_id,
            version,
            sha256,
        }
        | RemoteOperation::ValidateResourceTool {
            tool_id,
            version,
            sha256,
        } => {
            let resources = runtime_state
                .boundary
                .resources
                .as_ref()
                .context("资源工具未在目标本地启用")?;
            let event_sender = sender.clone();
            let event_sequence = sequence.clone();
            let progress_request = request.clone();
            let observer = runtime_state.log_observer.clone();
            let progress = remoteops_resources::ProgressReporter::new(tool_id.clone(), move |p| {
                if let Some(observer) = &observer
                    && let Ok(observer) = observer.lock()
                {
                    observer.resource_progress(progress_request.request_id, &p);
                }
                send_event(
                    &event_sender,
                    &event_sequence,
                    &progress_request,
                    EventPayload::ResourceToolProgress {
                        tool_id: p.tool_id,
                        stage: p.stage,
                        completed: p.completed,
                        total: p.total,
                        bytes_per_second: p.bytes_per_second,
                    },
                );
            });
            response.details = Some(serde_json::to_value(
                resources
                    .start_with_options(
                        &request.session_id.to_string(),
                        tool_id,
                        version,
                        sha256,
                        matches!(
                            request.operation,
                            RemoteOperation::ValidateResourceTool { .. }
                        ),
                        Some(progress),
                    )
                    .await?,
            )?);
            "资源工具实例已启动".clone_into(&mut response.summary);
        }
        RemoteOperation::PrepareBrowserPassword {
            instance_id,
            expected_origin,
            selector,
            username,
        } => {
            let resources = runtime_state
                .boundary
                .resources
                .as_ref()
                .context("资源工具未启用")?;
            response.details = Some(
                resources
                    .prepare_browser_password(
                        &request.session_id.to_string(),
                        instance_id,
                        expected_origin,
                        selector,
                        username,
                    )
                    .await?,
            );
            response.summary = "网页密码目标已核验；等待控制端本机输入".into();
        }
        RemoteOperation::FillBrowserPassword {
            instance_id,
            binding_id,
        } => {
            let resources = runtime_state
                .boundary
                .resources
                .as_ref()
                .context("资源工具未启用")?;
            let encoded = request
                .payload_base64
                .as_deref()
                .context("缺少网页加密凭据")?;
            let payload: EncryptedCredentialPayload =
                serde_json::from_slice(&BASE64.decode(encoded).context("网页凭据编码无效")?)
                    .context("网页凭据格式无效")?;
            {
                let mut used = runtime_state.used_credential_envelopes.lock().await;
                if used.len() >= MAX_RECENT_TASK_TERMINALS || !used.insert(payload.envelope_id) {
                    bail!("网页凭据已消费或超过安全上限");
                }
            }
            let context = remoteops_protocol::BrowserCredentialContext {
                protocol_version: PROTOCOL_VERSION,
                agent_instance_id,
                session_id: request.session_id,
                envelope_id: payload.envelope_id,
                instance_id: instance_id.clone(),
                binding_id: binding_id.clone(),
            };
            let password = remoteops_protocol::open_browser_credential(
                credential_encryption,
                &context,
                &payload,
            )?;
            response.details = Some(
                resources
                    .fill_browser_password(
                        &request.session_id.to_string(),
                        instance_id,
                        binding_id,
                        &password,
                    )
                    .await?,
            );
            response.summary = "网页密码已填写；尚未提交登录".into();
        }
        RemoteOperation::CallResourceTool {
            instance_id,
            tool_name,
            arguments,
        } => {
            if tool_name.starts_with("__remoteops_") {
                bail!("内部秘密操作只能通过专用凭据通道调用");
            }
            let resources = runtime_state
                .boundary
                .resources
                .as_ref()
                .context("资源工具未在目标本地启用")?;
            response.details = Some(
                resources
                    .call(
                        &request.session_id.to_string(),
                        instance_id,
                        tool_name,
                        arguments.clone(),
                    )
                    .await?,
            );
            "资源工具调用已返回；不得自动重放此操作".clone_into(&mut response.summary);
        }
        RemoteOperation::StopResourceTool { instance_id } => {
            let resources = runtime_state
                .boundary
                .resources
                .as_ref()
                .context("资源工具未在目标本地启用")?;
            resources
                .stop(&request.session_id.to_string(), instance_id)
                .await?;
            "资源工具实例已停止".clone_into(&mut response.summary);
        }
        RemoteOperation::GetTargetContext => {
            let mut context = runtime_target_context(runtime_state.boundary.as_ref(), device);
            context
                .last_desktop_close
                .clone_from(&runtime_state.desktop_close);
            response.summary = runtime_state.boundary.visual_diagnostic().map_or_else(
                || "目标产品与运行上下文".to_owned(),
                |diagnostic| format!("图形探测：{diagnostic}"),
            );
            response.details = Some(serde_json::to_value(context)?);
        }
        RemoteOperation::OpenShell { shell } => {
            let session = device.open_interactive_shell(*shell).await?;
            let shell_id = ShellId::new();
            let mut sessions = shell_sessions.lock().await;
            sessions.retain(|_, runtime| !runtime.session.is_closed());
            let session_count = sessions
                .values()
                .filter(|runtime| runtime.session_id == request.session_id)
                .count();
            if ensure_shell_capacity(sessions.len(), session_count).is_err() {
                drop(sessions);
                session.close().await?;
                bail!("持久 Shell 会话达到安全上限");
            }
            sessions.insert(
                shell_id,
                ShellRuntime {
                    owner_binding: runtime_state.binding_token.clone(),
                    session_id: request.session_id,
                    shell: *shell,
                    session,
                    identity: Arc::new(()),
                },
            );
            drop(sessions);
            if let Some(observer) = runtime_state.log_observer.as_ref()
                && let Ok(observer) = observer.lock()
            {
                observer.open_shell(request, shell_id, *shell);
            }
            response.summary = format!("持久 Shell {shell_id} 已打开");
            response.details = Some(serde_json::json!({
                "shell_id": shell_id.to_string(),
                "shell": format!("{shell:?}"),
            }));
        }
        RemoteOperation::RunShellCommand {
            shell_id,
            shell,
            command,
            readonly,
            timeout_secs,
        } => {
            let effective_timeout = resolve_command_timeout_secs(*timeout_secs, *readonly)?;
            let runtime = shell_sessions
                .lock()
                .await
                .get(shell_id)
                .cloned()
                .ok_or_else(|| anyhow!("持久 Shell 不存在"))?;
            validate_shell_binding(
                runtime.session_id,
                runtime.shell,
                request.session_id,
                *shell,
            )?;
            let (output_sender, output_receiver) = mpsc::unbounded_channel();
            let output_task = spawn_command_output_forwarder(
                output_receiver,
                sender.clone(),
                sequence.clone(),
                request.clone(),
            );
            let result = runtime
                .session
                .run(
                    command,
                    &request.request_id.to_string(),
                    effective_timeout,
                    output_sender,
                )
                .await;
            let _ = output_task.await;
            let shell_closed = runtime.session.is_closed();
            if shell_closed {
                remove_shell_runtime(shell_sessions, *shell_id, &runtime).await;
            }
            let result = result.map_err(|source| ShellOperationError {
                shell_id: *shell_id,
                shell: runtime.shell,
                shell_closed,
                source,
            })?;
            response.exit_code = result.exit_code;
            response.summary = command_summary(&result.stdout, &result.stderr);
            let mut details = serde_json::json!({
                "shell_id": shell_id.to_string(),
                "shell": format!("{:?}", runtime.shell),
                "shell_closed": shell_closed,
            });
            if result.truncated
                && let Some(object) = details.as_object_mut()
            {
                object.insert("truncated".to_owned(), serde_json::Value::Bool(true));
                object.insert(
                    "omitted_bytes".to_owned(),
                    serde_json::Value::from(result.omitted_bytes),
                );
            }
            response.details = Some(details);
        }
        RemoteOperation::CloseShell { shell_id } => {
            let runtime = shell_sessions
                .lock()
                .await
                .get(shell_id)
                .cloned()
                .ok_or_else(|| anyhow!("持久 Shell 不存在"))?;
            if runtime.session_id != request.session_id {
                bail!("持久 Shell 不属于指定 session_id");
            }
            let result = runtime.session.close().await;
            if runtime.session.is_closed() {
                remove_shell_runtime(shell_sessions, *shell_id, &runtime).await;
            }
            result?;
            response.summary = format!("持久 Shell {shell_id} 已关闭");
        }
        RemoteOperation::RunCommand {
            shell,
            command,
            readonly,
            timeout_secs,
        } => {
            let effective_timeout = resolve_command_timeout_secs(*timeout_secs, *readonly)?;
            let (output_sender, output_receiver) = mpsc::unbounded_channel();
            let output_task = spawn_command_output_forwarder(
                output_receiver,
                sender.clone(),
                sequence.clone(),
                request.clone(),
            );
            let result = device
                .run_streaming(*shell, command, effective_timeout, output_sender)
                .await;
            let _ = output_task.await;
            let result = result?;
            response.exit_code = result.exit_code;
            response.summary = command_summary(&result.stdout, &result.stderr);
            if result.truncated {
                response.details = Some(serde_json::json!({
                    "truncated": true,
                    "omitted_bytes": result.omitted_bytes,
                }));
            }
        }
        RemoteOperation::TestPort { host, port } => {
            let result = device.test_port(host, *port, 5_000).await?;
            response.exit_code = Some(i32::from(!result.open));
            response.summary = if result.open {
                format!("{host}:{port} open")
            } else {
                format!("{host}:{port} closed")
            };
            response.details = Some(serde_json::to_value(result)?);
        }
        RemoteOperation::UploadFile {
            remote_path,
            size,
            sha256,
            overwrite,
            executable,
        } => {
            let payload = request
                .payload_base64
                .as_deref()
                .ok_or_else(|| anyhow!("上传请求缺少文件负载"))?;
            let bytes = BASE64.decode(payload).context("上传文件 Base64 无效")?;
            if bytes.len() as u64 != *size {
                bail!("上传文件大小与声明不一致");
            }
            if bytes.len() as u64 > MAX_FILE_BYTES {
                bail!("上传文件超过 {MAX_FILE_BYTES} 字节限制");
            }
            let actual_hash = sha256_bytes(&bytes);
            if &actual_hash != sha256 {
                bail!("上传文件 SHA-256 校验失败");
            }
            device
                .write_file_with_control_and_mode(
                    remote_path,
                    &bytes,
                    *overwrite,
                    *executable,
                    &runtime_state.file_commit,
                )
                .await?;
            response.summary = format!("已写入 {} 字节", bytes.len());
            response.details = Some(upload_receipt(
                device,
                remote_path,
                bytes.len() as u64,
                &actual_hash,
                *executable,
            )?);
            response.sha256 = Some(actual_hash);
        }
        RemoteOperation::BeginUploadFile {
            transfer_id,
            remote_path,
            size,
            sha256,
            overwrite,
            executable,
        } => {
            if *size > MAX_TRANSFER_BYTES {
                bail!("上传文件超过 {MAX_TRANSFER_BYTES} 字节限制");
            }
            {
                let uploads = file_uploads.lock().await;
                let session_count = uploads
                    .values()
                    .filter(|runtime| runtime.session_id == request.session_id)
                    .count();
                if uploads.contains_key(transfer_id)
                    || uploads.len() >= MAX_FILE_UPLOAD_SESSIONS
                    || session_count >= MAX_FILE_UPLOAD_SESSIONS_PER_SESSION
                {
                    bail!("文件上传会话达到安全上限或 transfer_id 重复");
                }
            }
            let upload = device.begin_file_upload_with_mode(
                remote_path,
                *size,
                sha256,
                *overwrite,
                *executable,
            )?;
            let mut uploads = file_uploads.lock().await;
            let session_count = uploads
                .values()
                .filter(|runtime| runtime.session_id == request.session_id)
                .count();
            if uploads.contains_key(transfer_id)
                || uploads.len() >= MAX_FILE_UPLOAD_SESSIONS
                || session_count >= MAX_FILE_UPLOAD_SESSIONS_PER_SESSION
            {
                drop(uploads);
                upload.abort().await?;
                bail!("文件上传会话达到安全上限或 transfer_id 重复");
            }
            uploads.insert(
                *transfer_id,
                FileUploadRuntime {
                    session_id: request.session_id,
                    upload,
                    remote_path: remote_path.clone(),
                    executable: *executable,
                },
            );
            response.summary = format!("已开始接收 {size} 字节文件");
            response.details = Some(serde_json::json!({
                "transfer_id": transfer_id.to_string(),
                "size": size,
                "chunk_size_bytes": MAX_FILE_CHUNK_BYTES,
                "executable": executable,
            }));
        }
        RemoteOperation::UploadFileChunk {
            transfer_id,
            offset,
            size,
            sha256,
        } => {
            let payload = request
                .payload_base64
                .as_deref()
                .ok_or_else(|| anyhow!("上传分块缺少文件负载"))?;
            let bytes = BASE64.decode(payload).context("上传分块 Base64 无效")?;
            if bytes.len() as u64 != *size {
                bail!("上传分块大小与声明不一致");
            }
            if bytes.is_empty() || bytes.len() > MAX_FILE_CHUNK_BYTES {
                bail!("上传分块大小必须在 1 到 {MAX_FILE_CHUNK_BYTES} 字节之间");
            }
            let actual_hash = sha256_bytes(&bytes);
            if !actual_hash.eq_ignore_ascii_case(sha256) {
                bail!("上传分块 SHA-256 校验失败");
            }
            let runtime = file_uploads
                .lock()
                .await
                .get(transfer_id)
                .cloned()
                .ok_or_else(|| anyhow!("文件上传会话不存在"))?;
            if runtime.session_id != request.session_id {
                bail!("文件上传会话不属于指定 session_id");
            }
            runtime.upload.write_chunk(*offset, &bytes).await?;
            response.summary = format!("已接收 {} 字节", bytes.len());
            response.sha256 = Some(actual_hash);
            response.details = Some(serde_json::json!({
                "transfer_id": transfer_id.to_string(),
                "offset": offset,
                "size": bytes.len(),
                "next_offset": runtime.upload.written(),
            }));
        }
        RemoteOperation::CompleteUploadFile { transfer_id } => {
            let runtime = file_uploads
                .lock()
                .await
                .get(transfer_id)
                .cloned()
                .ok_or_else(|| anyhow!("文件上传会话不存在"))?;
            if runtime.session_id != request.session_id {
                bail!("文件上传会话不属于指定 session_id");
            }
            let actual_hash = runtime
                .upload
                .complete_with_control(&runtime_state.file_commit)
                .await?;
            file_uploads.lock().await.remove(transfer_id);
            response.summary = format!("已完成 {} 字节文件上传", runtime.upload.written());
            response.details = Some(upload_receipt(
                device,
                &runtime.remote_path,
                runtime.upload.written(),
                &actual_hash,
                runtime.executable,
            )?);
            response.sha256 = Some(actual_hash);
        }
        RemoteOperation::AbortUploadFile { transfer_id } => {
            let runtime = {
                let mut uploads = file_uploads.lock().await;
                let runtime = uploads
                    .get(transfer_id)
                    .ok_or_else(|| anyhow!("文件上传会话不存在"))?;
                if runtime.session_id != request.session_id {
                    bail!("文件上传会话不属于指定 session_id");
                }
                uploads.remove(transfer_id).expect("上传会话刚刚存在")
            };
            runtime.upload.abort().await?;
            "已取消文件上传".clone_into(&mut response.summary);
        }
        RemoteOperation::DownloadFile { remote_path, .. } => {
            let bytes = device.read_file(remote_path, MAX_FILE_BYTES).await?;
            let hash = sha256_bytes(&bytes);
            response.summary = format!("已读取 {} 字节", bytes.len());
            response.payload_base64 = Some(BASE64.encode(&bytes));
            response.sha256 = Some(hash);
        }
        RemoteOperation::AuthorizeDownloadFile {
            remote_path,
            overwrite_local,
        } => {
            let metadata = device.file_metadata(remote_path).await?;
            response.summary = if *overwrite_local {
                "已验证分块下载及控制端本地覆盖授权".to_owned()
            } else {
                "已验证分块下载授权".to_owned()
            };
            response.details = Some(serde_json::json!({
                "size": metadata.size,
                "overwrite_local": overwrite_local,
            }));
        }
        RemoteOperation::DownloadFileChunk {
            remote_path,
            offset,
            max_bytes,
        } => {
            let max_bytes = usize::try_from(*max_bytes)
                .ok()
                .filter(|value| *value > 0 && *value <= MAX_FILE_CHUNK_BYTES)
                .ok_or_else(|| {
                    anyhow!("下载分块大小必须在 1 到 {MAX_FILE_CHUNK_BYTES} 字节之间")
                })?;
            let chunk = device
                .read_file_chunk(remote_path, *offset, max_bytes)
                .await?;
            let hash = sha256_bytes(&chunk.bytes);
            response.summary = format!("已读取 {} 字节", chunk.bytes.len());
            response.payload_base64 = Some(BASE64.encode(&chunk.bytes));
            response.sha256 = Some(hash.clone());
            response.details = Some(serde_json::json!({
                "offset": offset,
                "size": chunk.bytes.len(),
                "next_offset": offset.saturating_add(chunk.bytes.len() as u64),
                "eof": chunk.eof,
                "sha256": hash,
            }));
        }
        RemoteOperation::GetFileMetadata {
            remote_path,
            include_sha256,
        } => {
            let metadata = device.file_metadata(remote_path).await?;
            if metadata.size > MAX_TRANSFER_BYTES {
                bail!("文件超过 {MAX_TRANSFER_BYTES} 字节限制");
            }
            let hash = if *include_sha256 {
                Some(device.file_sha256(remote_path).await?)
            } else {
                None
            };
            response.summary = format!("文件大小 {} 字节", metadata.size);
            response.sha256.clone_from(&hash);
            response.details = Some(serde_json::json!({
                "metadata": metadata,
                "sha256": hash,
                "max_transfer_bytes": MAX_TRANSFER_BYTES,
                "chunk_size_bytes": MAX_FILE_CHUNK_BYTES,
            }));
        }
        RemoteOperation::MoveFile {
            source_path,
            destination_path,
            overwrite,
        } => {
            device
                .move_file(source_path, destination_path, *overwrite)
                .await?;
            "文件已移动".clone_into(&mut response.summary);
        }
        RemoteOperation::DeleteFile { remote_path } => {
            device.delete_file(remote_path).await?;
            "文件已删除".clone_into(&mut response.summary);
        }
        RemoteOperation::TcpExchange {
            host,
            port,
            byte_count,
            request_sha256,
            max_response_bytes,
            timeout_millis,
        } => {
            let payload = request
                .payload_base64
                .as_deref()
                .ok_or_else(|| anyhow!("TCP 收发请求缺少 Base64 负载"))?;
            let payload = BASE64.decode(payload).context("TCP 请求 Base64 无效")?;
            if payload.len() != *byte_count {
                bail!("TCP 请求字节数与声明不一致");
            }
            if sha256_bytes(&payload) != *request_sha256 {
                bail!("TCP 请求 SHA-256 与声明不一致");
            }
            let result = device
                .exchange(host, *port, &payload, *max_response_bytes, *timeout_millis)
                .await?;
            response.summary = format!(
                "TCP 已发送 {} 字节，接收 {} 字节{}",
                result.sent_bytes,
                result.received.len(),
                if result.read_timed_out {
                    "（读取超时）"
                } else {
                    ""
                }
            );
            response.payload_base64 = Some(BASE64.encode(&result.received));
            response.sha256 = Some(sha256_bytes(&result.received));
            response.details = Some(serde_json::json!({
                "host": result.host,
                "port": result.port,
                "sent_bytes": result.sent_bytes,
                "received_bytes": result.received.len(),
                "read_timed_out": result.read_timed_out,
            }));
        }
        RemoteOperation::ListProcesses => {
            let result = device.list_processes().await?;
            response.exit_code = result.exit_code;
            set_structured_inventory_response(&mut response, "进程", &result)?;
        }
        RemoteOperation::TerminateProcess { process_id } => {
            let result = device.terminate_process(*process_id).await?;
            response.exit_code = result.exit_code;
            response.summary = command_summary(&result.stdout, &result.stderr);
        }
        RemoteOperation::ListServices => {
            let result = device.list_services().await?;
            response.exit_code = result.exit_code;
            set_structured_inventory_response(&mut response, "服务", &result)?;
        }
        RemoteOperation::ControlService {
            service_name,
            action,
        } => {
            let result = device.control_service(service_name, *action).await?;
            response.exit_code = result.exit_code;
            response.summary = command_summary(&result.stdout, &result.stderr);
        }
        RemoteOperation::PowerControl { action } => {
            let result = device.power_control(*action).await?;
            response.exit_code = result.exit_code;
            response.summary = command_summary(&result.stdout, &result.stderr);
        }
        RemoteOperation::ListSerial => {
            let ports = device.list_ports().await?;
            response.summary = format!("发现 {} 个串口", ports.len());
            response.details = Some(serde_json::to_value(ports)?);
        }
        RemoteOperation::RunSsh {
            host,
            port,
            username,
            identity_file,
            known_hosts_file,
            command,
            ..
        } => {
            let password = decrypt_ssh_password(
                request,
                runtime_state,
                agent_instance_id,
                credential_encryption,
                host,
                *port,
                username,
                command,
            )
            .await?;
            if let Some(observer) = &runtime_state.log_observer
                && let Ok(observer) = observer.lock()
            {
                observer.ssh_connecting(request.request_id);
            }
            let (output_sender, output_receiver) = mpsc::unbounded_channel();
            let output_task = spawn_command_output_forwarder(
                output_receiver,
                sender.clone(),
                sequence.clone(),
                request.clone(),
            );
            let (result, execution) = ssh_provider
                .run_command_streaming_diagnosed(
                    host,
                    *port,
                    username,
                    password.as_ref().map(|value| value.as_str()),
                    identity_file.as_deref(),
                    known_hosts_file.as_deref(),
                    command,
                    120,
                    output_sender,
                )
                .await;
            let _ = output_task.await;
            response.details = Some(serde_json::json!({"ssh_execution": execution}));
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    response.error_code = Some("agent_operation_failed".into());
                    response.summary = error.to_string();
                    return Ok(response);
                }
            };
            response.exit_code = result.exit_code;
            let stdout = remoteops_serial::redact_serial_text(&result.stdout);
            let stderr = remoteops_serial::redact_serial_text(&result.stderr);
            response.summary = if stderr.trim().is_empty() {
                stdout
            } else {
                format!("{stdout}\n[stderr]\n{stderr}")
            };
        }
        RemoteOperation::OpenSerial {
            port_name,
            settings,
            writable,
        } => {
            let port: Arc<dyn AgentSerialPort> =
                Arc::new(device.open_duplex_serial(port_name, *settings).await?);
            let serial_session_id = SerialSessionId::new();
            let cancelled = Arc::new(AtomicBool::new(false));
            let transcript = Arc::new(Mutex::new(SerialTranscript::default()));
            let activity = Arc::new(Notify::new());
            let operation_lock = Arc::new(Mutex::new(()));
            let mut sessions = serial_sessions.lock().await;
            let session_count = sessions
                .values()
                .filter(|runtime| runtime.session_id == request.session_id)
                .count();
            if sessions
                .values()
                .any(|runtime| runtime.port_name.eq_ignore_ascii_case(port_name))
            {
                bail!("串口 {port_name} 已被当前 Agent 的其他会话独占");
            }
            if ensure_serial_capacity(sessions.len(), session_count).is_err() {
                bail!("串口会话达到安全上限");
            }
            if let Some(observer) = &runtime_state.log_observer
                && let Ok(mut observer) = observer.lock()
            {
                observer.open_serial(
                    request.session_id,
                    serial_session_id,
                    request.request_id,
                    request.source,
                );
            }
            let reader_task = spawn_serial_reader(
                runtime_state.log_observer.clone(),
                serial_session_id,
                request.session_id,
                request.request_id,
                request.source,
                port.clone(),
                transcript.clone(),
                activity.clone(),
                cancelled.clone(),
                serial_sessions.clone(),
                sender.clone(),
                sequence.clone(),
            );
            sessions.insert(
                serial_session_id,
                SerialRuntime {
                    owner_binding: runtime_state.binding_token.clone(),
                    session_id: request.session_id,
                    port_name: port_name.clone(),
                    writable: *writable,
                    port: port.clone(),
                    transcript: transcript.clone(),
                    activity: activity.clone(),
                    operation_lock,
                    cancelled: cancelled.clone(),
                    reader_task: Arc::new(Mutex::new(Some(reader_task))),
                },
            );
            drop(sessions);
            response.summary = format!("串口 {port_name} 已打开");
            response.details = Some(serde_json::json!({
                "serial_session_id": serial_session_id.to_string(),
                "port_name": port_name,
                "settings": settings,
                "writable": writable
            }));
        }
        RemoteOperation::WriteSerial {
            serial_session_id,
            byte_count,
            sha256,
        } => {
            let serial_session_id = serial_session_id
                .parse::<SerialSessionId>()
                .map_err(|error| anyhow!(error))?;
            let runtime = serial_sessions
                .lock()
                .await
                .get(&serial_session_id)
                .cloned()
                .ok_or_else(|| anyhow!("串口会话不存在"))?;
            if runtime.session_id != request.session_id {
                bail!("串口会话不属于指定 session_id");
            }
            if !runtime.writable {
                bail!("串口会话以只读模式打开");
            }
            let payload = request
                .payload_base64
                .as_deref()
                .ok_or_else(|| anyhow!("串口写入缺少 Base64 负载"))?;
            let bytes = BASE64.decode(payload).context("串口写入 Base64 无效")?;
            if bytes.len() != *byte_count {
                bail!("串口写入字节数与声明不一致");
            }
            if sha256_bytes(&bytes) != *sha256 {
                bail!("串口写入 SHA-256 与声明不一致");
            }
            let _operation_guard = runtime.operation_lock.lock().await;
            if runtime.cancelled.load(Ordering::Acquire) {
                bail!("串口会话已关闭");
            }
            if let Some(observer) = &runtime_state.log_observer
                && let Ok(mut observer) = observer.lock()
            {
                observer.prepare_serial_write(request, &bytes);
            }
            let written = runtime.port.write(bytes.clone()).await?;
            if let Some(observer) = &runtime_state.log_observer
                && let Ok(observer) = observer.lock()
            {
                observer.serial_write(request, &bytes);
            }
            runtime
                .transcript
                .lock()
                .await
                .push(SerialDirection::Transmit, bytes);
            runtime.activity.notify_waiters();
            response.summary = format!("串口已写入 {written} 字节");
        }
        RemoteOperation::RunSerialQuery {
            serial_session_id,
            command,
            line_ending,
            profile,
            overall_timeout_millis,
            idle_timeout_millis,
            max_bytes,
            max_pages,
            ..
        } => {
            let serial_session_id = serial_session_id
                .parse::<SerialSessionId>()
                .map_err(|error| anyhow!(error))?;
            let runtime = serial_sessions
                .lock()
                .await
                .get(&serial_session_id)
                .cloned()
                .ok_or_else(|| anyhow!("串口会话不存在"))?;
            if runtime.session_id != request.session_id {
                bail!("串口会话不属于指定 session_id");
            }
            if !runtime.writable {
                bail!("串口会话以只读模式打开，不能主动查询设备");
            }
            let _operation_guard = runtime.operation_lock.lock().await;
            let result = SerialQueryRunner
                .run(
                    &AgentSerialQueryTransport {
                        runtime: runtime.clone(),
                    },
                    SerialQueryPlan {
                        command: command.clone(),
                        line_ending: *line_ending,
                        profile: *profile,
                        overall_timeout_millis: *overall_timeout_millis,
                        idle_timeout_millis: *idle_timeout_millis,
                        max_bytes: *max_bytes,
                        max_pages: *max_pages,
                    },
                )
                .await?;
            response.summary = format!(
                "串口查询完成：{:?}，接收 {} 字节，自动翻页 {} 次",
                result.completion, result.received_bytes, result.pages
            );
            let redacted_text = runtime_state
                .log_observer
                .as_ref()
                .and_then(|observer| observer.lock().ok())
                .map_or_else(
                    || remoteops_serial::redact_serial_text(&result.redacted_text),
                    |observer| {
                        observer.serial_result(
                            request.session_id,
                            serial_session_id,
                            &result.redacted_text,
                        )
                    },
                );
            response.details = Some(serde_json::json!({
                "completion": result.completion,
                "received_bytes": result.received_bytes,
                "pages": result.pages,
                "elapsed_millis": result.elapsed_millis,
                "redacted_text": redacted_text
            }));
        }
        RemoteOperation::RunSerialBatch {
            serial_session_id,
            commands,
            line_ending,
            profile,
            stop_on_error,
            expect_rules,
            max_expect_rounds,
            per_command_timeout_millis,
            overall_timeout_millis,
            idle_timeout_millis,
            max_bytes_per_command,
            max_pages_per_command,
            ..
        } => {
            let serial_session_id = serial_session_id
                .parse::<SerialSessionId>()
                .map_err(|error| anyhow!(error))?;
            let runtime = serial_sessions
                .lock()
                .await
                .get(&serial_session_id)
                .cloned()
                .ok_or_else(|| anyhow!("串口会话不存在"))?;
            if runtime.session_id != request.session_id {
                bail!("串口会话不属于指定 session_id");
            }
            if !runtime.writable {
                bail!("串口会话以只读模式打开，不能主动执行批量串口命令");
            }
            let _operation_guard = runtime.operation_lock.lock().await;
            let result = SerialBatchRunner
                .run(
                    &AgentSerialQueryTransport {
                        runtime: runtime.clone(),
                    },
                    SerialBatchPlan {
                        commands: commands.clone(),
                        line_ending: *line_ending,
                        profile: *profile,
                        stop_on_error: *stop_on_error,
                        expect_rules: expect_rules.clone(),
                        max_expect_rounds: *max_expect_rounds,
                        per_command_timeout_millis: *per_command_timeout_millis,
                        overall_timeout_millis: *overall_timeout_millis,
                        idle_timeout_millis: *idle_timeout_millis,
                        max_bytes_per_command: *max_bytes_per_command,
                        max_pages_per_command: *max_pages_per_command,
                    },
                )
                .await?;
            let observer_guard = runtime_state
                .log_observer
                .as_ref()
                .and_then(|observer| observer.lock().ok());
            let steps = result
                .steps
                .iter()
                .map(|step| {
                    let redacted_text = observer_guard.as_ref().map_or_else(
                        || remoteops_serial::redact_serial_text(&step.redacted_text),
                        |observer| {
                            observer.serial_result(
                                request.session_id,
                                serial_session_id,
                                &step.redacted_text,
                            )
                        },
                    );
                    serde_json::json!({
                        "index": step.index,
                        "command": step.command,
                        "completion": step.completion,
                        "error_detected": step.error_detected,
                        "error_line": step.error_line,
                        "expect_replies": step.expect_replies,
                        "pages": step.pages,
                        "received_bytes": step.received_bytes,
                        "elapsed_millis": step.elapsed_millis,
                        "redacted_text": redacted_text,
                    })
                })
                .collect::<Vec<_>>();
            drop(observer_guard);
            response.summary = if result.stopped_on_error {
                format!(
                    "串口批量执行在第 {} 条命令中止（已完成 {}/{} 条，耗时 {} ms）",
                    result.failed_index.map_or(0, |index| index + 1),
                    result.completed_commands,
                    result.total_commands,
                    result.elapsed_millis
                )
            } else {
                format!(
                    "串口批量执行完成：共 {}/{} 条命令，耗时 {} ms",
                    result.completed_commands, result.total_commands, result.elapsed_millis
                )
            };
            response.details = Some(serde_json::json!({
                "total_commands": result.total_commands,
                "completed_commands": result.completed_commands,
                "stopped_on_error": result.stopped_on_error,
                "failed_index": result.failed_index,
                "failed_command": result.failed_command,
                "remaining_commands": result.remaining_commands,
                "elapsed_millis": result.elapsed_millis,
                "steps": steps,
            }));
        }
        RemoteOperation::CloseSerial { serial_session_id } => {
            let serial_session_id = serial_session_id
                .parse::<SerialSessionId>()
                .map_err(|error| anyhow!(error))?;
            let runtime = serial_sessions
                .lock()
                .await
                .get(&serial_session_id)
                .cloned()
                .ok_or_else(|| anyhow!("串口会话不存在"))?;
            if runtime.session_id != request.session_id {
                bail!("串口会话不属于指定 session_id");
            }
            // 先标记取消并立即摘除会话，避免驱动故障（如 FTDI os error 31）时阻塞 operation_lock 拖垮主连接。
            runtime.cancelled.store(true, Ordering::Release);
            runtime.activity.notify_waiters();
            remove_serial_runtime(serial_sessions, serial_session_id, &runtime.cancelled).await;
            let _operation_guard =
                timeout(SERIAL_CLOSE_GRACE_TIMEOUT, runtime.operation_lock.lock())
                    .await
                    .ok();
            let detached = close_serial_runtime(&runtime).await;
            if detached {
                response
                    .summary
                    .push_str("串口会话已关闭（底层驱动读取超时，句柄已转交后台释放）");
            } else {
                response.summary.push_str("串口会话已关闭");
            }
        }
        RemoteOperation::CloseConnection => {
            close_session_resources(shell_sessions, serial_sessions, request.session_id).await;
            let _ = runtime_state.visual_provider.stop(request.session_id).await;
            if let Some(resources) = &runtime_state.boundary.resources {
                resources
                    .stop_session(&request.session_id.to_string())
                    .await?;
            }
            response.summary.push_str("会话关闭请求已确认");
        }
        RemoteOperation::HumanTakeover => {
            response.summary.push_str("人工接管已确认");
        }
        RemoteOperation::ReleaseHumanTakeover => {
            response
                .summary
                .push_str("人工接管已释放，AI 可按策略继续操作");
        }
        RemoteOperation::EmergencyStop => {
            unreachable!("紧急停止在连接循环中处理");
        }
        RemoteOperation::CancelRequest { .. } => {
            unreachable!("取消请求在连接循环中处理");
        }
        RemoteOperation::VisualObserve {
            include_screenshot,
            include_ui_tree,
            display_id,
        } => {
            let observation = runtime_state
                .visual_provider
                .observe(
                    request.request_id,
                    request.session_id,
                    *include_screenshot,
                    *include_ui_tree,
                    display_id.as_deref(),
                )
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            "图形观察已完成".clone_into(&mut response.summary);
            response.details = Some(serde_json::to_value(observation)?);
        }
        RemoteOperation::VisualFocusWindow { window_fingerprint } => {
            let result = runtime_state
                .visual_provider
                .focus_window(request.request_id, request.session_id, window_fingerprint)
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            "目标窗口前置激活已处理".clone_into(&mut response.summary);
            response.details = Some(serde_json::to_value(result)?);
        }
        RemoteOperation::VisualWaitFor {
            condition,
            timeout_millis,
        } => {
            let observation = wait_for_visual_condition(
                runtime_state.visual_provider.as_ref(),
                request.request_id,
                request.session_id,
                condition,
                *timeout_millis,
            )
            .await?;
            "图形状态等待已完成".clone_into(&mut response.summary);
            response.details = Some(serde_json::to_value(observation)?);
        }
        RemoteOperation::VisualInvoke { target, action } => {
            let result = runtime_state
                .visual_provider
                .invoke(request.request_id, request.session_id, target, action)
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            "图形控件动作已处理".clone_into(&mut response.summary);
            response.details = Some(serde_json::to_value(result)?);
        }
        RemoteOperation::VisualTypeText { target, text } => {
            let result = runtime_state
                .visual_provider
                .type_text(request.request_id, request.session_id, target, text)
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            "图形文本输入已处理".clone_into(&mut response.summary);
            response.details = Some(serde_json::to_value(result)?);
        }
        RemoteOperation::VisualSendInput { target, input } => {
            let result = runtime_state
                .visual_provider
                .send_input(request.request_id, request.session_id, target, input)
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            "图形输入已处理".clone_into(&mut response.summary);
            response.details = Some(serde_json::to_value(result)?);
        }
        RemoteOperation::VisualStop => {
            runtime_state
                .visual_provider
                .stop(request.session_id)
                .await
                .map_err(|error| anyhow!(error.to_string()))?;
            "图形会话已停止".clone_into(&mut response.summary);
        }
    }
    Ok(response)
}

#[allow(clippy::too_many_arguments)]
async fn decrypt_ssh_password(
    request: &RemoteRequest,
    runtime_state: &RequestRuntimeState,
    agent_instance_id: AgentInstanceId,
    credential_encryption: &CredentialEncryptionKeyPair,
    host: &str,
    port: u16,
    username: &str,
    command: &str,
) -> anyhow::Result<Option<zeroize::Zeroizing<String>>> {
    let Some(encoded_payload) = request.payload_base64.as_deref() else {
        return Ok(None);
    };
    let payload_bytes = BASE64
        .decode(encoded_payload)
        .context("SSH 加密凭据载荷 Base64 无效")?;
    let payload: EncryptedCredentialPayload =
        serde_json::from_slice(&payload_bytes).context("SSH 加密凭据载荷格式无效")?;
    {
        let mut used = runtime_state.used_credential_envelopes.lock().await;
        if used.contains(&payload.envelope_id) {
            bail!("SSH 加密凭据载荷已经消费，拒绝重放");
        }
        if used.len() >= MAX_RECENT_TASK_TERMINALS {
            bail!("当前连接已消费的 SSH 加密凭据达到安全上限，请重新连接 Agent");
        }
        used.insert(payload.envelope_id);
    }
    let context = CredentialEncryptionContext {
        protocol_version: runtime_state.protocol_version,
        agent_instance_id,
        session_id: request.session_id,
        envelope_id: payload.envelope_id,
        host: host.trim().to_ascii_lowercase(),
        port,
        username: username.trim().to_owned(),
        command_sha256: sha256_bytes(command.as_bytes()),
    };
    let mut versions = vec![runtime_state.protocol_version, PROTOCOL_VERSION, 19];
    versions.dedup();
    let mut last_error = None;
    for protocol_version in versions {
        let attempt = CredentialEncryptionContext {
            protocol_version,
            ..context.clone()
        };
        match open_credential(credential_encryption, &attempt, &payload) {
            Ok(password) => return Ok(Some(password)),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("凭据解密至少应执行一次").into())
}

fn set_structured_inventory_response(
    response: &mut RemoteResponse,
    noun: &str,
    result: &remoteops_device::CommandResult,
) -> anyhow::Result<()> {
    if !result.stderr.trim().is_empty() {
        bail!("读取{noun}失败：{}", result.stderr.trim());
    }
    let details: serde_json::Value = serde_json::from_str(result.stdout.trim())
        .with_context(|| format!("{noun}查询没有返回有效结构化数据"))?;
    let returned = details
        .get("returned")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_default();
    response.summary = format!("发现 {returned} 个{noun}，最多返回 512 条");
    response.details = Some(details);
    Ok(())
}

/// 运行事实来自本次 Device，旧宿主或未启用 CLI 的进程不推断能力。
fn runtime_target_context(
    boundary: &runtime::RuntimeBoundary,
    device: &SystemDevice,
) -> remoteops_domain::TargetContext {
    let mut context = boundary.snapshot();
    context.transfer_root = Some(remoteops_device::path_for_child_process(
        device.transfer_root(),
    ));
    context
}

fn resolve_command_timeout_secs(timeout_secs: Option<u64>, readonly: bool) -> anyhow::Result<u64> {
    let default_timeout = 120_u64;
    let max_timeout = if readonly { 120_u64 } else { 600_u64 };
    match timeout_secs {
        None => Ok(default_timeout),
        Some(seconds @ 1..=600) => Ok(seconds.min(max_timeout)),
        Some(seconds) => bail!("命令超时 timeout_secs 必须在 1..=600 秒之间，收到 {seconds}"),
    }
}

fn upload_receipt(
    device: &SystemDevice,
    remote_path: &str,
    size: u64,
    sha256: &str,
    executable: bool,
) -> anyhow::Result<serde_json::Value> {
    let absolute = device.resolved_transfer_file(remote_path)?;
    let relative = absolute
        .strip_prefix(device.transfer_root())
        .context("上传目标不属于本次 Agent 文件交换目录")?;
    Ok(serde_json::json!({
        "agent_transfer_root": remoteops_device::path_for_child_process(device.transfer_root()),
        "remote_path": relative.to_string_lossy().replace('\\', "/"),
        "remote_absolute_path": remoteops_device::path_for_child_process(&absolute),
        "size": size,
        "sha256": sha256,
        "executable": executable,
    }))
}

fn command_summary(stdout: &str, stderr: &str) -> String {
    if stderr.trim().is_empty() {
        stdout.to_owned()
    } else if stdout.trim().is_empty() {
        stderr.to_owned()
    } else {
        format!("{stdout}\n[stderr]\n{stderr}")
    }
}

// 合并微小输出片段，限制帧频率；不扩大 Relay 队列或改变授权、终态顺序。
const OUTPUT_COALESCE_BYTES: usize = 16 * 1024;
const OUTPUT_COALESCE_DELAY: Duration = Duration::from_millis(8);

fn spawn_command_output_forwarder(
    mut receiver: mpsc::UnboundedReceiver<CommandOutputChunk>,
    sender: mpsc::UnboundedSender<WireMessage>,
    sequence: Arc<AtomicU64>,
    request: RemoteRequest,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let publish = |chunk: CommandOutputChunk| {
            send_event(
                &sender,
                &sequence,
                &request,
                EventPayload::OutputChunk {
                    stderr: chunk.stderr,
                    text: chunk.text,
                },
            );
        };
        let flush = |pending: &mut Option<CommandOutputChunk>| {
            if let Some(chunk) = pending.take() {
                publish(chunk);
            }
        };
        let mut pending: Option<CommandOutputChunk> = None;
        let mut flush_at = tokio::time::Instant::now();
        loop {
            // 已到截止时间时先交付，避免持续可读的微片让定时分支饥饿。
            if pending.is_some() && tokio::time::Instant::now() >= flush_at {
                flush(&mut pending);
            }
            let chunk = if pending.is_some() {
                if let Ok(chunk) = tokio::time::timeout_at(flush_at, receiver.recv()).await {
                    chunk
                } else {
                    flush(&mut pending);
                    continue;
                }
            } else {
                receiver.recv().await
            };
            let Some(chunk) = chunk else {
                flush(&mut pending);
                break;
            };
            if chunk.text.is_empty() {
                continue;
            }
            if pending.as_ref().is_some_and(|current| {
                current.stderr != chunk.stderr
                    || tokio::time::Instant::now() >= flush_at
                    || current.text.len().saturating_add(chunk.text.len()) > OUTPUT_COALESCE_BYTES
            }) {
                flush(&mut pending);
            }
            if chunk.text.len() > OUTPUT_COALESCE_BYTES {
                // 原有超大片段直接转移所有权，不再次复制或按字节切断 UTF-8。
                publish(chunk);
                continue;
            }
            if let Some(current) = pending.as_mut() {
                current.text.push_str(&chunk.text);
            } else {
                flush_at = tokio::time::Instant::now() + OUTPUT_COALESCE_DELAY;
                pending = Some(chunk);
            }
            if pending
                .as_ref()
                .is_some_and(|current| current.text.len() == OUTPUT_COALESCE_BYTES)
            {
                flush(&mut pending);
            }
        }
    })
}

async fn abort_pending_tasks(
    tasks: &Arc<Mutex<BTreeMap<RequestId, PendingTask>>>,
    log_observer: Option<&Arc<std::sync::Mutex<operation_log::LogObserver>>>,
    message: &str,
) {
    let pending: Vec<_> = {
        let mut tasks = tasks.lock().await;
        std::mem::take(&mut *tasks).into_iter().collect()
    };
    for (request_id, pending) in pending {
        let PendingTask {
            binding_token: _,
            resource_call: _,
            file_transfer_id: _,
            file_commit,
            session_id,
            task,
            terminal,
            interactive_shell,
        } = pending;
        if let Some(control) = &file_commit
            && !control.try_cancel()
        {
            // Publication already won. Wait for its real terminal state.
            let _ = task.await;
            if let Some(control) = &file_commit {
                control.wait_idle().await;
            }
            continue;
        }
        match terminal.try_commit(TaskTerminal::Aborted) {
            Ok(()) => {
                if let Some(observer) = log_observer
                    && let Ok(mut observer) = observer.lock()
                {
                    observer.interrupt(session_id, request_id, Utc::now(), message);
                }
                if let Some(shell) = interactive_shell {
                    let _ = shell.interrupt().await;
                }
                task.abort();
                let _ = task.await;
                if let Some(control) = &file_commit {
                    control.wait_idle().await;
                }
            }
            Err(TaskTerminal::Completed | TaskTerminal::Failed) => {
                let _ = task.await;
                if let Some(control) = &file_commit {
                    control.wait_idle().await;
                }
            }
            Err(TaskTerminal::Running | TaskTerminal::Cancelled | TaskTerminal::Aborted) => {
                task.abort();
                let _ = task.await;
                if let Some(control) = &file_commit {
                    control.wait_idle().await;
                }
            }
        }
    }
}

async fn abort_pending_tasks_for_session(
    tasks: &Arc<Mutex<BTreeMap<RequestId, PendingTask>>>,
    log_observer: Option<&Arc<std::sync::Mutex<operation_log::LogObserver>>>,
    session_id: SessionId,
    binding_token: Option<&str>,
    message: &str,
) {
    let pending = {
        let mut tasks = tasks.lock().await;
        let ids = tasks
            .iter()
            .filter_map(|(id, task)| {
                (task.session_id == session_id
                    && binding_token.is_none_or(|token| token == task.binding_token))
                .then_some(*id)
            })
            .collect::<Vec<_>>();
        ids.into_iter()
            .filter_map(|id| tasks.remove(&id).map(|task| (task, id)))
            .collect::<Vec<_>>()
    };
    for (pending, request_id) in pending {
        let PendingTask {
            binding_token: _,
            resource_call: _,
            file_transfer_id: _,
            file_commit,
            session_id,
            task,
            terminal,
            interactive_shell,
        } = pending;
        if let Some(control) = &file_commit
            && !control.try_cancel()
        {
            let _ = task.await;
            if let Some(control) = &file_commit {
                control.wait_idle().await;
            }
            continue;
        }
        if terminal.try_commit(TaskTerminal::Aborted).is_ok() {
            if let Some(observer) = log_observer
                && let Ok(mut observer) = observer.lock()
            {
                observer.interrupt(session_id, request_id, Utc::now(), message);
            }
            if let Some(shell) = interactive_shell {
                let _ = shell.interrupt().await;
            }
        }
        task.abort();
        let _ = task.await;
        if let Some(control) = &file_commit {
            control.wait_idle().await;
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn cancel_pending_task(
    tasks: &Arc<Mutex<BTreeMap<RequestId, PendingTask>>>,
    recent_task_terminals: &Arc<Mutex<BTreeMap<RequestId, RecentTaskTerminal>>>,
    session_id: SessionId,
    request_id: RequestId,
) -> CancelTaskOutcome {
    let pending = {
        let mut tasks = tasks.lock().await;
        match tasks.get(&request_id) {
            Some(task) if task.session_id == session_id => tasks.remove(&request_id),
            Some(_) => return CancelTaskOutcome::NotFound,
            None => None,
        }
    };
    let Some(pending) = pending else {
        return match recent_task_terminals.lock().await.get(&request_id).copied() {
            Some(recent) if recent.session_id != session_id => CancelTaskOutcome::NotFound,
            Some(RecentTaskTerminal {
                terminal: TaskTerminal::Completed | TaskTerminal::Failed,
                ..
            }) => CancelTaskOutcome::Completed,
            Some(RecentTaskTerminal {
                terminal: TaskTerminal::Cancelled,
                ..
            }) => CancelTaskOutcome::AlreadyCancelled,
            Some(RecentTaskTerminal {
                terminal: TaskTerminal::Running | TaskTerminal::Aborted,
                ..
            })
            | None => CancelTaskOutcome::NotFound,
        };
    };
    let PendingTask {
        binding_token: _,
        resource_call: _,
        file_transfer_id: _,
        file_commit,
        session_id: pending_session_id,
        task,
        terminal,
        interactive_shell,
    } = pending;
    if let Some(control) = &file_commit
        && !control.try_cancel()
    {
        let _ = task.await;
        if let Some(control) = &file_commit {
            control.wait_idle().await;
        }
        let final_terminal = terminal.load();
        if final_terminal.is_reported() {
            remember_task_terminal(
                recent_task_terminals,
                pending_session_id,
                request_id,
                final_terminal,
            )
            .await;
        }
        return CancelTaskOutcome::Completed;
    }
    match terminal.try_commit(TaskTerminal::Cancelled) {
        Ok(()) => {
            if let Some(shell) = interactive_shell {
                let _ = shell.interrupt().await;
            }
            task.abort();
            let _ = task.await;
            if let Some(control) = &file_commit {
                control.wait_idle().await;
            }
            remember_task_terminal(
                recent_task_terminals,
                pending_session_id,
                request_id,
                TaskTerminal::Cancelled,
            )
            .await;
            CancelTaskOutcome::Cancelled
        }
        Err(TaskTerminal::Completed | TaskTerminal::Failed) => {
            let final_terminal = terminal.load();
            let _ = task.await;
            if let Some(control) = &file_commit {
                control.wait_idle().await;
            }
            remember_task_terminal(
                recent_task_terminals,
                pending_session_id,
                request_id,
                final_terminal,
            )
            .await;
            CancelTaskOutcome::Completed
        }
        Err(TaskTerminal::Cancelled) => {
            task.abort();
            let _ = task.await;
            if let Some(control) = &file_commit {
                control.wait_idle().await;
            }
            remember_task_terminal(
                recent_task_terminals,
                pending_session_id,
                request_id,
                TaskTerminal::Cancelled,
            )
            .await;
            CancelTaskOutcome::AlreadyCancelled
        }
        Err(TaskTerminal::Running | TaskTerminal::Aborted) => {
            task.abort();
            let _ = task.await;
            if let Some(control) = &file_commit {
                control.wait_idle().await;
            }
            CancelTaskOutcome::NotFound
        }
    }
}

async fn remember_task_terminal(
    recent_task_terminals: &Arc<Mutex<BTreeMap<RequestId, RecentTaskTerminal>>>,
    session_id: SessionId,
    request_id: RequestId,
    terminal: TaskTerminal,
) {
    debug_assert!(terminal.is_reported());
    let mut recent = recent_task_terminals.lock().await;
    if recent.len() >= MAX_RECENT_TASK_TERMINALS
        && !recent.contains_key(&request_id)
        && let Some(evicted) = recent.keys().next().copied()
    {
        recent.remove(&evicted);
    }
    recent.insert(
        request_id,
        RecentTaskTerminal {
            session_id,
            terminal,
        },
    );
}

fn ensure_task_capacity(total: usize, session: usize, duplicate: bool) -> anyhow::Result<()> {
    if duplicate || total >= MAX_PENDING_TASKS || session >= MAX_PENDING_TASKS_PER_SESSION {
        bail!("Agent 在途请求达到安全上限或 request_id 重复");
    }
    Ok(())
}

fn ensure_shell_capacity(total: usize, session: usize) -> anyhow::Result<()> {
    if total >= MAX_SHELL_SESSIONS || session >= MAX_SHELL_SESSIONS_PER_SESSION {
        bail!("持久 Shell 会话达到安全上限");
    }
    Ok(())
}

/// 展示分类复用真实资源表；其容量、会话边界和回收与执行路径保持一致。
async fn observed_request_shell(
    request: &RemoteRequest,
    shell_sessions: &Arc<Mutex<BTreeMap<ShellId, ShellRuntime>>>,
) -> Option<ShellKind> {
    match &request.operation {
        RemoteOperation::RunCommand { shell, .. } | RemoteOperation::OpenShell { shell } => {
            Some(operation_log::normalize_observed_shell(*shell))
        }
        RemoteOperation::RunShellCommand { shell_id, .. }
        | RemoteOperation::CloseShell { shell_id } => shell_sessions
            .lock()
            .await
            .get(shell_id)
            .filter(|runtime| {
                runtime.session_id == request.session_id && !runtime.session.is_closed()
            })
            .map(|runtime| operation_log::normalize_observed_shell(runtime.shell)),
        _ => None,
    }
}

async fn prune_closed_shells(shell_sessions: &Arc<Mutex<BTreeMap<ShellId, ShellRuntime>>>) {
    shell_sessions
        .lock()
        .await
        .retain(|_, runtime| !runtime.session.is_closed());
}

async fn remove_shell_runtime(
    shell_sessions: &Arc<Mutex<BTreeMap<ShellId, ShellRuntime>>>,
    shell_id: ShellId,
    expected: &ShellRuntime,
) {
    let mut sessions = shell_sessions.lock().await;
    if sessions
        .get(&shell_id)
        .is_some_and(|runtime| Arc::ptr_eq(&runtime.identity, &expected.identity))
    {
        sessions.remove(&shell_id);
    }
}

fn ensure_serial_capacity(total: usize, session: usize) -> anyhow::Result<()> {
    if total >= MAX_SERIAL_SESSIONS || session >= MAX_SERIAL_SESSIONS_PER_SESSION {
        bail!("串口会话达到安全上限");
    }
    Ok(())
}

async fn pending_interactive_shell(
    request: &RemoteRequest,
    shell_sessions: &Arc<Mutex<BTreeMap<ShellId, ShellRuntime>>>,
) -> Option<SystemInteractiveShellSession> {
    let RemoteOperation::RunShellCommand { shell_id, .. } = &request.operation else {
        return None;
    };
    shell_sessions
        .lock()
        .await
        .get(shell_id)
        .filter(|runtime| runtime.session_id == request.session_id)
        .map(|runtime| runtime.session.clone())
}

fn send_event(
    sender: &mpsc::UnboundedSender<WireMessage>,
    sequence: &AtomicU64,
    request: &RemoteRequest,
    payload: EventPayload,
) {
    let _ = sender.send(WireMessage::RemoteEvent(RemoteEvent {
        sequence: sequence.fetch_add(1, Ordering::Relaxed),
        session_id: request.session_id,
        request_id: Some(request.request_id),
        source: request.source,
        approval: if request.approval_id.is_some() {
            ApprovalState::Approved
        } else {
            ApprovalState::NotRequired
        },
        payload,
        occurred_at: Utc::now(),
    }));
}

#[allow(clippy::too_many_arguments)]
fn spawn_serial_reader(
    log_observer: Option<Arc<std::sync::Mutex<operation_log::LogObserver>>>,
    serial_session_id: SerialSessionId,
    session_id: SessionId,
    request_id: RequestId,
    source: remoteops_domain::EventSource,
    port: Arc<dyn AgentSerialPort>,
    transcript: Arc<Mutex<SerialTranscript>>,
    activity: Arc<Notify>,
    cancelled: Arc<AtomicBool>,
    serial_sessions: Arc<Mutex<BTreeMap<SerialSessionId, SerialRuntime>>>,
    sender: mpsc::UnboundedSender<WireMessage>,
    sequence: Arc<AtomicU64>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while !cancelled.load(Ordering::Acquire) && !sender.is_closed() {
            // 串口读取在阻塞线程执行，必须等已开始的有界读取返回后再释放句柄。
            // 直接 abort 此任务会留下仍持有设备的 blocking worker。
            let result = port.read(4096).await;
            if cancelled.load(Ordering::Acquire) || sender.is_closed() {
                break;
            }
            match result {
                Ok(bytes) if bytes.is_empty() => {
                    // 某些 Windows 串口驱动会立即返回空数据，避免空读忙等。
                    sleep(Duration::from_millis(20)).await;
                }
                Ok(bytes) => {
                    transcript
                        .lock()
                        .await
                        .push(SerialDirection::Receive, bytes.clone());
                    activity.notify_waiters();
                    let text = if let Some(observer) = &log_observer {
                        observer.lock().map_or_else(
                            |_| "[串口观察器不可用，内容已隐藏]".to_owned(),
                            |mut observer| {
                                observer
                                    .serial_output(session_id, serial_session_id, &bytes)
                                    .join("\n")
                            },
                        )
                    } else {
                        serial_output_for_remote_event(&bytes)
                    };
                    if text.is_empty() {
                        continue;
                    }
                    if sender
                        .send(WireMessage::RemoteEvent(RemoteEvent {
                            sequence: sequence.fetch_add(1, Ordering::Relaxed),
                            session_id,
                            request_id: Some(request_id),
                            source,
                            approval: ApprovalState::NotRequired,
                            payload: EventPayload::OutputChunk {
                                stderr: false,
                                text: format!("[serial:{serial_session_id}] {text}\n"),
                            },
                            occurred_at: Utc::now(),
                        }))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(error) => {
                    let _ = sender.send(WireMessage::RemoteEvent(RemoteEvent {
                        sequence: sequence.fetch_add(1, Ordering::Relaxed),
                        session_id,
                        request_id: Some(request_id),
                        source: remoteops_domain::EventSource::System,
                        approval: ApprovalState::NotRequired,
                        payload: EventPayload::OperationFailed {
                            code: "serial_read_failed".to_owned(),
                            message: format!("[serial:{serial_session_id}] {error}"),
                        },
                        occurred_at: Utc::now(),
                    }));
                    break;
                }
            }
        }
        cancelled.store(true, Ordering::Release);
        activity.notify_waiters();
        remove_serial_runtime(&serial_sessions, serial_session_id, &cancelled).await;
        if let Some(observer) = &log_observer {
            let tail = observer.lock().map_or_else(
                |_| Vec::new(),
                |mut observer| observer.close_serial(session_id, serial_session_id),
            );
            if !tail.is_empty() {
                let _ = sender.send(WireMessage::RemoteEvent(RemoteEvent {
                    sequence: sequence.fetch_add(1, Ordering::Relaxed),
                    session_id,
                    request_id: Some(request_id),
                    source,
                    approval: ApprovalState::NotRequired,
                    payload: EventPayload::OutputChunk {
                        stderr: false,
                        text: format!("[serial:{serial_session_id}] {}\n", tail.join("\n")),
                    },
                    occurred_at: Utc::now(),
                }));
            }
        }
    })
}

async fn remove_serial_runtime(
    serial_sessions: &Arc<Mutex<BTreeMap<SerialSessionId, SerialRuntime>>>,
    serial_session_id: SerialSessionId,
    expected: &Arc<AtomicBool>,
) {
    let mut sessions = serial_sessions.lock().await;
    if sessions
        .get(&serial_session_id)
        .is_some_and(|runtime| Arc::ptr_eq(&runtime.cancelled, expected))
    {
        sessions.remove(&serial_session_id);
    }
}

async fn close_serial_runtime(runtime: &SerialRuntime) -> bool {
    close_serial_runtime_with_timeout(runtime, SERIAL_CLOSE_GRACE_TIMEOUT).await
}

async fn close_serial_runtime_with_timeout(
    runtime: &SerialRuntime,
    grace_timeout: Duration,
) -> bool {
    runtime.cancelled.store(true, Ordering::Release);
    runtime.activity.notify_waiters();
    let reader = runtime.reader_task.lock().await.take();
    let Some(mut reader) = reader else {
        return false;
    };
    if timeout(grace_timeout, &mut reader).await.is_err() {
        warn!(
            port = %runtime.port_name,
            timeout_ms = grace_timeout.as_millis(),
            "串口读取任务关闭超时，已转交后台回收以避免阻塞 Agent 连接"
        );
        tokio::spawn(async move {
            let _ = reader.await;
        });
        return true;
    }
    false
}

fn validate_shell_binding(
    runtime_session_id: SessionId,
    runtime_shell: ShellKind,
    request_session_id: SessionId,
    request_shell: ShellKind,
) -> anyhow::Result<()> {
    if runtime_session_id != request_session_id {
        bail!("持久 Shell 不属于指定 session_id");
    }
    if runtime_shell != request_shell {
        bail!("持久 Shell 类型与请求中绑定的 Shell 类型不匹配");
    }
    Ok(())
}

fn serial_output_for_remote_event(bytes: &[u8]) -> String {
    std::str::from_utf8(bytes).map_or_else(
        |_| format!("[binary serial output: {} bytes]", bytes.len()),
        remoteops_serial::redact_serial_text,
    )
}

#[cfg(all(test, windows))]
async fn detect_environment_profile(device: &SystemDevice) -> EnvironmentProfile {
    detect_environment_profile_inner(device, true, AgentCapabilityPolicy::default()).await
}

fn startup_timing(sender: Option<&AgentEventSink>, phase: &str, started: Instant) {
    emit_agent_event(
        sender,
        AgentEvent::OperationLog(AgentOperationLog {
            repetition: None,
            request_id: None,
            occurred_at: Utc::now(),
            level: AgentLogLevel::Info,
            message: format!(
                "startup_phase={phase} elapsed_ms={}",
                started.elapsed().as_millis()
            ),
        }),
    );
}

async fn detect_environment_profile_inner(
    device: &SystemDevice,
    versions: bool,
    policy: AgentCapabilityPolicy,
) -> EnvironmentProfile {
    let available_shells = device.available_shells().await.unwrap_or_default();
    let shells = [
        ShellKind::Cmd,
        ShellKind::WindowsPowerShell,
        ShellKind::PowerShell,
        ShellKind::System,
    ]
    .into_iter()
    .map(|kind| {
        let name = match kind {
            ShellKind::Cmd | ShellKind::System => "cmd",
            ShellKind::WindowsPowerShell => "windows_power_shell",
            ShellKind::PowerShell => "power_shell",
        };
        let available = available_shells.contains(&kind) && policy.allows(name);
        ShellProfile {
            kind,
            available,
            executable: available.then(|| shell_executable(kind).to_owned()),
            version: (available && versions)
                .then(|| shell_version(kind))
                .flatten(),
        }
    })
    .collect();
    let ssh_available = policy.allows("ssh");
    let keyscan_available = policy.allows("ssh") && device.has_ssh_scanner();

    EnvironmentProfile {
        schema_version: remoteops_domain::ENVIRONMENT_PROFILE_SCHEMA_VERSION,
        collected_at: Utc::now(),
        refreshed_at: Utc::now(),
        agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        os_family: std::env::consts::OS.to_owned(),
        os_version: versions.then(operating_system_version).flatten(),
        architecture: std::env::consts::ARCH.to_owned(),
        elevated: versions.then(detect_elevated).flatten(),
        shells,
        tools: {
            #[allow(unused_mut)]
            let mut tools = ssh_tool_profiles(
                ssh_available,
                ssh_available.then(|| "native_russh".to_owned()),
                false,
                keyscan_available,
            );
            #[cfg(target_os = "linux")]
            for name in ["systemctl", "journalctl", "apt-get", "dnf"] {
                tools.push(ToolProfile {
                    name: name.to_owned(),
                    available: command_exists(name)
                        && (name != "systemctl" || Path::new("/run/systemd/system").is_dir()),
                    version: None,
                });
            }
            tools
        },
    }
}

fn ssh_tool_profiles(
    system_available: bool,
    system_version: Option<String>,
    bundled_plink: bool,
    keyscan_available: bool,
) -> Vec<ToolProfile> {
    let mut tools = vec![
        ToolProfile {
            name: "ssh".into(),
            available: system_available,
            version: if system_available {
                system_version
            } else {
                None
            },
        },
        ToolProfile {
            name: "ssh-keyscan".into(),
            available: keyscan_available,
            version: None,
        },
    ];
    if bundled_plink {
        tools.push(ToolProfile {
            name: "plink".into(),
            available: true,
            version: None,
        });
    }
    tools
}

fn capabilities_from_environment(
    environment: &EnvironmentProfile,
    visual_ready: bool,
) -> CapabilitySet {
    let mut capabilities = vec![
        Capability::PortProbe,
        Capability::TcpExchange,
        Capability::TcpForward,
        Capability::FileTransfer,
        Capability::Serial,
        Capability::SystemOperations,
    ];
    for shell in environment.shells.iter().filter(|shell| shell.available) {
        match shell.kind {
            ShellKind::Cmd | ShellKind::System => capabilities.push(Capability::Cmd),
            ShellKind::WindowsPowerShell => capabilities.push(Capability::WindowsPowerShell),
            ShellKind::PowerShell => capabilities.push(Capability::PowerShell),
        }
    }
    if environment
        .tools
        .iter()
        .any(|tool| matches!(tool.name.as_str(), "ssh" | "plink") && tool.available)
    {
        capabilities.push(Capability::Ssh);
    }
    if visual_ready {
        capabilities.push(Capability::Visual);
    }
    CapabilitySet::new(capabilities)
}

fn shell_executable(kind: ShellKind) -> &'static str {
    match kind {
        ShellKind::Cmd => "cmd.exe",
        ShellKind::WindowsPowerShell => "powershell.exe",
        ShellKind::PowerShell => {
            if cfg!(windows) {
                "pwsh.exe"
            } else {
                "pwsh"
            }
        }
        ShellKind::System => {
            if cfg!(windows) {
                "cmd.exe"
            } else {
                "/bin/sh"
            }
        }
    }
}

fn resolve_windows_system_executable(relative: &str, fallback: &str) -> std::ffi::OsString {
    if cfg!(windows)
        && let Some(system_root) = std::env::var_os("SystemRoot")
    {
        let candidate = PathBuf::from(system_root).join(relative);
        if candidate.is_file() {
            return candidate.into_os_string();
        }
    }
    std::ffi::OsString::from(fallback)
}

fn shell_version(kind: ShellKind) -> Option<String> {
    match kind {
        ShellKind::Cmd => windows_cmd_version(),
        ShellKind::WindowsPowerShell => command_summary_line(
            resolve_windows_system_executable(
                r"System32\WindowsPowerShell\v1.0\powershell.exe",
                "powershell.exe",
            ),
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$PSVersionTable.PSVersion.ToString()",
            ],
        ),
        ShellKind::PowerShell => command_summary_line(
            if cfg!(windows) { "pwsh.exe" } else { "pwsh" },
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$PSVersionTable.PSVersion.ToString()",
            ],
        ),
        ShellKind::System => operating_system_version(),
    }
}

fn operating_system_version() -> Option<String> {
    if cfg!(windows) {
        windows_cmd_version()
    } else {
        fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|text| {
                text.lines().find_map(|line| {
                    line.strip_prefix("PRETTY_NAME=")
                        .map(|value| value.trim_matches('"').to_owned())
                })
            })
            .or_else(|| command_summary_line("uname", &["-sr"]))
    }
}

fn windows_cmd_version() -> Option<String> {
    command_summary_line_utf16_le(
        resolve_windows_system_executable(r"System32\cmd.exe", "cmd.exe"),
        &["/d", "/u", "/c", "ver"],
    )
}

fn command_summary_line(
    executable: impl AsRef<std::ffi::OsStr>,
    arguments: &[&str],
) -> Option<String> {
    let output = background_command(executable)
        .args(arguments)
        .output()
        .ok()?;
    let bytes = if output.stdout.is_empty() {
        output.stderr
    } else {
        output.stdout
    };
    let text = String::from_utf8(bytes).ok()?;
    summary_line(&text)
}

fn command_summary_line_utf16_le(
    executable: impl AsRef<std::ffi::OsStr>,
    arguments: &[&str],
) -> Option<String> {
    let output = background_command(executable)
        .args(arguments)
        .output()
        .ok()?;
    let bytes = if output.stdout.is_empty() {
        output.stderr
    } else {
        output.stdout
    };
    if bytes.len() % 2 != 0 {
        return None;
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
        .collect::<Vec<_>>();
    let text = String::from_utf16(&units).ok()?;
    summary_line(&text)
}

fn summary_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(256).collect())
}

fn detect_elevated() -> Option<bool> {
    if cfg!(windows) {
        let output = background_command(resolve_windows_system_executable(
            r"System32\whoami.exe",
            "whoami.exe",
        ))
        .args(["/groups", "/fo", "csv", "/nh"])
        .output()
        .ok()?;
        let groups = String::from_utf8_lossy(&output.stdout);
        Some(groups.contains("S-1-16-12288") || groups.contains("S-1-16-16384"))
    } else {
        command_summary_line("id", &["-u"]).map(|user_id| user_id == "0")
    }
}

#[cfg(target_os = "linux")]
fn command_exists(executable: &str) -> bool {
    background_command("which")
        .arg(executable)
        .output()
        .is_ok_and(|output| output.status.success())
}

/// 创建不会在 Windows GUI 旁弹出控制台窗口的后台命令。
fn background_command(executable: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let mut command = std::process::Command::new(executable);
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new(executable)
    }
}

fn default_transfer_root() -> PathBuf {
    default_agent_data_root().join("transfers")
}

fn default_state_file() -> PathBuf {
    #[cfg(windows)]
    {
        let legacy_path = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .map(|path| path.join("RemoteOps").join("agent-state.json"));
        if let Some(path) = legacy_path.filter(|path| path.is_file()) {
            return path;
        }
        default_agent_data_root().join("agent-state.json")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_STATE_HOME")
            .map_or_else(
                || {
                    std::env::var_os("HOME").map_or_else(
                        || std::env::temp_dir().join("RemoteOps"),
                        |home| {
                            PathBuf::from(home)
                                .join(".local")
                                .join("state")
                                .join("RemoteOps")
                        },
                    )
                },
                |path| PathBuf::from(path).join("RemoteOps"),
            )
            .join("agent-state.json")
    }
}

fn default_agent_data_root() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join("RemoteOps")
    }
    #[cfg(not(windows))]
    {
        // Keep CLI runs user-writable while allowing the packaged service to
        // override this with /var/lib/remoteops through its config file.
        std::env::var_os("XDG_DATA_HOME").map_or_else(
            || {
                std::env::var_os("HOME").map_or_else(
                    || std::env::temp_dir().join("RemoteOps"),
                    |home| {
                        PathBuf::from(home)
                            .join(".local")
                            .join("share")
                            .join("RemoteOps")
                    },
                )
            },
            |path| PathBuf::from(path).join("RemoteOps"),
        )
    }
}

/// 验证受管模式的部署凭据，不返回或记录秘密。
/// # Errors
/// 凭据缺失、格式错误或 Unix 权限过宽时失败；Windows ACL 由受控部署流程保证。
pub fn validate_managed_enrollment(
    config: &AgentConfig,
    mode: remoteops_protocol::PairingMode,
) -> anyhow::Result<()> {
    load_managed_enrollment(config, mode).map(|_| ())
}

fn load_managed_enrollment(
    config: &AgentConfig,
    mode: remoteops_protocol::PairingMode,
) -> anyhow::Result<Option<remoteops_protocol::ManagedAgentEnrollment>> {
    if !mode.uses_managed_enrollment() {
        return Ok(None);
    }
    let path = config
        .managed_enrollment_file
        .as_deref()
        .context("受管模式必须配置 managed_enrollment_file")?;
    let metadata = fs::symlink_metadata(path).context("无法读取受管部署凭据文件")?;
    if !metadata.file_type().is_file() || metadata.len() > 16 * 1024 {
        bail!("受管部署凭据必须是受保护的小型普通文件");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            bail!("受管部署凭据文件不得允许组或其他用户访问");
        }
    }
    let contents = zeroize::Zeroizing::new(fs::read(path).context("无法读取受管部署凭据")?);
    let enrollment: remoteops_protocol::ManagedAgentEnrollment =
        serde_json::from_slice(&contents).map_err(|_| anyhow!("受管部署凭据文件格式无效"))?;
    if enrollment.target_id.is_empty()
        || enrollment.target_id.len() > 128
        || enrollment.token.len() < 32
        || enrollment.token.len() > 4096
    {
        bail!("受管部署凭据无效");
    }
    Ok(Some(enrollment))
}

// 锁独立文件而不是可被原子替换的状态文件，确保整个运行期间只有一个凭据写入者。
fn lock_agent_state(path: &Path) -> anyhow::Result<std::fs::File> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("无法创建 Agent 状态目录 {}", parent.display()))?;
    }
    let mut lock_name = path.as_os_str().to_os_string();
    lock_name.push(".lock");
    let lock_path = PathBuf::from(lock_name);
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(&lock_path)
        .with_context(|| format!("无法打开 Agent 状态锁 {}", lock_path.display()))?;
    lock.try_lock().with_context(|| {
        format!(
            "无法独占 Agent 身份状态，同一状态文件只允许一个 Agent 运行：{}",
            path.display()
        )
    })?;
    // 退出只释放内核锁；保留锁文件，避免删除后出现两个不同文件的并行锁。
    Ok(lock)
}

#[cfg(test)]
fn load_agent_state(
    path: &std::path::Path,
    requested_instance_id: Option<AgentInstanceId>,
) -> anyhow::Result<AgentState> {
    load_agent_state_for_mode(
        path,
        requested_instance_id,
        remoteops_protocol::PairingMode::AutoPerBoot,
    )
}

fn load_agent_state_for_mode(
    path: &std::path::Path,
    requested_instance_id: Option<AgentInstanceId>,
    mode: remoteops_protocol::PairingMode,
) -> anyhow::Result<AgentState> {
    if let Ok(contents) = std::fs::read_to_string(path) {
        let state: AgentState = serde_json::from_str(&contents)
            .with_context(|| format!("Agent 状态文件格式无效：{}", path.display()))?;
        if mode.uses_managed_enrollment()
            && requested_instance_id.is_some_and(|requested| requested != state.agent_instance_id)
        {
            bail!("受管 Agent 不允许覆盖已有安装身份");
        }
        if requested_instance_id.is_none_or(|requested| requested == state.agent_instance_id) {
            if state
                .resume_token
                .as_deref()
                .is_some_and(|token| !token.trim().is_empty())
            {
                return Ok(state);
            }
            if state
                .registration_completed
                .unwrap_or(state.resume_token.is_some())
            {
                bail!(
                    "Agent 已完成登记但恢复令牌丢失，拒绝免认证恢复：{}",
                    path.display()
                );
            }
            if mode.uses_managed_enrollment() {
                // 高熵部署凭据由 Relay 独立认证；初始登记重试必须使用已落盘的准确身份。
                // 已完成登记的令牌丢失已在上方失败关闭，不允许借部署凭据降级恢复。
                return Ok(state);
            }
            if requested_instance_id.is_some() {
                bail!(
                    "固定 Agent 实例的首次登记尚未完成且缺少恢复令牌，无法安全恢复：{}",
                    path.display()
                );
            }
            // 上次首次登记未取得凭据，不复用可能已在 Relay 留存的身份。
        }
    } else if path.exists() {
        bail!("无法读取 Agent 状态文件：{}", path.display());
    }
    let state = AgentState {
        agent_instance_id: requested_instance_id.unwrap_or_default(),
        resume_token: None,
        registration_completed: Some(false),
    };
    persist_agent_state(path, &state)?;
    Ok(state)
}

// 最终确认只能在恢复令牌可靠落盘后发送，避免 Relay 撤销旧令牌时本地仍只保存旧值。
async fn commit_agent_registration<S>(
    stream: &mut S,
    agent_instance_id: AgentInstanceId,
    welcome: &remoteops_protocol::AgentWelcome,
    resume_token_state: &Mutex<Option<String>>,
    state_file: &Path,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_frame(
        stream,
        &WireMessage::AgentWelcomeAck(AgentWelcomeAck {
            connection_generation: welcome.connection_generation,
        }),
    )
    .await?;
    match timeout(
        AGENT_HANDSHAKE_TIMEOUT,
        read_frame::<WireMessage, _>(stream),
    )
    .await
    .context("等待 Relay 恢复令牌确认超时")??
    {
        WireMessage::AgentResumeCommitted(committed)
            if committed.connection_generation == welcome.connection_generation =>
        {
            persist_agent_state(
                state_file,
                &AgentState {
                    agent_instance_id,
                    resume_token: Some(welcome.resume_token.clone()),
                    registration_completed: Some(true),
                },
            )
            .context("无法持久化 Agent 恢复令牌")?;
            *resume_token_state.lock().await = Some(welcome.resume_token.clone());
            write_frame(
                stream,
                &WireMessage::AgentResumeCommitAck(AgentResumeCommitAck {
                    connection_generation: welcome.connection_generation,
                }),
            )
            .await?;
            Ok(())
        }
        WireMessage::Error { code, message, .. } => {
            bail!("{code}: {}", redact_diagnostic(&message))
        }
        other => bail!(
            "Relay 返回了意外的恢复令牌确认消息：{}",
            redact_diagnostic(&format!("{other:?}"))
        ),
    }
}

fn persist_agent_state(path: &std::path::Path, state: &AgentState) -> anyhow::Result<()> {
    let parent = path.parent().context("Agent 状态文件路径缺少父目录")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("无法创建 Agent 状态目录 {}", parent.display()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("无法创建 Agent 状态临时文件：{}", parent.display()))?;
    let contents = serde_json::to_vec_pretty(&state)?;
    temporary.write_all(&contents)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(temporary.path(), std::fs::Permissions::from_mode(0o600))?;
    }
    // persist 原子替换既有文件，失败时保留原状态并自动清理临时文件。
    temporary
        .persist(path)
        .with_context(|| format!("无法提交 Agent 状态文件 {}", path.display()))?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

async fn close_agent_resources(
    shell_sessions: &Arc<Mutex<BTreeMap<ShellId, ShellRuntime>>>,
    serial_sessions: &Arc<Mutex<BTreeMap<SerialSessionId, SerialRuntime>>>,
) {
    let shells = {
        let mut sessions = shell_sessions.lock().await;
        std::mem::take(&mut *sessions)
            .into_values()
            .map(|runtime| runtime.session)
            .collect::<Vec<_>>()
    };
    let serials = {
        let mut sessions = serial_sessions.lock().await;
        std::mem::take(&mut *sessions)
            .into_values()
            .collect::<Vec<_>>()
    };
    for runtime in &serials {
        runtime.cancelled.store(true, Ordering::Release);
        runtime.activity.notify_waiters();
    }
    for shell in shells {
        let _ = shell.close().await;
    }
    for runtime in serials {
        close_serial_runtime(&runtime).await;
    }
}

async fn close_file_uploads(
    file_uploads: &Arc<Mutex<BTreeMap<FileTransferId, FileUploadRuntime>>>,
) {
    let uploads = {
        let mut uploads = file_uploads.lock().await;
        std::mem::take(&mut *uploads)
            .into_values()
            .map(|runtime| runtime.upload)
            .collect::<Vec<_>>()
    };
    for upload in uploads {
        if let Err(error) = upload.abort().await {
            warn!(error = %error, "清理未完成文件上传失败");
        }
    }
}

async fn close_file_uploads_for_session(
    file_uploads: &Arc<Mutex<BTreeMap<FileTransferId, FileUploadRuntime>>>,
    session_id: SessionId,
) {
    let uploads = {
        let mut uploads = file_uploads.lock().await;
        let transfer_ids = uploads
            .iter()
            .filter_map(|(transfer_id, runtime)| {
                (runtime.session_id == session_id).then_some(*transfer_id)
            })
            .collect::<Vec<_>>();
        transfer_ids
            .into_iter()
            .filter_map(|transfer_id| uploads.remove(&transfer_id))
            .map(|runtime| runtime.upload)
            .collect::<Vec<_>>()
    };
    for upload in uploads {
        if let Err(error) = upload.abort().await {
            warn!(error = %error, %session_id, "清理会话未完成文件上传失败");
        }
    }
}

async fn close_session_resources(
    shell_sessions: &Arc<Mutex<BTreeMap<ShellId, ShellRuntime>>>,
    serial_sessions: &Arc<Mutex<BTreeMap<SerialSessionId, SerialRuntime>>>,
    session_id: SessionId,
) {
    close_owned_resources(shell_sessions, serial_sessions, session_id, None).await;
}

async fn close_owned_resources(
    shell_sessions: &Arc<Mutex<BTreeMap<ShellId, ShellRuntime>>>,
    serial_sessions: &Arc<Mutex<BTreeMap<SerialSessionId, SerialRuntime>>>,
    session_id: SessionId,
    binding: Option<&str>,
) {
    let shells = {
        let mut sessions = shell_sessions.lock().await;
        let ids = sessions
            .iter()
            .filter_map(|(id, runtime)| {
                (runtime.session_id == session_id
                    && binding.is_none_or(|token| token == runtime.owner_binding))
                .then_some(*id)
            })
            .collect::<Vec<_>>();
        ids.into_iter()
            .filter_map(|id| sessions.remove(&id))
            .map(|runtime| runtime.session)
            .collect::<Vec<_>>()
    };
    let serials = {
        let mut sessions = serial_sessions.lock().await;
        let ids = sessions
            .iter()
            .filter_map(|(id, runtime)| {
                (runtime.session_id == session_id
                    && binding.is_none_or(|token| token == runtime.owner_binding))
                .then_some(*id)
            })
            .collect::<Vec<_>>();
        ids.into_iter()
            .filter_map(|id| sessions.remove(&id))
            .collect::<Vec<_>>()
    };
    for runtime in &serials {
        runtime.cancelled.store(true, Ordering::Release);
        runtime.activity.notify_waiters();
    }
    for shell in shells {
        let _ = shell.close().await;
    }
    for runtime in serials {
        close_serial_runtime(&runtime).await;
    }
}

fn print_agent_event(event: &AgentEvent) {
    match event {
        AgentEvent::Started {
            agent_instance_id,
            relay,
            transfer_root,
            ..
        } => {
            println!("RemoteOps Agent 已启动");
            println!("Agent GUID：{agent_instance_id}");
            println!("目标 Relay：{relay}");
            println!("文件交换目录：{}", transfer_root.display());
            println!("按 Ctrl+C 可随时停止远程协助");
        }
        AgentEvent::Connecting => println!("正在连接 Relay…"),
        AgentEvent::Registered { latest_update, .. } => {
            println!("Relay 已连接，受管目标等待门户邀请");
            if let Some(latest) = latest_update {
                println!("发现新版本：可更新至 v{latest}");
            }
        }
        AgentEvent::Connected {
            pairing_code,
            lease_expires_at,
            latest_update,
        } => {
            println!("Relay 已连接");
            println!("控制码：{pairing_code}");
            println!("控制码租约到期时间：{}", lease_expires_at.to_rfc3339());
            if let Some(latest) = latest_update {
                println!("发现新版本：可更新至 v{latest}");
            }
        }
        AgentEvent::LeaseRenewed { lease_expires_at } => {
            println!(
                "连接租约已续期，到期时间：{}",
                lease_expires_at.to_rfc3339()
            );
        }
        AgentEvent::ControllerCountChanged { active_connections } => {
            if *active_connections > 0 {
                println!("工程师已连接");
            } else {
                println!("等待工程师连接");
            }
        }
        AgentEvent::ControllerBindingsChanged { bindings } => {
            for binding in bindings {
                println!(
                    "Controller {:?} Owner={} 权限={:?} Agent本地FullAccess授权={}",
                    binding.controller_kind,
                    binding.owner_id,
                    binding.permission_mode,
                    binding.full_access_authorized_locally
                );
            }
        }
        AgentEvent::ConnectionEpoch(_)
        | AgentEvent::OperationStateChanged { .. }
        | AgentEvent::OperationPresentation { .. }
        | AgentEvent::OperationOutputUpdate { .. }
        | AgentEvent::OperationContext { .. } => {}
        AgentEvent::ScopedOperation { event, .. } => print_agent_event(event),
        AgentEvent::ControlStatePending(_) => println!("正在同步现场控制权限"),
        AgentEvent::ControlStateResult(result) => println!(
            "控制状态确认：{}",
            result.error.as_deref().unwrap_or("成功")
        ),
        AgentEvent::OperationLog(log) => {
            println!("{}：{}", log.occurred_at.to_rfc3339(), log.message);
        }
        AgentEvent::Reconnecting {
            message,
            retry_seconds,
        } => println!(
            "{}，将在 {retry_seconds} 秒后重试",
            redact_diagnostic(message)
        ),
        AgentEvent::Stopped => println!("RemoteOps Agent 已停止"),
        AgentEvent::Failed { message } => {
            eprintln!("RemoteOps Agent 启动失败：{}", redact_diagnostic(message));
        }
    }
    let _ = std::io::stdout().flush();
}

#[cfg(test)]
mod tests {
    #[test]
    fn embedded_plink_reports_ssh_capability_without_inventing_openssh_presence() {
        let mut environment = remoteops_domain::EnvironmentProfile::empty();
        environment.tools =
            super::ssh_tool_profiles(false, Some("must-not-report".into()), true, false);
        let openssh = environment
            .tools
            .iter()
            .find(|tool| tool.name == "ssh")
            .unwrap();
        assert!(!openssh.available);
        assert_eq!(openssh.version, None);
        assert!(
            environment
                .tools
                .iter()
                .any(|tool| tool.name == "plink" && tool.available)
        );
        assert!(
            !environment
                .tools
                .iter()
                .any(|tool| tool.name == "ssh-keyscan" && tool.available)
        );
        assert!(
            super::capabilities_from_environment(&environment, false)
                .contains(remoteops_domain::Capability::Ssh)
        );
        environment.tools = super::ssh_tool_profiles(false, None, false, false);
        assert!(
            !super::capabilities_from_environment(&environment, false)
                .contains(remoteops_domain::Capability::Ssh)
        );
    }

    #[test]
    fn visual_capability_requires_successful_provider_initialization() {
        let environment = remoteops_domain::EnvironmentProfile::empty();
        assert!(
            !super::capabilities_from_environment(&environment, false)
                .contains(remoteops_domain::Capability::Visual)
        );
        assert!(
            super::capabilities_from_environment(&environment, true)
                .contains(remoteops_domain::Capability::Visual)
        );
    }
    use std::time::{SystemTime, UNIX_EPOCH};

    use remoteops_domain::{
        AccessCode, ApprovalId, ControllerInstanceId, ControllerOwnerId, EventSource,
        PermissionMode, SessionId,
    };
    use remoteops_protocol::{AgentResumeCommitted, AgentWelcome, ControllerKind};
    use tokio::{sync::Barrier, time::timeout};

    use super::*;

    fn test_owner_id() -> ControllerOwnerId {
        "00000000-0000-0000-0000-000000000001"
            .parse()
            .expect("测试 Owner ID 应有效")
    }

    fn test_state_file(name: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应有效")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "remoteops-agent-state-{name}-{}-{nonce}.json",
            std::process::id()
        ))
    }

    async fn execute_test_file_operation(
        device: &SystemDevice,
        file_uploads: &Arc<Mutex<BTreeMap<FileTransferId, FileUploadRuntime>>>,
        session_id: SessionId,
        operation: RemoteOperation,
        payload_base64: Option<String>,
    ) -> anyhow::Result<RemoteResponse> {
        let request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Ai,
            operation,
            approval_id: None,
            payload_base64,
        };
        let (sender, _receiver) = mpsc::unbounded_channel();
        let runtime_state = RequestRuntimeState {
            protocol_version: PROTOCOL_VERSION,
            desktop_close: None,
            binding_token: String::new(),
            log_observer: None,
            file_commit: FileCommitControl::default(),
            shell_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            serial_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            file_uploads: Arc::clone(file_uploads),
            used_credential_envelopes: Arc::new(Mutex::new(BTreeSet::new())),
            visual_provider: default_visual_provider(),
            boundary: Arc::new(runtime::RuntimeBoundary::default()),
        };
        let agent_instance_id = AgentInstanceId::new();
        let credential_encryption = CredentialEncryptionKeyPair::generate();
        execute_operation(
            device,
            device,
            &request,
            &runtime_state,
            agent_instance_id,
            &credential_encryption,
            &sender,
            &Arc::new(AtomicU64::new(1)),
        )
        .await
    }

    #[test]
    fn zero_argument_start_has_no_private_relay_default() {
        let args = Args::try_parse_from(["remoteops-agent"]).expect("零参数启动应能解析");
        assert!(args.relay.is_none());
        assert!(args.server_name.is_none());
        assert!(args.ca_cert.is_none());
    }

    #[test]
    fn server_name_is_inferred_from_relay_address() {
        let config = AgentConfig {
            relay: "relay.example.com:7443".to_owned(),
            ..AgentConfig::default()
        }
        .normalize_and_validate()
        .expect("应从 Relay 地址推导服务名");
        assert_eq!(config.server_name, "relay.example.com");
    }

    #[test]
    fn explicit_certificate_remains_supported() {
        let args = Args::try_parse_from(["remoteops-agent", "--ca-cert", "relay-cert.pem"])
            .expect("显式证书参数应能解析");
        assert_eq!(args.ca_cert, Some(PathBuf::from("relay-cert.pem")));
    }

    #[test]
    fn portable_config_is_preferred_and_legacy_config_remains_compatible() {
        let root = test_state_file("config-path-selection").with_extension("dir");
        let portable = root.join("portable-agent-config.json");
        let legacy = root.join("legacy-agent-config.json");
        fs::create_dir_all(&root).expect("应创建测试目录");
        fs::write(&legacy, b"{}").expect("应写入旧版配置");

        assert_eq!(
            select_agent_config_path(portable.clone(), legacy.clone()),
            legacy
        );

        fs::write(&portable, b"{}").expect("应写入便携配置");
        assert_eq!(
            select_agent_config_path(portable.clone(), legacy.clone()),
            portable
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn agent_config_round_trip_preserves_and_normalizes_tls_fingerprint() {
        let config_file = test_state_file("config-round-trip");
        let compact_fingerprint =
            "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
        let config = AgentConfig {
            relay: "relay.example.com:7443".to_owned(),
            tls_fingerprint: Some(compact_fingerprint.to_owned()),
            ..AgentConfig::default()
        };

        config.save_file(&config_file).expect("应保存 Agent 配置");
        let loaded = AgentConfig::load_file(Some(&config_file))
            .expect("应读取 Agent 配置")
            .normalize_and_validate()
            .expect("应规范化 Agent 配置");

        assert_eq!(loaded.server_name, "relay.example.com");
        assert_eq!(
            loaded.tls_fingerprint.as_deref(),
            Some(
                "00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF"
            )
        );
        let _ = fs::remove_file(config_file);
    }

    #[test]
    fn resource_capacity_guards_enforce_global_and_session_limits() {
        assert!(ensure_task_capacity(0, 0, false).is_ok());
        assert!(ensure_task_capacity(MAX_PENDING_TASKS, 0, false).is_err());
        assert!(ensure_task_capacity(0, MAX_PENDING_TASKS_PER_SESSION, false).is_err());
        assert!(ensure_task_capacity(0, 0, true).is_err());

        assert!(ensure_shell_capacity(0, 0).is_ok());
        assert!(ensure_shell_capacity(MAX_SHELL_SESSIONS, 0).is_err());
        assert!(ensure_shell_capacity(0, MAX_SHELL_SESSIONS_PER_SESSION).is_err());

        assert!(ensure_serial_capacity(0, 0).is_ok());
        assert!(ensure_serial_capacity(MAX_SERIAL_SESSIONS, 0).is_err());
        assert!(ensure_serial_capacity(0, MAX_SERIAL_SESSIONS_PER_SESSION).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_version_probe_returns_valid_utf8() {
        let version = windows_cmd_version().expect("Windows 版本探测应成功");

        assert!(version.contains("Microsoft Windows"));
        assert!(!version.contains('\u{fffd}'));
    }

    #[cfg(windows)]
    #[test]
    fn windows_probe_process_has_no_console_window() {
        let script = r#"Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class NativeMethods { [DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow(); }'; if ([NativeMethods]::GetConsoleWindow() -eq [IntPtr]::Zero) { Write-Output 'NO_CONSOLE' } else { exit 1 }"#;
        let output = background_command("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                script,
            ])
            .output()
            .expect("后台探测命令应启动成功");

        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("NO_CONSOLE"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_environment_profile_returns_valid_utf8() {
        let transfer_root = test_state_file("environment-profile").with_extension("transfer");
        let device = SystemDevice::with_transfer_root(&transfer_root).expect("应创建测试传输目录");
        let environment = detect_environment_profile(&device).await;
        let environment_json = serde_json::to_string(&environment).expect("环境画像应可序列化");
        let _ = fs::remove_dir_all(&transfer_root);

        assert!(environment_json.contains("Microsoft Windows"));
        assert!(!environment_json.contains('\u{fffd}'));
    }

    #[test]
    fn managed_mode_requires_a_separate_valid_credential_file() {
        let directory = tempfile::tempdir().unwrap();
        let credential = directory.path().join("enrollment.json");
        let mut config = AgentConfig::default();
        assert!(
            validate_managed_enrollment(&config, remoteops_protocol::PairingMode::ManagedOnDemand)
                .is_err()
        );
        let contents = serde_json::json!({ "target_id": "test-target", "token": "nonproduction-test-secret-32-characters" });
        fs::write(&credential, serde_json::to_vec(&contents).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&credential, fs::Permissions::from_mode(0o600)).unwrap();
        }
        config.managed_enrollment_file = Some(credential.clone());
        let enrollment =
            load_managed_enrollment(&config, remoteops_protocol::PairingMode::ManagedOnDemand)
                .unwrap()
                .unwrap();
        assert_eq!(enrollment.target_id, "test-target");
        let ordinary_config = directory.path().join("agent-config.json");
        config.save_file(&ordinary_config).unwrap();
        let serialized = fs::read_to_string(ordinary_config).unwrap();
        assert!(!serialized.contains("nonproduction-test-secret"));
        fs::write(
            &credential,
            br#"{"target_id":"test-target","token":{"secret":"do-not-echo"}}"#,
        )
        .unwrap();
        let error =
            validate_managed_enrollment(&config, remoteops_protocol::PairingMode::ManagedOnDemand)
                .unwrap_err();
        assert!(!format!("{error:#}").contains("do-not-echo"));
    }

    #[test]
    fn agent_state_lock_excludes_same_path_and_releases_on_drop() {
        let directory = tempfile::tempdir().unwrap();
        let state_file = directory.path().join("agent-state.json");
        let first = lock_agent_state(&state_file).expect("首次运行应取得状态锁");
        let error = lock_agent_state(&state_file).expect_err("相同状态路径不能同时运行");
        assert!(
            error
                .to_string()
                .contains("同一状态文件只允许一个 Agent 运行")
        );
        let lock_file = directory.path().join("agent-state.json.lock");
        assert!(lock_file.is_file());
        drop(first);
        assert!(lock_file.is_file(), "释放锁后不得删除锁文件");
        let _next = lock_agent_state(&state_file).expect("上一实例退出后应重新取得状态锁");
    }

    #[test]
    fn agent_state_locks_for_different_paths_are_independent() {
        let directory = tempfile::tempdir().unwrap();
        let _first = lock_agent_state(&directory.path().join("agent-state.json")).unwrap();
        let _second = lock_agent_state(&directory.path().join("agent-state.other")).unwrap();
        assert!(directory.path().join("agent-state.json.lock").is_file());
        assert!(directory.path().join("agent-state.other.lock").is_file());
    }

    #[test]
    fn agent_identity_and_resume_token_survive_process_restart() {
        let state_file = test_state_file("restart");
        let first = load_agent_state(&state_file, None).expect("首次启动应创建 Agent 状态");
        assert!(first.resume_token.is_none());
        let resume_token = "relay-confirmed-resume-token".to_owned();
        persist_agent_state(
            &state_file,
            &AgentState {
                agent_instance_id: first.agent_instance_id,
                resume_token: Some(resume_token.clone()),
                registration_completed: Some(true),
            },
        )
        .expect("应持久化恢复令牌");

        let second = load_agent_state(&state_file, None).expect("重启应读取 Agent 状态");
        assert_eq!(second.agent_instance_id, first.agent_instance_id);
        assert_eq!(second.resume_token.as_deref(), Some(resume_token.as_str()));
        let _ = std::fs::remove_file(state_file);
    }

    #[test]
    fn incomplete_registration_rotates_identity_on_next_startup() {
        let state_file = test_state_file("incomplete-registration");
        let first = load_agent_state(&state_file, None).expect("首次启动应创建身份");
        let second = load_agent_state(&state_file, None).expect("下次启动应创建新身份");
        assert_ne!(first.agent_instance_id, second.agent_instance_id);
        assert_eq!(second.registration_completed, Some(false));
        let contents = fs::read_to_string(&state_file).unwrap();
        assert!(!contents.contains("boot_id"));
        let _ = fs::remove_file(state_file);
    }

    #[test]
    fn managed_initial_registration_preserves_durable_identity_after_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("agent-state.json");
        let mode = remoteops_protocol::PairingMode::ManagedOnDemand;
        let first = load_agent_state_for_mode(&path, None, mode).unwrap();
        assert!(path.is_file(), "首次 Hello 前身份必须已落盘");
        assert_eq!(first.registration_completed, Some(false));
        let second = load_agent_state_for_mode(&path, None, mode).unwrap();
        assert_eq!(first.agent_instance_id, second.agent_instance_id);
        assert!(second.resume_token.is_none());
        assert!(load_agent_state_for_mode(&path, Some(AgentInstanceId::new()), mode).is_err());
        persist_agent_state(
            &path,
            &AgentState {
                agent_instance_id: first.agent_instance_id,
                resume_token: None,
                registration_completed: Some(true),
            },
        )
        .unwrap();
        let error = load_agent_state_for_mode(&path, None, mode).unwrap_err();
        assert!(error.to_string().contains("恢复令牌丢失"));
    }

    #[test]
    fn fixed_identity_does_not_silently_recover_incomplete_registration() {
        let state_file = test_state_file("incomplete-fixed-registration");
        let identity = AgentInstanceId::new();
        load_agent_state(&state_file, Some(identity)).expect("固定身份首次登记应允许");
        let error = load_agent_state(&state_file, Some(identity)).unwrap_err();
        assert!(error.to_string().contains("首次登记尚未完成"));
        let _ = fs::remove_file(state_file);
    }

    #[test]
    fn completed_registration_without_resume_token_is_rejected() {
        let state_file = test_state_file("missing-credential");
        let identity = AgentInstanceId::new();
        persist_agent_state(
            &state_file,
            &AgentState {
                agent_instance_id: identity,
                resume_token: None,
                registration_completed: Some(true),
            },
        )
        .unwrap();
        let error = load_agent_state(&state_file, None).unwrap_err();
        assert!(error.to_string().contains("恢复令牌丢失"));
        assert!(
            fs::read_to_string(&state_file)
                .unwrap()
                .contains(&identity.to_string())
        );
        let _ = fs::remove_file(state_file);
    }

    #[test]
    fn legacy_state_with_resume_token_preserves_identity() {
        let state_file = test_state_file("legacy-state");
        let identity = AgentInstanceId::new();
        let contents = serde_json::json!({
            "agent_instance_id": identity,
            "resume_token": "legacy-resume-token",
        });
        fs::write(&state_file, serde_json::to_vec(&contents).unwrap()).unwrap();
        let state = load_agent_state(&state_file, None).unwrap();
        assert_eq!(state.agent_instance_id, identity);
        assert_eq!(state.resume_token.as_deref(), Some("legacy-resume-token"));
        let _ = fs::remove_file(state_file);
    }

    #[tokio::test]
    async fn registration_ack_requires_durable_resume_token() {
        verify_registration_persistence(false, false).await;
    }

    #[tokio::test]
    async fn registration_persistence_failure_sends_no_final_ack() {
        verify_registration_persistence(true, false).await;
    }

    #[tokio::test]
    async fn lost_final_ack_keeps_durable_resume_token() {
        verify_registration_persistence(false, true).await;
    }

    async fn verify_registration_persistence(fail_persistence: bool, drop_before_ack: bool) {
        let directory = tempfile::tempdir().unwrap();
        let state_file = if fail_persistence {
            directory.path().to_path_buf()
        } else {
            directory.path().join("state.json")
        };
        let identity = AgentInstanceId::new();
        if !fail_persistence {
            persist_agent_state(
                &state_file,
                &AgentState {
                    agent_instance_id: identity,
                    resume_token: Some("old-token".to_owned()),
                    registration_completed: Some(true),
                },
            )
            .unwrap();
        }
        let token_state = Arc::new(Mutex::new(Some("old-token".to_owned())));
        let (mut relay, mut agent) = tokio::io::duplex(4096);
        let target_state_file = state_file.clone();
        let target_token_state = token_state.clone();
        let task = tokio::spawn(async move {
            commit_agent_registration(
                &mut agent,
                identity,
                &AgentWelcome {
                    allow_agent_ai_disconnect: false,
                    allow_agent_human_disconnect: false,
                    release_catalog: None,
                    test_key_accepted: false,
                    pairing_code: Some(AccessCode::parse("123456789").unwrap()),
                    pairing_mode: remoteops_protocol::PairingMode::AutoPerBoot,
                    managed_target_id: None,
                    lease_expires_at: Utc::now() + chrono::Duration::minutes(1),
                    resume_token: "new-token".to_owned(),
                    connection_generation: 7,
                    heartbeat_interval_seconds: 1,
                },
                &target_token_state,
                &target_state_file,
            )
            .await
        });
        assert!(matches!(
            read_frame::<WireMessage, _>(&mut relay).await.unwrap(),
            WireMessage::AgentWelcomeAck(AgentWelcomeAck {
                connection_generation: 7
            })
        ));
        write_frame(
            &mut relay,
            &WireMessage::AgentResumeCommitted(AgentResumeCommitted {
                connection_generation: 7,
            }),
        )
        .await
        .unwrap();
        if drop_before_ack {
            drop(relay);
            assert!(task.await.unwrap().is_err());
            let state = load_agent_state(&state_file, None).unwrap();
            assert_eq!(state.resume_token.as_deref(), Some("new-token"));
            assert_eq!(token_state.lock().await.as_deref(), Some("new-token"));
        } else if fail_persistence {
            assert!(task.await.unwrap().is_err());
            assert!(read_frame::<WireMessage, _>(&mut relay).await.is_err());
            assert_eq!(token_state.lock().await.as_deref(), Some("old-token"));
        } else {
            assert!(matches!(
                read_frame::<WireMessage, _>(&mut relay).await.unwrap(),
                WireMessage::AgentResumeCommitAck(AgentResumeCommitAck {
                    connection_generation: 7
                })
            ));
            let state = load_agent_state(&state_file, None).unwrap();
            assert_eq!(state.agent_instance_id, identity);
            assert_eq!(state.resume_token.as_deref(), Some("new-token"));
            assert_eq!(state.registration_completed, Some(true));
            assert_eq!(token_state.lock().await.as_deref(), Some("new-token"));
            task.await.unwrap().unwrap();
        }
    }

    #[test]
    fn corrupt_agent_state_is_rejected_without_rotating_identity() {
        let state_file = test_state_file("corrupt");
        std::fs::write(&state_file, b"{not-json").expect("应写入损坏状态");

        let error = load_agent_state(&state_file, None).expect_err("损坏状态必须失败关闭");

        assert!(error.to_string().contains("状态文件格式无效"));
        let _ = std::fs::remove_file(state_file);
    }

    #[tokio::test]
    async fn local_events_do_not_discard_partial_incoming_frames() {
        use tokio::io::AsyncWriteExt;
        for split in [2, 9] {
            let message = WireMessage::Heartbeat {
                sent_at: Utc::now(),
                controller_modes: Vec::new(),
            };
            let mut encoded = Vec::new();
            write_frame(&mut encoded, &message).await.unwrap();
            let (mut relay, agent) = tokio::io::duplex(4096);
            relay.write_all(&encoded[..split]).await.unwrap();
            let mut incoming = Box::pin(read_agent_frame(agent, AGENT_FRAME_IDLE_TIMEOUT));
            for _ in 0..3 {
                // 优先轮询读帧使其消费现有字节，再模拟本地权限事件胜出。
                tokio::select! {
                    biased;
                    _ = &mut incoming => panic!("不完整的帧不能完成"),
                    () = std::future::ready(()) => {},
                }
            }
            relay.write_all(&encoded[split..]).await.unwrap();
            let (agent, decoded) = incoming.await;
            assert_eq!(decoded.unwrap(), message);
            write_frame(&mut relay, &message).await.unwrap();
            assert_eq!(
                read_agent_frame(agent, AGENT_FRAME_IDLE_TIMEOUT)
                    .await
                    .1
                    .unwrap(),
                message
            );
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn keeps_heartbeat_and_remote_requests_independent() {
        let (agent_stream, mut relay_stream) = tokio::io::duplex(64 * 1024);
        let agent_instance_id = AgentInstanceId::new();
        let boot_id = AgentBootId::new();
        let session_id = SessionId::new();
        let controller_instance_id = ControllerInstanceId::new();
        let binding_token = "relay-only-binding-token".to_owned();
        let response_request_id = RequestId::new();
        let state_file = std::env::temp_dir().join(format!(
            "remoteops-agent-transport-state-{agent_instance_id}.json"
        ));
        let _ = std::fs::remove_file(&state_file);
        let (_shutdown_sender, shutdown_receiver) = watch::channel(false);
        let (log_sender, log_receiver) = std_mpsc::channel();
        let connection_state_file = state_file.clone();
        let shell_sessions = Arc::new(Mutex::new(BTreeMap::new()));
        let serial_sessions = Arc::new(Mutex::new(BTreeMap::new()));
        let connection_shells = shell_sessions.clone();
        let connection_serials = serial_sessions.clone();
        let constructions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = constructions.clone();
        let mut options = AgentRuntimeOptions::service(ProductProfile::default());
        // 模拟有活动 RDP 桌面，并让外部图形开关请求启用，产品上限仍优先。
        options.visual_enabled = true;
        options.visual_provider_factory = Some(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            panic!("服务产品不能构造真实 Provider");
        }));
        let facts = remoteops_domain::TargetRuntimeFacts {
            process_session_id: Some(5),
            interactive_desktop: remoteops_domain::CapabilityAvailability::Available,
            observed_at: Utc::now(),
            source: "native_test_fixture".into(),
        };
        let (boundary, provider, _) =
            runtime::prepare(&options, &EnvironmentProfile::empty(), facts)
                .await
                .unwrap();
        let boundary = Arc::new(boundary);
        let connection_task = tokio::spawn(async move {
            let mut ready_at = None;
            Box::pin(run_connection(
                agent_stream,
                agent_instance_id,
                boot_id,
                boundary,
                remoteops_protocol::PairingMode::AutoPerBoot,
                None,
                None,
                None,
                Arc::new(Mutex::new(None)),
                connection_state_file,
                "test-host".to_owned(),
                None,
                "test-os".to_owned(),
                CapabilitySet::new([Capability::Cmd]),
                EnvironmentProfile::empty(),
                #[cfg(all(windows, feature = "desktop-pilot"))]
                None,
                provider,
                Arc::new(SystemDevice::new()),
                Arc::new(AtomicU64::new(1)),
                connection_shells,
                connection_serials,
                Arc::new(LocalPermissionPolicy {
                    session_full_access_owners: BTreeSet::from([test_owner_id()]),
                    ..LocalPermissionPolicy::default()
                }),
                Arc::new(CredentialEncryptionKeyPair::generate()),
                watch::channel(PermissionMode::FullAccess).1,
                Some(&AgentEventSink::Legacy(log_sender)),
                &mut ready_at,
                shutdown_receiver,
            ))
            .await
        });

        let hello: WireMessage = read_frame(&mut relay_stream)
            .await
            .expect("Relay 应收到 Agent Hello");
        assert!(matches!(
            hello,
            WireMessage::Hello(ClientHello::Agent(AgentHello {
                agent_instance_id: observed,
                boot_id: observed_boot,
                supports_mixed_pairing_code: true,
                ..
            })) if observed == agent_instance_id && observed_boot == boot_id
        ));

        write_frame(
            &mut relay_stream,
            &WireMessage::AgentWelcome(AgentWelcome {
                allow_agent_ai_disconnect: false,
                allow_agent_human_disconnect: false,
                release_catalog: None,
                test_key_accepted: false,
                pairing_code: Some(AccessCode::parse("123456789").expect("测试控制码应有效")),
                pairing_mode: remoteops_protocol::PairingMode::AutoPerBoot,
                managed_target_id: None,
                lease_expires_at: Utc::now() + chrono::Duration::minutes(1),
                resume_token: "test-resume-token".to_owned(),
                connection_generation: 1,
                heartbeat_interval_seconds: 1,
            }),
        )
        .await
        .expect("Relay 应发送 AgentWelcome");
        assert!(matches!(
            read_frame::<WireMessage, _>(&mut relay_stream)
                .await
                .expect("Relay 应收到 AgentWelcomeAck"),
            WireMessage::AgentWelcomeAck(AgentWelcomeAck {
                connection_generation: 1
            })
        ));

        write_frame(
            &mut relay_stream,
            &WireMessage::AgentResumeCommitted(AgentResumeCommitted {
                connection_generation: 1,
            }),
        )
        .await
        .expect("Relay 应发送恢复令牌提交确认");
        assert!(matches!(
            read_frame::<WireMessage, _>(&mut relay_stream)
                .await
                .expect("Relay 应收到 AgentResumeCommitAck"),
            WireMessage::AgentResumeCommitAck(AgentResumeCommitAck {
                connection_generation: 1
            })
        ));

        let heartbeat = timeout(Duration::from_secs(2), async {
            loop {
                let message: WireMessage = read_frame(&mut relay_stream)
                    .await
                    .expect("Relay 应继续读取 Agent 帧");
                if matches!(message, WireMessage::Heartbeat { .. }) {
                    break message;
                }
            }
        })
        .await
        .expect("Agent 在没有业务下行时仍应独立发送心跳");
        assert!(matches!(heartbeat, WireMessage::Heartbeat { .. }));

        write_frame(
            &mut relay_stream,
            &WireMessage::ControllerBinding(ControllerBinding {
                installation_grant: None,
                session_id,
                controller_instance_id,
                owner_id: test_owner_id(),
                controller_kind: ControllerKind::Human,
                permission_mode: PermissionMode::FullAccess,
                controller_control_mode: None,
                control_state: None,
                binding_token: binding_token.clone(),
            }),
        )
        .await
        .expect("Relay 应发送 Controller 绑定");
        for operation in runtime::visual_operations() {
            let request_id = RequestId::new();
            write_frame(
                &mut relay_stream,
                &WireMessage::AuthorizedRemoteRequest(AuthorizedRemoteRequest {
                    request: RemoteRequest {
                        control_proof: None,
                        request_id,
                        session_id,
                        source: EventSource::Human,
                        operation,
                        approval_id: None,
                        payload_base64: None,
                    },
                    authorization: remoteops_protocol::RelayAuthorization {
                        controller_instance_id,
                        owner_id: test_owner_id(),
                        controller_kind: ControllerKind::Human,
                        permission_mode: PermissionMode::FullAccess,
                        binding_token: binding_token.clone(),
                        approval: ApprovalState::NotRequired,
                    },
                }),
            )
            .await
            .unwrap();
            timeout(Duration::from_secs(2), async {
                loop {
                    if let WireMessage::Error {
                        request_id: Some(observed),
                        code,
                        ..
                    } = read_frame::<WireMessage, _>(&mut relay_stream)
                        .await
                        .unwrap()
                        && observed == request_id
                    {
                        assert_eq!(code, "product_policy_disabled");
                        break;
                    }
                }
            })
            .await
            .expect("合法图形协议请求必须被Agent硬上限拒绝");
        }
        assert_eq!(constructions.load(Ordering::SeqCst), 0);
        let shell = if cfg!(windows) {
            ShellKind::Cmd
        } else {
            ShellKind::System
        };
        write_frame(
            &mut relay_stream,
            &WireMessage::AuthorizedRemoteRequest(AuthorizedRemoteRequest {
                request: RemoteRequest {
                    control_proof: None,
                    request_id: response_request_id,
                    session_id,
                    source: EventSource::Human,
                    operation: RemoteOperation::RunCommand {
                        shell,
                        command: "echo REMOTEOPS_AGENT_TRANSPORT".to_owned(),
                        readonly: true,
                        timeout_secs: None,
                    },
                    approval_id: None,
                    payload_base64: None,
                },
                authorization: remoteops_protocol::RelayAuthorization {
                    controller_instance_id,
                    owner_id: test_owner_id(),
                    controller_kind: ControllerKind::Human,
                    permission_mode: PermissionMode::FullAccess,
                    binding_token,
                    approval: ApprovalState::NotRequired,
                },
            }),
        )
        .await
        .expect("Relay 应发送授权请求");

        let response = timeout(Duration::from_secs(10), async {
            loop {
                let message: WireMessage = read_frame(&mut relay_stream)
                    .await
                    .expect("Relay 应读取 Agent 响应");
                if let WireMessage::RemoteResponse(response) = message
                    && response.request_id == response_request_id
                {
                    break response;
                }
            }
        })
        .await
        .expect("Agent 应在超时前返回命令结果");
        assert_eq!(response.exit_code, Some(0));
        assert!(response.summary.contains("REMOTEOPS_AGENT_TRANSPORT"));

        let logs: Vec<_> = log_receiver
            .try_iter()
            .filter_map(|event| {
                if let AgentEvent::OperationLog(log) = event {
                    Some(log)
                } else {
                    None
                }
            })
            .collect();
        assert!(
            logs.iter()
                .any(|log| log.message.contains("echo REMOTEOPS_AGENT_TRANSPORT"))
        );
        assert!(
            logs.iter()
                .any(|log| log.message == "REMOTEOPS_AGENT_TRANSPORT")
        );
        assert!(
            logs.iter()
                .any(|log| log.request_id == Some(response_request_id)
                    && log.level == AgentLogLevel::Success)
        );

        let idle_shell = SystemDevice::new()
            .open_interactive_shell(shell)
            .await
            .unwrap();
        shell_sessions.lock().await.insert(
            ShellId::new(),
            ShellRuntime {
                owner_binding: String::new(),
                session_id,
                shell,
                session: idle_shell.clone(),
                identity: Arc::new(()),
            },
        );
        let (serial_sender, _serial_receiver) = mpsc::unbounded_channel();
        let serial = register_mock_serial(
            &serial_sessions,
            SerialSessionId::new(),
            session_id,
            serial_sender,
        )
        .await;
        serial.started.notified().await;
        drop(relay_stream);
        wait_for_flag(&serial.cancelled).await;
        serial
            .input
            .send(Ok(b"bytes after disconnect".to_vec()))
            .unwrap();
        let connection_result = timeout(Duration::from_secs(2), connection_task)
            .await
            .expect("Relay 关闭后 Agent 连接任务应结束")
            .expect("Agent 连接任务不应 panic");
        assert!(connection_result.is_err());
        assert!(idle_shell.is_closed());
        assert!(shell_sessions.lock().await.is_empty());
        assert!(serial_sessions.lock().await.is_empty());
        assert!(serial.dropped.load(Ordering::Acquire));
        let _ = std::fs::remove_file(state_file);
    }

    #[tokio::test]
    async fn executes_local_shell_request() {
        let device = SystemDevice::new();
        let shell = if cfg!(windows) {
            ShellKind::Cmd
        } else {
            ShellKind::System
        };
        let request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            source: EventSource::Human,
            operation: RemoteOperation::RunCommand {
                shell,
                command: "echo remoteops".to_owned(),
                readonly: true,
                timeout_secs: None,
            },
            approval_id: None,
            payload_base64: None,
        };

        let runtime_state = RequestRuntimeState {
            protocol_version: PROTOCOL_VERSION,
            desktop_close: None,
            binding_token: String::new(),
            log_observer: None,
            file_commit: FileCommitControl::default(),
            shell_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            serial_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            file_uploads: Arc::new(Mutex::new(BTreeMap::new())),
            used_credential_envelopes: Arc::new(Mutex::new(BTreeSet::new())),
            visual_provider: default_visual_provider(),
            boundary: Arc::new(runtime::RuntimeBoundary::default()),
        };
        let (sender, _receiver) = mpsc::unbounded_channel();
        let sequence = Arc::new(AtomicU64::new(1));
        let credential_encryption = CredentialEncryptionKeyPair::generate();
        let response = execute_operation(
            &device,
            &device,
            &request,
            &runtime_state,
            AgentInstanceId::new(),
            &credential_encryption,
            &sender,
            &sequence,
        )
        .await
        .expect("本机 Shell 命令应成功");

        assert!(response.summary.to_lowercase().contains("remoteops"));
        assert_eq!(response.exit_code, Some(0));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // 分块、提交和回执属于同一完整传输回归。
    async fn executes_chunked_file_transfer_with_session_binding_and_hashes() {
        let transfer_root = test_state_file("chunked-transfer").with_extension("dir");
        let device = SystemDevice::with_transfer_root(&transfer_root).expect("应创建交换目录");
        let uploads = Arc::new(Mutex::new(BTreeMap::new()));
        let session_id = SessionId::new();
        let transfer_id = FileTransferId::new();
        let contents = b"remoteops-agent-chunked-file";
        let hash = sha256_bytes(contents);

        execute_test_file_operation(
            &device,
            &uploads,
            session_id,
            RemoteOperation::BeginUploadFile {
                transfer_id,
                remote_path: "nested/result.bin".to_owned(),
                size: contents.len() as u64,
                sha256: hash.clone(),
                overwrite: false,
                executable: false,
            },
            None,
        )
        .await
        .expect("应开始上传");
        let foreign_error = execute_test_file_operation(
            &device,
            &uploads,
            SessionId::new(),
            RemoteOperation::UploadFileChunk {
                transfer_id,
                offset: 0,
                size: contents.len() as u64,
                sha256: hash.clone(),
            },
            Some(BASE64.encode(contents)),
        )
        .await
        .expect_err("其他会话不得写入该上传");
        assert!(foreign_error.to_string().contains("session_id"));
        execute_test_file_operation(
            &device,
            &uploads,
            session_id,
            RemoteOperation::UploadFileChunk {
                transfer_id,
                offset: 0,
                size: contents.len() as u64,
                sha256: hash.clone(),
            },
            Some(BASE64.encode(contents)),
        )
        .await
        .expect("应写入上传分块");
        let complete = execute_test_file_operation(
            &device,
            &uploads,
            session_id,
            RemoteOperation::CompleteUploadFile { transfer_id },
            None,
        )
        .await
        .expect("应完成上传");
        assert_eq!(complete.sha256.as_deref(), Some(hash.as_str()));
        let receipt = complete.details.as_ref().unwrap();
        assert_eq!(
            receipt["agent_transfer_root"],
            remoteops_device::path_for_child_process(device.transfer_root())
        );
        assert_eq!(receipt["remote_path"], "nested/result.bin");
        assert_eq!(
            receipt["remote_absolute_path"],
            remoteops_device::path_for_child_process(
                &device.resolved_transfer_file("nested/result.bin").unwrap()
            )
        );
        assert_eq!(receipt["size"], contents.len() as u64);
        assert_eq!(receipt["sha256"], hash);
        assert!(uploads.lock().await.is_empty());

        let download = execute_test_file_operation(
            &device,
            &uploads,
            session_id,
            RemoteOperation::DownloadFileChunk {
                remote_path: "nested/result.bin".to_owned(),
                offset: 0,
                max_bytes: MAX_FILE_CHUNK_BYTES as u64,
            },
            None,
        )
        .await
        .expect("应下载分块");
        assert_eq!(
            BASE64
                .decode(download.payload_base64.expect("应返回分块负载"))
                .expect("分块负载应为 Base64"),
            contents
        );
        assert_eq!(download.sha256.as_deref(), Some(hash.as_str()));
        assert_eq!(
            download
                .details
                .as_ref()
                .and_then(|value| value["eof"].as_bool()),
            Some(true)
        );

        let _ = fs::remove_dir_all(transfer_root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn completion_failure_and_cancellation_have_exactly_one_terminal_winner() {
        for iteration in 0..256 {
            let terminal = Arc::new(AtomicTaskTerminal::running());
            let barrier = Arc::new(Barrier::new(3));
            let operation_terminal = if iteration % 2 == 0 {
                TaskTerminal::Completed
            } else {
                TaskTerminal::Failed
            };

            let operation_state = terminal.clone();
            let operation_barrier = barrier.clone();
            let operation = tokio::spawn(async move {
                operation_barrier.wait().await;
                operation_state.try_commit(operation_terminal).is_ok()
            });
            let cancellation_state = terminal.clone();
            let cancellation_barrier = barrier.clone();
            let cancellation = tokio::spawn(async move {
                cancellation_barrier.wait().await;
                cancellation_state
                    .try_commit(TaskTerminal::Cancelled)
                    .is_ok()
            });

            barrier.wait().await;
            let operation_won = operation.await.expect("业务终态竞争任务不应 panic");
            let cancellation_won = cancellation.await.expect("取消终态竞争任务不应 panic");
            assert_ne!(operation_won, cancellation_won);
            assert_eq!(
                terminal.load(),
                if operation_won {
                    operation_terminal
                } else {
                    TaskTerminal::Cancelled
                }
            );
        }
    }

    #[tokio::test]
    async fn cancel_after_completed_task_reports_completed_without_overwrite() {
        let session_id = SessionId::new();
        let request_id = RequestId::new();
        let terminal = Arc::new(AtomicTaskTerminal::running());
        terminal
            .try_commit(TaskTerminal::Completed)
            .expect("完成终态应首次提交成功");
        let tasks = Arc::new(Mutex::new(BTreeMap::new()));
        tasks.lock().await.insert(
            request_id,
            PendingTask {
                binding_token: String::new(),
                resource_call: false,
                file_transfer_id: None,
                file_commit: None,
                session_id,
                task: tokio::spawn(async {}),
                terminal: terminal.clone(),
                interactive_shell: None,
            },
        );
        let recent = Arc::new(Mutex::new(BTreeMap::new()));

        let outcome = cancel_pending_task(&tasks, &recent, session_id, request_id).await;

        assert_eq!(outcome, CancelTaskOutcome::Completed);
        assert_eq!(terminal.load(), TaskTerminal::Completed);
        assert_eq!(
            recent.lock().await.get(&request_id),
            Some(&RecentTaskTerminal {
                session_id,
                terminal: TaskTerminal::Completed,
            })
        );
        assert!(tasks.lock().await.is_empty());
    }

    #[tokio::test]
    async fn file_publication_winner_is_reported_as_completed_on_cancel() {
        let root = test_state_file("file-publication-cancel").with_extension("dir");
        let device = SystemDevice::with_transfer_root(&root).unwrap();
        let control = FileCommitControl::default();
        device
            .write_file_with_control("result.bin", b"safe fixture", false, &control)
            .await
            .unwrap();
        let session_id = SessionId::new();
        let request_id = RequestId::new();
        let terminal = Arc::new(AtomicTaskTerminal::running());
        let worker_terminal = terminal.clone();
        let (release, wait) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            wait.await.unwrap();
            worker_terminal.try_commit(TaskTerminal::Completed).unwrap();
        });
        let tasks = Arc::new(Mutex::new(BTreeMap::from([(
            request_id,
            PendingTask {
                binding_token: String::new(),
                resource_call: false,
                file_transfer_id: None,
                file_commit: Some(control),
                session_id,
                task,
                terminal: terminal.clone(),
                interactive_shell: None,
            },
        )])));
        let recent = Arc::new(Mutex::new(BTreeMap::new()));
        let mut cancelling = Box::pin(cancel_pending_task(&tasks, &recent, session_id, request_id));
        assert!(
            timeout(Duration::from_millis(10), &mut cancelling)
                .await
                .is_err()
        );
        assert_eq!(terminal.load(), TaskTerminal::Running);
        release.send(()).unwrap();
        assert_eq!(cancelling.await, CancelTaskOutcome::Completed);
        assert_eq!(terminal.load(), TaskTerminal::Completed);
        assert_eq!(
            std::fs::read(root.join("result.bin")).unwrap(),
            b"safe fixture"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn queued_file_request_cancellation_prevents_starting_publication() {
        let root = test_state_file("file-preparation-cancel").with_extension("dir");
        let device = SystemDevice::with_transfer_root(&root).unwrap();
        let control = FileCommitControl::default();
        let session_id = SessionId::new();
        let request_id = RequestId::new();
        let terminal = Arc::new(AtomicTaskTerminal::running());
        let tasks = Arc::new(Mutex::new(BTreeMap::from([(
            request_id,
            PendingTask {
                binding_token: String::new(),
                resource_call: false,
                file_transfer_id: None,
                file_commit: Some(control.clone()),
                session_id,
                task: tokio::spawn(std::future::pending()),
                terminal: terminal.clone(),
                interactive_shell: None,
            },
        )])));
        let recent = Arc::new(Mutex::new(BTreeMap::new()));
        assert_eq!(
            cancel_pending_task(&tasks, &recent, session_id, request_id).await,
            CancelTaskOutcome::Cancelled
        );
        assert!(
            device
                .write_file_with_control("result.bin", b"safe fixture", false, &control)
                .await
                .is_err()
        );
        assert!(!root.join("result.bin").exists());
        assert_eq!(terminal.load(), TaskTerminal::Cancelled);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn cancellation_claims_running_task_and_blocks_late_completion() {
        let session_id = SessionId::new();
        let request_id = RequestId::new();
        let terminal = Arc::new(AtomicTaskTerminal::running());
        let tasks = Arc::new(Mutex::new(BTreeMap::new()));
        tasks.lock().await.insert(
            request_id,
            PendingTask {
                binding_token: String::new(),
                resource_call: false,
                file_transfer_id: None,
                file_commit: None,
                session_id,
                task: tokio::spawn(std::future::pending()),
                terminal: terminal.clone(),
                interactive_shell: None,
            },
        );
        let recent = Arc::new(Mutex::new(BTreeMap::new()));

        let outcome = cancel_pending_task(&tasks, &recent, session_id, request_id).await;

        assert_eq!(outcome, CancelTaskOutcome::Cancelled);
        assert_eq!(terminal.load(), TaskTerminal::Cancelled);
        assert_eq!(
            terminal.try_commit(TaskTerminal::Completed),
            Err(TaskTerminal::Cancelled)
        );
        assert_eq!(
            recent.lock().await.get(&request_id),
            Some(&RecentTaskTerminal {
                session_id,
                terminal: TaskTerminal::Cancelled,
            })
        );
    }

    #[tokio::test]
    async fn disconnect_abort_preserves_already_committed_terminal() {
        let running_id = RequestId::new();
        let completed_id = RequestId::new();
        let running = Arc::new(AtomicTaskTerminal::running());
        let completed = Arc::new(AtomicTaskTerminal::running());
        completed
            .try_commit(TaskTerminal::Completed)
            .expect("完成终态应首次提交成功");
        let tasks = Arc::new(Mutex::new(BTreeMap::new()));
        {
            let mut tasks = tasks.lock().await;
            tasks.insert(
                running_id,
                PendingTask {
                    binding_token: String::new(),
                    resource_call: false,
                    file_transfer_id: None,
                    file_commit: None,
                    session_id: SessionId::new(),
                    task: tokio::spawn(std::future::pending()),
                    terminal: running.clone(),
                    interactive_shell: None,
                },
            );
            tasks.insert(
                completed_id,
                PendingTask {
                    binding_token: String::new(),
                    resource_call: false,
                    file_transfer_id: None,
                    file_commit: None,
                    session_id: SessionId::new(),
                    task: tokio::spawn(async {}),
                    terminal: completed.clone(),
                    interactive_shell: None,
                },
            );
        }

        timeout(
            Duration::from_secs(1),
            abort_pending_tasks(&tasks, None, "连接已断开，操作已中断"),
        )
        .await
        .expect("断线清理不应阻塞");

        assert_eq!(running.load(), TaskTerminal::Aborted);
        assert_eq!(completed.load(), TaskTerminal::Completed);
        assert_eq!(
            running.try_commit(TaskTerminal::Cancelled),
            Err(TaskTerminal::Aborted)
        );
        assert!(tasks.lock().await.is_empty());
    }

    fn test_control_state(
        session_id: SessionId,
        controller_id: ControllerInstanceId,
    ) -> SessionControlState {
        SessionControlState {
            initialization_pending: false,
            session_id,
            controller_id,
            agent_generation: 1,
            controller_generation: 1,
            revision: 1,
            mode: ControllerControlMode::StepByStep,
            source: None,
            expires_at: None,
        }
    }

    fn binding(
        session_id: SessionId,
        controller_instance_id: remoteops_domain::ControllerInstanceId,
    ) -> ControllerBinding {
        ControllerBinding {
            installation_grant: None,
            session_id,
            controller_instance_id,
            owner_id: test_owner_id(),
            controller_kind: ControllerKind::Ai,
            permission_mode: PermissionMode::ApprovalRequired,
            controller_control_mode: None,
            control_state: Some(test_control_state(session_id, controller_instance_id)),
            binding_token: "relay-only-binding-token".to_owned(),
        }
    }

    #[cfg(feature = "managed-install-grant")]
    #[test]
    fn managed_default_requires_preference_matching_grant_pending_and_no_local_downgrade() {
        let session = SessionId::new();
        let mut b = binding(session, ControllerInstanceId::new());
        let control = AgentPermissionControl::new(PermissionMode::ControllerApproved);
        b.control_state.as_mut().unwrap().initialization_pending = true;
        control.set_default_full_control(true);
        for grant in [None, Some(false), Some(true)] {
            b.installation_grant = grant;
            assert_eq!(control.requests_full_on_pair(&b), grant == Some(true));
        }
        control.set_default_full_control(false);
        assert!(!control.requests_full_on_pair(&b));
        control.set_default_full_control(true);
        b.controller_kind = ControllerKind::Human;
        assert!(!control.requests_full_on_pair(&b));
        b.controller_kind = ControllerKind::Ai;
        b.control_state.as_mut().unwrap().initialization_pending = false;
        assert!(!control.requests_full_on_pair(&b));
        b.control_state.as_mut().unwrap().initialization_pending = true;
        let _ = control.request_control(
            b.control_state.clone().unwrap(),
            ControllerControlMode::StepByStep,
        );
        b.control_state.as_mut().unwrap().agent_generation += 1;
        assert!(!control.requests_full_on_pair(&b));
    }

    #[test]
    fn only_new_authoritative_revocation_suppresses_defaults() {
        let controller = ControllerInstanceId::new();
        let session = SessionId::new();
        let mut binding = binding(session, controller);
        let mut old = binding.control_state.clone().unwrap();
        old.mode = ControllerControlMode::FullAccess;
        old.revision = 5;
        binding.control_state = Some(old.clone());
        let bindings = BTreeMap::from([(controller, binding)]);
        let control = AgentPermissionControl::default();
        control.set_default_full_control(true);
        let mut state = old.clone();
        state.revision = 6;
        state.mode = ControllerControlMode::Expired;
        observe_control_transition(&bindings, &state, &control);
        assert!(!control.is_auto_full_control_suppressed(&state));
        state.mode = ControllerControlMode::StepByStep;
        state.revision = 4;
        observe_control_transition(&bindings, &state, &control);
        assert!(!control.is_auto_full_control_suppressed(&state));
        state.revision = 6;
        state.agent_generation += 1;
        observe_control_transition(&bindings, &state, &control);
        assert!(!control.is_auto_full_control_suppressed(&state));
        state.agent_generation = old.agent_generation;
        // MCP 主动切回逐项确认仅抑制同一绑定，不影响其他通道或新配对。
        let mut mcp_downgrade = state.clone();
        mcp_downgrade.source = Some(ControlSource::Mcp);
        observe_control_transition(&bindings, &mcp_downgrade, &control);
        assert!(control.is_auto_full_control_suppressed(&mcp_downgrade));
        let other_state = test_control_state(SessionId::new(), ControllerInstanceId::new());
        assert!(!control.is_auto_full_control_suppressed(&other_state));
        control.set_default_full_control(true);
        assert!(!control.is_auto_full_control_suppressed(&mcp_downgrade));
        observe_control_transition(&bindings, &state, &control);
        assert!(control.is_auto_full_control_suppressed(&state));
        assert!(control.default_full_control());
        // 用户显式重新保存开启默认完全控制后，应清除此前抑制标记。
        control.set_default_full_control(true);
        assert!(!control.is_auto_full_control_suppressed(&state));
        assert!(!AgentPermissionControl::default().is_auto_full_control_suppressed(&state));
    }

    fn authorized_request(
        session_id: SessionId,
        controller_instance_id: remoteops_domain::ControllerInstanceId,
        operation: RemoteOperation,
        approval_id: Option<ApprovalId>,
        approval: ApprovalState,
    ) -> AuthorizedRemoteRequest {
        AuthorizedRemoteRequest {
            request: RemoteRequest {
                control_proof: Some(remoteops_protocol::ControlProof {
                    state: test_control_state(session_id, controller_instance_id),
                    basis: if approval == ApprovalState::Approved {
                        ControlBasis::ExternalApproval
                    } else {
                        ControlBasis::SingleApproval
                    },
                }),
                request_id: RequestId::new(),
                session_id,
                source: EventSource::Ai,
                operation,
                approval_id,
                payload_base64: None,
            },
            authorization: remoteops_protocol::RelayAuthorization {
                controller_instance_id,
                owner_id: test_owner_id(),
                controller_kind: ControllerKind::Ai,
                permission_mode: PermissionMode::ApprovalRequired,
                binding_token: "relay-only-binding-token".to_owned(),
                approval,
            },
        }
    }

    #[test]
    fn default_control_preference_survives_atomic_config_round_trip() {
        let path =
            std::env::temp_dir().join(format!("remoteops-default-{}.json", RequestId::new()));
        let config = AgentConfig {
            default_full_control: true,
            ..AgentConfig::default()
        };
        config.save_file(&path).unwrap();
        assert!(
            AgentConfig::load_file(Some(&path))
                .unwrap()
                .default_full_control
        );
        let mut config = config;
        config.default_full_control = false;
        config.save_file(&path).unwrap();
        assert!(
            !AgentConfig::load_file(Some(&path))
                .unwrap()
                .default_full_control
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn default_control_is_opt_in_and_manual_regrant_clears_suppression_while_keeping_revocation_gate()
     {
        let old: AgentFileConfig = serde_json::from_str("{}").unwrap();
        assert!(!old.default_full_control);
        let config = AgentConfig {
            default_full_control: true,
            ..AgentConfig::default()
        };
        let control = AgentPermissionControl::from_config(&config);
        let mut receiver = control.control_requests.subscribe();
        let state = test_control_state(SessionId::new(), ControllerInstanceId::new());
        control
            .request_control(state.clone(), ControllerControlMode::StepByStep)
            .unwrap();
        assert!(control.is_auto_full_control_suppressed(&state));
        assert!(control.is_locally_revoked(&state));
        // 本地显式重新申请完全控制后应解除自动授权抑制，但旧修订号在途写请求仍受撤销闸门拦截。
        control
            .request_control(state.clone(), ControllerControlMode::FullAccess)
            .unwrap();
        assert!(!control.is_auto_full_control_suppressed(&state));
        assert!(control.is_locally_revoked(&state));
        assert!(control.default_full_control());
        assert_eq!(
            receiver.try_recv().unwrap().mode,
            Some(ControllerControlMode::StepByStep)
        );
        assert_eq!(
            receiver.try_recv().unwrap().mode,
            Some(ControllerControlMode::FullAccess)
        );
        assert!(
            !AgentPermissionControl::from_config(&config).is_auto_full_control_suppressed(&state)
        );
    }

    #[test]
    fn channel_isolation_and_default_preference_preserves_in_flight_revocation_gate() {
        let session_a = SessionId::new();
        let controller_a = ControllerInstanceId::new();
        let session_b = SessionId::new();
        let controller_b = ControllerInstanceId::new();

        let mut binding_a = binding(session_a, controller_a);
        binding_a.permission_mode = PermissionMode::ControllerApproved;
        binding_a.installation_grant = Some(true);
        binding_a
            .control_state
            .as_mut()
            .unwrap()
            .initialization_pending = false;

        let mut binding_b = binding(session_b, controller_b);
        binding_b.permission_mode = PermissionMode::ControllerApproved;
        binding_b.installation_grant = Some(true);
        binding_b
            .control_state
            .as_mut()
            .unwrap()
            .initialization_pending = false;

        let state_a = binding_a.control_state.clone().unwrap();
        let state_b = binding_b.control_state.clone().unwrap();
        let bindings = BTreeMap::from([(controller_a, binding_a), (controller_b, binding_b)]);
        let policy = DefaultPolicy::default();
        let local = LocalPermissionPolicy::default();
        local.permission_control.set_default_full_control(true);

        let mut req_a = authorized_request(
            session_a,
            controller_a,
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Set-Content a.txt ok".into(),
                readonly: false,
                timeout_secs: None,
            },
            None,
            ApprovalState::NotRequired,
        );
        req_a.authorization.permission_mode = PermissionMode::ControllerApproved;

        let mut req_b = authorized_request(
            session_b,
            controller_b,
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Set-Content b.txt ok".into(),
                readonly: false,
                timeout_secs: None,
            },
            None,
            ApprovalState::NotRequired,
        );
        req_b.authorization.permission_mode = PermissionMode::ControllerApproved;

        // 撤销通道 A，不得影响通道 B 的写请求或自动授权。
        let _ = local
            .permission_control
            .request_control(state_a.clone(), ControllerControlMode::StepByStep);
        assert!(verify_authorized_request(&policy, &local, &bindings, req_a.clone()).is_err());
        assert!(verify_authorized_request(&policy, &local, &bindings, req_b).is_ok());
        assert!(
            local
                .permission_control
                .is_auto_full_control_suppressed(&state_a)
        );
        assert!(
            !local
                .permission_control
                .is_auto_full_control_suppressed(&state_b)
        );

        // 即使再次调用 set_default_full_control(true)，也只能清除自动授权抑制，绝不能清空通道 A 的在途撤销闸门。
        local.permission_control.set_default_full_control(true);
        assert!(
            !local
                .permission_control
                .is_auto_full_control_suppressed(&state_a)
        );
        assert!(local.permission_control.is_locally_revoked(&state_a));
        assert!(verify_authorized_request(&policy, &local, &bindings, req_a).is_err());
    }

    #[test]
    fn reconnect_preserves_mcp_downgrade_suppression_and_local_regrant_full_access() {
        let control = AgentPermissionControl::default();
        control.set_default_full_control(true);
        let _receiver = control.control_requests.subscribe();

        // 场景 1：MCP 主动降级后，同一绑定闪断重连（agent_generation 递增）不得静默拉回完全控制；
        // 但不同 controller_id 或不同 controller_generation 的新配对仍按默认偏好走。
        let session = SessionId::new();
        let controller = ControllerInstanceId::new();
        let mut current = binding(session, controller);
        current.installation_grant = Some(true);
        let mut full_state = current.control_state.clone().unwrap();
        full_state.mode = ControllerControlMode::FullAccess;
        full_state.revision = 2;
        current.control_state = Some(full_state.clone());
        let bindings = BTreeMap::from([(controller, current.clone())]);

        let mut mcp_step = full_state;
        mcp_step.revision = 3;
        mcp_step.mode = ControllerControlMode::StepByStep;
        mcp_step.source = Some(ControlSource::Mcp);
        observe_control_transition(&bindings, &mcp_step, &control);

        let mut reconnected_same = current.clone();
        let mut reconnected_state = mcp_step.clone();
        reconnected_state.agent_generation += 1;
        reconnected_state.initialization_pending = true;
        reconnected_same.control_state = Some(reconnected_state);
        assert!(!control.requests_full_on_pair(&reconnected_same));

        let mut new_controller_gen = reconnected_same.clone();
        new_controller_gen
            .control_state
            .as_mut()
            .unwrap()
            .controller_generation += 1;
        if !cfg!(feature = "controller-approved-default") {
            assert!(control.requests_full_on_pair(&new_controller_gen));
        }

        let mut new_controller = binding(SessionId::new(), ControllerInstanceId::new());
        new_controller.installation_grant = Some(true);
        new_controller
            .control_state
            .as_mut()
            .unwrap()
            .initialization_pending = true;
        if !cfg!(feature = "controller-approved-default") {
            assert!(control.requests_full_on_pair(&new_controller));
        }

        // 场景 2：收到权威确认升级回 FullAccess 后清除该绑定抑制，闪断重连可保持完全控制。
        let mut downgraded_binding = current;
        downgraded_binding.control_state = Some(mcp_step.clone());
        let downgraded_bindings = BTreeMap::from([(controller, downgraded_binding)]);
        let mut upgraded = mcp_step;
        upgraded.revision = 4;
        upgraded.mode = ControllerControlMode::FullAccess;
        upgraded.source = Some(ControlSource::Local);
        observe_control_transition(&downgraded_bindings, &upgraded, &control);
        assert!(!control.is_auto_full_control_suppressed(&upgraded));
        if !cfg!(feature = "controller-approved-default") {
            assert!(control.requests_full_on_pair(&reconnected_same));
        }
    }

    #[test]
    fn hybrid_managed_mode_validates_enrollment_state_and_welcome_with_native_code() {
        let directory = tempfile::tempdir().unwrap();
        let credential = directory.path().join("hybrid-enrollment.json");
        let mut config = AgentConfig::default();
        assert!(
            validate_managed_enrollment(&config, remoteops_protocol::PairingMode::HybridManaged)
                .is_err()
        );
        let contents = serde_json::json!({
            "target_id": "hybrid-target",
            "token": "nonproduction-hybrid-secret-32-chars"
        });
        fs::write(&credential, serde_json::to_vec(&contents).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&credential, fs::Permissions::from_mode(0o600)).unwrap();
        }
        config.managed_enrollment_file = Some(credential);
        let enrollment =
            load_managed_enrollment(&config, remoteops_protocol::PairingMode::HybridManaged)
                .unwrap()
                .unwrap();
        assert_eq!(enrollment.target_id, "hybrid-target");

        // HybridManaged 首次登记重试同样复用落盘身份，拒绝覆盖已有安装身份。
        let state_path = directory.path().join("hybrid-state.json");
        let first = load_agent_state_for_mode(
            &state_path,
            None,
            remoteops_protocol::PairingMode::HybridManaged,
        )
        .unwrap();
        let second = load_agent_state_for_mode(
            &state_path,
            None,
            remoteops_protocol::PairingMode::HybridManaged,
        )
        .unwrap();
        assert_eq!(first.agent_instance_id, second.agent_instance_id);
        assert!(
            load_agent_state_for_mode(
                &state_path,
                Some(AgentInstanceId::new()),
                remoteops_protocol::PairingMode::HybridManaged,
            )
            .is_err()
        );

        let native_code = AccessCode::parse("123456789").unwrap();
        let mut welcome = AgentWelcome {
            allow_agent_ai_disconnect: false,
            allow_agent_human_disconnect: false,
            release_catalog: None,
            test_key_accepted: false,
            pairing_code: Some(native_code),
            pairing_mode: remoteops_protocol::PairingMode::HybridManaged,
            managed_target_id: Some("hybrid-target".into()),
            lease_expires_at: Utc::now() + chrono::Duration::minutes(1),
            resume_token: "test-resume-token".into(),
            connection_generation: 1,
            heartbeat_interval_seconds: 15,
        };
        assert!(
            validate_welcome_pairing_mode(
                remoteops_protocol::PairingMode::HybridManaged,
                Some("hybrid-target"),
                &welcome,
            )
            .is_ok()
        );
        // 受管目标不匹配时必须拒绝。
        assert!(
            validate_welcome_pairing_mode(
                remoteops_protocol::PairingMode::HybridManaged,
                Some("other-target"),
                &welcome,
            )
            .is_err()
        );
        // 纯 ManagedOnDemand 仍拒绝同时签发原生控制码。
        welcome.pairing_mode = remoteops_protocol::PairingMode::ManagedOnDemand;
        assert!(
            validate_welcome_pairing_mode(
                remoteops_protocol::PairingMode::ManagedOnDemand,
                Some("hybrid-target"),
                &welcome,
            )
            .is_err()
        );
    }

    #[test]
    fn backoff_resets_only_after_stable_ready_session_duration() {
        let now = Instant::now();
        // 握手阶段（30s 超时且尚未进入应用层就绪）不得重置失败计数。
        assert_eq!(effective_failure_count_for_retry(4, None, now), 4);
        let short_ready = now.checked_sub(Duration::from_secs(29));
        if let Some(ready_at) = short_ready {
            assert_eq!(effective_failure_count_for_retry(4, Some(ready_at), now), 4);
        }
        let stable_ready = now.checked_sub(Duration::from_secs(30));
        if let Some(ready_at) = stable_ready {
            assert_eq!(effective_failure_count_for_retry(4, Some(ready_at), now), 0);
        }
    }

    #[test]
    fn agent_frame_idle_timeout_scales_with_heartbeat_interval() {
        assert_eq!(agent_frame_idle_timeout(1), AGENT_FRAME_IDLE_TIMEOUT);
        assert_eq!(agent_frame_idle_timeout(30), AGENT_FRAME_IDLE_TIMEOUT);
        assert_eq!(agent_frame_idle_timeout(45), Duration::from_secs(135));
        assert_eq!(agent_frame_idle_timeout(60), Duration::from_mins(3));
        assert_eq!(
            agent_frame_idle_timeout(u64::MAX),
            Duration::from_secs(u64::MAX)
        );
    }

    #[test]
    fn outdated_control_snapshot_and_generation_cannot_roll_back_authority() {
        let controller = ControllerInstanceId::new();
        let current = binding(SessionId::new(), controller);
        let mut state = current.control_state.clone().unwrap();
        let mut bindings = BTreeMap::from([(controller, current)]);
        state.revision = 2;
        state.mode = ControllerControlMode::FullAccess;
        state.source = Some(ControlSource::Local);
        apply_control_state(&mut bindings, &state);
        let mut outdated = state.clone();
        outdated.revision = 1;
        outdated.mode = ControllerControlMode::StepByStep;
        apply_control_state(&mut bindings, &outdated);
        assert_eq!(bindings[&controller].control_state.as_ref(), Some(&state));
        outdated.revision = 10;
        outdated.controller_generation += 1;
        apply_control_state(&mut bindings, &outdated);
        assert_eq!(bindings[&controller].control_state.as_ref(), Some(&state));
    }

    #[test]
    fn missing_stale_and_locally_revoked_write_proofs_are_rejected() {
        let controller = ControllerInstanceId::new();
        let session = SessionId::new();
        let mut current = binding(session, controller);
        current.permission_mode = PermissionMode::ControllerApproved;
        let mut request = authorized_request(
            session,
            controller,
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Set-Content status.txt ok".into(),
                readonly: false,
                timeout_secs: None,
            },
            None,
            ApprovalState::NotRequired,
        );
        request.authorization.permission_mode = PermissionMode::ControllerApproved;
        let state = current.control_state.clone().unwrap();
        let mut bindings = BTreeMap::from([(controller, current)]);
        let policy = DefaultPolicy::default();
        let local = LocalPermissionPolicy::default();
        assert!(verify_authorized_request(&policy, &local, &bindings, request.clone()).is_ok());
        let mut missing = request.clone();
        missing.request.control_proof = None;
        assert!(verify_authorized_request(&policy, &local, &bindings, missing).is_err());
        local
            .permission_control
            .request_control(state, ControllerControlMode::StepByStep)
            .ok();
        assert!(verify_authorized_request(&policy, &local, &bindings, request.clone()).is_err());
        bindings
            .get_mut(&controller)
            .unwrap()
            .control_state
            .as_mut()
            .unwrap()
            .revision += 1;
        assert!(verify_authorized_request(&policy, &local, &bindings, request).is_err());
    }

    #[test]
    fn onsite_disconnect_handle_is_limited_to_current_ai_on_capable_relays() {
        let (sender, receiver) = std_mpsc::channel();
        let sink = AgentEventSink::Legacy(sender);
        let policy = LocalPermissionPolicy::default();
        let session = SessionId::new();
        let ai_id = ControllerInstanceId::new();
        let human_id = ControllerInstanceId::new();
        let ai = binding(session, ai_id);
        let mut human = binding(session, human_id);
        human.controller_kind = remoteops_protocol::ControllerKind::Human;
        let pairs = BTreeMap::from([(ai_id, ai.clone()), (human_id, human)]);
        let mut requests = policy.permission_control.disconnect_requests.subscribe();
        for supported in [false, true] {
            policy
                .permission_control
                .disconnect_supported
                .store(supported, Ordering::SeqCst);
            emit_controller_bindings(Some(&sink), &pairs, &policy);
            let AgentEvent::ControllerBindingsChanged { bindings } = receiver.try_recv().unwrap()
            else {
                panic!("缺少绑定快照");
            };
            for summary in bindings {
                let eligible =
                    supported && summary.controller_kind == remoteops_protocol::ControllerKind::Ai;
                assert_eq!(summary.disconnect_target.is_some(), eligible);
                if let Some(target) = summary.disconnect_target {
                    assert!(!format!("{target:?}").contains(&ai.binding_token));
                    policy
                        .permission_control
                        .disconnect_binding(target)
                        .unwrap();
                    let request = requests.try_recv().unwrap();
                    assert_eq!(request.session_id, session);
                    assert_eq!(request.token, ai.binding_token);
                }
            }
        }
    }

    #[test]
    fn controller_binding_events_forward_modes_and_clear_removed_bindings() {
        let (sender, receiver) = std_mpsc::channel();
        let controller_id = ControllerInstanceId::new();
        let mut current = binding(SessionId::new(), controller_id);
        let local_policy = LocalPermissionPolicy::default();
        let mut bindings = BTreeMap::new();
        for mode in [
            Some(ControllerControlMode::FullAccess),
            Some(ControllerControlMode::Expired),
            Some(ControllerControlMode::StepByStep),
            Some(ControllerControlMode::ReadOnly),
            Some(ControllerControlMode::ExternalApproval),
            None,
        ] {
            current.controller_control_mode = mode;
            bindings.insert(controller_id, current.clone());
            emit_controller_bindings(
                Some(&AgentEventSink::Legacy(sender.clone())),
                &bindings,
                &local_policy,
            );
            let AgentEvent::ControllerBindingsChanged { bindings } = receiver.try_recv().unwrap()
            else {
                panic!("应发送绑定事件");
            };
            assert_eq!(bindings.len(), 1);
            assert_eq!(bindings[0].controller_control_mode, mode);
            assert_eq!(
                bindings[0].permission_mode,
                PermissionMode::ApprovalRequired
            );
            assert!(!bindings[0].full_access_authorized_locally);
        }
        bindings.clear();
        emit_controller_bindings(
            Some(&AgentEventSink::Legacy(sender.clone())),
            &bindings,
            &local_policy,
        );
        assert!(matches!(
            receiver.try_recv().unwrap(),
            AgentEvent::ControllerBindingsChanged { bindings } if bindings.is_empty()
        ));
    }

    #[test]
    fn displayed_full_access_does_not_bypass_request_approval() {
        let session_id = SessionId::new();
        let controller_id = ControllerInstanceId::new();
        let mut current = binding(session_id, controller_id);
        current.controller_control_mode = Some(ControllerControlMode::FullAccess);
        let bindings = BTreeMap::from([(controller_id, current)]);
        let request = authorized_request(
            session_id,
            controller_id,
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Set-Content -Path status.txt -Value ok".to_owned(),
                readonly: false,
                timeout_secs: None,
            },
            None,
            ApprovalState::NotRequired,
        );
        assert!(
            verify_authorized_request(
                &DefaultPolicy::default(),
                &LocalPermissionPolicy::default(),
                &bindings,
                request,
            )
            .is_err()
        );
    }

    #[test]
    fn accepts_only_request_matching_current_relay_binding() {
        let policy = DefaultPolicy::default();
        let session_id = SessionId::new();
        let controller_id = remoteops_domain::ControllerInstanceId::new();
        let mut bindings = BTreeMap::new();
        bindings.insert(controller_id, binding(session_id, controller_id));
        let authorized = authorized_request(
            session_id,
            controller_id,
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Get-Process".to_owned(),
                readonly: true,
                timeout_secs: None,
            },
            None,
            ApprovalState::NotRequired,
        );

        assert!(
            verify_authorized_request(
                &policy,
                &LocalPermissionPolicy::default(),
                &bindings,
                authorized
            )
            .is_ok()
        );
    }

    #[test]
    fn full_access_requires_agent_local_owner_authorization() {
        let policy = DefaultPolicy::default();
        let session_id = SessionId::new();
        let controller_id = ControllerInstanceId::new();
        let owner_id = test_owner_id();
        let mut current_binding = binding(session_id, controller_id);
        current_binding.permission_mode = PermissionMode::FullAccess;
        let mut bindings = BTreeMap::new();
        bindings.insert(controller_id, current_binding);
        let mut authorized = authorized_request(
            session_id,
            controller_id,
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Set-Content -Path status.txt -Value ok".to_owned(),
                readonly: false,
                timeout_secs: None,
            },
            None,
            ApprovalState::NotRequired,
        );
        authorized.authorization.permission_mode = PermissionMode::FullAccess;

        assert!(
            verify_authorized_request(
                &policy,
                &LocalPermissionPolicy::default(),
                &bindings,
                authorized.clone()
            )
            .is_err()
        );

        let local_permission_policy = LocalPermissionPolicy {
            permission_control: AgentPermissionControl::default(),
            active_owner: Arc::new(RwLock::new(None)),
            persistent_full_access_owners: BTreeSet::new(),
            session_full_access_owners: BTreeSet::from([owner_id]),
            ui_language: AgentUiLanguage::default(),
        };
        assert!(
            verify_authorized_request(&policy, &local_permission_policy, &bindings, authorized)
                .is_ok()
        );
    }

    #[test]
    fn controller_approved_request_does_not_require_agent_full_access_toggle() {
        let policy = DefaultPolicy::default();
        let session_id = SessionId::new();
        let controller_id = ControllerInstanceId::new();
        let mut current_binding = binding(session_id, controller_id);
        current_binding.permission_mode = PermissionMode::ControllerApproved;
        let mut bindings = BTreeMap::new();
        bindings.insert(controller_id, current_binding);
        let mut authorized = authorized_request(
            session_id,
            controller_id,
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Set-Content -Path status.txt -Value ok".to_owned(),
                readonly: false,
                timeout_secs: None,
            },
            None,
            ApprovalState::NotRequired,
        );
        authorized.authorization.permission_mode = PermissionMode::ControllerApproved;

        assert!(
            verify_authorized_request(
                &policy,
                &LocalPermissionPolicy::default(),
                &bindings,
                authorized
            )
            .is_ok()
        );
    }

    #[test]
    fn local_permission_control_grants_and_revokes_current_owner() {
        let owner_id = test_owner_id();
        let permission_control = AgentPermissionControl::default();
        let policy =
            LocalPermissionPolicy::from_config(&AgentConfig::default(), permission_control.clone());
        policy.set_active_owner(Some(owner_id));

        assert!(!policy.allows(owner_id, PermissionMode::FullAccess));
        permission_control.set_permission_mode(PermissionMode::FullAccess);
        assert!(policy.allows(owner_id, PermissionMode::FullAccess));
        permission_control.set_permission_mode(PermissionMode::ApprovalRequired);
        assert!(!policy.allows(owner_id, PermissionMode::FullAccess));
    }

    #[test]
    fn loads_persistent_full_access_owner_with_timestamp() {
        let owner_id = test_owner_id();
        let config_file = std::env::temp_dir().join(format!(
            "remoteops-agent-trusted-owner-{}.json",
            RequestId::new()
        ));
        std::fs::write(
            &config_file,
            format!(
                r#"{{"relay":"relay.example.com:7443","trusted_full_access_owners":[{{"owner_id":"{owner_id}","granted_at":"2026-08-06T00:00:00Z"}}]}}"#
            ),
        )
        .expect("应写入测试配置");

        let config = AgentConfig::load_file(Some(&config_file)).expect("应读取可信 Owner 配置");

        assert!(config.trusted_full_access_owners.contains_key(&owner_id));
        let _ = std::fs::remove_file(config_file);
    }

    #[test]
    fn rejects_forged_binding_token_and_source() {
        let policy = DefaultPolicy::default();
        let session_id = SessionId::new();
        let controller_id = remoteops_domain::ControllerInstanceId::new();
        let mut bindings = BTreeMap::new();
        bindings.insert(controller_id, binding(session_id, controller_id));
        let mut forged = authorized_request(
            session_id,
            controller_id,
            RemoteOperation::TestPort {
                host: "127.0.0.1".to_owned(),
                port: 22,
            },
            None,
            ApprovalState::NotRequired,
        );
        forged.authorization.binding_token = "forged".to_owned();
        assert!(
            verify_authorized_request(
                &policy,
                &LocalPermissionPolicy::default(),
                &bindings,
                forged
            )
            .is_err()
        );

        let mut forged = authorized_request(
            session_id,
            controller_id,
            RemoteOperation::TestPort {
                host: "127.0.0.1".to_owned(),
                port: 22,
            },
            None,
            ApprovalState::NotRequired,
        );
        forged.request.source = EventSource::Human;
        assert!(
            verify_authorized_request(
                &policy,
                &LocalPermissionPolicy::default(),
                &bindings,
                forged
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_client_approval_without_relay_approved_claim() {
        let policy = DefaultPolicy::default();
        let session_id = SessionId::new();
        let controller_id = remoteops_domain::ControllerInstanceId::new();
        let mut bindings = BTreeMap::new();
        bindings.insert(controller_id, binding(session_id, controller_id));
        let forged = authorized_request(
            session_id,
            controller_id,
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Remove-Item C:\\temp\\a.txt".to_owned(),
                readonly: false,
                timeout_secs: None,
            },
            Some(ApprovalId::new()),
            ApprovalState::NotRequired,
        );

        assert!(
            verify_authorized_request(
                &policy,
                &LocalPermissionPolicy::default(),
                &bindings,
                forged
            )
            .is_err()
        );
    }

    #[test]
    fn tracks_ai_and_human_bindings_for_same_session() {
        let session_id = SessionId::new();
        let ai_id = remoteops_domain::ControllerInstanceId::new();
        let human_id = remoteops_domain::ControllerInstanceId::new();
        let mut bindings = BTreeMap::new();
        let ai_binding = binding(session_id, ai_id);
        let mut human_binding = binding(session_id, human_id);
        human_binding.controller_kind = ControllerKind::Human;
        human_binding.binding_token = "human-binding-token".to_owned();

        bindings.insert(ai_id, ai_binding.clone());
        bindings.insert(human_id, human_binding.clone());
        let local_permission_policy = LocalPermissionPolicy {
            permission_control: AgentPermissionControl::new(PermissionMode::FullAccess),
            ..LocalPermissionPolicy::default()
        };

        assert_eq!(bindings.len(), 2);
        assert_eq!(active_controller_owner_count(&bindings), 1);
        assert!(revoke_controller_binding(
            &mut bindings,
            session_id,
            &ai_binding.binding_token,
        ));
        assert_eq!(bindings.len(), 1);
        assert_eq!(active_controller_owner_count(&bindings), 1);
        assert_eq!(bindings.get(&human_id), Some(&human_binding));
        assert_eq!(
            local_permission_policy.permission_control.permission_mode(),
            PermissionMode::FullAccess
        );

        assert!(revoke_controller_binding(
            &mut bindings,
            session_id,
            &human_binding.binding_token,
        ));
        assert_eq!(
            local_permission_policy.permission_control.permission_mode(),
            PermissionMode::FullAccess
        );
    }

    #[test]
    fn agent_normalizes_structured_serial_query_readonly_claim() {
        let policy = DefaultPolicy::default();
        let operation = RemoteOperation::RunSerialQuery {
            serial_session_id: "serial-1".to_owned(),
            command: "display version".to_owned(),
            line_ending: remoteops_domain::SerialLineEnding::Cr,
            profile: remoteops_domain::SerialTerminalProfile::HuaweiVrp,
            overall_timeout_millis: 30_000,
            idle_timeout_millis: 1_200,
            max_bytes: 128 * 1024,
            max_pages: 50,
            readonly: false,
        };

        assert!(matches!(
            normalize_operation(&policy, operation),
            RemoteOperation::RunSerialQuery { readonly: true, .. }
        ));
    }

    #[test]
    fn persistent_shell_request_must_match_runtime_shell_and_session() {
        let session_id = SessionId::new();
        assert!(
            validate_shell_binding(
                session_id,
                ShellKind::PowerShell,
                session_id,
                ShellKind::PowerShell,
            )
            .is_ok()
        );
        assert!(
            validate_shell_binding(
                session_id,
                ShellKind::PowerShell,
                session_id,
                ShellKind::Cmd,
            )
            .is_err()
        );
        assert!(
            validate_shell_binding(
                session_id,
                ShellKind::PowerShell,
                SessionId::new(),
                ShellKind::PowerShell,
            )
            .is_err()
        );
    }

    fn shell_test_state(
        shell_sessions: Arc<Mutex<BTreeMap<ShellId, ShellRuntime>>>,
    ) -> RequestRuntimeState {
        RequestRuntimeState {
            protocol_version: PROTOCOL_VERSION,
            desktop_close: None,
            binding_token: String::new(),
            log_observer: None,
            file_commit: FileCommitControl::default(),
            shell_sessions,
            serial_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            file_uploads: Arc::new(Mutex::new(BTreeMap::new())),
            used_credential_envelopes: Arc::new(Mutex::new(BTreeSet::new())),
            visual_provider: default_visual_provider(),
            boundary: Arc::new(runtime::RuntimeBoundary::default()),
        }
    }

    async fn execute_test_shell_request(
        runtime_state: &RequestRuntimeState,
        session_id: SessionId,
        operation: RemoteOperation,
    ) -> (TaskTerminal, RemoteResponse) {
        let request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Human,
            operation,
            approval_id: None,
            payload_base64: None,
        };
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let terminal = execute_request(
            &SystemDevice::new(),
            &sender,
            &Arc::new(AtomicU64::new(1)),
            runtime_state,
            AgentInstanceId::new(),
            &CredentialEncryptionKeyPair::generate(),
            request,
            &AtomicTaskTerminal::running(),
        )
        .await;
        let response = std::iter::from_fn(|| receiver.try_recv().ok())
            .find_map(|message| match message {
                WireMessage::RemoteResponse(response) => Some(response),
                _ => None,
            })
            .expect("执行请求应返回终态响应");
        (terminal, response)
    }

    fn lifecycle_test_shell() -> ShellKind {
        if cfg!(windows) {
            ShellKind::Cmd
        } else {
            ShellKind::System
        }
    }

    async fn observed_shell_exchange(
        state: &RequestRuntimeState,
        sequence: &Arc<AtomicU64>,
        session: SessionId,
        operation: RemoteOperation,
    ) -> (RemoteResponse, Vec<WireMessage>) {
        let request = metadata_shell_request(session, operation);
        let shell = observed_request_shell(&request, &state.shell_sessions).await;
        state
            .log_observer
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .record_request(&request, shell);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        execute_request(
            &SystemDevice::new(),
            &sender,
            sequence,
            state,
            AgentInstanceId::new(),
            &CredentialEncryptionKeyPair::generate(),
            request,
            &AtomicTaskTerminal::running(),
        )
        .await;
        let messages: Vec<_> = std::iter::from_fn(|| receiver.try_recv().ok()).collect();
        for message in &messages {
            state
                .log_observer
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .observe(message);
        }
        let response = messages
            .iter()
            .find_map(|message| match message {
                WireMessage::RemoteResponse(response) => Some(response.clone()),
                _ => None,
            })
            .unwrap();
        (response, messages)
    }

    #[tokio::test]
    async fn shell_response_projection_preserves_wire_contract_and_genuine_json_output() {
        let mut state = shell_test_state(Arc::new(Mutex::new(BTreeMap::new())));
        let (sender, receiver) = std::sync::mpsc::channel();
        state.log_observer = Some(Arc::new(std::sync::Mutex::new(
            operation_log::LogObserver::new(Some(sender)),
        )));
        let sequence = Arc::new(AtomicU64::new(1));
        let owner = SessionId::new();
        let shell = lifecycle_test_shell();
        let (opened, _) = observed_shell_exchange(
            &state,
            &sequence,
            owner,
            RemoteOperation::OpenShell { shell },
        )
        .await;
        let resource = opened.details.as_ref().unwrap()["shell_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let shell_id: ShellId = resource.parse().unwrap();
        let literal = r#"{"shell_id":"user-output","shell_closed":false}"#;
        let command = if cfg!(windows) {
            // CMD首次输出前存在无换行提示符，先结束该行，让JSON成为独立完整行。
            format!("echo. & echo {literal}")
        } else {
            format!("printf '%s' '{literal}'")
        };
        let (ran, wire) = observed_shell_exchange(
            &state,
            &sequence,
            owner,
            RemoteOperation::RunShellCommand {
                shell_id,
                shell,
                command,
                readonly: true,
                timeout_secs: None,
            },
        )
        .await;
        let (closed, _) = observed_shell_exchange(
            &state,
            &sequence,
            owner,
            RemoteOperation::CloseShell { shell_id },
        )
        .await;
        close_agent_resources(&state.shell_sessions, &state.serial_sessions).await;
        assert_eq!(ran.exit_code, Some(0));
        assert_eq!(ran.details.as_ref().unwrap()["shell_id"], resource);
        assert_eq!(ran.details.as_ref().unwrap()["shell_closed"], false);
        assert!(wire.iter().any(
            |message| matches!(message, WireMessage::RemoteEvent(RemoteEvent {
            payload: EventPayload::OutputChunk { text, stderr: false }, ..
        }) if serde_json::from_str::<serde_json::Value>(text).ok().as_ref() == ran.details.as_ref())
        ));
        assert!(closed.summary.contains(&resource));
        let rows: Vec<_> = receiver
            .try_iter()
            .filter_map(|event| match event {
                AgentEvent::OperationPresentation { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert!(rows.iter().any(|text| text.contains("持久终端已打开")));
        assert!(
            rows.iter().any(|text| text == literal),
            "synthetic stdout={:?}; presentation={:?}",
            ran.summary.replace(&resource, "[test-resource]"),
            rows.iter()
                .map(|text| text.replace(&resource, "[test-resource]"))
                .collect::<Vec<_>>()
        );
        assert!(rows.iter().any(|text| text == "持久终端已关闭"));
        assert!(rows.iter().all(|text| !text.contains(&resource)));
    }

    fn metadata_shell_request(session_id: SessionId, operation: RemoteOperation) -> RemoteRequest {
        RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Human,
            operation,
            approval_id: None,
            payload_base64: None,
        }
    }

    #[tokio::test]
    async fn observed_shell_kind_uses_live_resources_and_cleans_session_and_closed_handles() {
        let sessions = Arc::new(Mutex::new(BTreeMap::new()));
        let state = shell_test_state(sessions.clone());
        let owner = SessionId::new();
        let other_owner = SessionId::new();
        let shell = lifecycle_test_shell();
        let (_, first) =
            execute_test_shell_request(&state, owner, RemoteOperation::OpenShell { shell }).await;
        assert!(first.error_code.is_none());
        let first_id: ShellId = first.details.unwrap()["shell_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let lookup = metadata_shell_request(
            owner,
            RemoteOperation::RunShellCommand {
                shell_id: first_id,
                shell: ShellKind::PowerShell,
                command: "echo metadata only; no execution".into(),
                readonly: true,
                timeout_secs: None,
            },
        );
        assert_eq!(
            observed_request_shell(&lookup, &sessions).await,
            Some(operation_log::normalize_observed_shell(shell))
        );
        let cross_session = metadata_shell_request(
            other_owner,
            RemoteOperation::CloseShell { shell_id: first_id },
        );
        assert_eq!(
            observed_request_shell(&cross_session, &sessions).await,
            None
        );
        let unknown = metadata_shell_request(
            owner,
            RemoteOperation::CloseShell {
                shell_id: ShellId::new(),
            },
        );
        assert_eq!(observed_request_shell(&unknown, &sessions).await, None);
        let other_shell = if cfg!(windows) {
            ShellKind::WindowsPowerShell
        } else {
            ShellKind::System
        };
        let (_, second) = execute_test_shell_request(
            &state,
            other_owner,
            RemoteOperation::OpenShell { shell: other_shell },
        )
        .await;
        assert!(second.error_code.is_none());
        let second_id: ShellId = second.details.unwrap()["shell_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let second_lookup = metadata_shell_request(
            other_owner,
            RemoteOperation::CloseShell {
                shell_id: second_id,
            },
        );
        assert_eq!(
            observed_request_shell(&second_lookup, &sessions).await,
            Some(operation_log::normalize_observed_shell(other_shell))
        );
        close_session_resources(&sessions, &state.serial_sessions, owner).await;
        assert_eq!(observed_request_shell(&lookup, &sessions).await, None);
        assert_eq!(
            observed_request_shell(&second_lookup, &sessions).await,
            Some(operation_log::normalize_observed_shell(other_shell))
        );
        // 已关闭但尚未被表清理的句柄也不再声称能执行该 Shell。
        let closing = sessions
            .lock()
            .await
            .get(&second_id)
            .unwrap()
            .session
            .clone();
        closing.close().await.unwrap();
        assert_eq!(
            observed_request_shell(&second_lookup, &sessions).await,
            None
        );
        close_agent_resources(&sessions, &state.serial_sessions).await;
        assert!(sessions.lock().await.is_empty());
    }

    #[tokio::test]
    async fn human_detach_preserves_ai_shell_in_same_session() {
        let sessions = Arc::new(Mutex::new(BTreeMap::new()));
        let mut state = shell_test_state(sessions.clone());
        let session = SessionId::new();
        let shell = if cfg!(windows) {
            ShellKind::Cmd
        } else {
            ShellKind::System
        };
        for owner in ["ai", "human"] {
            state.binding_token = owner.to_owned();
            let (_, opened) =
                execute_test_shell_request(&state, session, RemoteOperation::OpenShell { shell })
                    .await;
            assert!(opened.error_code.is_none());
        }
        close_owned_resources(&sessions, &state.serial_sessions, session, Some("human")).await;
        {
            let remaining = sessions.lock().await;
            assert_eq!(remaining.len(), 1);
            let ai = remaining.values().next().unwrap();
            assert_eq!(ai.owner_binding, "ai");
            assert!(!ai.session.is_closed());
        }
        close_session_resources(&sessions, &state.serial_sessions, session).await;
    }

    #[tokio::test]
    async fn successful_shell_open_publishes_actual_resource_context_only_after_creation() {
        let mut state = shell_test_state(Arc::new(Mutex::new(BTreeMap::new())));
        let (sender, receiver) = std::sync::mpsc::channel();
        state.log_observer = Some(Arc::new(std::sync::Mutex::new(
            operation_log::LogObserver::new(Some(sender)),
        )));
        let shell = lifecycle_test_shell();
        let (_, response) = execute_test_shell_request(
            &state,
            SessionId::new(),
            RemoteOperation::OpenShell { shell },
        )
        .await;
        let resource = response.details.as_ref().unwrap()["shell_id"]
            .as_str()
            .unwrap();
        assert!(receiver.try_iter().any(|event| matches!(event,
            AgentEvent::OperationContext { request_id, resource_id: Some(id), shell: Some(actual), .. }
                if request_id == response.request_id && id == resource && actual == operation_log::normalize_observed_shell(shell)
        )));
        close_agent_resources(&state.shell_sessions, &state.serial_sessions).await;
    }

    #[tokio::test]
    async fn opening_shell_prunes_closed_entries_before_global_and_session_quota() {
        let shell = lifecycle_test_shell();
        let session_id = SessionId::new();
        let session = SystemDevice::new()
            .open_interactive_shell(shell)
            .await
            .unwrap();
        session.close().await.unwrap();
        let runtime = ShellRuntime {
            owner_binding: String::new(),
            session_id,
            shell,
            session,
            identity: Arc::new(()),
        };
        let sessions = Arc::new(Mutex::new(
            (0..MAX_SHELL_SESSIONS)
                .map(|_| (ShellId::new(), runtime.clone()))
                .collect(),
        ));
        let state = shell_test_state(sessions.clone());
        let (terminal, response) =
            execute_test_shell_request(&state, session_id, RemoteOperation::OpenShell { shell })
                .await;
        assert_eq!(terminal, TaskTerminal::Completed);
        assert!(response.error_code.is_none());
        assert_eq!(sessions.lock().await.len(), 1);
        close_agent_resources(&sessions, &state.serial_sessions).await;
    }

    #[tokio::test]
    async fn failed_shell_command_removes_closed_runtime_and_reports_shell_closed() {
        let shell = lifecycle_test_shell();
        let session_id = SessionId::new();
        let shell_id = ShellId::new();
        let session = SystemDevice::new()
            .open_interactive_shell(shell)
            .await
            .unwrap();
        session.interrupt().await.unwrap();
        let state = shell_test_state(Arc::new(Mutex::new(BTreeMap::from([(
            shell_id,
            ShellRuntime {
                owner_binding: String::new(),
                session_id,
                shell,
                session,
                identity: Arc::new(()),
            },
        )]))));
        let (terminal, response) = execute_test_shell_request(
            &state,
            session_id,
            RemoteOperation::RunShellCommand {
                shell_id,
                shell,
                command: "echo must-not-run".to_owned(),
                readonly: false,
                timeout_secs: None,
            },
        )
        .await;
        assert_eq!(terminal, TaskTerminal::Failed);
        assert!(response.error_code.is_some());
        assert_eq!(response.details.unwrap()["shell_closed"], true);
        assert!(state.shell_sessions.lock().await.is_empty());
    }

    #[tokio::test]
    async fn shell_cleanup_preserves_replacement_and_only_prunes_closed_sessions() {
        let shell = lifecycle_test_shell();
        let device = SystemDevice::new();
        let old = ShellRuntime {
            owner_binding: String::new(),
            session_id: SessionId::new(),
            shell,
            session: device.open_interactive_shell(shell).await.unwrap(),
            identity: Arc::new(()),
        };
        old.session.close().await.unwrap();
        let replacement = ShellRuntime {
            owner_binding: String::new(),
            session_id: old.session_id,
            shell,
            session: device.open_interactive_shell(shell).await.unwrap(),
            identity: Arc::new(()),
        };
        let shell_id = ShellId::new();
        let sessions = Arc::new(Mutex::new(BTreeMap::from([
            (shell_id, replacement.clone()),
            (ShellId::new(), old.clone()),
        ])));
        remove_shell_runtime(&sessions, shell_id, &old).await;
        prune_closed_shells(&sessions).await;
        assert_eq!(sessions.lock().await.len(), 1);
        assert!(!replacement.session.is_closed());
        close_agent_resources(&sessions, &Arc::new(Mutex::new(BTreeMap::new()))).await;
    }

    struct MockAgentSerialPort {
        input: Mutex<mpsc::UnboundedReceiver<Result<Vec<u8>, remoteops_device::DeviceError>>>,
        started: Arc<Notify>,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for MockAgentSerialPort {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    #[async_trait]
    impl AgentSerialPort for MockAgentSerialPort {
        async fn read(&self, _: usize) -> Result<Vec<u8>, remoteops_device::DeviceError> {
            self.started.notify_one();
            self.input.lock().await.recv().await.unwrap_or_else(|| {
                Err(remoteops_device::DeviceError::Operation(
                    "模拟串口已断开".to_owned(),
                ))
            })
        }

        async fn write(&self, bytes: Vec<u8>) -> Result<usize, remoteops_device::DeviceError> {
            Ok(bytes.len())
        }
    }

    struct MockSerialControls {
        input: mpsc::UnboundedSender<Result<Vec<u8>, remoteops_device::DeviceError>>,
        started: Arc<Notify>,
        dropped: Arc<AtomicBool>,
        cancelled: Arc<AtomicBool>,
        reader_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    }

    async fn register_mock_serial(
        serial_sessions: &Arc<Mutex<BTreeMap<SerialSessionId, SerialRuntime>>>,
        serial_session_id: SerialSessionId,
        session_id: SessionId,
        sender: mpsc::UnboundedSender<WireMessage>,
    ) -> MockSerialControls {
        let (input, receiver) = mpsc::unbounded_channel();
        let started = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let port: Arc<dyn AgentSerialPort> = Arc::new(MockAgentSerialPort {
            input: Mutex::new(receiver),
            started: started.clone(),
            dropped: dropped.clone(),
        });
        let transcript = Arc::new(Mutex::new(SerialTranscript::default()));
        let activity = Arc::new(Notify::new());
        let mut sessions = serial_sessions.lock().await;
        let reader = spawn_serial_reader(
            None,
            serial_session_id,
            session_id,
            RequestId::new(),
            EventSource::Human,
            port.clone(),
            transcript.clone(),
            activity.clone(),
            cancelled.clone(),
            serial_sessions.clone(),
            sender,
            Arc::new(AtomicU64::new(1)),
        );
        let reader_task = Arc::new(Mutex::new(Some(reader)));
        sessions.insert(
            serial_session_id,
            SerialRuntime {
                owner_binding: String::new(),
                session_id,
                port_name: "mock-port".to_owned(),
                writable: true,
                port,
                transcript,
                activity,
                operation_lock: Arc::new(Mutex::new(())),
                cancelled: cancelled.clone(),
                reader_task: reader_task.clone(),
            },
        );
        MockSerialControls {
            input,
            started,
            dropped,
            cancelled,
            reader_task,
        }
    }

    async fn wait_for_flag(flag: &AtomicBool) {
        timeout(Duration::from_secs(2), async {
            while !flag.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("生命周期状态应及时更新");
    }

    #[tokio::test]
    async fn serial_reader_releases_session_on_closed_sender_and_read_failure() {
        for read_failure in [false, true] {
            let sessions = Arc::new(Mutex::new(BTreeMap::new()));
            let (sender, receiver) = mpsc::unbounded_channel();
            let serial_id = SerialSessionId::new();
            let controls =
                register_mock_serial(&sessions, serial_id, SessionId::new(), sender).await;
            controls.started.notified().await;
            let result = if read_failure {
                Err(remoteops_device::DeviceError::Operation(
                    "模拟读取失败".to_owned(),
                ))
            } else {
                drop(receiver);
                Ok(b"late bytes".to_vec())
            };
            controls.input.send(result).expect("模拟读取应仍在等待");
            let reader = controls.reader_task.lock().await.take().unwrap();
            timeout(Duration::from_secs(2), reader)
                .await
                .expect("读取任务应结束")
                .expect("读取任务不应 panic");
            assert!(sessions.lock().await.is_empty());
            assert!(controls.cancelled.load(Ordering::Acquire));
            assert!(controls.dropped.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn connection_resource_cleanup_waits_for_serial_read_and_closes_idle_shell() {
        let shell = if cfg!(windows) {
            ShellKind::Cmd
        } else {
            ShellKind::System
        };
        let session = SystemDevice::new()
            .open_interactive_shell(shell)
            .await
            .unwrap();
        let shell_sessions = Arc::new(Mutex::new(BTreeMap::from([(
            ShellId::new(),
            ShellRuntime {
                owner_binding: String::new(),
                session_id: SessionId::new(),
                shell,
                session: session.clone(),
                identity: Arc::new(()),
            },
        )])));
        let serial_sessions = Arc::new(Mutex::new(BTreeMap::new()));
        let (sender, _receiver) = mpsc::unbounded_channel();
        let controls = register_mock_serial(
            &serial_sessions,
            SerialSessionId::new(),
            SessionId::new(),
            sender,
        )
        .await;
        controls.started.notified().await;
        let shells = shell_sessions.clone();
        let serials = serial_sessions.clone();
        let cleanup = tokio::spawn(async move { close_agent_resources(&shells, &serials).await });
        wait_for_flag(&controls.cancelled).await;
        assert!(!cleanup.is_finished(), "不得把仍在读取的句柄误报为已释放");
        controls.input.send(Ok(Vec::new())).unwrap();
        timeout(Duration::from_secs(2), cleanup)
            .await
            .expect("设备清理应及时完成")
            .unwrap();
        assert!(session.is_closed());
        assert!(shell_sessions.lock().await.is_empty());
        assert!(serial_sessions.lock().await.is_empty());
        assert!(controls.dropped.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn old_serial_reader_does_not_remove_replacement_session() {
        let sessions = Arc::new(Mutex::new(BTreeMap::new()));
        let serial_id = SerialSessionId::new();
        let session_id = SessionId::new();
        let (old_sender, old_receiver) = mpsc::unbounded_channel();
        let old = register_mock_serial(&sessions, serial_id, session_id, old_sender).await;
        old.started.notified().await;
        let (new_sender, _new_receiver) = mpsc::unbounded_channel();
        let new = register_mock_serial(&sessions, serial_id, session_id, new_sender).await;
        new.started.notified().await;
        drop(old_receiver);
        old.input.send(Ok(Vec::new())).unwrap();
        let reader = old.reader_task.lock().await.take().unwrap();
        timeout(Duration::from_secs(2), reader)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sessions.lock().await.len(), 1);
        assert!(!new.cancelled.load(Ordering::Acquire));
        assert!(old.dropped.load(Ordering::Acquire));
        new.input.send(Ok(Vec::new())).unwrap();
        close_session_resources(
            &Arc::new(Mutex::new(BTreeMap::new())),
            &sessions,
            session_id,
        )
        .await;
        assert!(new.dropped.load(Ordering::Acquire));
        assert!(sessions.lock().await.is_empty());
    }

    #[test]
    fn serial_output_is_redacted_before_remote_event_delivery() {
        let output = serial_output_for_remote_event(
            b"snmp-agent community read private-community\r\npassword cipher super-secret\r\n",
        );

        assert!(!output.contains("private-community"));
        assert!(!output.contains("super-secret"));
        assert!(output.contains("[敏感行已遮盖]"));
        assert_eq!(
            serial_output_for_remote_event(&[0xff, 0xfe]),
            "[binary serial output: 2 bytes]"
        );
    }

    #[derive(Default)]
    struct RecordingSshProvider {
        commands: std::sync::Mutex<Vec<String>>,
        passwords: std::sync::Mutex<Vec<Option<String>>>,
    }

    #[async_trait]
    impl SshProvider for RecordingSshProvider {
        async fn run_command(
            &self,
            _host: &str,
            _port: u16,
            _username: &str,
            password: Option<&str>,
            _identity_file: Option<&str>,
            _known_hosts_file: Option<&str>,
            command: &str,
            _timeout_seconds: u64,
        ) -> Result<remoteops_device::CommandResult, remoteops_device::DeviceError> {
            self.commands
                .lock()
                .expect("SSH 命令记录锁不应损坏")
                .push(command.to_owned());
            self.passwords
                .lock()
                .expect("SSH 密码记录锁不应损坏")
                .push(password.map(str::to_owned));
            Ok(remoteops_device::CommandResult {
                stdout: "ok".to_owned(),
                stderr: String::new(),
                exit_code: Some(0),
                truncated: false,
                omitted_bytes: 0,
            })
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)] // 同一场景核对授权边界与新增流式转发，不拆散共享凭据与策略。
    async fn agent_ssh_gate_uses_relay_verified_permission_and_approval() {
        let policy = DefaultPolicy::default();
        let session_id = SessionId::new();
        let controller_id = ControllerInstanceId::new();
        let operation = RemoteOperation::RunSsh {
            host: "192.0.2.10".to_owned(),
            port: 22,
            username: "operator".to_owned(),
            identity_file: None,
            known_hosts_file: None,
            command: "system-view".to_owned(),
            readonly: false,
        };

        let mut bindings = BTreeMap::new();
        bindings.insert(controller_id, binding(session_id, controller_id));
        let unapproved = authorized_request(
            session_id,
            controller_id,
            operation.clone(),
            None,
            ApprovalState::NotRequired,
        );
        assert!(
            verify_authorized_request(
                &policy,
                &LocalPermissionPolicy::default(),
                &bindings,
                unapproved,
            )
            .is_err()
        );

        let approved = authorized_request(
            session_id,
            controller_id,
            operation.clone(),
            Some(ApprovalId::new()),
            ApprovalState::Approved,
        );
        let approved = verify_authorized_request(
            &policy,
            &LocalPermissionPolicy::default(),
            &bindings,
            approved,
        )
        .expect("Relay 已批准的 SSH 命令应通过 Agent 最终校验");
        let transfer_root = test_state_file("ssh-provider").with_extension("dir");
        let device = SystemDevice::with_transfer_root(&transfer_root).expect("应创建交换目录");
        let ssh_provider = RecordingSshProvider::default();
        let runtime_state = RequestRuntimeState {
            protocol_version: PROTOCOL_VERSION,
            desktop_close: None,
            binding_token: String::new(),
            log_observer: None,
            file_commit: FileCommitControl::default(),
            shell_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            serial_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            file_uploads: Arc::new(Mutex::new(BTreeMap::new())),
            used_credential_envelopes: Arc::new(Mutex::new(BTreeSet::new())),
            visual_provider: default_visual_provider(),
            boundary: Arc::new(runtime::RuntimeBoundary::default()),
        };
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let credential_encryption = CredentialEncryptionKeyPair::generate();
        let response = execute_operation(
            &device,
            &ssh_provider,
            &approved,
            &runtime_state,
            AgentInstanceId::new(),
            &credential_encryption,
            &sender,
            &Arc::new(AtomicU64::new(1)),
        )
        .await
        .expect("Relay 已批准的 SSH 修改命令应到达设备适配器");
        assert_eq!(response.exit_code, Some(0));
        let execution = &response.details.expect("SSH 必须返回执行诊断")["ssh_execution"];
        assert_eq!(execution["backend"], "unknown");
        assert_eq!(execution["selection_reason"], "provider_did_not_report");
        assert_eq!(execution["execution_mode"], "exec_no_pty");
        assert!(execution["error_category"].is_null());
        let streamed = receiver.try_recv().expect("SSH 输出应经过共同流式转发器");
        assert!(
            matches!(streamed, WireMessage::RemoteEvent(RemoteEvent { payload: EventPayload::OutputChunk { stderr: false, text }, .. }) if text == "ok")
        );
        assert_eq!(
            ssh_provider
                .commands
                .lock()
                .expect("SSH 命令记录锁不应损坏")
                .as_slice(),
            ["system-view"]
        );
        let _ = fs::remove_dir_all(transfer_root);

        let mut controller_approved_binding = binding(session_id, controller_id);
        controller_approved_binding.permission_mode = PermissionMode::ControllerApproved;
        bindings.insert(controller_id, controller_approved_binding);
        let mut controller_approved = authorized_request(
            session_id,
            controller_id,
            operation,
            None,
            ApprovalState::NotRequired,
        );
        controller_approved.authorization.permission_mode = PermissionMode::ControllerApproved;
        assert!(
            verify_authorized_request(
                &policy,
                &LocalPermissionPolicy::default(),
                &bindings,
                controller_approved,
            )
            .is_ok()
        );
    }

    #[tokio::test]
    async fn encrypted_ssh_password_is_bound_and_consumed_once() {
        let agent_instance_id = AgentInstanceId::new();
        let session_id = SessionId::new();
        let credential_encryption = CredentialEncryptionKeyPair::generate();
        let operation = RemoteOperation::RunSsh {
            host: "192.0.2.10".to_owned(),
            port: 22,
            username: "admin".to_owned(),
            identity_file: None,
            known_hosts_file: None,
            command: "display version".to_owned(),
            readonly: true,
        };
        let envelope_id = RequestId::new();
        let context = CredentialEncryptionContext {
            protocol_version: 22,
            agent_instance_id,
            session_id,
            envelope_id,
            host: "192.0.2.10".to_owned(),
            port: 22,
            username: "admin".to_owned(),
            command_sha256: sha256_bytes(b"display version"),
        };
        let encrypted = remoteops_protocol::seal_credential(
            credential_encryption.public_key_base64(),
            credential_encryption.key_id(),
            &context,
            b"switch-secret",
        )
        .expect("测试密码应可加密");
        let request = RemoteRequest {
            control_proof: None,
            request_id: RequestId::new(),
            session_id,
            source: EventSource::Ai,
            operation,
            approval_id: None,
            payload_base64: Some(
                BASE64.encode(serde_json::to_vec(&encrypted).expect("加密载荷应可编码")),
            ),
        };
        let runtime_state = RequestRuntimeState {
            protocol_version: 22,
            desktop_close: None,
            binding_token: String::new(),
            log_observer: None,
            file_commit: FileCommitControl::default(),
            shell_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            serial_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            file_uploads: Arc::new(Mutex::new(BTreeMap::new())),
            used_credential_envelopes: Arc::new(Mutex::new(BTreeSet::new())),
            visual_provider: default_visual_provider(),
            boundary: Arc::new(runtime::RuntimeBoundary::default()),
        };
        let transfer_root = test_state_file("encrypted-ssh").with_extension("dir");
        let device = SystemDevice::with_transfer_root(&transfer_root).expect("应创建交换目录");
        let ssh_provider = RecordingSshProvider::default();
        let (sender, _receiver) = mpsc::unbounded_channel();
        execute_operation(
            &device,
            &ssh_provider,
            &request,
            &runtime_state,
            agent_instance_id,
            &credential_encryption,
            &sender,
            &Arc::new(AtomicU64::new(1)),
        )
        .await
        .expect("Agent 应解密并执行密码 SSH");
        assert_eq!(
            ssh_provider
                .passwords
                .lock()
                .expect("SSH 密码记录锁不应损坏")
                .as_slice(),
            [Some("switch-secret".to_owned())]
        );
        assert!(
            execute_operation(
                &device,
                &ssh_provider,
                &request,
                &runtime_state,
                agent_instance_id,
                &credential_encryption,
                &sender,
                &Arc::new(AtomicU64::new(2)),
            )
            .await
            .is_err(),
            "同一加密载荷不得再次消费"
        );
        let _ = fs::remove_dir_all(transfer_root);
    }
    struct EarlyEchoSerialPort {
        input: Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
        echo: mpsc::UnboundedSender<Vec<u8>>,
        release_write: Arc<Notify>,
        fail_write: bool,
    }
    #[async_trait]
    impl AgentSerialPort for EarlyEchoSerialPort {
        async fn read(&self, _: usize) -> Result<Vec<u8>, remoteops_device::DeviceError> {
            match timeout(Duration::from_millis(20), self.input.lock().await.recv()).await {
                Ok(Some(bytes)) => Ok(bytes),
                Ok(None) => Err(remoteops_device::DeviceError::Operation(
                    "模拟串口已关闭".into(),
                )),
                Err(_) => Ok(Vec::new()),
            }
        }
        async fn write(&self, bytes: Vec<u8>) -> Result<usize, remoteops_device::DeviceError> {
            self.echo.send(bytes.clone()).expect("模拟 reader 必须存活");
            self.release_write.notified().await;
            if self.fail_write {
                Err(remoteops_device::DeviceError::Operation(
                    "模拟部分写入后失败".into(),
                ))
            } else {
                Ok(bytes.len())
            }
        }
    }
    fn assert_serial_logs_hide_secret(
        receiver: &crate::BoundedAgentEventReceiver,
        secret: &str,
    ) -> bool {
        let mut summary = false;
        while let Ok(event) = receiver.try_recv() {
            let event = match event {
                AgentEvent::ScopedOperation { event, .. } => *event,
                event => event,
            };
            if let AgentEvent::OperationLog(log) = event {
                assert!(!log.message.contains(secret));
                summary |= log.message.contains("使用结构化串口查询展示命令")
                    || log.message.contains("串口已发送");
            }
        }
        summary
    }
    async fn early_serial_echo(receiver: &mut mpsc::UnboundedReceiver<WireMessage>) -> String {
        let event = timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            WireMessage::RemoteEvent(RemoteEvent {
                payload: EventPayload::OutputChunk { text, .. },
                ..
            }) => text,
            other => panic!("预期 reader 实际输出，得到 {other:?}"),
        }
    }
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // 同时覆盖真实 reader 与阻塞 write 的成功/部分失败时序，不能拆成预先脱敏的假事件。
    async fn serial_write_hides_echo_before_io_completes_and_after_partial_failure() {
        for fail_write in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let device = Arc::new(SystemDevice::with_transfer_root(directory.path()).unwrap());
            let (local_sender, local_receiver) = bounded_agent_events(128);
            let observer = Arc::new(std::sync::Mutex::new(
                operation_log::LogObserver::with_sink(Some(AgentEventSink::Bounded(local_sender))),
            ));
            let session_id = SessionId::new();
            let serial_id = SerialSessionId::new();
            let request_id = RequestId::new();
            observer.lock().unwrap().open_serial(
                session_id,
                serial_id,
                request_id,
                EventSource::Human,
            );
            let (echo, input) = mpsc::unbounded_channel();
            let release_write = Arc::new(Notify::new());
            let port: Arc<dyn AgentSerialPort> = Arc::new(EarlyEchoSerialPort {
                input: Mutex::new(input),
                echo: echo.clone(),
                release_write: release_write.clone(),
                fail_write,
            });
            let serial_sessions = Arc::new(Mutex::new(BTreeMap::new()));
            let cancelled = Arc::new(AtomicBool::new(false));
            let transcript = Arc::new(Mutex::new(SerialTranscript::default()));
            let activity = Arc::new(Notify::new());
            let (sender, mut wire) = mpsc::unbounded_channel();
            let sequence = Arc::new(AtomicU64::new(1));
            let reader = spawn_serial_reader(
                Some(observer.clone()),
                serial_id,
                session_id,
                request_id,
                EventSource::Human,
                port.clone(),
                transcript.clone(),
                activity.clone(),
                cancelled.clone(),
                serial_sessions.clone(),
                sender.clone(),
                sequence.clone(),
            );
            let runtime = SerialRuntime {
                owner_binding: String::new(),
                session_id,
                port_name: "early-echo-mock".into(),
                writable: true,
                port,
                transcript,
                activity,
                operation_lock: Arc::new(Mutex::new(())),
                cancelled,
                reader_task: Arc::new(Mutex::new(Some(reader))),
            };
            serial_sessions
                .lock()
                .await
                .insert(serial_id, runtime.clone());
            let state = RequestRuntimeState {
                protocol_version: PROTOCOL_VERSION,
                desktop_close: None,
                binding_token: String::new(),
                log_observer: Some(observer),
                file_commit: FileCommitControl::default(),
                shell_sessions: Arc::new(Mutex::new(BTreeMap::new())),
                serial_sessions,
                file_uploads: Arc::new(Mutex::new(BTreeMap::new())),
                used_credential_envelopes: Arc::new(Mutex::new(BTreeSet::new())),
                visual_provider: default_visual_provider(),
                boundary: Arc::new(runtime::RuntimeBoundary::default()),
            };
            let secret = "mock-private-input";
            let bytes = format!("{secret}\n").into_bytes();
            let request = RemoteRequest {
                request_id: RequestId::new(),
                session_id,
                source: EventSource::Human,
                operation: RemoteOperation::WriteSerial {
                    serial_session_id: serial_id.to_string(),
                    byte_count: bytes.len(),
                    sha256: sha256_bytes(&bytes),
                },
                approval_id: None,
                payload_base64: Some(BASE64.encode(&bytes)),
                control_proof: None,
            };
            let write_task = tokio::spawn(async move {
                execute_operation(
                    &device,
                    device.as_ref(),
                    &request,
                    &state,
                    AgentInstanceId::new(),
                    &CredentialEncryptionKeyPair::generate(),
                    &sender,
                    &sequence,
                )
                .await
            });
            let early = early_serial_echo(&mut wire).await;
            assert!(!early.contains(secret));
            assert!(early.contains("身份认证输入回显已隐藏"));
            assert!(!write_task.is_finished());
            assert!(
                !assert_serial_logs_hide_secret(&local_receiver, secret),
                "I/O 未完成前不得发布成功发送摘要"
            );
            release_write.notify_one();
            let result = timeout(Duration::from_secs(2), write_task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(result.is_err(), fail_write);
            assert_eq!(
                assert_serial_logs_hide_secret(&local_receiver, secret),
                !fail_write
            );
            // 部分写入失败也可能继续有迟到回显，隐藏登记不能回滚。
            echo.send(bytes).unwrap();
            assert!(!early_serial_echo(&mut wire).await.contains(secret));
            assert!(!assert_serial_logs_hide_secret(&local_receiver, secret));
            close_serial_runtime(&runtime).await;
        }
    }

    #[tokio::test]
    async fn close_serial_runtime_detaches_stuck_reader_within_timeout() {
        struct DummySerialPort;
        #[async_trait::async_trait]
        impl AgentSerialPort for DummySerialPort {
            async fn read(
                &self,
                _max_bytes: usize,
            ) -> Result<Vec<u8>, remoteops_device::DeviceError> {
                Ok(Vec::new())
            }
            async fn write(&self, bytes: Vec<u8>) -> Result<usize, remoteops_device::DeviceError> {
                Ok(bytes.len())
            }
        }
        let release_reader = Arc::new(Notify::new());
        let wait_release = release_reader.clone();
        let stuck_reader = tokio::spawn(async move {
            wait_release.notified().await;
        });
        let runtime = SerialRuntime {
            owner_binding: String::new(),
            session_id: SessionId::new(),
            port_name: "COM5".to_owned(),
            writable: true,
            port: Arc::new(DummySerialPort),
            transcript: Arc::new(Mutex::new(SerialTranscript::default())),
            activity: Arc::new(Notify::new()),
            operation_lock: Arc::new(Mutex::new(())),
            cancelled: Arc::new(AtomicBool::new(false)),
            reader_task: Arc::new(Mutex::new(Some(stuck_reader))),
        };
        let started = Instant::now();
        let detached = close_serial_runtime_with_timeout(&runtime, Duration::from_millis(80)).await;
        assert!(detached, "底层读取挂起时应在宽限超时后转交后台释放");
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(runtime.cancelled.load(Ordering::Acquire));
        release_reader.notify_one();
    }
    fn coalescing_request() -> RemoteRequest {
        RemoteRequest {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            source: EventSource::Human,
            operation: RemoteOperation::RunCommand {
                shell: ShellKind::System,
                command: "test-output".into(),
                readonly: true,
                timeout_secs: None,
            },
            approval_id: None,
            payload_base64: None,
            control_proof: None,
        }
    }
    fn coalesced_chunk(message: WireMessage) -> CommandOutputChunk {
        match message {
            WireMessage::RemoteEvent(RemoteEvent {
                payload: EventPayload::OutputChunk { stderr, text },
                ..
            }) => CommandOutputChunk { stderr, text },
            other => panic!("预期输出片段，得到 {other:?}"),
        }
    }
    #[tokio::test]
    async fn output_coalescing_ten_thousand_micro_chunks_preserves_full_text_with_few_frames() {
        let (input, receiver) = mpsc::unbounded_channel();
        let (sender, mut output) = mpsc::unbounded_channel();
        let request = coalescing_request();
        let task = spawn_command_output_forwarder(
            receiver,
            sender,
            Arc::new(AtomicU64::new(1)),
            request.clone(),
        );
        let mut expected = String::new();
        for index in 0..10000 {
            let text = format!("{index:05} 中文🔎\n");
            expected.push_str(&text);
            input
                .send(CommandOutputChunk {
                    stderr: false,
                    text,
                })
                .unwrap();
        }
        drop(input);
        task.await.unwrap();
        let mut actual = String::new();
        let mut frames = 0;
        while let Ok(message) = output.try_recv() {
            if let WireMessage::RemoteEvent(event) = &message {
                assert_eq!(event.request_id, Some(request.request_id));
                assert_eq!(event.session_id, request.session_id);
            }
            let chunk = coalesced_chunk(message);
            assert!(!chunk.stderr);
            assert!(chunk.text.len() <= OUTPUT_COALESCE_BYTES);
            actual.push_str(&chunk.text);
            frames += 1;
        }
        assert_eq!(actual, expected);
        assert!(frames < 64, "万条微片应远少于 256 帧，实际 {frames}");
    }
    #[tokio::test]
    async fn output_coalescing_preserves_stdout_stderr_order_and_unicode_boundaries() {
        let (input, receiver) = mpsc::unbounded_channel();
        let (sender, mut output) = mpsc::unbounded_channel();
        let task = spawn_command_output_forwarder(
            receiver,
            sender,
            Arc::new(AtomicU64::new(1)),
            coalescing_request(),
        );
        for (stderr, text) in [
            (false, "中"),
            (false, "文🔎"),
            (true, "错误"),
            (true, "❌"),
            (false, "尾"),
            (false, "声"),
        ] {
            input
                .send(CommandOutputChunk {
                    stderr,
                    text: text.into(),
                })
                .unwrap();
        }
        drop(input);
        task.await.unwrap();
        let mut chunks = Vec::new();
        while let Ok(message) = output.try_recv() {
            let chunk = coalesced_chunk(message);
            chunks.push((chunk.stderr, chunk.text));
        }
        assert_eq!(
            chunks,
            [
                (false, "中文🔎".to_owned()),
                (true, "错误❌".to_owned()),
                (false, "尾声".to_owned())
            ]
        );
    }
    #[tokio::test]
    async fn output_coalescing_flushes_low_volume_while_receiver_stays_open() {
        let (input, receiver) = mpsc::unbounded_channel();
        let (sender, mut output) = mpsc::unbounded_channel();
        let task = spawn_command_output_forwarder(
            receiver,
            sender,
            Arc::new(AtomicU64::new(1)),
            coalescing_request(),
        );
        for text in ["第一段🔎", "第二段中文"] {
            input
                .send(CommandOutputChunk {
                    stderr: false,
                    text: text.into(),
                })
                .unwrap();
            // 合并窗口为 8ms；宽于该值的测试超时只容纳 CI 调度抖动，证明无需关闭生产端。
            let message = timeout(Duration::from_millis(100), output.recv())
                .await
                .expect("低流量也须按定时窗口刷新")
                .unwrap();
            assert_eq!(coalesced_chunk(message).text, text);
            assert!(!task.is_finished());
        }
        drop(input);
        task.await.unwrap();
    }
    #[tokio::test]
    async fn output_coalescing_flushes_close_tail_and_does_not_copy_oversized_input() {
        let (input, receiver) = mpsc::unbounded_channel();
        let (sender, mut output) = mpsc::unbounded_channel();
        let task = spawn_command_output_forwarder(
            receiver,
            sender,
            Arc::new(AtomicU64::new(1)),
            coalescing_request(),
        );
        let near_limit = "界".repeat(OUTPUT_COALESCE_BYTES / 3);
        input
            .send(CommandOutputChunk {
                stderr: false,
                text: near_limit.clone(),
            })
            .unwrap();
        input
            .send(CommandOutputChunk {
                stderr: false,
                text: "🔎".into(),
            })
            .unwrap();
        let oversized = "界".repeat(OUTPUT_COALESCE_BYTES);
        let original_pointer = oversized.as_ptr() as usize;
        let oversized_length = oversized.len();
        input
            .send(CommandOutputChunk {
                stderr: false,
                text: oversized,
            })
            .unwrap();
        input
            .send(CommandOutputChunk {
                stderr: false,
                text: "关闭前尾片".into(),
            })
            .unwrap();
        drop(input);
        task.await.unwrap();
        let first = coalesced_chunk(output.recv().await.unwrap());
        assert_eq!(first.text, near_limit);
        assert_eq!(coalesced_chunk(output.recv().await.unwrap()).text, "🔎");
        let large = coalesced_chunk(output.recv().await.unwrap());
        assert_eq!(large.text.len(), oversized_length);
        assert_eq!(large.text.as_ptr() as usize, original_pointer);
        assert_eq!(
            coalesced_chunk(output.recv().await.unwrap()).text,
            "关闭前尾片"
        );
        assert!(output.try_recv().is_err());
    }
    #[tokio::test]
    async fn upload_receipt_and_target_context_use_the_actual_canonical_root() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("中文 tools");
        let device = SystemDevice::with_transfer_root(&root).unwrap();
        let bytes = b"uploaded tool content";
        let hash = sha256_bytes(bytes);
        let response = execute_test_file_operation(
            &device,
            &Arc::new(Mutex::new(BTreeMap::new())),
            SessionId::new(),
            RemoteOperation::UploadFile {
                remote_path: "nested/tool.exe".into(),
                size: bytes.len() as u64,
                sha256: hash.clone(),
                overwrite: false,
                executable: true,
            },
            Some(BASE64.encode(bytes)),
        )
        .await
        .unwrap();
        let receipt = response.details.unwrap();
        assert_eq!(
            receipt["agent_transfer_root"],
            remoteops_device::path_for_child_process(&std::fs::canonicalize(&root).unwrap())
        );
        assert_eq!(receipt["remote_path"], "nested/tool.exe");
        assert_eq!(receipt["size"], bytes.len() as u64);
        assert_eq!(receipt["sha256"], hash);
        assert_eq!(receipt["executable"], true);
        assert_eq!(
            receipt["remote_absolute_path"],
            remoteops_device::path_for_child_process(
                &device.resolved_transfer_file("nested/tool.exe").unwrap()
            )
        );
        let context = runtime_target_context(&runtime::RuntimeBoundary::default(), &device);
        assert_eq!(
            context.transfer_root.as_deref(),
            Some(remoteops_device::path_for_child_process(device.transfer_root()).as_str())
        );
        assert!(context.ssh_trust_cli.is_none());
        assert!(context.validate().is_ok());
        assert!(upload_receipt(&device, "../outside.exe", 1, &hash, false).is_err());
        assert_eq!(resolve_command_timeout_secs(None, false).unwrap(), 120);
        assert_eq!(resolve_command_timeout_secs(Some(600), false).unwrap(), 600);
        assert_eq!(resolve_command_timeout_secs(Some(600), true).unwrap(), 120);
        assert!(resolve_command_timeout_secs(Some(0), false).is_err());
        assert!(resolve_command_timeout_secs(Some(601), false).is_err());
    }

    struct RecordingVisualProvider {
        stopped_sessions: Arc<std::sync::Mutex<Vec<SessionId>>>,
    }

    impl RecordingVisualProvider {
        fn new() -> (Self, Arc<std::sync::Mutex<Vec<SessionId>>>) {
            let stopped = Arc::new(std::sync::Mutex::new(Vec::new()));
            (
                Self {
                    stopped_sessions: stopped.clone(),
                },
                stopped,
            )
        }
    }

    #[async_trait]
    impl VisualProvider for RecordingVisualProvider {
        async fn observe(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            include_screenshot: bool,
            include_ui_tree: bool,
            display_id: Option<&str>,
        ) -> Result<remoteops_domain::VisualObservation, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .observe(
                    request_id,
                    session_id,
                    include_screenshot,
                    include_ui_tree,
                    display_id,
                )
                .await
        }
        async fn focus_window(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            window_fingerprint: &str,
        ) -> Result<remoteops_domain::VisualActionResult, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .focus_window(request_id, session_id, window_fingerprint)
                .await
        }
        async fn wait_for(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            condition: &str,
            timeout_millis: u64,
        ) -> Result<remoteops_domain::VisualObservation, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .wait_for(request_id, session_id, condition, timeout_millis)
                .await
        }
        async fn invoke(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            target: &remoteops_domain::VisualTarget,
            action: &str,
        ) -> Result<remoteops_domain::VisualActionResult, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .invoke(request_id, session_id, target, action)
                .await
        }
        async fn type_text(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            target: &remoteops_domain::VisualTarget,
            text: &str,
        ) -> Result<remoteops_domain::VisualActionResult, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .type_text(request_id, session_id, target, text)
                .await
        }
        async fn send_input(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            target: &remoteops_domain::VisualTarget,
            input: &str,
        ) -> Result<remoteops_domain::VisualActionResult, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .send_input(request_id, session_id, target, input)
                .await
        }
        async fn stop(
            &self,
            session_id: SessionId,
        ) -> Result<(), remoteops_visual::VisualProviderError> {
            self.stopped_sessions.lock().unwrap().push(session_id);
            Ok(())
        }
    }

    #[test]
    fn agent_state_debug_redacts_resume_token() {
        let state = AgentState {
            agent_instance_id: AgentInstanceId::new(),
            resume_token: Some("super-secret-resume-token-value".to_owned()),
            registration_completed: Some(true),
        };
        let debug = format!("{state:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("super-secret-resume-token-value"));
    }

    #[test]
    fn emit_agent_event_redacts_reconnecting_and_failed_messages() {
        let (sender, receiver) = std_mpsc::channel();
        let sink = AgentEventSink::Legacy(sender);
        emit_agent_event(
            Some(&sink),
            AgentEvent::Reconnecting {
                message: "Relay error token=secret_reconnect_tok password=my_pw".into(),
                retry_seconds: 3,
            },
        );
        emit_agent_event(
            Some(&sink),
            AgentEvent::Failed {
                message: "Failed with authorization: bearer topsecret_bearer_token".into(),
            },
        );
        let events: Vec<_> = receiver.try_iter().collect();
        assert_eq!(events.len(), 2);
        match &events[0] {
            AgentEvent::Reconnecting { message, .. } => {
                assert!(!message.contains("secret_reconnect_tok"));
                assert!(!message.contains("my_pw"));
                assert!(message.contains("[REDACTED]"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        match &events[1] {
            AgentEvent::Failed { message } => {
                assert!(!message.contains("topsecret_bearer_token"));
                assert!(message.contains("[REDACTED]"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn cancel_pending_task_rejects_cross_session_running_and_recent_requests() {
        let owner_session = SessionId::new();
        let attacker_session = SessionId::new();
        let request_id = RequestId::new();
        let terminal = Arc::new(AtomicTaskTerminal::running());
        let tasks = Arc::new(Mutex::new(BTreeMap::from([(
            request_id,
            PendingTask {
                binding_token: "owner-token".into(),
                resource_call: false,
                file_transfer_id: None,
                file_commit: None,
                session_id: owner_session,
                task: tokio::spawn(std::future::pending()),
                terminal: terminal.clone(),
                interactive_shell: None,
            },
        )])));
        let recent = Arc::new(Mutex::new(BTreeMap::new()));

        // 跨会话取消在途任务必须被拒绝，且绝不能移除或中止原任务。
        let cross_outcome =
            cancel_pending_task(&tasks, &recent, attacker_session, request_id).await;
        assert_eq!(cross_outcome, CancelTaskOutcome::NotFound);
        assert_eq!(terminal.load(), TaskTerminal::Running);
        assert!(tasks.lock().await.contains_key(&request_id));

        // 归属会话正常取消。
        let owner_outcome = cancel_pending_task(&tasks, &recent, owner_session, request_id).await;
        assert_eq!(owner_outcome, CancelTaskOutcome::Cancelled);

        // 跨会话探测 recent_task_terminals 同样返回 NotFound，不泄露他会话状态。
        assert_eq!(
            cancel_pending_task(&tasks, &recent, attacker_session, request_id).await,
            CancelTaskOutcome::NotFound
        );
        assert_eq!(
            cancel_pending_task(&tasks, &recent, owner_session, request_id).await,
            CancelTaskOutcome::AlreadyCancelled
        );
    }

    #[test]
    fn local_read_only_rejects_modifying_operations_for_both_ai_and_human() {
        let policy = DefaultPolicy::default();
        let session_id = SessionId::new();
        let ai_id = ControllerInstanceId::new();
        let human_id = ControllerInstanceId::new();

        let mut ai_binding = binding(session_id, ai_id);
        ai_binding.permission_mode = PermissionMode::FullAccess;
        let mut human_binding = binding(session_id, human_id);
        human_binding.controller_kind = ControllerKind::Human;
        human_binding.permission_mode = PermissionMode::FullAccess;
        human_binding.binding_token = "human-token".into();
        let bindings = BTreeMap::from([(ai_id, ai_binding), (human_id, human_binding)]);

        let local = LocalPermissionPolicy {
            permission_control: AgentPermissionControl::new(PermissionMode::ReadOnly),
            session_full_access_owners: BTreeSet::from([test_owner_id()]),
            ..LocalPermissionPolicy::default()
        };

        // 1) AI 写命令与分块上传提交均被本地 ReadOnly 拒绝
        for operation in [
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Set-Content a.txt hi".into(),
                readonly: false,
                timeout_secs: None,
            },
            RemoteOperation::UploadFileChunk {
                transfer_id: FileTransferId::new(),
                offset: 0,
                size: 4,
                sha256: "0".repeat(64),
            },
            RemoteOperation::CompleteUploadFile {
                transfer_id: FileTransferId::new(),
            },
        ] {
            let mut req = authorized_request(
                session_id,
                ai_id,
                operation,
                None,
                ApprovalState::NotRequired,
            );
            req.authorization.permission_mode = PermissionMode::FullAccess;
            assert!(verify_authorized_request(&policy, &local, &bindings, req).is_err());
        }

        // 2) Human 写操作与分块上传提交同样被本地 ReadOnly 拒绝
        for operation in [
            RemoteOperation::MoveFile {
                source_path: "a.txt".into(),
                destination_path: "b.txt".into(),
                overwrite: false,
            },
            RemoteOperation::UploadFileChunk {
                transfer_id: FileTransferId::new(),
                offset: 0,
                size: 4,
                sha256: "0".repeat(64),
            },
            RemoteOperation::CompleteUploadFile {
                transfer_id: FileTransferId::new(),
            },
        ] {
            let mut req = authorized_request(
                session_id,
                human_id,
                operation,
                None,
                ApprovalState::NotRequired,
            );
            req.request.source = EventSource::Human;
            req.authorization.controller_kind = ControllerKind::Human;
            req.authorization.permission_mode = PermissionMode::FullAccess;
            req.authorization.binding_token = "human-token".into();
            assert!(verify_authorized_request(&policy, &local, &bindings, req).is_err());
        }

        // 3) 只读查询在本地 ReadOnly 下仍允许
        let mut readonly_req = authorized_request(
            session_id,
            ai_id,
            RemoteOperation::ListProcesses,
            None,
            ApprovalState::NotRequired,
        );
        readonly_req.authorization.permission_mode = PermissionMode::FullAccess;
        assert!(verify_authorized_request(&policy, &local, &bindings, readonly_req).is_ok());
    }

    #[test]
    fn session_read_only_rejects_upload_chunk_and_complete_upload() {
        let policy = DefaultPolicy::default();
        let session_id = SessionId::new();
        let human_id = ControllerInstanceId::new();
        let mut human_binding = binding(session_id, human_id);
        human_binding.controller_kind = ControllerKind::Human;
        human_binding.permission_mode = PermissionMode::ReadOnly;
        human_binding.binding_token = "human-ro-token".into();
        let bindings = BTreeMap::from([(human_id, human_binding)]);
        let local = LocalPermissionPolicy::default();

        for operation in [
            RemoteOperation::UploadFileChunk {
                transfer_id: FileTransferId::new(),
                offset: 0,
                size: 4,
                sha256: "0".repeat(64),
            },
            RemoteOperation::CompleteUploadFile {
                transfer_id: FileTransferId::new(),
            },
        ] {
            let mut req = authorized_request(
                session_id,
                human_id,
                operation,
                None,
                ApprovalState::NotRequired,
            );
            req.request.source = EventSource::Human;
            req.authorization.controller_kind = ControllerKind::Human;
            req.authorization.permission_mode = PermissionMode::ReadOnly;
            req.authorization.binding_token = "human-ro-token".into();
            assert!(verify_authorized_request(&policy, &local, &bindings, req).is_err());
        }
    }

    #[test]
    fn external_approval_requires_approval_id_and_rejects_controller_approved_mode() {
        let policy = DefaultPolicy::default();
        let session_id = SessionId::new();
        let ai_id = ControllerInstanceId::new();
        let local = LocalPermissionPolicy::default();

        let make_state = |mode: ControllerControlMode| {
            let mut state = test_control_state(session_id, ai_id);
            state.mode = mode;
            state
        };

        // 1) ExternalApproval 缺少 approval_id 被拒绝
        let mut ext_binding = binding(session_id, ai_id);
        ext_binding.permission_mode = PermissionMode::ApprovalRequired;
        ext_binding.control_state = Some(make_state(ControllerControlMode::ExternalApproval));
        let bindings = BTreeMap::from([(ai_id, ext_binding)]);
        let mut missing_id = authorized_request(
            session_id,
            ai_id,
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Set-Content x.txt 1".into(),
                readonly: false,
                timeout_secs: None,
            },
            None,
            ApprovalState::Approved,
        );
        missing_id.request.control_proof = Some(remoteops_protocol::ControlProof {
            state: make_state(ControllerControlMode::ExternalApproval),
            basis: ControlBasis::ExternalApproval,
        });
        assert!(verify_authorized_request(&policy, &local, &bindings, missing_id.clone()).is_err());

        // 2) ExternalApproval 携带有效 approval_id 在 ApprovalRequired 模式下允许
        let mut valid_ext = missing_id;
        valid_ext.request.approval_id = Some(ApprovalId::new());
        assert!(verify_authorized_request(&policy, &local, &bindings, valid_ext).is_ok());

        // 3) ExternalApproval 在 ControllerApproved 模式下被拒绝（即使带了 approval_id）
        let mut bypass_binding = binding(session_id, ai_id);
        bypass_binding.permission_mode = PermissionMode::ControllerApproved;
        bypass_binding.control_state = Some(make_state(ControllerControlMode::ExternalApproval));
        let bypass_bindings = BTreeMap::from([(ai_id, bypass_binding)]);
        let mut bypass_req = authorized_request(
            session_id,
            ai_id,
            RemoteOperation::RunCommand {
                shell: ShellKind::WindowsPowerShell,
                command: "Set-Content x.txt 1".into(),
                readonly: false,
                timeout_secs: None,
            },
            Some(ApprovalId::new()),
            ApprovalState::Approved,
        );
        bypass_req.authorization.permission_mode = PermissionMode::ControllerApproved;
        bypass_req.request.control_proof = Some(remoteops_protocol::ControlProof {
            state: make_state(ControllerControlMode::ExternalApproval),
            basis: ControlBasis::ExternalApproval,
        });
        assert!(verify_authorized_request(&policy, &local, &bypass_bindings, bypass_req).is_err());
    }

    #[test]
    fn english_permission_errors_contain_no_chinese_characters() {
        let language = AgentUiLanguage::default();
        language.set(remoteops_domain::TargetUiLanguage::EnUs);
        let local = LocalPermissionPolicy {
            permission_control: AgentPermissionControl::new(PermissionMode::ReadOnly),
            ui_language: language,
            ..LocalPermissionPolicy::default()
        };
        let policy = DefaultPolicy::default();
        let session_id = SessionId::new();
        let ai_id = ControllerInstanceId::new();
        let current = binding(session_id, ai_id);
        let bindings = BTreeMap::from([(ai_id, current)]);
        let req = authorized_request(
            session_id,
            ai_id,
            RemoteOperation::DeleteFile {
                remote_path: "x.txt".into(),
            },
            None,
            ApprovalState::NotRequired,
        );
        let err = verify_authorized_request(&policy, &local, &bindings, req)
            .unwrap_err()
            .to_string();
        assert!(err.contains("local read-only mode"), "err={err}");
        assert!(
            !err.chars().any(|ch| matches!(ch, '\u{4E00}'..='\u{9FFF}')),
            "err={err}"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn emergency_stop_and_ai_revocation_cleanup_tcp_visual_and_ai_tasks() {
        struct BlockingHostProvider {
            ai_started: Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
            human_started: Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
            ai_dropped: Arc<AtomicBool>,
            human_dropped: Arc<AtomicBool>,
        }
        struct DropSignal(Arc<AtomicBool>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        #[async_trait]
        impl HostBusinessProvider for BlockingHostProvider {
            fn describe(&self) -> HostServiceDescription {
                HostServiceDescription {
                    service_id: "test-host-service".into(),
                    service_version: "1.0.0".into(),
                    instance_id: "inst-1".into(),
                    protocol_version: 1,
                    capabilities: vec![HostCapability {
                        id: "wait_forever".into(),
                        version: "1.0.0".into(),
                        description: "block until cancelled".into(),
                        read_only: true,
                        input_schema: serde_json::json!({"type": "object"}),
                        output_schema: serde_json::json!({"type": "object"}),
                    }],
                }
            }
            async fn query(&self, request: HostQuery) -> anyhow::Result<serde_json::Value> {
                let is_ai = request.arguments.get("role").and_then(|v| v.as_str()) == Some("ai");
                let _drop = DropSignal(if is_ai {
                    self.ai_dropped.clone()
                } else {
                    self.human_dropped.clone()
                });
                if is_ai {
                    if let Some(tx) = self.ai_started.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                } else if let Some(tx) = self.human_started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                std::future::pending::<()>().await;
                Ok(serde_json::json!({}))
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let state_file = directory.path().join("agent-state.json");
        let agent_id = AgentInstanceId::new();
        let boot_id = AgentBootId::new();
        let (visual, stopped_visual) = RecordingVisualProvider::new();
        let visual: Arc<dyn VisualProvider> = Arc::new(visual);
        let (ai_started_tx, ai_started_rx) = tokio::sync::oneshot::channel();
        let (human_started_tx, human_started_rx) = tokio::sync::oneshot::channel();
        let ai_dropped = Arc::new(AtomicBool::new(false));
        let human_dropped = Arc::new(AtomicBool::new(false));
        let host_business: Arc<dyn HostBusinessProvider> = Arc::new(BlockingHostProvider {
            ai_started: Arc::new(std::sync::Mutex::new(Some(ai_started_tx))),
            human_started: Arc::new(std::sync::Mutex::new(Some(human_started_tx))),
            ai_dropped: ai_dropped.clone(),
            human_dropped: human_dropped.clone(),
        });
        let (mut relay, agent_stream) = tokio::io::duplex(65_536);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (event_tx, event_rx) = std_mpsc::channel();
        let shells = Arc::new(Mutex::new(BTreeMap::new()));
        let serials = Arc::new(Mutex::new(BTreeMap::new()));
        let capabilities = CapabilitySet::new([Capability::TcpForward, Capability::Visual]);
        let mut boundary = runtime::RuntimeBoundary::default();
        boundary.host_business = Some(host_business);
        let boundary = Arc::new(boundary);

        let agent_task = tokio::spawn({
            let state_file = state_file.clone();
            let visual = visual.clone();
            let shells = shells.clone();
            let serials = serials.clone();
            async move {
                let mut ready_at = None;
                run_connection(
                    agent_stream,
                    agent_id,
                    boot_id,
                    boundary,
                    remoteops_protocol::PairingMode::AutoPerBoot,
                    None,
                    None,
                    None,
                    Arc::new(Mutex::new(None)),
                    state_file,
                    "test-host".into(),
                    None,
                    "windows x86_64".into(),
                    capabilities,
                    EnvironmentProfile::empty(),
                    #[cfg(all(windows, feature = "desktop-pilot"))]
                    None,
                    visual,
                    Arc::new(SystemDevice::new()),
                    Arc::new(AtomicU64::new(1)),
                    shells,
                    serials,
                    Arc::new(LocalPermissionPolicy {
                        session_full_access_owners: BTreeSet::from([test_owner_id()]),
                        ..LocalPermissionPolicy::default()
                    }),
                    Arc::new(CredentialEncryptionKeyPair::generate()),
                    watch::channel(PermissionMode::FullAccess).1,
                    Some(&AgentEventSink::Legacy(event_tx)),
                    &mut ready_at,
                    shutdown_rx,
                )
                .await
            }
        });

        // 握手完成
        assert!(matches!(
            read_frame::<WireMessage, _>(&mut relay).await.unwrap(),
            WireMessage::Hello(_)
        ));
        write_frame(
            &mut relay,
            &WireMessage::AgentWelcome(AgentWelcome {
                allow_agent_ai_disconnect: true,
                allow_agent_human_disconnect: true,
                release_catalog: None,
                test_key_accepted: false,
                pairing_code: Some(AccessCode::parse("123456789").unwrap()),
                pairing_mode: remoteops_protocol::PairingMode::AutoPerBoot,
                managed_target_id: None,
                lease_expires_at: Utc::now() + chrono::Duration::minutes(5),
                resume_token: "test-resume-token".into(),
                connection_generation: 1,
                heartbeat_interval_seconds: 30,
            }),
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame::<WireMessage, _>(&mut relay).await.unwrap(),
            WireMessage::AgentWelcomeAck(_)
        ));
        write_frame(
            &mut relay,
            &WireMessage::AgentResumeCommitted(AgentResumeCommitted {
                connection_generation: 1,
            }),
        )
        .await
        .unwrap();
        assert!(matches!(
            read_frame::<WireMessage, _>(&mut relay).await.unwrap(),
            WireMessage::AgentResumeCommitAck(_)
        ));

        // 绑定同一 session 下的 AI 与 Human
        let session = SessionId::new();
        let ai_id = ControllerInstanceId::new();
        let human_id = ControllerInstanceId::new();
        let mut ai_binding = binding(session, ai_id);
        ai_binding.permission_mode = PermissionMode::FullAccess;
        ai_binding.binding_token = "ai-binding-token".into();
        let mut human_binding = binding(session, human_id);
        human_binding.controller_kind = ControllerKind::Human;
        human_binding.permission_mode = PermissionMode::FullAccess;
        human_binding.binding_token = "human-binding-token".into();
        write_frame(
            &mut relay,
            &WireMessage::ControllerBinding(ai_binding.clone()),
        )
        .await
        .unwrap();
        write_frame(
            &mut relay,
            &WireMessage::ControllerBinding(human_binding.clone()),
        )
        .await
        .unwrap();

        // 1) 注册一条 TCP 转发，然后触发 EmergencyStop，验证收到 TcpForwardV2(Stop) 且 visual.stop 被调用
        let forward_id = RequestId::new();
        let mut fwd_req = authorized_request(
            session,
            human_id,
            RemoteOperation::CreateTcpForward {
                host: "127.0.0.1".into(),
                port: 19_001,
                local_address: "127.0.0.1:0".into(),
            },
            None,
            ApprovalState::NotRequired,
        );
        fwd_req.request.request_id = forward_id;
        fwd_req.request.source = EventSource::Human;
        fwd_req.authorization.controller_kind = ControllerKind::Human;
        fwd_req.authorization.permission_mode = PermissionMode::FullAccess;
        fwd_req.authorization.binding_token = "human-binding-token".into();
        write_frame(
            &mut relay,
            &WireMessage::TcpForwardAuthorized {
                authorized: fwd_req,
                rules: vec![remoteops_protocol::tcp_forward::TcpForwardRule {
                    id: "r1".into(),
                    host: "127.0.0.1".into(),
                    port: 19_001,
                    agent_id: Some(agent_id),
                    installation_id: None,
                    purpose: "emergency-test".into(),
                    expires_at: None,
                }],
            },
        )
        .await
        .unwrap();

        let mut stop_req = authorized_request(
            session,
            human_id,
            RemoteOperation::EmergencyStop,
            None,
            ApprovalState::NotRequired,
        );
        stop_req.request.source = EventSource::Human;
        stop_req.authorization.controller_kind = ControllerKind::Human;
        stop_req.authorization.permission_mode = PermissionMode::FullAccess;
        stop_req.authorization.binding_token = "human-binding-token".into();
        let stop_req_id = stop_req.request.request_id;
        write_frame(&mut relay, &WireMessage::AuthorizedRemoteRequest(stop_req))
            .await
            .unwrap();

        let mut saw_tcp_stop = false;
        let mut saw_emergency_response = false;
        for _ in 0..20 {
            let msg = timeout(
                Duration::from_secs(3),
                read_frame::<WireMessage, _>(&mut relay),
            )
            .await
            .unwrap()
            .unwrap();
            match msg {
                WireMessage::TcpForwardV2(
                    remoteops_protocol::tcp_forward::TcpForwardFrame::Stop {
                        forward_id: id, ..
                    },
                ) if id == forward_id => {
                    saw_tcp_stop = true;
                }
                WireMessage::RemoteResponse(resp) if resp.request_id == stop_req_id => {
                    saw_emergency_response = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_tcp_stop, "急停必须停止所有 TCP 转发并发送 Frame::Stop");
        assert!(saw_emergency_response);
        assert!(stopped_visual.lock().unwrap().contains(&session));
        stopped_visual.lock().unwrap().clear();

        // 2) 同会话下 AI 与 Human 各发起一个长耗时在途任务，随后仅撤销 AI 绑定（Human 绑定仍存活）：
        // 验证 AI 在途任务立即被中止，Human 任务不受影响；再撤销 Human 绑定后 visual_provider.stop 被调用。
        let mut ai_task_req = authorized_request(
            session,
            ai_id,
            RemoteOperation::QueryHostCapability {
                instance_id: "inst-1".into(),
                capability_id: "wait_forever".into(),
                version: "1.0.0".into(),
                arguments: serde_json::json!({"role": "ai"}),
            },
            None,
            ApprovalState::NotRequired,
        );
        ai_task_req.authorization.permission_mode = PermissionMode::FullAccess;
        ai_task_req.authorization.binding_token = ai_binding.binding_token.clone();
        let ai_req_id = ai_task_req.request.request_id;
        write_frame(
            &mut relay,
            &WireMessage::AuthorizedRemoteRequest(ai_task_req),
        )
        .await
        .unwrap();

        let mut human_task_req = authorized_request(
            session,
            human_id,
            RemoteOperation::QueryHostCapability {
                instance_id: "inst-1".into(),
                capability_id: "wait_forever".into(),
                version: "1.0.0".into(),
                arguments: serde_json::json!({"role": "human"}),
            },
            None,
            ApprovalState::NotRequired,
        );
        human_task_req.request.source = EventSource::Human;
        human_task_req.authorization.controller_kind = ControllerKind::Human;
        human_task_req.authorization.permission_mode = PermissionMode::FullAccess;
        human_task_req.authorization.binding_token = human_binding.binding_token.clone();
        write_frame(
            &mut relay,
            &WireMessage::AuthorizedRemoteRequest(human_task_req),
        )
        .await
        .unwrap();

        timeout(Duration::from_secs(3), ai_started_rx)
            .await
            .expect("AI 任务应进入运行态")
            .unwrap();
        timeout(Duration::from_secs(3), human_started_rx)
            .await
            .expect("Human 任务应进入运行态")
            .unwrap();

        // 仅撤销 AI 绑定
        write_frame(
            &mut relay,
            &WireMessage::ControllerBindingRevoked {
                session_id: session,
                binding_token: ai_binding.binding_token.clone(),
            },
        )
        .await
        .unwrap();

        let mut ai_interrupted = false;
        for _ in 0..40 {
            for ev in event_rx.try_iter() {
                if matches!(
                    ev,
                    AgentEvent::OperationStateChanged {
                        request_id,
                        state: AgentOperationState::Interrupted
                    } if request_id == ai_req_id
                ) {
                    ai_interrupted = true;
                }
            }
            if ai_interrupted && ai_dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            ai_interrupted && ai_dropped.load(Ordering::SeqCst),
            "AI 绑定被撤销时（即使同会话尚存 Human 绑定）必须立即中止该 AI 的在途任务"
        );
        assert!(
            !human_dropped.load(Ordering::SeqCst),
            "撤销 AI 绑定不得误杀同会话尚存的 Human 在途任务"
        );
        assert!(stopped_visual.lock().unwrap().is_empty());

        // 再撤销最后一个（Human）绑定，会话无剩余绑定，应中止 Human 任务并调用 visual_provider.stop(session)
        write_frame(
            &mut relay,
            &WireMessage::ControllerBindingRevoked {
                session_id: session,
                binding_token: human_binding.binding_token.clone(),
            },
        )
        .await
        .unwrap();
        for _ in 0..40 {
            if human_dropped.load(Ordering::SeqCst)
                && stopped_visual.lock().unwrap().contains(&session)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(human_dropped.load(Ordering::SeqCst));
        assert!(
            stopped_visual.lock().unwrap().contains(&session),
            "会话无剩余绑定时必须停止 visual_provider"
        );

        let _ = shutdown_tx.send(true);
        let _ = timeout(Duration::from_secs(3), agent_task).await;
    }
}

#[cfg(test)]
mod resource_response_tests {
    use super::*;
    #[test]
    fn startup_diagnostics_survive_agent_error_conversion() {
        let request = RemoteRequest {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            source: remoteops_domain::EventSource::Ai,
            operation: RemoteOperation::StartResourceTool {
                tool_id: "fixture".into(),
                version: "1".into(),
                sha256: "a".repeat(64),
            },
            approval_id: None,
            payload_base64: None,
            control_proof: None,
        };
        let error = remoteops_resources::ResourceError {
            code: "startup_protocol".into(),
            message: "fixture failure".into(),
            retry_safe: true,
            diagnostics: Some(Box::new(remoteops_resources::StartupDiagnostics {
                launch_context: Some(remoteops_resources::LaunchContext {
                    interface: "stdio_mcp".into(),
                    browser_adapter: Some("agent_browser".into()),
                    adapter_source: "explicit".into(),
                    injected_args: vec![],
                    injected_env_names: vec!["AGENT_BROWSER_EXECUTABLE_PATH".into()],
                }),
                stage: "initialize".into(),
                reason: "eof".into(),
                exit_code: Some(23),
                stderr_tail: "filtered stderr".into(),
                last_sent: Some(serde_json::json!({"method":"initialize"})),
                last_received: None,
                record_id: None,
            })),
        };
        let response = operation_error_response(&request, &anyhow::Error::new(error));
        let details = response.details.unwrap();
        assert_eq!(details["retry_safe"], true);
        assert_eq!(details["diagnostics"]["stage"], "initialize");
        assert_eq!(details["diagnostics"]["exit_code"], 23);
        assert_eq!(
            details["diagnostics"]["launch_context"]["browser_adapter"],
            "agent_browser"
        );
    }

    #[test]
    fn cancelled_resource_call_keeps_unknown_result_and_original_request() {
        let request = RequestId::new();
        let session = SessionId::new();
        let response = cancelled_operation_response(request, session, true);
        assert_eq!(response.request_id, request);
        assert_eq!(response.session_id, session);
        assert_eq!(response.error_code.as_deref(), Some("result_unknown"));
        let details = response.details.unwrap();
        assert_eq!(details["retry_safe"], false);
        assert_eq!(details["execution_state"], "unknown");
        assert_eq!(
            cancelled_operation_response(request, session, false)
                .error_code
                .as_deref(),
            Some("cancelled")
        );
    }

    struct ReadyVisualProvider;

    #[async_trait]
    impl VisualProvider for ReadyVisualProvider {
        async fn observe(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            include_screenshot: bool,
            include_ui_tree: bool,
            _display_id: Option<&str>,
        ) -> Result<remoteops_domain::VisualObservation, remoteops_visual::VisualProviderError>
        {
            Ok(remoteops_domain::VisualObservation {
                request_id,
                session_id,
                provider_instance_id: "ready-mock".to_owned(),
                state: remoteops_domain::VisualSessionState::Ready,
                windows: vec![remoteops_domain::VisualWindow {
                    window_id: "0x1".to_owned(),
                    process_id: 1,
                    process_name: "explorer".to_owned(),
                    title: "Desktop".to_owned(),
                    automation_id: None,
                    session_id: "1".to_owned(),
                    left: 0,
                    top: 0,
                    width: 1920,
                    height: 1080,
                    fingerprint: "win-fp".to_owned(),
                }],
                displays: Vec::new(),
                active_window_fingerprint: Some("win-fp".to_owned()),
                ui_tree: include_ui_tree.then(|| serde_json::json!({"available": true})),
                screenshot_base64: include_screenshot.then(|| "fake-png".to_owned()),
                screenshot_width: include_screenshot.then_some(1920),
                screenshot_height: include_screenshot.then_some(1080),
                screenshot_scale_percent: include_screenshot.then_some(100),
                cursor_x: Some(10),
                cursor_y: Some(20),
                redacted: false,
            })
        }

        async fn focus_window(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            window_fingerprint: &str,
        ) -> Result<remoteops_domain::VisualActionResult, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .focus_window(request_id, session_id, window_fingerprint)
                .await
        }

        async fn wait_for(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            condition: &str,
            timeout_millis: u64,
        ) -> Result<remoteops_domain::VisualObservation, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .wait_for(request_id, session_id, condition, timeout_millis)
                .await
        }

        async fn invoke(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            target: &remoteops_domain::VisualTarget,
            action: &str,
        ) -> Result<remoteops_domain::VisualActionResult, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .invoke(request_id, session_id, target, action)
                .await
        }

        async fn type_text(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            target: &remoteops_domain::VisualTarget,
            text: &str,
        ) -> Result<remoteops_domain::VisualActionResult, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .type_text(request_id, session_id, target, text)
                .await
        }

        async fn send_input(
            &self,
            request_id: RequestId,
            session_id: SessionId,
            target: &remoteops_domain::VisualTarget,
            input: &str,
        ) -> Result<remoteops_domain::VisualActionResult, remoteops_visual::VisualProviderError>
        {
            remoteops_visual::MockVisualProvider
                .send_input(request_id, session_id, target, input)
                .await
        }

        async fn stop(
            &self,
            _session_id: SessionId,
        ) -> Result<(), remoteops_visual::VisualProviderError> {
            Ok(())
        }
    }

    #[test]
    fn visual_operations_omit_details_output_chunk_across_all_platforms() {
        for visual_op in runtime::visual_operations() {
            assert!(
                !should_emit_details_output_chunk(&visual_op),
                "图形操作不得将巨型 details 重复塞入 OutputChunk：{visual_op:?}"
            );
        }
        assert!(should_emit_details_output_chunk(
            &RemoteOperation::GetTargetContext
        ));
        assert!(should_emit_details_output_chunk(
            &RemoteOperation::TestPort {
                host: "127.0.0.1".to_owned(),
                port: 80,
            }
        ));
    }

    #[tokio::test]
    async fn visual_observe_omits_duplicate_output_chunk_while_preserving_response_details() {
        // RuntimeBoundary::snapshot() 实时核验宿主机交互桌面事实，无头 Linux/Session 0 Runner 上
        // 不允许放行图形请求；仅在有真实交互桌面的宿主上执行完整 execute_request 端到端验证。
        if remoteops_native_host::collect().interactive_desktop != Some(true) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let device = SystemDevice::with_transfer_root(dir.path()).unwrap();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let sequence = Arc::new(AtomicU64::new(1));
        let mut options = AgentRuntimeOptions::interactive(ProductProfile::default());
        options.visual_enabled = true;
        options.visual_provider_factory = Some(Arc::new(|| Arc::new(ReadyVisualProvider)));
        let facts = remoteops_domain::TargetRuntimeFacts {
            process_session_id: Some(1),
            interactive_desktop: remoteops_domain::CapabilityAvailability::Available,
            observed_at: Utc::now(),
            source: "test".to_owned(),
        };
        let (boundary, visual_provider, _) =
            runtime::prepare(&options, &EnvironmentProfile::empty(), facts)
                .await
                .unwrap();
        let runtime_state = RequestRuntimeState {
            protocol_version: remoteops_protocol::PROTOCOL_VERSION,
            desktop_close: None,
            binding_token: "test-binding".to_owned(),
            log_observer: None,
            file_commit: FileCommitControl::default(),
            boundary: Arc::new(boundary),
            shell_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            serial_sessions: Arc::new(Mutex::new(BTreeMap::new())),
            file_uploads: Arc::new(Mutex::new(BTreeMap::new())),
            used_credential_envelopes: Arc::new(Mutex::new(BTreeSet::new())),
            visual_provider,
        };
        let request = RemoteRequest {
            request_id: RequestId::new(),
            session_id: SessionId::new(),
            source: remoteops_domain::EventSource::Ai,
            operation: RemoteOperation::VisualObserve {
                include_screenshot: true,
                include_ui_tree: true,
                display_id: None,
            },
            approval_id: None,
            payload_base64: None,
            control_proof: None,
        };
        let terminal = AtomicTaskTerminal::running();
        let keys = CredentialEncryptionKeyPair::generate();
        let final_state = execute_request(
            &device,
            &sender,
            &sequence,
            &runtime_state,
            AgentInstanceId::new(),
            &keys,
            request,
            &terminal,
        )
        .await;
        assert_eq!(final_state, TaskTerminal::Completed);
        let mut saw_output_chunk = false;
        let mut saw_response_details = false;
        while let Ok(message) = receiver.try_recv() {
            match message {
                WireMessage::RemoteEvent(RemoteEvent {
                    payload: EventPayload::OutputChunk { .. },
                    ..
                }) => saw_output_chunk = true,
                WireMessage::RemoteResponse(resp) => {
                    saw_response_details = resp
                        .details
                        .as_ref()
                        .and_then(|d| d.get("screenshot_base64"))
                        .is_some();
                }
                _ => {}
            }
        }
        assert!(
            !saw_output_chunk,
            "图形观察不得再将巨型 details 重复塞入 OutputChunk"
        );
        assert!(
            saw_response_details,
            "RemoteResponse.details 必须完整保留图形观察结果"
        );
    }
}
