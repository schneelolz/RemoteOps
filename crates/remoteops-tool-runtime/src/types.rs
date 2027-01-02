//! 协议无关的输入/输出结构、参数校验与输出映射辅助函数。

use std::path::PathBuf;

use remoteops_application::{ApplicationError, OperationResult};
use remoteops_domain::{
    Capability, ConnectionDescriptor, ConnectionState, ServiceAction, SessionId, ShellKind,
    TargetContext,
};
use remoteops_protocol::{ControlSource, ControllerControlMode, SessionControlState};
use serde::{Deserialize, Serialize};

use crate::ToolRuntimeError;

/// 生成对象形式的任意 JSON Schema，兼容拒绝布尔 Schema 的严格 MCP SDK。
#[cfg(feature = "json-schema")]
#[must_use]
pub fn any_json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::Schema::default()
}

/// 工具运行时的本机上下文配置（不含任何传输层或 UI 依赖）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeContext {
    /// 控制端本机文件交换根目录。
    pub transfer_root: PathBuf,
    /// 若本机版本落后于 Relay 公告的最新版本，附加面向用户的升级提示。
    pub mcp_update_notice: Option<String>,
}

impl RuntimeContext {
    /// 使用指定本机交换根目录构造运行时上下文。
    #[must_use]
    pub fn new(transfer_root: impl Into<PathBuf>) -> Self {
        Self {
            transfer_root: transfer_root.into(),
            mcp_update_notice: None,
        }
    }

    /// 设置可选的版本更新提示。
    #[must_use]
    pub fn with_update_notice(mut self, notice: Option<String>) -> Self {
        self.mcp_update_notice = notice;
        self
    }
}

// 目标会话定位输入（适用于仅需 session_id 的工具）。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct TargetInput {
    /// `list_connections` 返回的不可变 `session_id`。
    pub session_id: String,
}

// 可选 Shell 类型输入，序列化名称与对外契约保持一致。
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "json-schema", schemars(rename = "McpShell"))]
pub enum ShellOption {
    // Windows cmd.exe。
    Cmd,
    // Windows PowerShell 5.x。
    WindowsPowerShell,
    // 跨平台 PowerShell 7+ (pwsh)。
    PowerShell,
    // 目标系统默认 Shell。
    System,
}

impl From<ShellOption> for ShellKind {
    fn from(value: ShellOption) -> Self {
        match value {
            ShellOption::Cmd => Self::Cmd,
            ShellOption::WindowsPowerShell => Self::WindowsPowerShell,
            ShellOption::PowerShell => Self::PowerShell,
            ShellOption::System => Self::System,
        }
    }
}

// 只读诊断命令输入。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[allow(clippy::doc_markdown)]
pub struct RunReadonlyCommandInput {
    /// `list_connections` 返回的不可变 `session_id`。
    pub session_id: String,
    /// 用于本次命令的一次性 Shell。
    pub shell: ShellOption,
    /// 白名单中的单条只读查询，最长 4096 字节。不得包含换行、分号、管道、
    /// 重定向或命令连接符。PowerShell 参数只接受字面量，不支持变量展开、
    /// 子表达式或脚本块；环境变量可单独查询，例如 `$env:LOCALAPPDATA`。
    /// 先读取环境变量，再将返回的实际路径作为字面量用于下一次查询；
    /// 多个目录分别调用，筛选和格式化在控制端完成。
    pub command: String,
}

// TCP 端口探测输入。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "json-schema", schemars(rename = "PortInput"))]
pub struct TestPortInput {
    /// `list_connections` 返回的不可变 `session_id`。
    pub session_id: String,
    /// 从 Agent 所在网络访问的目标主机。
    pub host: String,
    /// TCP 端口。
    pub port: u16,
}

// 远端只读文件路径查询输入（用于 get_file_metadata，保持与 MCP Schema 完全一致）。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct RemotePathInput {
    pub session_id: String,
    /// Agent 自己的 `transfer-root` 内的相对文件路径；不能传绝对路径或 `..`。
    pub remote_path: String,
}

