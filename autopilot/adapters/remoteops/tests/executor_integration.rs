//! `RemoteOpsExecutor` 控制码校验、环回协议联调、故障注入与控制确认测试。

mod common;

use std::{sync::atomic::Ordering, time::Duration};

use chrono::{Duration as ChronoDuration, Utc};
use common::{LoopbackTestRelay, MockAgentEntry};
use remoteops_autopilot_core::{
    ActionExecutionContext, ActionFingerprint, ActionId, ActionKind, ApprovalId as CoreApprovalId,
    ControlConfirmation, DeviceId, ExecutionGrant, ExecutionGrantBasis, IdempotencyKey,
    RemoteAccessCode, RemoteActionRequest, RemoteError, RemoteExecutor, SessionGeneration,
    SessionId as CoreSessionId, compute_action_fingerprint,
};
use remoteops_autopilot_remoteops::{RemoteOpsExecutor, RemoteOpsExecutorConfig};
use remoteops_domain::{AccessCode, ApprovalId as RemoteApprovalId, SessionRole};
use remoteops_protocol::{ControlBasis, ControllerControlMode, WireMessage};
use serde_json::json;

fn make_ctx(pair: &remoteops_autopilot_core::PairResult) -> ActionExecutionContext {
    ActionExecutionContext {
        action_id: ActionId::generate(),
        idempotency_key: IdempotencyKey::generate(),
        target_device_id: pair.target_device_id.clone(),
        session_id: pair.session_id.clone(),
        session_generation: pair.session_generation,
    }
}

#[tokio::test]
async fn access_codes_support_numeric_mixed_and_uuid_v4_and_never_leak_plaintext() {
    let relay = LoopbackTestRelay::start(3).await;
    let numeric_agent = MockAgentEntry::online("host-numeric");
    let mixed_agent = MockAgentEntry::online("host-mixed");
    let long_agent = MockAgentEntry::online("host-uuid-v4");

    let numeric_raw = "482-915-307";
    let mixed_raw = "a2c-d3e-f4g";
    let long_raw = AccessCode::random_long().as_str().to_owned();

    relay
        .state
        .register_code(numeric_raw, numeric_agent.clone());
    relay.state.register_code(mixed_raw, mixed_agent.clone());
    relay.state.register_code(&long_raw, long_agent.clone());

    let client = relay.connect_client().await;
    let executor = RemoteOpsExecutor::new(client);

    // 1. 三类合法控制码全部通过 validate_access_code 与 pair。
    for (raw, expected_agent) in [
        (numeric_raw, numeric_agent.agent_instance_id),
        (mixed_raw, mixed_agent.agent_instance_id),
        (long_raw.as_str(), long_agent.agent_instance_id),
    ] {
        let secret = RemoteAccessCode::parse(raw).expect("外层边界解析应成功");
        executor
            .validate_access_code(&secret)
            .expect("合法控制码应通过格式校验");
        let paired = executor
            .pair(&secret, Some(&expected_agent.to_string()))
            .await
            .expect("合法控制码与匹配目标应配对成功");
        assert_eq!(paired.target_device_id.as_str(), expected_agent.to_string());
        assert_eq!(paired.session_generation, SessionGeneration::new(3));
    }

    // 2. 非法控制码被拒绝，且错误信息绝不回显明文。
    let secret_invalid = "BAD-SECRET-CODE-999999";
    let invalid = RemoteAccessCode::parse(secret_invalid).expect("外层边界解析应成功");
    let err = executor
        .validate_access_code(&invalid)
        .expect_err("非法格式控制码必须拒绝");
    assert!(matches!(err, RemoteError::InvalidCode(_)));
    assert!(!err.to_string().contains(secret_invalid));

    // 3. expected_target_id 格式非法与不匹配均返回 TargetMismatch。
    let valid_code = RemoteAccessCode::parse(numeric_raw).expect("控制码应合法");
    let invalid_target_err = executor
        .pair(&valid_code, Some("not-a-uuid"))
        .await
        .expect_err("非法 UUID 目标必须拒绝");
    assert!(matches!(
        invalid_target_err,
        RemoteError::TargetMismatch { .. }
    ));

    let wrong_target = remoteops_domain::AgentInstanceId::new().to_string();
    let mismatch_err = executor
        .pair(&valid_code, Some(&wrong_target))
        .await
        .expect_err("目标不匹配必须返回 TargetMismatch");
    assert!(matches!(mismatch_err, RemoteError::TargetMismatch { .. }));
}

