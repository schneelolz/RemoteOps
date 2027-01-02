//! 服务端配置结构、多模型池校验、安全默认校验（回环地址守卫 + 最小 16 字节 Token）与敏感字段脱敏。

use std::{
    collections::HashSet,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use remoteops_ai::AiProtocol;
use remoteops_autopilot_core::{
    Clock, ContextScope, ModelDataScope, ModelProfileId, PolicyRuleSet, ReasoningEffort,
};
use remoteops_autopilot_notify::{
    DEFAULT_MAX_ATTEMPTS, DEFAULT_MAX_IN_FLIGHT, DEFAULT_POLL_INTERVAL_MS,
    DEFAULT_REQUEST_TIMEOUT_SECS, DEFAULT_TELEGRAM_API_BASE_URL, DispatcherConfig,
    MIN_WEBHOOK_SIGNING_SECRET_BYTES, NotificationChannelKind, NotificationChannelSender,
    NotificationChannelSummary, NotificationRegistry, OutboundSecurityPolicy,
    TelegramChannelConfig, TelegramChannelSender, WebhookChannelConfig, WebhookChannelSender,
    validate_static_url,
};
use remoteops_autopilot_remoteops::ModelPricing;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::Zeroize as _;

use crate::auth::BearerTokenAuth;

/// 默认本地回环监听地址。
pub const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:8787";

/// 配置加载与校验错误。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 读取配置文件失败。
    #[error("读取配置文件失败：{0}")]
    Io(String),
    /// JSON 配置解析失败。
    #[error("解析配置文件失败：{0}")]
    Parse(String),
    /// 安全默认或必填项校验失败。
    #[error("服务端配置校验失败：{0}")]
    Validation(String),
}

/// 本地只读背景知识来源类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSourceKind {
    /// 单个本地 `.md` 文件（默认，向后兼容 M2-B）。
    #[default]
    Markdown,
    /// 本地目录（递归扫描 `.md` / `.txt` / `.json` / `.toml`，带越界与容量硬护栏）。
    Directory,
    /// 单个结构化 `.json` 或 `.toml` 知识库文件。
    Structured,
}

/// 单个模型配置（支持 `OpenAI` 兼容协议与原生 `Anthropic` Messages 协议）。
#[derive(Clone, Serialize, Deserialize)]
pub struct ModelServerConfig {
    /// 模型档案唯一标识（默认 `default`）。
    #[serde(default = "default_model_profile_id")]
    pub profile_id: String,
    /// API 基础地址（例如 `https://api.openai.com/v1` 或 `https://api.anthropic.com/v1`）。
    pub base_url: String,
    /// 模型名称。
    pub model: String,
    /// 模型 API Key / Bearer Token（调试输出恒脱敏）。
    pub api_key: String,
    /// 协议模式（`auto`、`responses`、`chat_completions`、`anthropic`）。
    #[serde(default)]
    pub protocol: AiProtocol,
    /// 是否支持视觉图片输入（默认 `true`）。
    #[serde(default = "default_true")]
    pub supports_vision: bool,
    /// 支持的推理档位列表。
    #[serde(default)]
    pub reasoning_efforts: Vec<ReasoningEffort>,
    /// 上下文窗口 Token 上限（默认 `128_000`）。
    #[serde(default = "default_context_window")]
    pub context_window_tokens: u32,
    /// 数据驻留范围（默认 `PrivateCloud`）。
    #[serde(default = "default_data_scope")]
    pub data_scope: ModelDataScope,
    /// 微单位计价配置。
    #[serde(default)]
    pub pricing: ModelPricing,
    /// 可选顶层覆盖项：缓存写入输入每百万 Token 费用（微单位，兼容简化配置写法）。
    #[serde(default)]
    pub cache_creation_input_micros_per_million: Option<u64>,
}

impl ModelServerConfig {
    /// 返回合并顶层 `cache_creation_input_micros_per_million` 后的有效计价配置。
    #[must_use]
    pub const fn effective_pricing(&self) -> ModelPricing {
        let mut pricing = self.pricing;
        if pricing.cache_creation_input_micros_per_million.is_none() {
            pricing.cache_creation_input_micros_per_million =
                self.cache_creation_input_micros_per_million;
        }
        pricing
    }
}

impl std::fmt::Debug for ModelServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelServerConfig")
            .field("profile_id", &self.profile_id)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &"[REDACTED]")
            .field("protocol", &self.protocol)
            .field("supports_vision", &self.supports_vision)
            .field("reasoning_efforts", &self.reasoning_efforts)
            .field("context_window_tokens", &self.context_window_tokens)
            .field("data_scope", &self.data_scope)
            .field("pricing", &self.effective_pricing())
            .field(
                "cache_creation_input_micros_per_million",
                &self.cache_creation_input_micros_per_million,
            )
            .finish()
    }
}

