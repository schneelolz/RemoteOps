//! `remoteops-autopilot-sqlite`：Autopilot [`TicketStore`] 的真实 `SQLite` `WAL` 持久化适配器。
//!
//! 本 crate 独立采用 `MIT OR Apache-2.0` 双许可，严格维持零 AGPL 依赖边界，
//! 不绑定任何异步运行时、Web/HTTP 框架或 GUI 依赖。
//!
//! 核心保证：
//! - 文件库默认启用 `PRAGMA foreign_keys = ON`、`PRAGMA journal_mode = WAL`、
//!   `PRAGMA synchronous = NORMAL` 与 `PRAGMA busy_timeout = 5000`；
//! - 基于 `PRAGMA user_version` 幂等建齐 9 张核心表与 `step_commits` 幂等提交索引表，
//!   且表结构绝不含任何远端控制码明文列；
//! - `create_ticket` 与 `commit_step` 严格使用 `BEGIN IMMEDIATE` 单事务原子边界，
//!   任意不变量校验失败均自动整事务回滚，杜绝部分写入与 `WAL` 升级死锁。

mod codec;
mod error;
mod notifications;
mod schema;
mod store;

#[cfg(test)]
mod tests;

pub use error::SqliteStoreError;
pub use notifications::{
    MAX_TICKET_NOTIFICATION_LIMIT, NewNotificationOutboxEntry, NotificationOutboxEntry,
    OutboxStatus, TicketNotificationPolicy,
};
pub use schema::{ALL_TABLE_NAMES, DEFAULT_BUSY_TIMEOUT_MS, SCHEMA_VERSION};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use remoteops_autopilot_core::{
    ActionRecord, ApprovalId, ApprovalRecord, Checkpoint, CommitStepRequest, CommitStepResult,
    EventSeq, IdempotencyKey, RemoteSessionRecord, StoreError, TicketCatalog, TicketEvent,
    TicketId, TicketListPage, TicketListQuery, TicketRecord, TicketStore,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;

/// 单工单历次远端会话审计历史条目（包含已归档的换码轨迹与当前活跃会话行）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSessionHistoryEntry {
    /// `SQLite` 自增历史行 ID，按会话建立先后单调递增。
    pub id: i64,
    /// 该条历史记录对应的远端会话快照。
    pub session: RemoteSessionRecord,
    /// 是否为该工单当前生效的会话行（单工单最多 1 条）。
    pub is_current: bool,
    /// 该条会话记录的最近更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 基于真实 `SQLite` `WAL` 的 [`TicketStore`] 持久化适配器。
pub struct SqliteTicketStore {
    // 串行化单连接访问；跨连接/跨进程并发则由 SQLite BEGIN IMMEDIATE + busy_timeout 协调。
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for SqliteTicketStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteTicketStore").finish_non_exhaustive()
    }
}

