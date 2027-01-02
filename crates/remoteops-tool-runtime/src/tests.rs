use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use remoteops_application::{ApplicationError, OperationResult};
use remoteops_domain::{
    AgentInstanceId, AgentRunMode, ApprovalId, Capability, CapabilityAvailability, CapabilitySet,
    ConnectionDescriptor, ConnectionState, EnvironmentProfile, EventSource, PermissionMode,
    RemoteOperation, RequestId, ServiceAction, SessionId, SessionRole, ShellKind,
    TargetCapabilityStatus, TargetContext, TargetRuntimeFacts,
};
use remoteops_protocol::{
    ControlBasis, ControlProof, ControlSource, ControllerControlMode, RemoteResponse,
    SessionControlState,
};
use serde_json::json;

use crate::{
    CONTROLLED_WRITE_TOOLS, ControlServiceInput, READONLY_DIAGNOSTIC_TOOLS, RemotePathInput,
    RunControlledCommandInput, RunReadonlyCommandInput, RuntimeContext, ServiceActionInput,
    ShellOption, TargetInput, TerminateProcessInput, TestPortInput, ToolBackend, ToolRuntime,
    ToolRuntimeError, WriteAuthorization, action_output, connection_output, control_output,
    error_action_output, find_controlled_write_tool_descriptor, find_readonly_tool_descriptor,
    find_tool_descriptor, parse_session_id, required_shell_capability, supports_target_context,
    unsynced_control_mode_output, validate_command_timeout_secs,
};

struct FakeBackend {
    connections: Vec<ConnectionDescriptor>,
    control_states: Mutex<VecDeque<Result<SessionControlState, ApplicationError>>>,
    refresh_result: Mutex<Option<Result<TargetContext, ApplicationError>>>,
    refresh_calls: Mutex<usize>,
    execute_result: Mutex<Option<Result<OperationResult, ApplicationError>>>,
    executed_operations: Mutex<Vec<(SessionId, EventSource, RemoteOperation)>>,
    executed_controlled: Mutex<Vec<(SessionId, EventSource, RemoteOperation, WriteAuthorization)>>,
}

impl FakeBackend {
    fn new(connections: Vec<ConnectionDescriptor>) -> Self {
        Self {
            connections,
            control_states: Mutex::new(VecDeque::new()),
            refresh_result: Mutex::new(None),
            refresh_calls: Mutex::new(0),
            execute_result: Mutex::new(None),
            executed_operations: Mutex::new(Vec::new()),
            executed_controlled: Mutex::new(Vec::new()),
        }
    }

    fn push_control_state(&self, result: Result<SessionControlState, ApplicationError>) {
        self.control_states.lock().unwrap().push_back(result);
    }

    fn set_refresh_result(&self, result: Result<TargetContext, ApplicationError>) {
        *self.refresh_result.lock().unwrap() = Some(result);
    }

    fn set_execute_result(&self, result: Result<OperationResult, ApplicationError>) {
        *self.execute_result.lock().unwrap() = Some(result);
    }

    fn refresh_call_count(&self) -> usize {
        *self.refresh_calls.lock().unwrap()
    }

    fn take_executed(&self) -> Vec<(SessionId, EventSource, RemoteOperation)> {
        std::mem::take(&mut *self.executed_operations.lock().unwrap())
    }

    fn take_controlled(
        &self,
    ) -> Vec<(SessionId, EventSource, RemoteOperation, WriteAuthorization)> {
        std::mem::take(&mut *self.executed_controlled.lock().unwrap())
    }
}

#[async_trait]
impl ToolBackend for FakeBackend {
    async fn list_connections(&self) -> Vec<ConnectionDescriptor> {
        self.connections.clone()
    }

    async fn query_control_state(
        &self,
        session_id: SessionId,
    ) -> Result<SessionControlState, ApplicationError> {
        let mut queue = self.control_states.lock().unwrap();
        if let Some(next) = queue.pop_front() {
            return next;
        }
        Ok(sample_control_state(
            session_id,
            ControllerControlMode::StepByStep,
            Some(ControlSource::Mcp),
            false,
        ))
    }

