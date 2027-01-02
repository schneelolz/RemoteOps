//! 工单通知订阅策略（`ticket_notification_policies`）与通知发件箱（`notification_outbox`）的纯同步 `SQLite` 读写。
//!
//! 持久化安全红线：
//! - 仅保存脱敏后的通道 ID、静音标记与通知事件 JSON；
//! - 严禁写入任何 Webhook URL、签名密钥、Telegram Bot Token、`chat_id` 或远端控制码。

use crate::codec::{decode_run_id, decode_ticket_id, decode_timestamp, encode_timestamp};
use crate::error::SqliteStoreError;
use chrono::{DateTime, Utc};
use remoteops_autopilot_core::{NotificationSeverity, RunId, StoreError, TicketId};
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// 通知历史查询上限钳制值（防止无界扫描）。
pub const MAX_TICKET_NOTIFICATION_LIMIT: usize = 100;

/// 单工单持久化通知订阅与静音策略。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketNotificationPolicy {
    /// 目标工单 ID。
    pub ticket_id: TicketId,
    /// 是否对该工单静音（`true` 时不向任何通道入队）。
    pub muted: bool,
    /// 已订阅的通道 ID 列表（仅含非空通道 ID，不含 URL 或密钥）。
    pub channels: Vec<String>,
    /// 策略最近更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 发件箱投递记录状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxStatus {
    /// 等待首次投递。
    Pending,
    /// 已成功送达。
    Sent,
    /// 上次投递临时失败，等待退避重试。
    Failed,
    /// 确定性失败或重试次数耗尽，已进入死信不再自动投递。
    DeadLetter,
}

/// 写入 `notification_outbox` 的新建记录输入参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewNotificationOutboxEntry {
    /// 可选调用方提供的稳定投递幂等 ID；为 `None` 时由存储层自动生成 UUID v4。
    pub delivery_id: Option<String>,
    /// 关联工单 ID。
    pub ticket_id: TicketId,
    /// 关联执行轮次 ID。
    pub run_id: RunId,
    /// 通知严重级别。
    pub severity: NotificationSeverity,
    /// 目标通道 ID。
    pub channel: String,
    /// 脱敏后的通知事件 JSON 字符串（绝不含密钥或通道 URL）。
    pub payload_json: String,
    /// 首次允许投递的 UTC 时间。
    pub next_attempt_at: DateTime<Utc>,
    /// 入队 UTC 时间。
    pub created_at: DateTime<Utc>,
}

/// `notification_outbox` 表中的单条持久化通知投递记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationOutboxEntry {
    /// `SQLite` 自增发件箱记录 ID。
    pub outbox_id: i64,
    /// 跨重试全程保持不变的稳定投递幂等 ID。
    pub delivery_id: String,
    /// 关联工单 ID。
    pub ticket_id: TicketId,
    /// 关联执行轮次 ID。
    pub run_id: RunId,
    /// 通知严重级别。
    pub severity: NotificationSeverity,
    /// 目标通道 ID。
    pub channel: String,
    /// 脱敏后的通知事件 JSON 字符串。
    pub payload_json: String,
    /// 当前投递状态。
    pub status: OutboxStatus,
    /// 已执行投递尝试次数。
    pub attempt_count: u32,
    /// 下次允许重试的 UTC 时间。
    pub next_attempt_at: DateTime<Utc>,
    /// 最近一次脱敏错误信息（成功时为 `None`）。
    pub last_error: Option<String>,
    /// 记录创建时间。
    pub created_at: DateTime<Utc>,
    /// 记录最近更新时间。
    pub updated_at: DateTime<Utc>,
}

const fn encode_severity(severity: NotificationSeverity) -> &'static str {
    match severity {
        NotificationSeverity::Info => "info",
        NotificationSeverity::Warning => "warning",
        NotificationSeverity::ActionRequired => "action_required",
        NotificationSeverity::Critical => "critical",
    }
}

fn decode_severity(raw: &str) -> Result<NotificationSeverity, SqliteStoreError> {
    match raw {
        "info" => Ok(NotificationSeverity::Info),
        "warning" => Ok(NotificationSeverity::Warning),
        "action_required" => Ok(NotificationSeverity::ActionRequired),
        "critical" => Ok(NotificationSeverity::Critical),
        other => Err(SqliteStoreError::CorruptData(format!(
            "未知 notification_outbox.severity 枚举值：{other}"
        ))),
    }
}