#[tokio::test]
async fn protocol_integration_pair_capabilities_and_readonly_tools_succeed() {
    let relay = LoopbackTestRelay::start(7).await;
    let agent = MockAgentEntry::online("store-pos-01");
    relay.state.register_code("123456789", agent.clone());

    let client = relay.connect_client().await;
    let executor = RemoteOpsExecutor::new(client);

    let code = RemoteAccessCode::parse("123-456-789").expect("控制码应合法");
    let paired = executor
        .pair(&code, Some(&agent.agent_instance_id.to_string()))
        .await
        .expect("配对应成功");

    assert_eq!(paired.session_id.as_str(), agent.session_id.to_string());
    assert_eq!(paired.session_generation, SessionGeneration::new(7));
    assert_eq!(
        paired.target_device_id.as_str(),
        agent.agent_instance_id.to_string()
    );

    let caps = executor
        .capabilities(&paired.session_id, paired.session_generation)
        .await
        .expect("能力查询应成功");
    assert!(!caps.supports_gui_input, "M2-A2 必须关闭 GUI 输入能力");
    assert!(caps.supports_shell);
    assert!(caps.supports_file_transfer);
    assert!(caps.supports_emergency_stop);
    assert_eq!(
        caps.supported_tools,
        vec![
            "list_connections",
            "get_target_info",
            "describe_host_capabilities",
            "run_readonly_command",
            "test_port",
            "list_processes",
            "list_services",
            "get_file_metadata",
        ]
    );

    // 依次验证首批只读诊断工具。
    let info = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "get_target_info".to_owned(),
                arguments: json!({}),
                timeout_ms: Some(5_000),
            },
        )
        .await
        .expect("get_target_info 应成功");
    assert_eq!(info.output["hostname"], "store-pos-01");

    let host_caps = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "describe_host_capabilities".to_owned(),
                arguments: json!({}),
                timeout_ms: Some(5_000),
            },
        )
        .await
        .expect("describe_host_capabilities 应成功");
    assert_eq!(host_caps.output["status"], "completed");
    assert_eq!(host_caps.output["details"]["provider"], "mock-pos-host");

    let cmd = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "run_readonly_command".to_owned(),
                arguments: json!({"shell": "system", "command": "hostname"}),
                timeout_ms: Some(5_000),
            },
        )
        .await
        .expect("run_readonly_command 应成功");
    assert_eq!(cmd.output["status"], "completed");
    assert_eq!(cmd.output["details"]["stdout"], "mock-output-for: hostname");

    let port = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "test_port".to_owned(),
                arguments: json!({"host": "127.0.0.1", "port": 5432}),
                timeout_ms: Some(5_000),
            },
        )
        .await
        .expect("test_port 应成功");
    assert_eq!(port.output["details"]["reachable"], true);
}

#[tokio::test]
async fn protocol_integration_rejects_write_background_gui_input_and_unknown_tools() {
    let relay = LoopbackTestRelay::start(2).await;
    let agent = MockAgentEntry::online("guard-host");
    relay.state.register_code("987654321", agent);

    let client = relay.connect_client().await;
    let executor = RemoteOpsExecutor::new(client);
    let paired = executor
        .pair(&RemoteAccessCode::parse("987654321").unwrap(), None)
        .await
        .expect("配对应成功");

    let write_err = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::WriteBackground,
                tool_name: "run_readonly_command".to_owned(),
                arguments: json!({"shell": "system", "command": "hostname"}),
                timeout_ms: Some(2_000),
            },
        )
        .await
        .expect_err("WriteBackground 必须被拒绝");
    assert!(matches!(write_err, RemoteError::PermissionDenied(_)));

    let gui_err = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::GuiInput,
                tool_name: "type_text".to_owned(),
                arguments: json!({"text": "hello"}),
                timeout_ms: Some(2_000),
            },
        )
        .await
        .expect_err("GuiInput 必须被拒绝");
    assert!(matches!(gui_err, RemoteError::PermissionDenied(_)));

    let unlisted_err = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "run_command".to_owned(),
                arguments: json!({"command": "whoami"}),
                timeout_ms: Some(2_000),
            },
        )
        .await
        .expect_err("非白名单只读工具必须被拒绝");
    assert!(matches!(unlisted_err, RemoteError::PermissionDenied(_)));

    assert_eq!(
        relay.state.execute_count.load(Ordering::SeqCst),
        0,
        "被拒绝的动作绝不得发往 Relay"
    );
}

#[tokio::test]
async fn protocol_integration_timeout_maps_to_timeout_outcome_unknown() {
    let relay = LoopbackTestRelay::start(4).await;
    let agent = MockAgentEntry::online("timeout-host");
    relay.state.register_code("222333444", agent);

    let client = relay.connect_client().await;
    let executor = RemoteOpsExecutor::new(client);
    let paired = executor
        .pair(&RemoteAccessCode::parse("222333444").unwrap(), None)
        .await
        .expect("配对应成功");

    // 1. 注入远端执行卡死不回包 -> 超时映射为 TimeoutOutcomeUnknown。
    relay
        .state
        .stall_remote_request
        .store(true, Ordering::SeqCst);
    let timeout_err = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "run_readonly_command".to_owned(),
                arguments: json!({"shell": "system", "command": "uptime"}),
                timeout_ms: Some(80),
            },
        )
        .await
        .expect_err("远端执行超时必须报错");
    assert!(
        matches!(timeout_err, RemoteError::TimeoutOutcomeUnknown { .. }),
        "超时必须严格映射为 TimeoutOutcomeUnknown，实际得到 {timeout_err:?}"
    );

    // 2. 注入远端返回 result_unknown（覆盖 run_readonly_command 直接错误路径与 describe_host_capabilities 包装路径）。
    relay
        .state
        .stall_remote_request
        .store(false, Ordering::SeqCst);
    relay
        .state
        .return_result_unknown
        .store(true, Ordering::SeqCst);
    let cmd_unknown_err = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "run_readonly_command".to_owned(),
                arguments: json!({"shell": "system", "command": "uptime"}),
                timeout_ms: Some(5_000),
            },
        )
        .await
        .expect_err("run_readonly_command 收到 result_unknown 必须映射为 TimeoutOutcomeUnknown");
    assert!(matches!(
        cmd_unknown_err,
        RemoteError::TimeoutOutcomeUnknown { .. }
    ));

    let unknown_err = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "describe_host_capabilities".to_owned(),
                arguments: json!({}),
                timeout_ms: Some(5_000),
            },
        )
        .await
        .expect_err(
            "describe_host_capabilities 收到 result_unknown 必须映射为 TimeoutOutcomeUnknown",
        );
    assert!(matches!(
        unknown_err,
        RemoteError::TimeoutOutcomeUnknown { .. }
    ));
}