// 系统服务控制动作白名单（保持与 MCP Schema 中 `ServiceActionInput` 完全一致）。
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub enum ServiceActionInput {
    Start,
    Stop,
    Restart,
}

impl From<ServiceActionInput> for ServiceAction {
    fn from(value: ServiceActionInput) -> Self {
        match value {
            ServiceActionInput::Start => Self::Start,
            ServiceActionInput::Stop => Self::Stop,
            ServiceActionInput::Restart => Self::Restart,
        }
    }
}

// 共享无头运行时的一次性受控命令输入（不含授权字段，且显式拦截持久 shell_id）。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct RunControlledCommandInput {
    /// `list_connections` 返回的不可变 `session_id`。
    pub session_id: String,
    /// 持久 Shell 标识；共享无头运行时一律拒绝携带该字段。
    #[serde(default)]
    pub shell_id: Option<String>,
    /// 本次一次性命令使用的 Shell 类型。
    #[serde(default)]
    pub shell: Option<ShellOption>,
    /// 经审批或授权后待执行的非只读命令。
    pub command: String,
    /// 单次命令执行超时（秒），默认 120 秒，合法范围 `1..=600`。
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

// 共享无头运行时的系统服务控制输入（不含授权字段）。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct ControlServiceInput {
    /// `list_connections` 返回的不可变 `session_id`。
    pub session_id: String,
    /// 目标系统服务名称（不得为空）。
    pub service_name: String,
    /// 白名单服务控制动作（`start` / `stop` / `restart`）。
    pub action: ServiceActionInput,
}

// 共享无头运行时的进程终止输入（不含授权字段）。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct TerminateProcessInput {
    /// `list_connections` 返回的不可变 `session_id`。
    pub session_id: String,
    /// 目标进程 PID（不得为 0）。
    pub process_id: u32,
}

/// 校验单次命令执行超时（秒），允许缺省或 `1..=600` 秒。
///
/// # Errors
///
/// 当超时值不在 `1..=600` 范围内时返回中文错误描述。
pub fn validate_command_timeout_secs(timeout_secs: Option<u64>) -> Result<Option<u64>, String> {
    match timeout_secs {
        None => Ok(None),
        Some(seconds @ 1..=600) => Ok(Some(seconds)),
        Some(seconds) => Err(format!(
            "timeout_secs 无效（收到 {seconds}）：单次命令超时必须在 1..=600 秒之间"
        )),
    }
}

// 控制模式快照输出。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ControlModeOutput {
    pub session_id: String,
    pub mode: String,
    pub idle_timeout_seconds: Option<u64>,
    pub message: String,
    pub source: Option<String>,
    pub revision: Option<u64>,
    pub sync_status: String,
    pub expires_at: Option<String>,
}

// 单个远程连接的完整摘要输出。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
#[allow(clippy::doc_markdown)]
pub struct ConnectionOutput {
    pub display_name: String,
    pub alias: Option<String>,
    pub session_id: String,
    pub agent_instance_id: String,
    pub hostname: String,
    pub mac_address: Option<String>,
    pub operating_system: String,
    #[cfg_attr(feature = "json-schema", schemars(schema_with = "any_json_schema"))]
    pub environment: serde_json::Value,
    pub state: String,
    pub role: String,
    pub permission_mode: String,
    pub control_mode: String,
    pub control_source: Option<String>,
    pub control_revision: Option<u64>,
    pub control_sync_status: String,
    /// 最近一次核对后的权限状态说明，含现场默认授权来源。
    pub control_message: Option<String>,
    /// MCP 本地（控制端）的实际文件交换目录，供 `local_path` 使用；不是 Agent 远端目录。
    pub transfer_root: String,
    /// MCP 本机交换根目录，与旧 `transfer_root` 等值。
    pub local_transfer_root: String,
    /// 由当前 Agent 实时确认的绝对交换目录；旧组件缺失时为空。
    pub agent_transfer_root: Option<String>,
    /// Agent 目录事实状态：reported、stale 或 unknown。
    pub agent_transfer_root_status: String,
    /// 确实支持 SSH 主机密钥管理命令的远端 Agent 程序；不猜测旧组件入口。
    pub ssh_trust_cli: Option<String>,
    pub capabilities: Vec<String>,
    /// 图形能力状态：`ready`（交互桌面就绪）、`initializing`（后台探针初始化中，可稍候重试 `observe_window`）或 `unavailable`（无交互桌面或被策略禁用）。
    pub visual_status: String,
    /// 当前目标专用上下文；旧组件缺少字段时明确显示未知。
    #[cfg_attr(feature = "json-schema", schemars(schema_with = "any_json_schema"))]
    pub target_context: serde_json::Value,
    /// 上下文是否已报告或实时刷新失败。
    pub target_context_status: String,
    /// 指引仅为辅助资料，不能覆盖用户授权、硬权限或公共安全要求。
    pub guidance_is_advisory: bool,
    /// 若本机 MCP 版本落后于 Relay 公告的最新版本，给出主动升级提示。
    pub mcp_update_notice: Option<String>,
}

