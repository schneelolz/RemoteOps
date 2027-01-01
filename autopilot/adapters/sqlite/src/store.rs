//! `TicketStore` 的 `SQLite` 单事务读写与并发一致性实现。

use crate::RemoteSessionHistoryEntry;
use crate::codec::{
    RawRemoteSessionColumns, decode_event_seq, decode_human_confirmation, decode_remote_session,
    decode_revision, decode_run_id, decode_ticket_id, decode_timestamp, encode_action_status,
    encode_human_confirmation, encode_optional_json, encode_remote_session_status,
    encode_timestamp, u64_to_i64,
};
use crate::error::SqliteStoreError;
use chrono::{DateTime, Utc};
use remoteops_autopilot_core::{
    ActionRecord, ApprovalId, ApprovalRecord, Checkpoint, CommitStepRequest, CommitStepResult,
    EventSeq, IdempotencyKey, RemoteSessionRecord, RemoteSessionStatus, Revision,
    SessionGeneration, StoreError, TicketEvent, TicketId, TicketListPage, TicketListQuery,
    TicketRecord, TicketStatus, TicketStatusFilter,
};
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};

const RECORD_KIND_ACTION: &str = "action";
const RECORD_KIND_APPROVAL: &str = "approval";

/// 在单事务 `BEGIN IMMEDIATE` 中原子创建工单主记录、初始 `Checkpoint` 与当前远端会话快照。
pub(crate) fn create_ticket_tx(
    conn: &mut Connection,
    ticket: &TicketRecord,
    initial_checkpoint: &Checkpoint,
) -> Result<(), StoreError> {
    if initial_checkpoint.ticket_id != ticket.ticket_id {
        return Err(StoreError::InvalidState(format!(
            "初始 Checkpoint 工单 ID（{}）与工单主记录（{}）不一致",
            initial_checkpoint.ticket_id, ticket.ticket_id
        )));
    }
    if initial_checkpoint.run_id != ticket.active_run_id {
        return Err(StoreError::InvalidState(format!(
            "初始 Checkpoint 执行轮次 ID（{}）与工单活跃轮次（{}）不一致",
            initial_checkpoint.run_id, ticket.active_run_id
        )));
    }

    let status_json = serde_json::to_string(&ticket.status).map_err(SqliteStoreError::from)?;
    let human_confirmation = encode_human_confirmation(ticket.human_confirmation);
    let revision_i64 = u64_to_i64(ticket.revision.value(), "tickets.revision")?;
    let last_event_seq_i64 = u64_to_i64(ticket.last_event_seq.value(), "tickets.last_event_seq")?;
    let created_at = encode_timestamp(ticket.created_at);
    let updated_at = encode_timestamp(ticket.updated_at);

    let cp_revision_i64 = u64_to_i64(initial_checkpoint.revision.value(), "checkpoints.revision")?;
    let cp_seq_i64 = u64_to_i64(
        initial_checkpoint.last_event_seq.value(),
        "checkpoints.last_event_seq",
    )?;
    let cp_json = serde_json::to_string(initial_checkpoint).map_err(SqliteStoreError::from)?;
    let cp_updated_at = encode_timestamp(initial_checkpoint.updated_at);

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(SqliteStoreError::from)?;

    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM tickets WHERE ticket_id = ?1",
            params![ticket.ticket_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(SqliteStoreError::from)?;
    if exists.is_some() {
        return Err(StoreError::InvalidState(format!(
            "工单已存在：{}",
            ticket.ticket_id
        )));
    }

    tx.execute(
        "INSERT INTO tickets (
            ticket_id, active_run_id, status_json, human_confirmation,
            revision, last_event_seq, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            ticket.ticket_id.as_str(),
            ticket.active_run_id.as_str(),
            status_json,
            human_confirmation,
            revision_i64,
            last_event_seq_i64,
            created_at,
            updated_at,
        ],
    )
    .map_err(SqliteStoreError::from)?;

    tx.execute(
        "INSERT INTO checkpoints (
            ticket_id, run_id, schema_version, revision,
            last_event_seq, checkpoint_json, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            initial_checkpoint.ticket_id.as_str(),
            initial_checkpoint.run_id.as_str(),
            i64::from(initial_checkpoint.schema_version),
            cp_revision_i64,
            cp_seq_i64,
            cp_json,
            cp_updated_at,
        ],
    )
    .map_err(SqliteStoreError::from)?;

    insert_remote_session_row(
        &tx,
        &ticket.ticket_id,
        &ticket.remote_session,
        ticket.updated_at,
    )?;

    tx.commit().map_err(SqliteStoreError::from)?;
    Ok(())
}