    async fn refresh_target_context(
        &self,
        _session_id: SessionId,
    ) -> Result<TargetContext, ApplicationError> {
        *self.refresh_calls.lock().unwrap() += 1;
        self.refresh_result
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| Err(ApplicationError::Transport("refresh failed".into())))
    }

    async fn execute_operation(
        &self,
        session_id: SessionId,
        source: EventSource,
        operation: RemoteOperation,
    ) -> Result<OperationResult, ApplicationError> {
        self.executed_operations
            .lock()
            .unwrap()
            .push((session_id, source, operation));
        self.execute_result
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| {
                Ok(OperationResult {
                    response: RemoteResponse {
                        request_id: RequestId::new(),
                        session_id,
                        exit_code: Some(0),
                        summary: "ok".into(),
                        error_code: None,
                        payload_base64: None,
                        sha256: None,
                        details: Some(json!({ "ok": true })),
                    },
                })
            })
    }

    async fn execute_controlled_operation(
        &self,
        session_id: SessionId,
        source: EventSource,
        operation: RemoteOperation,
        authorization: WriteAuthorization,
    ) -> Result<OperationResult, ApplicationError> {
        self.executed_controlled.lock().unwrap().push((
            session_id,
            source,
            operation,
            authorization,
        ));
        self.execute_result
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| {
                Ok(OperationResult {
                    response: RemoteResponse {
                        request_id: RequestId::new(),
                        session_id,
                        exit_code: Some(0),
                        summary: "controlled-ok".into(),
                        error_code: None,
                        payload_base64: None,
                        sha256: None,
                        details: Some(json!({ "ok": true })),
                    },
                })
            })
    }
}

fn sample_target_context(
    visual_status: CapabilityAvailability,
    reasons: Vec<String>,
) -> TargetContext {
    let observed_at = serde_json::from_str("\"2026-12-31T00:00:00Z\"").unwrap();
    TargetContext {
        product_id: "remoteops-agent".into(),
        name: "RemoteOps Agent".into(),
        version: "0.2.0".into(),
        run_mode: AgentRunMode::Interactive,
        facts: TargetRuntimeFacts {
            interactive_desktop: visual_status,
            source: "windows_session_probe".into(),
            process_session_id: Some(1),
            observed_at,
        },
        transfer_root: Some(r"C:\ProgramData\RemoteOps\transfer".into()),
        ssh_trust_cli: Some(r"C:\Program Files\RemoteOps\remoteops-agent.exe".into()),
        capabilities: vec![TargetCapabilityStatus {
            capability: "visual".into(),
            status: visual_status,
            reasons,
        }],
        ..TargetContext::default()
    }
}

fn sample_connection(protocol_version: u16, state: ConnectionState) -> ConnectionDescriptor {
    let environment = EnvironmentProfile {
        protocol_version,
        ..EnvironmentProfile::default()
    };
    ConnectionDescriptor {
        session_id: SessionId::new(),
        agent_instance_id: AgentInstanceId::new(),
        display_index: 1,
        alias: Some("门店收银机".into()),
        hostname: "POS-01".into(),
        mac_address: Some("00:11:22:33:44:55".into()),
        operating_system: "windows".into(),
        environment,
        credential_encryption_public_key: String::new(),
        credential_encryption_key_id: String::new(),
        capabilities: CapabilitySet::new([
            Capability::Cmd,
            Capability::WindowsPowerShell,
            Capability::Visual,
        ]),
        role: SessionRole::AiReadOnly,
        permission_mode: PermissionMode::ReadOnly,
        state,
        updated_at: TargetRuntimeFacts::default().observed_at,
        target_context: Some(sample_target_context(
            CapabilityAvailability::Available,
            Vec::new(),
        )),
    }
}

fn sample_control_state(
    session_id: SessionId,
    mode: ControllerControlMode,
    source: Option<ControlSource>,
    initialization_pending: bool,
) -> SessionControlState {
    SessionControlState {
        session_id,
        agent_generation: 1,
        controller_id: remoteops_domain::ControllerInstanceId::new(),
        controller_generation: 1,
        revision: 7,
        mode,
        source,
        expires_at: None,
        initialization_pending,
    }
}

