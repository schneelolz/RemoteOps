async fn control_fixture(
    permission: PermissionMode,
) -> (
    Relay,
    AgentInstanceId,
    AgentRegistration,
    mpsc::Receiver<WireMessage>,
    ControllerInstanceId,
    u64,
    SessionId,
) {
    let relay = relay(Duration::minutes(10));
    let agent_id = AgentInstanceId::new();
    let (agent, receiver, session_id) = ready_agent(&relay, agent_id, None).await;
    let (ai_id, generation, _controller_receiver) =
        register_controller(&relay, ControllerKind::Ai).await;
    assert!(
        relay
            .pair_controller(
                ai_id,
                generation,
                PairRequest {
                    expected_agent_id: None,
                    connection_resume_token: None,
                    expected_session_id: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code.clone(),
                    permission_mode: permission,
                }
            )
            .await
            .error
            .is_none()
    );
    (
        relay, agent_id, agent, receiver, ai_id, generation, session_id,
    )
}

async fn current_control(relay: &Relay, session_id: SessionId) -> SessionControlState {
    refresh_control_state(&mut *relay.state.lock().await, session_id).expect("应有在线AI授权状态")
}

async fn change_control(
    relay: &Relay,
    controller: ControllerInstanceId,
    generation: u64,
    expected: SessionControlState,
    mode: ControllerControlMode,
    source: ControlSource,
) -> ControlStateResult {
    let (sender, mut receiver) = test_channel();
    relay
        .handle_controller_control_state(
            controller,
            generation,
            ControlStateRequest {
                request_id: RequestId::new(),
                session_id: expected.session_id,
                expected: Some(expected),
                mode: Some(mode),
                source: Some(source),
            },
            &sender,
        )
        .await;
    match receiver.try_recv().expect("应立即确认") {
        WireMessage::ControlStateResult(result) => result,
        other => panic!("预期授权结果，实际{other:?}"),
    }
}

#[tokio::test]
async fn control_state_rejects_forged_source_stale_revision_and_generation() {
    let (relay, agent_id, agent, mut receiver, ai, generation, session) =
        control_fixture(PermissionMode::ControllerApproved).await;
    let initial = current_control(&relay, session).await;
    assert_eq!(initial.mode, ControllerControlMode::StepByStep);
    let forged = change_control(
        &relay,
        ai,
        generation,
        initial.clone(),
        ControllerControlMode::FullAccess,
        ControlSource::Local,
    )
    .await;
    assert!(forged.error.is_some());
    assert_eq!(current_control(&relay, session).await, initial);
    let full = change_control(
        &relay,
        ai,
        generation,
        initial.clone(),
        ControllerControlMode::FullAccess,
        ControlSource::Mcp,
    )
    .await;
    assert!(full.error.is_none());
    let full = full.state.unwrap();
    assert!(
        full.expires_at
            .is_some_and(|expiry| expiry > Utc::now() + Duration::minutes(59))
    );
    assert!(full.revision > initial.revision);
    assert!(
        change_control(
            &relay,
            ai,
            generation,
            initial,
            ControllerControlMode::StepByStep,
            ControlSource::Mcp
        )
        .await
        .error
        .is_some()
    );
    assert!(
        change_control(
            &relay,
            ai,
            generation + 1,
            full.clone(),
            ControllerControlMode::StepByStep,
            ControlSource::Mcp
        )
        .await
        .error
        .is_some()
    );
    let (sender, mut results) = test_channel();
    relay
        .handle_agent_control_state(
            agent_id,
            agent.connection_generation,
            ControlStateRequest {
                request_id: RequestId::new(),
                session_id: session,
                expected: Some(full.clone()),
                mode: Some(ControllerControlMode::FullAccess),
                source: Some(ControlSource::Local),
            },
            &sender,
        )
        .await;
    let WireMessage::ControlStateResult(local) = results.try_recv().unwrap() else {
        panic!("预期结果")
    };
    let local = local.state.unwrap();
    assert_eq!(local.source, Some(ControlSource::Local));
    assert_eq!(local.expires_at, None);
    assert!(receiver.try_recv().is_ok());
    assert!(
        change_control(
            &relay,
            ai,
            generation,
            full,
            ControllerControlMode::StepByStep,
            ControlSource::Mcp
        )
        .await
        .error
        .is_some()
    );
}

