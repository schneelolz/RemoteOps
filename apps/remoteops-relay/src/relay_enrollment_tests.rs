fn enrolled_relay() -> (Relay, Uuid, String) {
    use remoteops_enrollment::{AdvertisedEndpoints, CreateGrantRequest, RedeemRequest};
    let mut relay = relay(Duration::minutes(10));
    let store = EnrollmentStore::in_memory(test_owner_id()).unwrap();
    store
        .set_settings(AdvertisedEndpoints {
            enrollment_url: "https://relay.example.test/api/mcp/enroll".to_owned(),
            relay: "relay.example.test:7443".to_owned(),
            server_name: "relay.example.test".to_owned(),
            relay_ca_pem: None,
            enrollment_ca_pem: None,
        })
        .unwrap();
    let now = Utc::now();
    let grant = store
        .create_grant(
            CreateGrantRequest {
                client_name: Some("test MCP".to_owned()),
                expires_in_hours: Some(1),
            },
            now,
        )
        .unwrap();
    let id = Uuid::new_v4();
    let secret = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE";
    store
        .redeem(
            RedeemRequest {
                grant_id: grant.setup.grant_id,
                grant_secret: grant.setup.grant_secret,
                installation_id: id,
                installation_secret: secret.to_owned(),
            },
            now,
        )
        .unwrap();
    relay.enrollment_store = Some(Arc::new(store));
    (relay, id, format!("roc1.{id}.{secret}"))
}

fn installation_hello(token: String) -> ControllerHello {
    ControllerHello {
        protocol_version: PROTOCOL_VERSION,
        controller_instance_id: ControllerInstanceId::new(),
        owner_id: test_owner_id(),
        kind: ControllerKind::Ai,
        auth_token: token,
        hostname: None,
        mac_address: None,
    }
}

#[tokio::test]
async fn enrolled_credential_is_owner_bound_ai_only_and_grants_no_sessions() {
    let (relay, installation_id, token) = enrolled_relay();
    let mut hello = installation_hello(token);
    assert_eq!(
        relay.authenticate_controller(&hello).unwrap(),
        Some(installation_id)
    );
    hello.kind = ControllerKind::Human;
    assert!(relay.authenticate_controller(&hello).is_err());
    hello.kind = ControllerKind::Ai;
    hello.owner_id = other_owner_id();
    assert!(relay.authenticate_controller(&hello).is_err());
    hello.owner_id = test_owner_id();
    let (sender, _receiver) = test_channel();
    relay
        .authenticate_and_register_controller(&hello, sender)
        .await
        .unwrap();
    let state = relay.state.lock().await;
    let controller = state
        .controllers
        .get(&hello.controller_instance_id)
        .unwrap();
    assert_eq!(controller.kind, ControllerKind::Ai);
    assert_eq!(controller.installation_id, Some(installation_id));
    assert!(controller.sessions.is_empty());
    assert!(state.session_bindings.is_empty());
    assert!(state.agents.is_empty());
    assert!(state.approvals.is_empty());
}

#[tokio::test]
async fn revoking_installation_disconnects_every_connection_and_clears_bindings_approvals() {
    let (relay, installation_id, token) = enrolled_relay();
    let (agent, mut agent_receiver, session_id) =
        ready_agent(&relay, AgentInstanceId::new(), None).await;
    let hello = installation_hello(token.clone());
    let (sender, _receiver, closed) = outbound_channel();
    let generation = relay
        .authenticate_and_register_controller(&hello, sender)
        .await
        .unwrap();
    let second = installation_hello(token.clone());
    let (sender, _receiver_two, closed_two) = outbound_channel();
    relay
        .authenticate_and_register_controller(&second, sender)
        .await
        .unwrap();
    let (legacy_id, _, _legacy_receiver) = register_controller(&relay, ControllerKind::Human).await;
    let paired = relay
        .pair_controller(
            hello.controller_instance_id,
            generation,
            PairRequest {
                expected_agent_id: None,
                connection_resume_token: None,
                expected_session_id: None,
                request_id: RequestId::new(),
                pairing_code: agent.welcome.pairing_code,
                permission_mode: PermissionMode::ApprovalRequired,
            },
        )
        .await;
    assert_eq!(
        paired.connection.unwrap().permission_mode,
        PermissionMode::ApprovalRequired
    );
    while agent_receiver.try_recv().is_ok() {}
    let approval = relay
        .request_approval(
            hello.controller_instance_id,
            generation,
            ApprovalRequest {
                request_id: RequestId::new(),
                session_id,
                operation: run_command("Remove-Item C:\\temp\\a.txt", false),
            },
        )
        .await;
    assert_eq!(approval.state, ApprovalState::Pending);
    assert!(!relay.state.lock().await.approvals.is_empty());
    assert!(relay.revoke_mcp_client(installation_id).await.unwrap());
    assert!(!relay.revoke_mcp_client(installation_id).await.unwrap());
    time::timeout(time::Duration::from_secs(1), closed.notified())
        .await
        .unwrap();
    time::timeout(time::Duration::from_secs(1), closed_two.notified())
        .await
        .unwrap();
    let state = relay.state.lock().await;
    assert!(
        !state
            .controllers
            .contains_key(&hello.controller_instance_id)
    );
    assert!(
        !state
            .controllers
            .contains_key(&second.controller_instance_id)
    );
    assert!(
        state.controllers.contains_key(&legacy_id),
        "unrelated legacy controller remains connected"
    );
    assert!(!state.session_bindings.contains_key(&session_id));
    assert!(state.approvals.is_empty());
    assert!(
        matches!(agent_receiver.try_recv(), Ok(WireMessage::ControllerBindingRevoked { session_id: revoked, .. }) if revoked == session_id)
    );
    drop(state);
    assert!(
        relay
            .authenticate_controller(&installation_hello(token))
            .is_err()
    );
}