// 连接列表工具输出。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ConnectionsOutput {
    pub connections: Vec<ConnectionOutput>,
    /// 若本机 MCP 版本落后于 Relay 公告的最新版本，给出主动升级提示。
    pub mcp_update_notice: Option<String>,
}

// 远程动作标准输出。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
pub struct ActionOutput {
    pub status: String,
    pub session_id: String,
    pub request_id: Option<String>,
    pub exit_code: Option<i32>,
    pub summary: String,
    pub approval_id: Option<String>,
    pub sha256: Option<String>,
    #[cfg_attr(feature = "json-schema", schemars(schema_with = "any_json_schema"))]
    pub details: Option<serde_json::Value>,
}

/// 解析并校验不可变 `session_id`。
///
/// # Errors
///
/// 当输入不是合法的 `SessionId`（UUID 格式）时返回 [`ToolRuntimeError::InvalidSessionId`]。
pub fn parse_session_id(value: &str) -> Result<SessionId, ToolRuntimeError> {
    value
        .parse::<SessionId>()
        .map_err(|error| ToolRuntimeError::InvalidSessionId(error.to_string()))
}

/// 将请求的一次性 Shell 类型映射到目标 Agent 所需声明的 [`Capability`]。
#[must_use]
pub const fn required_shell_capability(shell: ShellKind) -> Capability {
    match shell {
        ShellKind::Cmd | ShellKind::System => Capability::Cmd,
        ShellKind::WindowsPowerShell => Capability::WindowsPowerShell,
        ShellKind::PowerShell => Capability::PowerShell,
    }
}

/// 两端采用同一份 Relay 确认快照，不把未知状态解释为逐项确认。
#[must_use]
pub fn control_output(state: &SessionControlState) -> ControlModeOutput {
    let mode = match state.mode {
        ControllerControlMode::StepByStep | ControllerControlMode::Expired => "step_by_step",
        ControllerControlMode::FullAccess => "full_access",
        ControllerControlMode::ReadOnly => "readonly",
        ControllerControlMode::ExternalApproval => "external_approval",
    };
    let source = state.source.map(|source| {
        match source {
            ControlSource::Mcp => "mcp",
            ControlSource::Local => "local",
            ControlSource::LocalDefault => "local_default",
        }
        .to_owned()
    });
    ControlModeOutput {
        session_id: state.session_id.to_string(),
        mode: mode.into(),
        idle_timeout_seconds: (state.mode == ControllerControlMode::FullAccess
            && state.source == Some(ControlSource::Mcp))
        .then_some(3600),
        message: if state.initialization_pending {
            "现场正在核对默认权限，当前状态尚未完成初始化"
        } else {
            match state.mode {
                ControllerControlMode::FullAccess => match state.source {
                    Some(ControlSource::Mcp) => "完全控制已确认；成功操作续期，空闲一小时失效",
                    Some(ControlSource::LocalDefault) => {
                        "现场默认完全控制已确认；本连接无需 RemoteOps 逐项审批"
                    }
                    _ => "现场完全控制已确认；本连接无需 RemoteOps 逐项审批",
                },
                ControllerControlMode::ReadOnly => "当前连接仅允许只读操作",
                ControllerControlMode::ExternalApproval => "当前连接强制要求独立人工审批",
                ControllerControlMode::Expired => "完全控制已过期，当前逐项确认",
                ControllerControlMode::StepByStep => "当前逐项确认；修改操作需确认",
            }
        }
        .into(),
        source,
        revision: Some(state.revision),
        sync_status: if state.initialization_pending {
            "initializing"
        } else {
            "synced"
        }
        .into(),
        expires_at: state.expires_at.map(|at| at.to_rfc3339()),
    }
}