#[tokio::test]
async fn control_state_local_change_rejects_wrong_agent_session_and_mcp_source() {
    let (relay, agent_id, agent, _receiver, _, _, session) =
        control_fixture(PermissionMode::ControllerApproved).await;
    let current = current_control(&relay, session).await;
    for (target, generation, source) in [
        (
            session,
            agent.connection_generation + 1,
            ControlSource::Local,
        ),
        (
            SessionId::new(),
            agent.connection_generation,
            ControlSource::Local,
        ),
        (session, agent.connection_generation, ControlSource::Mcp),
    ] {
        let (sender, mut receiver) = test_channel();
        relay
            .handle_agent_control_state(
                agent_id,
                generation,
                ControlStateRequest {
                    request_id: RequestId::new(),
                    session_id: target,
                    expected: Some(current.clone()),
                    mode: Some(ControllerControlMode::FullAccess),
                    source: Some(source),
                },
                &sender,
            )
            .await;
        let WireMessage::ControlStateResult(result) = receiver.try_recv().unwrap() else {
            panic!("预期结果")
        };
        assert!(result.error.is_some());
        assert_eq!(current_control(&relay, session).await, current);
    }
}

#[tokio::test]
async fn control_state_limits_and_legacy_heartbeats_never_grant_full_access() {
    for (permission, expected_mode) in [
        (PermissionMode::ReadOnly, ControllerControlMode::ReadOnly),
        (
            PermissionMode::ApprovalRequired,
            ControllerControlMode::ExternalApproval,
        ),
    ] {
        let (relay, _, _, mut receiver, ai, generation, session) =
            control_fixture(permission).await;
        let current = current_control(&relay, session).await;
        assert_eq!(current.mode, expected_mode);
        assert!(
            change_control(
                &relay,
                ai,
                generation,
                current.clone(),
                ControllerControlMode::FullAccess,
                ControlSource::Mcp
            )
            .await
            .error
            .is_some()
        );
        relay
            .update_controller_control_modes(
                ai,
                generation,
                vec![ControllerControlModeUpdate {
                    session_id: session,
                    mode: ControllerControlMode::FullAccess,
                }],
            )
            .await;
        assert_eq!(current_control(&relay, session).await, current);
        assert!(std::iter::from_fn(|| receiver.try_recv().ok()).any(
            |message| matches!(message, WireMessage::ControlStateUpdated(state) if state == current)
        ));
    }
}

#[tokio::test]
async fn control_state_revokes_on_reconnect_and_repair_and_ignores_old_proofs() {
    let (relay, agent_id, agent, _receiver, ai, generation, session) =
        control_fixture(PermissionMode::ControllerApproved).await;
    let old = change_control(
        &relay,
        ai,
        generation,
        current_control(&relay, session).await,
        ControllerControlMode::FullAccess,
        ControlSource::Mcp,
    )
    .await
    .state
    .unwrap();
    relay
        .mark_agent_disconnected(agent_id, agent.connection_generation)
        .await;
    assert!(
        relay.state.lock().await.session_bindings[&session]
            .ai
            .as_ref()
            .unwrap()
            .control_state
            .is_none()
    );
    let (resumed, _receiver, _) =
        ready_agent(&relay, agent_id, Some(agent.welcome.resume_token)).await;
    let current = current_control(&relay, session).await;
    assert_eq!(current.mode, ControllerControlMode::StepByStep);
    assert_eq!(current.agent_generation, resumed.connection_generation);
    assert!(
        change_control(
            &relay,
            ai,
            generation,
            old,
            ControllerControlMode::FullAccess,
            ControlSource::Mcp
        )
        .await
        .error
        .is_some()
    );
    assert!(
        relay
            .release_controller_session(
                ai,
                generation,
                ReleaseSessionRequest {
                    request_id: RequestId::new(),
                    session_id: session
                }
            )
            .await
            .released
    );
    relay
        .pair_controller(
            ai,
            generation,
            PairRequest {
                expected_agent_id: None,
                connection_resume_token: None,
                expected_session_id: None,
                request_id: RequestId::new(),
                pairing_code: resumed.welcome.pairing_code,
                permission_mode: PermissionMode::ControllerApproved,
            },
        )
        .await;
    assert_ne!(
        current_control(&relay, session).await.revision,
        current.revision
    );
    assert!(
        change_control(
            &relay,
            ai,
            generation,
            current,
            ControllerControlMode::FullAccess,
            ControlSource::Mcp
        )
        .await
        .error
        .is_some()
    );
}