/// 经过启动校验的规范化多模型池结果。
#[derive(Debug, Clone)]
pub struct ResolvedModelPool {
    /// 按配置顺序解析的 `(ModelProfileId, ModelServerConfig)` 列表（保证无重复 ID）。
    pub models: Vec<(ModelProfileId, ModelServerConfig)>,
    /// 默认模型档案 ID（保证存在于 `models` 中）。
    pub default_profile_id: ModelProfileId,
    /// 默认推理档位（若非 `None`，保证受默认模型支持）。
    pub default_reasoning_effort: Option<ReasoningEffort>,
}

/// `RemoteOps` Relay 会话权限模式配置（M3-B2 严禁提供 `full_access` 枚举值）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayPermissionModeConfig {
    /// 仅只读诊断模式（默认）。
    #[default]
    ReadOnly,
    /// 控制端逐项单次审批模式（映射为 `PermissionMode::ControllerApproved`）。
    ControllerApproved,
    /// 外部独立人工通道审批模式（映射为 `PermissionMode::ApprovalRequired`）。
    ApprovalRequired,
}

impl RelayPermissionModeConfig {
    /// 映射为 `remoteops_domain::PermissionMode`（永不映射为 `FullAccess`）。
    #[must_use]
    pub const fn to_domain_permission_mode(self) -> remoteops_domain::PermissionMode {
        match self {
            Self::ReadOnly => remoteops_domain::PermissionMode::ReadOnly,
            Self::ControllerApproved => remoteops_domain::PermissionMode::ControllerApproved,
            Self::ApprovalRequired => remoteops_domain::PermissionMode::ApprovalRequired,
        }
    }
}

/// 可选的 `RemoteOps` Relay 连接配置（缺省时自动以 `UnavailableRemoteExecutor` 离线模式启动）。
#[derive(Clone, Serialize, Deserialize)]
pub struct RelayServerConfig {
    /// Relay 地址（`host:port`）。
    pub relay_address: String,
    /// TLS SNI 主机名。
    pub server_name: String,
    /// 可选自定义 CA 证书路径。
    #[serde(default)]
    pub ca_certificate: Option<PathBuf>,
    /// 可选固定证书 SHA-256 指纹。
    #[serde(default)]
    pub tls_fingerprint: Option<String>,
    /// Controller 认证令牌（调试输出恒脱敏）。
    pub authentication_token: String,
    /// 可选固定 Controller Owner UUID（缺省每次启动生成）。
    #[serde(default)]
    pub owner_id: Option<String>,
    /// Relay 会话权限模式（默认 `read_only`，严禁提供 `full_access`）。
    #[serde(default)]
    pub permission_mode: RelayPermissionModeConfig,
}

impl std::fmt::Debug for RelayServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayServerConfig")
            .field("relay_address", &self.relay_address)
            .field("server_name", &self.server_name)
            .field("ca_certificate", &self.ca_certificate)
            .field("tls_fingerprint", &self.tls_fingerprint)
            .field("authentication_token", &"[REDACTED]")
            .field("owner_id", &self.owner_id)
            .field("permission_mode", &self.permission_mode)
            .finish()
    }
}

/// 本地只读背景知识来源配置项（支持 Markdown 单文件、目录扫描与 JSON/TOML 结构化知识库）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSourceConfig {
    /// 背景来源唯一标识。
    pub source_id: String,
    /// 展示名称。
    pub name: String,
    /// 背景来源类型（`markdown` / `directory` / `structured`，默认 `markdown`）。
    #[serde(default)]
    pub kind: ContextSourceKind,
    /// 简要说明。
    #[serde(default)]
    pub description: String,
    /// 作用域（`global` 或 `project`）。
    pub scope: ContextScope,
    /// 本地文件或目录路径（仅服务端加载使用，绝不向外部 HTTP 接口返回）。
    pub path: PathBuf,
    /// 可选附带的策略约束规则。
    #[serde(default)]
    pub policy_rules: Option<PolicyRuleSet>,
    /// 是否启用（默认 `true`）。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 目录来源最大文件数护栏（仅 `directory` 生效，默认 200）。
    #[serde(default)]
    pub max_files: Option<usize>,
    /// 目录来源单文件最大字节数护栏（仅 `directory` 生效，默认 256 KiB）。
    #[serde(default)]
    pub max_file_bytes: Option<u64>,
    /// 目录来源总字节数护栏（仅 `directory` 生效，默认 4 MiB）。
    #[serde(default)]
    pub max_total_bytes: Option<u64>,
}

