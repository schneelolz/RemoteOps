use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use remoteops_application::{ApplicationError, OperationResult};
use remoteops_domain::{
    AgentInstanceId, AgentRunMode, ApprovalId, Capability, CapabilityAvailability, CapabilitySet,
    ConnectionDescriptor, ConnectionState, EnvironmentProfile, EventSource, PermissionMode,
    RemoteOperation, RequestId, SessionId, SessionRole, ShellKind, TargetCapabilityStatus,
    TargetContext, TargetRuntimeFacts,
};
use remoteops_protocol::{
    ControlSource, ControllerControlMode, RemoteResponse, SessionControlState,
};
use serde_json::json;

use crate::{
    READONLY_DIAGNOSTIC_TOOLS, RunReadonlyCommandInput, RuntimeContext, ShellOption, TargetInput,
    TestPortInput, ToolBackend, ToolRuntime, ToolRuntimeError, action_output, connection_output,
    control_output, error_action_output, find_tool_descriptor, parse_session_id,
    required_shell_capability, supports_target_context, unsynced_control_mode_output,
};

struct FakeBackend {
    connections: Vec<ConnectionDescriptor>,
    control_states: Mutex<VecDeque<Result<SessionControlState, ApplicationError>>>,
    refresh_result: Mutex<Option<Result<TargetContext, ApplicationError>>>,
    refresh_calls: Mutex<usize>,
    execute_result: Mutex<Option<Result<OperationResult, ApplicationError>>>,
    executed_operations: Mutex<Vec<(SessionId, EventSource, RemoteOperation)>>,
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
fn metadata_catalog_lists_five_readonly_diagnostic_tools() {
    assert_eq!(READONLY_DIAGNOSTIC_TOOLS.len(), 5);
    for expected_name in [
        "list_connections",
        "get_target_info",
        "describe_host_capabilities",
        "run_readonly_command",
        "test_port",
    ] {
        let descriptor = find_tool_descriptor(expected_name)
            .unwrap_or_else(|| panic!("应包含工具元信息：{expected_name}"));
        assert!(descriptor.safety.read_only);
        assert!(!descriptor.safety.destructive);
        assert!(descriptor.safety.idempotent);
    }
    assert!(find_tool_descriptor("nonexistent_tool").is_none());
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