#[tokio::test]
async fn control_proof_blocks_legacy_stale_and_expired_writes_but_allows_current_confirmation() {
    let (relay, _, _, mut receiver, ai, generation, session) =
        control_fixture(PermissionMode::ControllerApproved).await;
    while receiver.try_recv().is_ok() {}
    let (sender, mut errors) = test_channel();
    let mut request = RemoteRequest {
        request_id: RequestId::new(),
        session_id: session,
        source: EventSource::Ai,
        operation: run_command("Set-Content C:\\temp\\control-test.txt ok", false),
        approval_id: None,
        payload_base64: None,
        control_proof: None,
    };
    relay
        .forward_controller_request(ai, generation, request.clone(), &sender)
        .await;
    assert!(
        matches!(errors.try_recv().unwrap(), WireMessage::Error {code, ..} if code == "control_authorization_required")
    );
    assert!(receiver.try_recv().is_err());
    let current = current_control(&relay, session).await;
    request.control_proof = Some(remoteops_protocol::ControlProof {
        state: current.clone(),
        basis: ControlBasis::SingleApproval,
    });
    relay
        .forward_controller_request(ai, generation, request.clone(), &sender)
        .await;
    let authorized = recv_authorized(&mut receiver).await;
    assert_eq!(
        authorized.authorization.permission_mode,
        PermissionMode::ControllerApproved
    );
    let full = change_control(
        &relay,
        ai,
        generation,
        current,
        ControllerControlMode::FullAccess,
        ControlSource::Mcp,
    )
    .await
    .state
    .unwrap();
    while receiver.try_recv().is_ok() {}
    request.request_id = RequestId::new();
    relay
        .forward_controller_request(ai, generation, request.clone(), &sender)
        .await;
    assert!(matches!(
        errors.try_recv().unwrap(),
        WireMessage::Error { .. }
    ));
    {
        let mut state = relay.state.lock().await;
        state
            .session_bindings
            .get_mut(&session)
            .unwrap()
            .ai
            .as_mut()
            .unwrap()
            .control_state
            .as_mut()
            .unwrap()
            .expires_at = Some(Utc::now() - Duration::seconds(1));
    }
    request.control_proof = Some(remoteops_protocol::ControlProof {
        state: full,
        basis: ControlBasis::FullAccess,
    });
    relay
        .forward_controller_request(ai, generation, request, &sender)
        .await;
    assert!(matches!(
        errors.try_recv().unwrap(),
        WireMessage::Error { .. }
    ));
    assert_eq!(
        current_control(&relay, session).await.mode,
        ControllerControlMode::Expired
    );
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn control_state_successful_operations_renew_without_invalidating_revision() {
    let (relay, agent_id, agent, mut receiver, ai, generation, session) =
        control_fixture(PermissionMode::ControllerApproved).await;
    let full = change_control(
        &relay,
        ai,
        generation,
        current_control(&relay, session).await,
        ControllerControlMode::FullAccess,
        ControlSource::Mcp,
    )
    .await
    .state
    .unwrap();
    {
        let mut state = relay.state.lock().await;
        state
            .session_bindings
            .get_mut(&session)
            .unwrap()
            .ai
            .as_mut()
            .unwrap()
            .control_state
            .as_mut()
            .unwrap()
            .expires_at = Some(Utc::now() + Duration::minutes(1));
    }
    for exit_code in [1, 0] {
        let request = RemoteRequest {
            request_id: RequestId::new(),
            session_id: session,
            source: EventSource::Ai,
            operation: run_command("Get-Process", true),
            approval_id: None,
            payload_base64: None,
            control_proof: None,
        };
        let (sender, _) = test_channel();
        relay
            .forward_controller_request(ai, generation, request.clone(), &sender)
            .await;
        let _ = recv_authorized(&mut receiver).await;
        relay
            .forward_agent_message(
                agent_id,
                agent.connection_generation,
                WireMessage::RemoteResponse(remoteops_protocol::RemoteResponse {
                    request_id: request.request_id,
                    session_id: session,
                    exit_code: Some(exit_code),
                    summary: "done".to_owned(),
                    error_code: None,
                    details: None,
                    payload_base64: None,
                    sha256: None,
                }),
            )
            .await;
        let latest = current_control(&relay, session).await;
        assert_eq!(latest.revision, full.revision);
        assert_eq!(
            latest.expires_at.unwrap() > Utc::now() + Duration::minutes(59),
            exit_code == 0
        );
    }
    let latest = current_control(&relay, session).await;
    assert!(control::control_versions_match(&latest, &full));
    assert!(
        change_control(
            &relay,
            ai,
            generation,
            full,
            ControllerControlMode::StepByStep,
            ControlSource::Mcp
        )
        .await
        .error
        .is_none()
    );
}

#[tokio::test]
async fn upload_continuations_require_original_current_control_proof() {
    let (relay, _, _, mut receiver, ai, generation, session) =
        control_fixture(PermissionMode::ControllerApproved).await;
    let original = current_control(&relay, session).await;
    let transfer_id = remoteops_domain::FileTransferId::new();
    let operations = [
        RemoteOperation::UploadFileChunk {
            transfer_id,
            offset: 0,
            size: 1,
            sha256: "hash".to_owned(),
        },
        RemoteOperation::CompleteUploadFile { transfer_id },
    ];
    for operation in &operations {
        assert_eq!(relay.policy.classify(operation), RiskLevel::ReadOnly);
        assert!(control::requires_control_proof(&relay.policy, operation));
    }
    while receiver.try_recv().is_ok() {}
    let (sender, mut errors) = test_channel();
    for operation in &operations {
        let request = RemoteRequest {
            request_id: RequestId::new(),
            session_id: session,
            source: EventSource::Ai,
            operation: operation.clone(),
            approval_id: None,
            payload_base64: None,
            control_proof: None,
        };
        relay
            .forward_controller_request(ai, generation, request.clone(), &sender)
            .await;
        assert!(
            matches!(errors.try_recv().unwrap(), WireMessage::Error {code, ..} if code == "control_authorization_required")
        );
        let mut request = request;
        request.control_proof = Some(remoteops_protocol::ControlProof {
            state: original.clone(),
            basis: ControlBasis::SingleApproval,
        });
        relay
            .forward_controller_request(ai, generation, request, &sender)
            .await;
        let _ = recv_authorized(&mut receiver).await;
    }
    let current = change_control(
        &relay,
        ai,
        generation,
        original.clone(),
        ControllerControlMode::StepByStep,
        ControlSource::Mcp,
    )
    .await
    .state
    .unwrap();
    assert_ne!(current.revision, original.revision);
    while receiver.try_recv().is_ok() {}
    for operation in operations {
        let request = RemoteRequest {
            request_id: RequestId::new(),
            session_id: session,
            source: EventSource::Ai,
            operation,
            approval_id: None,
            payload_base64: None,
            control_proof: Some(remoteops_protocol::ControlProof {
                state: original.clone(),
                basis: ControlBasis::SingleApproval,
            }),
        };
        relay
            .forward_controller_request(ai, generation, request, &sender)
            .await;
        assert!(
            matches!(errors.try_recv().unwrap(), WireMessage::Error {code, ..} if code == "control_authorization_required")
        );
        assert!(receiver.try_recv().is_err());
    }
    assert!(!control::requires_control_proof(
        &relay.policy,
        &RemoteOperation::AbortUploadFile { transfer_id }
    ));
}

#[tokio::test]
async fn agent_heartbeat_expires_and_resynchronizes_only_current_generation() {
    let (relay, agent_id, agent, mut receiver, ai, generation, session) =
        control_fixture(PermissionMode::ControllerApproved).await;
    let full = change_control(
        &relay,
        ai,
        generation,
        current_control(&relay, session).await,
        ControllerControlMode::FullAccess,
        ControlSource::Mcp,
    )
    .await
    .state
    .unwrap();
    {
        let mut state = relay.state.lock().await;
        state
            .session_bindings
            .get_mut(&session)
            .unwrap()
            .ai
            .as_mut()
            .unwrap()
            .control_state
            .as_mut()
            .unwrap()
            .expires_at = Some(Utc::now() - Duration::seconds(1));
    }
    while receiver.try_recv().is_ok() {}
    relay
        .sync_agent_control_state(agent_id, agent.connection_generation + 1)
        .await;
    assert!(receiver.try_recv().is_err());
    relay
        .sync_agent_control_state(agent_id, agent.connection_generation)
        .await;
    let WireMessage::ControlStateUpdated(expired) = receiver.try_recv().unwrap() else {
        panic!("应补发权威授权")
    };
    assert_eq!(expired.mode, ControllerControlMode::Expired);
    assert!(expired.revision > full.revision);
    relay
        .sync_agent_control_state(agent_id, agent.connection_generation)
        .await;
    assert!(
        matches!(receiver.try_recv().unwrap(), WireMessage::ControlStateUpdated(state) if state == expired)
    );
}

#[tokio::test]
async fn installation_grants_require_an_explicit_pair_and_live_revoke_invalidates_the_revision() {
    let (relay, installation, token) = enrolled_relay();
    let id = AgentInstanceId::new();
    let (agent, mut events, session) = ready_agent(&relay, id, None).await;
    let other_id = AgentInstanceId::new();
    let (other, _events, _) = ready_agent(&relay, other_id, None).await;
    for device in [id, other_id] {
        let mut state = relay.state.lock().await;
        let context = state.agents.get_mut(&device).unwrap().hello.target_context.get_or_insert_with(Default::default);
        for cap in ["control_initialization_v1", "managed_install_grant_v1"] {
            context.capabilities.push(remoteops_domain::TargetCapabilityStatus {
                capability: cap.into(), status: remoteops_domain::CapabilityAvailability::Available, reasons: vec![],
            });
        }
    }
    let hello = installation_hello(token);
    let (tx, mut controller_events) = test_channel();
    let generation = relay.authenticate_and_register_controller(&hello, tx).await.unwrap();
    let pair = |code, expected| PairRequest {
        request_id: RequestId::new(), expected_session_id: expected, expected_agent_id: None,
        pairing_code: code, connection_resume_token: None, permission_mode: PermissionMode::ControllerApproved,
    };
    relay.set_device_grant(installation, id.as_uuid(), true).await.unwrap();
    let result = relay.pair_controller(hello.controller_instance_id, generation, pair(other.welcome.pairing_code, None)).await;
    let other_session = result.connection.unwrap().session_id;
    assert_eq!(relay.state.lock().await.session_bindings[&other_session].ai.as_ref().unwrap().installation_grant, Some(false));
    let result = relay.pair_controller(hello.controller_instance_id, generation, pair(agent.welcome.pairing_code.clone(), None)).await;
    assert!(result.error.is_none());
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|m| matches!(m, WireMessage::ControllerBinding(b) if b.installation_grant == Some(true))));
    let initial = current_control(&relay, session).await;
    assert!(initial.initialization_pending);
    let change = |expected: SessionControlState| ControlStateRequest {
        request_id: RequestId::new(), session_id: session, mode: Some(ControllerControlMode::FullAccess),
        source: Some(ControlSource::LocalDefault), expected: Some(expected),
    };
    let (responses, mut rx) = test_channel();
    relay.handle_agent_control_state(id, agent.connection_generation, change(initial.clone()), &responses).await;
    assert!(matches!(rx.try_recv().unwrap(), WireMessage::ControlStateResult(r) if r.error.is_none()));
    let full = current_control(&relay, session).await;
    assert_eq!(full.mode, ControllerControlMode::FullAccess);
    assert_eq!(full.source, Some(ControlSource::LocalDefault));
    relay.set_device_grant(installation, id.as_uuid(), false).await.unwrap();
    let revoked = current_control(&relay, session).await;
    assert_eq!(revoked.mode, ControllerControlMode::StepByStep);
    assert!(revoked.revision > full.revision && !revoked.initialization_pending);
    assert!(std::iter::from_fn(|| controller_events.try_recv().ok()).any(|m| matches!(m, WireMessage::ControlStateUpdated(s) if s == revoked)));
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|m| matches!(m, WireMessage::ControlStateUpdated(s) if s == revoked)));
    for snapshot in [initial, revoked] {
        relay.handle_agent_control_state(id, agent.connection_generation, change(snapshot), &responses).await;
        assert!(matches!(rx.try_recv().unwrap(), WireMessage::ControlStateResult(r) if r.error.is_some()));
    }
    relay.remove_controller(hello.controller_instance_id, generation).await;
    relay.set_device_grant(installation, id.as_uuid(), true).await.unwrap();
    let (tx, _rx) = test_channel();
    let generation = relay.authenticate_and_register_controller(&hello, tx).await.unwrap();
    let r = relay.pair_controller(hello.controller_instance_id, generation, pair(agent.welcome.pairing_code.clone(), Some(session))).await;
    assert!(r.error.is_none());
    assert_eq!(relay.state.lock().await.session_bindings[&session].ai.as_ref().unwrap().installation_grant, Some(true));
    assert!(current_control(&relay, session).await.initialization_pending);
    // 设备授权被撤销后，自动重连配对同样不得恢复 installation_grant。
    relay.remove_controller(hello.controller_instance_id, generation).await;
    relay.set_device_grant(installation, id.as_uuid(), false).await.unwrap();
    let (tx, _rx) = test_channel();
    let generation = relay.authenticate_and_register_controller(&hello, tx).await.unwrap();
    let r = relay.pair_controller(hello.controller_instance_id, generation, pair(agent.welcome.pairing_code, Some(session))).await;
    assert!(r.error.is_none());
    assert_eq!(relay.state.lock().await.session_bindings[&session].ai.as_ref().unwrap().installation_grant, Some(false));
}