#[tokio::test]
async fn protocol_integration_generation_drift_and_session_replaced() {
    let relay = LoopbackTestRelay::start(10).await;
    let agent = MockAgentEntry::online("drift-host");
    relay.state.register_code("555666777", agent.clone());

    let client = relay.connect_client().await;
    let executor = RemoteOpsExecutor::new(client);
    let paired = executor
        .pair(&RemoteAccessCode::parse("555666777").unwrap(), None)
        .await
        .expect("配对应成功");

    // 1. 注入权威 controller_generation 漂移（10 -> 11）。
    relay
        .state
        .controller_generation
        .store(11, Ordering::SeqCst);
    let drift_err = executor
        .interaction_state(&paired.session_id, paired.session_generation)
        .await
        .expect_err("代际漂移必须返回 GenerationMismatch");
    assert_eq!(
        drift_err,
        RemoteError::GenerationMismatch {
            expected: SessionGeneration::new(11),
            actual: SessionGeneration::new(10),
        }
    );

    let exec_drift = executor
        .execute(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "get_target_info".to_owned(),
                arguments: json!({}),
                timeout_ms: Some(2_000),
            },
        )
        .await
        .expect_err("旧代际执行必须被拒绝");
    assert_eq!(
        exec_drift,
        RemoteError::GenerationMismatch {
            expected: SessionGeneration::new(11),
            actual: SessionGeneration::new(10),
        }
    );

    // 2. 注入会话被 Relay 移除/替换。
    relay
        .state
        .push_to_controller(WireMessage::ConnectionRemoved {
            session_id: agent.session_id,
            reason: "replaced_by_other_instance".to_owned(),
        });
    tokio::time::sleep(Duration::from_millis(60)).await;

    let replaced_err = executor
        .capabilities(&paired.session_id, SessionGeneration::new(11))
        .await
        .expect_err("断开替换后的会话必须返回 SessionReplaced");
    assert_eq!(replaced_err, RemoteError::SessionReplaced);
}

#[tokio::test]
async fn protocol_integration_human_control_role_reports_gui_human_active() {
    let relay = LoopbackTestRelay::start(5).await;
    let mut agent = MockAgentEntry::online("desktop-host");
    agent.role = SessionRole::AiReadOnly;
    relay.state.register_code("333444555", agent.clone());

    let client = relay.connect_client().await;
    let executor = RemoteOpsExecutor::new(client);
    let paired = executor
        .pair(&RemoteAccessCode::parse("333444555").unwrap(), None)
        .await
        .expect("配对应成功");

    let initial = executor
        .interaction_state(&paired.session_id, paired.session_generation)
        .await
        .expect("初始交互态查询应成功");
    assert!(!initial.gui_human_active);
    assert!(initial.external_state_drift.is_none());

    // 注入角色切换为 HumanControl。
    agent.role = SessionRole::HumanControl;
    relay
        .state
        .push_to_controller(WireMessage::ConnectionUpdated(agent.to_descriptor()));
    tokio::time::sleep(Duration::from_millis(60)).await;

    let human = executor
        .interaction_state(&paired.session_id, paired.session_generation)
        .await
        .expect("切换为 HumanControl 后交互态查询应成功");
    assert!(
        human.gui_human_active,
        "HumanControl 必须真实报告 gui_human_active = true"
    );
    assert!(human.external_state_drift.is_none());
}

