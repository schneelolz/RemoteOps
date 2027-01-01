//! 领域强类型与 `SQLite` 标量/JSON 字段之间的无损编解码辅助函数。

use crate::error::SqliteStoreError;
use chrono::{DateTime, SecondsFormat, Utc};
use remoteops_autopilot_core::{
    ActionStatus, DeviceId, EventSeq, HumanResolutionConfirmation, ReleaseOutcome,
    RemoteChannelKind, RemoteSessionRecord, RemoteSessionStatus, Revision, RunId,
    SessionGeneration, SessionId, TicketId,
};

/// 将 UTC 时间编码为固定 9 位小数秒的 RFC 3339 字符串。
///
/// 固定精度既保证纳秒级无损反序列化，也保证在 `SQLite` 中按文本排序与时间序完全一致。
pub(crate) fn encode_timestamp(ts: DateTime<Utc>) -> String {
    ts.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

/// 将 RFC 3339 时间字符串解码为 UTC [`DateTime`]。
pub(crate) fn decode_timestamp(
    raw: &str,
    field: &'static str,
) -> Result<DateTime<Utc>, SqliteStoreError> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|err| SqliteStoreError::CorruptData(format!("无效时间戳字段 {field}：{err}")))
}

/// 将无符号 64 位整数安全转换为 `SQLite` `INTEGER`（`i64`）。
pub(crate) fn u64_to_i64(value: u64, field: &'static str) -> Result<i64, SqliteStoreError> {
    i64::try_from(value).map_err(|_| SqliteStoreError::IntegerOutOfRange { field, value })
}

/// 将 `SQLite` `INTEGER`（`i64`）安全解码为无符号 64 位整数。
pub(crate) fn i64_to_u64(value: i64, field: &'static str) -> Result<u64, SqliteStoreError> {
    u64::try_from(value)
        .map_err(|_| SqliteStoreError::CorruptData(format!("字段 {field} 出现非法负值：{value}")))
}

pub(crate) fn decode_revision(raw: i64, field: &'static str) -> Result<Revision, SqliteStoreError> {
    i64_to_u64(raw, field).map(Revision::new)
}

pub(crate) fn decode_event_seq(
    raw: i64,
    field: &'static str,
) -> Result<EventSeq, SqliteStoreError> {
    i64_to_u64(raw, field).map(EventSeq::new)
}

pub(crate) fn decode_generation(
    raw: i64,
    field: &'static str,
) -> Result<SessionGeneration, SqliteStoreError> {
    i64_to_u64(raw, field).map(SessionGeneration::new)
}

pub(crate) fn decode_ticket_id(raw: &str) -> Result<TicketId, SqliteStoreError> {
    TicketId::new(raw)
        .map_err(|err| SqliteStoreError::CorruptData(format!("非法 ticket_id：{err}")))
}

pub(crate) fn decode_run_id(raw: &str) -> Result<RunId, SqliteStoreError> {
    RunId::new(raw).map_err(|err| SqliteStoreError::CorruptData(format!("非法 run_id：{err}")))
}

pub(crate) fn decode_opt_session_id(
    raw: Option<String>,
) -> Result<Option<SessionId>, SqliteStoreError> {
    raw.map(|value| {
        SessionId::new(value)
            .map_err(|err| SqliteStoreError::CorruptData(format!("非法 session_id：{err}")))
    })
    .transpose()
}

pub(crate) fn decode_opt_device_id(
    raw: Option<String>,
) -> Result<Option<DeviceId>, SqliteStoreError> {
    raw.map(|value| {
        DeviceId::new(value)
            .map_err(|err| SqliteStoreError::CorruptData(format!("非法 target_device_id：{err}")))
    })
    .transpose()
}

pub(crate) const fn encode_human_confirmation(value: HumanResolutionConfirmation) -> &'static str {
    match value {
        HumanResolutionConfirmation::Pending => "pending",
        HumanResolutionConfirmation::ConfirmedResolved => "confirmed_resolved",
        HumanResolutionConfirmation::MarkedUnresolved => "marked_unresolved",
        HumanResolutionConfirmation::Reopened => "reopened",
    }
}

