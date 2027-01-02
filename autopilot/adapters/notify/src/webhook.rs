//! HMAC-SHA256 签名通用企业回调 Webhook 通道（基于审计过的 `hmac` + `sha2` crate，严禁手写 HMAC）。

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use remoteops_autopilot_core::{Clock, NotificationSeverity, RunId, TicketId, WaitingReason};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::{
    DeliveryFailure, NotificationChannelSender, OutboxDelivery,
    security::{
        DnsResolver, OutboundSecurityPolicy, SystemDnsResolver, build_pinned_client_for_url,
        classify_http_status, classify_reqwest_error, drain_bounded_response,
    },
};

/// Webhook 稳定投递幂等 ID 请求头（跨重试全程不变）。
pub const HEADER_DELIVERY_ID: &str = "X-RemoteOps-Delivery-Id";

/// Webhook 签发时间戳请求头（Unix 秒）。
pub const HEADER_TIMESTAMP: &str = "X-RemoteOps-Timestamp";

/// Webhook HMAC-SHA256 签名请求头（格式：`sha256=<lowercase_hex>`）。
pub const HEADER_SIGNATURE: &str = "X-RemoteOps-Signature";

/// Webhook 签名密钥最小字节长度要求。
pub const MIN_WEBHOOK_SIGNING_SECRET_BYTES: usize = 16;

type HmacSha256 = Hmac<Sha256>;

/// 计算原始 HMAC-SHA256 小写十六进制摘要（基于官方审计过的 `hmac` + `sha2`）。
///
/// # Panics
///
/// HMAC-SHA256 接受任意长度密钥，理论上不会 panic。
#[must_use]
pub fn compute_hmac_sha256_hex(secret: &[u8], message: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret).expect("HMAC-SHA256 accepts keys of any length");
    mac.update(message);
    hex::encode(mac.finalize().into_bytes())
}

/// 生成标准 Webhook 签名头值：`sha256=<lowercase_hex>`。
///
/// 签名原文格式：`"{timestamp}.{delivery_id}." + body_bytes`。
///
/// # Panics
///
/// HMAC-SHA256 接受任意长度密钥，理论上不会 panic。
#[must_use]
pub fn sign_webhook_payload(
    secret: &str,
    timestamp: i64,
    delivery_id: &str,
    body: &[u8],
) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect("HMAC-SHA256 accepts keys of any length");
    let ts_text = timestamp.to_string();
    mac.update(ts_text.as_bytes());
    mac.update(b".");
    mac.update(delivery_id.as_bytes());
    mac.update(b".");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

/// 常量时间校验 `X-RemoteOps-Signature` 签名头是否合法。
///
/// 内部使用 `hmac::Mac::verify_slice`（基于 `subtle` 常量时间比对），防时序侧信道。
#[must_use]
pub fn verify_webhook_signature(
    secret: &str,
    timestamp: i64,
    delivery_id: &str,
    body: &[u8],
    signature_header: &str,
) -> bool {
    let Some(hex_digest) = signature_header.strip_prefix("sha256=") else {
        return false;
    };
    let Ok(provided_bytes) = hex::decode(hex_digest) else {
        return false;
    };
    if provided_bytes.len() != 32 {
        return false;
    }

    let Ok(mut mac) = HmacSha256::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    let ts_text = timestamp.to_string();
    mac.update(ts_text.as_bytes());
    mac.update(b".");
    mac.update(delivery_id.as_bytes());
    mac.update(b".");
    mac.update(body);
    mac.verify_slice(&provided_bytes).is_ok()
}

/// Webhook 通道敏感配置（自动 `Zeroize` + 严格脱敏 `Debug`）。
#[derive(Clone)]
pub struct WebhookChannelConfig {
    /// 目标回调地址（自动 `Zeroizing`，`Debug` 脱敏）。
    pub url: Zeroizing<String>,
    /// HMAC-SHA256 签名密钥（自动 `Zeroizing`，`Debug` 脱敏）。
    pub signing_secret: Zeroizing<String>,
}