const fn encode_outbox_status(status: OutboxStatus) -> &'static str {
    match status {
        OutboxStatus::Pending => "pending",
        OutboxStatus::Sent => "sent",
        OutboxStatus::Failed => "failed",
        OutboxStatus::DeadLetter => "dead_letter",
    }
}

fn decode_outbox_status(raw: &str) -> Result<OutboxStatus, SqliteStoreError> {
    match raw {
        "pending" => Ok(OutboxStatus::Pending),
        "sent" => Ok(OutboxStatus::Sent),
        "failed" => Ok(OutboxStatus::Failed),
        "dead_letter" => Ok(OutboxStatus::DeadLetter),
        other => Err(SqliteStoreError::CorruptData(format!(
            "未知 notification_outbox.status 枚举值：{other}"
        ))),
    }
}

fn decode_attempt_count(raw: i64) -> Result<u32, SqliteStoreError> {
    u32::try_from(raw).map_err(|_| {
        SqliteStoreError::CorruptData(format!("非法 notification_outbox.attempt_count 值：{raw}"))
    })
}

type RawOutboxRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    String,
    Option<String>,
    String,
    String,
);

fn parse_outbox_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawOutboxRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
    ))
}

fn decode_outbox_row(raw: RawOutboxRow) -> Result<NotificationOutboxEntry, StoreError> {
    let (
        outbox_id,
        delivery_id,
        ticket_id_raw,
        run_id_raw,
        severity_raw,
        channel,
        payload_json,
        status_raw,
        attempt_count_raw,
        next_attempt_at_raw,
        last_error,
        created_at_raw,
        updated_at_raw,
    ) = raw;

    if delivery_id.trim().is_empty() {
        return Err(SqliteStoreError::CorruptData(
            "notification_outbox.delivery_id 不能为空".to_owned(),
        )
        .into());
    }

    Ok(NotificationOutboxEntry {
        outbox_id,
        delivery_id,
        ticket_id: decode_ticket_id(&ticket_id_raw)?,
        run_id: decode_run_id(&run_id_raw)?,
        severity: decode_severity(&severity_raw)?,
        channel,
        payload_json,
        status: decode_outbox_status(&status_raw)?,
        attempt_count: decode_attempt_count(attempt_count_raw)?,
        next_attempt_at: decode_timestamp(
            &next_attempt_at_raw,
            "notification_outbox.next_attempt_at",
        )?,
        last_error,
        created_at: decode_timestamp(&created_at_raw, "notification_outbox.created_at")?,
        updated_at: decode_timestamp(&updated_at_raw, "notification_outbox.updated_at")?,
    })
}

/// 持久化写入或更新单工单通知订阅策略（校验目标工单存在，防孤立写入）。
pub(crate) fn set_ticket_notification_policy_tx(
    conn: &mut Connection,
    policy: &TicketNotificationPolicy,
) -> Result<(), StoreError> {
    let mut normalized_channels = Vec::with_capacity(policy.channels.len());
    for raw in &policy.channels {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidState(
                "通知策略通道 ID 不能为空白".to_owned(),
            ));
        }
        if !normalized_channels
            .iter()
            .any(|existing| existing == trimmed)
        {
            normalized_channels.push(trimmed.to_owned());
        }
    }

    let channels_json =
        serde_json::to_string(&normalized_channels).map_err(SqliteStoreError::from)?;
    let updated_at = encode_timestamp(policy.updated_at);
    let muted_i64 = i64::from(policy.muted);

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(SqliteStoreError::from)?;

    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM tickets WHERE ticket_id = ?1",
            params![policy.ticket_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(SqliteStoreError::from)?;
    if exists.is_none() {
        return Err(StoreError::NotFound(policy.ticket_id.to_string()));
    }

    tx.execute(
        "INSERT INTO ticket_notification_policies (
            ticket_id, muted, channels_json, updated_at
        ) VALUES (?1, ?2, ?3, ?4)
        ON CONFLICT(ticket_id) DO UPDATE SET
            muted = excluded.muted,
            channels_json = excluded.channels_json,
            updated_at = excluded.updated_at",
        params![
            policy.ticket_id.as_str(),
            muted_i64,
            channels_json,
            updated_at
        ],
    )
    .map_err(SqliteStoreError::from)?;

    tx.commit().map_err(SqliteStoreError::from)?;
    Ok(())
}

