//! 工具中心独立遥测与问题反馈存储（`telemetry.sqlite3`）。
//! 与核心配置库 `tools.sqlite3` 物理隔离，写入异常不影响工具分发与运行。

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use chrono::{Duration as ChronoDuration, Utc};
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{
    Result, error,
    sanitize::{is_valid_token_id, sanitize_text},
    storage,
};

/// 调用统计流水保留最大天数。
pub const INVOCATION_RETENTION_DAYS: i64 = 30;
/// 调用统计流水保留最大条数。
pub const MAX_INVOCATION_ROWS: i64 = 50_000;
/// 主动反馈保留最大天数。
pub const FEEDBACK_RETENTION_DAYS: i64 = 90;
/// 主动反馈保留最大条数。
pub const MAX_FEEDBACK_ROWS: i64 = 2_000;
/// 主动反馈同来源去重时间窗口（秒）。
pub const FEEDBACK_DEDUP_WINDOW_SECS: i64 = 300;
/// 自动采集失败摘要最大字符数。
pub const MAX_AUTO_ERROR_SUMMARY_CHARS: usize = 300;
/// 主动反馈摘要最大字符数。
pub const MAX_FEEDBACK_SUMMARY_CHARS: usize = 500;
/// 主动反馈错误要点最大字符数。
pub const MAX_FEEDBACK_ERROR_CHARS: usize = 800;
/// 主动反馈改进建议最大字符数。
pub const MAX_FEEDBACK_SUGGESTED_FIX_CHARS: usize = 500;

const TELEMETRY_APP_ID: i64 = 0x524f_5454; // "ROTT"
const TELEMETRY_SCHEMA_VERSION: i64 = 1;
const CLEANUP_INTERVAL_WRITES: u64 = 100;

/// 工具操作类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOpKind {
    /// 启动工具实例。
    Start,
    /// 受控平台验证启动。
    Validate,
    /// 调用已启动实例的具体子操作。
    Call,
}

impl ToolOpKind {
    /// 返回稳定的数据库存储名称。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Validate => "validate",
            Self::Call => "call",
        }
    }
}

/// 工具执行结果分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    /// 正常完成。
    Success,
    /// 执行失败（含框架错误、超时、非零退出码、MCP isError、断线）。
    Failed,
    /// 在 Relay 准入检查阶段被策略/开关拒绝，不计入工具执行成功率分母。
    Rejected,
}

impl ToolOutcome {
    /// 返回稳定的数据库存储名称。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Rejected => "rejected",
        }
    }
}

/// 一条待写入的工具调用遥测记录（不含业务参数）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolInvocationRecord {
    /// 发生时间（RFC 3339 UTC）；空时由存储层补当前时间。
    #[serde(default)]
    pub occurred_at: Option<String>,
    /// 稳定工具标识。
    pub tool_id: String,
    /// 精确版本。
    pub version: String,
    /// 子操作名称；启动阶段为空。
    #[serde(default)]
    pub tool_name: String,
    /// 操作类型。
    pub op_kind: ToolOpKind,
    /// 执行结果。
    pub outcome: ToolOutcome,
    /// 稳定错误码；成功时为空。
    #[serde(default)]
    pub error_code: String,
    /// 严格脱敏截断后的失败摘要；成功时为空。
    #[serde(default)]
    pub error_summary: String,
    /// 耗时（毫秒）。
    pub duration_ms: u64,
    /// 目标操作系统家族，例如 `windows` / `linux`。
    #[serde(default)]
    pub os_family: String,
    /// 目标架构，例如 `x86_64`。
    #[serde(default)]
    pub arch: String,
    /// Windows Build 编号（非 Windows 或未知时为空）。
    #[serde(default)]
    pub windows_build: Option<u32>,
    /// 控制端类型（`ai` / `human`）。
    #[serde(default)]
    pub controller_kind: String,
}

/// 主动反馈问题分类。
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolProblemType {
    /// 运行报错或异常崩溃。
    RuntimeError,
    /// 耗时过长或超时。
    Timeout,
    /// 返回字段或信息缺失，不够排障。
    MissingField,
    /// 工具说明或参数文档误导、不清。
    DocMisleading,
    /// 目标系统或环境兼容性问题。
    Compatibility,
    /// 未报错但不好用，被迫回退到 PowerShell 或其他方式。
    FallbackNeeded,
}

impl ToolProblemType {
    /// 返回稳定的数据库与筛选名称。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RuntimeError => "runtime_error",
            Self::Timeout => "timeout",
            Self::MissingField => "missing_field",
            Self::DocMisleading => "doc_misleading",
            Self::Compatibility => "compatibility",
            Self::FallbackNeeded => "fallback_needed",
        }
    }

    /// 从字符串解析问题分类。
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "runtime_error" => Some(Self::RuntimeError),
            "timeout" => Some(Self::Timeout),
            "missing_field" => Some(Self::MissingField),
            "doc_misleading" => Some(Self::DocMisleading),
            "compatibility" => Some(Self::Compatibility),
            "fallback_needed" => Some(Self::FallbackNeeded),
            _ => None,
        }
    }
}

/// 反馈处理状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolFeedbackStatus {
    /// 待处理。
    Open,
    /// 已解决。
    Resolved,
    /// 已忽略。
    Ignored,
}

impl ToolFeedbackStatus {
    /// 返回稳定的数据库状态字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
            Self::Ignored => "ignored",
        }
    }

    /// 从字符串解析反馈状态。
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "open" => Some(Self::Open),
            "resolved" => Some(Self::Resolved),
            "ignored" => Some(Self::Ignored),
            _ => None,
        }
    }
}