#[test]
fn metadata_catalog_lists_readonly_and_controlled_write_tools_separately() {
    assert_eq!(READONLY_DIAGNOSTIC_TOOLS.len(), 8);
    for expected_name in [
        "list_connections",
        "get_target_info",
        "describe_host_capabilities",
        "run_readonly_command",
        "test_port",
        "list_processes",
        "list_services",
        "get_file_metadata",
    ] {
        let descriptor = find_readonly_tool_descriptor(expected_name)
            .unwrap_or_else(|| panic!("应包含只读工具元信息：{expected_name}"));
        assert!(descriptor.safety.read_only);
        assert!(!descriptor.safety.destructive);
        assert!(descriptor.safety.idempotent);
        assert_eq!(find_tool_descriptor(expected_name), Some(descriptor));
        assert!(find_controlled_write_tool_descriptor(expected_name).is_none());
    }

    assert_eq!(CONTROLLED_WRITE_TOOLS.len(), 3);
    for expected_write in ["run_command", "control_service", "terminate_process"] {
        let descriptor = find_controlled_write_tool_descriptor(expected_write)
            .unwrap_or_else(|| panic!("应包含受控写工具元信息：{expected_write}"));
        assert!(!descriptor.safety.read_only);
        assert!(descriptor.safety.destructive);
        assert!(!descriptor.safety.idempotent);
        assert_eq!(find_tool_descriptor(expected_write), Some(descriptor));
        assert!(find_readonly_tool_descriptor(expected_write).is_none());
    }

    // 坚决不迁入的高危/持久壳/GUI 工具不得出现在任何清单中。
    for forbidden in [
        "open_shell",
        "close_shell",
        "power_control",
        "delete_file",
        "move_file",
        "observe_window",
        "type_text",
        "send_input",
        "nonexistent_tool",
    ] {
        assert!(find_tool_descriptor(forbidden).is_none());
    }
}

#[test]
fn write_authorization_debug_redacts_approval_id() {
    let approval_id = ApprovalId::new();
    let auth = WriteAuthorization {
        approval_id: Some(approval_id),
        proof: None,
    };
    let rendered = format!("{auth:?}");
    assert!(rendered.contains("[REDACTED]"));
    assert!(!rendered.contains(&approval_id.to_string()));

    let empty = WriteAuthorization::default();
    assert!(format!("{empty:?}").contains("approval_id: None"));
}

#[test]
fn parse_session_id_validates_uuid_format() {
    let session = SessionId::new();
    let parsed = parse_session_id(&session.to_string()).expect("合法 UUID 应解析成功");
    assert_eq!(parsed, session);

    let err = parse_session_id("not-a-valid-session-id").expect_err("非法输入必须被拒绝");
    assert!(matches!(err, ToolRuntimeError::InvalidSessionId(_)));
    assert_ne!(err.to_string(), "");
}

#[test]
fn required_shell_capability_maps_all_variants() {
    assert_eq!(required_shell_capability(ShellKind::Cmd), Capability::Cmd);
    assert_eq!(
        required_shell_capability(ShellKind::System),
        Capability::Cmd
    );
    assert_eq!(
        required_shell_capability(ShellKind::WindowsPowerShell),
        Capability::WindowsPowerShell
    );
    assert_eq!(
        required_shell_capability(ShellKind::PowerShell),
        Capability::PowerShell
    );
    assert_eq!(ShellKind::from(ShellOption::Cmd), ShellKind::Cmd);
    assert_eq!(
        ShellKind::from(ShellOption::WindowsPowerShell),
        ShellKind::WindowsPowerShell
    );
    assert_eq!(
        ShellKind::from(ShellOption::PowerShell),
        ShellKind::PowerShell
    );
    assert_eq!(ShellKind::from(ShellOption::System), ShellKind::System);
}

#[test]
fn control_output_covers_all_modes_sources_and_unsynced_fallback() {
    let session = SessionId::new();

    let full_mcp = control_output(&sample_control_state(
        session,
        ControllerControlMode::FullAccess,
        Some(ControlSource::Mcp),
        false,
    ));
    assert_eq!(full_mcp.mode, "full_access");
    assert_eq!(full_mcp.source.as_deref(), Some("mcp"));
    assert_eq!(full_mcp.idle_timeout_seconds, Some(3600));
    assert_eq!(full_mcp.sync_status, "synced");

    let full_local_default = control_output(&sample_control_state(
        session,
        ControllerControlMode::FullAccess,
        Some(ControlSource::LocalDefault),
        false,
    ));
    assert_eq!(full_local_default.source.as_deref(), Some("local_default"));
    assert_eq!(full_local_default.idle_timeout_seconds, None);
    assert!(full_local_default.message.contains("现场默认完全控制"));

    let pending = control_output(&sample_control_state(
        session,
        ControllerControlMode::StepByStep,
        None,
        true,
    ));
    assert_eq!(pending.sync_status, "initializing");

    let expired = control_output(&sample_control_state(
        session,
        ControllerControlMode::Expired,
        Some(ControlSource::Local),
        false,
    ));
    assert_eq!(expired.mode, "step_by_step");
    assert!(expired.message.contains("已过期"));

    let unsynced = unsynced_control_mode_output(
        session,
        &ApplicationError::Transport("relay disconnected".into()),
    );
    assert_eq!(unsynced.mode, "unsynced");
    assert_eq!(unsynced.sync_status, "failed");
    assert!(unsynced.message.contains("控制模式未同步"));
}