pub(crate) fn decode_human_confirmation(
    raw: &str,
) -> Result<HumanResolutionConfirmation, SqliteStoreError> {
    match raw {
        "pending" => Ok(HumanResolutionConfirmation::Pending),
        "confirmed_resolved" => Ok(HumanResolutionConfirmation::ConfirmedResolved),
        "marked_unresolved" => Ok(HumanResolutionConfirmation::MarkedUnresolved),
        "reopened" => Ok(HumanResolutionConfirmation::Reopened),
        other => Err(SqliteStoreError::CorruptData(format!(
            "未知 human_confirmation 枚举值：{other}"
        ))),
    }
}

pub(crate) const fn encode_remote_session_status(value: RemoteSessionStatus) -> &'static str {
    match value {
        RemoteSessionStatus::None => "none",
        RemoteSessionStatus::Pairing => "pairing",
        RemoteSessionStatus::Active => "active",
        RemoteSessionStatus::Releasing => "releasing",
        RemoteSessionStatus::Uncertain => "uncertain",
    }
}

pub(crate) fn decode_remote_session_status(
    raw: &str,
) -> Result<RemoteSessionStatus, SqliteStoreError> {
    match raw {
        "none" => Ok(RemoteSessionStatus::None),
        "pairing" => Ok(RemoteSessionStatus::Pairing),
        "active" => Ok(RemoteSessionStatus::Active),
        "releasing" => Ok(RemoteSessionStatus::Releasing),
        "uncertain" => Ok(RemoteSessionStatus::Uncertain),
        other => Err(SqliteStoreError::CorruptData(format!(
            "未知 remote_sessions.status 枚举值：{other}"
        ))),
    }
}

pub(crate) const fn encode_action_status(value: ActionStatus) -> &'static str {
    match value {
        ActionStatus::Planned => "planned",
        ActionStatus::PendingApproval => "pending_approval",
        ActionStatus::Approved => "approved",
        ActionStatus::Rejected => "rejected",
        ActionStatus::Executing => "executing",
        ActionStatus::Succeeded => "succeeded",
        ActionStatus::Failed => "failed",
        ActionStatus::Cancelled => "cancelled",
        ActionStatus::Unknown => "unknown",
    }
}

/// 从 `remote_sessions` 行字段重建 [`RemoteSessionRecord`]。
pub(crate) struct RawRemoteSessionColumns {
    pub session_id: Option<String>,
    pub generation: i64,
    pub target_device_id: Option<String>,
    pub channel_kind_json: Option<String>,
    pub status: String,
    pub connected_at: Option<String>,
    pub released_at: Option<String>,
    pub release_outcome_json: Option<String>,
}

pub(crate) fn decode_remote_session(
    raw: RawRemoteSessionColumns,
) -> Result<RemoteSessionRecord, SqliteStoreError> {
    let status = decode_remote_session_status(&raw.status)?;
    let session_id = decode_opt_session_id(raw.session_id)?;
    let generation = decode_generation(raw.generation, "remote_sessions.generation")?;
    let target_device_id = decode_opt_device_id(raw.target_device_id)?;
    let channel_kind: Option<RemoteChannelKind> = raw
        .channel_kind_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?;
    let connected_at = raw
        .connected_at
        .as_deref()
        .map(|value| decode_timestamp(value, "remote_sessions.connected_at"))
        .transpose()?;
    let released_at = raw
        .released_at
        .as_deref()
        .map(|value| decode_timestamp(value, "remote_sessions.released_at"))
        .transpose()?;
    let release_outcome: Option<ReleaseOutcome> = raw
        .release_outcome_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?;

    Ok(RemoteSessionRecord {
        status,
        session_id,
        generation,
        target_device_id,
        channel_kind,
        connected_at,
        released_at,
        release_outcome,
    })
}

pub(crate) fn encode_optional_json<T: serde::Serialize>(
    value: Option<&T>,
) -> Result<Option<String>, SqliteStoreError> {
    value
        .map(serde_json::to_string)
        .transpose()
        .map_err(Into::into)
}
