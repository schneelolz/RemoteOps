//! `SQLite` 连接参数初始化、核心表、`step_commits` 与通知外发 Schema 迁移定义。
//!
//! 结构红线：所有表结构严禁包含任何远端控制码明文列或外部推送密钥/URL 列。

use crate::error::SqliteStoreError;
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use std::time::Duration;

/// 当前 `SQLite` Schema 版本号（存入 `PRAGMA user_version`）。
pub const SCHEMA_VERSION: u32 = 2;

/// 默认 `SQLite` 写锁等待超时（毫秒），与 `PRAGMA busy_timeout = 5000` 对齐。
pub const DEFAULT_BUSY_TIMEOUT_MS: u64 = 5_000;

/// Autopilot `SQLite` 持久化建齐的 11 张表名称清单。
pub const ALL_TABLE_NAMES: [&str; 11] = [
    "tickets",
    "ticket_events",
    "checkpoints",
    "actions_and_approvals",
    "remote_sessions",
    "step_commits",
    "users",
    "models",
    "context_sources",
    "notification_outbox",
    "ticket_notification_policies",
];

const SCHEMA_V1_DDL: &str = r"
-- 1. 工单主表
CREATE TABLE IF NOT EXISTS tickets (
    ticket_id TEXT PRIMARY KEY NOT NULL,
    active_run_id TEXT NOT NULL,
    status_json TEXT NOT NULL,
    human_confirmation TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 0),
    last_event_seq INTEGER NOT NULL CHECK (last_event_seq >= 0),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_tickets_updated_id
    ON tickets (updated_at DESC, ticket_id DESC);

-- 2. 工单事件流表（复合主键支持 seq > after_seq ORDER BY seq ASC LIMIT ? 高效分页）
CREATE TABLE IF NOT EXISTS ticket_events (
    ticket_id TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK (seq > 0),
    run_id TEXT NOT NULL,
    event_type TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (ticket_id, seq),
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);

-- 3. 工单最新断点快照表（绝不含控制码明文、图像二进制或隐藏思维链）
CREATE TABLE IF NOT EXISTS checkpoints (
    ticket_id TEXT PRIMARY KEY NOT NULL,
    run_id TEXT NOT NULL,
    schema_version INTEGER NOT NULL CHECK (schema_version >= 1),
    revision INTEGER NOT NULL CHECK (revision >= 0),
    last_event_seq INTEGER NOT NULL CHECK (last_event_seq >= 0),
    checkpoint_json TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);

