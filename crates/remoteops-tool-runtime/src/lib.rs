//! 协议无关的 `RemoteOps` 高层工具运行时。
//!
//! 本库封装工具元信息、输入校验、只读诊断业务编排与结构化输出映射，
//! 不依赖 `rmcp`、STDIO/MCP 传输层、图形弹窗或具体 Web 框架，
//! 供 `remoteops-controller-mcp` 及未来无头适配层共享复用。

mod backend;
mod error;
mod metadata;
mod tools;
mod types;

pub use backend::ToolBackend;
pub use error::ToolRuntimeError;
pub use metadata::{READONLY_DIAGNOSTIC_TOOLS, ToolDescriptor, ToolSafety, find_tool_descriptor};
pub use tools::{
    DEFAULT_CONTROL_STATE_POLL_INTERVAL, DEFAULT_CONTROL_STATE_SETTLE_TIMEOUT, ToolRuntime,
};
pub use types::{
    ActionOutput, ConnectionOutput, ConnectionsOutput, ControlModeOutput, RunReadonlyCommandInput,
    RuntimeContext, ShellOption, TargetInput, TestPortInput, action_output, compute_visual_status,
    connection_output, control_output, error_action_output, is_visual_probe_pending,
    parse_session_id, required_shell_capability, supports_target_context,
    unsynced_control_mode_output,
};

#[cfg(feature = "json-schema")]
pub use types::any_json_schema;

#[cfg(test)]
mod tests;