#[test]
fn connection_output_handles_legacy_offline_and_visual_states() {
    let mut legacy = sample_connection(17, ConnectionState::Online);
    assert!(!supports_target_context(&legacy));
    let legacy_out = connection_output(legacy.clone());
    assert_eq!(legacy_out.target_context_status, "unknown");
    assert_eq!(legacy_out.agent_transfer_root, None);
    assert_eq!(legacy_out.agent_transfer_root_status, "unknown");
    assert_eq!(legacy_out.visual_status, "unavailable");
    assert!(!legacy_out.capabilities.iter().any(|item| item == "visual"));

    legacy.environment.protocol_version = 18;
    legacy.state = ConnectionState::Offline;
    assert!(supports_target_context(&legacy));
    let offline_out = connection_output(legacy);
    assert_eq!(offline_out.agent_transfer_root, None);
    assert_eq!(offline_out.agent_transfer_root_status, "stale");
    assert!(offline_out.target_context.get("transfer_root").is_none());

    let mut pending = sample_connection(18, ConnectionState::Online);
    pending.target_context = Some(sample_target_context(
        CapabilityAvailability::Unavailable,
        vec!["visual_probe_pending".into()],
    ));
    let pending_out = connection_output(pending);
    assert_eq!(pending_out.visual_status, "initializing");
    assert!(!pending_out.capabilities.iter().any(|item| item == "visual"));

    let ready = sample_connection(18, ConnectionState::Online);
    let ready_out = connection_output(ready);
    assert_eq!(ready_out.visual_status, "ready");
    assert_eq!(ready_out.agent_transfer_root_status, "reported");
    assert!(ready_out.capabilities.iter().any(|item| item == "visual"));
}

#[test]
fn action_output_and_error_action_output_preserve_status_and_timeout_contract() {
    let session = SessionId::new();
    let request_id = RequestId::new();

    let unknown = action_output(
        session,
        OperationResult {
            response: RemoteResponse {
                request_id,
                session_id: session,
                exit_code: None,
                summary: "result uncertain".into(),
                error_code: Some("result_unknown".into()),
                payload_base64: None,
                sha256: None,
                details: None,
            },
        },
    );
    assert_eq!(unknown.status, "unknown");
    assert_eq!(unknown.details, Some(json!({ "code": "result_unknown" })));

    let approval_id = ApprovalId::new();
    let approval = error_action_output(
        session,
        ApplicationError::ApprovalRequired {
            approval_id,
            reason: "需要审批".into(),
        },
    );
    assert_eq!(approval.status, "approval_required");
    assert_eq!(approval.approval_id, Some(approval_id.to_string()));

    let timed_out =
        error_action_output(session, ApplicationError::OperationTimedOut { request_id });
    assert_eq!(timed_out.status, "unknown");
    assert_eq!(timed_out.request_id, Some(request_id.to_string()));
    assert_eq!(
        timed_out
            .details
            .as_ref()
            .and_then(|d| d.get("safe_to_retry")),
        Some(&json!(false))
    );
}

#[tokio::test]
async fn list_connections_polls_pending_control_state_and_populates_context() {
    let conn = sample_connection(18, ConnectionState::Online);
    let session_id = conn.session_id;
    let backend = FakeBackend::new(vec![conn]);
    backend.push_control_state(Ok(sample_control_state(
        session_id,
        ControllerControlMode::StepByStep,
        None,
        true,
    )));
    backend.push_control_state(Ok(sample_control_state(
        session_id,
        ControllerControlMode::FullAccess,
        Some(ControlSource::LocalDefault),
        false,
    )));

    let runtime = ToolRuntime::new(
        backend,
        RuntimeContext::new(r"C:\transfer-root").with_update_notice(Some("请升级至新版本".into())),
    )
    .with_control_state_polling(Duration::from_millis(200), Duration::from_millis(5));

    let output = runtime.list_connections().await.expect("应成功列出连接");
    assert_eq!(output.mcp_update_notice.as_deref(), Some("请升级至新版本"));
    assert_eq!(output.connections.len(), 1);
    let item = &output.connections[0];
    assert_eq!(item.transfer_root, r"C:\transfer-root");
    assert_eq!(item.local_transfer_root, r"C:\transfer-root");
    assert_eq!(item.control_mode, "full_access");
    assert_eq!(item.control_source.as_deref(), Some("local_default"));
    assert_eq!(item.control_sync_status, "synced");
    assert!(item.control_message.is_some());
    assert_eq!(item.mcp_update_notice.as_deref(), Some("请升级至新版本"));
}

