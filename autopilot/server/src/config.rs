//! 服务端配置结构、安全默认校验（回环地址守卫 + 最小 16 字节 Token）与敏感字段脱敏。

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

use remoteops_ai::AiProtocol;
use remoteops_autopilot_core::{ContextScope, ModelDataScope, PolicyRuleSet, ReasoningEffort};
use remoteops_autopilot_remoteops::ModelPricing;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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

/// 单个 `OpenAI` 兼容模型配置。
#[derive(Clone, Serialize, Deserialize)]
pub struct ModelServerConfig {
    /// 模型档案唯一标识（默认 `default`）。
    #[serde(default = "default_model_profile_id")]
    pub profile_id: String,
    /// `OpenAI` 兼容 API 基础地址（例如 `https://api.openai.com/v1`）。
    pub base_url: String,
    /// 模型名称。
    pub model: String,
    /// 模型 API Key / Bearer Token（调试输出恒脱敏）。
    pub api_key: String,
    /// 协议模式（`auto`、`responses`、`chat_completions`）。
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
            .field("pricing", &self.pricing)
            .finish()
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
            .finish()
    }
}

/// 本地 Markdown 背景知识来源配置项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSourceConfig {
    /// 背景来源唯一标识。
    pub source_id: String,
    /// 展示名称。
    pub name: String,
    /// 简要说明。
    #[serde(default)]
    pub description: String,
    /// 作用域（`global` 或 `project`）。
    pub scope: ContextScope,
    /// 本地 `.md` 文件路径。
    pub path: PathBuf,
    /// 可选附带的策略约束规则。
    #[serde(default)]
    pub policy_rules: Option<PolicyRuleSet>,
    /// 是否启用（默认 `true`）。
    #[serde(default = "default_true")]
    pub enabled: bool,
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
    /// Bearer API Token（必填，长度 >= 16 字节，调试输出恒脱敏）。
    #[serde(default)]
    pub api_token: String,
    /// 模型提供方配置。
    pub model: ModelServerConfig,
    /// 可选 Relay 连接配置（省略则自动启用离线只读模式）。
    #[serde(default)]
    pub relay: Option<RelayServerConfig>,
    /// 可选本地 Markdown 背景来源列表。
    #[serde(default)]
    pub context_sources: Vec<ContextSourceConfig>,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("db_path", &self.db_path)
            .field("attachments_dir", &self.attachments_dir)
            .field("listen_addr", &self.listen_addr)
            .field("allow_non_loopback", &self.allow_non_loopback)
            .field("api_token", &"[REDACTED]")
            .field("model", &self.model)
            .field("relay", &self.relay)
            .field("context_sources", &self.context_sources)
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
        Ok((addr, auth))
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

    fn sample_config(listen_addr: &str, allow_non_loopback: bool, token: &str) -> ServerConfig {
        ServerConfig {
            db_path: PathBuf::from("test.db"),
            attachments_dir: PathBuf::from("att"),
            listen_addr: listen_addr.to_owned(),
            allow_non_loopback,
            api_token: token.to_owned(),
            model: ModelServerConfig {
                profile_id: "default".to_owned(),
                base_url: "http://127.0.0.1:9999/v1".to_owned(),
                model: "test".to_owned(),
                api_key: "dummy-model-placeholder".to_owned(),
                protocol: AiProtocol::Responses,
                supports_vision: true,
                reasoning_efforts: Vec::new(),
                context_window_tokens: 32_768,
                data_scope: ModelDataScope::PrivateCloud,
                pricing: ModelPricing::default(),
            },
            relay: None,
            context_sources: Vec::new(),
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
}