#[tokio::test]
async fn explicit_human_takeover_suspends_and_restores_ai_full_access() {
    let relay = relay(Duration::minutes(10));
    let aid = AgentInstanceId::new();
    let (agent, mut ae, session) = ready_agent(&relay, aid, None).await;
    let (human, hg, _he) = register_controller(&relay, ControllerKind::Human).await;
    let (ai, ig, _ie) = register_controller(&relay, ControllerKind::Ai).await;
    for (id, generation, mode) in [
        (human, hg, PermissionMode::ApprovalRequired),
        (ai, ig, PermissionMode::ControllerApproved),
    ] {
        let response = relay
            .pair_controller(
                id,
                generation,
                PairRequest {
                    expected_agent_id: None,
                    expected_session_id: None,
                    connection_resume_token: None,
                    request_id: RequestId::new(),
                    pairing_code: agent.welcome.pairing_code.clone(),
                    permission_mode: mode,
                },
            )
            .await;
        assert!(response.connection.is_some());
    }
    let hs = controller_sender(&relay, human).await;
    let initial = current_control(&relay, session).await;
    let (tx, mut rx) = test_channel();
    relay
        .handle_controller_control_state(
            ai,
            ig,
            ControlStateRequest {
                request_id: RequestId::new(),
                session_id: session,
                expected: Some(initial),
                mode: Some(ControllerControlMode::FullAccess),
                source: Some(ControlSource::Mcp),
            },
            &tx,
        )
        .await;
    assert!(matches!(
        rx.try_recv().unwrap(),
        WireMessage::ControlStateResult(r) if r.error.is_none()
    ));
    let before = current_control(&relay, session).await;
    assert_eq!(before.mode, ControllerControlMode::FullAccess);

    // 显式人工接管期间 AI 暂时降为只读。
    let takeover = test_remote_request(session, RemoteOperation::HumanTakeover);
    relay
        .forward_controller_request(human, hg, takeover, &hs)
        .await;
    let during = current_control(&relay, session).await;
    assert_eq!(during.mode, ControllerControlMode::ReadOnly);

    // 释放显式人工接管后，AI 自动恢复此前有效的完全控制授权，不再永久卡死只读。
    let release = test_remote_request(session, RemoteOperation::ReleaseHumanTakeover);
    relay
        .forward_controller_request(human, hg, release, &hs)
        .await;
    let after = current_control(&relay, session).await;
    assert_eq!(after.mode, ControllerControlMode::FullAccess);
    assert_eq!(after.source, Some(ControlSource::Mcp));
    assert!(after.revision > during.revision);
    while ae.try_recv().is_ok() {}
    let mut ai_write = test_remote_request(session, run_command("echo resumed", false));
    ai_write.control_proof = Some(remoteops_protocol::ControlProof {
        state: after,
        basis: ControlBasis::FullAccess,
    });
    relay
        .forward_controller_request(ai, ig, ai_write, &controller_sender(&relay, ai).await)
        .await;
    let forwarded = recv_authorized(&mut ae).await;
    assert_eq!(forwarded.authorization.controller_kind, ControllerKind::Ai);
}