#[tokio::test]
async fn revoke_serializes_with_authentication_waiting_to_register() {
    let (relay, installation_id, token) = enrolled_relay();
    let relay = Arc::new(relay);
    // Stop registration at the state lock after authentication while it holds the gate.
    let state = relay.state.lock().await;
    let registering_relay = relay.clone();
    let registering = tokio::spawn(async move {
        let hello = installation_hello(token);
        let id = hello.controller_instance_id;
        let (sender, receiver, closed) = outbound_channel();
        let generation = registering_relay
            .authenticate_and_register_controller(&hello, sender)
            .await;
        (id, generation, receiver, closed)
    });
    loop {
        if relay.enrollment_gate.try_lock().is_err() {
            break;
        }
        tokio::task::yield_now().await;
    }
    let revoking_relay = relay.clone();
    let revoking =
        tokio::spawn(async move { revoking_relay.revoke_mcp_client(installation_id).await });
    tokio::task::yield_now().await;
    assert!(
        !revoking.is_finished(),
        "revoke must wait until registration can be removed"
    );
    drop(state);
    let (id, result, _receiver, closed) = registering.await.unwrap();
    assert!(result.is_ok());
    assert!(revoking.await.unwrap().unwrap());
    assert!(!relay.state.lock().await.controllers.contains_key(&id));
    time::timeout(time::Duration::from_secs(1), closed.notified())
        .await
        .unwrap();
}

#[tokio::test]
async fn registration_queued_after_revoke_cannot_resurrect_installation() {
    let (relay, installation_id, token) = enrolled_relay();
    let relay = Arc::new(relay);
    let gate = relay.enrollment_gate.lock().await;
    let revoking_relay = relay.clone();
    let revoking =
        tokio::spawn(async move { revoking_relay.revoke_mcp_client(installation_id).await });
    tokio::task::yield_now().await;
    let registering_relay = relay.clone();
    let registering = tokio::spawn(async move {
        let (sender, _receiver) = test_channel();
        registering_relay
            .authenticate_and_register_controller(&installation_hello(token), sender)
            .await
    });
    tokio::task::yield_now().await;
    drop(gate);
    assert!(revoking.await.unwrap().unwrap());
    assert!(registering.await.unwrap().is_err());
    assert!(relay.state.lock().await.controllers.is_empty());
}

#[tokio::test]
async fn revoke_closes_actual_controller_stream_without_another_incoming_frame() {
    let (relay, installation_id, token) = enrolled_relay();
    let relay = Arc::new(relay);
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let serving_relay = relay.clone();
    let serving = tokio::spawn(async move { serving_relay.handle_client(server).await });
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
    assert!(relay.revoke_mcp_client(installation_id).await.unwrap());
    let result = time::timeout(
        time::Duration::from_secs(1),
        read_frame::<WireMessage, _>(&mut client),
    )
    .await
    .unwrap();
    assert!(
        result.is_err(),
        "revoked connection must close without waiting for a heartbeat"
    );
    serving.await.unwrap().unwrap();
}

#[test]
fn installation_prefix_cannot_restore_shared_ai_token_authentication() {
    let mut relay = Relay::new(
        Duration::minutes(10),
        15,
        test_owner_id(),
        "roc1.legacy-human-token-with-at-least-32-bytes".to_owned(),
        "roc1.legacy-ai-token-with-at-least-32-bytes".to_owned(),
    );
    let store = EnrollmentStore::in_memory(test_owner_id()).unwrap();
    store.set_allow_legacy_token(false).unwrap();
    relay.enrollment_store = Some(Arc::new(store));
    let mut hello = installation_hello("roc1.legacy-ai-token-with-at-least-32-bytes".to_owned());
    assert!(relay.authenticate_controller(&hello).is_err());
    hello.kind = ControllerKind::Human;
    hello.auth_token = "roc1.legacy-human-token-with-at-least-32-bytes".to_owned();
    assert_eq!(relay.authenticate_controller(&hello).unwrap(), None);
}

#[tokio::test]
async fn shared_ai_token_is_rejected_before_stream_registration() {
    let (relay, _, _) = enrolled_relay();
    relay.set_allow_legacy_token(false).await.unwrap();
    let relay = Arc::new(relay);
    let (mut client, server) = tokio::io::duplex(4096);
    let serving_relay = relay.clone();
    let serving = tokio::spawn(async move { serving_relay.handle_client(server).await });
    write_frame(
        &mut client,
        &WireMessage::Hello(ClientHello::Controller(installation_hello(
            AI_TOKEN.to_owned(),
        ))),
    )
    .await
    .unwrap();
    let error = time::timeout(time::Duration::from_secs(1), serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("旧 AI Token 接入已禁用"));
    assert!(!error.to_string().contains(AI_TOKEN));
    assert!(relay.state.lock().await.controllers.is_empty());
    assert!(
        time::timeout(
            time::Duration::from_secs(1),
            read_frame::<WireMessage, _>(&mut client),
        )
        .await
        .unwrap()
        .is_err(),
        "旧 Token 不能收到连接欢迎帧"
    );
}