#[tokio::test]
async fn protocol_integration_emergency_stop_release_and_cancel_confirmed_and_uncertain() {
    let relay = LoopbackTestRelay::start(6).await;
    let agent = MockAgentEntry::online("control-host");
    relay.state.register_code("777888999", agent);

    let client = relay.connect_client().await;
    let executor = RemoteOpsExecutor::with_config(
        client,
        RemoteOpsExecutorConfig {
            control_timeout: Some(Duration::from_millis(120)),
            ..RemoteOpsExecutorConfig::default()
        },
    );
    let paired = executor
        .pair(&RemoteAccessCode::parse("777888999").unwrap(), None)
        .await
        .expect("配对应成功");

    // 1. cancel 无可确认原生 RequestId 映射，诚实返回 Uncertain。
    let cancel_res = executor
        .cancel(&make_ctx(&paired))
        .await
        .expect("cancel 应返回结果");
    assert!(matches!(cancel_res, ControlConfirmation::Uncertain { .. }));

    // 2. emergency_stop: Uncertain 分支（超时）与 Confirmed 分支。
    relay
        .state
        .stall_emergency_stop
        .store(true, Ordering::SeqCst);
    let stop_uncertain = executor
        .emergency_stop(&paired.session_id, paired.session_generation, "人工触发")
        .await
        .expect("emergency_stop 超时应返回 Uncertain");
    assert!(matches!(
        stop_uncertain,
        ControlConfirmation::Uncertain { .. }
    ));

    relay
        .state
        .stall_emergency_stop
        .store(false, Ordering::SeqCst);
    let stop_confirmed = executor
        .emergency_stop(&paired.session_id, paired.session_generation, "再次急停")
        .await
        .expect("emergency_stop 正常应返回 Confirmed");
    assert!(matches!(
        stop_confirmed,
        ControlConfirmation::Confirmed { .. }
    ));

    // 3. release: Uncertain 分支（保留本地绑定以允许重试）与 Confirmed 分支（清理本地绑定）。
    relay.state.fail_release.store(true, Ordering::SeqCst);
    let rel_uncertain = executor
        .release(&paired.session_id, paired.session_generation)
        .await
        .expect("release 失败应返回 Uncertain");
    assert!(matches!(
        rel_uncertain,
        ControlConfirmation::Uncertain { .. }
    ));
    assert_eq!(
        executor.active_binding_count(),
        1,
        "释放未确认前应保留本地绑定以支持重试"
    );

    relay.state.fail_release.store(false, Ordering::SeqCst);
    let rel_confirmed = executor
        .release(&paired.session_id, paired.session_generation)
        .await
        .expect("release 重试成功应返回 Confirmed");
    assert!(matches!(
        rel_confirmed,
        ControlConfirmation::Confirmed { .. }
    ));
    assert_eq!(
        executor.active_binding_count(),
        0,
        "确认释放后应清理本地绑定"
    );

    // 4. 配对时若权威控制状态查询失败，严格 fail-closed 不建立绑定。
    relay.state.control_state_fail.store(true, Ordering::SeqCst);
    let fail_closed = executor
        .pair(&RemoteAccessCode::parse("777888999").unwrap(), None)
        .await
        .expect_err("无法取得权威控制状态代际必须 fail-closed");
    assert!(matches!(fail_closed, RemoteError::Transport(_)));
    assert_eq!(executor.active_binding_count(), 0);
}

#[tokio::test]
async fn execute_rejects_mismatched_target_device_id() {
    let relay = LoopbackTestRelay::start(9).await;
    let agent = MockAgentEntry::online("target-check-host");
    relay.state.register_code("111222333", agent);

    let client = relay.connect_client().await;
    let executor = RemoteOpsExecutor::new(client);
    let paired = executor
        .pair(&RemoteAccessCode::parse("111222333").unwrap(), None)
        .await
        .expect("配对应成功");

    let mut wrong_ctx = make_ctx(&paired);
    wrong_ctx.target_device_id = DeviceId::new("wrong-device-id").expect("合法 device id");

    let err = executor
        .execute(
            wrong_ctx,
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "get_target_info".to_owned(),
                arguments: json!({}),
                timeout_ms: Some(2_000),
            },
        )
        .await
        .expect_err("target_device_id 不一致必须拒绝");
    assert!(matches!(err, RemoteError::TargetMismatch { .. }));
}

fn make_single_grant(
    pair: &remoteops_autopilot_core::PairResult,
    request: &RemoteActionRequest,
) -> ExecutionGrant {
    ExecutionGrant::new(
        CoreApprovalId::new("grant-single-01").expect("grant id"),
        ExecutionGrantBasis::SingleApproval,
        None,
        compute_action_fingerprint(request.kind, &request.tool_name, &request.arguments),
        pair.session_id.clone(),
        pair.session_generation,
        Utc::now() + ChronoDuration::seconds(300),
    )
    .expect("合法 SingleApproval ExecutionGrant")
}

fn make_external_grant(
    pair: &remoteops_autopilot_core::PairResult,
    request: &RemoteActionRequest,
    external_ref: &str,
) -> ExecutionGrant {
    ExecutionGrant::new(
        CoreApprovalId::new("grant-ext-01").expect("grant id"),
        ExecutionGrantBasis::ExternalApproval,
        Some(external_ref.to_owned()),
        compute_action_fingerprint(request.kind, &request.tool_name, &request.arguments),
        pair.session_id.clone(),
        pair.session_generation,
        Utc::now() + ChronoDuration::seconds(300),
    )
    .expect("合法 ExternalApproval ExecutionGrant")
}