#[tokio::test]
async fn agent_resume_reinitializes_control_and_preserves_installation_grant() {
    let (relay, installation, token) = enrolled_relay();
    let id = AgentInstanceId::new();
    let (agent, _events, session) = ready_agent(&relay, id, None).await;
    {
        let mut state = relay.state.lock().await;
        let context = state
            .agents
            .get_mut(&id)
            .unwrap()
            .hello
            .target_context
            .get_or_insert_with(Default::default);
        for cap in ["control_initialization_v1", "managed_install_grant_v1"] {
            context.capabilities.push(remoteops_domain::TargetCapabilityStatus {
                capability: cap.into(),
                status: remoteops_domain::CapabilityAvailability::Available,
                reasons: vec![],
            });
        }
    }
    let hello = installation_hello(token);
    let (tx, _rx) = test_channel();
    let generation = relay.authenticate_and_register_controller(&hello, tx).await.unwrap();
    relay.set_device_grant(installation, id.as_uuid(), true).await.unwrap();
    let pair = PairRequest {
        request_id: RequestId::new(),
        expected_session_id: None,
        expected_agent_id: None,
        pairing_code: agent.welcome.pairing_code.clone(),
        connection_resume_token: None,
        permission_mode: PermissionMode::ControllerApproved,
    };
    assert!(relay.pair_controller(hello.controller_instance_id, generation, pair).await.error.is_none());

    // 模拟 Agent 闪断并使用恢复令牌重连。
    let mut reconnect_hello = relay.state.lock().await.agents[&id].hello.clone();
    reconnect_hello.resume_token = Some(agent.welcome.resume_token.clone());
    let (new_tx, mut new_events) = test_channel();
    let resumed = relay.register_agent(reconnect_hello, new_tx).await.unwrap();
    assert!(
        relay
            .commit_agent_resume(id, resumed.connection_generation)
            .await
    );
    let update = relay.finalize_agent_resume(id, resumed.connection_generation).await;
    assert!(update.is_some());
    let resumed_state = current_control(&relay, session).await;
    assert!(resumed_state.initialization_pending);
    assert_eq!(resumed_state.mode, ControllerControlMode::StepByStep);
    assert_eq!(
        relay.state.lock().await.session_bindings[&session]
            .ai
            .as_ref()
            .unwrap()
            .installation_grant,
        Some(true)
    );
    assert!(std::iter::from_fn(|| new_events.try_recv().ok()).any(|m| matches!(
        m,
        WireMessage::ControllerBinding(b)
            if b.installation_grant == Some(true)
                && b.control_state.as_ref().is_some_and(|s| s.initialization_pending)
    )));
}