#[tokio::test]
async fn get_target_info_refreshes_live_context_and_marks_stale_on_refresh_failure() {
    let conn = sample_connection(18, ConnectionState::Online);
    let session_id = conn.session_id;
    let backend = FakeBackend::new(vec![conn]);
    backend.set_refresh_result(Err(ApplicationError::Transport("timeout".into())));

    let runtime = ToolRuntime::new(&backend, RuntimeContext::new(r"D:\local-exchange"));
    let output = runtime
        .get_target_info(TargetInput {
            session_id: session_id.to_string(),
        })
        .await
        .expect("刷新失败应降级为 stale 而非报错");

    assert_eq!(backend.refresh_call_count(), 1);
    assert_eq!(output.target_context_status, "stale");
    assert_eq!(output.agent_transfer_root_status, "stale");
    assert_eq!(output.agent_transfer_root, None);
    assert_eq!(output.ssh_trust_cli, None);
    assert_eq!(output.visual_status, "unavailable");
    assert_eq!(output.transfer_root, r"D:\local-exchange");
    assert_eq!(output.local_transfer_root, r"D:\local-exchange");
    assert_eq!(output.control_message, None);
    assert_eq!(output.mcp_update_notice, None);

    let err = runtime
        .get_target_info(TargetInput {
            session_id: SessionId::new().to_string(),
        })
        .await
        .expect_err("未知 session_id 应返回 SessionNotFound");
    assert!(matches!(err, ToolRuntimeError::SessionNotFound));
    assert_eq!(err.to_string(), "未找到 session_id");
}

#[tokio::test]
async fn get_target_info_skips_refresh_when_offline_or_legacy_protocol() {
    let offline = sample_connection(18, ConnectionState::Offline);
    let offline_id = offline.session_id;
    let backend = FakeBackend::new(vec![offline]);
    let runtime = ToolRuntime::new(&backend, RuntimeContext::default());

    let output = runtime
        .get_target_info(TargetInput {
            session_id: offline_id.to_string(),
        })
        .await
        .expect("离线连接应返回缓存摘要");
    assert_eq!(backend.refresh_call_count(), 0);
    assert_eq!(output.state, "offline");
    assert_eq!(output.agent_transfer_root_status, "stale");
}

#[tokio::test]
async fn describe_host_capabilities_maps_backend_error_into_structured_action_output() {
    let conn = sample_connection(18, ConnectionState::Online);
    let session_id = conn.session_id;
    let backend = FakeBackend::new(vec![conn]);
    let request_id = RequestId::new();
    backend.set_execute_result(Err(ApplicationError::OperationTimedOut { request_id }));

    let runtime = ToolRuntime::new(&backend, RuntimeContext::default());
    let output = runtime
        .describe_host_capabilities(TargetInput {
            session_id: session_id.to_string(),
        })
        .await
        .expect("后端错误应保留 execute_simple 语义，转为结构化 ActionOutput");

    assert_eq!(output.status, "unknown");
    assert_eq!(output.request_id, Some(request_id.to_string()));
    let executed = backend.take_executed();
    assert_eq!(executed.len(), 1);
    assert!(matches!(
        executed[0].2,
        RemoteOperation::DescribeHostCapabilities
    ));
}

#[tokio::test]
async fn run_readonly_command_enforces_shell_capability_and_readonly_flag() {
    let conn = sample_connection(18, ConnectionState::Online);
    let session_id = conn.session_id;
    let backend = FakeBackend::new(vec![conn]);
    let runtime = ToolRuntime::new(&backend, RuntimeContext::default());

    // 连接中只有 Cmd 与 WindowsPowerShell，没有 PowerShell 7。
    let unsupported = runtime
        .run_readonly_command(RunReadonlyCommandInput {
            session_id: session_id.to_string(),
            shell: ShellOption::PowerShell,
            command: "Get-Date".into(),
        })
        .await
        .expect_err("目标不支持 PowerShell 7 时必须拦截");
    assert!(matches!(
        unsupported,
        ToolRuntimeError::UnsupportedShell(ShellKind::PowerShell)
    ));
    assert_eq!(unsupported.to_string(), "目标不支持 PowerShell");
    assert_eq!(backend.take_executed().len(), 0);

    let output = runtime
        .run_readonly_command(RunReadonlyCommandInput {
            session_id: session_id.to_string(),
            shell: ShellOption::WindowsPowerShell,
            command: "Get-Date".into(),
        })
        .await
        .expect("受支持的只读命令应放行执行");
    assert_eq!(output.status, "completed");

    let executed = backend.take_executed();
    assert_eq!(executed.len(), 1);
    assert_eq!(executed[0].0, session_id);
    assert_eq!(executed[0].1, EventSource::Ai);
    match &executed[0].2 {
        RemoteOperation::RunCommand {
            shell,
            command,
            readonly,
            timeout_secs,
        } => {
            assert_eq!(*shell, ShellKind::WindowsPowerShell);
            assert_eq!(command, "Get-Date");
            assert!(*readonly, "run_readonly_command 必须始终保持 readonly=true");
            assert_eq!(*timeout_secs, None);
        }
        other => panic!("预期 RunCommand，实际得到 {other:?}"),
    }
}