/// 单个外部通知通道配置（支持 `webhook` 与 `telegram`，敏感字段自动 `Zeroize` + 严格脱敏 `Debug`）。
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotificationChannelConfig {
    /// HMAC-SHA256 签名通用企业 Webhook 回调通道。
    Webhook {
        /// 通道唯一 ID（仅允许 ASCII 字母、数字、`.`、`_`、`-`，长度 `1..=64`）。
        id: String,
        /// 面向展示的名称。
        display_name: String,
        /// 是否启用该通道（默认 `true`）。
        #[serde(default = "default_true")]
        enabled: bool,
        /// 是否作为未显式指定订阅的工单的默认通道（默认 `false`，严守默认静默）。
        #[serde(default)]
        default_enabled: bool,
        /// 目标回调 URL（生产仅允许 `https://` 且无内嵌凭据、无私网/回环字面 IP）。
        url: String,
        /// HMAC-SHA256 签名密钥（至少 16 字节，自动擦除与脱敏）。
        signing_secret: String,
    },
    /// Telegram Bot API `sendMessage` 通知通道。
    Telegram {
        /// 通道唯一 ID（仅允许 ASCII 字母、数字、`.`、`_`、`-`，长度 `1..=64`）。
        id: String,
        /// 面向展示的名称。
        display_name: String,
        /// 是否启用该通道（默认 `true`）。
        #[serde(default = "default_true")]
        enabled: bool,
        /// 是否作为未显式指定订阅的工单的默认通道（默认 `false`）。
        #[serde(default)]
        default_enabled: bool,
        /// 可选自定义 Telegram Bot API 基础地址（缺省 `https://api.telegram.org`）。
        #[serde(default)]
        api_base_url: Option<String>,
        /// Telegram Bot Token（必填，自动擦除与脱敏）。
        bot_token: String,
        /// 目标会话 `chat_id`（必填，自动擦除与脱敏）。
        chat_id: String,
    },
}

impl Drop for NotificationChannelConfig {
    fn drop(&mut self) {
        match self {
            Self::Webhook {
                url,
                signing_secret,
                ..
            } => {
                url.zeroize();
                signing_secret.zeroize();
            }
            Self::Telegram {
                api_base_url,
                bot_token,
                chat_id,
                ..
            } => {
                if let Some(base) = api_base_url.as_mut() {
                    base.zeroize();
                }
                bot_token.zeroize();
                chat_id.zeroize();
            }
        }
    }
}

impl std::fmt::Debug for NotificationChannelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Webhook {
                id,
                display_name,
                enabled,
                default_enabled,
                ..
            } => f
                .debug_struct("NotificationChannelConfig::Webhook")
                .field("id", id)
                .field("display_name", display_name)
                .field("enabled", enabled)
                .field("default_enabled", default_enabled)
                .field("url", &"[REDACTED]")
                .field("signing_secret", &"[REDACTED]")
                .finish(),
            Self::Telegram {
                id,
                display_name,
                enabled,
                default_enabled,
                ..
            } => f
                .debug_struct("NotificationChannelConfig::Telegram")
                .field("id", id)
                .field("display_name", display_name)
                .field("enabled", enabled)
                .field("default_enabled", default_enabled)
                .field("api_base_url", &"[REDACTED]")
                .field("bot_token", &"[REDACTED]")
                .field("chat_id", &"[REDACTED]")
                .finish(),
        }
    }
}

impl NotificationChannelConfig {
    /// 返回通道 ID 引用。
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Webhook { id, .. } | Self::Telegram { id, .. } => id,
        }
    }
}

/// 可选外部通知配置（默认空且静默，100% 向后兼容旧版配置 JSON）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotificationsConfig {
    /// 已配置的外部通知通道列表（默认空列表）。
    #[serde(default)]
    pub channels: Vec<NotificationChannelConfig>,
    /// 后台 Outbox 兜底轮询间隔（毫秒，默认 `2000`，钳制 `100..=60000`）。
    #[serde(default)]
    pub poll_interval_ms: Option<u64>,
    /// 单次外发 HTTP 请求总超时（秒，默认 `10`，钳制 `1..=30`）。
    #[serde(default)]
    pub request_timeout_secs: Option<u64>,
    /// 单条通知最大投递尝试次数（默认 `5`，钳制 `1..=10`）。
    #[serde(default)]
    pub max_attempts: Option<u32>,
    /// 最大并发外发请求数（默认 `4`，钳制 `1..=16`）。
    #[serde(default)]
    pub max_in_flight: Option<usize>,
}

impl NotificationsConfig {
    /// 根据已校验配置构建通道注册表与单进程 `NotificationDispatcher` 参数。
    #[must_use]
    pub fn build_registry_and_dispatcher(
        &self,
        clock: &Arc<dyn Clock>,
        policy: OutboundSecurityPolicy,
    ) -> (NotificationRegistry, DispatcherConfig) {
        let timeout_secs = self
            .request_timeout_secs
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS);
        let effective_policy = policy.with_request_timeout_secs(timeout_secs);
        let mut registry = NotificationRegistry::new();