#[tokio::test]
async fn explicit_readonly_is_not_auto_promoted_on_refresh() {
    let relay = relay(Duration::minutes(10));
    let id = AgentInstanceId::new();
    let (agent, _agent_events, session) = ready_agent(&relay, id, None).await;
    let (ai, ag, _ai_events) = register_controller(&relay, ControllerKind::Ai).await;
    let paired = relay
        .pair_controller(
            ai,
            ag,
            PairRequest {
                request_id: RequestId::new(),
                expected_session_id: None,
                expected_agent_id: None,
                pairing_code: agent.welcome.pairing_code.clone(),
                connection_resume_token: None,
                permission_mode: PermissionMode::ControllerApproved,
            },
        )
        .await;
    assert!(paired.error.is_none());
    let initial = current_control(&relay, session).await;
    assert_eq!(initial.mode, ControllerControlMode::StepByStep);
    let (tx, mut rx) = test_channel();
    relay
        .handle_controller_control_state(
            ai,
            ag,
            ControlStateRequest {
                request_id: RequestId::new(),
                session_id: session,
                expected: Some(initial),
                mode: Some(ControllerControlMode::ReadOnly),
                source: Some(ControlSource::Mcp),
            },
            &tx,
        )
        .await;
    assert!(matches!(
        rx.try_recv().unwrap(),
        WireMessage::ControlStateResult(r) if r.error.is_none()
    ));
    // 无人工接管状态下多次刷新控制状态，显式 ReadOnly 绝不能被静默提权回 StepByStep。
    assert_eq!(
        current_control(&relay, session).await.mode,
        ControllerControlMode::ReadOnly
    );
    assert_eq!(
        current_control(&relay, session).await.mode,
        ControllerControlMode::ReadOnly
    );
}