/// 读取工单主记录及其当前解耦远端会话快照（单条 SQL 原子快照一致）。
pub(crate) fn load_ticket_tx(
    conn: &Connection,
    ticket_id: &TicketId,
) -> Result<Option<TicketRecord>, StoreError> {
    let row_opt = conn
        .query_row(
            "SELECT
                t.ticket_id,
                t.active_run_id,
                t.status_json,
                t.human_confirmation,
                t.revision,
                t.last_event_seq,
                t.created_at,
                t.updated_at,
                rs.id,
                rs.session_id,
                rs.generation,
                rs.target_device_id,
                rs.channel_kind_json,
                rs.status,
                rs.connected_at,
                rs.released_at,
                rs.release_outcome_json
             FROM tickets t
             LEFT JOIN remote_sessions rs
                ON rs.ticket_id = t.ticket_id AND rs.is_current = 1
             WHERE t.ticket_id = ?1",
            params![ticket_id.as_str()],
            |row| {
                let ticket_id_raw: String = row.get(0)?;
                let run_id_raw: String = row.get(1)?;
                let status_json: String = row.get(2)?;
                let human_conf_raw: String = row.get(3)?;
                let revision_raw: i64 = row.get(4)?;
                let last_seq_raw: i64 = row.get(5)?;
                let created_at_raw: String = row.get(6)?;
                let updated_at_raw: String = row.get(7)?;
                let rs_row_id: Option<i64> = row.get(8)?;
                let remote_raw = if rs_row_id.is_some() {
                    Some(RawRemoteSessionColumns {
                        session_id: row.get(9)?,
                        generation: row.get(10)?,
                        target_device_id: row.get(11)?,
                        channel_kind_json: row.get(12)?,
                        status: row.get(13)?,
                        connected_at: row.get(14)?,
                        released_at: row.get(15)?,
                        release_outcome_json: row.get(16)?,
                    })
                } else {
                    None
                };

                Ok((
                    ticket_id_raw,
                    run_id_raw,
                    status_json,
                    human_conf_raw,
                    revision_raw,
                    last_seq_raw,
                    created_at_raw,
                    updated_at_raw,
                    remote_raw,
                ))
            },
        )
        .optional()
        .map_err(SqliteStoreError::from)?;

    let Some((
        ticket_id_raw,
        run_id_raw,
        status_json,
        human_conf_raw,
        revision_raw,
        last_seq_raw,
        created_at_raw,
        updated_at_raw,
        remote_raw,
    )) = row_opt
    else {
        return Ok(None);
    };

    let status: TicketStatus =
        serde_json::from_str(&status_json).map_err(SqliteStoreError::from)?;
    let remote_session = match remote_raw {
        Some(raw) => decode_remote_session(raw)?,
        None => RemoteSessionRecord::disconnected(),
    };

    Ok(Some(TicketRecord {
        ticket_id: decode_ticket_id(&ticket_id_raw)?,
        active_run_id: decode_run_id(&run_id_raw)?,
        status,
        human_confirmation: decode_human_confirmation(&human_conf_raw)?,
        revision: decode_revision(revision_raw, "tickets.revision")?,
        last_event_seq: decode_event_seq(last_seq_raw, "tickets.last_event_seq")?,
        remote_session,
        created_at: decode_timestamp(&created_at_raw, "tickets.created_at")?,
        updated_at: decode_timestamp(&updated_at_raw, "tickets.updated_at")?,
    }))
}

type RawTicketSummaryRow = (
    String,
    String,
    String,
    String,
    i64,
    i64,
    String,
    String,
    Option<RawRemoteSessionColumns>,
);

fn parse_ticket_summary_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawTicketSummaryRow> {
    let rs_row_id: Option<i64> = row.get(8)?;
    let remote_raw = if rs_row_id.is_some() {
        Some(RawRemoteSessionColumns {
            session_id: row.get(9)?,
            generation: row.get(10)?,
            target_device_id: row.get(11)?,
            channel_kind_json: row.get(12)?,
            status: row.get(13)?,
            connected_at: row.get(14)?,
            released_at: row.get(15)?,
            release_outcome_json: row.get(16)?,
        })
    } else {
        None
    };

    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        remote_raw,
    ))
}

fn decode_ticket_summary_row(
    raw: RawTicketSummaryRow,
) -> Result<(TicketRecord, String), StoreError> {
    let (
        ticket_id_raw,
        run_id_raw,
        status_json,
        human_conf_raw,
        revision_raw,
        last_seq_raw,
        created_at_raw,
        updated_at_raw,
        remote_raw,
    ) = raw;

    let status: TicketStatus =
        serde_json::from_str(&status_json).map_err(SqliteStoreError::from)?;
    let remote_session = match remote_raw {
        Some(cols) => decode_remote_session(cols)?,
        None => RemoteSessionRecord::disconnected(),
    };
    let ticket = TicketRecord {
        ticket_id: decode_ticket_id(&ticket_id_raw)?,
        active_run_id: decode_run_id(&run_id_raw)?,
        status,
        human_confirmation: decode_human_confirmation(&human_conf_raw)?,
        revision: decode_revision(revision_raw, "tickets.revision")?,
        last_event_seq: decode_event_seq(last_seq_raw, "tickets.last_event_seq")?,
        remote_session,
        created_at: decode_timestamp(&created_at_raw, "tickets.created_at")?,
        updated_at: decode_timestamp(&updated_at_raw, "tickets.updated_at")?,
    };
    Ok((ticket, updated_at_raw))
}

fn encode_ticket_cursor(updated_at_raw: &str, ticket_id: &TicketId) -> String {
    format!("{updated_at_raw}|{}", ticket_id.as_str())
}