impl WebhookChannelConfig {
    /// 构造 Webhook 通道配置。
    #[must_use]
    pub fn new(url: impl Into<String>, signing_secret: impl Into<String>) -> Self {
        Self {
            url: Zeroizing::new(url.into()),
            signing_secret: Zeroizing::new(signing_secret.into()),
        }
    }
}

impl std::fmt::Debug for WebhookChannelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookChannelConfig")
            .field("url", &"[REDACTED]")
            .field("signing_secret", &"[REDACTED]")
            .finish()
    }
}

/// 发往 Webhook 接收端的标准 JSON 载荷结构（仅含脱敏事件字段）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookPayload {
    /// 跨重试稳定的投递幂等 ID（供接收端去重）。
    pub delivery_id: String,
    /// 关联工单 ID。
    pub ticket_id: TicketId,
    /// 关联执行轮次 ID。
    pub run_id: RunId,
    /// 通知严重级别。
    pub severity: NotificationSeverity,
    /// 通知标题。
    pub title: String,
    /// 脱敏后的通知正文。
    pub message: String,
    /// 若处于等待态，附带等待原因。
    pub waiting_reason: Option<WaitingReason>,
    /// 通知产生时间。
    pub occurred_at: DateTime<Utc>,
}

/// HMAC-SHA256 签名通用企业 Webhook 投递器。
pub struct WebhookChannelSender {
    config: WebhookChannelConfig,
    policy: OutboundSecurityPolicy,
    clock: Arc<dyn Clock>,
    resolver: Arc<dyn DnsResolver>,
}

impl std::fmt::Debug for WebhookChannelSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookChannelSender")
            .field("config", &self.config)
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl WebhookChannelSender {
    /// 使用默认系统 DNS 解析器构造 Webhook 投递器。
    #[must_use]
    pub fn new(
        config: WebhookChannelConfig,
        policy: OutboundSecurityPolicy,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self::with_resolver(config, policy, clock, Arc::new(SystemDnsResolver))
    }

    /// 使用自定义 DNS 解析器构造 Webhook 投递器（便于离线测试模拟 DNS Rebinding）。
    #[must_use]
    pub fn with_resolver(
        config: WebhookChannelConfig,
        policy: OutboundSecurityPolicy,
        clock: Arc<dyn Clock>,
        resolver: Arc<dyn DnsResolver>,
    ) -> Self {
        Self {
            config,
            policy,
            clock,
            resolver,
        }
    }
}

#[async_trait]
impl NotificationChannelSender for WebhookChannelSender {
    async fn send(&self, item: &OutboxDelivery) -> Result<(), DeliveryFailure> {
        let payload = WebhookPayload {
            delivery_id: item.delivery_id.clone(),
            ticket_id: item.event.ticket_id.clone(),
            run_id: item.event.run_id.clone(),
            severity: item.event.severity,
            title: item.event.title.clone(),
            message: item.event.message.clone(),
            waiting_reason: item.event.waiting_reason,
            occurred_at: item.event.occurred_at,
        };
        let body = serde_json::to_vec(&payload).map_err(|_| {
            DeliveryFailure::Permanent("webhook_payload_serialize_failed".to_owned())
        })?;
        if body.len() > self.policy.max_request_body_bytes() {
            return Err(DeliveryFailure::Permanent(
                "webhook_payload_too_large".to_owned(),
            ));
        }

        let (url, client) =
            build_pinned_client_for_url(self.config.url.as_str(), &self.policy, &self.resolver)
                .await?;

        let timestamp = self.clock.now().timestamp();
        let signature = sign_webhook_payload(
            self.config.signing_secret.as_str(),
            timestamp,
            &item.delivery_id,
            &body,
        );

        let response = client
            .post(url)
            .header("Content-Type", "application/json")
            .header(HEADER_DELIVERY_ID, &item.delivery_id)
            .header(HEADER_TIMESTAMP, timestamp.to_string())
            .header(HEADER_SIGNATURE, signature)
            .body(body)
            .send()
            .await
            .map_err(|err| classify_reqwest_error(&err))?;

        let status = response.status();
        let _ = drain_bounded_response(response, self.policy.max_response_body_bytes()).await;
        classify_http_status(status)
    }
}