#[test]
fn corrupted_enrollment_database_refuses_relay_startup() {
    let files = TestStateFile::new("corrupt-enrollment");
    drop(persisted_relay(&files.path, Duration::minutes(10)).unwrap());
    std::fs::write(
        enrollment_database_path(&files.path),
        b"not a sqlite database",
    )
    .unwrap();
    assert!(persisted_relay(&files.path, Duration::minutes(10)).is_err());
}

#[test]
fn sqlite_suffix_in_legacy_json_filename_keeps_enrollment_database_distinct() {
    let files = TestStateFile::new("sqlite-suffix-json");
    let state_path = files.root.join("custom-state.sqlite3");
    let database_path = enrollment_database_path(&state_path);
    assert_eq!(
        database_path,
        files.root.join("custom-state.sqlite3.mcp.sqlite3")
    );
    assert_eq!(
        enrollment_database_path(&files.path),
        files.root.join("relay-state.json.mcp.sqlite3")
    );
    drop(persisted_relay(&state_path, Duration::minutes(10)).unwrap());
    let original: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    assert!(
        std::fs::read(&database_path)
            .unwrap()
            .starts_with(b"SQLite format 3\0")
    );
    drop(persisted_relay(&state_path, Duration::minutes(10)).unwrap());
    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
    assert_eq!(
        original, restored,
        "legacy JSON must remain readable and unchanged on restart"
    );
}

#[tokio::test]
async fn legacy_token_policy_defaults_to_allow_and_survives_relay_restart() {
    let files = TestStateFile::new("legacy-policy");
    let hello = installation_hello(AI_TOKEN.to_owned());
    {
        let relay = persisted_relay(&files.path, Duration::minutes(10)).unwrap();
        assert!(relay.allow_legacy_token().unwrap());
        assert_eq!(relay.authenticate_controller(&hello).unwrap(), None);
        relay.set_allow_legacy_token(false).await.unwrap();
    }
    let relay = persisted_relay(&files.path, Duration::minutes(10)).unwrap();
    assert!(!relay.allow_legacy_token().unwrap());
    assert!(relay.authenticate_controller(&hello).is_err());
    assert!(!relay.admin_snapshot().await.identity.allow_legacy_token);
    relay.set_allow_legacy_token(true).await.unwrap();
    assert_eq!(relay.authenticate_controller(&hello).unwrap(), None);
}

#[tokio::test]
async fn disable_legacy_token_cleans_only_legacy_ai_connections_and_their_authority() {
    let (relay, _, token) = enrolled_relay();
    let (agent, mut agent_receiver, session_id) =
        ready_agent(&relay, AgentInstanceId::new(), None).await;
    let old = installation_hello(AI_TOKEN.to_owned());
    let (sender, _old_receiver, closed) = outbound_channel();
    let generation = relay
        .authenticate_and_register_controller(&old, sender)
        .await
        .unwrap();
    let second = installation_hello(AI_TOKEN.to_owned());
    let (sender, _second_receiver, closed_two) = outbound_channel();
    relay
        .authenticate_and_register_controller(&second, sender)
        .await
        .unwrap();
    let independent = installation_hello(token.clone());
    let (sender, _independent_receiver, independent_closed) = outbound_channel();
    relay
        .authenticate_and_register_controller(&independent, sender)
        .await
        .unwrap();
    let (human, _, _human_receiver) = register_controller(&relay, ControllerKind::Human).await;
    let paired = relay
        .pair_controller(
            old.controller_instance_id,
            generation,
            PairRequest {
                expected_agent_id: None,
                connection_resume_token: None,
                expected_session_id: None,
                request_id: RequestId::new(),
                pairing_code: agent.welcome.pairing_code,
                permission_mode: PermissionMode::ApprovalRequired,
            },
        )
        .await;
    assert!(paired.connection.is_some());
    while agent_receiver.try_recv().is_ok() {}
    let approval = relay
        .request_approval(
            old.controller_instance_id,
            generation,
            ApprovalRequest {
                request_id: RequestId::new(),
                session_id,
                operation: run_command("Remove-Item C:\\temp\\a.txt", false),
            },
        )
        .await;
    assert_eq!(approval.state, ApprovalState::Pending);
    relay.set_allow_legacy_token(false).await.unwrap();
    time::timeout(time::Duration::from_secs(1), closed.notified())
        .await
        .unwrap();
    time::timeout(time::Duration::from_secs(1), closed_two.notified())
        .await
        .unwrap();
    assert!(
        matches!(agent_receiver.try_recv(), Ok(WireMessage::ControllerBindingRevoked { session_id: id, .. }) if id == session_id)
    );
    {
        let state = relay.state.lock().await;
        assert!(!state.controllers.contains_key(&old.controller_instance_id));
        assert!(
            !state
                .controllers
                .contains_key(&second.controller_instance_id)
        );
        assert!(
            state
                .controllers
                .contains_key(&independent.controller_instance_id)
        );
        assert!(state.controllers.contains_key(&human));
        assert!(!state.session_bindings.contains_key(&session_id));
        assert!(state.approvals.is_empty());
    }
    assert!(
        time::timeout(
            time::Duration::from_millis(1),
            independent_closed.notified()
        )
        .await
        .is_err()
    );
    assert!(relay.authenticate_controller(&old).is_err());
    assert!(
        relay
            .authenticate_controller(&installation_hello(token))
            .is_ok()
    );
    let mut human_hello = installation_hello(HUMAN_TOKEN.to_owned());
    human_hello.kind = ControllerKind::Human;
    assert!(relay.authenticate_controller(&human_hello).is_ok());
    assert_legacy_reconnect_has_no_authority(&relay, &old).await;
}