fn decode_ticket_cursor(raw: &str) -> Result<(String, String), StoreError> {
    let Some((ts_part, id_part)) = raw.split_once('|') else {
        return Err(StoreError::InvalidState(
            "无效的工单分页游标格式（缺少时间戳与工单 ID 分隔符）".to_owned(),
        ));
    };
    let parsed_ts = decode_timestamp(ts_part, "cursor.updated_at")
        .map_err(|err| StoreError::InvalidState(format!("无效的工单分页游标时间戳：{err}")))?;
    let parsed_id = TicketId::new(id_part)
        .map_err(|err| StoreError::InvalidState(format!("无效的工单分页游标工单 ID：{err}")))?;
    Ok((encode_timestamp(parsed_ts), parsed_id.as_str().to_owned()))
}

/// 按 `(updated_at DESC, ticket_id DESC)` 稳定游标分页列出工单主记录（绝不加载事件流、快照或附件）。
pub(crate) fn list_tickets_tx(
    conn: &Connection,
    query: &TicketListQuery,
) -> Result<TicketListPage, StoreError> {
    let limit = query.normalized_limit();
    let mut scan_cursor = match query.cursor.as_deref() {
        Some(raw) => Some(decode_ticket_cursor(raw)?),
        None => None,
    };
    let require_active_remote =
        matches!(query.status_filter, TicketStatusFilter::ActiveRemoteSession);
    let batch_size = if matches!(
        query.status_filter,
        TicketStatusFilter::All | TicketStatusFilter::ActiveRemoteSession
    ) {
        limit + 1
    } else {
        (limit + 1).max(64)
    };
    let batch_limit_i64 = i64::try_from(batch_size).unwrap_or(i64::MAX);

    let mut matched: Vec<(TicketRecord, String)> = Vec::with_capacity(limit + 1);

    loop {
        let batch = fetch_ticket_catalog_batch(
            conn,
            scan_cursor.as_ref(),
            require_active_remote,
            batch_limit_i64,
        )?;
        let fetched_len = batch.len();
        if fetched_len == 0 {
            break;
        }

        for (ticket, updated_at_raw) in batch {
            scan_cursor = Some((updated_at_raw.clone(), ticket.ticket_id.as_str().to_owned()));
            if query.status_filter.matches(&ticket) {
                matched.push((ticket, updated_at_raw));
                if matched.len() > limit {
                    break;
                }
            }
        }

        if matched.len() > limit || fetched_len < batch_size {
            break;
        }
    }

    let has_more = matched.len() > limit;
    if has_more {
        matched.truncate(limit);
    }
    let next_cursor = if has_more {
        matched
            .last()
            .map(|(ticket, updated_raw)| encode_ticket_cursor(updated_raw, &ticket.ticket_id))
    } else {
        None
    };

    Ok(TicketListPage {
        items: matched.into_iter().map(|(ticket, _)| ticket).collect(),
        has_more,
        next_cursor,
    })
}