/// MCP 主动提交的工具问题反馈负载（不含 `session_id` 或凭据）。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolFeedbackSubmission {
    /// 稳定工具标识。
    pub tool_id: String,
    /// 工具版本。
    pub version: String,
    /// 可选子操作名称。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// 问题类型。
    pub problem_type: ToolProblemType,
    /// 问题简述（必填，脱敏并限制长度）。
    pub summary: String,
    /// 可选脱敏报错要点。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sanitized_error: Option<String>,
    /// 可选改进建议。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_fix: Option<String>,
    /// 可选目标系统家族（如 `windows`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_family: Option<String>,
    /// 可选目标架构（如 `x86_64`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    /// 可选目标 Windows Build 编号。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_build: Option<u32>,
}

/// 反馈提交回执。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolFeedbackReceipt {
    /// 是否受理。
    pub accepted: bool,
    /// 是否命中短窗口去重。
    pub deduplicated: bool,
    /// 反馈记录编号。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_id: Option<i64>,
    /// 稳定错误码（失败时有值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// 可安全展示的结果说明。
    pub message: String,
}

/// 统计查询参数。
#[derive(Clone, Debug, Default)]
pub struct ToolStatsQuery {
    /// 查询最近天数（1..=90，默认 7）。
    pub days: u32,
    /// 按工具过滤。
    pub tool_id: Option<String>,
    /// 按系统家族过滤。
    pub os_family: Option<String>,
}

/// 全局指标汇总。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolStatsSummary {
    /// 统计窗口天数。
    pub days: u32,
    /// 总请求次数（含被拒绝）。
    pub total_invocations: u64,
    /// 实际进入执行的次数（`success + failed`）。
    pub executed_count: u64,
    /// 成功次数。
    pub success_count: u64,
    /// 失败次数。
    pub failed_count: u64,
    /// 策略/开关拒绝次数（不计入成功率分母）。
    pub rejected_count: u64,
    /// 成功率（0.0..=1.0；无实际执行时为空）。
    pub success_rate: Option<f64>,
    /// 实际执行的平均耗时（毫秒）。
    pub avg_duration_ms: u64,
    /// 当前未处理的反馈数量。
    pub open_feedback_count: u64,
}

/// 按工具与版本维度的指标行。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolStatsBucket {
    /// 工具标识。
    pub tool_id: String,
    /// 工具版本。
    pub version: String,
    /// 启动次数。
    pub start_count: u64,
    /// 调用次数。
    pub call_count: u64,
    /// 受控验证次数。
    pub validate_count: u64,
    /// 成功次数。
    pub success_count: u64,
    /// 失败次数。
    pub failed_count: u64,
    /// 被拒绝次数。
    pub rejected_count: u64,
    /// 成功率（分母不含被拒绝）。
    pub success_rate: Option<f64>,
    /// 平均耗时（毫秒）。
    pub avg_duration_ms: u64,
    /// 当前待处理反馈数。
    pub open_feedback_count: u64,
    /// 最近一次调用时间。
    pub last_used_at: String,
}

/// 错误码聚合计数。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorCodeCount {
    /// 稳定错误码。
    pub error_code: String,
    /// 结果分类（`failed` / `rejected`）。
    pub outcome: String,
    /// 出现次数。
    pub count: u64,
}

/// 平台与 Windows Build 维度失败分布。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlatformFailureCount {
    /// 操作系统家族。
    pub os_family: String,
    /// 架构。
    pub arch: String,
    /// Windows Build（可空）。
    pub windows_build: Option<u32>,
    /// 总执行次数（不含 rejected）。
    pub executed_count: u64,
    /// 失败次数。
    pub failed_count: u64,
}

/// 最近自动采集的失败摘要记录。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecentFailureEntry {
    /// 流水号。
    pub id: i64,
    /// 发生时间。
    pub occurred_at: String,
    /// 工具标识。
    pub tool_id: String,
    /// 版本。
    pub version: String,
    /// 子操作名。
    pub tool_name: String,
    /// 操作类型。
    pub op_kind: String,
    /// 结果（`failed` / `rejected`）。
    pub outcome: String,
    /// 错误码。
    pub error_code: String,
    /// 严格脱敏截断的错误摘要。
    pub error_summary: String,
    /// 耗时（毫秒）。
    pub duration_ms: u64,
    /// 目标系统。
    pub os_family: String,
    /// 目标架构。
    pub arch: String,
    /// 目标 Windows Build。
    pub windows_build: Option<u32>,
}

/// 后台统计页完整返回。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolTelemetryOverview {
    /// 总览指标。
    pub summary: ToolStatsSummary,
    /// 按工具版本汇总。
    pub by_tool: Vec<ToolStatsBucket>,
    /// 错误码分布 Top 15。
    pub error_distribution: Vec<ErrorCodeCount>,
    /// 平台/Build 失败分布 Top 15。
    pub platform_failures: Vec<PlatformFailureCount>,
    /// 最近 30 条自动采集失败摘要。
    pub recent_failures: Vec<RecentFailureEntry>,
}

/// 反馈分页查询参数。
#[derive(Clone, Debug, Default)]
pub struct ToolFeedbackQuery {
    /// 按工具过滤。
    pub tool_id: Option<String>,
    /// 按状态过滤（`open` / `resolved` / `ignored`）。
    pub status: Option<String>,
    /// 按问题类型过滤。
    pub problem_type: Option<String>,
    /// 单页上限（1..=100，默认 50）。
    pub limit: u32,
    /// 偏移量。
    pub offset: u32,
}