        for item in &self.channels {
            match item {
                NotificationChannelConfig::Webhook {
                    id,
                    display_name,
                    enabled,
                    default_enabled,
                    url,
                    signing_secret,
                } => {
                    let summary = NotificationChannelSummary {
                        id: id.trim().to_owned(),
                        kind: NotificationChannelKind::Webhook,
                        display_name: display_name.trim().to_owned(),
                        enabled: *enabled,
                        default_enabled: *default_enabled,
                    };
                    let sender: Option<Arc<dyn NotificationChannelSender>> = enabled.then(|| {
                        Arc::new(WebhookChannelSender::new(
                            WebhookChannelConfig::new(url.clone(), signing_secret.clone()),
                            effective_policy.clone(),
                            Arc::clone(clock),
                        )) as Arc<dyn NotificationChannelSender>
                    });
                    registry.register_channel(
                        summary,
                        sender,
                        vec![signing_secret.clone(), url.clone()],
                    );
                }
                NotificationChannelConfig::Telegram {
                    id,
                    display_name,
                    enabled,
                    default_enabled,
                    api_base_url,
                    bot_token,
                    chat_id,
                } => {
                    let summary = NotificationChannelSummary {
                        id: id.trim().to_owned(),
                        kind: NotificationChannelKind::Telegram,
                        display_name: display_name.trim().to_owned(),
                        enabled: *enabled,
                        default_enabled: *default_enabled,
                    };
                    let mut secrets = vec![bot_token.clone(), chat_id.clone()];
                    if let Some(base) = api_base_url {
                        secrets.push(base.clone());
                    }
                    let sender: Option<Arc<dyn NotificationChannelSender>> = enabled.then(|| {
                        Arc::new(TelegramChannelSender::new(
                            TelegramChannelConfig::new(
                                api_base_url.clone(),
                                bot_token.clone(),
                                chat_id.clone(),
                            ),
                            effective_policy.clone(),
                        )) as Arc<dyn NotificationChannelSender>
                    });
                    registry.register_channel(summary, sender, secrets);
                }
            }
        }

        let dispatcher_cfg = DispatcherConfig {
            poll_interval: Duration::from_millis(
                self.poll_interval_ms.unwrap_or(DEFAULT_POLL_INTERVAL_MS),
            ),
            max_attempts: self.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS),
            max_in_flight: self.max_in_flight.unwrap_or(DEFAULT_MAX_IN_FLIGHT),
            ..DispatcherConfig::default()
        }
        .normalized();

        (registry, dispatcher_cfg)
    }
}

/// Autopilot 无头服务端完整配置。
#[derive(Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    /// `SQLite` 数据库文件路径。
    #[serde(default = "default_db_path")]
    pub db_path: PathBuf,
    /// 本地受保护附件目录路径。
    #[serde(default = "default_attachments_dir")]
    pub attachments_dir: PathBuf,
    /// HTTP 监听地址（默认 `127.0.0.1:8787`）。
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    /// 是否显式允许监听非回环地址（默认 `false`，关闭时监听非回环地址直接拒绝启动）。
    #[serde(default)]
    pub allow_non_loopback: bool,
    /// 是否显式开启受控审批写能力（默认 `false`，保持既有只读安全默认）。
    #[serde(default)]
    pub allow_controlled_writes: bool,
    /// Bearer API Token（必填，长度 >= 16 字节，调试输出恒脱敏）。
    #[serde(default)]
    pub api_token: String,
    /// 兼容 M2-B 的单模型配置（与 `models` 互斥，不可同时提供）。
    #[serde(default)]
    pub model: Option<ModelServerConfig>,
    /// M3-A 多模型池配置列表（与 `model` 互斥）。
    #[serde(default)]
    pub models: Vec<ModelServerConfig>,
    /// 可选默认模型档案 ID（缺省取列表首项；指定时必须存在于模型池中）。
    #[serde(default)]
    pub default_model_profile_id: Option<String>,
    /// 可选默认推理投入档位（若指定非 `None`，必须受默认模型支持）。
    #[serde(default)]
    pub default_reasoning_effort: Option<ReasoningEffort>,
    /// 可选 Relay 连接配置（省略则自动启用离线只读模式）。
    #[serde(default)]
    pub relay: Option<RelayServerConfig>,
    /// 可选本地只读背景来源列表。
    #[serde(default)]
    pub context_sources: Vec<ContextSourceConfig>,
    /// 可选外部通知推送配置（默认空且静默，100% 向后兼容旧版配置）。
    #[serde(default)]
    pub notifications: NotificationsConfig,
    /// 可选静态前端目录覆盖路径（缺省使用单二进制内嵌资源）。
    #[serde(default)]
    pub web_dir: Option<PathBuf>,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("db_path", &self.db_path)
            .field("attachments_dir", &self.attachments_dir)
            .field("listen_addr", &self.listen_addr)
            .field("allow_non_loopback", &self.allow_non_loopback)
            .field("allow_controlled_writes", &self.allow_controlled_writes)
            .field("api_token", &"[REDACTED]")
            .field("model", &self.model)
            .field("models", &self.models)
            .field("default_model_profile_id", &self.default_model_profile_id)
            .field("default_reasoning_effort", &self.default_reasoning_effort)
            .field("relay", &self.relay)
            .field("context_sources", &self.context_sources)
            .field("notifications", &self.notifications)
            .field("web_dir", &self.web_dir)
            .finish()
    }
}