fn fetch_ticket_catalog_batch(
    conn: &Connection,
    cursor: Option<&(String, String)>,
    require_active_remote: bool,
    limit_i64: i64,
) -> Result<Vec<(TicketRecord, String)>, StoreError> {
    let sql = match (cursor.is_some(), require_active_remote) {
        (false, false) => {
            "SELECT
                t.ticket_id, t.active_run_id, t.status_json, t.human_confirmation,
                t.revision, t.last_event_seq, t.created_at, t.updated_at,
                rs.id, rs.session_id, rs.generation, rs.target_device_id,
                rs.channel_kind_json, rs.status, rs.connected_at, rs.released_at,
                rs.release_outcome_json
             FROM tickets t
             LEFT JOIN remote_sessions rs
                ON rs.ticket_id = t.ticket_id AND rs.is_current = 1
             ORDER BY t.updated_at DESC, t.ticket_id DESC
             LIMIT ?1"
        }
        (false, true) => {
            "SELECT
                t.ticket_id, t.active_run_id, t.status_json, t.human_confirmation,
                t.revision, t.last_event_seq, t.created_at, t.updated_at,
                rs.id, rs.session_id, rs.generation, rs.target_device_id,
                rs.channel_kind_json, rs.status, rs.connected_at, rs.released_at,
                rs.release_outcome_json
             FROM tickets t
             INNER JOIN remote_sessions rs
                ON rs.ticket_id = t.ticket_id AND rs.is_current = 1 AND rs.status = 'active'
             ORDER BY t.updated_at DESC, t.ticket_id DESC
             LIMIT ?1"
        }
        (true, false) => {
            "SELECT
                t.ticket_id, t.active_run_id, t.status_json, t.human_confirmation,
                t.revision, t.last_event_seq, t.created_at, t.updated_at,
                rs.id, rs.session_id, rs.generation, rs.target_device_id,
                rs.channel_kind_json, rs.status, rs.connected_at, rs.released_at,
                rs.release_outcome_json
             FROM tickets t
             LEFT JOIN remote_sessions rs
                ON rs.ticket_id = t.ticket_id AND rs.is_current = 1
             WHERE (t.updated_at < ?1 OR (t.updated_at = ?1 AND t.ticket_id < ?2))
             ORDER BY t.updated_at DESC, t.ticket_id DESC
             LIMIT ?3"
        }
        (true, true) => {
            "SELECT
                t.ticket_id, t.active_run_id, t.status_json, t.human_confirmation,
                t.revision, t.last_event_seq, t.created_at, t.updated_at,
                rs.id, rs.session_id, rs.generation, rs.target_device_id,
                rs.channel_kind_json, rs.status, rs.connected_at, rs.released_at,
                rs.release_outcome_json
             FROM tickets t
             INNER JOIN remote_sessions rs
                ON rs.ticket_id = t.ticket_id AND rs.is_current = 1 AND rs.status = 'active'
             WHERE (t.updated_at < ?1 OR (t.updated_at = ?1 AND t.ticket_id < ?2))
             ORDER BY t.updated_at DESC, t.ticket_id DESC
             LIMIT ?3"
        }
    };

    let mut stmt = conn.prepare(sql).map_err(SqliteStoreError::from)?;
    let raw_rows: Vec<RawTicketSummaryRow> = if let Some((cursor_ts, cursor_id)) = cursor {
        stmt.query_map(
            params![cursor_ts, cursor_id, limit_i64],
            parse_ticket_summary_row,
        )
        .map_err(SqliteStoreError::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(SqliteStoreError::from)?
    } else {
        stmt.query_map(params![limit_i64], parse_ticket_summary_row)
            .map_err(SqliteStoreError::from)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(SqliteStoreError::from)?
    };

    raw_rows
        .into_iter()
        .map(decode_ticket_summary_row)
        .collect()
}

/// 读取工单最新 `Checkpoint`。
pub(crate) fn load_checkpoint_tx(
    conn: &Connection,
    ticket_id: &TicketId,
) -> Result<Option<Checkpoint>, StoreError> {
    let raw_opt: Option<String> = conn
        .query_row(
            "SELECT checkpoint_json FROM checkpoints WHERE ticket_id = ?1",
            params![ticket_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(SqliteStoreError::from)?;

    raw_opt
        .map(|json| serde_json::from_str(&json).map_err(SqliteStoreError::from))
        .transpose()
        .map_err(Into::into)
}

/// 按 `seq ASC` 增量分页读取工单事件列表。
pub(crate) fn list_events_tx(
    conn: &Connection,
    ticket_id: &TicketId,
    after_seq: Option<EventSeq>,
    limit: usize,
) -> Result<Vec<TicketEvent>, StoreError> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let after_i64 = match after_seq {
        Some(seq) => u64_to_i64(seq.value(), "ticket_events.after_seq")?,
        None => 0_i64,
    };
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);

    let mut stmt = conn
        .prepare(
            "SELECT ticket_id, run_id, seq, event_type, payload_json, created_at
             FROM ticket_events
             WHERE ticket_id = ?1 AND seq > ?2
             ORDER BY seq ASC
             LIMIT ?3",
        )
        .map_err(SqliteStoreError::from)?;

    let raw_rows = stmt
        .query_map(params![ticket_id.as_str(), after_i64, limit_i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        })
        .map_err(SqliteStoreError::from)?;

    let mut events = Vec::new();
    for item in raw_rows {
        let (tid_raw, run_raw, seq_raw, event_type, payload_json, created_raw) =
            item.map_err(SqliteStoreError::from)?;
        let payload: serde_json::Value =
            serde_json::from_str(&payload_json).map_err(SqliteStoreError::from)?;
        events.push(TicketEvent {
            ticket_id: decode_ticket_id(&tid_raw)?,
            run_id: decode_run_id(&run_raw)?,
            seq: decode_event_seq(seq_raw, "ticket_events.seq")?,
            event_type,
            payload,
            created_at: decode_timestamp(&created_raw, "ticket_events.created_at")?,
        });
    }
    Ok(events)
}

/// 按创建时间与插入序稳定读取工单关联的全部动作记录。
pub(crate) fn list_actions_tx(
    conn: &Connection,
    ticket_id: &TicketId,
) -> Result<Vec<ActionRecord>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT payload_json
             FROM actions_and_approvals
             WHERE ticket_id = ?1 AND record_kind = ?2
             ORDER BY created_at ASC, seq_id ASC",
        )
        .map_err(SqliteStoreError::from)?;

    let raw_rows = stmt
        .query_map(params![ticket_id.as_str(), RECORD_KIND_ACTION], |row| {
            row.get::<_, String>(0)
        })
        .map_err(SqliteStoreError::from)?;

    let mut actions = Vec::new();
    for item in raw_rows {
        let payload_json = item.map_err(SqliteStoreError::from)?;
        let action: ActionRecord =
            serde_json::from_str(&payload_json).map_err(SqliteStoreError::from)?;
        actions.push(action);
    }
    Ok(actions)
}