async fn assert_legacy_reconnect_has_no_authority(relay: &Relay, hello: &ControllerHello) {
    relay.set_allow_legacy_token(true).await.unwrap();
    let (sender, _receiver) = test_channel();
    relay
        .authenticate_and_register_controller(hello, sender)
        .await
        .unwrap();
    let state = relay.state.lock().await;
    assert!(
        state.controllers[&hello.controller_instance_id]
            .sessions
            .is_empty()
    );
    assert!(state.session_bindings.is_empty());
    assert!(state.approvals.is_empty());
}

#[tokio::test]
async fn disabling_legacy_token_serializes_with_registration_already_authenticated() {
    let (relay, _, _) = enrolled_relay();
    let relay = Arc::new(relay);
    let state = relay.state.lock().await;
    let registering_relay = relay.clone();
    let registering = tokio::spawn(async move {
        let hello = installation_hello(AI_TOKEN.to_owned());
        let (sender, receiver, closed) = outbound_channel();
        let result = registering_relay
            .authenticate_and_register_controller(&hello, sender)
            .await;
        (hello.controller_instance_id, result, receiver, closed)
    });
    while relay.enrollment_gate.try_lock().is_ok() {
        tokio::task::yield_now().await;
    }
    let disabling_relay = relay.clone();
    let disabling =
        tokio::spawn(async move { disabling_relay.set_allow_legacy_token(false).await });
    tokio::task::yield_now().await;
    assert!(!disabling.is_finished());
    drop(state);
    let (id, result, _receiver, closed) = registering.await.unwrap();
    assert!(result.is_ok());
    disabling.await.unwrap().unwrap();
    assert!(!relay.state.lock().await.controllers.contains_key(&id));
    time::timeout(time::Duration::from_secs(1), closed.notified())
        .await
        .unwrap();
}

#[tokio::test]
async fn legacy_registration_waiting_after_disable_cannot_resurrect_connection() {
    let (relay, _, _) = enrolled_relay();
    let relay = Arc::new(relay);
    let gate = relay.enrollment_gate.lock().await;
    let disabling_relay = relay.clone();
    let disabling =
        tokio::spawn(async move { disabling_relay.set_allow_legacy_token(false).await });
    tokio::task::yield_now().await;
    let registering_relay = relay.clone();
    let registering = tokio::spawn(async move {
        let (sender, _receiver) = test_channel();
        registering_relay
            .authenticate_and_register_controller(&installation_hello(AI_TOKEN.to_owned()), sender)
            .await
    });
    tokio::task::yield_now().await;
    drop(gate);
    disabling.await.unwrap().unwrap();
    assert!(registering.await.unwrap().is_err());
    assert!(relay.state.lock().await.controllers.is_empty());
}

#[tokio::test]
async fn disabling_legacy_token_closes_actual_stream_without_an_incoming_frame() {
    let (relay, _, _) = enrolled_relay();
    let relay = Arc::new(relay);
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let serving_relay = relay.clone();
    let serving = tokio::spawn(async move { serving_relay.handle_client(server).await });
    write_frame(
        &mut client,
        &WireMessage::Hello(ClientHello::Controller(installation_hello(
            AI_TOKEN.to_owned(),
        ))),
    )
    .await
    .unwrap();
    assert!(matches!(
        read_frame::<WireMessage, _>(&mut client).await.unwrap(),
        WireMessage::ControllerWelcome { .. }
    ));
    relay.set_allow_legacy_token(false).await.unwrap();
    assert!(
        time::timeout(
            time::Duration::from_secs(1),
            read_frame::<WireMessage, _>(&mut client)
        )
        .await
        .unwrap()
        .is_err()
    );
    serving.await.unwrap().unwrap();
}

#[tokio::test]
async fn policy_storage_failure_does_not_disconnect_or_change_authentication() {
    let relay = relay(Duration::minutes(10));
    let hello = installation_hello(AI_TOKEN.to_owned());
    let (sender, _receiver, closed) = outbound_channel();
    relay
        .authenticate_and_register_controller(&hello, sender)
        .await
        .unwrap();
    assert!(relay.set_allow_legacy_token(false).await.is_err());
    assert!(relay.allow_legacy_token().unwrap());
    assert!(relay.authenticate_controller(&hello).is_ok());
    assert!(
        relay
            .state
            .lock()
            .await
            .controllers
            .contains_key(&hello.controller_instance_id)
    );
    assert!(
        time::timeout(time::Duration::from_millis(1), closed.notified())
            .await
            .is_err()
    );
}

#[test]
fn enabled_legacy_policy_does_not_allow_an_unconfigured_or_incorrect_token() {
    let mut relay = relay(Duration::minutes(10));
    relay.ai_controller_token.clear();
    assert!(relay.allow_legacy_token().unwrap());
    assert!(
        relay
            .authenticate_controller(&installation_hello(String::new()))
            .is_err()
    );
    assert!(
        relay
            .authenticate_controller(&installation_hello(AI_TOKEN.to_owned()))
            .is_err()
    );
}