#[tokio::test]
async fn test_port_forwards_target_host_and_port_and_propagates_errors() {
    let conn = sample_connection(18, ConnectionState::Online);
    let session_id = conn.session_id;
    let backend = FakeBackend::new(vec![conn]);
    let runtime = ToolRuntime::new(&backend, RuntimeContext::default());

    let output = runtime
        .test_port(TestPortInput {
            session_id: session_id.to_string(),
            host: "127.0.0.1".into(),
            port: 5432,
        })
        .await
        .expect("端口探测应成功返回 ActionOutput");
    assert_eq!(output.status, "completed");

    let executed = backend.take_executed();
    assert_eq!(executed.len(), 1);
    match &executed[0].2 {
        RemoteOperation::TestPort { host, port } => {
            assert_eq!(host, "127.0.0.1");
            assert_eq!(*port, 5432);
        }
        other => panic!("预期 TestPort，实际得到 {other:?}"),
    }

    backend.set_execute_result(Err(ApplicationError::PolicyDenied("禁止探测".into())));
    let err = runtime
        .test_port(TestPortInput {
            session_id: session_id.to_string(),
            host: "10.0.0.1".into(),
            port: 22,
        })
        .await
        .expect_err("test_port 后端错误应透传");
    assert!(err.to_string().contains("禁止探测"));
}

#[tokio::test]
async fn dynamic_invoke_dispatches_tools_and_rejects_invalid_calls() {
    let conn = sample_connection(18, ConnectionState::Online);
    let session_id = conn.session_id;
    let backend = FakeBackend::new(vec![conn]);
    let runtime = ToolRuntime::new(&backend, RuntimeContext::new(r"C:\exchange"));

    let listed = runtime
        .invoke("list_connections", json!({}))
        .await
        .expect("空对象应成功调用 list_connections");
    assert_eq!(listed["connections"].as_array().unwrap().len(), 1);

    let listed_null = runtime
        .invoke("list_connections", serde_json::Value::Null)
        .await
        .expect("null 也应兼容调用 list_connections");
    assert_eq!(listed_null["connections"].as_array().unwrap().len(), 1);

    let extra_arg = runtime
        .invoke("list_connections", json!({ "unexpected": true }))
        .await
        .expect_err("list_connections 不应接受多余参数");
    assert!(matches!(extra_arg, ToolRuntimeError::InvalidArguments(_)));

    let port_res = runtime
        .invoke(
            "test_port",
            json!({
                "session_id": session_id.to_string(),
                "host": "localhost",
                "port": 443
            }),
        )
        .await
        .expect("动态调用 test_port 应成功");
    assert_eq!(port_res["status"], "completed");

    let unknown = runtime
        .invoke("delete_everything", json!({}))
        .await
        .expect_err("未注册工具必须返回 UnknownTool");
    assert!(matches!(unknown, ToolRuntimeError::UnknownTool(_)));

    let bad_args = runtime
        .invoke("test_port", json!({ "session_id": session_id.to_string() }))
        .await
        .expect_err("缺少必填字段应返回 InvalidArguments");
    assert!(matches!(bad_args, ToolRuntimeError::InvalidArguments(_)));

    // 尝试通过只读 invoke 调用受控写工具必须返回 AuthorizationRequired。
    for write_tool in ["run_command", "control_service", "terminate_process"] {
        let err = runtime
            .invoke(write_tool, json!({ "session_id": session_id.to_string() }))
            .await
            .expect_err("只读动态入口绝不允许调用受控写工具");
        assert!(matches!(err, ToolRuntimeError::AuthorizationRequired(_)));
    }
}

