//! `remoteops-autopilot-notify`：Autopilot 可选外部通知适配器。
//!
//! 架构定位与诚实边界：
//! - 定位为 **入队尽力而为（best-effort enqueue）+ 入队后 `SQLite` 持久化至少一次投递（at-least-once after enqueue）**；
//! - 页面 / SSE 永远是唯一真状态源，外部推送纯属可选提醒，绝不阻塞、回滚或污染核心工单状态机；
//! - 默认静默：未配置通道、未订阅或显式静音时零入队、零出站请求；
//! - 内置两类通道：HMAC-SHA256 签名企业回调 [`WebhookChannelSender`] 与 Telegram Bot API [`TelegramChannelSender`]，
//!   同时暴露 object-safe [`NotificationChannelSender`] trait 供后续扩展飞书/钉钉/企业邮件等通道；
//! - 全链路防 SSRF / 防 DNS-Rebinding（`resolve_to_addrs` 钉死校验 IP、禁重定向、流式有界响应体读取与严格脱敏）。

pub mod outbox;
pub mod security;
pub mod telegram;
pub mod webhook;

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use remoteops_autopilot_core::NotificationEvent;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub use outbox::{
    DEFAULT_BATCH_SIZE, DEFAULT_MAX_ATTEMPTS, DEFAULT_MAX_IN_FLIGHT, DEFAULT_POLL_INTERVAL_MS,
    DEFAULT_RETRY_BACKOFF_SECS, DispatcherConfig, DispatcherRuntime, DispatcherTickReport,
    MAX_MAX_ATTEMPTS, MAX_MAX_IN_FLIGHT, MAX_POLL_INTERVAL_MS, MIN_MAX_ATTEMPTS, MIN_MAX_IN_FLIGHT,
    MIN_POLL_INTERVAL_MS, NotificationDispatcher, OutboxNotifier,
};
pub use security::{
    DEFAULT_CONNECT_TIMEOUT_SECS, DEFAULT_REQUEST_TIMEOUT_SECS, DnsResolver,
    MAX_REQUEST_BODY_BYTES, MAX_REQUEST_TIMEOUT_SECS, MAX_RESPONSE_BODY_BYTES,
    MIN_REQUEST_TIMEOUT_SECS, OutboundSecurityPolicy, SystemDnsResolver, is_blocked_ip,
    validate_static_url,
};
pub use telegram::{
    DEFAULT_TELEGRAM_API_BASE_URL, MAX_TELEGRAM_MESSAGE_CHARS, TelegramChannelConfig,
    TelegramChannelSender,
};
pub use webhook::{
    HEADER_DELIVERY_ID, HEADER_SIGNATURE, HEADER_TIMESTAMP, MIN_WEBHOOK_SIGNING_SECRET_BYTES,
    WebhookChannelConfig, WebhookChannelSender, WebhookPayload, compute_hmac_sha256_hex,
    sign_webhook_payload, verify_webhook_signature,
};

/// 写入 `SQLite` `last_error` 与日志时的脱敏错误信息最大字符长度。
pub const MAX_REDACTED_ERROR_CHARS: usize = 256;

/// 外部通知通道类型枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationChannelKind {
    /// HMAC-SHA256 签名通用企业 Webhook 回调。
    Webhook,
    /// Telegram Bot API `sendMessage` 通道。
    Telegram,
}

/// 对外暴露的脱敏通道目录摘要（绝不含 URL、签名密钥、Bot Token 或 `chat_id`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationChannelSummary {
    /// 通道唯一 ID。
    pub id: String,
    /// 通道类型（`webhook` / `telegram`）。
    pub kind: NotificationChannelKind,
    /// 展示名称。
    pub display_name: String,
    /// 当前是否已启用。
    pub enabled: bool,
    /// 是否作为未显式指定订阅工单的默认推送通道。
    pub default_enabled: bool,
}

/// 单条待投递的 Outbox 交付载体。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxDelivery {
    /// `SQLite` `notification_outbox.outbox_id`。
    pub outbox_id: i64,
    /// 跨重试全程稳定不变的幂等投递 ID。
    pub delivery_id: String,
    /// 目标通道 ID。
    pub channel: String,
    /// 当前尝试序号（从 1 开始递增）。
    pub attempt_number: u32,
    /// 脱敏通知事件体。
    pub event: NotificationEvent,
}

/// 通道单次投递失败分类。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeliveryFailure {
    /// 临时性失败（网络超时、连接中断、DNS 临时失败、HTTP 408/429/5xx），触发指数退避重试。
    #[error("transient delivery failure: {0}")]
    Transient(String),
    /// 确定性永久失败（HTTP 4xx（除 408/429）、3xx 重定向拦截、SSRF 拦截、通道移除/禁用、载荷超限），直接转入 `dead_letter`。
    #[error("permanent delivery failure: {0}")]
    Permanent(String),
}

/// 可扩展通知通道投递器抽象（object-safe）。
#[async_trait]
pub trait NotificationChannelSender: Send + Sync {
    /// 向外部目标发送单条通知。
    async fn send(&self, item: &OutboxDelivery) -> Result<(), DeliveryFailure>;
}