/// 读取单工单持久化通知订阅策略（未显式配置时返回 `Ok(None)`）。
pub(crate) fn get_ticket_notification_policy_tx(
    conn: &Connection,
    ticket_id: &TicketId,
) -> Result<Option<TicketNotificationPolicy>, StoreError> {
    let raw_opt = conn
        .query_row(
            "SELECT ticket_id, muted, channels_json, updated_at
             FROM ticket_notification_policies
             WHERE ticket_id = ?1",
            params![ticket_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .map_err(SqliteStoreError::from)?;

    let Some((tid_raw, muted_raw, channels_json, updated_at_raw)) = raw_opt else {
        return Ok(None);
    };

    let channels: Vec<String> =
        serde_json::from_str(&channels_json).map_err(SqliteStoreError::from)?;
    Ok(Some(TicketNotificationPolicy {
        ticket_id: decode_ticket_id(&tid_raw)?,
        muted: muted_raw != 0,
        channels,
        updated_at: decode_timestamp(&updated_at_raw, "ticket_notification_policies.updated_at")?,
    }))
}

/// 在 `BEGIN IMMEDIATE` 事务内写入一条 `notification_outbox` 记录并返回完整条目。
pub(crate) fn enqueue_notification_tx(
    conn: &mut Connection,
    entry: &NewNotificationOutboxEntry,
) -> Result<NotificationOutboxEntry, StoreError> {
    let channel = entry.channel.trim();
    if channel.is_empty() {
        return Err(StoreError::InvalidState(
            "notification_outbox.channel 不能为空".to_owned(),
        ));
    }

    let delivery_id = match entry.delivery_id.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(StoreError::InvalidState(
                    "notification_outbox.delivery_id 不能为空白".to_owned(),
                ));
            }
            trimmed.to_owned()
        }
        None => Uuid::new_v4().to_string(),
    };

    // 校验 payload_json 必须是合法 JSON 文本。
    let _: serde_json::Value =
        serde_json::from_str(&entry.payload_json).map_err(SqliteStoreError::from)?;

    let severity_str = encode_severity(entry.severity);
    let status_str = encode_outbox_status(OutboxStatus::Pending);
    let next_attempt_str = encode_timestamp(entry.next_attempt_at);
    let created_at_str = encode_timestamp(entry.created_at);

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(SqliteStoreError::from)?;

    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM tickets WHERE ticket_id = ?1",
            params![entry.ticket_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(SqliteStoreError::from)?;
    if exists.is_none() {
        return Err(StoreError::NotFound(entry.ticket_id.to_string()));
    }

    tx.execute(
        "INSERT INTO notification_outbox (
            delivery_id, ticket_id, run_id, severity, channel, payload_json,
            status, attempt_count, next_attempt_at, last_error, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, NULL, ?9, ?9)",
        params![
            delivery_id,
            entry.ticket_id.as_str(),
            entry.run_id.as_str(),
            severity_str,
            channel,
            entry.payload_json,
            status_str,
            next_attempt_str,
            created_at_str,
        ],
    )
    .map_err(SqliteStoreError::from)?;

    let outbox_id = tx.last_insert_rowid();
    tx.commit().map_err(SqliteStoreError::from)?;

    Ok(NotificationOutboxEntry {
        outbox_id,
        delivery_id,
        ticket_id: entry.ticket_id.clone(),
        run_id: entry.run_id.clone(),
        severity: entry.severity,
        channel: channel.to_owned(),
        payload_json: entry.payload_json.clone(),
        status: OutboxStatus::Pending,
        attempt_count: 0,
        next_attempt_at: entry.next_attempt_at,
        last_error: None,
        created_at: entry.created_at,
        updated_at: entry.created_at,
    })
}

/// 查询当前到期应投递的通知批次（`status IN ('pending', 'failed') AND next_attempt_at <= now`）。
pub(crate) fn list_due_notifications_tx(
    conn: &Connection,
    now: DateTime<Utc>,
    limit: usize,
) -> Result<Vec<NotificationOutboxEntry>, StoreError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let now_str = encode_timestamp(now);
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

    let mut stmt = conn
        .prepare(
            "SELECT
                outbox_id, delivery_id, ticket_id, run_id, severity, channel,
                payload_json, status, attempt_count, next_attempt_at,
                last_error, created_at, updated_at
             FROM notification_outbox
             WHERE status IN ('pending', 'failed') AND next_attempt_at <= ?1
             ORDER BY next_attempt_at ASC, outbox_id ASC
             LIMIT ?2",
        )
        .map_err(SqliteStoreError::from)?;

    let raw_rows: Vec<RawOutboxRow> = stmt
        .query_map(params![now_str, limit_i64], parse_outbox_row)
        .map_err(SqliteStoreError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(SqliteStoreError::from)?;

    raw_rows.into_iter().map(decode_outbox_row).collect()
}