impl ServerConfig {
    /// 从 JSON 文件加载服务端配置。
    ///
    /// # Errors
    ///
    /// 当文件无法读取或 JSON 反序列化失败时返回 [`ConfigError`]。
    pub fn from_json_file(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path_ref = path.as_ref();
        let raw = std::fs::read_to_string(path_ref)
            .map_err(|err| ConfigError::Io(format!("无法读取 {}：{err}", path_ref.display())))?;
        serde_json::from_str(&raw).map_err(|err| ConfigError::Parse(err.to_string()))
    }

    /// 校验监听地址安全默认与 Bearer API Token 强度，返回解析后的 `SocketAddr` 与鉴权器。
    ///
    /// # Errors
    ///
    /// 当监听地址非法、非回环地址未显式放行或 Token 不满足最小 16 字节要求时拒绝启动。
    pub fn validate_security_defaults(&self) -> Result<(SocketAddr, BearerTokenAuth), ConfigError> {
        let addr: SocketAddr = self.listen_addr.parse().map_err(|err| {
            ConfigError::Validation(format!("无效监听地址 `{}`：{err}", self.listen_addr))
        })?;
        if !addr.ip().is_loopback() && !self.allow_non_loopback {
            return Err(ConfigError::Validation(format!(
                "安全默认拒绝监听非回环地址 `{addr}`；如确认暴露到网络，请显式启用 --allow-non-loopback / allow_non_loopback = true"
            )));
        }
        let auth = BearerTokenAuth::from_token(&self.api_token).map_err(ConfigError::Validation)?;
        if self.allow_controlled_writes
            && let Some(relay) = &self.relay
            && relay.permission_mode == RelayPermissionModeConfig::ReadOnly
        {
            return Err(ConfigError::Validation(
                "已开启 allow_controlled_writes = true 且配置了 relay，但 relay.permission_mode 为 read_only（配置自相矛盾，请显式设置为 controller_approved 或 approval_required）".to_owned(),
            ));
        }
        self.validate_notifications()?;
        if let Some(dir) = &self.web_dir {
            let _ = crate::web::WebAssets::from_dir(dir)?;
        }
        Ok((addr, auth))
    }