/// 反馈列表条目。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolFeedbackEntry {
    /// 反馈 ID。
    pub id: i64,
    /// 创建时间。
    pub created_at: String,
    /// 工具标识。
    pub tool_id: String,
    /// 工具版本。
    pub version: String,
    /// 子操作名。
    pub tool_name: String,
    /// 问题分类。
    pub problem_type: String,
    /// 脱敏简述。
    pub summary: String,
    /// 脱敏错误要点。
    pub sanitized_error: String,
    /// 脱敏改进建议。
    pub suggested_fix: String,
    /// 目标系统。
    pub os_family: String,
    /// 目标架构。
    pub arch: String,
    /// 目标 Windows Build。
    pub windows_build: Option<u32>,
    /// 来源脱敏标签。
    pub reporter_tag: String,
    /// 处理状态。
    pub status: String,
}

/// 反馈分页结果。
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ToolFeedbackPage {
    /// 当前筛选条件下的总条数。
    pub total: u64,
    /// 全库未处理反馈数。
    pub open_count: u64,
    /// 当前页数据。
    pub items: Vec<ToolFeedbackEntry>,
}

/// 工具中心独立遥测与反馈存储。
#[derive(Clone)]
pub struct ToolTelemetryStore {
    connection: Arc<Mutex<Connection>>,
    write_counter: Arc<AtomicU64>,
}

