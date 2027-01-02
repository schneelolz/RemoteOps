//! 协议无关的高层工具运行时实现与首批 5 个纯只读诊断工具。

use std::time::Duration;

use remoteops_application::ApplicationError;
use remoteops_domain::{
    CapabilityAvailability, ConnectionState, EventSource, RemoteOperation, SessionId, ShellKind,
};
use remoteops_protocol::SessionControlState;

use crate::{
    ActionOutput, ConnectionOutput, ConnectionsOutput, ControlModeOutput, ControlServiceInput,
    RemotePathInput, RunControlledCommandInput, RunReadonlyCommandInput, RuntimeContext,
    TargetInput, TerminateProcessInput, TestPortInput, ToolBackend, ToolRuntimeError,
    WriteAuthorization, action_output, connection_output, control_output, error_action_output,
    find_controlled_write_tool_descriptor, parse_session_id, required_shell_capability,
    supports_target_context, unsynced_control_mode_output, validate_command_timeout_secs,
};

/// 控制状态初始化轮询默认最长等待时长（与原 MCP 行为一致）。
pub const DEFAULT_CONTROL_STATE_SETTLE_TIMEOUT: Duration = Duration::from_secs(3);

/// 控制状态初始化轮询默认重试间隔（与原 MCP 行为一致）。
pub const DEFAULT_CONTROL_STATE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// 协议无关的高层工具运行时。
pub struct ToolRuntime<B> {
    backend: B,
    context: RuntimeContext,
    control_state_settle_timeout: Duration,
    control_state_poll_interval: Duration,
}

impl<B: ToolBackend> ToolRuntime<B> {
    /// 使用指定后端与运行时上下文创建工具运行时实例。
    #[must_use]
    pub const fn new(backend: B, context: RuntimeContext) -> Self {
        Self {
            backend,
            context,
            control_state_settle_timeout: DEFAULT_CONTROL_STATE_SETTLE_TIMEOUT,
            control_state_poll_interval: DEFAULT_CONTROL_STATE_POLL_INTERVAL,
        }
    }

    /// 自定义控制状态初始化轮询超时与间隔（主要用于测试或特定宿主调优）。
    #[must_use]
    pub const fn with_control_state_polling(
        mut self,
        timeout: Duration,
        interval: Duration,
    ) -> Self {
        self.control_state_settle_timeout = timeout;
        self.control_state_poll_interval = interval;
        self
    }