    /// 校验外部通知通道配置（生产强制严格 SSRF 策略：仅 `https://`、无内嵌凭据、无私网/回环字面 IP）。
    ///
    /// # Errors
    ///
    /// 当通道 ID 非法/重复、URL 不符合生产安全策略、Webhook 签名密钥短于 16 字节或 Telegram 必填项为空时报错拒绝。
    pub fn validate_notifications(&self) -> Result<(), ConfigError> {
        let strict = OutboundSecurityPolicy::strict();
        let mut seen_ids = HashSet::with_capacity(self.notifications.channels.len());

        for channel in &self.notifications.channels {
            let id = channel.id().trim();
            if id.is_empty()
                || id.len() > 64
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                return Err(ConfigError::Validation(format!(
                    "无效通知通道 ID `{}`（须为 1..=64 位 ASCII 字母/数字/./_/-）",
                    channel.id()
                )));
            }
            if !seen_ids.insert(id.to_owned()) {
                return Err(ConfigError::Validation(format!(
                    "通知配置存在重复的通道 ID：`{id}`"
                )));
            }

            match channel {
                NotificationChannelConfig::Webhook {
                    display_name,
                    url,
                    signing_secret,
                    ..
                } => {
                    if display_name.trim().is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "通知通道 `{id}` 的 display_name 不能为空"
                        )));
                    }
                    validate_static_url(url, &strict).map_err(|reason| {
                        ConfigError::Validation(format!(
                            "Webhook 通道 `{id}` 的目标地址未通过生产安全校验：{reason}"
                        ))
                    })?;
                    if signing_secret.len() < MIN_WEBHOOK_SIGNING_SECRET_BYTES {
                        return Err(ConfigError::Validation(format!(
                            "Webhook 通道 `{id}` 的 signing_secret 长度必须至少为 {MIN_WEBHOOK_SIGNING_SECRET_BYTES} 字节"
                        )));
                    }
                }
                NotificationChannelConfig::Telegram {
                    display_name,
                    api_base_url,
                    bot_token,
                    chat_id,
                    ..
                } => {
                    if display_name.trim().is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "通知通道 `{id}` 的 display_name 不能为空"
                        )));
                    }
                    let base = api_base_url
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(DEFAULT_TELEGRAM_API_BASE_URL);
                    validate_static_url(base, &strict).map_err(|reason| {
                        ConfigError::Validation(format!(
                            "Telegram 通道 `{id}` 的 api_base_url 未通过生产安全校验：{reason}"
                        ))
                    })?;
                    if bot_token.trim().is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "Telegram 通道 `{id}` 的 bot_token 不能为空"
                        )));
                    }
                    if chat_id.trim().is_empty() {
                        return Err(ConfigError::Validation(format!(
                            "Telegram 通道 `{id}` 的 chat_id 不能为空"
                        )));
                    }
                }
            }
        }

        Ok(())
    }

    /// 校验并解析多模型池配置（兼容 M2-B 单 `model` 与 M3-A 多 `models`）。
    ///
    /// # Errors
    ///
    /// 当 `model` 与 `models` 同时提供或均为空、`profile_id` 重复、
    /// `default_model_profile_id` 不存在或 `default_reasoning_effort` 不被默认模型支持时报错拒绝。
    pub fn resolve_models(&self) -> Result<ResolvedModelPool, ConfigError> {
        let raw_models: Vec<ModelServerConfig> = match (&self.model, self.models.is_empty()) {
            (Some(_), false) => {
                return Err(ConfigError::Validation(
                    "配置项 `model` 与 `models` 互斥，不可同时提供".to_owned(),
                ));
            }
            (None, true) => {
                return Err(ConfigError::Validation(
                    "必须配置 `model` 或非空的 `models` 模型池列表".to_owned(),
                ));
            }
            (Some(single), true) => vec![single.clone()],
            (None, false) => self.models.clone(),
        };

        let mut seen = HashSet::with_capacity(raw_models.len());
        let mut resolved = Vec::with_capacity(raw_models.len());
        for model_cfg in raw_models {
            let profile_id = ModelProfileId::new(&model_cfg.profile_id).map_err(|err| {
                ConfigError::Validation(format!(
                    "无效模型档案 ID `{}`：{err}",
                    model_cfg.profile_id
                ))
            })?;
            if !seen.insert(profile_id.clone()) {
                return Err(ConfigError::Validation(format!(
                    "模型池中存在重复的 profile_id：`{profile_id}`"
                )));
            }
            resolved.push((profile_id, model_cfg));
        }

        let default_profile_id = match self.default_model_profile_id.as_deref() {
            Some(raw) => {
                let parsed = ModelProfileId::new(raw).map_err(|err| {
                    ConfigError::Validation(format!("无效 default_model_profile_id `{raw}`：{err}"))
                })?;
                if !seen.contains(&parsed) {
                    return Err(ConfigError::Validation(format!(
                        "default_model_profile_id `{parsed}` 不存在于已配置的模型池中"
                    )));
                }
                parsed
            }
            None => resolved[0].0.clone(),
        };

        let default_model = resolved
            .iter()
            .find(|(id, _)| id == &default_profile_id)
            .map(|(_, cfg)| cfg)
            .ok_or_else(|| {
                ConfigError::Validation(format!(
                    "default_model_profile_id `{default_profile_id}` 不存在于已配置的模型池中"
                ))
            })?;

        if let Some(effort) = self.default_reasoning_effort
            && effort != ReasoningEffort::None
            && !default_model.reasoning_efforts.contains(&effort)
        {
            return Err(ConfigError::Validation(format!(
                "默认模型 `{default_profile_id}` 不支持 default_reasoning_effort `{effort:?}`"
            )));
        }

        Ok(ResolvedModelPool {
            models: resolved,
            default_profile_id,
            default_reasoning_effort: self.default_reasoning_effort,
        })
    }
}

fn default_model_profile_id() -> String {
    "default".to_owned()
}

fn default_db_path() -> PathBuf {
    PathBuf::from("./data/autopilot.sqlite3")
}

fn default_attachments_dir() -> PathBuf {
    PathBuf::from("./data/attachments")
}

fn default_listen_addr() -> String {
    DEFAULT_LISTEN_ADDR.to_owned()
}

const fn default_true() -> bool {
    true
}

const fn default_context_window() -> u32 {
    128_000
}