/// 通过 `(record_kind, record_id)` 唯一索引 O(1) 读取审批记录。
pub(crate) fn load_approval_tx(
    conn: &Connection,
    approval_id: &ApprovalId,
) -> Result<Option<ApprovalRecord>, StoreError> {
    let raw_opt: Option<String> = conn
        .query_row(
            "SELECT payload_json
             FROM actions_and_approvals
             WHERE record_kind = ?1 AND record_id = ?2",
            params![RECORD_KIND_APPROVAL, approval_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(SqliteStoreError::from)?;

    raw_opt
        .map(|json| serde_json::from_str(&json).map_err(SqliteStoreError::from))
        .transpose()
        .map_err(Into::into)
}

/// 读取工单当前 `is_current = 1` 的远端会话记录，确保与 `load_ticket()?.remote_session` 一致。
pub(crate) fn load_remote_session_tx(
    conn: &Connection,
    ticket_id: &TicketId,
) -> Result<Option<RemoteSessionRecord>, StoreError> {
    let row_opt = conn
        .query_row(
            "SELECT
                rs.id,
                rs.session_id,
                rs.generation,
                rs.target_device_id,
                rs.channel_kind_json,
                rs.status,
                rs.connected_at,
                rs.released_at,
                rs.release_outcome_json
             FROM tickets t
             LEFT JOIN remote_sessions rs
                ON rs.ticket_id = t.ticket_id AND rs.is_current = 1
             WHERE t.ticket_id = ?1",
            params![ticket_id.as_str()],
            |row| {
                let rs_id: Option<i64> = row.get(0)?;
                if rs_id.is_some() {
                    Ok(Some(RawRemoteSessionColumns {
                        session_id: row.get(1)?,
                        generation: row.get(2)?,
                        target_device_id: row.get(3)?,
                        channel_kind_json: row.get(4)?,
                        status: row.get(5)?,
                        connected_at: row.get(6)?,
                        released_at: row.get(7)?,
                        release_outcome_json: row.get(8)?,
                    }))
                } else {
                    Ok(None)
                }
            },
        )
        .optional()
        .map_err(SqliteStoreError::from)?;

    match row_opt {
        None => Ok(None),
        Some(None) => Ok(Some(RemoteSessionRecord::disconnected())),
        Some(Some(raw)) => decode_remote_session(raw).map(Some).map_err(Into::into),
    }
}

/// 按时间先后只读列出单工单历次远端会话记录（包含已归档的换码轨迹与当前行）。
pub(crate) fn list_remote_session_history_tx(
    conn: &Connection,
    ticket_id: &TicketId,
) -> Result<Vec<RemoteSessionHistoryEntry>, StoreError> {
    let mut stmt = conn
        .prepare(
            "SELECT
                id,
                session_id,
                generation,
                target_device_id,
                channel_kind_json,
                status,
                connected_at,
                released_at,
                release_outcome_json,
                is_current,
                updated_at
             FROM remote_sessions
             WHERE ticket_id = ?1
             ORDER BY id ASC",
        )
        .map_err(SqliteStoreError::from)?;

    let rows = stmt
        .query_map(params![ticket_id.as_str()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                RawRemoteSessionColumns {
                    session_id: row.get(1)?,
                    generation: row.get(2)?,
                    target_device_id: row.get(3)?,
                    channel_kind_json: row.get(4)?,
                    status: row.get(5)?,
                    connected_at: row.get(6)?,
                    released_at: row.get(7)?,
                    release_outcome_json: row.get(8)?,
                },
                row.get::<_, i64>(9)?,
                row.get::<_, String>(10)?,
            ))
        })
        .map_err(SqliteStoreError::from)?;

    let mut entries = Vec::new();
    for item in rows {
        let (id, raw_cols, is_current_raw, updated_at_raw) =
            item.map_err(SqliteStoreError::from)?;
        entries.push(RemoteSessionHistoryEntry {
            id,
            session: decode_remote_session(raw_cols)?,
            is_current: is_current_raw != 0,
            updated_at: decode_timestamp(&updated_at_raw, "remote_sessions.updated_at")?,
        });
    }
    Ok(entries)
}