-- 4. 动作与审批统一记录表（支持 list_actions 与 O(1) load_approval）
CREATE TABLE IF NOT EXISTS actions_and_approvals (
    seq_id INTEGER PRIMARY KEY AUTOINCREMENT,
    record_kind TEXT NOT NULL CHECK (record_kind IN ('action', 'approval')),
    record_id TEXT NOT NULL,
    ticket_id TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    status TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE (record_kind, record_id),
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_actions_approvals_ticket_kind
    ON actions_and_approvals (ticket_id, record_kind, created_at, seq_id);

-- 5. 远端会话表（保留单工单历次换码连接历史轨迹，局部唯一索引约束单工单最多 1 条当前会话）
CREATE TABLE IF NOT EXISTS remote_sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ticket_id TEXT NOT NULL,
    session_id TEXT,
    generation INTEGER NOT NULL CHECK (generation >= 0),
    target_device_id TEXT,
    channel_kind_json TEXT,
    status TEXT NOT NULL,
    connected_at TEXT,
    released_at TEXT,
    release_outcome_json TEXT,
    is_current INTEGER NOT NULL CHECK (is_current IN (0, 1)),
    updated_at TEXT NOT NULL,
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_remote_sessions_one_current_per_ticket
    ON remote_sessions (ticket_id)
    WHERE is_current = 1;

CREATE INDEX IF NOT EXISTS idx_remote_sessions_ticket_history
    ON remote_sessions (ticket_id, id ASC);

-- 5b. 单步原子提交幂等索引表（专供 commit_step 去重与 lookup_commit 精确恢复）
CREATE TABLE IF NOT EXISTS step_commits (
    ticket_id TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    new_revision INTEGER NOT NULL CHECK (new_revision >= 0),
    last_event_seq INTEGER NOT NULL CHECK (last_event_seq >= 0),
    committed_at TEXT NOT NULL,
    PRIMARY KEY (ticket_id, idempotency_key),
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);

-- 6. 预留配置表：用户表（M2-A1 仅建 Schema 与必要索引）
CREATE TABLE IF NOT EXISTS users (
    user_id TEXT PRIMARY KEY NOT NULL,
    username TEXT NOT NULL UNIQUE,
    display_name TEXT NOT NULL,
    role TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_users_role_enabled
    ON users (role, enabled);

-- 7. 预留配置表：模型档案表（M2-A1 仅建 Schema 与必要索引）
CREATE TABLE IF NOT EXISTS models (
    profile_id TEXT PRIMARY KEY NOT NULL,
    provider_kind TEXT NOT NULL,
    display_name TEXT NOT NULL,
    model_name TEXT NOT NULL,
    endpoint_url TEXT,
    capabilities_json TEXT NOT NULL,
    config_json TEXT NOT NULL DEFAULT '{}',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_models_provider_enabled
    ON models (provider_kind, enabled);

-- 8. 预留配置表：只读背景知识来源表（M2-A1 仅建 Schema 与必要索引）
CREATE TABLE IF NOT EXISTS context_sources (
    source_id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    scope TEXT NOT NULL CHECK (scope IN ('global', 'project')),
    version TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    policy_rules_json TEXT,
    config_json TEXT NOT NULL DEFAULT '{}',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_context_sources_scope_enabled
    ON context_sources (scope, enabled);

-- 9. 预留外发表：外部通知发件箱表（M2-A1 仅建 Schema 与必要索引）
CREATE TABLE IF NOT EXISTS notification_outbox (
    outbox_id INTEGER PRIMARY KEY AUTOINCREMENT,
    ticket_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    severity TEXT NOT NULL CHECK (severity IN ('info', 'warning', 'action_required', 'critical')),
    channel TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'sent', 'failed', 'dead_letter')),
    attempt_count INTEGER NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    next_attempt_at TEXT NOT NULL,
    last_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_notification_outbox_pending
    ON notification_outbox (status, next_attempt_at);

CREATE INDEX IF NOT EXISTS idx_notification_outbox_ticket
    ON notification_outbox (ticket_id, created_at);
";

const SCHEMA_V2_POLICY_DDL: &str = r"
-- 10. 工单级通知订阅与静音策略表（M3-C 新增，仅保存通道 ID 列表与静音标记，绝不含密钥或 URL）
CREATE TABLE IF NOT EXISTS ticket_notification_policies (
    ticket_id TEXT PRIMARY KEY NOT NULL,
    muted INTEGER NOT NULL DEFAULT 0 CHECK (muted IN (0, 1)),
    channels_json TEXT NOT NULL DEFAULT '[]',
    updated_at TEXT NOT NULL,
    FOREIGN KEY (ticket_id) REFERENCES tickets(ticket_id) ON DELETE CASCADE
);
";

/// 配置 `SQLite` 连接运行参数（`busy_timeout`、`foreign_keys`、`journal_mode`、`synchronous`）。
pub(crate) fn configure_connection(
    conn: &Connection,
    is_file_backed: bool,
) -> Result<(), SqliteStoreError> {
    // 先设置 busy_timeout，确保后续并发 open 切换 WAL 与建表迁移也能安全等待写锁。
    conn.busy_timeout(Duration::from_millis(DEFAULT_BUSY_TIMEOUT_MS))?;
    conn.pragma_update(None, "foreign_keys", "ON")?;

    if is_file_backed {
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(SqliteStoreError::UnexpectedMode(format!(
                "文件库未能启用 WAL 模式，当前为：{mode}"
            )));
        }
    }

    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(())
}

/// 基于 `PRAGMA user_version` 在 `BEGIN IMMEDIATE` 事务内执行幂等 Schema 迁移（兼容 `v0 -> v2` 与 `v1 -> v2`）。
pub(crate) fn migrate(conn: &mut Connection) -> Result<(), SqliteStoreError> {
    let current = read_user_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(SqliteStoreError::UnsupportedSchemaVersion {
            supported: SCHEMA_VERSION,
            actual: current,
        });
    }
    if current == SCHEMA_VERSION {
        ensure_v1_additive_indexes(conn)?;
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let in_tx_version = read_user_version(&tx)?;
    if in_tx_version > SCHEMA_VERSION {
        return Err(SqliteStoreError::UnsupportedSchemaVersion {
            supported: SCHEMA_VERSION,
            actual: in_tx_version,
        });
    }
    if in_tx_version == 0 {
        tx.execute_batch(SCHEMA_V1_DDL)?;
        apply_v1_to_v2_tx(&tx)?;
        tx.pragma_update(None, "user_version", i64::from(SCHEMA_VERSION))?;
    } else if in_tx_version == 1 {
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_tickets_updated_id ON tickets (updated_at DESC, ticket_id DESC);",
        )?;
        apply_v1_to_v2_tx(&tx)?;
        tx.pragma_update(None, "user_version", i64::from(SCHEMA_VERSION))?;
    }
    tx.commit()?;
    Ok(())
}

fn apply_v1_to_v2_tx(tx: &Transaction<'_>) -> Result<(), SqliteStoreError> {
    tx.execute_batch(SCHEMA_V2_POLICY_DDL)?;

    if !table_has_column(tx, "notification_outbox", "delivery_id")? {
        tx.execute_batch(
            "ALTER TABLE notification_outbox ADD COLUMN delivery_id TEXT NOT NULL DEFAULT '';",
        )?;
    }

    let missing_ids: Vec<i64> = {
        let mut stmt =
            tx.prepare("SELECT outbox_id FROM notification_outbox WHERE delivery_id = ''")?;
        stmt.query_map([], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    for outbox_id in missing_ids {
        let stable_delivery_id = format!("dlv-migrated-{outbox_id}");
        tx.execute(
            "UPDATE notification_outbox SET delivery_id = ?2 WHERE outbox_id = ?1",
            params![outbox_id, stable_delivery_id],
        )?;
    }

    tx.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_notification_outbox_delivery_id
            ON notification_outbox (delivery_id)
            WHERE delivery_id != '';",
    )?;
    Ok(())
}

fn table_has_column(
    conn: &Connection,
    table_name: &str,
    column_name: &str,
) -> Result<bool, SqliteStoreError> {
    let sql = format!("PRAGMA table_info({table_name})");
    let mut stmt = conn.prepare(&sql)?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(cols.iter().any(|col| col == column_name))
}

fn ensure_v1_additive_indexes(conn: &mut Connection) -> Result<(), SqliteStoreError> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_tickets_updated_id'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_some() {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_tickets_updated_id ON tickets (updated_at DESC, ticket_id DESC);",
    )?;
    tx.commit()?;
    Ok(())
}

fn read_user_version(conn: &Connection) -> Result<u32, SqliteStoreError> {
    let raw: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    u32::try_from(raw)
        .map_err(|_| SqliteStoreError::CorruptData(format!("非法 user_version 值：{raw}")))
}