#[tokio::test(start_paused = true)]
#[allow(clippy::too_many_lines)]
async fn revoking_installation_and_legacy_token_immediately_reclaims_portal_connections_and_compensates_on_fault() {
    use remoteops_portal::{CreateAssetRequest, CreatePrincipalRequest, IssueInvitationRequest};
    use remoteops_protocol::ManagedAgentEnrollment;

    let (mut relay, installation_id, enrolled_token) = enrolled_relay();
    let files = TestStateFile::new("portal-revoke-fault");
    std::fs::create_dir_all(&files.root).unwrap();
    let portal_db = files.root.join("portal.sqlite");
    let portal_store = Arc::new(PortalStore::open(&portal_db, test_owner_id()).unwrap());
    relay.portal_store = Some(portal_store.clone());

    let principal = relay
        .portal_create_principal(CreatePrincipalRequest {
            name: "opscenter-revoke-test".into(),
            owner_id: test_owner_id(),
            allowed_assets: vec!["host-enrolled".into(), "host-legacy".into()],
        })
        .await
        .unwrap();

    let mut target_sessions = Vec::new();
    for asset_name in ["host-enrolled", "host-legacy"] {
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                asset_id: asset_name.into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::ManagedOnDemand;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "portal-revoke-test".into(),
            name: asset_name.into(),
            run_mode: remoteops_domain::AgentRunMode::WindowsService,
            ..Default::default()
        });
        agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let (tx, _rx) = test_channel();
        let reg = relay.register_agent(agent_hello.clone(), tx).await.unwrap();
        assert!(relay.commit_agent_resume(agent_hello.agent_instance_id, reg.connection_generation).await);
        assert!(relay.finalize_agent_resume(agent_hello.agent_instance_id, reg.connection_generation).await.is_some());
        target_sessions.push((asset_name, agent_hello.agent_instance_id));
    }

    // 1. 注册安装 MCP 配对 host-enrolled 后主动断线（处于宽限期内），吊销安装应 0 秒回收其门户连接。
    let inv_enrolled = relay
        .portal_issue(
            &principal.token,
            "host-enrolled",
            IssueInvitationRequest {
                idempotency_key: Uuid::new_v4(),
                replace_active: false,
                expected_revision: None,
            },
        )
        .await
        .unwrap();
    let enrolled_hello = installation_hello(enrolled_token);
    let (tx_e, _rx_e, _closed_e) = outbound_channel();
    let gen_e = relay
        .authenticate_and_register_controller(&enrolled_hello, tx_e)
        .await
        .unwrap();
    let paired_e = relay
        .pair_controller(
            enrolled_hello.controller_instance_id,
            gen_e,
            PairRequest {
                expected_agent_id: None,
                expected_session_id: None,
                connection_resume_token: None,
                request_id: RequestId::new(),
                pairing_code: Some(AccessCode::parse(&inv_enrolled.code).unwrap()),
                permission_mode: PermissionMode::ControllerApproved,
            },
        )
        .await;
    assert!(paired_e.error.is_none());
    let resume_e = paired_e.connection_resume_token.unwrap();
    // 先断线进入宽限期，确认宽限期内仍 active。
    relay
        .remove_controller_before(enrolled_hello.controller_instance_id, gen_e, None)
        .await;
    assert!(
        relay
            .portal_status(&principal.token, "host-enrolled")
            .await
            .unwrap()["connection"]
            .is_object()
    );
    // 吊销安装应 0 秒立即关闭（即使之前已断线）。
    let changed = relay.revoke_mcp_client(installation_id).await.unwrap();
    assert!(changed);
    assert!(
        relay
            .portal_status(&principal.token, "host-enrolled")
            .await
            .unwrap()["connection"]
            .is_null()
    );
    // 重复调用 revoke_mcp_client(changed=false) 仍可安全完成且不抛错。
    assert!(!relay.revoke_mcp_client(installation_id).await.unwrap());
    // 吊销后即使立刻重发码也可签发，旧 resume_token 彻底失效。
    assert!(
        relay
            .portal_issue(
                &principal.token,
                "host-enrolled",
                IssueInvitationRequest {
                    idempotency_key: Uuid::new_v4(),
                    replace_active: false,
                    expected_revision: None,
                },
            )
            .await
            .is_ok()
    );
    assert!(portal_store.connection_for_token(&resume_e).is_err());

    // 2. 旧共享 AI Token 配对 host-legacy，同时注入门户库写入故障验证降级补偿与禁止重开。
    let inv_legacy = relay
        .portal_issue(
            &principal.token,
            "host-legacy",
            IssueInvitationRequest {
                idempotency_key: Uuid::new_v4(),
                replace_active: false,
                expected_revision: None,
            },
        )
        .await
        .unwrap();
    let legacy_hello = installation_hello(AI_TOKEN.to_owned());
    let (tx_l, _rx_l, closed_l) = outbound_channel();
    let gen_l = relay
        .authenticate_and_register_controller(&legacy_hello, tx_l)
        .await
        .unwrap();
    let paired_l = relay
        .pair_controller(
            legacy_hello.controller_instance_id,
            gen_l,
            PairRequest {
                expected_agent_id: None,
                expected_session_id: None,
                connection_resume_token: None,
                request_id: RequestId::new(),
                pairing_code: Some(AccessCode::parse(&inv_legacy.code).unwrap()),
                permission_mode: PermissionMode::ControllerApproved,
            },
        )
        .await;
    assert!(paired_l.error.is_none());

    // 注入 SQLite UPDATE 故障，模拟门户库暂时锁表/不可写。
    let raw_conn = rusqlite::Connection::open(&portal_db).unwrap();
    raw_conn
        .execute_batch(
            "CREATE TRIGGER reject_portal_close BEFORE UPDATE ON portal_connections \
             BEGIN SELECT RAISE(ABORT, 'injected_portal_fault'); END;",
        )
        .unwrap();

    // 禁用旧 AI Token 仍必须成功提交登记策略、摘除在线控制端，不得因门户写失败而抛错。
    relay.set_allow_legacy_token(false).await.unwrap();
    assert!(!relay.allow_legacy_token().unwrap());
    assert!(
        !relay
            .state
            .lock()
            .await
            .controllers
            .contains_key(&legacy_hello.controller_instance_id)
    );
    time::timeout(time::Duration::from_secs(1), closed_l.notified())
        .await
        .unwrap();
    assert!(relay.state.lock().await.portal_revoke_legacy_pending);

    // 门户补偿完成前，禁止重新启用旧 AI Token。
    assert!(relay.set_allow_legacy_token(true).await.is_err());
    assert!(!relay.allow_legacy_token().unwrap());

    // 解除门户故障后，后台 cleanup_expired 立即在 0 秒内补齐关停，之后才允许重新启用。
    raw_conn
        .execute_batch("DROP TRIGGER reject_portal_close;")
        .unwrap();
    relay.cleanup_expired().await;
    assert!(!relay.state.lock().await.portal_revoke_legacy_pending);
    assert!(
        relay
            .portal_status(&principal.token, "host-legacy")
            .await
            .unwrap()["connection"]
            .is_null()
    );
    relay.set_allow_legacy_token(true).await.unwrap();
    assert!(relay.allow_legacy_token().unwrap());
}

