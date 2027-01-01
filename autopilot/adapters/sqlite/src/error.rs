//! `SQLite` 持久化适配器错误定义与向核心 [`StoreError`] 的转换。

use remoteops_autopilot_core::StoreError;
use thiserror::Error;

/// `SQLite` 持久化适配器内部及初始化阶段错误。
#[derive(Debug, Error)]
pub enum SqliteStoreError {
    /// 创建数据库父目录等文件系统操作失败。
    #[error("数据库目录准备失败：{0}")]
    Io(#[from] std::io::Error),
    /// 底层 `SQLite` 引擎调用失败。
    #[error("SQLite 操作失败：{0}")]
    Sqlite(#[from] rusqlite::Error),
    /// JSON 序列化或反序列化失败。
    #[error("JSON 编解码失败：{0}")]
    Json(#[from] serde_json::Error),
    /// 数据库 Schema 版本不受当前适配器支持（例如高于当前代码版本）。
    #[error("不支持的 SQLite Schema 版本：当前代码支持 {supported}，数据库实际版本为 {actual}")]
    UnsupportedSchemaVersion {
        /// 当前代码支持的 Schema 版本号。
        supported: u32,
        /// 数据库文件实际记录的 `user_version`。
        actual: u32,
    },
    /// 数据库开启后未能满足预期运行模式（例如文件库未启用 WAL）。
    #[error("SQLite 运行模式校验失败：{0}")]
    UnexpectedMode(String),
    /// 存储中的数据损坏或违反持久化契约。
    #[error("SQLite 持久化数据损坏：{0}")]
    CorruptData(String),
    /// 数值超出 `SQLite` 有符号 64 位整数范围。
    #[error("整数值超出 SQLite 表示范围（字段 {field}：{value}）")]
    IntegerOutOfRange {
        /// 发生越界的字段名。
        field: &'static str,
        /// 越界的无符号整数值。
        value: u64,
    },
}

impl From<SqliteStoreError> for StoreError {
    fn from(value: SqliteStoreError) -> Self {
        match value {
            SqliteStoreError::UnsupportedSchemaVersion { .. }
            | SqliteStoreError::IntegerOutOfRange { .. } => Self::InvalidState(value.to_string()),
            SqliteStoreError::Io(_)
            | SqliteStoreError::Sqlite(_)
            | SqliteStoreError::Json(_)
            | SqliteStoreError::UnexpectedMode(_)
            | SqliteStoreError::CorruptData(_) => Self::Backend(value.to_string()),
        }
    }
}