impl ToolTelemetryStore {
    /// 在工具中心目录下打开或初始化独立的 `telemetry.sqlite3`。
    ///
    /// # Errors
    /// 目录/文件不安全、权限不足或数据库损坏时返回固定脱敏错误；外层可降级禁用统计而不阻塞主业务。
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        std::fs::create_dir_all(root).map_err(storage)?;
        crate::store::reject_link(root)?;
        crate::store::set_private_dir_mode(root)?;
        let database = root.join("telemetry.sqlite3");
        if database.exists() {
            crate::store::reject_link(&database)?;
        }
        let mut connection = Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                | rusqlite::OpenFlags::SQLITE_OPEN_CREATE
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX
                | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(storage)?;
        crate::store::set_private_file_mode(&database)?;
        connection
            .busy_timeout(Duration::from_secs(2))
            .map_err(storage)?;
        connection
            .pragma_update(None, "trusted_schema", false)
            .map_err(storage)?;
        connection
            .pragma_update(None, "auto_vacuum", "INCREMENTAL")
            .map_err(storage)?;
        connection
            .pragma_update(None, "synchronous", "NORMAL")
            .map_err(storage)?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(storage)?;
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage)?;
        let app: i64 = tx
            .pragma_query_value(None, "application_id", |r| r.get(0))
            .map_err(storage)?;
        let version: i64 = tx
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(storage)?;
        if app == 0 && version == 0 {
            let count: i64 = tx
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name NOT LIKE 'sqlite_%'",
                    [],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            if count != 0 {
                return Err(error(
                    "unsupported_telemetry_store",
                    "统计数据库格式不受支持",
                ));
            }
            tx.execute_batch(TELEMETRY_SCHEMA).map_err(storage)?;
            tx.pragma_update(None, "application_id", TELEMETRY_APP_ID)
                .map_err(storage)?;
            tx.pragma_update(None, "user_version", TELEMETRY_SCHEMA_VERSION)
                .map_err(storage)?;
        } else if app != TELEMETRY_APP_ID || version != TELEMETRY_SCHEMA_VERSION {
            return Err(error(
                "unsupported_telemetry_store",
                "统计数据库格式不受支持",
            ));
        }
        tx.commit().map_err(storage)?;
        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
            write_counter: Arc::new(AtomicU64::new(0)),
        })
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection.lock().map_err(|_| storage("mutex"))
    }

    /// 写入一条自动统计记录，强制二次脱敏并在达到阈值时执行滚动清理。
    ///
    /// # Errors
    /// 数据库写入失败时返回脱敏错误。
    pub fn record_invocation(&self, record: ToolInvocationRecord) -> Result<()> {
        let occurred_at = record
            .occurred_at
            .filter(|ts| chrono::DateTime::parse_from_rfc3339(ts).is_ok())
            .unwrap_or_else(|| Utc::now().to_rfc3339());
        let tool_id = bounded_identifier(&record.tool_id, 128);
        let version = bounded_identifier(&record.version, 128);
        let tool_name = bounded_identifier(&record.tool_name, 128);
        let error_code = if record.outcome == ToolOutcome::Success {
            String::new()
        } else {
            bounded_identifier(&record.error_code, 64)
        };
        let error_summary = if record.outcome == ToolOutcome::Success {
            String::new()
        } else {
            sanitize_text(&record.error_summary, MAX_AUTO_ERROR_SUMMARY_CHARS)
        };
        let os_family = bounded_identifier(&record.os_family.to_ascii_lowercase(), 32);
        let arch = bounded_identifier(&record.arch.to_ascii_lowercase(), 32);
        let controller_kind = bounded_identifier(&record.controller_kind.to_ascii_lowercase(), 16);
        let duration_ms = i64::try_from(record.duration_ms).unwrap_or(i64::MAX);
        let windows_build = record.windows_build.map(i64::from);

        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO tool_invocations(
                occurred_at, tool_id, version, tool_name, op_kind, outcome,
                error_code, error_summary, duration_ms, os_family, arch,
                windows_build, controller_kind
            ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
            params![
                occurred_at,
                tool_id,
                version,
                tool_name,
                record.op_kind.as_str(),
                record.outcome.as_str(),
                error_code,
                error_summary,
                duration_ms,
                os_family,
                arch,
                windows_build,
                controller_kind
            ],
        )
        .map_err(storage)?;

        let count = self.write_counter.fetch_add(1, Ordering::Relaxed) + 1;
        if count.is_multiple_of(CLEANUP_INTERVAL_WRITES) {
            let _ = prune_invocations(&conn);
        }
        Ok(())
    }

    /// 显式执行一次过期与超量数据清理（供定时任务或测试调用）。
    ///
    /// # Errors
    /// 数据库异常时返回错误。
    pub fn prune(&self) -> Result<()> {
        let conn = self.connection()?;
        prune_invocations(&conn)?;
        prune_feedback(&conn)?;
        Ok(())
    }

    /// 校验、二次脱敏、去重并保存一条主动问题反馈。
    ///
    /// # Errors
    /// 必填字段缺失、格式非法或数据库不可用时返回脱敏错误。
    pub fn submit_feedback(
        &self,
        submission: &ToolFeedbackSubmission,
        reporter_tag: &str,
    ) -> Result<ToolFeedbackReceipt> {
        let prepared = prepare_feedback_record(submission, reporter_tag)?;
        let now = Utc::now();
        let dedup_since = (now - ChronoDuration::seconds(FEEDBACK_DEDUP_WINDOW_SECS)).to_rfc3339();
        let conn = self.connection()?;
        if let Some(existing_id) = conn
            .query_row(
                "SELECT id FROM tool_feedback
                 WHERE dedup_hash = ?1 AND created_at >= ?2
                 ORDER BY id DESC LIMIT 1",
                params![prepared.dedup_hash, dedup_since],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(storage)?
        {
            return Ok(ToolFeedbackReceipt {
                accepted: true,
                deduplicated: true,
                feedback_id: Some(existing_id),
                error_code: None,
                message: "相同问题刚刚已记录，已自动去重".to_owned(),
            });
        }
        conn.execute(
            "INSERT INTO tool_feedback(
                created_at, tool_id, version, tool_name, problem_type, summary,
                sanitized_error, suggested_fix, os_family, arch, windows_build,
                reporter_tag, status, dedup_hash
            ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,'open',?13)",
            params![
                now.to_rfc3339(),
                prepared.tool_id,
                prepared.version,
                prepared.tool_name,
                prepared.problem_type,
                prepared.summary,
                prepared.sanitized_error,
                prepared.suggested_fix,
                prepared.os_family,
                prepared.arch,
                prepared.windows_build,
                prepared.reporter,
                prepared.dedup_hash
            ],
        )
        .map_err(storage)?;
        let id = conn.last_insert_rowid();
        let _ = prune_feedback(&conn);
        Ok(ToolFeedbackReceipt {
            accepted: true,
            deduplicated: false,
            feedback_id: Some(id),
            error_code: None,
            message: "已记录脱敏问题反馈".to_owned(),
        })
    }

    /// 聚合查询工具使用统计、错误分布、平台失败分布与最近自动失败摘要。
    ///
    /// # Errors
    /// 数据库查询失败时返回脱敏错误。
    pub fn query_stats(&self, query: &ToolStatsQuery) -> Result<ToolTelemetryOverview> {
        let days = if query.days == 0 {
            7
        } else {
            query.days.min(90)
        };
        let filter = StatsFilter {
            since: (Utc::now() - ChronoDuration::days(i64::from(days))).to_rfc3339(),
            tool_id: query
                .tool_id
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
            os_family: query
                .os_family
                .as_deref()
                .map(|v| v.trim().to_ascii_lowercase())
                .filter(|v| !v.is_empty()),
        };
        let conn = self.connection()?;
        let summary = query_stats_summary(&conn, days, &filter)?;
        let open_by_tool = query_open_feedback_by_tool(&conn, &filter)?;
        let by_tool = query_stats_by_tool(&conn, &filter, &open_by_tool)?;
        let error_distribution = query_error_distribution(&conn, &filter)?;
        let platform_failures = query_platform_failures(&conn, &filter)?;
        let recent_failures = query_recent_failures(&conn, &filter)?;
        Ok(ToolTelemetryOverview {
            summary,
            by_tool,
            error_distribution,
            platform_failures,
            recent_failures,
        })
    }

    /// 分页查询主动问题反馈列表。
    ///
    /// # Errors
    /// 数据库查询失败时返回脱敏错误。
    pub fn query_feedback(&self, query: &ToolFeedbackQuery) -> Result<ToolFeedbackPage> {
        let limit = i64::from(if query.limit == 0 {
            50
        } else {
            query.limit.min(100)
        });
        let offset = i64::from(query.offset);
        let tool_filter = query
            .tool_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let status_filter = query
            .status
            .as_deref()
            .and_then(ToolFeedbackStatus::parse)
            .map(|s| s.as_str().to_owned());
        let problem_filter = query
            .problem_type
            .as_deref()
            .and_then(ToolProblemType::parse)
            .map(|p| p.as_str().to_owned());

        let conn = self.connection()?;
        let total: u64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tool_feedback
                 WHERE (?1 IS NULL OR tool_id = ?1)
                   AND (?2 IS NULL OR status = ?2)
                   AND (?3 IS NULL OR problem_type = ?3)",
                params![tool_filter, status_filter, problem_filter],
                |row| Ok(non_neg(row.get::<_, i64>(0)?)),
            )
            .map_err(storage)?;
        let open_count: u64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tool_feedback WHERE status = 'open'",
                [],
                |row| Ok(non_neg(row.get::<_, i64>(0)?)),
            )
            .map_err(storage)?;
        let mut stmt = conn
            .prepare(
                "SELECT
                    id, created_at, tool_id, version, tool_name, problem_type,
                    summary, sanitized_error, suggested_fix, os_family, arch,
                    windows_build, reporter_tag, status
                 FROM tool_feedback
                 WHERE (?1 IS NULL OR tool_id = ?1)
                   AND (?2 IS NULL OR status = ?2)
                   AND (?3 IS NULL OR problem_type = ?3)
                 ORDER BY id DESC
                 LIMIT ?4 OFFSET ?5",
            )
            .map_err(storage)?;
        let rows = stmt
            .query_map(
                params![tool_filter, status_filter, problem_filter, limit, offset],
                |row| {
                    let build: Option<i64> = row.get(11)?;
                    Ok(ToolFeedbackEntry {
                        id: row.get(0)?,
                        created_at: row.get(1)?,
                        tool_id: row.get(2)?,
                        version: row.get(3)?,
                        tool_name: row.get(4)?,
                        problem_type: row.get(5)?,
                        summary: row.get(6)?,
                        sanitized_error: row.get(7)?,
                        suggested_fix: row.get(8)?,
                        os_family: row.get(9)?,
                        arch: row.get(10)?,
                        windows_build: build.and_then(|v| u32::try_from(v).ok()),
                        reporter_tag: row.get(12)?,
                        status: row.get(13)?,
                    })
                },
            )
            .map_err(storage)?;
        let items = rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(storage)?;

        Ok(ToolFeedbackPage {
            total,
            open_count,
            items,
        })
    }

    /// 更新某条反馈的处理状态；返回是否存在对应记录。
    ///
    /// # Errors
    /// 数据库写入失败时返回错误。
    pub fn update_feedback_status(&self, id: i64, status: ToolFeedbackStatus) -> Result<bool> {
        let conn = self.connection()?;
        let changed = conn
            .execute(
                "UPDATE tool_feedback SET status = ?1 WHERE id = ?2",
                params![status.as_str(), id],
            )
            .map_err(storage)?;
        Ok(changed > 0)
    }
}