#[tokio::test(start_paused = true)]
#[allow(clippy::too_many_lines)]
async fn legacy_token_revocation_compensation_survives_relay_restart_and_blocks_reenable() {
    use remoteops_enrollment::{AdvertisedEndpoints, CreateGrantRequest, RedeemRequest};
    use remoteops_portal::{CreateAssetRequest, CreatePrincipalRequest, IssueInvitationRequest};
    use remoteops_protocol::ManagedAgentEnrollment;

    let files = TestStateFile::new("legacy-revoke-restart");
    let relay1 = Relay::new_with_state_path(
        Duration::minutes(10),
        15,
        test_owner_id(),
        HUMAN_TOKEN.into(),
        AI_TOKEN.into(),
        &files.path,
    )
    .unwrap();
    let now = Utc::now();
    relay1
        .enrollment_store
        .as_ref()
        .unwrap()
        .set_settings(AdvertisedEndpoints {
            enrollment_url: "https://relay.example.test/api/mcp/enroll".into(),
            relay: "relay.example.test:7443".into(),
            server_name: "relay.example.test".into(),
            relay_ca_pem: None,
            enrollment_ca_pem: None,
        })
        .unwrap();
    let grant = relay1
        .enrollment_store
        .as_ref()
        .unwrap()
        .create_grant(
            CreateGrantRequest {
                client_name: Some("enrolled-mcp".into()),
                expires_in_hours: Some(1),
            },
            now,
        )
        .unwrap();
    let enrolled_id = Uuid::new_v4();
    let secret = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBAAE";
    relay1
        .enrollment_store
        .as_ref()
        .unwrap()
        .redeem(
            RedeemRequest {
                grant_id: grant.setup.grant_id,
                grant_secret: grant.setup.grant_secret,
                installation_id: enrolled_id,
                installation_secret: secret.into(),
            },
            now,
        )
        .unwrap();
    let enrolled_token = format!("roc1.{enrolled_id}.{secret}");

    let principal = relay1
        .portal_create_principal(CreatePrincipalRequest {
            name: "opscenter-restart-revoke".into(),
            owner_id: test_owner_id(),
            allowed_assets: vec!["legacy-host".into(), "enrolled-host".into()],
        })
        .await
        .unwrap();

    let mut agents = Vec::new();
    for asset_name in ["legacy-host", "enrolled-host"] {
        let asset = relay1
            .portal_create_asset(CreateAssetRequest {
                asset_id: asset_name.into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::ManagedOnDemand;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "portal-restart-revoke".into(),
            name: asset_name.into(),
            run_mode: remoteops_domain::AgentRunMode::WindowsService,
            ..Default::default()
        });
        agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let (tx, _rx) = test_channel();
        let reg = relay1.register_agent(agent_hello.clone(), tx).await.unwrap();
        assert!(relay1.commit_agent_resume(agent_hello.agent_instance_id, reg.connection_generation).await);
        assert!(relay1.finalize_agent_resume(agent_hello.agent_instance_id, reg.connection_generation).await.is_some());
        agents.push((asset_name, agent_hello, reg.welcome.resume_token));
    }

    // 分别用旧共享 Token 与独立安装 Token 配对两台受管目标。
    let inv_legacy = relay1
        .portal_issue(
            &principal.token,
            "legacy-host",
            IssueInvitationRequest {
                idempotency_key: Uuid::new_v4(),
                replace_active: false,
                expected_revision: None,
            },
        )
        .await
        .unwrap();
    let legacy_hello = installation_hello(AI_TOKEN.into());
    let (tx_l, _rx_l, _closed_l) = outbound_channel();
    let gen_l = relay1
        .authenticate_and_register_controller(&legacy_hello, tx_l)
        .await
        .unwrap();
    let paired_legacy = relay1
        .pair_controller(
            legacy_hello.controller_instance_id,
            gen_l,
            PairRequest {
                expected_agent_id: None,
                expected_session_id: None,
                connection_resume_token: None,
                request_id: RequestId::new(),
                pairing_code: Some(AccessCode::parse(&inv_legacy.code).unwrap()),
                permission_mode: PermissionMode::ControllerApproved,
            },
        )
        .await;
    assert!(paired_legacy.error.is_none());
    let legacy_session = inv_legacy.invitation.target.session_id;
    let legacy_resume = paired_legacy.connection_resume_token.unwrap();

    let inv_enrolled = relay1
        .portal_issue(
            &principal.token,
            "enrolled-host",
            IssueInvitationRequest {
                idempotency_key: Uuid::new_v4(),
                replace_active: false,
                expected_revision: None,
            },
        )
        .await
        .unwrap();
    let enrolled_hello = installation_hello(enrolled_token);
    let (tx_e, _rx_e, _closed_e) = outbound_channel();
    let gen_e = relay1
        .authenticate_and_register_controller(&enrolled_hello, tx_e)
        .await
        .unwrap();
    assert!(
        relay1
            .pair_controller(
                enrolled_hello.controller_instance_id,
                gen_e,
                PairRequest {
                    expected_agent_id: None,
                    expected_session_id: None,
                    connection_resume_token: None,
                    request_id: RequestId::new(),
                    pairing_code: Some(AccessCode::parse(&inv_enrolled.code).unwrap()),
                    permission_mode: PermissionMode::ControllerApproved,
                },
            )
            .await
            .error
            .is_none()
    );

    // 注入门户库写故障后禁用旧 AI Token，随即销毁 Relay1 模拟补偿前进程重启。
    let portal_db = portal_access::portal_database_path(&files.path);
    let raw_conn = rusqlite::Connection::open(&portal_db).unwrap();
    raw_conn
        .execute_batch(
            "CREATE TRIGGER block_legacy_close BEFORE UPDATE ON portal_connections \
             BEGIN SELECT RAISE(ABORT, 'portal_fault_before_restart'); END;",
        )
        .unwrap();
    relay1.set_allow_legacy_token(false).await.unwrap();
    drop(relay1);

    // 故障仍在时重建 Relay2：启动对账不能丢失禁用补偿，且禁止重新启用旧 AI Token。
    let relay2 = Relay::new_with_state_path(
        Duration::minutes(10),
        15,
        test_owner_id(),
        HUMAN_TOKEN.into(),
        AI_TOKEN.into(),
        &files.path,
    )
    .unwrap();
    assert!(!relay2.allow_legacy_token().unwrap());
    assert!(relay2.set_allow_legacy_token(true).await.is_err());
    assert!(!relay2.allow_legacy_token().unwrap());

    // 解除门户写故障后，重新启用旧 AI Token 必须先强制关停旧连接，且不误伤独立安装连接。
    raw_conn
        .execute_batch("DROP TRIGGER block_legacy_close;")
        .unwrap();
    relay2.set_allow_legacy_token(true).await.unwrap();
    assert!(relay2.allow_legacy_token().unwrap());
    assert!(
        relay2
            .portal_status(&principal.token, "legacy-host")
            .await
            .unwrap()["connection"]
            .is_null()
    );
    assert!(
        relay2
            .portal_status(&principal.token, "enrolled-host")
            .await
            .unwrap()["connection"]
            .is_object(),
        "独立安装受管连接不得被旧 AI Token 补偿误伤"
    );

    // 即使 Agent 同 boot 恢复在线且旧 Token 已重新启用，先前被撤销的旧恢复凭据仍永久失效。
    let mut legacy_agent = agents[0].1.clone();
    legacy_agent.resume_token = Some(agents[0].2.clone());
    let (tx_a, _rx_a) = test_channel();
    let reg_a = relay2.register_agent(legacy_agent.clone(), tx_a).await.unwrap();
    assert!(relay2.commit_agent_resume(legacy_agent.agent_instance_id, reg_a.connection_generation).await);
    assert!(relay2.finalize_agent_resume(legacy_agent.agent_instance_id, reg_a.connection_generation).await.is_some());
    let (tx_l2, _rx_l2, _closed_l2) = outbound_channel();
    let gen_l2 = relay2
        .authenticate_and_register_controller(&legacy_hello, tx_l2)
        .await
        .unwrap();
    assert!(
        relay2
            .pair_controller(
                legacy_hello.controller_instance_id,
                gen_l2,
                PairRequest {
                    expected_agent_id: None,
                    expected_session_id: Some(legacy_session),
                    connection_resume_token: Some(legacy_resume),
                    request_id: RequestId::new(),
                    pairing_code: None,
                    permission_mode: PermissionMode::ControllerApproved,
                },
            )
            .await
            .error
            .is_some(),
        "重启后重新启用旧 Token 绝不得复活先前已撤销的旧受管授权"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn startup_enrollment_read_error_fails_closed_without_revoking_legitimate_legacy_portal_connections() {
    use remoteops_portal::{CreateAssetRequest, CreatePrincipalRequest, IssueInvitationRequest};
    use remoteops_protocol::ManagedAgentEnrollment;

    let files = TestStateFile::new("startup-enrollment-read-fail");
    let relay1 = Relay::new_with_state_path(
        Duration::minutes(10),
        15,
        test_owner_id(),
        HUMAN_TOKEN.into(),
        AI_TOKEN.into(),
        &files.path,
    )
    .unwrap();
    assert!(relay1.allow_legacy_token().unwrap());

    let principal = relay1
        .portal_create_principal(CreatePrincipalRequest {
            name: "opscenter-startup-read-fail".into(),
            owner_id: test_owner_id(),
            allowed_assets: vec!["legit-legacy-host".into()],
        })
        .await
        .unwrap();
    let asset = relay1
        .portal_create_asset(CreateAssetRequest {
            asset_id: "legit-legacy-host".into(),
            principal_id: principal.principal.principal_id,
        })
        .await
        .unwrap();
    let mut agent_hello = hello(AgentInstanceId::new(), None);
    agent_hello.pairing_mode = PairingMode::ManagedOnDemand;
    agent_hello.target_context = Some(remoteops_domain::TargetContext {
        product_id: "portal-startup-read-fail".into(),
        name: "合法旧令牌主机".into(),
        run_mode: remoteops_domain::AgentRunMode::WindowsService,
        ..Default::default()
    });
    agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
        target_id: asset.asset.target_id,
        token: asset.enrollment_token,
    });
    let (tx, _rx) = test_channel();
    let reg = relay1.register_agent(agent_hello.clone(), tx).await.unwrap();
    assert!(
        relay1
            .commit_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
            .await
    );
    assert!(
        relay1
            .finalize_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
            .await
            .is_some()
    );

    let inv = relay1
        .portal_issue(
            &principal.token,
            "legit-legacy-host",
            IssueInvitationRequest {
                idempotency_key: Uuid::new_v4(),
                replace_active: false,
                expected_revision: None,
            },
        )
        .await
        .unwrap();
    let legacy_hello = installation_hello(AI_TOKEN.into());
    let (tx_l, _rx_l, _closed_l) = outbound_channel();
    let gen_l = relay1
        .authenticate_and_register_controller(&legacy_hello, tx_l)
        .await
        .unwrap();
    assert!(
        relay1
            .pair_controller(
                legacy_hello.controller_instance_id,
                gen_l,
                PairRequest {
                    expected_agent_id: None,
                    expected_session_id: None,
                    connection_resume_token: None,
                    request_id: RequestId::new(),
                    pairing_code: Some(AccessCode::parse(&inv.code).unwrap()),
                    permission_mode: PermissionMode::ControllerApproved,
                },
            )
            .await
            .error
            .is_none()
    );
    drop(relay1);

    // 破坏 enrollment_clients 表以制造启动期登记库查询故障（open 成功但 list_clients 失败）。
    let enrollment_db = enrollment_database_path(&files.path);
    let raw_enroll = rusqlite::Connection::open(&enrollment_db).unwrap();
    raw_enroll
        .execute_batch("ALTER TABLE enrollment_clients RENAME TO enrollment_clients_bak;")
        .unwrap();

    let startup_err = Relay::new_with_state_path(
        Duration::minutes(10),
        15,
        test_owner_id(),
        HUMAN_TOKEN.into(),
        AI_TOKEN.into(),
        &files.path,
    );
    assert!(
        startup_err.is_err(),
        "启动对账读取登记库失败必须 fail-closed 报错，不得静默按空集/禁用处理"
    );

    // 恢复登记表并正常重启：先前的合法旧 AI 受管授权必须仍保持 active，未被读取故障永久误撤权。
    raw_enroll
        .execute_batch("ALTER TABLE enrollment_clients_bak RENAME TO enrollment_clients;")
        .unwrap();
    let relay2 = Relay::new_with_state_path(
        Duration::minutes(10),
        15,
        test_owner_id(),
        HUMAN_TOKEN.into(),
        AI_TOKEN.into(),
        &files.path,
    )
    .unwrap();
    assert!(
        relay2
            .portal_status(&principal.token, "legit-legacy-host")
            .await
            .unwrap()["connection"]
            .is_object(),
        "登记库瞬态读取故障绝不得永久撤销合法的旧 AI 受管授权"
    );

    // 进一步在 Relay 已打开登记库后分别破坏 enrollment_clients 与 enrollment_meta，
    // 直接调用 reconcile_portal_enrollment_revocations_locked 精准命中两处 fail-closed 错误上下文。
    raw_enroll
        .execute_batch("ALTER TABLE enrollment_clients RENAME TO enrollment_clients_bak;")
        .unwrap();
    let clients_err = {
        let mut state = relay2.state.lock().await;
        relay2
            .reconcile_portal_enrollment_revocations_locked(&mut state)
            .unwrap_err()
    };
    assert!(
        format!("{clients_err:#}").contains("启动读取已吊销 MCP 安装列表失败"),
        "应精准命中 list_clients fail-closed 上下文，实际：{clients_err:#}"
    );
    raw_enroll
        .execute_batch("ALTER TABLE enrollment_clients_bak RENAME TO enrollment_clients;")
        .unwrap();

    raw_enroll
        .execute_batch("ALTER TABLE enrollment_meta RENAME TO enrollment_meta_bak;")
        .unwrap();
    let meta_err = {
        let mut state = relay2.state.lock().await;
        relay2
            .reconcile_portal_enrollment_revocations_locked(&mut state)
            .unwrap_err()
    };
    assert!(
        format!("{meta_err:#}").contains("启动读取旧 AI Token 策略失败"),
        "应精准命中 allow_legacy_token fail-closed 上下文，实际：{meta_err:#}"
    );
    raw_enroll
        .execute_batch("ALTER TABLE enrollment_meta_bak RENAME TO enrollment_meta;")
        .unwrap();

    // 恢复表结构后对账正常通过，合法旧 AI 受管连接全程未被误撤销。
    {
        let mut state = relay2.state.lock().await;
        relay2
            .reconcile_portal_enrollment_revocations_locked(&mut state)
            .unwrap();
    }
    assert!(
        relay2
            .portal_status(&principal.token, "legit-legacy-host")
            .await
            .unwrap()["connection"]
            .is_object(),
        "两类登记库读取失败后合法旧 AI 受管授权均不得被永久撤销"
    );
}
