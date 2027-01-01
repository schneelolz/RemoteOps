//! `remoteops-autopilot-server`：无头 HTTP/SSE 最小只读闭环服务端库模块。
//!
//! 公开组件：
//! - [`DiskAttachmentStore`]：受保护的本地磁盘图片附件存储与按需加载器；
//! - [`MarkdownContextProvider`] 与 [`ContextRegistry`]：本地 Markdown 只读背景知识提供器与注册表；
//! - [`BearerTokenAuth`]：固定长度 SHA-256 常量时间比对的 Bearer Token 鉴权；
//! - [`ServerConfig`]：JSON 配置与环境变量/CLI 覆盖校验；
//! - [`AppState`] 与 [`build_router`]：10 个核心无头 HTTP + SSE 路由组合。

pub mod attachments;
pub mod auth;
pub mod config;
pub mod context;
pub mod http;

pub use attachments::{AttachmentError, AttachmentMetadata, DiskAttachmentStore};
pub use auth::{BearerTokenAuth, MIN_API_TOKEN_BYTES};
pub use config::{
    ConfigError, ContextSourceConfig, ModelServerConfig, RelayServerConfig, ServerConfig,
};
pub use context::{ContextRegistry, ContextRegistryEntry, MarkdownContextProvider};
pub use http::{
    ActionSummary, AppState, CheckpointSummary, CreateTicketHttpRequest, EmergencyStopHttpRequest,
    EmergencyStopHttpResponse, HumanConfirmHttpRequest, SubmitAccessCodeHttpRequest,
    SubmitReplyHttpRequest, TicketDetailResponse, TicketEnvelope, build_router,
};