struct PreparedFeedback {
    tool_id: String,
    version: String,
    tool_name: String,
    problem_type: &'static str,
    summary: String,
    sanitized_error: String,
    suggested_fix: String,
    os_family: String,
    arch: String,
    windows_build: Option<i64>,
    reporter: String,
    dedup_hash: String,
}

fn prepare_feedback_record(
    submission: &ToolFeedbackSubmission,
    reporter_tag: &str,
) -> Result<PreparedFeedback> {
    let tool_id = submission.tool_id.trim();
    let version = submission.version.trim();
    if !is_valid_token_id(tool_id) || !is_valid_token_id(version) {
        return Err(error("invalid_feedback", "tool_id 或 version 格式无效"));
    }
    let tool_name = submission
        .tool_name
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map_or_else(String::new, |name| bounded_identifier(name, 128));
    let summary = sanitize_text(&submission.summary, MAX_FEEDBACK_SUMMARY_CHARS);
    if summary.is_empty() {
        return Err(error("invalid_feedback", "summary 不能为空"));
    }
    let sanitized_error = submission
        .sanitized_error
        .as_deref()
        .map_or_else(String::new, |v| sanitize_text(v, MAX_FEEDBACK_ERROR_CHARS));
    let suggested_fix = submission
        .suggested_fix
        .as_deref()
        .map_or_else(String::new, |v| {
            sanitize_text(v, MAX_FEEDBACK_SUGGESTED_FIX_CHARS)
        });
    let os_family = submission
        .os_family
        .as_deref()
        .map_or_else(String::new, |v| {
            bounded_identifier(&v.trim().to_ascii_lowercase(), 32)
        });
    let arch = submission.arch.as_deref().map_or_else(String::new, |v| {
        bounded_identifier(&v.trim().to_ascii_lowercase(), 32)
    });
    let reporter = bounded_identifier(reporter_tag, 64);
    let problem_type = submission.problem_type.as_str();
    let dedup_hash = feedback_dedup_hash(
        &reporter,
        tool_id,
        version,
        &tool_name,
        problem_type,
        &summary,
    );
    Ok(PreparedFeedback {
        tool_id: tool_id.to_owned(),
        version: version.to_owned(),
        tool_name,
        problem_type,
        summary,
        sanitized_error,
        suggested_fix,
        os_family,
        arch,
        windows_build: submission.windows_build.map(i64::from),
        reporter,
        dedup_hash,
    })
}

struct StatsFilter {
    since: String,
    tool_id: Option<String>,
    os_family: Option<String>,
}

fn query_stats_summary(
    conn: &Connection,
    days: u32,
    filter: &StatsFilter,
) -> Result<ToolStatsSummary> {
    let (total_invocations, success_count, failed_count, rejected_count, avg_duration_ms) = conn
        .query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN outcome = 'success' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN outcome = 'failed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN outcome = 'rejected' THEN 1 ELSE 0 END), 0),
                COALESCE(CAST(ROUND(AVG(CASE WHEN outcome != 'rejected' THEN duration_ms END)) AS INTEGER), 0)
             FROM tool_invocations
             WHERE occurred_at >= ?1
               AND (?2 IS NULL OR tool_id = ?2)
               AND (?3 IS NULL OR os_family = ?3)",
            params![filter.since, filter.tool_id, filter.os_family],
            |row| {
                Ok((
                    non_neg(row.get::<_, i64>(0)?),
                    non_neg(row.get::<_, i64>(1)?),
                    non_neg(row.get::<_, i64>(2)?),
                    non_neg(row.get::<_, i64>(3)?),
                    non_neg(row.get::<_, i64>(4)?),
                ))
            },
        )
        .map_err(storage)?;
    let open_feedback_count: u64 = conn
        .query_row(
            "SELECT COUNT(*) FROM tool_feedback
             WHERE status = 'open'
               AND (?1 IS NULL OR tool_id = ?1)
               AND (?2 IS NULL OR os_family = ?2)",
            params![filter.tool_id, filter.os_family],
            |row| Ok(non_neg(row.get::<_, i64>(0)?)),
        )
        .map_err(storage)?;
    let executed_count = success_count.saturating_add(failed_count);
    Ok(ToolStatsSummary {
        days,
        total_invocations,
        executed_count,
        success_count,
        failed_count,
        rejected_count,
        success_rate: compute_rate(success_count, failed_count),
        avg_duration_ms,
        open_feedback_count,
    })
}