#[tokio::test]
async fn emergency_stop_does_not_revive_full_access_after_repair_and_release() {
    let relay = relay(Duration::minutes(10));
    let id = AgentInstanceId::new();
    let (agent, _agent_events, session) = ready_agent(&relay, id, None).await;
    let (human, hg, _he) = register_controller(&relay, ControllerKind::Human).await;
    let (ai, ag, _ae) = register_controller(&relay, ControllerKind::Ai).await;
    for (controller, generation, mode) in [
        (human, hg, PermissionMode::ApprovalRequired),
        (ai, ag, PermissionMode::ControllerApproved),
    ] {
        let paired = relay
            .pair_controller(
                controller,
                generation,
                PairRequest {
                    request_id: RequestId::new(),
                    expected_session_id: None,
                    expected_agent_id: None,
                    pairing_code: agent.welcome.pairing_code.clone(),
                    connection_resume_token: None,
                    permission_mode: mode,
                },
            )
            .await;
        assert!(paired.error.is_none());
    }
    let initial = current_control(&relay, session).await;
    let (tx, mut rx) = test_channel();
    relay
        .handle_controller_control_state(
            ai,
            ag,
            ControlStateRequest {
                request_id: RequestId::new(),
                session_id: session,
                expected: Some(initial),
                mode: Some(ControllerControlMode::FullAccess),
                source: Some(ControlSource::Mcp),
            },
            &tx,
        )
        .await;
    assert!(matches!(
        rx.try_recv().unwrap(),
        WireMessage::ControlStateResult(r) if r.error.is_none()
    ));
    assert_eq!(
        current_control(&relay, session).await.mode,
        ControllerControlMode::FullAccess
    );

    // 发起紧急停止后，即使同一 AI 重新以 ControllerApproved 配对并解除接管，也不得复活 FullAccess。
    let hs = controller_sender(&relay, human).await;
    relay
        .forward_controller_request(
            human,
            hg,
            test_remote_request(session, RemoteOperation::EmergencyStop),
            &hs,
        )
        .await;
    assert_eq!(
        current_control(&relay, session).await.mode,
        ControllerControlMode::ReadOnly
    );
    let repaired = relay
        .pair_controller(
            ai,
            ag,
            PairRequest {
                request_id: RequestId::new(),
                expected_session_id: None,
                expected_agent_id: None,
                pairing_code: agent.welcome.pairing_code.clone(),
                connection_resume_token: None,
                permission_mode: PermissionMode::ControllerApproved,
            },
        )
        .await;
    assert!(repaired.error.is_none());
    relay
        .forward_controller_request(
            human,
            hg,
            test_remote_request(session, RemoteOperation::ReleaseHumanTakeover),
            &hs,
        )
        .await;
    assert_ne!(
        current_control(&relay, session).await.mode,
        ControllerControlMode::FullAccess
    );
}