    /// 查询已稳定的控制状态快照；若现场仍处于初始化阶段则在超时窗口内短暂轮询。
    ///
    /// # Errors
    ///
    /// 当后端查询控制状态失败时返回底层 [`ApplicationError`]。
    pub async fn query_settled_control_state(
        &self,
        session_id: SessionId,
    ) -> Result<SessionControlState, ApplicationError> {
        let deadline = tokio::time::Instant::now() + self.control_state_settle_timeout;
        loop {
            let state = self.backend.query_control_state(session_id).await?;
            if state.initialization_pending && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(self.control_state_poll_interval).await;
                continue;
            }
            return Ok(state);
        }
    }

    /// 查询指定会话的控制模式输出；查询失败时安全降级为 `unsynced`。
    pub async fn control_mode_output(&self, session_id: SessionId) -> ControlModeOutput {
        match self.query_settled_control_state(session_id).await {
            Ok(state) => control_output(&state),
            Err(error) => unsynced_control_mode_output(session_id, &error),
        }
    }

    /// 校验指定连接是否存在以及目标是否声明支持请求的 Shell 能力。
    ///
    /// # Errors
    ///
    /// 当连接不存在时返回 [`ToolRuntimeError::SessionNotFound`]；
    /// 当目标未声明对应 Shell 能力时返回 [`ToolRuntimeError::UnsupportedShell`]。
    pub async fn ensure_shell_capability(
        &self,
        session_id: SessionId,
        shell: ShellKind,
    ) -> Result<(), ToolRuntimeError> {
        let connection = self
            .backend
            .list_connections()
            .await
            .into_iter()
            .find(|connection| connection.session_id == session_id)
            .ok_or(ToolRuntimeError::SessionNotFound)?;
        let capability = required_shell_capability(shell);
        if !connection.capabilities.contains(capability) {
            return Err(ToolRuntimeError::UnsupportedShell(shell));
        }
        Ok(())
    }

    /// 列出所有已配对连接及其不可变 `session_id`、本机交换目录与控制状态。
    ///
    /// # Errors
    ///
    /// 当后端返回的 `session_id` 无法通过校验时返回 [`ToolRuntimeError::InvalidSessionId`]。
    pub async fn list_connections(&self) -> Result<ConnectionsOutput, ToolRuntimeError> {
        let mcp_update_notice = self.context.mcp_update_notice.clone();
        let transfer_root = self.context.transfer_root.display().to_string();
        let mut connections = Vec::new();
        for connection in self.backend.list_connections().await {
            let mut output = connection_output(connection);
            output.transfer_root.clone_from(&transfer_root);
            output.local_transfer_root.clone_from(&transfer_root);
            let session_id = parse_session_id(&output.session_id)?;
            let state = self.control_mode_output(session_id).await;
            output.control_mode = state.mode;
            output.control_source = state.source;
            output.control_revision = state.revision;
            output.control_sync_status = state.sync_status;
            output.control_message = Some(state.message);
            output.mcp_update_notice.clone_from(&mcp_update_notice);
            connections.push(output);
        }
        Ok(ConnectionsOutput {
            connections,
            mcp_update_notice,
        })
    }

    /// 按精确 `session_id` 读取单个目标连接的主机、系统、实时上下文与控制状态。
    ///
    /// # Errors
    ///
    /// 当 `session_id` 格式无效或连接不存在时返回错误。
    pub async fn get_target_info(
        &self,
        input: TargetInput,
    ) -> Result<ConnectionOutput, ToolRuntimeError> {
        let session_id = parse_session_id(&input.session_id)?;
        let mut connection = self
            .backend
            .list_connections()
            .await
            .into_iter()
            .find(|connection| connection.session_id == session_id)
            .ok_or(ToolRuntimeError::SessionNotFound)?;
        // 运行事实通过专用只读操作刷新；信息查询不会创建或探测图形 Provider。
        let mut stale = false;
        if supports_target_context(&connection) && connection.state == ConnectionState::Online {
            if let Ok(context) = self.backend.refresh_target_context(session_id).await {
                connection.target_context = Some(context);
            } else {
                stale = true;
                if let Some(context) = connection.target_context.as_mut() {
                    context.facts.interactive_desktop = CapabilityAvailability::Unknown;
                    context.transfer_root = None;
                    context.ssh_trust_cli = None;
                    context.last_desktop_close = None;
                }
            }
        }
        let mut output = connection_output(connection);
        if stale {
            "stale".clone_into(&mut output.target_context_status);
            output.agent_transfer_root = None;
            output.ssh_trust_cli = None;
            "stale".clone_into(&mut output.agent_transfer_root_status);
            "unavailable".clone_into(&mut output.visual_status);
        }
        output.transfer_root = self.context.transfer_root.display().to_string();
        output.local_transfer_root.clone_from(&output.transfer_root);
        let control_state = self.control_mode_output(session_id).await;
        output.control_mode = control_state.mode;
        output.control_source = control_state.source;
        output.control_revision = control_state.revision;
        output.control_sync_status = control_state.sync_status;
        Ok(output)
    }

    /// 查询目标会话绑定的宿主业务提供方标识、实例及只读能力清单。
    ///
    /// 保留原有行为：参数 `session_id` 无效返回 `Err`，后端执行错误映射为结构化 `ActionOutput`。
    ///
    /// # Errors
    ///
    /// 当 `session_id` 格式无效时返回 [`ToolRuntimeError::InvalidSessionId`]。
    pub async fn describe_host_capabilities(
        &self,
        input: TargetInput,
    ) -> Result<ActionOutput, ToolRuntimeError> {
        let session_id = parse_session_id(&input.session_id)?;
        match self
            .backend
            .execute_operation(
                session_id,
                EventSource::Ai,
                RemoteOperation::DescribeHostCapabilities,
            )
            .await
        {
            Ok(result) => Ok(action_output(session_id, result)),
            Err(error) => Ok(error_action_output(session_id, error)),
        }
    }

    /// 在精确 `session_id` 上通过一次性 Shell 执行白名单中的单条只读查询命令。
    ///
    /// # Errors
    ///
    /// 当 `session_id` 无效、目标不存在、目标不支持所选 Shell 或后端执行失败时返回错误。
    pub async fn run_readonly_command(
        &self,
        input: RunReadonlyCommandInput,
    ) -> Result<ActionOutput, ToolRuntimeError> {
        let session_id = parse_session_id(&input.session_id)?;
        let shell: ShellKind = input.shell.into();
        self.ensure_shell_capability(session_id, shell).await?;
        let operation = RemoteOperation::RunCommand {
            shell,
            command: input.command,
            readonly: true,
            timeout_secs: None,
        };
        let result = self
            .backend
            .execute_operation(session_id, EventSource::Ai, operation)
            .await?;
        Ok(action_output(session_id, result))
    }

    /// 按精确 `session_id` 从现场 Agent 所在网络探测 TCP 端口连通性。
    ///
    /// # Errors
    ///
    /// 当 `session_id` 无效或后端执行失败时返回错误。
    pub async fn test_port(&self, input: TestPortInput) -> Result<ActionOutput, ToolRuntimeError> {
        let session_id = parse_session_id(&input.session_id)?;
        let result = self
            .backend
            .execute_operation(
                session_id,
                EventSource::Ai,
                RemoteOperation::TestPort {
                    host: input.host,
                    port: input.port,
                },
            )
            .await?;
        Ok(action_output(session_id, result))
    }

    /// 读取目标 Agent 当前进程列表（只读核对工具）。
    ///
    /// # Errors
    ///
    /// 当 `session_id` 无效或后端执行失败时返回错误。
    pub async fn list_processes(
        &self,
        input: TargetInput,
    ) -> Result<ActionOutput, ToolRuntimeError> {
        let session_id = parse_session_id(&input.session_id)?;
        let result = self
            .backend
            .execute_operation(session_id, EventSource::Ai, RemoteOperation::ListProcesses)
            .await?;
        Ok(action_output(session_id, result))
    }

    /// 读取目标主机 Windows Service 或平台服务列表（只读核对工具）。
    ///
    /// # Errors
    ///
    /// 当 `session_id` 无效或后端执行失败时返回错误。
    pub async fn list_services(
        &self,
        input: TargetInput,
    ) -> Result<ActionOutput, ToolRuntimeError> {
        let session_id = parse_session_id(&input.session_id)?;
        let result = self
            .backend
            .execute_operation(session_id, EventSource::Ai, RemoteOperation::ListServices)
            .await?;
        Ok(action_output(session_id, result))
    }

    /// 读取目标 Agent `transfer-root` 内普通文件的大小、修改时间和小文件 SHA-256（只读核对工具）。
    ///
    /// # Errors
    ///
    /// 当 `session_id` 无效、`remote_path` 为空或后端执行失败时返回错误。
    pub async fn get_file_metadata(
        &self,
        input: RemotePathInput,
    ) -> Result<ActionOutput, ToolRuntimeError> {
        let session_id = parse_session_id(&input.session_id)?;
        if input.remote_path.trim().is_empty() {
            return Err(ToolRuntimeError::InvalidArguments(
                "remote_path 不能为空".to_owned(),
            ));
        }
        let result = self
            .backend
            .execute_operation(
                session_id,
                EventSource::Ai,
                RemoteOperation::GetFileMetadata {
                    remote_path: input.remote_path,
                    include_sha256: true,
                },
            )
            .await?;
        Ok(action_output(session_id, result))
    }

    /// 在精确 `session_id` 上通过一次性 Shell 执行受控非只读命令。
    ///
    /// 共享无头入口强制校验：
    /// - 显式拒绝携带持久 `shell_id`；
    /// - `shell` 必须指定且目标 Agent 声明支持该 Shell 能力；
    /// - `command` 不得为空白；
    /// - `timeout_secs` 若提供必须在 `1..=600` 秒范围内。
    ///
    /// # Errors
    ///
    /// 当参数不合法、携带持久 `shell_id`、目标不支持该 Shell 或后端执行失败时返回错误。
    pub async fn run_command(
        &self,
        input: RunControlledCommandInput,
        authorization: WriteAuthorization,
    ) -> Result<ActionOutput, ToolRuntimeError> {
        let session_id = parse_session_id(&input.session_id)?;
        if input.shell_id.is_some() {
            return Err(ToolRuntimeError::InvalidArguments(
                "共享无头入口不支持持久 shell_id，请改用一次性 shell 参数".to_owned(),
            ));
        }
        let Some(shell_option) = input.shell else {
            return Err(ToolRuntimeError::InvalidArguments(
                "run_command 必须指定一次性 shell 类型".to_owned(),
            ));
        };
        if input.command.trim().is_empty() {
            return Err(ToolRuntimeError::InvalidArguments(
                "command 不能为空".to_owned(),
            ));
        }
        let timeout_secs = validate_command_timeout_secs(input.timeout_secs)
            .map_err(ToolRuntimeError::InvalidArguments)?;
        let shell: ShellKind = shell_option.into();
        self.ensure_shell_capability(session_id, shell).await?;
        let operation = RemoteOperation::RunCommand {
            shell,
            command: input.command,
            readonly: false,
            timeout_secs,
        };
        let result = self
            .backend
            .execute_controlled_operation(session_id, EventSource::Ai, operation, authorization)
            .await?;
        Ok(action_output(session_id, result))
    }

    /// 启动、停止或重启指定系统服务（受控高风险后台写工具）。
    ///
    /// # Errors
    ///
    /// 当 `session_id` 无效、`service_name` 为空或后端执行失败时返回错误。
    pub async fn control_service(
        &self,
        input: ControlServiceInput,
        authorization: WriteAuthorization,
    ) -> Result<ActionOutput, ToolRuntimeError> {
        let session_id = parse_session_id(&input.session_id)?;
        if input.service_name.trim().is_empty() {
            return Err(ToolRuntimeError::InvalidArguments(
                "service_name 不能为空".to_owned(),
            ));
        }
        let operation = RemoteOperation::ControlService {
            service_name: input.service_name,
            action: input.action.into(),
        };
        let result = self
            .backend
            .execute_controlled_operation(session_id, EventSource::Ai, operation, authorization)
            .await?;
        Ok(action_output(session_id, result))
    }

    /// 终止指定 PID 的进程树（受控高风险后台写工具）。
    ///
    /// # Errors
    ///
    /// 当 `session_id` 无效、`process_id == 0` 或后端执行失败时返回错误。
    pub async fn terminate_process(
        &self,
        input: TerminateProcessInput,
        authorization: WriteAuthorization,
    ) -> Result<ActionOutput, ToolRuntimeError> {
        let session_id = parse_session_id(&input.session_id)?;
        if input.process_id == 0 {
            return Err(ToolRuntimeError::InvalidArguments(
                "process_id 不能为 0".to_owned(),
            ));
        }
        let operation = RemoteOperation::TerminateProcess {
            process_id: input.process_id,
        };
        let result = self
            .backend
            .execute_controlled_operation(session_id, EventSource::Ai, operation, authorization)
            .await?;
        Ok(action_output(session_id, result))
    }

    /// 协议无关的统一只读动态分派入口，仅允许调用已注册的只读诊断/核对工具。
    ///
    /// 若调用方尝试通过此只读入口调用受控写工具，一律返回 [`ToolRuntimeError::AuthorizationRequired`]。
    ///
    /// # Errors
    ///
    /// 当工具名未注册、属于受控写工具、参数 JSON 反序列化失败或底层工具执行出错时返回 [`ToolRuntimeError`]。
    pub async fn invoke(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, ToolRuntimeError> {
        match tool_name {
            "list_connections" => {
                if !matches!(arguments, serde_json::Value::Null) {
                    let Some(object) = arguments.as_object() else {
                        return Err(ToolRuntimeError::InvalidArguments(
                            "list_connections 参数必须为空对象或 null".to_owned(),
                        ));
                    };
                    if !object.is_empty() {
                        return Err(ToolRuntimeError::InvalidArguments(
                            "list_connections 不接受任何参数".to_owned(),
                        ));
                    }
                }
                Ok(serde_json::to_value(self.list_connections().await?)?)
            }
            "get_target_info" => {
                let input: TargetInput = serde_json::from_value(arguments)
                    .map_err(|error| ToolRuntimeError::InvalidArguments(error.to_string()))?;
                Ok(serde_json::to_value(self.get_target_info(input).await?)?)
            }
            "describe_host_capabilities" => {
                let input: TargetInput = serde_json::from_value(arguments)
                    .map_err(|error| ToolRuntimeError::InvalidArguments(error.to_string()))?;
                Ok(serde_json::to_value(
                    self.describe_host_capabilities(input).await?,
                )?)
            }
            "run_readonly_command" => {
                let input: RunReadonlyCommandInput = serde_json::from_value(arguments)
                    .map_err(|error| ToolRuntimeError::InvalidArguments(error.to_string()))?;
                Ok(serde_json::to_value(
                    self.run_readonly_command(input).await?,
                )?)
            }
            "test_port" => {
                let input: TestPortInput = serde_json::from_value(arguments)
                    .map_err(|error| ToolRuntimeError::InvalidArguments(error.to_string()))?;
                Ok(serde_json::to_value(self.test_port(input).await?)?)
            }
            "list_processes" => {
                let input: TargetInput = serde_json::from_value(arguments)
                    .map_err(|error| ToolRuntimeError::InvalidArguments(error.to_string()))?;
                Ok(serde_json::to_value(self.list_processes(input).await?)?)
            }
            "list_services" => {
                let input: TargetInput = serde_json::from_value(arguments)
                    .map_err(|error| ToolRuntimeError::InvalidArguments(error.to_string()))?;
                Ok(serde_json::to_value(self.list_services(input).await?)?)
            }
            "get_file_metadata" => {
                let input: RemotePathInput = serde_json::from_value(arguments)
                    .map_err(|error| ToolRuntimeError::InvalidArguments(error.to_string()))?;
                Ok(serde_json::to_value(self.get_file_metadata(input).await?)?)
            }
            other if find_controlled_write_tool_descriptor(other).is_some() => {
                Err(ToolRuntimeError::AuthorizationRequired(other.to_owned()))
            }
            other => Err(ToolRuntimeError::UnknownTool(other.to_owned())),
        }
    }

    /// 协议无关的受控后台写工具动态分派入口，显式要求带外传入 [`WriteAuthorization`]。
    ///
    /// # Errors
    ///
    /// 当工具名不在受控写清单内、参数 JSON 校验失败或底层执行出错时返回 [`ToolRuntimeError`]。
    pub async fn invoke_controlled(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
        authorization: WriteAuthorization,
    ) -> Result<serde_json::Value, ToolRuntimeError> {
        match tool_name {
            "run_command" => {
                let input: RunControlledCommandInput = serde_json::from_value(arguments)
                    .map_err(|error| ToolRuntimeError::InvalidArguments(error.to_string()))?;
                Ok(serde_json::to_value(
                    self.run_command(input, authorization).await?,
                )?)
            }
            "control_service" => {
                let input: ControlServiceInput = serde_json::from_value(arguments)
                    .map_err(|error| ToolRuntimeError::InvalidArguments(error.to_string()))?;
                Ok(serde_json::to_value(
                    self.control_service(input, authorization).await?,
                )?)
            }
            "terminate_process" => {
                let input: TerminateProcessInput = serde_json::from_value(arguments)
                    .map_err(|error| ToolRuntimeError::InvalidArguments(error.to_string()))?;
                Ok(serde_json::to_value(
                    self.terminate_process(input, authorization).await?,
                )?)
            }
            other => Err(ToolRuntimeError::UnknownTool(other.to_owned())),
        }
    }
}