fn query_open_feedback_by_tool(
    conn: &Connection,
    filter: &StatsFilter,
) -> Result<HashMap<(String, String), u64>> {
    let mut open_by_tool = HashMap::new();
    let mut stmt = conn
        .prepare(
            "SELECT tool_id, version, COUNT(*) FROM tool_feedback
             WHERE status = 'open'
               AND (?1 IS NULL OR tool_id = ?1)
               AND (?2 IS NULL OR os_family = ?2)
             GROUP BY tool_id, version",
        )
        .map_err(storage)?;
    let rows = stmt
        .query_map(params![filter.tool_id, filter.os_family], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                non_neg(row.get::<_, i64>(2)?),
            ))
        })
        .map_err(storage)?;
    for row in rows {
        let (tid, ver, cnt) = row.map_err(storage)?;
        open_by_tool.insert((tid, ver), cnt);
    }
    Ok(open_by_tool)
}

fn query_stats_by_tool(
    conn: &Connection,
    filter: &StatsFilter,
    open_by_tool: &HashMap<(String, String), u64>,
) -> Result<Vec<ToolStatsBucket>> {
    let mut stmt = conn
        .prepare(
            "SELECT
                tool_id,
                version,
                COALESCE(SUM(CASE WHEN op_kind = 'start' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN op_kind = 'call' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN op_kind = 'validate' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN outcome = 'success' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN outcome = 'failed' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN outcome = 'rejected' THEN 1 ELSE 0 END), 0),
                COALESCE(CAST(ROUND(AVG(CASE WHEN outcome != 'rejected' THEN duration_ms END)) AS INTEGER), 0),
                MAX(occurred_at)
             FROM tool_invocations
             WHERE occurred_at >= ?1
               AND (?2 IS NULL OR tool_id = ?2)
               AND (?3 IS NULL OR os_family = ?3)
             GROUP BY tool_id, version
             ORDER BY COUNT(*) DESC, MAX(occurred_at) DESC
             LIMIT 100",
        )
        .map_err(storage)?;
    let rows = stmt
        .query_map(
            params![filter.since, filter.tool_id, filter.os_family],
            |row| {
                let tool_id: String = row.get(0)?;
                let version: String = row.get(1)?;
                let success = non_neg(row.get::<_, i64>(5)?);
                let failed = non_neg(row.get::<_, i64>(6)?);
                let open_feedback = open_by_tool
                    .get(&(tool_id.clone(), version.clone()))
                    .copied()
                    .unwrap_or(0);
                Ok(ToolStatsBucket {
                    tool_id,
                    version,
                    start_count: non_neg(row.get::<_, i64>(2)?),
                    call_count: non_neg(row.get::<_, i64>(3)?),
                    validate_count: non_neg(row.get::<_, i64>(4)?),
                    success_count: success,
                    failed_count: failed,
                    rejected_count: non_neg(row.get::<_, i64>(7)?),
                    success_rate: compute_rate(success, failed),
                    avg_duration_ms: non_neg(row.get::<_, i64>(8)?),
                    open_feedback_count: open_feedback,
                    last_used_at: row.get(9)?,
                })
            },
        )
        .map_err(storage)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(storage)
}

fn query_error_distribution(
    conn: &Connection,
    filter: &StatsFilter,
) -> Result<Vec<ErrorCodeCount>> {
    let mut stmt = conn
        .prepare(
            "SELECT
                CASE WHEN error_code = '' THEN 'unknown' ELSE error_code END AS code,
                outcome,
                COUNT(*) AS cnt
             FROM tool_invocations
             WHERE occurred_at >= ?1
               AND outcome != 'success'
               AND (?2 IS NULL OR tool_id = ?2)
               AND (?3 IS NULL OR os_family = ?3)
             GROUP BY code, outcome
             ORDER BY cnt DESC, code ASC
             LIMIT 15",
        )
        .map_err(storage)?;
    let rows = stmt
        .query_map(
            params![filter.since, filter.tool_id, filter.os_family],
            |row| {
                Ok(ErrorCodeCount {
                    error_code: row.get(0)?,
                    outcome: row.get(1)?,
                    count: non_neg(row.get::<_, i64>(2)?),
                })
            },
        )
        .map_err(storage)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(storage)
}

fn query_platform_failures(
    conn: &Connection,
    filter: &StatsFilter,
) -> Result<Vec<PlatformFailureCount>> {
    let mut stmt = conn
        .prepare(
            "SELECT
                os_family,
                arch,
                windows_build,
                COUNT(*) AS executed,
                COALESCE(SUM(CASE WHEN outcome = 'failed' THEN 1 ELSE 0 END), 0) AS failed
             FROM tool_invocations
             WHERE occurred_at >= ?1
               AND outcome != 'rejected'
               AND (?2 IS NULL OR tool_id = ?2)
               AND (?3 IS NULL OR os_family = ?3)
             GROUP BY os_family, arch, windows_build
             HAVING failed > 0
             ORDER BY failed DESC, executed DESC
             LIMIT 15",
        )
        .map_err(storage)?;
    let rows = stmt
        .query_map(
            params![filter.since, filter.tool_id, filter.os_family],
            |row| {
                let build: Option<i64> = row.get(2)?;
                Ok(PlatformFailureCount {
                    os_family: row.get(0)?,
                    arch: row.get(1)?,
                    windows_build: build.and_then(|v| u32::try_from(v).ok()),
                    executed_count: non_neg(row.get::<_, i64>(3)?),
                    failed_count: non_neg(row.get::<_, i64>(4)?),
                })
            },
        )
        .map_err(storage)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(storage)
}

