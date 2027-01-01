//! `RemoteOpsExecutor` 控制码校验、环回协议联调、故障注入与控制确认测试。

mod common;

use std::{sync::atomic::Ordering, time::Duration};

use common::{LoopbackTestRelay, MockAgentEntry};
use remoteops_autopilot_core::{
    ActionExecutionContext, ActionId, ActionKind, ControlConfirmation, DeviceId, IdempotencyKey,
    RemoteAccessCode, RemoteActionRequest, RemoteError, RemoteExecutor, SessionGeneration,
};
use remoteops_autopilot_remoteops::{RemoteOpsExecutor, RemoteOpsExecutorConfig};
use remoteops_domain::{AccessCode, SessionRole};
use remoteops_protocol::WireMessage;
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