#[tokio::test]
async fn protocol_integration_three_new_readonly_reconciliation_tools_succeed() {
    let relay = LoopbackTestRelay::start(12).await;
    let agent = MockAgentEntry::online("reconcile-host");
    relay.state.register_code("147258369", agent);

    let client = relay.connect_client().await;
    let executor = RemoteOpsExecutor::new(client);
    let paired = executor
        .pair(&RemoteAccessCode::parse("147-258-369").unwrap(), None)
        .await
        .expect("配对应成功");

    let procs = executor
        .execute_authorized(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "list_processes".to_owned(),
                arguments: json!({}),
                timeout_ms: Some(5_000),
            },
            None,
        )
        .await
        .expect("list_processes 应成功");
    assert_eq!(procs.output["status"], "completed");
    assert_eq!(procs.output["details"]["processes"][0]["pid"], 4242);

    let svcs = executor
        .execute_authorized(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "list_services".to_owned(),
                arguments: json!({}),
                timeout_ms: Some(5_000),
            },
            None,
        )
        .await
        .expect("list_services 应成功");
    assert_eq!(svcs.output["status"], "completed");
    assert_eq!(svcs.output["details"]["services"][0]["name"], "Spooler");

    let meta = executor
        .execute_authorized(
            make_ctx(&paired),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "get_file_metadata".to_owned(),
                arguments: json!({"remote_path": "logs/pos.log"}),
                timeout_ms: Some(5_000),
            },
            None,
        )
        .await
        .expect("get_file_metadata 应成功");
    assert_eq!(meta.output["status"], "completed");
    assert_eq!(meta.output["details"]["metadata"]["size"], 1024);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn protocol_integration_step_by_step_single_approval_executes_three_controlled_writes() {
    let relay = LoopbackTestRelay::start(21).await;
    relay
        .state
        .set_control_mode(ControllerControlMode::StepByStep);
    let agent = MockAgentEntry::online("write-step-host");
    relay.state.register_code("258369147", agent);

    let client = relay.connect_client_controlled().await;
    let executor = RemoteOpsExecutor::with_config(
        client,
        RemoteOpsExecutorConfig {
            allow_controlled_writes: true,
            ..RemoteOpsExecutorConfig::default()
        },
    );
    let paired = executor
        .pair(&RemoteAccessCode::parse("258-369-147").unwrap(), None)
        .await
        .expect("配对应成功");

    // 能力清单同步暴露 8 只读 + 3 受控写，且 supports_gui_input 仍为 false。
    let caps = executor
        .capabilities(&paired.session_id, paired.session_generation)
        .await
        .expect("能力查询应成功");
    assert!(!caps.supports_gui_input);
    assert_eq!(caps.supported_tools.len(), 11);
    for write_tool in ["run_command", "control_service", "terminate_process"] {
        assert!(caps.supported_tools.iter().any(|t| t == write_tool));
    }

    // 1. run_command（一次性 shell，含敏感命令文本核验 summary 不回显原文）。
    let secret_cmd = "net user demo-account demo-placeholder-0001";
    let cmd_req = RemoteActionRequest {
        kind: ActionKind::WriteBackground,
        tool_name: "run_command".to_owned(),
        arguments: json!({
            "shell": "cmd",
            "command": secret_cmd,
            "timeout_secs": 30
        }),
        timeout_ms: Some(5_000),
    };
    let cmd_grant = make_single_grant(&paired, &cmd_req);
    let cmd_output = executor
        .execute_authorized(make_ctx(&paired), cmd_req, Some(cmd_grant))
        .await
        .expect("StepByStep + SingleApproval 执行一次性 run_command 应成功");
    assert_eq!(cmd_output.output["status"], "completed");
    assert!(
        !cmd_output.summary.contains(secret_cmd),
        "输出摘要不得回显敏感命令原文"
    );
    assert!(
        !cmd_output.output["summary"]
            .as_str()
            .unwrap_or("")
            .contains(secret_cmd),
        "ActionOutput.summary 必须脱敏敏感命令原文"
    );

    // 2. control_service
    let svc_req = RemoteActionRequest {
        kind: ActionKind::WriteBackground,
        tool_name: "control_service".to_owned(),
        arguments: json!({
            "service_name": "Spooler",
            "action": "restart"
        }),
        timeout_ms: Some(5_000),
    };
    let svc_grant = make_single_grant(&paired, &svc_req);
    let svc_output = executor
        .execute_authorized(make_ctx(&paired), svc_req, Some(svc_grant))
        .await
        .expect("StepByStep + SingleApproval 执行 control_service 应成功");
    assert_eq!(svc_output.output["status"], "completed");

    // 3. terminate_process
    let term_req = RemoteActionRequest {
        kind: ActionKind::WriteBackground,
        tool_name: "terminate_process".to_owned(),
        arguments: json!({ "process_id": 4242 }),
        timeout_ms: Some(5_000),
    };
    let term_grant = make_single_grant(&paired, &term_req);
    let term_output = executor
        .execute_authorized(make_ctx(&paired), term_req, Some(term_grant))
        .await
        .expect("StepByStep + SingleApproval 执行 terminate_process 应成功");
    assert_eq!(term_output.output["status"], "completed");

    // 核验 wire 层携带了实时 ControlProof(SingleApproval) 且无 approval_id。
    let captured = relay.state.take_captured_requests();
    assert_eq!(captured.len(), 3);
    for req in captured {
        assert_eq!(req.approval_id, None);
        let proof = req.control_proof.expect("必须携带实时 ControlProof");
        assert_eq!(proof.basis, ControlBasis::SingleApproval);
        assert_eq!(proof.state.mode, ControllerControlMode::StepByStep);
        assert_eq!(proof.state.controller_generation, 21);
        assert_eq!(proof.state.revision, 1);
    }
}