fn query_recent_failures(
    conn: &Connection,
    filter: &StatsFilter,
) -> Result<Vec<RecentFailureEntry>> {
    let mut stmt = conn
        .prepare(
            "SELECT
                id, occurred_at, tool_id, version, tool_name, op_kind, outcome,
                error_code, error_summary, duration_ms, os_family, arch, windows_build
             FROM tool_invocations
             WHERE occurred_at >= ?1
               AND outcome != 'success'
               AND (?2 IS NULL OR tool_id = ?2)
               AND (?3 IS NULL OR os_family = ?3)
             ORDER BY id DESC
             LIMIT 30",
        )
        .map_err(storage)?;
    let rows = stmt
        .query_map(
            params![filter.since, filter.tool_id, filter.os_family],
            |row| {
                let build: Option<i64> = row.get(12)?;
                Ok(RecentFailureEntry {
                    id: row.get(0)?,
                    occurred_at: row.get(1)?,
                    tool_id: row.get(2)?,
                    version: row.get(3)?,
                    tool_name: row.get(4)?,
                    op_kind: row.get(5)?,
                    outcome: row.get(6)?,
                    error_code: row.get(7)?,
                    error_summary: row.get(8)?,
                    duration_ms: non_neg(row.get::<_, i64>(9)?),
                    os_family: row.get(10)?,
                    arch: row.get(11)?,
                    windows_build: build.and_then(|v| u32::try_from(v).ok()),
                })
            },
        )
        .map_err(storage)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(storage)
}

fn prune_invocations(conn: &Connection) -> Result<()> {
    let cutoff = (Utc::now() - ChronoDuration::days(INVOCATION_RETENTION_DAYS)).to_rfc3339();
    conn.execute(
        "DELETE FROM tool_invocations WHERE occurred_at < ?1",
        [cutoff],
    )
    .map_err(storage)?;
    conn.execute(
        "DELETE FROM tool_invocations
         WHERE id <= (
            SELECT id FROM tool_invocations
            ORDER BY id DESC
            LIMIT 1 OFFSET ?1
         )",
        [MAX_INVOCATION_ROWS],
    )
    .map_err(storage)?;
    let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
    Ok(())
}

fn prune_feedback(conn: &Connection) -> Result<()> {
    let cutoff = (Utc::now() - ChronoDuration::days(FEEDBACK_RETENTION_DAYS)).to_rfc3339();
    conn.execute("DELETE FROM tool_feedback WHERE created_at < ?1", [cutoff])
        .map_err(storage)?;
    conn.execute(
        "DELETE FROM tool_feedback
         WHERE id <= (
            SELECT id FROM tool_feedback
            ORDER BY id DESC
            LIMIT 1 OFFSET ?1
         )",
        [MAX_FEEDBACK_ROWS],
    )
    .map_err(storage)?;
    let _ = conn.execute_batch("PRAGMA incremental_vacuum(32);");
    Ok(())
}

fn bounded_identifier(value: &str, max_chars: usize) -> String {
    value
        .trim()
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max_chars)
        .collect()
}

fn feedback_dedup_hash(
    reporter: &str,
    tool_id: &str,
    version: &str,
    tool_name: &str,
    problem_type: &str,
    summary: &str,
) -> String {
    let mut hasher = Sha256::new();
    for part in [reporter, tool_id, version, tool_name, problem_type, summary] {
        hasher.update(part.as_bytes());
        hasher.update(b"\x1f");
    }
    format!("{:x}", hasher.finalize())
}