/// 按 `outbox_id DESC` 返回单工单的脱敏通知投递历史（条数自动钳制在 `1..=100`）。
pub(crate) fn list_ticket_notifications_tx(
    conn: &Connection,
    ticket_id: &TicketId,
    limit: usize,
) -> Result<Vec<NotificationOutboxEntry>, StoreError> {
    let clamped = limit.clamp(1, MAX_TICKET_NOTIFICATION_LIMIT);
    let limit_i64 = i64::try_from(clamped).unwrap_or(100);

    let mut stmt = conn
        .prepare(
            "SELECT
                outbox_id, delivery_id, ticket_id, run_id, severity, channel,
                payload_json, status, attempt_count, next_attempt_at,
                last_error, created_at, updated_at
             FROM notification_outbox
             WHERE ticket_id = ?1
             ORDER BY outbox_id DESC
             LIMIT ?2",
        )
        .map_err(SqliteStoreError::from)?;

    let raw_rows: Vec<RawOutboxRow> = stmt
        .query_map(params![ticket_id.as_str(), limit_i64], parse_outbox_row)
        .map_err(SqliteStoreError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(SqliteStoreError::from)?;

    raw_rows.into_iter().map(decode_outbox_row).collect()
}

/// 标记指定发件箱记录为投递成功（`status = 'sent'`、`attempt_count += 1`、`last_error = NULL`）。
pub(crate) fn mark_notification_sent_tx(
    conn: &mut Connection,
    outbox_id: i64,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let now_str = encode_timestamp(now);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(SqliteStoreError::from)?;
    let affected = tx
        .execute(
            "UPDATE notification_outbox
             SET status = 'sent',
                 attempt_count = attempt_count + 1,
                 last_error = NULL,
                 updated_at = ?2
             WHERE outbox_id = ?1",
            params![outbox_id, now_str],
        )
        .map_err(SqliteStoreError::from)?;
    if affected == 0 {
        return Err(StoreError::NotFound(format!(
            "notification_outbox:{outbox_id}"
        )));
    }
    tx.commit().map_err(SqliteStoreError::from)?;
    Ok(())
}

/// 标记指定发件箱记录为临时失败待重试（`status = 'failed'`、`attempt_count += 1`、更新退避时间与脱敏错误）。
pub(crate) fn mark_notification_retry_tx(
    conn: &mut Connection,
    outbox_id: i64,
    next_attempt_at: DateTime<Utc>,
    redacted_error: &str,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let next_str = encode_timestamp(next_attempt_at);
    let now_str = encode_timestamp(now);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(SqliteStoreError::from)?;
    let affected = tx
        .execute(
            "UPDATE notification_outbox
             SET status = 'failed',
                 attempt_count = attempt_count + 1,
                 next_attempt_at = ?2,
                 last_error = ?3,
                 updated_at = ?4
             WHERE outbox_id = ?1",
            params![outbox_id, next_str, redacted_error, now_str],
        )
        .map_err(SqliteStoreError::from)?;
    if affected == 0 {
        return Err(StoreError::NotFound(format!(
            "notification_outbox:{outbox_id}"
        )));
    }
    tx.commit().map_err(SqliteStoreError::from)?;
    Ok(())
}

/// 标记指定发件箱记录进入死信（`status = 'dead_letter'`、`attempt_count += 1`、记录脱敏错误）。
pub(crate) fn mark_notification_dead_letter_tx(
    conn: &mut Connection,
    outbox_id: i64,
    redacted_error: &str,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let now_str = encode_timestamp(now);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(SqliteStoreError::from)?;
    let affected = tx
        .execute(
            "UPDATE notification_outbox
             SET status = 'dead_letter',
                 attempt_count = attempt_count + 1,
                 last_error = ?2,
                 updated_at = ?3
             WHERE outbox_id = ?1",
            params![outbox_id, redacted_error, now_str],
        )
        .map_err(SqliteStoreError::from)?;
    if affected == 0 {
        return Err(StoreError::NotFound(format!(
            "notification_outbox:{outbox_id}"
        )));
    }
    tx.commit().map_err(SqliteStoreError::from)?;
    Ok(())
}