#[tokio::test]
async fn protocol_integration_external_approval_validates_uuid_and_passes_real_approval_id() {
    let relay = LoopbackTestRelay::start(22).await;
    relay
        .state
        .set_control_mode(ControllerControlMode::ExternalApproval);
    let agent = MockAgentEntry::online("write-ext-host");
    relay.state.register_code("369147258", agent);

    let client = relay.connect_client_controlled().await;
    let executor = RemoteOpsExecutor::with_config(
        client,
        RemoteOpsExecutorConfig {
            allow_controlled_writes: true,
            ..RemoteOpsExecutorConfig::default()
        },
    );
    let paired = executor
        .pair(&RemoteAccessCode::parse("369-147-258").unwrap(), None)
        .await
        .expect("配对应成功");

    let svc_req = RemoteActionRequest {
        kind: ActionKind::WriteBackground,
        tool_name: "control_service".to_owned(),
        arguments: json!({
            "service_name": "Spooler",
            "action": "restart"
        }),
        timeout_ms: Some(5_000),
    };

    // 1. 合法 ExternalApproval UUID -> 成功透传 ControlProof(ExternalApproval) + approval_id。
    let real_approval_id = RemoteApprovalId::new();
    let real_approval_str = real_approval_id.to_string();
    let ext_grant = make_external_grant(&paired, &svc_req, &real_approval_str);
    let grant_debug = format!("{ext_grant:?}");
    assert!(grant_debug.contains("Some(\"[REDACTED]\")"));
    assert!(!grant_debug.contains(&real_approval_str));

    let res = executor
        .execute_authorized(make_ctx(&paired), svc_req.clone(), Some(ext_grant))
        .await
        .expect("ExternalApproval + 合法 UUID 应成功");
    assert_eq!(res.output["status"], "completed");
    assert!(!res.summary.contains(&real_approval_str));

    let captured = relay.state.take_captured_requests();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].approval_id, Some(real_approval_id));
    let proof = captured[0]
        .control_proof
        .as_ref()
        .expect("必须有 ControlProof");
    assert_eq!(proof.basis, ControlBasis::ExternalApproval);
    assert_eq!(proof.state.mode, ControllerControlMode::ExternalApproval);

    // 2. 非法 UUID -> 硬拒绝且错误文案绝不回显原始值，不发往 Relay。
    let bogus_ref = "not-a-valid-uuid-approval-ref-0001";
    let bad_uuid_grant = make_external_grant(&paired, &svc_req, bogus_ref);
    let err = executor
        .execute_authorized(make_ctx(&paired), svc_req.clone(), Some(bad_uuid_grant))
        .await
        .expect_err("非法 UUID external_ref 必须硬拒绝");
    assert!(matches!(err, RemoteError::PermissionDenied(_)));
    assert!(
        !err.to_string().contains(bogus_ref),
        "错误信息不得泄露原始 external_ref"
    );

    // 3. 在 ExternalApproval 模式下提交 SingleApproval -> 硬拒绝（严禁错轨借道）。
    let wrong_track = make_single_grant(&paired, &svc_req);
    let err = executor
        .execute_authorized(make_ctx(&paired), svc_req.clone(), Some(wrong_track))
        .await
        .expect_err("ExternalApproval 模式绝不允许 SingleApproval 借道");
    assert!(matches!(err, RemoteError::PermissionDenied(_)));

    // 4. 在 StepByStep 模式下提交 ExternalApproval -> 硬拒绝。
    relay
        .state
        .set_control_mode(ControllerControlMode::StepByStep);
    let wrong_mode_ext = make_external_grant(&paired, &svc_req, &real_approval_str);
    let err = executor
        .execute_authorized(make_ctx(&paired), svc_req, Some(wrong_mode_ext))
        .await
        .expect_err("StepByStep 模式绝不允许 ExternalApproval 借道");
    assert!(matches!(err, RemoteError::PermissionDenied(_)));

    assert_eq!(
        relay.state.take_captured_requests().len(),
        0,
        "所有被拒请求绝不得发往 Relay"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn protocol_integration_enforces_fail_closed_gates_and_rejects_forged_grants() {
    let relay = LoopbackTestRelay::start(23).await;
    relay
        .state
        .set_control_mode(ControllerControlMode::StepByStep);
    let agent = MockAgentEntry::online("gates-host");
    relay.state.register_code("741852963", agent);

    // A. 默认配置（allow_controlled_writes = false）即使持有合法 ExecutionGrant 也一律硬拒绝。
    let client_ro = relay.connect_client_controlled().await;
    let default_executor = RemoteOpsExecutor::new(client_ro);
    let paired_ro = default_executor
        .pair(&RemoteAccessCode::parse("741-852-963").unwrap(), None)
        .await
        .expect("配对应成功");
    let svc_req = RemoteActionRequest {
        kind: ActionKind::WriteBackground,
        tool_name: "control_service".to_owned(),
        arguments: json!({"service_name": "Spooler", "action": "restart"}),
        timeout_ms: Some(5_000),
    };
    let grant_ro = make_single_grant(&paired_ro, &svc_req);
    let err = default_executor
        .execute_authorized(make_ctx(&paired_ro), svc_req.clone(), Some(grant_ro))
        .await
        .expect_err("allow_controlled_writes=false 时必须硬拒绝");
    assert!(matches!(err, RemoteError::PermissionDenied(_)));

    // B. 开启 allow_controlled_writes=true，逐项攻防测试全部红线。
    let client = relay.connect_client_controlled().await;
    let executor = RemoteOpsExecutor::with_config(
        client,
        RemoteOpsExecutorConfig {
            allow_controlled_writes: true,
            ..RemoteOpsExecutorConfig::default()
        },
    );
    let paired = executor
        .pair(&RemoteAccessCode::parse("741-852-963").unwrap(), None)
        .await
        .expect("配对应成功");

    // 1. 无 ExecutionGrant（含 Relay 处于 FullAccess 时）-> 硬拒绝。
    relay
        .state
        .set_control_mode(ControllerControlMode::FullAccess);
    let no_grant_err = executor
        .execute_authorized(make_ctx(&paired), svc_req.clone(), None)
        .await
        .expect_err("无 ExecutionGrant 必须硬拒绝");
    assert!(matches!(no_grant_err, RemoteError::PermissionDenied(_)));

    // 2. FullAccess 模式下即使携带 SingleApproval 也严禁借道放行。
    let full_access_err = executor
        .execute_authorized(
            make_ctx(&paired),
            svc_req.clone(),
            Some(make_single_grant(&paired, &svc_req)),
        )
        .await
        .expect_err("FullAccess 模式绝不允许 SingleApproval 借道");
    assert!(matches!(full_access_err, RemoteError::PermissionDenied(_)));

    // 恢复为 StepByStep 继续测试其余门禁。
    relay
        .state
        .set_control_mode(ControllerControlMode::StepByStep);

    // 3. GuiInput -> 硬拒绝。
    let gui_req = RemoteActionRequest {
        kind: ActionKind::GuiInput,
        tool_name: "type_text".to_owned(),
        arguments: json!({"text": "hello"}),
        timeout_ms: Some(2_000),
    };
    let gui_err = executor
        .execute_authorized(make_ctx(&paired), gui_req, None)
        .await
        .expect_err("GuiInput 必须硬拒绝");
    assert!(matches!(gui_err, RemoteError::PermissionDenied(_)));

    // 4. run_command 携带持久 shell_id -> 硬拒绝。
    let shell_id_req = RemoteActionRequest {
        kind: ActionKind::WriteBackground,
        tool_name: "run_command".to_owned(),
        arguments: json!({
            "shell_id": "persistent-shell-id-01",
            "shell": "cmd",
            "command": "echo hi"
        }),
        timeout_ms: Some(2_000),
    };
    let shell_id_grant = make_single_grant(&paired, &shell_id_req);
    let shell_id_err = executor
        .execute_authorized(make_ctx(&paired), shell_id_req, Some(shell_id_grant))
        .await
        .expect_err("run_command 带 shell_id 必须硬拒绝");
    assert!(matches!(shell_id_err, RemoteError::PermissionDenied(_)));

    // 5. 非白名单高危工具 power_control / delete_file -> 硬拒绝。
    for forbidden in ["power_control", "delete_file", "move_file"] {
        let forbidden_req = RemoteActionRequest {
            kind: ActionKind::WriteBackground,
            tool_name: forbidden.to_owned(),
            arguments: json!({"action": "restart"}),
            timeout_ms: Some(2_000),
        };
        let forbidden_grant = make_single_grant(&paired, &forbidden_req);
        let err = executor
            .execute_authorized(make_ctx(&paired), forbidden_req, Some(forbidden_grant))
            .await
            .expect_err("高危非白名单工具必须硬拒绝");
        assert!(matches!(err, RemoteError::PermissionDenied(_)));
    }

    // 6. 过期 ExecutionGrant -> 硬拒绝。
    let mut expired_grant = make_single_grant(&paired, &svc_req);
    expired_grant.expires_at = Utc::now() - ChronoDuration::seconds(5);
    assert!(matches!(
        executor
            .execute_authorized(make_ctx(&paired), svc_req.clone(), Some(expired_grant))
            .await,
        Err(RemoteError::PermissionDenied(_))
    ));

    // 7. 篡改参数指纹 -> 硬拒绝。
    let mut tampered_grant = make_single_grant(&paired, &svc_req);
    tampered_grant.action_fingerprint = ActionFingerprint::compute(
        ActionKind::WriteBackground,
        "control_service",
        r#"{"action":"stop","service_name":"OtherSvc"}"#,
    );
    assert!(matches!(
        executor
            .execute_authorized(make_ctx(&paired), svc_req.clone(), Some(tampered_grant))
            .await,
        Err(RemoteError::PermissionDenied(_))
    ));

    // 8. 跨会话 ExecutionGrant -> 硬拒绝。
    let mut cross_session_grant = make_single_grant(&paired, &svc_req);
    cross_session_grant.session_id =
        CoreSessionId::new(remoteops_domain::SessionId::new().to_string()).expect("sess");
    assert!(matches!(
        executor
            .execute_authorized(
                make_ctx(&paired),
                svc_req.clone(),
                Some(cross_session_grant)
            )
            .await,
        Err(RemoteError::PermissionDenied(_))
    ));

    // 9. 跨代际 ExecutionGrant -> 硬拒绝。
    let mut cross_gen_grant = make_single_grant(&paired, &svc_req);
    cross_gen_grant.session_generation = SessionGeneration::new(999);
    assert!(matches!(
        executor
            .execute_authorized(make_ctx(&paired), svc_req.clone(), Some(cross_gen_grant))
            .await,
        Err(RemoteError::PermissionDenied(_))
    ));

    // 10. 绕道调用 execute() 仍被硬拒绝。
    assert!(matches!(
        executor.execute(make_ctx(&paired), svc_req).await,
        Err(RemoteError::PermissionDenied(_))
    ));

    assert_eq!(
        relay.state.execute_count.load(Ordering::SeqCst),
        0,
        "以上全部被拒请求一律在发往 Relay 前被拦截"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn protocol_integration_detects_revision_drift_init_pending_takeover_and_remote_denials() {
    let relay = LoopbackTestRelay::start(24).await;
    relay
        .state
        .set_control_mode(ControllerControlMode::StepByStep);
    let agent = MockAgentEntry::online("drift-guard-host");
    relay.state.register_code("852963741", agent);

    let client = relay.connect_client_controlled().await;
    let executor = RemoteOpsExecutor::with_config(
        client,
        RemoteOpsExecutorConfig {
            allow_controlled_writes: true,
            ..RemoteOpsExecutorConfig::default()
        },
    );
    let paired = executor
        .pair(&RemoteAccessCode::parse("852-963-741").unwrap(), None)
        .await
        .expect("配对应成功");

    let svc_req = RemoteActionRequest {
        kind: ActionKind::WriteBackground,
        tool_name: "control_service".to_owned(),
        arguments: json!({"service_name": "Spooler", "action": "restart"}),
        timeout_ms: Some(5_000),
    };

    // 1. revision 漂移（1 -> 2）：interaction_state 报告漂移，execute_authorized 发往远端前即拦截。
    relay.state.control_revision.store(2, Ordering::SeqCst);
    let state_drift = executor
        .interaction_state(&paired.session_id, paired.session_generation)
        .await
        .expect("查询交互态应成功");
    assert!(state_drift.external_state_drift.is_some());
    assert!(matches!(
        executor
            .execute_authorized(
                make_ctx(&paired),
                svc_req.clone(),
                Some(make_single_grant(&paired, &svc_req)),
            )
            .await,
        Err(RemoteError::PermissionDenied(_))
    ));
    assert_eq!(relay.state.execute_count.load(Ordering::SeqCst), 0);

    // 2. initialization_pending = true：interaction_state 报告漂移，execute_authorized 拦截。
    relay.state.control_revision.store(1, Ordering::SeqCst);
    relay
        .state
        .initialization_pending
        .store(true, Ordering::SeqCst);
    let state_init = executor
        .interaction_state(&paired.session_id, paired.session_generation)
        .await
        .expect("查询交互态应成功");
    assert!(state_init.external_state_drift.is_some());
    assert!(matches!(
        executor
            .execute_authorized(
                make_ctx(&paired),
                svc_req.clone(),
                Some(make_single_grant(&paired, &svc_req)),
            )
            .await,
        Err(RemoteError::PermissionDenied(_))
    ));
    assert_eq!(relay.state.execute_count.load(Ordering::SeqCst), 0);
    relay
        .state
        .initialization_pending
        .store(false, Ordering::SeqCst);

    // 3. Desktop 人工接管导致模式降权为 ReadOnly：interaction_state 报告漂移，execute_authorized 拦截。
    relay
        .state
        .set_control_mode(ControllerControlMode::ReadOnly);
    let state_ro = executor
        .interaction_state(&paired.session_id, paired.session_generation)
        .await
        .expect("查询交互态应成功");
    assert!(state_ro.external_state_drift.is_some());
    assert!(matches!(
        executor
            .execute_authorized(
                make_ctx(&paired),
                svc_req.clone(),
                Some(make_single_grant(&paired, &svc_req)),
            )
            .await,
        Err(RemoteError::PermissionDenied(_))
    ));
    assert_eq!(relay.state.execute_count.load(Ordering::SeqCst), 0);

    // 4. 恢复 StepByStep 并测试远端返回 ai_write_suspended / approval_required / approval_not_granted /
    //    control_authorization_required / policy_denied 严格映射为 RemoteError::PermissionDenied。
    relay
        .state
        .set_control_mode(ControllerControlMode::StepByStep);
    for remote_code in [
        "ai_write_suspended",
        "approval_required",
        "approval_not_granted",
        "control_authorization_required",
        "policy_denied",
    ] {
        relay.state.set_remote_error(Some((
            remote_code.to_owned(),
            format!("远端拒绝：{remote_code}"),
        )));
        let err = executor
            .execute_authorized(
                make_ctx(&paired),
                svc_req.clone(),
                Some(make_single_grant(&paired, &svc_req)),
            )
            .await
            .expect_err("远端写拒绝码必须映射为 PermissionDenied");
        assert!(
            matches!(err, RemoteError::PermissionDenied(_)),
            "错误码 {remote_code} 应映射为 PermissionDenied，实际得到 {err:?}"
        );
    }
    relay.state.set_remote_error(None);
}