/// 当控制状态同步失败时生成未同步状态输出，绝不推断为完全控制或逐项确认。
#[must_use]
pub fn unsynced_control_mode_output(
    session_id: SessionId,
    error: &ApplicationError,
) -> ControlModeOutput {
    ControlModeOutput {
        session_id: session_id.to_string(),
        mode: "unsynced".into(),
        idle_timeout_seconds: None,
        message: format!("控制模式未同步：{error}"),
        source: None,
        revision: None,
        sync_status: "failed".into(),
        expires_at: None,
    }
}

/// 判断目标的图形探针是否仍处于冷启动初始化阶段。
#[must_use]
pub fn is_visual_probe_pending(context: Option<&TargetContext>) -> bool {
    context.and_then(TargetContext::visual_disabled_reason) == Some("visual_probe_pending")
}

/// 计算目标连接的图形能力状态（`ready` / `initializing` / `unavailable`）。
#[must_use]
pub fn compute_visual_status(reported: bool, context: Option<&TargetContext>) -> &'static str {
    if !reported {
        return "unavailable";
    }
    if context.is_some_and(TargetContext::visual_allowed) {
        "ready"
    } else if is_visual_probe_pending(context) {
        "initializing"
    } else {
        "unavailable"
    }
}

/// 只有新协议（`protocol_version >= 18`）且显式报告可识别上下文的目标才支持刷新查询操作。
#[must_use]
pub fn supports_target_context(connection: &ConnectionDescriptor) -> bool {
    connection.environment.protocol_version >= 18
        && connection
            .target_context
            .as_ref()
            .is_some_and(|context| context.validate().is_ok())
}

