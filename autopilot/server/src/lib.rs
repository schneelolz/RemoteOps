//! `remoteops-autopilot-server`：无头 HTTP/SSE 最小只读闭环服务端库模块。
//!
//! 公开组件：
//! - [`DiskAttachmentStore`]：受保护的本地磁盘图片附件存储与按需加载器；
//! - [`MarkdownContextProvider`]、[`DirectoryContextProvider`]、[`StructuredContextProvider`] 与 [`ContextRegistry`]：本地只读背景知识提供器与脱敏注册表；
//! - [`BearerTokenAuth`]：固定长度 SHA-256 常量时间比对的 Bearer Token 鉴权；
//! - [`ServerConfig`] 与 [`ResolvedModelPool`]：JSON 配置、多模型池与环境变量/CLI 覆盖校验；
//! - [`AppState`] 与 [`build_router`]：核心无头 HTTP + SSE 路由组合。

pub mod attachments;
pub mod auth;
pub mod config;
pub mod context;
pub mod http;

pub use attachments::{AttachmentError, AttachmentMetadata, DiskAttachmentStore};
pub use auth::{BearerTokenAuth, MIN_API_TOKEN_BYTES};
pub use config::{
    ConfigError, ContextSourceConfig, ContextSourceKind, ModelServerConfig,
    NotificationChannelConfig, NotificationsConfig, RelayPermissionModeConfig, RelayServerConfig,
    ResolvedModelPool, ServerConfig,
};
pub use context::{
    ContextCatalogEntry, ContextRegistry, ContextRegistryEntry, DEFAULT_DIRECTORY_MAX_FILE_BYTES,
    DEFAULT_DIRECTORY_MAX_FILES, DEFAULT_DIRECTORY_MAX_TOTAL_BYTES, DirectoryContextLimits,
    DirectoryContextProvider, MAX_CANDIDATE_CONTEXT_SOURCES, MarkdownContextProvider,
    StructuredContextProvider,
};
pub use http::{
    ActionSummary, AppState, ApproveActionHttpRequest, CheckpointSummary,
    ConfirmContextHttpRequest, ContextsCatalogResponse, CreateTicketHttpRequest,
    EmergencyStopHttpRequest, EmergencyStopHttpResponse, HumanConfirmHttpRequest,
    ModelCatalogEntry, ModelsCatalogResponse, NotificationChannelsCatalogResponse,
    OutboxDeliverySummary, ReconcileActionHttpRequest, RejectActionHttpRequest,
    ResumeTakeoverHttpRequest, SubmitAccessCodeHttpRequest, SubmitReplyHttpRequest,
    SwitchModelHttpRequest, TakeoverHttpRequest, TicketDetailResponse, TicketEnvelope,
    TicketNotificationPolicyResponse, TicketNotificationPolicyView, TicketNotificationsResponse,
    UpdateTicketNotificationsHttpRequest, build_router,
};
