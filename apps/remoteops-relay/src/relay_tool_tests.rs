// 工具管理权限与目标会话、运行开关相互独立。
async fn tool_request(
    relay: &Relay,
    controller: ControllerInstanceId,
    generation: u64,
    command: remoteops_tool_center::ToolCenterCommand,
    revision: u64,
) -> remoteops_tool_center::ToolCenterResponse {
    let (sender, mut receiver) = test_channel();
    let request = remoteops_tool_center::ToolCenterRequest {
        request_id: Uuid::new_v4().to_string(),
        expected_revision: revision,
        command,
    };
    relay
        .dispatch_tool_management(
            controller,
            generation,
            request.request_id.clone(),
            serde_json::to_value(request).unwrap(),
            sender,
            Arc::new(tokio::sync::Semaphore::new(1)),
        )
        .await;
    match time::timeout(time::Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap()
    {
        WireMessage::ToolCenterResponse { response, .. } => {
            serde_json::from_value(response).unwrap()
        }
        other => panic!("错误响应: {other:?}"),
    }
}
#[tokio::test]
async fn tool_management_requires_installation_grant_and_revocation_is_immediate() {
    use remoteops_tool_center::ToolCenterCommand as Command;
    let (mut relay, installation, token) = enrolled_relay();
    let directory = TestStateFile::new("tool-permissions");
    relay.tool_center = Some(Arc::new(
        remoteops_tool_center::ToolCenter::open(&directory.root).unwrap(),
    ));
    let hello = installation_hello(token);
    let (sender, _receiver) = test_channel();
    let generation = relay
        .authenticate_and_register_controller(&hello, sender)
        .await
        .unwrap();
    let denied = tool_request(
        &relay,
        hello.controller_instance_id,
        generation,
        Command::Snapshot,
        0,
    )
    .await;
    assert_eq!(denied.error.unwrap().code, "tool_management_denied");
    relay
        .set_mcp_tool_management(installation, true)
        .await
        .unwrap();
    let snapshot = tool_request(
        &relay,
        hello.controller_instance_id,
        generation,
        Command::Snapshot,
        0,
    )
    .await;
    assert!(snapshot.error.is_none());
    assert_eq!(snapshot.data["enabled"], false);
    assert!(
        relay.state.lock().await.controllers[&hello.controller_instance_id]
            .sessions
            .is_empty()
    );
    let enabled = tool_request(
        &relay,
        hello.controller_instance_id,
        generation,
        Command::SetPolicy { enabled: true },
        snapshot.revision,
    )
    .await;
    assert!(enabled.error.is_none());
    relay
        .set_mcp_tool_management(installation, false)
        .await
        .unwrap();
    let denied = tool_request(
        &relay,
        hello.controller_instance_id,
        generation,
        Command::SetPolicy { enabled: false },
        enabled.revision,
    )
    .await;
    assert_eq!(denied.error.unwrap().code, "tool_management_denied");
    assert!(relay.tool_center().unwrap().snapshot().unwrap().enabled);
    let (legacy, legacy_generation, _) = register_controller(&relay, ControllerKind::Ai).await;
    let denied = tool_request(
        &relay,
        legacy,
        legacy_generation,
        Command::Snapshot,
        enabled.revision,
    )
    .await;
    assert_eq!(denied.error.unwrap().code, "tool_management_denied");
}
async fn pair_for_distribution(
    relay: &Relay,
    registration: &AgentRegistration,
) -> (ControllerInstanceId, u64, mpsc::Receiver<WireMessage>) {
    let controller = register_controller(relay, ControllerKind::Ai).await;
    let result = relay
        .pair_controller(
            controller.0,
            controller.1,
            PairRequest {
                request_id: RequestId::new(),
                pairing_code: registration.welcome.pairing_code.clone(),
                permission_mode: PermissionMode::ReadOnly,
                expected_agent_id: None,
                connection_resume_token: None,
                expected_session_id: None,
            },
        )
        .await;
    assert!(result.connection.is_some(), "{:?}", result.error);
    controller
}

#[tokio::test]
async fn tool_catalog_requires_current_pairing_for_initial_delivery_and_broadcast() {
    use remoteops_tool_center::{ToolCenterCommand, ToolCenterRequest};
    let directory = TestStateFile::new("tool-sync");
    let relay = persisted_relay(&directory.path, Duration::minutes(10)).unwrap();
    let current_id = AgentInstanceId::new();
    let (registration, mut current, _) = ready_agent(&relay, current_id, None).await;
    let (_, mut unpaired, _) = ready_agent(&relay, AgentInstanceId::new(), None).await;
    assert!(current.try_recv().is_err());
    let _controller = pair_for_distribution(&relay, &registration).await;
    assert!(matches!(
        try_recv_legacy(&mut current),
        Ok(WireMessage::ControllerBinding(_))
    ));
    assert!(matches!(
        try_recv_legacy(&mut current),
        Ok(WireMessage::ToolCenterCapabilities { .. })
    ));
    assert!(matches!(
        try_recv_legacy(&mut current),
        Ok(WireMessage::ToolCatalog { .. })
    ));
    let legacy_id = AgentInstanceId::new();
    let (legacy_registration, mut legacy, _) = ready_agent(&relay, legacy_id, None).await;
    relay
        .state
        .lock()
        .await
        .agents
        .get_mut(&legacy_id)
        .unwrap()
        .hello
        .protocol_version = 18;
    let _legacy_controller = pair_for_distribution(&relay, &legacy_registration).await;
    assert!(matches!(
        try_recv_legacy(&mut legacy),
        Ok(WireMessage::ControllerBinding(_))
    ));
    assert!(legacy.try_recv().is_err());
    let response = relay
        .admin_tools_request(
            "admin:test",
            ToolCenterRequest {
                request_id: Uuid::new_v4().to_string(),
                expected_revision: 0,
                command: ToolCenterCommand::SetPolicy { enabled: true },
            },
        )
        .await;
    assert!(response.error.is_none());
    assert!(matches!(
        time::timeout(time::Duration::from_secs(2), current.recv())
            .await
            .unwrap(),
        Some(WireMessage::ToolCatalog { .. })
    ));
    let guide = relay
        .admin_tools_request(
            "admin:test",
            ToolCenterRequest {
                request_id: Uuid::new_v4().to_string(),
                expected_revision: response.revision,
                command: ToolCenterCommand::SetGuide {
                    guide_markdown: "# broadcast guide".into(),
                },
            },
        )
        .await;
    assert!(guide.error.is_none());
    let message = time::timeout(time::Duration::from_secs(2), current.recv())
        .await
        .unwrap()
        .unwrap();
    match message {
        WireMessage::ToolCatalog { catalog } => {
            assert_eq!(catalog["guide_markdown"], "# broadcast guide");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(legacy.try_recv().is_err());
    assert!(unpaired.try_recv().is_err());
    relay
        .record_catalog_applied(
            current_id,
            registration.connection_generation,
            guide.revision,
            None,
        )
        .await;
    let status = relay.tool_sync_status().await;
    let nodes = status["nodes"].as_array().unwrap();
    assert_eq!(nodes.iter().filter(|v| v["synced"] == true).count(), 1);
    relay
        .record_catalog_applied(
            current_id,
            registration.connection_generation + 1,
            guide.revision + 1,
            None,
        )
        .await;
    assert_eq!(relay.tool_sync_status().await, status);
}

#[tokio::test]
async fn catalog_sync_status_separates_failure_offline_and_connection_generation() {
    let directory = TestStateFile::new("tool-sync-states");
    let relay = persisted_relay(&directory.path, Duration::minutes(10)).unwrap();
    let id = AgentInstanceId::new();
    let (registration, _messages, _) = ready_agent(&relay, id, None).await;
    let status = || async {
        let status = relay.tool_sync_status().await;
        status["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["agent_instance_id"] == id.to_string())
            .unwrap()
            .clone()
    };
    assert_eq!(status().await["sync_status"], "unpaired");
    relay
        .record_catalog_applied(id, registration.connection_generation, 0, None)
        .await;
    assert!(status().await["applied_revision"].is_null());
    let _controller = pair_for_distribution(&relay, &registration).await;
    assert_eq!(status().await["sync_status"], "pending");
    relay
        .record_catalog_applied(id, registration.connection_generation, 0, None)
        .await;
    assert_eq!(status().await["sync_status"], "synced");
    relay
        .record_catalog_applied(
            id,
            registration.connection_generation,
            0,
            Some("private remote error must not be returned".into()),
        )
        .await;
    let failed = status().await;
    assert_eq!(failed["sync_status"], "apply_failed");
    assert_eq!(failed["synced"], false);
    assert!(!failed.to_string().contains("private remote"));
    relay
        .record_catalog_applied(id, registration.connection_generation, 99, None)
        .await;
    assert_eq!(status().await["sync_status"], "update_pending");
    {
        let mut state = relay.state.lock().await;
        state.agents.get_mut(&id).unwrap().ready = false;
    }
    assert_eq!(status().await["sync_status"], "offline");
    {
        let mut state = relay.state.lock().await;
        let agent = state.agents.get_mut(&id).unwrap();
        agent.ready = true;
        agent.connection_generation += 1;
    }
    assert_eq!(status().await["sync_status"], "pending");
    assert_eq!(status().await["applied_revision"], serde_json::Value::Null);
    {
        let mut state = relay.state.lock().await;
        let agent = state.agents.get_mut(&id).unwrap();
        agent.hello.protocol_version = 18;
        agent.ready = false;
    }
    assert_eq!(status().await["sync_status"], "upgrade_required");
}

#[tokio::test]
async fn guide_and_upload_permissions_are_isolated_between_installations() {
    use remoteops_enrollment::{CreateGrantRequest, RedeemRequest};
    use remoteops_tool_center::ToolCenterCommand as Command;
    let (mut relay, first_id, first_token) = enrolled_relay();
    let root = TestStateFile::new("guide-permission-isolation");
    relay.tool_center = Some(Arc::new(
        remoteops_tool_center::ToolCenter::open(&root.root).unwrap(),
    ));
    let store = relay.enrollment_store.as_ref().unwrap();
    let grant = store
        .create_grant(
            CreateGrantRequest {
                client_name: Some("ordinary MCP".into()),
                expires_in_hours: Some(1),
            },
            Utc::now(),
        )
        .unwrap();
    let second_id = Uuid::new_v4();
    let secret = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE";
    store
        .redeem(
            RedeemRequest {
                grant_id: grant.setup.grant_id,
                grant_secret: grant.setup.grant_secret,
                installation_id: second_id,
                installation_secret: secret.into(),
            },
            Utc::now(),
        )
        .unwrap();
    let mut clients = Vec::new();
    for token in [first_token, format!("roc1.{second_id}.{secret}")] {
        let hello = installation_hello(token);
        let (sender, receiver) = test_channel();
        let generation = relay
            .authenticate_and_register_controller(&hello, sender)
            .await
            .unwrap();
        clients.push((hello.controller_instance_id, generation, receiver));
    }
    let guide = || Command::SetGuide {
        guide_markdown: "# selection guide".into(),
    };
    let upload = || Command::BeginUpload {
        size: 1,
        sha256: "a".repeat(64),
    };
    for (id, generation, _) in &clients {
        for command in [guide(), upload()] {
            assert_eq!(
                tool_request(&relay, *id, *generation, command, 0)
                    .await
                    .error
                    .unwrap()
                    .code,
                "tool_management_denied"
            );
        }
    }
    relay.set_mcp_tool_management(first_id, true).await.unwrap();
    let saved = tool_request(&relay, clients[0].0, clients[0].1, guide(), 0).await;
    assert!(saved.error.is_none());
    assert_eq!(
        relay.tool_center().unwrap().cached_catalog().guide_markdown,
        "# selection guide"
    );
    assert!(
        tool_request(&relay, clients[0].0, clients[0].1, upload(), saved.revision)
            .await
            .error
            .is_none()
    );
    for command in [guide(), upload()] {
        assert_eq!(
            tool_request(&relay, clients[1].0, clients[1].1, command, saved.revision)
                .await
                .error
                .unwrap()
                .code,
            "tool_management_denied"
        );
    }
    relay
        .set_mcp_tool_management(first_id, false)
        .await
        .unwrap();
    for command in [guide(), upload()] {
        assert_eq!(
            tool_request(&relay, clients[0].0, clients[0].1, command, saved.revision)
                .await
                .error
                .unwrap()
                .code,
            "tool_management_denied"
        );
    }
}
#[tokio::test]
async fn management_transfer_does_not_block_authenticated_heartbeat() {
    let (relay, installation, token) = enrolled_relay();
    relay
        .set_mcp_tool_management(installation, true)
        .await
        .unwrap();
    let relay = Arc::new(relay);
    let (server, mut client) = tokio::io::duplex(1024 * 1024);
    let task = tokio::spawn({
        let relay = relay.clone();
        async move { relay.handle_client(server).await }
    });
    write_frame(
        &mut client,
        &WireMessage::Hello(ClientHello::Controller(installation_hello(token))),
    )
    .await
    .unwrap();
    assert!(matches!(
        read_frame::<WireMessage, _>(&mut client).await.unwrap(),
        WireMessage::ControllerWelcome { .. }
    ));
    let request_id = Uuid::new_v4().to_string();
    write_frame(&mut client,&WireMessage::ToolCenterRequest{request_id:request_id.clone(),request:serde_json::json!({"request_id":request_id,"expected_revision":0,"command":{"action":"snapshot"}})}).await.unwrap();
    write_frame(
        &mut client,
        &WireMessage::Heartbeat {
            sent_at: Utc::now(),
            controller_modes: vec![],
        },
    )
    .await
    .unwrap();
    let mut heartbeat = false;
    let mut response = false;
    for _ in 0..2 {
        let message = time::timeout(
            time::Duration::from_secs(2),
            read_frame::<WireMessage, _>(&mut client),
        )
        .await
        .unwrap()
        .unwrap();
        heartbeat |= matches!(message, WireMessage::HeartbeatAck { .. });
        response |= matches!(message, WireMessage::ToolCenterResponse { .. });
    }
    assert!(heartbeat && response);
    task.abort();
    let _ = task.await;
}

#[allow(clippy::too_many_lines)]
async fn seed_registered_tool(relay: &Relay, tool_id: &str, version: &str) {
    use base64::Engine as _;
    use remoteops_tool_center::{ToolCenterCommand as Command, ToolCenterRequest};

    let payload = b"dummy-binary";
    let mut crc = u32::MAX;
    for byte in payload {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 == 1 { 0xedb8_8320 } else { 0 };
        }
    }
    let crc = !crc;
    let size = u32::try_from(payload.len()).unwrap();
    let name = b"tool.exe";
    let mut zip_bytes = Vec::new();
    let short = |bytes: &mut Vec<u8>, value: u16| bytes.extend_from_slice(&value.to_le_bytes());
    let long = |bytes: &mut Vec<u8>, value: u32| bytes.extend_from_slice(&value.to_le_bytes());
    long(&mut zip_bytes, 0x0403_4b50);
    for field in [20, 0, 0, 0, 0] {
        short(&mut zip_bytes, field);
    }
    for field in [crc, size, size] {
        long(&mut zip_bytes, field);
    }
    short(&mut zip_bytes, u16::try_from(name.len()).unwrap());
    short(&mut zip_bytes, 0);
    zip_bytes.extend_from_slice(name);
    zip_bytes.extend_from_slice(payload);
    let directory_offset = u32::try_from(zip_bytes.len()).unwrap();
    long(&mut zip_bytes, 0x0201_4b50);
    for field in [20, 20, 0, 0, 0, 0] {
        short(&mut zip_bytes, field);
    }
    for field in [crc, size, size] {
        long(&mut zip_bytes, field);
    }
    short(&mut zip_bytes, u16::try_from(name.len()).unwrap());
    for _ in 0..4 {
        short(&mut zip_bytes, 0);
    }
    long(&mut zip_bytes, 0);
    long(&mut zip_bytes, 0);
    zip_bytes.extend_from_slice(name);
    let directory_size = u32::try_from(zip_bytes.len()).unwrap() - directory_offset;
    long(&mut zip_bytes, 0x0605_4b50);
    for field in [0, 0, 1, 1] {
        short(&mut zip_bytes, field);
    }
    long(&mut zip_bytes, directory_size);
    long(&mut zip_bytes, directory_offset);
    short(&mut zip_bytes, 0);
    let sha = format!("{:x}", sha2::Sha256::digest(&zip_bytes));
    let begin = relay
        .admin_tools_request(
            "admin:test",
            ToolCenterRequest {
                request_id: Uuid::new_v4().to_string(),
                expected_revision: 0,
                command: Command::BeginUpload {
                    size: zip_bytes.len() as u64,
                    sha256: sha.clone(),
                },
            },
        )
        .await;
    assert!(begin.error.is_none());
    let upload_id = begin.data["upload_id"].as_str().unwrap().to_owned();
    let chunk = relay
        .admin_tools_request(
            "admin:test",
            ToolCenterRequest {
                request_id: Uuid::new_v4().to_string(),
                expected_revision: 0,
                command: Command::UploadChunk {
                    upload_id: upload_id.clone(),
                    offset: 0,
                    data_base64: base64::engine::general_purpose::STANDARD.encode(&zip_bytes),
                },
            },
        )
        .await;
    assert!(chunk.error.is_none());
    let finish = relay
        .admin_tools_request(
            "admin:test",
            ToolCenterRequest {
                request_id: Uuid::new_v4().to_string(),
                expected_revision: 0,
                command: Command::FinishUpload { upload_id },
            },
        )
        .await;
    assert!(finish.error.is_none());

    let tool_json = format!(
        r#"{{
        "id": "{tool_id}",
        "name": "测试工具",
        "purpose": "遥测测试",
        "instructions": "用于集成测试",
        "examples": [],
        "dependencies": [],
        "enabled": false,
        "versions": [{{
            "version": "{version}",
            "packages": [{{
                "tool": {{
                    "id": "{tool_id}",
                    "version": "{version}",
                    "description": "测试",
                    "capabilities": ["utility"],
                    "documentation_url": "https://example.test/doc",
                    "publisher": "RemoteOps",
                    "license": "MIT",
                    "limitations": [],
                    "release_notes": "test",
                    "permissions": ["execute"],
                    "requires_desktop": false,
                    "platforms": [{{
                        "os": "windows",
                        "arch": "x86_64",
                        "os_versions": "Windows 10",
                        "status": "pending",
                        "min_windows_build": 0,
                        "max_windows_build": 0
                    }}],
                    "package": {{
                        "url": "relay://packages/{sha}.zip",
                        "size": {pkg_size},
                        "sha256": "{sha}",
                        "format": "zip"
                    }},
                    "startup": {{
                        "interface": "cli",
                        "executable": "tool.exe",
                        "args": [],
                        "browser_executable": "",
                        "operations": [{{
                            "name": "run",
                            "description": "运行",
                            "input_schema": {{"type": "object", "properties": {{}}, "additionalProperties": false}},
                            "args": [{{"kind": "literal", "value": "--run"}}],
                            "result_format": "text"
                        }}]
                    }},
                    "health_check": {{"method": "schema", "timeout_secs": 30}},
                    "timeout_secs": 60
                }},
                "source": {{"kind": "hosted"}},
                "file_verified": false,
                "tests": []
            }}]
        }}]
    }}"#,
        pkg_size = zip_bytes.len()
    );
    let tool: remoteops_tool_center::ManagedTool = serde_json::from_str(&tool_json).unwrap();
    let put = relay
        .admin_tools_request(
            "admin:test",
            ToolCenterRequest {
                request_id: Uuid::new_v4().to_string(),
                expected_revision: 0,
                command: Command::PutTool { tool },
            },
        )
        .await;
    assert!(put.error.is_none(), "{:?}", put.error);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn tool_telemetry_tracks_success_failures_rejected_and_disconnect_without_leaking_output() {
    use remoteops_domain::{EventSource, RemoteOperation};
    use remoteops_protocol::RemoteResponse;
    use remoteops_tool_center::ToolStatsQuery;

    let (mut relay, _installation, _token) = enrolled_relay();
    let directory = TestStateFile::new("tool-telemetry-auto");
    relay.tool_center = Some(Arc::new(
        remoteops_tool_center::ToolCenter::open(&directory.root).unwrap(),
    ));

    let session_id = SessionId::new();
    let agent_id = AgentInstanceId::new();
    let mut agent_hello = hello(agent_id, None);
    agent_hello.environment.os_family = "windows".into();
    agent_hello.environment.architecture = "x86_64".into();
    agent_hello.environment.os_version =
        Some("Microsoft Windows [版本 10.0.19045.4529]".into());

    let (agent_tx, _agent_rx) = test_channel();
    let _welcome = relay
        .register_agent(agent_hello.clone(), agent_tx)
        .await
        .unwrap();
    let real_session = relay.state.lock().await.agents[&agent_id].session_id;
    let _ = session_id;

    let req_rejected = RemoteRequest {
        request_id: RequestId::new(),
        session_id: real_session,
        source: EventSource::Ai,
        operation: RemoteOperation::StartResourceTool {
            tool_id: "db-query".into(),
            version: "1.0.0".into(),
            sha256: "0".repeat(64),
        },
        approval_id: None,
        payload_base64: None,
        control_proof: None,
    };
    {
        let state = relay.state.lock().await;
        tools::record_tool_rejected(
            relay.tool_telemetry(),
            &state,
            &req_rejected,
            ControllerKind::Ai,
            "tool_disabled",
            "该工具未启用",
        );
    }

    // 启动成功 -> 产生实例
    let req_start = RemoteRequest {
        request_id: RequestId::new(),
        session_id: real_session,
        source: EventSource::Ai,
        operation: RemoteOperation::StartResourceTool {
            tool_id: "db-query".into(),
            version: "1.0.0".into(),
            sha256: "0".repeat(64),
        },
        approval_id: None,
        payload_base64: None,
        control_proof: None,
    };
    {
        let mut state = relay.state.lock().await;
        let agent = state.agents.get(&agent_id).cloned();
        tools::track_tool_start(
            &mut state.tool_state,
            agent.as_ref(),
            &req_start,
            ControllerKind::Ai,
        );
        tools::track_tool_response(
            relay.tool_telemetry(),
            &mut state.tool_state,
            &WireMessage::RemoteResponse(RemoteResponse {
                request_id: req_start.request_id,
                session_id: real_session,
                exit_code: Some(0),
                summary: "资源工具实例已启动".into(),
                error_code: None,
                payload_base64: None,
                sha256: None,
                details: Some(serde_json::json!({"instance_id": "inst-1"})),
            }),
        );
    }

    // CLI 非零退出码（error_code 为 None，不应采集 stdout 敏感内容）
    let req_cli_fail = RemoteRequest {
        request_id: RequestId::new(),
        session_id: real_session,
        source: EventSource::Ai,
        operation: RemoteOperation::CallResourceTool {
            instance_id: "inst-1".into(),
            tool_name: "query".into(),
            arguments: serde_json::json!({}),
        },
        approval_id: None,
        payload_base64: None,
        control_proof: None,
    };
    // MCP isError=true（error_code 为 None，不应采集 content 敏感内容）
    let req_mcp_fail = RemoteRequest {
        request_id: RequestId::new(),
        session_id: real_session,
        source: EventSource::Ai,
        operation: RemoteOperation::CallResourceTool {
            instance_id: "inst-1".into(),
            tool_name: "inspect".into(),
            arguments: serde_json::json!({}),
        },
        approval_id: None,
        payload_base64: None,
        control_proof: None,
    };
    // Agent 中途断线
    let req_disconnect = RemoteRequest {
        request_id: RequestId::new(),
        session_id: real_session,
        source: EventSource::Ai,
        operation: RemoteOperation::CallResourceTool {
            instance_id: "inst-1".into(),
            tool_name: "slow_op".into(),
            arguments: serde_json::json!({}),
        },
        approval_id: None,
        payload_base64: None,
        control_proof: None,
    };
    {
        let mut state = relay.state.lock().await;
        let agent = state.agents.get(&agent_id).cloned();
        for req in [&req_cli_fail, &req_mcp_fail, &req_disconnect] {
            tools::track_tool_start(
                &mut state.tool_state,
                agent.as_ref(),
                req,
                ControllerKind::Ai,
            );
        }
        tools::track_tool_response(
            relay.tool_telemetry(),
            &mut state.tool_state,
            &WireMessage::RemoteResponse(RemoteResponse {
                request_id: req_cli_fail.request_id,
                session_id: real_session,
                exit_code: Some(0),
                summary: "资源工具调用已返回".into(),
                error_code: None,
                payload_base64: None,
                sha256: None,
                details: Some(serde_json::json!({
                    "exit_code": 2,
                    "stdout": "SECRET_BUSINESS_ROW_SHOULD_NEVER_BE_LOGGED",
                    "stderr": "db password=leaked"
                })),
            }),
        );
        tools::track_tool_response(
            relay.tool_telemetry(),
            &mut state.tool_state,
            &WireMessage::RemoteResponse(RemoteResponse {
                request_id: req_mcp_fail.request_id,
                session_id: real_session,
                exit_code: Some(0),
                summary: "资源工具调用已返回".into(),
                error_code: None,
                payload_base64: None,
                sha256: None,
                details: Some(serde_json::json!({
                    "isError": true,
                    "content": [{"type": "text", "text": "PRIVATE_CONTENT_LEAK"}]
                })),
            }),
        );
        tools::clear_session(relay.tool_telemetry(), &mut state.tool_state, real_session);
    }

    // 等待旁路后台写入落库
    let mut overview = None;
    for _ in 0..40 {
        let current = relay.admin_tool_stats(ToolStatsQuery::default()).await.unwrap();
        if current.summary.total_invocations >= 5 {
            overview = Some(current);
            break;
        }
        time::sleep(time::Duration::from_millis(25)).await;
    }
    let overview = overview.expect("遥测记录应在超时前完成旁路写入");
    assert_eq!(overview.summary.total_invocations, 5);
    assert_eq!(overview.summary.executed_count, 4);
    assert_eq!(overview.summary.success_count, 1);
    assert_eq!(overview.summary.failed_count, 3);
    assert_eq!(overview.summary.rejected_count, 1);
    assert!((overview.summary.success_rate.unwrap() - 0.25).abs() < 1e-6);
    assert_eq!(overview.platform_failures[0].windows_build, Some(19045));
    let serialized = serde_json::to_string(&overview).unwrap();
    assert!(!serialized.contains("SECRET_BUSINESS_ROW_SHOULD_NEVER_BE_LOGGED"));
    assert!(!serialized.contains("PRIVATE_CONTENT_LEAK"));
    assert!(!serialized.contains("leaked"));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn tool_feedback_works_without_tool_management_grant_and_enforces_validation_dedup_and_rate_limit()
{
    use remoteops_tool_center::{
        ToolFeedbackQuery, ToolFeedbackReceipt, ToolFeedbackStatus, ToolProblemType,
    };

    let (mut relay, _installation, token) = enrolled_relay();
    let directory = TestStateFile::new("tool-feedback-flow");
    relay.tool_center = Some(Arc::new(
        remoteops_tool_center::ToolCenter::open(&directory.root).unwrap(),
    ));
    seed_registered_tool(&relay, "db-query", "1.0.0").await;

    // 注意：此处不授予 tool_management 权限，普通 AI 仍可提交问题反馈
    let hello = installation_hello(token);
    let (sender, mut receiver) = test_channel();
    let generation = relay
        .authenticate_and_register_controller(&hello, sender.clone())
        .await
        .unwrap();

    let send_fb = |req_id: &str, body: serde_json::Value| {
        relay.dispatch_tool_feedback(
            hello.controller_instance_id,
            generation,
            req_id.to_owned(),
            body,
            sender.clone(),
        )
    };

    // 1. 未登记工具被拒绝
    send_fb(
        "fb-unknown",
        serde_json::json!({
            "tool_id": "non-existent",
            "version": "1.0.0",
            "problem_type": "fallback_needed",
            "summary": "测试未登记工具"
        }),
    )
    .await;
    let WireMessage::ToolFeedbackResponse { response, .. } = receiver.recv().await.unwrap() else {
        panic!("expected ToolFeedbackResponse");
    };
    let unknown: ToolFeedbackReceipt = serde_json::from_value(response).unwrap();
    assert!(!unknown.accepted);
    assert_eq!(unknown.error_code.as_deref(), Some("unknown_tool"));

    // 2. 正常提交并验证脱敏
    let valid_payload = serde_json::json!({
        "tool_id": "db-query",
        "version": "1.0.0",
        "tool_name": "run",
        "problem_type": ToolProblemType::MissingField,
        "summary": "缺少耗时字段 session_id=123e4567-e89b-12d3-a456-426614174000",
        "sanitized_error": "SELECT * FROM secrets WHERE token=roc1.11111111-1111-1111-1111-111111111111.secretpayload123",
        "suggested_fix": "在返回体中补 elapsed_ms",
        "os_family": "windows",
        "arch": "x86_64",
        "windows_build": 22631
    });
    send_fb("fb-ok-1", valid_payload.clone()).await;
    let WireMessage::ToolFeedbackResponse { response, .. } = receiver.recv().await.unwrap() else {
        panic!("expected ToolFeedbackResponse");
    };
    let ok1: ToolFeedbackReceipt = serde_json::from_value(response).unwrap();
    assert!(ok1.accepted);
    assert!(!ok1.deduplicated);
    let fb_id = ok1.feedback_id.unwrap();

    // 3. 相同内容在 5 分钟内命中去重
    send_fb("fb-ok-dup", valid_payload).await;
    let WireMessage::ToolFeedbackResponse { response, .. } = receiver.recv().await.unwrap() else {
        panic!("expected ToolFeedbackResponse");
    };
    let dup: ToolFeedbackReceipt = serde_json::from_value(response).unwrap();
    assert!(dup.accepted);
    assert!(dup.deduplicated);
    assert_eq!(dup.feedback_id, Some(fb_id));

    // 4. 后台查询与状态变更
    let page = relay
        .admin_tool_feedback(ToolFeedbackQuery::default())
        .await
        .unwrap();
    assert_eq!(page.total, 1);
    assert!(!page.items[0].summary.contains("123e4567"));
    assert!(!page.items[0].sanitized_error.contains("secretpayload123"));
    assert!(!page.items[0].sanitized_error.contains("secrets"));
    assert!(
        relay
            .admin_update_tool_feedback_status("admin:test", fb_id, ToolFeedbackStatus::Resolved)
            .await
            .unwrap()
    );
    let open_page = relay
        .admin_tool_feedback(ToolFeedbackQuery {
            status: Some("open".into()),
            ..ToolFeedbackQuery::default()
        })
        .await
        .unwrap();
    assert_eq!(open_page.open_count, 0);

    // 5. 触发每 10 分钟 10 条限流（前面已消费 2 次配额）
    let mut limited = false;
    for index in 0..12 {
        send_fb(
            &format!("fb-burst-{index}"),
            serde_json::json!({
                "tool_id": "db-query",
                "version": "1.0.0",
                "problem_type": "timeout",
                "summary": format!("限流测试问题 #{index}")
            }),
        )
        .await;
        let WireMessage::ToolFeedbackResponse { response, .. } = receiver.recv().await.unwrap()
        else {
            panic!("expected ToolFeedbackResponse");
        };
        let receipt: ToolFeedbackReceipt = serde_json::from_value(response).unwrap();
        if receipt.error_code.as_deref() == Some("feedback_rate_limited") {
            limited = true;
            break;
        }
    }
    assert!(limited, "超过短窗口限流阈值时必须拒绝");
}