#[tokio::test]
async fn unbound_human_release_does_not_clear_other_human_takeover() {
    let relay = relay(Duration::minutes(10));
    let id = AgentInstanceId::new();
    let (agent, _agent_events, session) = ready_agent(&relay, id, None).await;
    let (human_a, hga, _ha_events) = register_controller(&relay, ControllerKind::Human).await;
    let (human_b, hgb, _hb_events) = register_controller(&relay, ControllerKind::Human).await;
    let (ai, ag, _ai_events) = register_controller(&relay, ControllerKind::Ai).await;
    for (controller, generation, mode) in [
        (human_a, hga, PermissionMode::ApprovalRequired),
        (ai, ag, PermissionMode::ControllerApproved),
    ] {
        let paired = relay
            .pair_controller(
                controller,
                generation,
                PairRequest {
                    request_id: RequestId::new(),
                    expected_session_id: None,
                    expected_agent_id: None,
                    pairing_code: agent.welcome.pairing_code.clone(),
                    connection_resume_token: None,
                    permission_mode: mode,
                },
            )
            .await;
        assert!(paired.error.is_none());
    }
    let hs_a = controller_sender(&relay, human_a).await;
    relay
        .forward_controller_request(
            human_a,
            hga,
            test_remote_request(session, RemoteOperation::HumanTakeover),
            &hs_a,
        )
        .await;
    assert!(relay.state.lock().await.session_bindings[&session].human_takeover);
    assert_eq!(
        current_control(&relay, session).await.mode,
        ControllerControlMode::ReadOnly
    );

    // 未绑定该会话的人工端 B 发起 ReleaseSessionRequest，不得解除人工端 A 的接管状态。
    let _ = relay
        .release_controller_session(
            human_b,
            hgb,
            ReleaseSessionRequest {
                request_id: RequestId::new(),
                session_id: session,
            },
        )
        .await;
    assert!(relay.state.lock().await.session_bindings[&session].human_takeover);
    assert_eq!(
        current_control(&relay, session).await.mode,
        ControllerControlMode::ReadOnly
    );
}