fn non_neg(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

#[allow(clippy::cast_precision_loss)]
fn compute_rate(success: u64, failed: u64) -> Option<f64> {
    let executed = success.saturating_add(failed);
    if executed == 0 {
        None
    } else {
        Some(success as f64 / executed as f64)
    }
}

const TELEMETRY_SCHEMA: &str = "
CREATE TABLE tool_invocations(
    id INTEGER PRIMARY KEY,
    occurred_at TEXT NOT NULL,
    tool_id TEXT NOT NULL,
    version TEXT NOT NULL,
    tool_name TEXT NOT NULL DEFAULT '',
    op_kind TEXT NOT NULL,
    outcome TEXT NOT NULL,
    error_code TEXT NOT NULL DEFAULT '',
    error_summary TEXT NOT NULL DEFAULT '',
    duration_ms INTEGER NOT NULL,
    os_family TEXT NOT NULL DEFAULT '',
    arch TEXT NOT NULL DEFAULT '',
    windows_build INTEGER,
    controller_kind TEXT NOT NULL DEFAULT ''
);
CREATE INDEX idx_tool_invocations_occurred_at ON tool_invocations(occurred_at);
CREATE INDEX idx_tool_invocations_tool_occurred ON tool_invocations(tool_id, occurred_at DESC);

CREATE TABLE tool_feedback(
    id INTEGER PRIMARY KEY,
    created_at TEXT NOT NULL,
    tool_id TEXT NOT NULL,
    version TEXT NOT NULL,
    tool_name TEXT NOT NULL DEFAULT '',
    problem_type TEXT NOT NULL,
    summary TEXT NOT NULL,
    sanitized_error TEXT NOT NULL DEFAULT '',
    suggested_fix TEXT NOT NULL DEFAULT '',
    os_family TEXT NOT NULL DEFAULT '',
    arch TEXT NOT NULL DEFAULT '',
    windows_build INTEGER,
    reporter_tag TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'open',
    dedup_hash TEXT NOT NULL DEFAULT ''
);
CREATE INDEX idx_tool_feedback_status_created ON tool_feedback(status, created_at DESC);
CREATE INDEX idx_tool_feedback_tool_created ON tool_feedback(tool_id, created_at DESC);
CREATE INDEX idx_tool_feedback_dedup ON tool_feedback(dedup_hash, created_at DESC);
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_exclude_rejected_from_success_rate_and_track_platform_failures() {
        let dir = tempfile::tempdir().unwrap();
        let store = ToolTelemetryStore::open(dir.path()).unwrap();

        store
            .record_invocation(ToolInvocationRecord {
                occurred_at: None,
                tool_id: "db-query".into(),
                version: "1.0.0".into(),
                tool_name: "query".into(),
                op_kind: ToolOpKind::Call,
                outcome: ToolOutcome::Success,
                error_code: String::new(),
                error_summary: String::new(),
                duration_ms: 120,
                os_family: "windows".into(),
                arch: "x86_64".into(),
                windows_build: Some(19045),
                controller_kind: "ai".into(),
            })
            .unwrap();
        store
            .record_invocation(ToolInvocationRecord {
                occurred_at: None,
                tool_id: "db-query".into(),
                version: "1.0.0".into(),
                tool_name: "query".into(),
                op_kind: ToolOpKind::Call,
                outcome: ToolOutcome::Failed,
                error_code: "tool_exit_nonzero".into(),
                error_summary: "连接失败 password=secret SELECT * FROM users".into(),
                duration_ms: 280,
                os_family: "windows".into(),
                arch: "x86_64".into(),
                windows_build: Some(19045),
                controller_kind: "ai".into(),
            })
            .unwrap();
        store
            .record_invocation(ToolInvocationRecord {
                occurred_at: None,
                tool_id: "db-query".into(),
                version: "1.0.0".into(),
                tool_name: String::new(),
                op_kind: ToolOpKind::Start,
                outcome: ToolOutcome::Rejected,
                error_code: "tool_disabled".into(),
                error_summary: "该工具未启用".into(),
                duration_ms: 0,
                os_family: "windows".into(),
                arch: "x86_64".into(),
                windows_build: Some(19045),
                controller_kind: "ai".into(),
            })
            .unwrap();

        let overview = store.query_stats(&ToolStatsQuery::default()).unwrap();
        assert_eq!(overview.summary.total_invocations, 3);
        assert_eq!(overview.summary.executed_count, 2);
        assert_eq!(overview.summary.success_count, 1);
        assert_eq!(overview.summary.failed_count, 1);
        assert_eq!(overview.summary.rejected_count, 1);
        assert!((overview.summary.success_rate.unwrap() - 0.5).abs() < 1e-6);
        assert_eq!(overview.summary.avg_duration_ms, 200);
        assert_eq!(overview.platform_failures.len(), 1);
        assert_eq!(overview.platform_failures[0].windows_build, Some(19045));
        assert_eq!(overview.recent_failures.len(), 2);
        let failed = overview
            .recent_failures
            .iter()
            .find(|item| item.error_code == "tool_exit_nonzero")
            .unwrap();
        assert!(!failed.error_summary.contains("secret"));
        assert!(!failed.error_summary.contains("users"));
    }

    #[test]
    fn feedback_deduplicates_sanitizes_and_transitions_status() {
        let dir = tempfile::tempdir().unwrap();
        let store = ToolTelemetryStore::open(dir.path()).unwrap();

        let submission = ToolFeedbackSubmission {
            tool_id: "host-diag".into(),
            version: "1.2.0".into(),
            tool_name: Some("net_check".into()),
            problem_type: ToolProblemType::MissingField,
            summary: "缺少默认网关字段 session_id=123e4567-e89b-12d3-a456-426614174000".into(),
            sanitized_error: Some(
                "token=roc1.11111111-1111-1111-1111-111111111111.secret123456".into(),
            ),
            suggested_fix: Some("在输出 JSON 中增加 default_gateway".into()),
            os_family: Some("windows".into()),
            arch: Some("x86_64".into()),
            windows_build: Some(22631),
        };
        let first = store.submit_feedback(&submission, "mcp:abcdef12").unwrap();
        assert!(first.accepted);
        assert!(!first.deduplicated);
        let id = first.feedback_id.unwrap();

        let second = store.submit_feedback(&submission, "mcp:abcdef12").unwrap();
        assert!(second.accepted);
        assert!(second.deduplicated);
        assert_eq!(second.feedback_id, Some(id));

        let page = store
            .query_feedback(&ToolFeedbackQuery {
                status: Some("open".into()),
                ..ToolFeedbackQuery::default()
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.open_count, 1);
        assert!(!page.items[0].summary.contains("123e4567"));
        assert!(!page.items[0].sanitized_error.contains("secret123456"));

        assert!(
            store
                .update_feedback_status(id, ToolFeedbackStatus::Resolved)
                .unwrap()
        );
        let after = store
            .query_feedback(&ToolFeedbackQuery {
                status: Some("open".into()),
                ..ToolFeedbackQuery::default()
            })
            .unwrap();
        assert_eq!(after.open_count, 0);
        assert_eq!(after.total, 0);
    }

    #[test]
    fn corrupt_telemetry_db_does_not_affect_tool_center() {
        let dir = tempfile::tempdir().unwrap();
        let center = crate::ToolCenter::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("telemetry.sqlite3"), b"not-a-sqlite-file").unwrap();
        assert!(ToolTelemetryStore::open(dir.path()).is_err());
        assert!(center.snapshot().is_ok());
    }
}