const fn default_data_scope() -> ModelDataScope {
    ModelDataScope::PrivateCloud
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_model(
        profile_id: &str,
        protocol: AiProtocol,
        efforts: Vec<ReasoningEffort>,
    ) -> ModelServerConfig {
        ModelServerConfig {
            profile_id: profile_id.to_owned(),
            base_url: "http://127.0.0.1:9999/v1".to_owned(),
            model: format!("model-{profile_id}"),
            api_key: "dummy-model-placeholder".to_owned(),
            protocol,
            supports_vision: true,
            reasoning_efforts: efforts,
            context_window_tokens: 32_768,
            data_scope: ModelDataScope::PrivateCloud,
            pricing: ModelPricing::default(),
            cache_creation_input_micros_per_million: None,
        }
    }

    fn sample_config(listen_addr: &str, allow_non_loopback: bool, token: &str) -> ServerConfig {
        ServerConfig {
            db_path: PathBuf::from("test.db"),
            attachments_dir: PathBuf::from("att"),
            listen_addr: listen_addr.to_owned(),
            allow_non_loopback,
            allow_controlled_writes: false,
            api_token: token.to_owned(),
            model: Some(sample_model("default", AiProtocol::Responses, Vec::new())),
            models: Vec::new(),
            default_model_profile_id: None,
            default_reasoning_effort: None,
            relay: None,
            context_sources: Vec::new(),
            notifications: NotificationsConfig::default(),
            web_dir: None,
        }
    }

    #[test]
    fn security_defaults_block_non_loopback_unless_opted_in_and_enforce_token_len() {
        let valid_token = "aaaaaaaaaaaaaaaaaaaa";
        assert!(
            sample_config("127.0.0.1:8787", false, valid_token)
                .validate_security_defaults()
                .is_ok()
        );
        assert!(
            sample_config("0.0.0.0:8787", false, valid_token)
                .validate_security_defaults()
                .is_err()
        );
        assert!(
            sample_config("0.0.0.0:8787", true, valid_token)
                .validate_security_defaults()
                .is_ok()
        );
        assert!(
            sample_config("127.0.0.1:8787", false, "short")
                .validate_security_defaults()
                .is_err()
        );

        let debug_str = format!("{:?}", sample_config("127.0.0.1:8787", false, valid_token));
        assert!(!debug_str.contains(valid_token));
        assert!(!debug_str.contains("dummy-model-placeholder"));
    }

    #[test]
    fn model_pool_resolution_validates_exclusivity_duplicates_defaults_and_effort() {
        let valid_token = "aaaaaaaaaaaaaaaaaaaa";

        // 1. 兼容旧版单 model 配置。
        let single = sample_config("127.0.0.1:8787", false, valid_token);
        let pool = single.resolve_models().expect("单模型兼容应通过");
        assert_eq!(pool.models.len(), 1);
        assert_eq!(pool.default_profile_id.as_str(), "default");

        // 2. 同时提供 model 与 models 拒绝。
        let mut both = sample_config("127.0.0.1:8787", false, valid_token);
        both.models = vec![sample_model("m2", AiProtocol::Anthropic, Vec::new())];
        assert!(both.resolve_models().is_err());

        // 3. 均为空拒绝。
        let mut empty = sample_config("127.0.0.1:8787", false, valid_token);
        empty.model = None;
        assert!(empty.resolve_models().is_err());

        // 4. 重复 profile_id 拒绝。
        let mut dup = sample_config("127.0.0.1:8787", false, valid_token);
        dup.model = None;
        dup.models = vec![
            sample_model("same-id", AiProtocol::Responses, vec![ReasoningEffort::Low]),
            sample_model(
                "same-id",
                AiProtocol::Anthropic,
                vec![ReasoningEffort::High],
            ),
        ];
        assert!(dup.resolve_models().is_err());

        // 5. default_model_profile_id 不存在拒绝。
        let mut missing_default = sample_config("127.0.0.1:8787", false, valid_token);
        missing_default.model = None;
        missing_default.models = vec![sample_model(
            "claude",
            AiProtocol::Anthropic,
            vec![ReasoningEffort::Low, ReasoningEffort::High],
        )];
        missing_default.default_model_profile_id = Some("not-found".to_owned());
        assert!(missing_default.resolve_models().is_err());

        // 6. default_reasoning_effort 不受默认模型支持拒绝。
        let mut bad_effort = missing_default.clone();
        bad_effort.default_model_profile_id = Some("claude".to_owned());
        bad_effort.default_reasoning_effort = Some(ReasoningEffort::Max);
        assert!(bad_effort.resolve_models().is_err());

        // 7. 合法多模型池 + Anthropic 协议 + 默认难度通过。
        let mut valid_pool = bad_effort;
        valid_pool.default_reasoning_effort = Some(ReasoningEffort::High);
        let ok = valid_pool.resolve_models().expect("合法多模型池应通过");
        assert_eq!(ok.default_profile_id.as_str(), "claude");
        assert_eq!(ok.default_reasoning_effort, Some(ReasoningEffort::High));
    }

    #[test]
    fn controlled_writes_config_rejects_contradictory_readonly_relay_and_forbids_full_access() {
        let valid_token = "aaaaaaaaaaaaaaaaaaaa";

        // 1. 旧版 JSON 缺省 allow_controlled_writes / permission_mode 100% 向后兼容。
        let legacy: ServerConfig = serde_json::from_str(&format!(
            r#"{{
                "api_token": "{valid_token}",
                "model": {{
                    "base_url": "http://127.0.0.1:9999/v1",
                    "model": "gpt-4.1",
                    "api_key": "aaaaaaaaaaaaaaaa"
                }},
                "relay": {{
                    "relay_address": "127.0.0.1:9000",
                    "server_name": "127.0.0.1",
                    "authentication_token": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }}
            }}"#
        ))
        .expect("旧版 JSON 配置必须兼容反序列化");
        assert!(!legacy.allow_controlled_writes);
        assert_eq!(
            legacy.relay.as_ref().expect("relay").permission_mode,
            RelayPermissionModeConfig::ReadOnly
        );
        assert!(legacy.validate_security_defaults().is_ok());

        // 2. allow_controlled_writes = true + relay.permission_mode = read_only 明确拒绝。
        let mut contradictory = legacy;
        contradictory.allow_controlled_writes = true;
        assert!(contradictory.validate_security_defaults().is_err());

        // 3. 显式配置 controller_approved 或 approval_required 校验通过且映射正确。
        contradictory.relay.as_mut().expect("relay").permission_mode =
            RelayPermissionModeConfig::ControllerApproved;
        assert!(contradictory.validate_security_defaults().is_ok());
        assert_eq!(
            RelayPermissionModeConfig::ControllerApproved.to_domain_permission_mode(),
            remoteops_domain::PermissionMode::ControllerApproved
        );
        assert_eq!(
            RelayPermissionModeConfig::ApprovalRequired.to_domain_permission_mode(),
            remoteops_domain::PermissionMode::ApprovalRequired
        );

        // 4. 严禁反序列化 full_access 枚举值。
        let bad_mode = serde_json::from_str::<RelayPermissionModeConfig>(r#""full_access""#);
        assert!(bad_mode.is_err());
    }

    #[test]
    fn notifications_config_validation_and_secret_redaction() {
        let valid_token = "aaaaaaaaaaaaaaaaaaaa";
        let secret = "s".repeat(24);
        let bot_token = "00000000:aaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let chat_id = "222222222";

        let mut cfg = sample_config("127.0.0.1:8787", false, valid_token);
        cfg.notifications.channels = vec![
            NotificationChannelConfig::Webhook {
                id: "ops-hook".to_owned(),
                display_name: "运维回调".to_owned(),
                enabled: true,
                default_enabled: false,
                url: "https://hooks.example.com/autopilot".to_owned(),
                signing_secret: secret.clone(),
            },
            NotificationChannelConfig::Telegram {
                id: "tg-oncall".to_owned(),
                display_name: "值班机器人".to_owned(),
                enabled: true,
                default_enabled: false,
                api_base_url: None,
                bot_token: bot_token.to_owned(),
                chat_id: chat_id.to_owned(),
            },
        ];
        assert!(cfg.validate_security_defaults().is_ok());

        // Debug 必须彻底隐藏 url、signing_secret、bot_token 与 chat_id。
        let debug_str = format!("{cfg:?}");
        assert!(!debug_str.contains("hooks.example.com"));
        assert!(!debug_str.contains(&secret));
        assert!(!debug_str.contains(bot_token));
        assert!(!debug_str.contains(chat_id));

        // http:// 与回环/私网 IP 与短密钥均拒绝。
        let mut bad_http = sample_config("127.0.0.1:8787", false, valid_token);
        bad_http.notifications.channels = vec![NotificationChannelConfig::Webhook {
            id: "bad-http".to_owned(),
            display_name: "Bad".to_owned(),
            enabled: true,
            default_enabled: false,
            url: "http://hooks.example.com/hook".to_owned(),
            signing_secret: secret.clone(),
        }];
        assert!(bad_http.validate_notifications().is_err());

        let mut bad_ip = sample_config("127.0.0.1:8787", false, valid_token);
        bad_ip.notifications.channels = vec![NotificationChannelConfig::Webhook {
            id: "bad-ip".to_owned(),
            display_name: "Bad IP".to_owned(),
            enabled: true,
            default_enabled: false,
            url: format!("https://{}.{}.{}.{}/hook", 192, 168, 1, 1),
            signing_secret: secret.clone(),
        }];
        assert!(bad_ip.validate_notifications().is_err());

        let mut short_secret = sample_config("127.0.0.1:8787", false, valid_token);
        short_secret.notifications.channels = vec![NotificationChannelConfig::Webhook {
            id: "short-sec".to_owned(),
            display_name: "Short".to_owned(),
            enabled: true,
            default_enabled: false,
            url: "https://hooks.example.com/hook".to_owned(),
            signing_secret: "short".to_owned(),
        }];
        assert!(short_secret.validate_notifications().is_err());

        // 重复 ID 拒绝。
        let mut dup = sample_config("127.0.0.1:8787", false, valid_token);
        dup.notifications.channels = vec![
            NotificationChannelConfig::Telegram {
                id: "dup-ch".to_owned(),
                display_name: "A".to_owned(),
                enabled: true,
                default_enabled: false,
                api_base_url: None,
                bot_token: bot_token.to_owned(),
                chat_id: chat_id.to_owned(),
            },
            NotificationChannelConfig::Telegram {
                id: "dup-ch".to_owned(),
                display_name: "B".to_owned(),
                enabled: true,
                default_enabled: false,
                api_base_url: None,
                bot_token: bot_token.to_owned(),
                chat_id: chat_id.to_owned(),
            },
        ];
        assert!(dup.validate_notifications().is_err());
    }
}