/// 按 `(ticket_id, idempotency_key)` 精确恢复已落盘提交结果。
pub(crate) fn lookup_commit_tx(
    conn: &Connection,
    ticket_id: &TicketId,
    idempotency_key: &IdempotencyKey,
) -> Result<Option<CommitStepResult>, StoreError> {
    let raw_opt = conn
        .query_row(
            "SELECT new_revision, last_event_seq
             FROM step_commits
             WHERE ticket_id = ?1 AND idempotency_key = ?2",
            params![ticket_id.as_str(), idempotency_key.as_str()],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .map_err(SqliteStoreError::from)?;

    match raw_opt {
        None => Ok(None),
        Some((rev_raw, seq_raw)) => Ok(Some(CommitStepResult {
            new_revision: decode_revision(rev_raw, "step_commits.new_revision")?,
            last_event_seq: decode_event_seq(seq_raw, "step_commits.last_event_seq")?,
        })),
    }
}

/// 在单事务 `BEGIN IMMEDIATE` 中严格校验不变量并原子提交单步状态变更。
pub(crate) fn commit_step_tx(
    conn: &mut Connection,
    request: CommitStepRequest,
) -> Result<CommitStepResult, StoreError> {
    if request.checkpoint.ticket_id != request.ticket_id {
        return Err(StoreError::InvalidState(format!(
            "提交 Checkpoint 工单 ID（{}）与请求目标工单（{}）不一致",
            request.checkpoint.ticket_id, request.ticket_id
        )));
    }

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(SqliteStoreError::from)?;

    // 1. 检查目标工单是否存在。
    let ticket_row = tx
        .query_row(
            "SELECT revision, last_event_seq, status_json, human_confirmation
             FROM tickets
             WHERE ticket_id = ?1",
            params![request.ticket_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()
        .map_err(SqliteStoreError::from)?;

    let Some((curr_rev_raw, curr_seq_raw, curr_status_json, curr_human_conf)) = ticket_row else {
        return Err(StoreError::NotFound(request.ticket_id.to_string()));
    };

    // 2. 先检查 step_commits 是否已存在 (ticket_id, idempotency_key)。
    let duplicate: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM step_commits WHERE ticket_id = ?1 AND idempotency_key = ?2",
            params![request.ticket_id.as_str(), request.idempotency_key.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(SqliteStoreError::from)?;
    if duplicate.is_some() {
        return Err(StoreError::DuplicateIdempotencyKey {
            key: request.idempotency_key,
        });
    }

    // 3. 再检查 expected_version == current_revision。
    let current_revision = decode_revision(curr_rev_raw, "tickets.revision")?;
    if request.expected_version != current_revision {
        return Err(StoreError::VersionConflict {
            expected: request.expected_version,
            actual: current_revision,
        });
    }

    let new_revision = current_revision
        .next()
        .map_err(|_| StoreError::InvalidState("工单 revision 递增溢出".to_owned()))?;
    let current_last_seq = decode_event_seq(curr_seq_raw, "tickets.last_event_seq")?;

    // 4. 校验并写入事件（严格单调递增且接续当前 last_event_seq）。
    let last_event_seq =
        append_events_tx(&tx, &request.ticket_id, current_last_seq, &request.events)?;

    // 5. Upsert 动作与审批记录。
    for action in &request.actions {
        upsert_action_tx(&tx, &request.ticket_id, action)?;
    }
    for approval in &request.approvals {
        upsert_approval_tx(&tx, &request.ticket_id, approval)?;
    }

    // 6. 更新或归档新增远端会话记录（保留单工单历次换码轨迹）。
    let updated_at = request.checkpoint.updated_at;
    if let Some(next_session) = &request.updated_remote_session {
        upsert_remote_session_tx(&tx, &request.ticket_id, next_session, updated_at)?;
    }

    // 7. 规范化并写入最新 Checkpoint。
    let mut checkpoint = request.checkpoint;
    checkpoint.revision = new_revision;
    checkpoint.last_event_seq = last_event_seq;
    upsert_checkpoint_tx(&tx, &checkpoint)?;

    // 8. 更新工单主记录。
    let next_status_json = match request.updated_status {
        Some(status) => serde_json::to_string(&status).map_err(SqliteStoreError::from)?,
        None => curr_status_json,
    };
    let next_human_conf = match request.updated_human_confirmation {
        Some(confirmation) => encode_human_confirmation(confirmation).to_owned(),
        None => curr_human_conf,
    };
    update_ticket_head_tx(
        &tx,
        &request.ticket_id,
        &next_status_json,
        &next_human_conf,
        new_revision,
        last_event_seq,
        updated_at,
    )?;

    // 9. 写入 step_commits 幂等索引表。
    insert_step_commit_tx(
        &tx,
        &request.ticket_id,
        &request.idempotency_key,
        new_revision,
        last_event_seq,
        updated_at,
    )?;

    tx.commit().map_err(SqliteStoreError::from)?;
    Ok(CommitStepResult {
        new_revision,
        last_event_seq,
    })
}

fn append_events_tx(
    tx: &Transaction<'_>,
    ticket_id: &TicketId,
    mut last_seq: EventSeq,
    events: &[TicketEvent],
) -> Result<EventSeq, StoreError> {
    if events.is_empty() {
        return Ok(last_seq);
    }

    let mut stmt = tx
        .prepare(
            "INSERT INTO ticket_events (
                ticket_id, seq, run_id, event_type, payload_json, created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .map_err(SqliteStoreError::from)?;

    for event in events {
        if &event.ticket_id != ticket_id {
            return Err(StoreError::InvalidState(format!(
                "事件所属工单 ID（{}）与提交目标工单（{ticket_id}）不一致",
                event.ticket_id
            )));
        }
        let expected_seq = last_seq
            .next()
            .map_err(|_| StoreError::InvalidState("事件序号递增溢出".to_owned()))?;
        if event.seq != expected_seq {
            return Err(StoreError::InvalidState(format!(
                "事件序号必须严格单调递增且接续当前序号：期望 {expected_seq}，实际 {}",
                event.seq
            )));
        }
        let seq_i64 = u64_to_i64(event.seq.value(), "ticket_events.seq")?;
        let payload_json = serde_json::to_string(&event.payload).map_err(SqliteStoreError::from)?;
        let created_at = encode_timestamp(event.created_at);

        stmt.execute(params![
            event.ticket_id.as_str(),
            seq_i64,
            event.run_id.as_str(),
            event.event_type,
            payload_json,
            created_at,
        ])
        .map_err(SqliteStoreError::from)?;

        last_seq = event.seq;
    }
    Ok(last_seq)
}

fn upsert_action_tx(
    tx: &Transaction<'_>,
    ticket_id: &TicketId,
    action: &ActionRecord,
) -> Result<(), StoreError> {
    ensure_record_belongs_to_ticket(tx, RECORD_KIND_ACTION, action.action_id.as_str(), ticket_id)?;
    let payload_json = serde_json::to_string(action).map_err(SqliteStoreError::from)?;
    let status = encode_action_status(action.status);
    let created_at = encode_timestamp(action.created_at);
    let updated_at = encode_timestamp(action.updated_at);

    tx.execute(
        "INSERT INTO actions_and_approvals (
            record_kind, record_id, ticket_id, idempotency_key,
            status, payload_json, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
        ON CONFLICT(record_kind, record_id) DO UPDATE SET
            idempotency_key = excluded.idempotency_key,
            status = excluded.status,
            payload_json = excluded.payload_json,
            updated_at = excluded.updated_at",
        params![
            RECORD_KIND_ACTION,
            action.action_id.as_str(),
            ticket_id.as_str(),
            action.idempotency_key.as_str(),
            status,
            payload_json,
            created_at,
            updated_at,
        ],
    )
    .map_err(SqliteStoreError::from)?;
    Ok(())
}

fn upsert_approval_tx(
    tx: &Transaction<'_>,
    ticket_id: &TicketId,
    approval: &ApprovalRecord,
) -> Result<(), StoreError> {
    ensure_record_belongs_to_ticket(
        tx,
        RECORD_KIND_APPROVAL,
        approval.approval_id.as_str(),
        ticket_id,
    )?;
    let payload_json = serde_json::to_string(approval).map_err(SqliteStoreError::from)?;
    let status = if approval.consumed_at.is_some() {
        "consumed"
    } else {
        "issued"
    };
    let created_at = encode_timestamp(approval.issued_at);
    let updated_at = encode_timestamp(approval.consumed_at.unwrap_or(approval.issued_at));

    tx.execute(
        "INSERT INTO actions_and_approvals (
            record_kind, record_id, ticket_id, idempotency_key,
            status, payload_json, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
        ON CONFLICT(record_kind, record_id) DO UPDATE SET
            idempotency_key = excluded.idempotency_key,
            status = excluded.status,
            payload_json = excluded.payload_json,
            updated_at = excluded.updated_at",
        params![
            RECORD_KIND_APPROVAL,
            approval.approval_id.as_str(),
            ticket_id.as_str(),
            approval.idempotency_key.as_str(),
            status,
            payload_json,
            created_at,
            updated_at,
        ],
    )
    .map_err(SqliteStoreError::from)?;
    Ok(())
}

fn ensure_record_belongs_to_ticket(
    tx: &Transaction<'_>,
    record_kind: &str,
    record_id: &str,
    ticket_id: &TicketId,
) -> Result<(), StoreError> {
    let existing_ticket: Option<String> = tx
        .query_row(
            "SELECT ticket_id
             FROM actions_and_approvals
             WHERE record_kind = ?1 AND record_id = ?2",
            params![record_kind, record_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(SqliteStoreError::from)?;

    if let Some(owner) = existing_ticket
        && owner != ticket_id.as_str()
    {
        return Err(StoreError::InvalidState(format!(
            "{record_kind} 记录 {record_id} 已归属工单 {owner}，禁止跨工单覆写为 {ticket_id}"
        )));
    }
    Ok(())
}

fn upsert_remote_session_tx(
    tx: &Transaction<'_>,
    ticket_id: &TicketId,
    next: &RemoteSessionRecord,
    updated_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let current_row = tx
        .query_row(
            "SELECT
                id,
                session_id,
                generation,
                target_device_id,
                channel_kind_json,
                status,
                connected_at,
                released_at,
                release_outcome_json
             FROM remote_sessions
             WHERE ticket_id = ?1 AND is_current = 1",
            params![ticket_id.as_str()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    RawRemoteSessionColumns {
                        session_id: row.get(1)?,
                        generation: row.get(2)?,
                        target_device_id: row.get(3)?,
                        channel_kind_json: row.get(4)?,
                        status: row.get(5)?,
                        connected_at: row.get(6)?,
                        released_at: row.get(7)?,
                        release_outcome_json: row.get(8)?,
                    },
                ))
            },
        )
        .optional()
        .map_err(SqliteStoreError::from)?;

    let Some((current_row_id, current_cols)) = current_row else {
        insert_remote_session_row(tx, ticket_id, next, updated_at)?;
        return Ok(());
    };

    let current = decode_remote_session(current_cols)?;
    if should_archive_and_insert(&current, next) {
        tx.execute(
            "UPDATE remote_sessions SET is_current = 0 WHERE id = ?1",
            params![current_row_id],
        )
        .map_err(SqliteStoreError::from)?;
        insert_remote_session_row(tx, ticket_id, next, updated_at)?;
    } else {
        update_remote_session_row(tx, current_row_id, next, updated_at)?;
    }
    Ok(())
}

/// 判断是否应将当前远端会话归档（`is_current = 0`）并插入新会话行，以保留换码历史轨迹。
fn should_archive_and_insert(current: &RemoteSessionRecord, next: &RemoteSessionRecord) -> bool {
    let current_is_unconnected_placeholder = current.session_id.is_none()
        && current.generation == SessionGeneration::ZERO
        && current.connected_at.is_none()
        && current.released_at.is_none()
        && current.target_device_id.is_none()
        && matches!(
            current.status,
            RemoteSessionStatus::None | RemoteSessionStatus::Pairing
        );

    if current_is_unconnected_placeholder {
        return false;
    }

    if next.generation != current.generation {
        return true;
    }

    next.session_id.is_some() && next.session_id != current.session_id
}

fn insert_remote_session_row(
    tx: &Transaction<'_>,
    ticket_id: &TicketId,
    session: &RemoteSessionRecord,
    updated_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let generation_i64 = u64_to_i64(session.generation.value(), "remote_sessions.generation")?;
    let channel_kind_json = encode_optional_json(session.channel_kind.as_ref())?;
    let status = encode_remote_session_status(session.status);
    let connected_at = session.connected_at.map(encode_timestamp);
    let released_at = session.released_at.map(encode_timestamp);
    let release_outcome_json = encode_optional_json(session.release_outcome.as_ref())?;
    let updated_at_str = encode_timestamp(updated_at);

    tx.execute(
        "INSERT INTO remote_sessions (
            ticket_id, session_id, generation, target_device_id,
            channel_kind_json, status, connected_at, released_at,
            release_outcome_json, is_current, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10)",
        params![
            ticket_id.as_str(),
            session.session_id.as_ref().map(AsRef::as_ref),
            generation_i64,
            session.target_device_id.as_ref().map(AsRef::as_ref),
            channel_kind_json,
            status,
            connected_at,
            released_at,
            release_outcome_json,
            updated_at_str,
        ],
    )
    .map_err(SqliteStoreError::from)?;
    Ok(())
}

fn update_remote_session_row(
    tx: &Transaction<'_>,
    row_id: i64,
    session: &RemoteSessionRecord,
    updated_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let generation_i64 = u64_to_i64(session.generation.value(), "remote_sessions.generation")?;
    let channel_kind_json = encode_optional_json(session.channel_kind.as_ref())?;
    let status = encode_remote_session_status(session.status);
    let connected_at = session.connected_at.map(encode_timestamp);
    let released_at = session.released_at.map(encode_timestamp);
    let release_outcome_json = encode_optional_json(session.release_outcome.as_ref())?;
    let updated_at_str = encode_timestamp(updated_at);

    tx.execute(
        "UPDATE remote_sessions
         SET session_id = ?2,
             generation = ?3,
             target_device_id = ?4,
             channel_kind_json = ?5,
             status = ?6,
             connected_at = ?7,
             released_at = ?8,
             release_outcome_json = ?9,
             updated_at = ?10
         WHERE id = ?1",
        params![
            row_id,
            session.session_id.as_ref().map(AsRef::as_ref),
            generation_i64,
            session.target_device_id.as_ref().map(AsRef::as_ref),
            channel_kind_json,
            status,
            connected_at,
            released_at,
            release_outcome_json,
            updated_at_str,
        ],
    )
    .map_err(SqliteStoreError::from)?;
    Ok(())
}

fn upsert_checkpoint_tx(tx: &Transaction<'_>, checkpoint: &Checkpoint) -> Result<(), StoreError> {
    let revision_i64 = u64_to_i64(checkpoint.revision.value(), "checkpoints.revision")?;
    let last_seq_i64 = u64_to_i64(
        checkpoint.last_event_seq.value(),
        "checkpoints.last_event_seq",
    )?;
    let checkpoint_json = serde_json::to_string(checkpoint).map_err(SqliteStoreError::from)?;
    let updated_at = encode_timestamp(checkpoint.updated_at);

    tx.execute(
        "INSERT INTO checkpoints (
            ticket_id, run_id, schema_version, revision,
            last_event_seq, checkpoint_json, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        ON CONFLICT(ticket_id) DO UPDATE SET
            run_id = excluded.run_id,
            schema_version = excluded.schema_version,
            revision = excluded.revision,
            last_event_seq = excluded.last_event_seq,
            checkpoint_json = excluded.checkpoint_json,
            updated_at = excluded.updated_at",
        params![
            checkpoint.ticket_id.as_str(),
            checkpoint.run_id.as_str(),
            i64::from(checkpoint.schema_version),
            revision_i64,
            last_seq_i64,
            checkpoint_json,
            updated_at,
        ],
    )
    .map_err(SqliteStoreError::from)?;
    Ok(())
}

fn update_ticket_head_tx(
    tx: &Transaction<'_>,
    ticket_id: &TicketId,
    status_json: &str,
    human_confirmation: &str,
    new_revision: Revision,
    last_event_seq: EventSeq,
    updated_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let rev_i64 = u64_to_i64(new_revision.value(), "tickets.revision")?;
    let seq_i64 = u64_to_i64(last_event_seq.value(), "tickets.last_event_seq")?;
    let updated_at_str = encode_timestamp(updated_at);

    tx.execute(
        "UPDATE tickets
         SET status_json = ?2,
             human_confirmation = ?3,
             revision = ?4,
             last_event_seq = ?5,
             updated_at = ?6
         WHERE ticket_id = ?1",
        params![
            ticket_id.as_str(),
            status_json,
            human_confirmation,
            rev_i64,
            seq_i64,
            updated_at_str,
        ],
    )
    .map_err(SqliteStoreError::from)?;
    Ok(())
}

fn insert_step_commit_tx(
    tx: &Transaction<'_>,
    ticket_id: &TicketId,
    idempotency_key: &IdempotencyKey,
    new_revision: Revision,
    last_event_seq: EventSeq,
    committed_at: DateTime<Utc>,
) -> Result<(), StoreError> {
    let rev_i64 = u64_to_i64(new_revision.value(), "step_commits.new_revision")?;
    let seq_i64 = u64_to_i64(last_event_seq.value(), "step_commits.last_event_seq")?;
    let committed_at_str = encode_timestamp(committed_at);

    tx.execute(
        "INSERT INTO step_commits (
            ticket_id, idempotency_key, new_revision, last_event_seq, committed_at
        ) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            ticket_id.as_str(),
            idempotency_key.as_str(),
            rev_i64,
            seq_i64,
            committed_at_str,
        ],
    )
    .map_err(SqliteStoreError::from)?;
    Ok(())
}