#[tokio::test]
async fn new_readonly_reconciliation_tools_forward_operations_and_validate_inputs() {
    let conn = sample_connection(18, ConnectionState::Online);
    let session_id = conn.session_id;
    let backend = FakeBackend::new(vec![conn]);
    let runtime = ToolRuntime::new(&backend, RuntimeContext::default());

    let procs = runtime
        .list_processes(TargetInput {
            session_id: session_id.to_string(),
        })
        .await
        .expect("list_processes 应成功");
    assert_eq!(procs.status, "completed");

    let svcs = runtime
        .list_services(TargetInput {
            session_id: session_id.to_string(),
        })
        .await
        .expect("list_services 应成功");
    assert_eq!(svcs.status, "completed");

    let meta = runtime
        .get_file_metadata(RemotePathInput {
            session_id: session_id.to_string(),
            remote_path: "logs/app.log".into(),
        })
        .await
        .expect("get_file_metadata 应成功");
    assert_eq!(meta.status, "completed");

    let empty_path_err = runtime
        .get_file_metadata(RemotePathInput {
            session_id: session_id.to_string(),
            remote_path: "   ".into(),
        })
        .await
        .expect_err("空白 remote_path 必须被拒绝");
    assert!(matches!(
        empty_path_err,
        ToolRuntimeError::InvalidArguments(_)
    ));

    let executed = backend.take_executed();
    assert_eq!(executed.len(), 3);
    assert!(matches!(executed[0].2, RemoteOperation::ListProcesses));
    assert!(matches!(executed[1].2, RemoteOperation::ListServices));
    assert!(matches!(
        &executed[2].2,
        RemoteOperation::GetFileMetadata {
            remote_path,
            include_sha256: true
        } if remote_path == "logs/app.log"
    ));

    // 动态只读入口同样支持 3 个新增只读核对工具。
    let via_invoke = runtime
        .invoke(
            "list_services",
            json!({ "session_id": session_id.to_string() }),
        )
        .await
        .expect("invoke(list_services) 应成功");
    assert_eq!(via_invoke["status"], "completed");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn controlled_write_tools_validate_inputs_reject_shell_id_and_forward_authorization() {
    let conn = sample_connection(18, ConnectionState::Online);
    let session_id = conn.session_id;
    let backend = FakeBackend::new(vec![conn]);
    let runtime = ToolRuntime::new(&backend, RuntimeContext::default());

    let state = sample_control_state(
        session_id,
        ControllerControlMode::StepByStep,
        Some(ControlSource::Mcp),
        false,
    );
    let single_auth = WriteAuthorization {
        approval_id: None,
        proof: Some(ControlProof {
            state: state.clone(),
            basis: ControlBasis::SingleApproval,
        }),
    };

    // 1. run_command 显式拒绝持久 shell_id、空命令、缺失 shell、非法超时与不支持的 Shell。
    let shell_id_err = runtime
        .run_command(
            RunControlledCommandInput {
                session_id: session_id.to_string(),
                shell_id: Some("persistent-shell-01".into()),
                shell: Some(ShellOption::Cmd),
                command: "echo hi".into(),
                timeout_secs: Some(30),
            },
            single_auth.clone(),
        )
        .await
        .expect_err("携带持久 shell_id 必须硬拒绝");
    assert!(matches!(
        shell_id_err,
        ToolRuntimeError::InvalidArguments(_)
    ));

    let empty_cmd_err = runtime
        .run_command(
            RunControlledCommandInput {
                session_id: session_id.to_string(),
                shell_id: None,
                shell: Some(ShellOption::Cmd),
                command: "   ".into(),
                timeout_secs: None,
            },
            single_auth.clone(),
        )
        .await
        .expect_err("空白命令必须拒绝");
    assert!(matches!(
        empty_cmd_err,
        ToolRuntimeError::InvalidArguments(_)
    ));

    let bad_timeout_err = runtime
        .run_command(
            RunControlledCommandInput {
                session_id: session_id.to_string(),
                shell_id: None,
                shell: Some(ShellOption::Cmd),
                command: "echo ok".into(),
                timeout_secs: Some(601),
            },
            single_auth.clone(),
        )
        .await
        .expect_err("超范围超时必须拒绝");
    assert!(matches!(
        bad_timeout_err,
        ToolRuntimeError::InvalidArguments(_)
    ));
    assert!(validate_command_timeout_secs(Some(0)).is_err());
    assert_eq!(validate_command_timeout_secs(Some(120)), Ok(Some(120)));

    let cmd_ok = runtime
        .run_command(
            RunControlledCommandInput {
                session_id: session_id.to_string(),
                shell_id: None,
                shell: Some(ShellOption::WindowsPowerShell),
                command: "Restart-Service -Name DemoSvc".into(),
                timeout_secs: Some(45),
            },
            single_auth.clone(),
        )
        .await
        .expect("合法一次性 run_command 应成功");
    assert_eq!(cmd_ok.status, "completed");

    // 2. control_service 拒绝空服务名与非法动作，放行合法白名单动作并透传外部审批凭证。
    let empty_svc_err = runtime
        .control_service(
            ControlServiceInput {
                session_id: session_id.to_string(),
                service_name: " ".into(),
                action: ServiceActionInput::Restart,
            },
            single_auth.clone(),
        )
        .await
        .expect_err("空服务名必须拒绝");
    assert!(matches!(
        empty_svc_err,
        ToolRuntimeError::InvalidArguments(_)
    ));

    let bad_action_err = runtime
        .invoke_controlled(
            "control_service",
            json!({
                "session_id": session_id.to_string(),
                "service_name": "Spooler",
                "action": "delete"
            }),
            single_auth.clone(),
        )
        .await
        .expect_err("非白名单服务动作必须拒绝");
    assert!(matches!(
        bad_action_err,
        ToolRuntimeError::InvalidArguments(_)
    ));

    let ext_approval_id = ApprovalId::new();
    let ext_auth = WriteAuthorization {
        approval_id: Some(ext_approval_id),
        proof: Some(ControlProof {
            state,
            basis: ControlBasis::ExternalApproval,
        }),
    };
    let svc_ok = runtime
        .control_service(
            ControlServiceInput {
                session_id: session_id.to_string(),
                service_name: "Spooler".into(),
                action: ServiceActionInput::Restart,
            },
            ext_auth.clone(),
        )
        .await
        .expect("合法 control_service 应成功");
    assert_eq!(svc_ok.status, "completed");

    // 3. terminate_process 拒绝 pid=0，放行合法 PID。
    let pid_zero_err = runtime
        .terminate_process(
            TerminateProcessInput {
                session_id: session_id.to_string(),
                process_id: 0,
            },
            single_auth.clone(),
        )
        .await
        .expect_err("PID=0 必须拒绝");
    assert!(matches!(
        pid_zero_err,
        ToolRuntimeError::InvalidArguments(_)
    ));

    let term_ok = runtime
        .invoke_controlled(
            "terminate_process",
            json!({
                "session_id": session_id.to_string(),
                "process_id": 4242
            }),
            single_auth.clone(),
        )
        .await
        .expect("合法 terminate_process 应成功");
    assert_eq!(term_ok["status"], "completed");

    // 4. 非受控写工具在 invoke_controlled 中必须返回 UnknownTool。
    let power_err = runtime
        .invoke_controlled(
            "power_control",
            json!({ "session_id": session_id.to_string(), "action": "restart" }),
            single_auth.clone(),
        )
        .await
        .expect_err("未迁入工具必须被 invoke_controlled 拒绝");
    assert!(matches!(power_err, ToolRuntimeError::UnknownTool(_)));

    let controlled = backend.take_controlled();
    assert_eq!(controlled.len(), 3);
    assert!(matches!(
        &controlled[0].2,
        RemoteOperation::RunCommand {
            shell: ShellKind::WindowsPowerShell,
            command,
            readonly: false,
            timeout_secs: Some(45)
        } if command == "Restart-Service -Name DemoSvc"
    ));
    assert_eq!(controlled[0].3, single_auth);
    assert!(matches!(
        &controlled[1].2,
        RemoteOperation::ControlService {
            service_name,
            action: ServiceAction::Restart
        } if service_name == "Spooler"
    ));
    assert_eq!(controlled[1].3, ext_auth);
    assert!(matches!(
        &controlled[2].2,
        RemoteOperation::TerminateProcess { process_id: 4242 }
    ));
}

#[cfg(feature = "json-schema")]
#[test]
fn json_schema_preserves_object_properties_and_legacy_titles() {
    let action_schema = serde_json::to_value(schemars::schema_for!(crate::ActionOutput)).unwrap();
    assert_eq!(action_schema["type"], "object");
    assert_eq!(action_schema["properties"]["details"], json!({}));

    let conn_schema = serde_json::to_value(schemars::schema_for!(crate::ConnectionOutput)).unwrap();
    assert_eq!(conn_schema["properties"]["environment"], json!({}));
    assert!(conn_schema["properties"]["target_context"].is_object());

    let cmd_schema = serde_json::to_value(schemars::schema_for!(RunReadonlyCommandInput)).unwrap();
    assert_eq!(
        cmd_schema["$defs"]["McpShell"]["enum"],
        json!(["cmd", "windows_power_shell", "power_shell", "system"])
    );

    let port_schema = serde_json::to_value(schemars::schema_for!(TestPortInput)).unwrap();
    assert_eq!(port_schema["title"], "PortInput");
}