/// 兜底脱敏清洗器：清除所有已注册通道密钥、Token、`chat_id`、完整 URL 与 `/bot...` 路径并截断长度。
#[derive(Clone, Default)]
pub struct Redactor {
    secrets: Vec<Zeroizing<String>>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("secret_count", &self.secrets.len())
            .finish()
    }
}

impl Redactor {
    /// 创建一个空的脱敏清洗器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一条需要兜底擦除的敏感字符串（自动跳过空串）。
    pub fn register_secret(&mut self, secret: impl Into<String>) {
        let value = secret.into();
        if !value.is_empty() {
            self.secrets.push(Zeroizing::new(value));
        }
    }

    /// 清洗并截断错误文本（保证绝对不泄露任何已登记密钥、URL 或 Telegram `/bot...` 路径）。
    #[must_use]
    pub fn redact_error(&self, input: &str) -> String {
        let mut sanitized = input.to_owned();
        for secret in &self.secrets {
            if !secret.is_empty() && sanitized.contains(secret.as_str()) {
                sanitized = sanitized.replace(secret.as_str(), "[REDACTED]");
            }
        }
        sanitized = strip_urls_and_bot_paths(&sanitized);
        let cleaned: String = sanitized
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .take(MAX_REDACTED_ERROR_CHARS)
            .collect();
        cleaned.trim().to_owned()
    }
}

fn strip_urls_and_bot_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let next_url = rest
            .find("https://")
            .into_iter()
            .chain(rest.find("http://"))
            .chain(rest.find("/bot"))
            .min();
        let Some(pos) = next_url else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        out.push_str("[REDACTED_URL]");
        let after = &rest[pos..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | ',' | ';'))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out
}

struct RegisteredChannel {
    summary: NotificationChannelSummary,
    sender: Option<Arc<dyn NotificationChannelSender>>,
}

/// 服务端通知通道脱敏注册表（统一管理通道元数据、投递器与全局兜底 [`Redactor`]）。
#[derive(Default)]
pub struct NotificationRegistry {
    order: Vec<String>,
    channels: HashMap<String, RegisteredChannel>,
    redactor: Redactor,
}

impl std::fmt::Debug for NotificationRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NotificationRegistry")
            .field("channels", &self.catalog())
            .finish()
    }
}

impl NotificationRegistry {
    /// 创建空的通道注册表（默认静默状态）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一个通知通道（含脱敏摘要、启用时的投递器与需要脱敏的敏感片段）。
    pub fn register_channel(
        &mut self,
        summary: NotificationChannelSummary,
        sender: Option<Arc<dyn NotificationChannelSender>>,
        sensitive_values: Vec<String>,
    ) {
        for secret in sensitive_values {
            self.redactor.register_secret(secret);
        }
        let id = summary.id.clone();
        if !self.channels.contains_key(&id) {
            self.order.push(id.clone());
        }
        let effective_sender = if summary.enabled { sender } else { None };
        self.channels.insert(
            id,
            RegisteredChannel {
                summary,
                sender: effective_sender,
            },
        );
    }

    /// 返回已登记通道总数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// 是否未登记任何通道。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// 返回按配置顺序排列的脱敏通道目录（绝不含 URL、密钥或 Token）。
    #[must_use]
    pub fn catalog(&self) -> Vec<NotificationChannelSummary> {
        self.order
            .iter()
            .filter_map(|id| self.channels.get(id).map(|entry| entry.summary.clone()))
            .collect()
    }

    /// 返回当前已启用且 `default_enabled == true` 的通道 ID 列表。
    #[must_use]
    pub fn default_enabled_channel_ids(&self) -> Vec<String> {
        self.order
            .iter()
            .filter_map(|id| {
                let entry = self.channels.get(id)?;
                (entry.summary.enabled && entry.summary.default_enabled && entry.sender.is_some())
                    .then(|| entry.summary.id.clone())
            })
            .collect()
    }

    /// 校验并去重工单请求的通道 ID 列表：全部通道必须存在且处于启用状态。
    ///
    /// # Errors
    ///
    /// 当任一通道 ID 为空、不存在或已被禁用时返回中文错误说明。
    pub fn validate_enabled_channels(&self, raw_ids: &[String]) -> Result<Vec<String>, String> {
        let mut deduped = Vec::with_capacity(raw_ids.len());
        for raw in raw_ids {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("通知通道 ID 不能为空".to_owned());
            }
            let Some(entry) = self.channels.get(trimmed) else {
                return Err(format!("未知的通知通道 ID：{trimmed}"));
            };
            if !entry.summary.enabled || entry.sender.is_none() {
                return Err(format!("通知通道 `{trimmed}` 未启用"));
            }
            if !deduped.iter().any(|existing| existing == trimmed) {
                deduped.push(trimmed.to_owned());
            }
        }
        Ok(deduped)
    }

    /// 按通道 ID 获取已启用的投递器实例。
    #[must_use]
    pub fn get_enabled_sender(&self, id: &str) -> Option<Arc<dyn NotificationChannelSender>> {
        let entry = self.channels.get(id)?;
        entry
            .summary
            .enabled
            .then(|| entry.sender.clone())
            .flatten()
    }

    /// 返回全局兜底脱敏清洗器。
    #[must_use]
    pub const fn redactor(&self) -> &Redactor {
        &self.redactor
    }
}