impl SqliteTicketStore {
    /// 打开或创建磁盘 `SQLite` 数据库文件（自动启用 `WAL` 与幂等 Schema 初始化）。
    ///
    /// 若数据库文件的父目录尚未存在，会自动创建父目录。
    ///
    /// # Errors
    ///
    /// 当目录创建失败、数据库无法打开、`WAL` 模式开启失败或 Schema 版本不兼容时返回 [`StoreError`]。
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(SqliteStoreError::from)?;
        }

        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut conn = Connection::open_with_flags(path, flags).map_err(SqliteStoreError::from)?;
        schema::configure_connection(&conn, true)?;
        schema::migrate(&mut conn)?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// 打开内存 `SQLite` 数据库（供单元测试与隔离验证使用）。
    ///
    /// # Errors
    ///
    /// 当内存库初始化或 Schema 迁移失败时返回 [`StoreError`]。
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory().map_err(SqliteStoreError::from)?;
        schema::configure_connection(&conn, false)?;
        schema::migrate(&mut conn)?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// 只读查询单工单历次远端会话审计轨迹（按连接先后升序，包含已归档的换码历史与当前行）。
    ///
    /// # Errors
    ///
    /// 当底层 `SQLite` 查询或反序列化失败时返回 [`StoreError`]。
    pub fn list_remote_session_history(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Vec<RemoteSessionHistoryEntry>, StoreError> {
        self.with_conn(|conn| store::list_remote_session_history_tx(conn, ticket_id))
    }

    /// 持久化写入或更新单工单通知订阅策略（校验目标工单存在，防孤立写入）。
    ///
    /// # Errors
    ///
    /// 当目标工单不存在、通道 ID 非法或底层 `SQLite` 写入失败时返回 [`StoreError`]。
    pub fn set_ticket_notification_policy(
        &self,
        policy: &TicketNotificationPolicy,
    ) -> Result<(), StoreError> {
        self.with_conn(|conn| notifications::set_ticket_notification_policy_tx(conn, policy))
    }

    /// 读取单工单持久化通知订阅策略（未显式配置时返回 `Ok(None)`）。
    ///
    /// # Errors
    ///
    /// 当底层 `SQLite` 查询或 JSON 反序列化失败时返回 [`StoreError`]。
    pub fn get_ticket_notification_policy(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<TicketNotificationPolicy>, StoreError> {
        self.with_conn(|conn| notifications::get_ticket_notification_policy_tx(conn, ticket_id))
    }

    /// 在 `BEGIN IMMEDIATE` 事务内向 `notification_outbox` 写入一条脱敏通知并返回含稳定 `delivery_id` 的完整条目。
    ///
    /// # Errors
    ///
    /// 当目标工单不存在、载荷非合法 JSON、`delivery_id` 冲突或底层 `SQLite` 写入失败时返回 [`StoreError`]。
    pub fn enqueue_notification(
        &self,
        entry: &NewNotificationOutboxEntry,
    ) -> Result<NotificationOutboxEntry, StoreError> {
        self.with_conn(|conn| notifications::enqueue_notification_tx(conn, entry))
    }

    /// 查询所有到期应投递的通知记录（`status IN ('pending', 'failed') AND next_attempt_at <= now`）。
    ///
    /// # Errors
    ///
    /// 当底层 `SQLite` 查询或字段解码失败时返回 [`StoreError`]。
    pub fn list_due_notifications(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<NotificationOutboxEntry>, StoreError> {
        self.with_conn(|conn| notifications::list_due_notifications_tx(conn, now, limit))
    }

    /// 按 `outbox_id DESC` 查询单工单的脱敏通知投递历史（条数自动钳制在 `1..=100`）。
    ///
    /// # Errors
    ///
    /// 当底层 `SQLite` 查询或字段解码失败时返回 [`StoreError`]。
    pub fn list_ticket_notifications(
        &self,
        ticket_id: &TicketId,
        limit: usize,
    ) -> Result<Vec<NotificationOutboxEntry>, StoreError> {
        self.with_conn(|conn| notifications::list_ticket_notifications_tx(conn, ticket_id, limit))
    }

    /// 标记指定 `outbox_id` 投递成功（`status = 'sent'`、`attempt_count += 1`、`last_error = NULL`）。
    ///
    /// # Errors
    ///
    /// 当目标 `outbox_id` 不存在或底层 `SQLite` 更新失败时返回 [`StoreError`]。
    pub fn mark_notification_sent(
        &self,
        outbox_id: i64,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        self.with_conn(|conn| notifications::mark_notification_sent_tx(conn, outbox_id, now))
    }

    /// 标记指定 `outbox_id` 临时失败待退避重试（`status = 'failed'`、`attempt_count += 1`）。
    ///
    /// # Errors
    ///
    /// 当目标 `outbox_id` 不存在或底层 `SQLite` 更新失败时返回 [`StoreError`]。
    pub fn mark_notification_retry(
        &self,
        outbox_id: i64,
        next_attempt_at: DateTime<Utc>,
        redacted_error: &str,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        self.with_conn(|conn| {
            notifications::mark_notification_retry_tx(
                conn,
                outbox_id,
                next_attempt_at,
                redacted_error,
                now,
            )
        })
    }

    /// 标记指定 `outbox_id` 进入死信状态（`status = 'dead_letter'`、`attempt_count += 1`）。
    ///
    /// # Errors
    ///
    /// 当目标 `outbox_id` 不存在或底层 `SQLite` 更新失败时返回 [`StoreError`]。
    pub fn mark_notification_dead_letter(
        &self,
        outbox_id: i64,
        redacted_error: &str,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        self.with_conn(|conn| {
            notifications::mark_notification_dead_letter_tx(conn, outbox_id, redacted_error, now)
        })
    }

    fn with_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut guard)
    }
}

#[async_trait]
impl TicketStore for SqliteTicketStore {
    async fn create_ticket(
        &self,
        ticket: TicketRecord,
        initial_checkpoint: Checkpoint,
    ) -> Result<(), StoreError> {
        self.with_conn(|conn| store::create_ticket_tx(conn, &ticket, &initial_checkpoint))
    }

    async fn load_ticket(&self, ticket_id: &TicketId) -> Result<Option<TicketRecord>, StoreError> {
        self.with_conn(|conn| store::load_ticket_tx(conn, ticket_id))
    }

    async fn load_checkpoint(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<Checkpoint>, StoreError> {
        self.with_conn(|conn| store::load_checkpoint_tx(conn, ticket_id))
    }

    async fn list_events(
        &self,
        ticket_id: &TicketId,
        after_seq: Option<EventSeq>,
        limit: usize,
    ) -> Result<Vec<TicketEvent>, StoreError> {
        self.with_conn(|conn| store::list_events_tx(conn, ticket_id, after_seq, limit))
    }

    async fn list_actions(&self, ticket_id: &TicketId) -> Result<Vec<ActionRecord>, StoreError> {
        self.with_conn(|conn| store::list_actions_tx(conn, ticket_id))
    }

    async fn load_approval(
        &self,
        approval_id: &ApprovalId,
    ) -> Result<Option<ApprovalRecord>, StoreError> {
        self.with_conn(|conn| store::load_approval_tx(conn, approval_id))
    }

    async fn load_remote_session(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<RemoteSessionRecord>, StoreError> {
        self.with_conn(|conn| store::load_remote_session_tx(conn, ticket_id))
    }

    async fn commit_step(
        &self,
        request: CommitStepRequest,
    ) -> Result<CommitStepResult, StoreError> {
        self.with_conn(|conn| store::commit_step_tx(conn, request))
    }

    async fn lookup_commit(
        &self,
        ticket_id: &TicketId,
        idempotency_key: &IdempotencyKey,
    ) -> Result<Option<CommitStepResult>, StoreError> {
        self.with_conn(|conn| store::lookup_commit_tx(conn, ticket_id, idempotency_key))
    }
}

#[async_trait]
impl TicketCatalog for SqliteTicketStore {
    async fn list_tickets(&self, query: TicketListQuery) -> Result<TicketListPage, StoreError> {
        self.with_conn(|conn| store::list_tickets_tx(conn, &query))
    }
}
