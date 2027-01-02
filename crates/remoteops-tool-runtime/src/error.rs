//! 工具运行时统一错误定义。

use remoteops_application::ApplicationError;
use remoteops_domain::ShellKind;
use thiserror::Error;

/// 高层工具参数校验、能力检查与后端执行的统一错误类型。
#[derive(Debug, Error)]
pub enum ToolRuntimeError {
    /// `session_id` 格式无效。
    #[error("{0}")]
    InvalidSessionId(String),
    /// 通用分派入口收到的工具参数不符合结构约束。
    #[error("工具参数无效：{0}")]
    InvalidArguments(String),
    /// 通用分派入口收到了未注册的工具名称。
    #[error("未注册的工具：{0}")]
    UnknownTool(String),
    /// 受控写工具未通过授权入口调用。
    #[error("受控写工具 {0} 必须携带显式授权凭证并通过受控入口调用")]
    AuthorizationRequired(String),
    /// 当前连接列表中找不到指定的 `session_id`。
    #[error("未找到 session_id")]
    SessionNotFound,
    /// 目标 Agent 未声明支持所请求的 Shell 能力。
    #[error("目标不支持 {0:?}")]
    UnsupportedShell(ShellKind),
    /// 底层应用层/Relay 调用失败。
    #[error("{0}")]
    Application(#[from] ApplicationError),
    /// 工具结果序列化为 JSON 失败。
    #[error("工具结果序列化失败：{0}")]
    Serialization(#[from] serde_json::Error),
}
