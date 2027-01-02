//! Telegram Bot API `sendMessage` 通道（纯文本无 Markdown 注入风险，全链路严密脱敏防 `bot_token` 泄露）。

use std::sync::Arc;

use async_trait::async_trait;
use remoteops_autopilot_core::{NotificationEvent, NotificationSeverity};
use serde_json::json;
use zeroize::Zeroizing;

use crate::{
    DeliveryFailure, NotificationChannelSender, OutboxDelivery,
    security::{
        DnsResolver, OutboundSecurityPolicy, SystemDnsResolver, build_pinned_client_for_url,
        classify_http_status, classify_reqwest_error, drain_bounded_response,
    },
};

/// 默认 Telegram Bot API 基础地址。
pub const DEFAULT_TELEGRAM_API_BASE_URL: &str = "https://api.telegram.org";

/// Telegram `sendMessage` 纯文本长度硬上限（低于官方 4096 限制留出安全余量）。
pub const MAX_TELEGRAM_MESSAGE_CHARS: usize = 4000;

/// Telegram 通道敏感配置（自动 `Zeroize` + 严格脱敏 `Debug`）。
#[derive(Clone)]
pub struct TelegramChannelConfig {
    /// Telegram Bot API 基础地址（默认 `https://api.telegram.org`）。
    pub api_base_url: Zeroizing<String>,
    /// Telegram Bot Token（自动 `Zeroizing`，绝不写入日志或 `last_error`）。
    pub bot_token: Zeroizing<String>,
    /// 目标会话 `chat_id`（自动 `Zeroizing`，`Debug` 脱敏）。
    pub chat_id: Zeroizing<String>,
}

impl TelegramChannelConfig {
    /// 构造 Telegram 通道配置（`api_base_url` 为 `None` 时默认使用官方地址）。
    #[must_use]
    pub fn new(
        api_base_url: Option<String>,
        bot_token: impl Into<String>,
        chat_id: impl Into<String>,
    ) -> Self {
        let base = api_base_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_TELEGRAM_API_BASE_URL.to_owned());
        Self {
            api_base_url: Zeroizing::new(base),
            bot_token: Zeroizing::new(bot_token.into()),
            chat_id: Zeroizing::new(chat_id.into()),
        }
    }
}

impl std::fmt::Debug for TelegramChannelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramChannelConfig")
            .field("api_base_url", &"[REDACTED]")
            .field("bot_token", &"[REDACTED]")
            .field("chat_id", &"[REDACTED]")
            .finish()
    }
}

/// Telegram Bot API `sendMessage` 投递器。
pub struct TelegramChannelSender {
    config: TelegramChannelConfig,
    policy: OutboundSecurityPolicy,
    resolver: Arc<dyn DnsResolver>,
}

impl std::fmt::Debug for TelegramChannelSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramChannelSender")
            .field("config", &self.config)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl TelegramChannelSender {
    /// 使用默认系统 DNS 解析器构造 Telegram 投递器。
    #[must_use]
    pub fn new(config: TelegramChannelConfig, policy: OutboundSecurityPolicy) -> Self {
        Self::with_resolver(config, policy, Arc::new(SystemDnsResolver))
    }

    /// 使用自定义 DNS 解析器构造 Telegram 投递器（便于离线测试）。
    #[must_use]
    pub fn with_resolver(
        config: TelegramChannelConfig,
        policy: OutboundSecurityPolicy,
        resolver: Arc<dyn DnsResolver>,
    ) -> Self {
        Self {
            config,
            policy,
            resolver,
        }
    }

    /// 格式化纯文本通知内容并按 UTF-8 字符边界硬截断至 `<= 4000` 字符。
    #[must_use]
    pub fn format_plain_text(event: &NotificationEvent, delivery_id: &str) -> String {
        let level = match event.severity {
            NotificationSeverity::Info => "INFO",
            NotificationSeverity::Warning => "WARNING",
            NotificationSeverity::ActionRequired => "ACTION_REQUIRED",
            NotificationSeverity::Critical => "CRITICAL",
        };
        let waiting_line = event
            .waiting_reason
            .map_or_else(String::new, |reason| format!("\n状态等待原因：{reason:?}"));
        let raw = format!(
            "[RemoteOps Autopilot][{level}] {}\n工单：{}\n轮次：{}\n投递 ID：{}{}\n\n{}",
            event.title, event.ticket_id, event.run_id, delivery_id, waiting_line, event.message
        );
        truncate_chars(&raw, MAX_TELEGRAM_MESSAGE_CHARS)
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() && max_chars >= 3 {
        let prefix: String = collected.chars().take(max_chars - 3).collect();
        format!("{prefix}...")
    } else {
        collected
    }
}

#[async_trait]
impl NotificationChannelSender for TelegramChannelSender {
    async fn send(&self, item: &OutboxDelivery) -> Result<(), DeliveryFailure> {
        let text = Self::format_plain_text(&item.event, &item.delivery_id);
        let body = serde_json::to_vec(&json!({
            "chat_id": self.config.chat_id.as_str(),
            "text": text,
            "disable_web_page_preview": true,
        }))
        .map_err(|_| DeliveryFailure::Permanent("telegram_payload_serialize_failed".to_owned()))?;
        if body.len() > self.policy.max_request_body_bytes() {
            return Err(DeliveryFailure::Permanent(
                "telegram_payload_too_large".to_owned(),
            ));
        }

        // 仅在发送瞬间构造含 bot_token 的完整 URL，并使用 Zeroizing 及时清理；
        // 任何失败分支均只返回抽象状态码/类别，严禁把 URL 或 reqwest::Error 原文写入错误与日志。
        let base_trimmed = self.config.api_base_url.trim_end_matches('/');
        let endpoint = Zeroizing::new(format!(
            "{base_trimmed}/bot{}/sendMessage",
            self.config.bot_token.as_str()
        ));

        let (url, client) =
            build_pinned_client_for_url(endpoint.as_str(), &self.policy, &self.resolver).await?;

        let response = client
            .post(url)
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|err| classify_reqwest_error(&err))?;

        let status = response.status();
        let _ = drain_bounded_response(response, self.policy.max_response_body_bytes()).await;
        classify_http_status(status)
    }
}