/// 将领域层的 [`ConnectionDescriptor`] 映射为协议无关的 [`ConnectionOutput`]。
#[must_use]
pub fn connection_output(connection: ConnectionDescriptor) -> ConnectionOutput {
    let reported = supports_target_context(&connection);
    let visual_allowed = reported
        && connection
            .target_context
            .as_ref()
            .is_some_and(TargetContext::visual_allowed);
    let mut target_context = if reported {
        serde_json::to_value(&connection.target_context).unwrap_or(serde_json::Value::Null)
    } else {
        serde_json::json!({
            "schema_version": null,
            "product_id": "unknown",
            "name": "unknown",
            "version": "unknown",
            "run_mode": "unknown",
            "facts": {
                "interactive_desktop": "unknown",
                "source": "unknown",
                "process_session_id": null,
                "observed_at": null
            },
            "capabilities": [],
            "guidance": []
        })
    };
    for field in ["product_id", "name", "version"] {
        if target_context
            .get(field)
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
        {
            target_context[field] = "unknown".into();
        }
    }
    let live_context = connection.target_context.as_ref().filter(|context| {
        reported && context.validate().is_ok() && connection.state == ConnectionState::Online
    });
    let agent_transfer_root = live_context.and_then(|context| context.transfer_root.clone());
    let ssh_trust_cli = live_context.and_then(|context| context.ssh_trust_cli.clone());
    if live_context.is_none()
        && let Some(fields) = target_context.as_object_mut()
    {
        fields.remove("transfer_root");
        fields.remove("ssh_trust_cli");
    }
    let root_status = if agent_transfer_root.is_some() {
        "reported"
    } else if reported
        && connection
            .target_context
            .as_ref()
            .is_some_and(|context| context.transfer_root.is_some())
    {
        "stale"
    } else {
        "unknown"
    };
    ConnectionOutput {
        display_name: connection.display_name(),
        alias: connection.alias,
        session_id: connection.session_id.to_string(),
        agent_instance_id: connection.agent_instance_id.to_string(),
        hostname: connection.hostname,
        mac_address: connection.mac_address,
        operating_system: connection.operating_system,
        environment: serde_json::to_value(connection.environment)
            .unwrap_or_else(|_| serde_json::json!({})),
        state: format!("{:?}", connection.state).to_lowercase(),
        role: format!("{:?}", connection.role).to_lowercase(),
        permission_mode: format!("{:?}", connection.permission_mode).to_lowercase(),
        control_mode: "unsynced".to_owned(),
        control_source: None,
        control_revision: None,
        control_sync_status: "pending".into(),
        control_message: None,
        transfer_root: String::new(),
        local_transfer_root: String::new(),
        agent_transfer_root,
        agent_transfer_root_status: root_status.into(),
        ssh_trust_cli,
        target_context,
        target_context_status: if reported { "reported" } else { "unknown" }.to_owned(),
        guidance_is_advisory: true,
        mcp_update_notice: None,
        visual_status: compute_visual_status(reported, connection.target_context.as_ref())
            .to_owned(),
        capabilities: connection
            .capabilities
            .iter()
            .filter(|capability| **capability != Capability::Visual)
            .map(|capability| format!("{capability:?}").to_lowercase())
            .chain(visual_allowed.then(|| "visual".to_owned()))
            .collect(),
    }
}

/// 将远程执行结果转换为标准 [`ActionOutput`]。
#[must_use]
pub fn action_output(session_id: SessionId, result: OperationResult) -> ActionOutput {
    let status = match result.response.error_code.as_deref() {
        None => "completed",
        Some("result_unknown") => "unknown",
        Some(_) => "failed",
    };
    let details = result.response.details.or_else(|| {
        result
            .response
            .error_code
            .as_ref()
            .map(|code| serde_json::json!({ "code": code }))
    });
    ActionOutput {
        status: status.to_owned(),
        session_id: session_id.to_string(),
        request_id: Some(result.response.request_id.to_string()),
        exit_code: result.response.exit_code,
        summary: result.response.summary,
        approval_id: None,
        sha256: result.response.sha256,
        details,
    }
}

/// 将应用层错误转换为结构化 [`ActionOutput`]，保留审批、超时未知状态与失败语义。
#[must_use]
pub fn error_action_output(session_id: SessionId, error: ApplicationError) -> ActionOutput {
    match error {
        ApplicationError::ApprovalRequired {
            approval_id,
            reason,
        } => ActionOutput {
            status: "approval_required".to_owned(),
            session_id: session_id.to_string(),
            request_id: None,
            exit_code: None,
            summary: reason,
            approval_id: Some(approval_id.to_string()),
            sha256: None,
            details: None,
        },
        ApplicationError::OperationTimedOut { request_id } => ActionOutput {
            status: "unknown".to_owned(),
            session_id: session_id.to_string(),
            request_id: Some(request_id.to_string()),
            exit_code: None,
            summary: ApplicationError::OperationTimedOut { request_id }.to_string(),
            approval_id: None,
            sha256: None,
            details: Some(serde_json::json!({
                "code": "remote_operation_timeout",
                "execution_state": "unknown",
                "cancellation_confirmed": false,
                "safe_to_retry": false,
            })),
        },
        other => ActionOutput {
            status: "failed".to_owned(),
            session_id: session_id.to_string(),
            request_id: None,
            exit_code: None,
            summary: other.to_string(),
            approval_id: None,
            sha256: None,
            details: None,
        },
    }
}
