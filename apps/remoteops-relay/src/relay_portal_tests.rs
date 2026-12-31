// 受管生命周期在 Relay 运行态与门户持久授权之间保持同一安全边界。
mod managed_portal_tests {
    use super::*;
    use remoteops_portal::{
        CreateAssetRequest, CreatePrincipalRequest, IssueInvitationRequest, IssuedInvitation,
        PortalError,
    };
    use remoteops_protocol::ManagedAgentEnrollment;

    struct ManagedFixture {
        relay: Relay,
        principal_id: Uuid,
        asset_id: String,
        token: String,
        hello: AgentHello,
        registration: AgentRegistration,
        receiver: mpsc::Receiver<WireMessage>,
    }

    impl ManagedFixture {
        async fn new() -> Self {
            Self::with_asset("asset-a".into(), false).await
        }

        async fn with_asset(asset_id: String, delegated: bool) -> Self {
            let mut relay = relay(Duration::minutes(10));
            relay.portal_store = Some(Arc::new(PortalStore::in_memory(test_owner_id()).unwrap()));
            let principal = relay
                .portal_create_principal(CreatePrincipalRequest {
                    name: "portal-lifecycle-test".into(),
                    owner_id: test_owner_id(),
                    allowed_assets: vec!["asset-a".into()],
                })
                .await
                .unwrap();
            let asset = if delegated {
                relay
                    .portal_prepare_managed_enrollment(
                        &principal.token,
                        principal.principal.principal_id,
                        &asset_id,
                    )
                    .await
                    .unwrap()
            } else {
                relay
                    .portal_create_asset(CreateAssetRequest {
                        asset_id: asset_id.clone(),
                        principal_id: principal.principal.principal_id,
                    })
                    .await
                    .unwrap()
            };
            let mut hello = hello(AgentInstanceId::new(), None);
            hello.pairing_mode = PairingMode::ManagedOnDemand;
            hello.target_context = Some(remoteops_domain::TargetContext {
                product_id: "portal-test".into(),
                name: "受管测试目标".into(),
                run_mode: remoteops_domain::AgentRunMode::WindowsService,
                ..Default::default()
            });
            hello.managed_enrollment = Some(ManagedAgentEnrollment {
                target_id: asset.asset.target_id,
                token: asset.enrollment_token,
            });
            let (sender, receiver) = test_channel();
            let registration = relay.register_agent(hello.clone(), sender).await.unwrap();
            assert!(
                relay
                    .commit_agent_resume(
                        hello.agent_instance_id,
                        registration.connection_generation
                    )
                    .await
            );
            assert!(
                relay
                    .finalize_agent_resume(
                        hello.agent_instance_id,
                        registration.connection_generation
                    )
                    .await
                    .is_some()
            );
            Self {
                relay,
                principal_id: principal.principal.principal_id,
                asset_id,
                token: principal.token,
                hello,
                registration,
                receiver,
            }
        }

        async fn issue(&self) -> IssuedInvitation {
            self.relay
                .portal_issue(&self.token, &self.asset_id, issue_request())
                .await
                .unwrap()
        }

        async fn reconnect_agent(&mut self, new_boot: bool) {
            self.hello.resume_token = Some(self.registration.welcome.resume_token.clone());
            if new_boot {
                self.hello.boot_id = AgentBootId::new();
            }
            self.relay
                .mark_agent_disconnected(
                    self.hello.agent_instance_id,
                    self.registration.connection_generation,
                )
                .await;
            let (sender, receiver) = test_channel();
            self.registration = self
                .relay
                .register_agent(self.hello.clone(), sender)
                .await
                .unwrap();
            assert!(
                self.relay
                    .commit_agent_resume(
                        self.hello.agent_instance_id,
                        self.registration.connection_generation
                    )
                    .await
            );
            assert!(
                self.relay
                    .finalize_agent_resume(
                        self.hello.agent_instance_id,
                        self.registration.connection_generation
                    )
                    .await
                    .is_some()
            );
            self.receiver = receiver;
        }
    }

    fn issue_request() -> IssueInvitationRequest {
        IssueInvitationRequest {
            idempotency_key: Uuid::new_v4(),
            replace_active: false,
            expected_revision: None,
        }
    }

    fn first_pair(code: &str) -> PairRequest {
        PairRequest {
            expected_agent_id: None,
            request_id: RequestId::new(),
            pairing_code: Some(AccessCode::parse(code).unwrap()),
            expected_session_id: None,
            permission_mode: PermissionMode::ApprovalRequired,
            connection_resume_token: None,
        }
    }

    #[tokio::test]
    async fn private_distribution_rechecks_durable_managed_authority() {
        let fixture = ManagedFixture::new().await;
        let relay = &fixture.relay;
        let issued = fixture.issue().await;
        let (controller, generation, _receiver) =
            register_controller(relay, ControllerKind::Ai).await;
        let paired = relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let store = relay.portal_store.as_deref().unwrap();
        let connection = store
            .status(fixture.principal_id, &fixture.asset_id, Utc::now())
            .unwrap()
            .connection
            .unwrap();
        assert_eq!(
            relay.tool_sync_status().await["nodes"][0]["sync_status"],
            "pending"
        );
        store
            .close_connection(
                fixture.principal_id,
                connection.connection_id,
                Some(connection.revision),
                Utc::now(),
            )
            .unwrap();
        assert!(
            relay
                .state
                .lock()
                .await
                .session_bindings
                .contains_key(&issued.invitation.target.session_id)
        );
        assert_eq!(
            relay.tool_sync_status().await["nodes"][0]["sync_status"],
            "unpaired"
        );
    }

    #[tokio::test]
    async fn delegated_asset_registers_redeems_and_closes() {
        let fixture =
            ManagedFixture::with_asset(format!("opscenter-managed-{}", "a".repeat(64)), true).await;
        let relay = &fixture.relay;
        let status = relay
            .portal_status(&fixture.token, &fixture.asset_id)
            .await
            .unwrap();
        assert_eq!(status["online"], true);
        let issued = fixture.issue().await;
        let (controller, generation, _receiver) =
            register_controller(relay, ControllerKind::Ai).await;
        let paired = relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let status = relay
            .portal_store
            .as_ref()
            .unwrap()
            .status(fixture.principal_id, &fixture.asset_id, Utc::now())
            .unwrap();
        let connection = status.connection.unwrap();
        let closed = relay
            .portal_close(
                &fixture.token,
                connection.connection_id,
                Some(connection.revision),
            )
            .await
            .unwrap();
        assert_eq!(closed.state, "closed");
        assert!(
            relay
                .pair_controller(controller, generation, first_pair(&issued.code))
                .await
                .error
                .is_some()
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn managed_bootstrap_recovers_only_unfinished_authenticated_registration() {
        for commit_before_crash in [false, true] {
            let fixture = ManagedFixture::new().await;
            // 复用已登记资产，重建第一次 Hello 尚未完成的 Relay 记录。
            fixture.relay.state.lock().await.agents.clear();
            let (sender, _receiver) = test_channel();
            let first = fixture
                .relay
                .register_agent(fixture.hello.clone(), sender)
                .await
                .unwrap();
            if commit_before_crash {
                assert!(
                    fixture
                        .relay
                        .commit_agent_resume(
                            fixture.hello.agent_instance_id,
                            first.connection_generation
                        )
                        .await
                );
            }
            let mut restarted = fixture.hello.clone();
            restarted.boot_id = AgentBootId::new();
            let mut wrong_proof = restarted.clone();
            wrong_proof.managed_enrollment.as_mut().unwrap().token = "invalid".into();
            let (sender, _receiver) = test_channel();
            assert!(
                fixture
                    .relay
                    .register_agent(wrong_proof, sender)
                    .await
                    .is_err()
            );
            let (sender, _receiver) = test_channel();
            let recovered = fixture
                .relay
                .register_agent(restarted.clone(), sender)
                .await
                .unwrap();
            assert!(recovered.welcome.pairing_code.is_none());
            assert_ne!(first.welcome.resume_token, recovered.welcome.resume_token);
            let (sender, _receiver) = test_channel();
            assert!(
                fixture
                    .relay
                    .register_agent(fixture.hello.clone(), sender)
                    .await
                    .is_err(),
                "退役启动不能夺回登记"
            );
            assert!(
                !fixture
                    .relay
                    .commit_agent_resume(
                        fixture.hello.agent_instance_id,
                        first.connection_generation
                    )
                    .await
            );
            assert!(
                fixture
                    .relay
                    .commit_agent_resume(
                        fixture.hello.agent_instance_id,
                        recovered.connection_generation
                    )
                    .await
            );
            assert!(
                fixture
                    .relay
                    .finalize_agent_resume(
                        fixture.hello.agent_instance_id,
                        recovered.connection_generation
                    )
                    .await
                    .is_some()
            );
            fixture
                .relay
                .mark_agent_disconnected(
                    fixture.hello.agent_instance_id,
                    recovered.connection_generation,
                )
                .await;
            restarted.boot_id = AgentBootId::new();
            let (sender, _receiver) = test_channel();
            assert!(
                fixture
                    .relay
                    .register_agent(restarted.clone(), sender)
                    .await
                    .is_err(),
                "完成登记后不能仅凭部署证明恢复"
            );
            restarted.resume_token = Some(recovered.welcome.resume_token);
            let (sender, _receiver) = test_channel();
            assert!(
                fixture
                    .relay
                    .register_agent(restarted, sender)
                    .await
                    .is_ok()
            );
        }
    }

    fn resume_pair(session: SessionId, token: &str) -> PairRequest {
        PairRequest {
            expected_agent_id: None,
            request_id: RequestId::new(),
            pairing_code: None,
            expected_session_id: Some(session),
            permission_mode: PermissionMode::ApprovalRequired,
            connection_resume_token: Some(token.into()),
        }
    }

    #[tokio::test]
    async fn managed_final_registration_requires_durable_confirmation() {
        let mut fixture = ManagedFixture::new().await;
        fixture.relay.state.lock().await.agents.clear();
        let (sender, _receiver) = test_channel();
        let registration = fixture
            .relay
            .register_agent(fixture.hello.clone(), sender)
            .await
            .unwrap();
        let id = fixture.hello.agent_instance_id;
        let generation = registration.connection_generation;
        assert!(fixture.relay.commit_agent_resume(id, generation).await);
        let state_file = TestStateFile::new("managed-final-confirmation");
        std::fs::create_dir_all(&state_file.root).unwrap();
        let blocker = state_file.root.join("not-a-directory");
        std::fs::write(&blocker, b"block").unwrap();
        fixture.relay.state_path = Some(blocker.join("state.json"));
        assert!(
            fixture
                .relay
                .finalize_agent_resume(id, generation)
                .await
                .is_none()
        );
        assert!(!fixture.relay.state.lock().await.agents[&id].ready);
        assert!(
            fixture
                .relay
                .portal_issue(&fixture.token, "asset-a", issue_request())
                .await
                .is_err()
        );
        fixture.relay.state_path = Some(state_file.path.clone());
        let mut hello = fixture.hello.clone();
        hello.resume_token = Some(registration.welcome.resume_token);
        let (sender, _receiver) = test_channel();
        let retry = fixture
            .relay
            .register_agent(hello.clone(), sender)
            .await
            .unwrap();
        assert!(
            fixture
                .relay
                .commit_agent_resume(id, retry.connection_generation)
                .await
        );
        assert!(
            fixture
                .relay
                .finalize_agent_resume(id, retry.connection_generation)
                .await
                .is_some()
        );
        fixture
            .relay
            .mark_agent_disconnected(id, retry.connection_generation)
            .await;
        hello.boot_id = AgentBootId::new();
        hello.resume_token = None;
        let (sender, _receiver) = test_channel();
        assert!(fixture.relay.register_agent(hello, sender).await.is_err());
    }

    #[tokio::test]
    async fn managed_same_boot_retry_reconciles_previous_boot_portal_grant() {
        let fixture = ManagedFixture::new().await;
        let issued = fixture.issue().await;
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let paired = fixture
            .relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let old_session = paired.connection.unwrap().session_id;
        let old_token = paired.connection_resume_token.unwrap();
        let mut retry = fixture.hello.clone();
        retry.boot_id = AgentBootId::new();
        retry.resume_token = Some(fixture.registration.welcome.resume_token.clone());
        {
            let mut state = fixture.relay.state.lock().await;
            // 模拟新 boot JSON 已提交，但门户清理因存储故障中断的恢复状态。
            end_session(&mut state, old_session, "模拟跨存储中断");
            let agent = state.agents.get_mut(&retry.agent_instance_id).unwrap();
            agent.hello.boot_id = retry.boot_id;
            agent.session_id = SessionId::new();
            agent.ready = false;
        }
        let (sender, _receiver) = test_channel();
        assert!(fixture.relay.register_agent(retry, sender).await.is_ok());
        let status = fixture
            .relay
            .portal_status(&fixture.token, "asset-a")
            .await
            .unwrap();
        assert!(status["connection"].is_null());
        assert!(
            fixture
                .relay
                .portal_store
                .as_ref()
                .unwrap()
                .connection_target(&old_token)
                .is_err()
        );
    }

    #[tokio::test]
    async fn managed_waits_without_code_and_rejects_mode_downgrade_and_old_agent() {
        let fixture = ManagedFixture::new().await;
        assert!(fixture.registration.welcome.pairing_code.is_none());
        assert!(fixture.relay.state.lock().await.pairing_index.is_empty());
        let status = fixture
            .relay
            .portal_status(&fixture.token, "asset-a")
            .await
            .unwrap();
        assert_eq!(status["online"], true);
        assert!(status["invitation"].is_null());
        let mut downgraded = fixture.hello.clone();
        downgraded.resume_token = Some(fixture.registration.welcome.resume_token.clone());
        downgraded.pairing_mode = PairingMode::AutoPerBoot;
        downgraded.managed_enrollment = None;
        let (sender, _receiver) = test_channel();
        assert!(
            fixture
                .relay
                .register_agent(downgraded, sender)
                .await
                .is_err()
        );
        let mut legacy = fixture.hello.clone();
        legacy.protocol_version = remoteops_protocol::LEGACY_PROTOCOL_VERSION;
        let (sender, _receiver) = test_channel();
        assert!(fixture.relay.register_agent(legacy, sender).await.is_err());
        assert!(fixture.relay.state.lock().await.pairing_index.is_empty());
    }

    #[tokio::test]
    async fn managed_issue_is_idempotent_and_legacy_controller_cannot_consume() {
        let fixture = ManagedFixture::new().await;
        let request = issue_request();
        let first = fixture
            .relay
            .portal_issue(&fixture.token, "asset-a", request)
            .await
            .unwrap();
        let retry = fixture
            .relay
            .portal_issue(&fixture.token, "asset-a", request)
            .await
            .unwrap();
        assert!(first.code == retry.code, "同一请求必须返回相同码而不回显它");
        assert_eq!(
            first.invitation.target.session_id,
            retry.invitation.target.session_id
        );
        assert_eq!(first.invitation.expires_at, retry.invitation.expires_at);
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        fixture
            .relay
            .state
            .lock()
            .await
            .controllers
            .get_mut(&controller)
            .unwrap()
            .protocol_version = remoteops_protocol::LEGACY_PROTOCOL_VERSION;
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, first_pair(&first.code))
                .await
                .error
                .is_some()
        );
        let status = fixture
            .relay
            .portal_store
            .as_ref()
            .unwrap()
            .status(fixture.principal_id, "asset-a", Utc::now())
            .unwrap();
        assert_eq!(status.invitation.unwrap().state, "issued");
        fixture
            .relay
            .state
            .lock()
            .await
            .controllers
            .get_mut(&controller)
            .unwrap()
            .protocol_version = PROTOCOL_VERSION;
        let pair_request = first_pair(&first.code);
        let result = fixture
            .relay
            .pair_controller(controller, generation, pair_request.clone())
            .await;
        assert!(result.error.is_none());
        let retry = fixture
            .relay
            .pair_controller(controller, generation, pair_request)
            .await;
        assert!(retry.error.is_none());
        assert!(
            result.connection_resume_token == retry.connection_resume_token,
            "响应遗失重试返回原恢复凭据"
        );
        let (other, other_generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        assert!(
            fixture
                .relay
                .pair_controller(other, other_generation, first_pair(&first.code))
                .await
                .error
                .is_some()
        );
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, first_pair(&first.code))
                .await
                .error
                .is_some()
        );
    }

    #[tokio::test]
    async fn managed_expired_invitation_is_not_consumed() {
        let fixture = ManagedFixture::new().await;
        let mut state = fixture.relay.state.lock().await;
        let agent = state
            .agents
            .get_mut(&fixture.hello.agent_instance_id)
            .unwrap();
        let issued = fixture
            .relay
            .portal_store
            .as_ref()
            .unwrap()
            .issue(
                fixture.principal_id,
                "asset-a",
                portal_access::target(agent),
                issue_request(),
                &[],
                Utc::now() - Duration::minutes(11),
            )
            .unwrap();
        agent.session_id = issued.invitation.target.session_id;
        drop(state);
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let result = fixture
            .relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert_eq!(result.error_code, Some(PairingErrorCode::InvitationExpired));
        let status = fixture
            .relay
            .portal_store
            .as_ref()
            .unwrap()
            .status(fixture.principal_id, "asset-a", Utc::now())
            .unwrap();
        assert_eq!(status.invitation.unwrap().state, "expired");
        assert!(status.connection.is_none());
    }

    #[tokio::test]
    async fn managed_same_boot_restores_but_new_boot_revokes_old_authority() {
        let mut fixture = ManagedFixture::new().await;
        let issued = fixture.issue().await;
        let session = issued.invitation.target.session_id;
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let first = fixture
            .relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(first.error.is_none());
        let token = first.connection_resume_token.unwrap();
        fixture.reconnect_agent(false).await;
        assert!(fixture.registration.welcome.pairing_code.is_none());
        let restored = fixture
            .relay
            .pair_controller(controller, generation, resume_pair(session, &token))
            .await;
        assert!(restored.error.is_none());
        assert_eq!(restored.connection.unwrap().session_id, session);
        fixture.reconnect_agent(true).await;
        assert!(fixture.registration.welcome.pairing_code.is_none());
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, resume_pair(session, &token))
                .await
                .error
                .is_some()
        );
        assert!(
            !fixture
                .relay
                .state
                .lock()
                .await
                .session_bindings
                .contains_key(&session)
        );
        assert!(
            fixture
                .relay
                .portal_store
                .as_ref()
                .unwrap()
                .connection_target(&token)
                .is_err()
        );
        let next = fixture.issue().await;
        assert_ne!(next.invitation.target.session_id, session);
    }

    #[tokio::test]
    async fn managed_portal_close_and_principal_revoke_end_runtime_and_resume() {
        for revoke in [false, true] {
            let fixture = ManagedFixture::new().await;
            let issued = fixture.issue().await;
            let session = issued.invitation.target.session_id;
            let (controller, generation, _receiver) =
                register_controller(&fixture.relay, ControllerKind::Ai).await;
            let paired = fixture
                .relay
                .pair_controller(controller, generation, first_pair(&issued.code))
                .await;
            assert!(paired.error.is_none());
            let token = paired.connection_resume_token.unwrap();
            let status = fixture
                .relay
                .portal_store
                .as_ref()
                .unwrap()
                .status(fixture.principal_id, "asset-a", Utc::now())
                .unwrap();
            let connection = status.connection.unwrap();
            if revoke {
                fixture
                    .relay
                    .portal_revoke_principal(fixture.principal_id)
                    .await
                    .unwrap();
            } else {
                fixture
                    .relay
                    .portal_close(
                        &fixture.token,
                        connection.connection_id,
                        Some(connection.revision),
                    )
                    .await
                    .unwrap();
                fixture
                    .relay
                    .portal_close(
                        &fixture.token,
                        connection.connection_id,
                        Some(connection.revision),
                    )
                    .await
                    .unwrap();
            }
            assert!(
                fixture
                    .relay
                    .pair_controller(controller, generation, resume_pair(session, &token))
                    .await
                    .error
                    .is_some()
            );
            assert!(
                !fixture
                    .relay
                    .state
                    .lock()
                    .await
                    .session_bindings
                    .contains_key(&session)
            );
            assert!(
                fixture
                    .relay
                    .portal_store
                    .as_ref()
                    .unwrap()
                    .connection_target(&token)
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn managed_release_closes_persistent_authority_and_resume() {
        let fixture = ManagedFixture::new().await;
        let issued = fixture.issue().await;
        let session = issued.invitation.target.session_id;
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let paired = fixture
            .relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let token = paired.connection_resume_token.unwrap();
        let result = fixture
            .relay
            .release_controller_session(
                controller,
                generation,
                ReleaseSessionRequest {
                    request_id: RequestId::new(),
                    session_id: session,
                },
            )
            .await;
        assert!(result.released);
        assert!(result.error.is_none());
        assert!(
            fixture
                .relay
                .portal_store
                .as_ref()
                .unwrap()
                .connection_target(&token)
                .is_err()
        );
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, resume_pair(session, &token))
                .await
                .error
                .is_some()
        );
        assert!(
            !fixture
                .relay
                .state
                .lock()
                .await
                .session_bindings
                .contains_key(&session)
        );
        assert!(
            fixture
                .relay
                .portal_store
                .as_ref()
                .unwrap()
                .status(fixture.principal_id, "asset-a", Utc::now())
                .unwrap()
                .connection
                .is_none()
        );
    }

    #[tokio::test]
    async fn managed_json_write_failure_is_closed_and_same_key_can_recover() {
        let mut fixture = ManagedFixture::new().await;
        let state_file = TestStateFile::new("managed-issue-recovery");
        std::fs::create_dir_all(&state_file.root).unwrap();
        let blocker = state_file.root.join("not-a-directory");
        std::fs::write(&blocker, b"block parent creation").unwrap();
        fixture.relay.state_path = Some(blocker.join("relay-state.json"));
        let request = issue_request();
        assert!(matches!(
            fixture
                .relay
                .portal_issue(&fixture.token, "asset-a", request)
                .await,
            Err(PortalError::Storage)
        ));
        let status = fixture
            .relay
            .portal_store
            .as_ref()
            .unwrap()
            .status(fixture.principal_id, "asset-a", Utc::now())
            .unwrap();
        let invitation = status.invitation.unwrap();
        let stored = fixture
            .relay
            .portal_store
            .as_ref()
            .unwrap()
            .issue(
                fixture.principal_id,
                "asset-a",
                invitation.target,
                request,
                &[],
                Utc::now(),
            )
            .unwrap();
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, first_pair(&stored.code))
                .await
                .error
                .is_some()
        );
        fixture.relay.state_path = Some(state_file.path.clone());
        let recovered = fixture
            .relay
            .portal_issue(&fixture.token, "asset-a", request)
            .await
            .unwrap();
        assert_eq!(recovered.invitation.invitation_id, invitation.invitation_id);
        assert_eq!(
            recovered.invitation.target.session_id,
            invitation.target.session_id
        );
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, first_pair(&recovered.code))
                .await
                .error
                .is_none()
        );
    }

    #[tokio::test]
    async fn managed_failed_guess_budget_blocks_even_a_valid_invitation() {
        let fixture = ManagedFixture::new().await;
        let issued = fixture.issue().await;
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let wrong = if issued.code == "000000000" {
            "999999999"
        } else {
            "000000000"
        };
        for _ in 0..60 {
            assert!(
                fixture
                    .relay
                    .pair_controller(controller, generation, first_pair(wrong))
                    .await
                    .error
                    .is_some()
            );
        }
        let result = fixture
            .relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(result.error.is_some());
        let status = fixture
            .relay
            .portal_store
            .as_ref()
            .unwrap()
            .status(fixture.principal_id, "asset-a", Utc::now())
            .unwrap();
        assert_eq!(status.invitation.unwrap().state, "issued");
        assert!(status.connection.is_none());
    }

    #[tokio::test]
    async fn managed_controller_transport_recovers_only_with_same_consumer() {
        let fixture = ManagedFixture::new().await;
        let issued = fixture.issue().await;
        let session = issued.invitation.target.session_id;
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let paired = fixture
            .relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let token = paired.connection_resume_token.unwrap();
        fixture
            .relay
            .remove_controller(controller, generation)
            .await;
        let (sender, _receiver) = test_channel();
        let new_generation = fixture
            .relay
            .register_controller(
                controller,
                test_owner_id(),
                ControllerKind::Ai,
                None,
                None,
                sender,
            )
            .await
            .unwrap();
        assert_ne!(generation, new_generation);
        assert!(
            fixture
                .relay
                .pair_controller(controller, new_generation, resume_pair(session, &token))
                .await
                .error
                .is_none()
        );
        fixture
            .relay
            .state
            .lock()
            .await
            .controllers
            .get_mut(&controller)
            .unwrap()
            .installation_id = Some(Uuid::new_v4());
        assert!(
            fixture
                .relay
                .pair_controller(controller, new_generation, resume_pair(session, &token))
                .await
                .error
                .is_some()
        );
        fixture
            .relay
            .state
            .lock()
            .await
            .controllers
            .get_mut(&controller)
            .unwrap()
            .installation_id = None;
        let (other, other_generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        assert!(
            fixture
                .relay
                .pair_controller(other, other_generation, resume_pair(session, &token))
                .await
                .error
                .is_some()
        );
        assert!(
            fixture
                .relay
                .pair_controller(controller, new_generation, resume_pair(session, &token))
                .await
                .error
                .is_none()
        );
    }

    #[tokio::test]
    async fn managed_replace_requires_revision_and_revokes_agent_binding() {
        let mut fixture = ManagedFixture::new().await;
        let issued = fixture.issue().await;
        let session = issued.invitation.target.session_id;
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let paired = fixture
            .relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let token = paired.connection_resume_token.unwrap();
        while fixture.receiver.try_recv().is_ok() {}
        assert!(matches!(
            fixture
                .relay
                .portal_issue(&fixture.token, "asset-a", issue_request())
                .await,
            Err(PortalError::Conflict)
        ));
        let status = fixture
            .relay
            .portal_store
            .as_ref()
            .unwrap()
            .status(fixture.principal_id, "asset-a", Utc::now())
            .unwrap();
        let mut request = IssueInvitationRequest {
            replace_active: true,
            expected_revision: Some(status.asset.revision + 1),
            ..issue_request()
        };
        assert!(matches!(
            fixture
                .relay
                .portal_issue(&fixture.token, "asset-a", request)
                .await,
            Err(PortalError::Conflict)
        ));
        request.expected_revision = Some(status.asset.revision);
        let replacement = fixture
            .relay
            .portal_issue(&fixture.token, "asset-a", request)
            .await
            .unwrap();
        assert_ne!(replacement.invitation.target.session_id, session);
        assert!(replacement.replaced_connection.is_some());
        let mut notified = false;
        while let Ok(message) = fixture.receiver.try_recv() {
            if matches!(message, WireMessage::ControllerBindingRevoked {session_id, ..} if session_id == session)
            {
                notified = true;
            }
        }
        assert!(notified, "替换必须通知 Agent 撤销原绑定");
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, resume_pair(session, &token))
                .await
                .error
                .is_some()
        );
        assert!(
            !fixture
                .relay
                .state
                .lock()
                .await
                .session_bindings
                .contains_key(&session)
        );
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, first_pair(&replacement.code))
                .await
                .error
                .is_none()
        );
    }

    struct InFlightManagedTarget {
        agent: AgentInstanceId,
        session: SessionId,
        request: RequestId,
        receiver: mpsc::Receiver<WireMessage>,
    }

    async fn prepare_managed_in_flight(
        relay: &Relay,
        principal_id: Uuid,
        token: &str,
        asset_id: &str,
        controller: ControllerInstanceId,
        generation: u64,
    ) -> InFlightManagedTarget {
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                asset_id: asset_id.into(),
                principal_id,
            })
            .await
            .unwrap();
        let mut hello = hello(AgentInstanceId::new(), None);
        hello.pairing_mode = PairingMode::ManagedOnDemand;
        hello.target_context = Some(remoteops_domain::TargetContext::default());
        hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let agent = hello.agent_instance_id;
        let (sender, mut receiver) = test_channel();
        let registration = relay.register_agent(hello, sender).await.unwrap();
        assert!(
            relay
                .commit_agent_resume(agent, registration.connection_generation)
                .await
        );
        assert!(
            relay
                .finalize_agent_resume(agent, registration.connection_generation)
                .await
                .is_some()
        );
        let issued = relay
            .portal_issue(token, asset_id, issue_request())
            .await
            .unwrap();
        let session = issued.invitation.target.session_id;
        assert!(
            relay
                .pair_controller(controller, generation, first_pair(&issued.code))
                .await
                .error
                .is_none()
        );
        let request = RequestId::new();
        let sender = controller_sender(relay, controller).await;
        relay
            .forward_controller_request(
                controller,
                generation,
                RemoteRequest {
                    request_id: request,
                    session_id: session,
                    source: EventSource::Ai,
                    operation: RemoteOperation::GetTargetContext,
                    approval_id: None,
                    payload_base64: None,
                    control_proof: None,
                },
                &sender,
            )
            .await;
        assert!(relay.state.lock().await.in_flight.contains_key(&request));
        let mut forwarded = false;
        while let Ok(message) = receiver.try_recv() {
            if matches!(message, WireMessage::AuthorizedRemoteRequest(value) if value.request.request_id == request && value.request.operation == RemoteOperation::GetTargetContext)
            {
                forwarded = true;
            }
        }
        assert!(forwarded, "测试必须真实转发只读请求，并保留在途状态");
        InFlightManagedTarget {
            agent,
            session,
            request,
            receiver,
        }
    }

    #[tokio::test]
    async fn managed_principal_revoke_cleans_every_target_before_json_failure_returns() {
        let mut relay = relay(Duration::minutes(10));
        relay.portal_store = Some(Arc::new(PortalStore::in_memory(test_owner_id()).unwrap()));
        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "multi-target-revoke".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["asset-a".into(), "asset-b".into()],
            })
            .await
            .unwrap();
        let (controller, generation, _controller_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let mut targets = Vec::new();
        for asset_id in ["asset-a", "asset-b"] {
            targets.push(
                prepare_managed_in_flight(
                    &relay,
                    principal.principal.principal_id,
                    &principal.token,
                    asset_id,
                    controller,
                    generation,
                )
                .await,
            );
        }
        {
            let state = relay.state.lock().await;
            assert_eq!(state.session_bindings.len(), 2);
            assert_eq!(state.in_flight.len(), 2);
        }
        let state_file = TestStateFile::new("managed-multi-revoke-failure");
        std::fs::create_dir_all(&state_file.root).unwrap();
        let blocker = state_file.root.join("not-a-directory");
        std::fs::write(&blocker, b"block parent creation").unwrap();
        relay.state_path = Some(blocker.join("relay-state.json"));
        assert!(matches!(
            relay
                .portal_revoke_principal(principal.principal.principal_id)
                .await,
            Err(PortalError::Storage)
        ));
        {
            let state = relay.state.lock().await;
            assert!(state.session_bindings.is_empty());
            assert!(state.in_flight.is_empty());
            assert!(state.controllers[&controller].sessions.is_empty());
            for target in &targets {
                assert!(!state.in_flight.contains_key(&target.request));
                assert_ne!(state.agents[&target.agent].session_id, target.session);
            }
        }
        assert!(
            relay
                .portal_store
                .as_ref()
                .unwrap()
                .authenticate_principal(&principal.token)
                .is_err()
        );
        for target in &mut targets {
            let mut revoked = false;
            while let Ok(message) = target.receiver.try_recv() {
                if matches!(message, WireMessage::ControllerBindingRevoked {session_id, ..} if session_id == target.session)
                {
                    revoked = true;
                }
            }
            assert!(
                revoked,
                "每一个受管目标都必须收到旧绑定撤销，不能被首个落盘错误中断"
            );
        }
    }
    struct AdminManagedTarget {
        hello: AgentHello,
        target_id: String,
        agent_resume_token: String,
        session: SessionId,
        request: RequestId,
        code: String,
        connection_resume_token: String,
        receiver: mpsc::Receiver<WireMessage>,
    }

    async fn prepare_admin_managed_target(
        relay: &Relay,
        principal_id: Uuid,
        token: &str,
        asset_id: &str,
        controller: ControllerInstanceId,
        generation: u64,
    ) -> AdminManagedTarget {
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                principal_id,
                asset_id: asset_id.into(),
            })
            .await
            .unwrap();
        let target_id = asset.asset.target_id;
        let mut hello = hello(AgentInstanceId::new(), None);
        hello.pairing_mode = PairingMode::ManagedOnDemand;
        hello.target_context = Some(remoteops_domain::TargetContext::default());
        hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: target_id.clone(),
            token: asset.enrollment_token,
        });
        let (sender, mut receiver) = test_channel();
        let registration = relay.register_agent(hello.clone(), sender).await.unwrap();
        assert!(
            relay
                .commit_agent_resume(hello.agent_instance_id, registration.connection_generation)
                .await
        );
        assert!(
            relay
                .finalize_agent_resume(hello.agent_instance_id, registration.connection_generation)
                .await
                .is_some()
        );
        let issued = relay
            .portal_issue(token, asset_id, issue_request())
            .await
            .unwrap();
        let session = issued.invitation.target.session_id;
        let paired = relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let request = RequestId::new();
        let sender = controller_sender(relay, controller).await;
        relay
            .forward_controller_request(
                controller,
                generation,
                RemoteRequest {
                    request_id: request,
                    session_id: session,
                    source: EventSource::Ai,
                    operation: RemoteOperation::GetTargetContext,
                    approval_id: None,
                    payload_base64: None,
                    control_proof: None,
                },
                &sender,
            )
            .await;
        assert!(relay.state.lock().await.in_flight.contains_key(&request));
        while receiver.try_recv().is_ok() {}
        AdminManagedTarget {
            hello,
            target_id,
            agent_resume_token: registration.welcome.resume_token,
            session,
            request,
            code: issued.code,
            connection_resume_token: paired.connection_resume_token.unwrap(),
            receiver,
        }
    }

    async fn admin_test_principal(
        relay: &Relay,
        name: &str,
        assets: &[&str],
    ) -> remoteops_portal::CreatedPrincipal {
        relay
            .portal_create_principal(CreatePrincipalRequest {
                name: name.into(),
                owner_id: test_owner_id(),
                allowed_assets: assets.iter().map(|asset| (*asset).into()).collect(),
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn managed_admin_transfer_preserves_other_target_and_agent_identity() {
        use remoteops_portal::{TransferAssetRequest, UpdatePrincipalAssetsRequest};
        let mut relay = relay(Duration::minutes(10));
        relay.portal_store = Some(Arc::new(PortalStore::in_memory(test_owner_id()).unwrap()));
        let destination = admin_test_principal(&relay, "center", &["windows"]).await;
        let source = admin_test_principal(&relay, "linux-test", &["linux"]).await;
        let (controller, generation, _receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let mut windows = prepare_admin_managed_target(
            &relay,
            destination.principal.principal_id,
            &destination.token,
            "windows",
            controller,
            generation,
        )
        .await;
        let mut linux = prepare_admin_managed_target(
            &relay,
            source.principal.principal_id,
            &source.token,
            "linux",
            controller,
            generation,
        )
        .await;
        let updated = relay
            .portal_update_principal_assets(
                destination.principal.principal_id,
                UpdatePrincipalAssetsRequest {
                    expected_revision: destination.principal.revision,
                    idempotency_key: Uuid::new_v4(),
                    add: vec!["linux".into()],
                    remove: vec![],
                },
                "runtime-test",
            )
            .await
            .unwrap();
        assert_eq!(updated.state, "completed");
        {
            let state = relay.state.lock().await;
            assert!(state.session_bindings.contains_key(&windows.session));
            assert!(state.session_bindings.contains_key(&linux.session));
        }
        let before = relay.portal_get_asset(&linux.target_id).await.unwrap();
        let request = TransferAssetRequest {
            expected_principal_id: source.principal.principal_id,
            destination_principal_id: destination.principal.principal_id,
            expected_revision: before.revision,
            idempotency_key: Uuid::new_v4(),
        };
        let operation = relay
            .portal_transfer_asset(&linux.target_id, request.clone(), "runtime-test")
            .await
            .unwrap();
        assert_eq!(operation.state, "completed");
        let after = relay.portal_get_asset(&linux.target_id).await.unwrap();
        assert_eq!(after.target_id, before.target_id);
        assert_eq!(after.asset_id, before.asset_id);
        assert_eq!(after.agent_id, before.agent_id);
        assert_eq!(after.principal_id, destination.principal.principal_id);
        {
            let state = relay.state.lock().await;
            let agent = &state.agents[&linux.hello.agent_instance_id];
            assert_eq!(
                agent.managed_target_id.as_deref(),
                Some(linux.target_id.as_str())
            );
            assert_eq!(
                agent.resume_token.as_deref(),
                Some(linux.agent_resume_token.as_str())
            );
            assert_eq!(agent.hello.boot_id, linux.hello.boot_id);
            assert!(agent.ready && agent.sender.is_some());
            assert!(!state.session_bindings.contains_key(&linux.session));
            assert!(!state.in_flight.contains_key(&linux.request));
            assert!(state.session_bindings.contains_key(&windows.session));
            assert!(state.in_flight.contains_key(&windows.request));
            assert!(
                state.controllers[&controller]
                    .sessions
                    .contains(&windows.session)
            );
        }
        assert!(matches!(
            windows.receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let mut revoked = false;
        while let Ok(message) = linux.receiver.try_recv() {
            revoked |= matches!(message, WireMessage::ControllerBindingRevoked { session_id, .. }
                if session_id == linux.session);
        }
        assert!(revoked);
        assert!(relay.portal_status(&source.token, "linux").await.is_err());
        assert!(
            relay
                .portal_issue(&source.token, "linux", issue_request())
                .await
                .is_err()
        );
        assert!(
            relay
                .portal_status(&destination.token, "windows")
                .await
                .is_ok()
        );
        assert!(
            relay
                .portal_status(&destination.token, "linux")
                .await
                .is_ok()
        );
        assert!(
            relay
                .pair_controller(controller, generation, first_pair(&linux.code))
                .await
                .error
                .is_some()
        );
        assert!(
            relay
                .pair_controller(
                    controller,
                    generation,
                    resume_pair(linux.session, &linux.connection_resume_token)
                )
                .await
                .error
                .is_some()
        );

        // 原登记证明与恢复令牌继续恢复同一 Agent，迁移不要求重新部署。
        linux.hello.resume_token = Some(linux.agent_resume_token.clone());
        let (sender, receiver) = test_channel();
        let resumed = relay
            .register_agent(linux.hello.clone(), sender)
            .await
            .unwrap();
        assert_eq!(
            resumed.welcome.managed_target_id.as_deref(),
            Some(linux.target_id.as_str())
        );
        assert!(
            relay
                .commit_agent_resume(linux.hello.agent_instance_id, resumed.connection_generation)
                .await
        );
        assert!(
            relay
                .finalize_agent_resume(linux.hello.agent_instance_id, resumed.connection_generation)
                .await
                .is_some()
        );
        linux.receiver = receiver;
        let issued = relay
            .portal_issue(&destination.token, "linux", issue_request())
            .await
            .unwrap();
        let paired = relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let new_session = issued.invitation.target.session_id;
        let replayed = relay
            .portal_transfer_asset(&linux.target_id, request, "runtime-test")
            .await
            .unwrap();
        assert_eq!(replayed.operation_id, operation.operation_id);
        let state = relay.state.lock().await;
        assert!(state.session_bindings.contains_key(&new_session));
        assert!(state.session_bindings.contains_key(&windows.session));
    }

    #[tokio::test]
    async fn managed_admin_acl_changes_only_end_removed_targets() {
        use remoteops_portal::UpdatePrincipalAssetsRequest;
        let mut relay = relay(Duration::minutes(10));
        relay.portal_store = Some(Arc::new(PortalStore::in_memory(test_owner_id()).unwrap()));
        let principal = admin_test_principal(&relay, "center", &["windows", "linux"]).await;
        let id = principal.principal.principal_id;
        let (controller, generation, _receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let windows = prepare_admin_managed_target(
            &relay,
            id,
            &principal.token,
            "windows",
            controller,
            generation,
        )
        .await;
        let linux = prepare_admin_managed_target(
            &relay,
            id,
            &principal.token,
            "linux",
            controller,
            generation,
        )
        .await;
        let operation = relay
            .portal_update_principal_assets(
                id,
                UpdatePrincipalAssetsRequest {
                    expected_revision: principal.principal.revision,
                    idempotency_key: Uuid::new_v4(),
                    add: vec!["future".into()],
                    remove: vec!["linux".into()],
                },
                "runtime-test",
            )
            .await
            .unwrap();
        assert_eq!(operation.state, "completed");
        {
            let state = relay.state.lock().await;
            assert!(state.session_bindings.contains_key(&windows.session));
            assert!(state.in_flight.contains_key(&windows.request));
            assert!(!state.session_bindings.contains_key(&linux.session));
            assert!(!state.in_flight.contains_key(&linux.request));
            assert_eq!(
                state.agents[&linux.hello.agent_instance_id]
                    .resume_token
                    .as_deref(),
                Some(linux.agent_resume_token.as_str())
            );
        }
        assert!(
            relay
                .portal_status(&principal.token, "windows")
                .await
                .is_ok()
        );
        assert!(
            relay
                .portal_issue(&principal.token, "linux", issue_request())
                .await
                .is_err()
        );
        assert!(
            relay
                .pair_controller(controller, generation, first_pair(&linux.code))
                .await
                .error
                .is_some()
        );
        assert!(
            relay
                .pair_controller(
                    controller,
                    generation,
                    resume_pair(linux.session, &linux.connection_resume_token)
                )
                .await
                .error
                .is_some()
        );
        let latest = relay.portal_get_principal(id).await.unwrap();
        assert!(latest.allowed_assets.contains(&"future".to_owned()));
        assert!(!latest.allowed_assets.contains(&"linux".to_owned()));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn managed_admin_removed_acl_preserves_agent_reconnect() {
        use remoteops_portal::UpdatePrincipalAssetsRequest;
        let mut fixture = ManagedFixture::new().await;
        let enrollment = fixture.hello.managed_enrollment.as_ref().unwrap().clone();
        let before = fixture
            .relay
            .portal_get_asset(&enrollment.target_id)
            .await
            .unwrap();
        let issued = fixture.issue().await;
        let old_session = issued.invitation.target.session_id;
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let paired = fixture
            .relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let old_resume = paired.connection_resume_token.unwrap();
        let principal = fixture
            .relay
            .portal_get_principal(fixture.principal_id)
            .await
            .unwrap();
        fixture
            .relay
            .portal_update_principal_assets(
                fixture.principal_id,
                UpdatePrincipalAssetsRequest {
                    expected_revision: principal.revision,
                    idempotency_key: Uuid::new_v4(),
                    add: vec![],
                    remove: vec!["asset-a".into()],
                },
                "runtime-test",
            )
            .await
            .unwrap();

        // 门户授权撤销不删除受管部署身份，也不阻止同次启动和新启动恢复。
        for new_boot in [false, true] {
            fixture.reconnect_agent(new_boot).await;
            assert_eq!(
                fixture.registration.welcome.managed_target_id.as_deref(),
                Some(enrollment.target_id.as_str())
            );
            assert!(fixture.registration.welcome.pairing_code.is_none());
            let current = fixture
                .relay
                .portal_get_asset(&enrollment.target_id)
                .await
                .unwrap();
            assert_eq!(current.agent_id, before.agent_id);
            assert_eq!(current.target_id, before.target_id);
            let proof = fixture.hello.managed_enrollment.as_ref().unwrap();
            assert_eq!(proof.target_id, enrollment.target_id);
            assert_eq!(proof.token, enrollment.token);
            assert!(
                fixture.relay.state.lock().await.agents[&fixture.hello.agent_instance_id].ready
            );
            assert!(
                fixture
                    .relay
                    .portal_status(&fixture.token, "asset-a")
                    .await
                    .is_err()
            );
            assert!(
                fixture
                    .relay
                    .portal_issue(&fixture.token, "asset-a", issue_request())
                    .await
                    .is_err()
            );
            assert!(
                fixture
                    .relay
                    .pair_controller(
                        controller,
                        generation,
                        resume_pair(old_session, &old_resume)
                    )
                    .await
                    .error
                    .is_some()
            );
        }
        let mut downgraded = fixture.hello.clone();
        downgraded.pairing_mode = PairingMode::AutoPerBoot;
        downgraded.managed_enrollment = None;
        let (sender, _receiver) = test_channel();
        assert!(
            fixture
                .relay
                .register_agent(downgraded, sender)
                .await
                .is_err()
        );
        let principal = fixture
            .relay
            .portal_get_principal(fixture.principal_id)
            .await
            .unwrap();
        fixture
            .relay
            .portal_update_principal_assets(
                fixture.principal_id,
                UpdatePrincipalAssetsRequest {
                    expected_revision: principal.revision,
                    idempotency_key: Uuid::new_v4(),
                    add: vec!["asset-a".into()],
                    remove: vec![],
                },
                "runtime-test",
            )
            .await
            .unwrap();
        assert!(
            fixture
                .relay
                .portal_status(&fixture.token, "asset-a")
                .await
                .is_ok()
        );
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, first_pair(&issued.code))
                .await
                .error
                .is_some()
        );
        assert!(
            fixture
                .relay
                .pair_controller(
                    controller,
                    generation,
                    resume_pair(old_session, &old_resume)
                )
                .await
                .error
                .is_some()
        );
        let fresh = fixture.issue().await;
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, first_pair(&fresh.code))
                .await
                .error
                .is_none()
        );
    }

    #[tokio::test]
    async fn managed_admin_transfer_revokes_unredeemed_invitation() {
        use remoteops_portal::TransferAssetRequest;
        let fixture = ManagedFixture::new().await;
        let destination = admin_test_principal(&fixture.relay, "destination", &["asset-a"]).await;
        let issued = fixture.issue().await;
        let target_id = &fixture.hello.managed_enrollment.as_ref().unwrap().target_id;
        let asset = fixture.relay.portal_get_asset(target_id).await.unwrap();
        let (controller, generation, _receiver) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let operation = fixture
            .relay
            .portal_transfer_asset(
                target_id,
                TransferAssetRequest {
                    expected_principal_id: fixture.principal_id,
                    destination_principal_id: destination.principal.principal_id,
                    expected_revision: asset.revision,
                    idempotency_key: Uuid::new_v4(),
                },
                "runtime-test",
            )
            .await
            .unwrap();
        assert_eq!(operation.state, "completed");
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, first_pair(&issued.code))
                .await
                .error
                .is_some()
        );
        assert!(
            fixture
                .relay
                .portal_store
                .as_ref()
                .unwrap()
                .invitation_target(&issued.code, Utc::now())
                .is_err()
        );
        let fresh = fixture
            .relay
            .portal_issue(&destination.token, "asset-a", issue_request())
            .await
            .unwrap();
        assert!(
            fixture
                .relay
                .pair_controller(controller, generation, first_pair(&fresh.code))
                .await
                .error
                .is_none()
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn managed_admin_pending_transfer_reconciles_after_restart() {
        use remoteops_portal::TransferAssetRequest;
        let state_file = TestStateFile::new("managed-transfer-restart");
        let relay = persisted_relay(&state_file.path, Duration::minutes(10)).unwrap();
        let source = admin_test_principal(&relay, "source", &["linux"]).await;
        let destination = admin_test_principal(&relay, "destination", &["linux"]).await;
        let (controller, generation, _controller_receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let mut linux = prepare_admin_managed_target(
            &relay,
            source.principal.principal_id,
            &source.token,
            "linux",
            controller,
            generation,
        )
        .await;
        let before = relay.portal_get_asset(&linux.target_id).await.unwrap();
        let request = TransferAssetRequest {
            expected_principal_id: source.principal.principal_id,
            destination_principal_id: destination.principal.principal_id,
            expected_revision: before.revision,
            idempotency_key: Uuid::new_v4(),
        };
        // 模拟 SQLite 已提交、Relay 尚未清理旧会话即退出的进程边界。
        let pending = relay
            .portal_store
            .as_ref()
            .unwrap()
            .transfer_asset(&linux.target_id, request.clone(), "runtime-test")
            .unwrap();
        assert_eq!(pending.state, "pending");
        assert!(
            relay
                .state
                .lock()
                .await
                .session_bindings
                .contains_key(&linux.session)
        );
        drop(relay);

        let restored = persisted_relay(&state_file.path, Duration::minutes(10)).unwrap();
        let completed = restored
            .portal_admin_operation(pending.operation_id)
            .await
            .unwrap();
        assert_eq!(completed.state, "completed");
        assert!(
            restored
                .portal_store
                .as_ref()
                .unwrap()
                .pending_admin_operations()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            restored
                .portal_get_asset(&linux.target_id)
                .await
                .unwrap()
                .principal_id,
            destination.principal.principal_id
        );
        {
            let state = restored.state.lock().await;
            assert!(state.controllers.is_empty());
            assert!(state.session_bindings.is_empty());
            assert!(state.in_flight.is_empty());
            let agent = &state.agents[&linux.hello.agent_instance_id];
            assert_ne!(agent.session_id, linux.session);
            assert_eq!(
                agent.resume_token.as_deref(),
                Some(linux.agent_resume_token.as_str())
            );
            assert_eq!(
                agent.managed_target_id.as_deref(),
                Some(linux.target_id.as_str())
            );
        }
        linux.hello.resume_token = Some(linux.agent_resume_token.clone());
        let (sender, _agent_receiver) = test_channel();
        let resumed = restored.register_agent(linux.hello, sender).await.unwrap();
        assert!(
            restored
                .commit_agent_resume(before.agent_id.unwrap(), resumed.connection_generation)
                .await
        );
        assert!(
            restored
                .finalize_agent_resume(before.agent_id.unwrap(), resumed.connection_generation)
                .await
                .is_some()
        );
        let (sender, _controller_receiver) = test_channel();
        let generation = restored
            .register_controller(
                controller,
                test_owner_id(),
                ControllerKind::Ai,
                None,
                None,
                sender,
            )
            .await
            .unwrap();
        assert!(
            restored
                .pair_controller(controller, generation, first_pair(&linux.code))
                .await
                .error
                .is_some()
        );
        assert!(
            restored
                .pair_controller(
                    controller,
                    generation,
                    resume_pair(linux.session, &linux.connection_resume_token)
                )
                .await
                .error
                .is_some()
        );
        let issued = restored
            .portal_issue(&destination.token, "linux", issue_request())
            .await
            .unwrap();
        assert!(
            restored
                .pair_controller(controller, generation, first_pair(&issued.code))
                .await
                .error
                .is_none()
        );
        let replayed = restored
            .portal_transfer_asset(&linux.target_id, request, "runtime-test")
            .await
            .unwrap();
        assert_eq!(replayed.operation_id, pending.operation_id);
        assert!(
            restored
                .state
                .lock()
                .await
                .session_bindings
                .contains_key(&issued.invitation.target.session_id)
        );

        // 再次读取真实 JSON，确认启动收敛后的会话边界已经持久化。
        drop(restored);
        let persisted = persisted_relay(&state_file.path, Duration::minutes(10)).unwrap();
        assert_ne!(
            persisted.state.lock().await.agents[&before.agent_id.unwrap()].session_id,
            linux.session
        );
        assert_eq!(
            persisted
                .portal_admin_operation(pending.operation_id)
                .await
                .unwrap()
                .state,
            "completed"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn managed_admin_transfer_json_failure_blocks_until_idempotent_retry() {
        use remoteops_portal::TransferAssetRequest;
        let mut relay = relay(Duration::minutes(10));
        relay.portal_store = Some(Arc::new(PortalStore::in_memory(test_owner_id()).unwrap()));
        let source = admin_test_principal(&relay, "source", &["linux"]).await;
        let destination = admin_test_principal(&relay, "destination", &["linux"]).await;
        let (controller, generation, _receiver) =
            register_controller(&relay, ControllerKind::Ai).await;
        let linux = prepare_admin_managed_target(
            &relay,
            source.principal.principal_id,
            &source.token,
            "linux",
            controller,
            generation,
        )
        .await;
        let before = relay.portal_get_asset(&linux.target_id).await.unwrap();
        let request = TransferAssetRequest {
            expected_principal_id: source.principal.principal_id,
            destination_principal_id: destination.principal.principal_id,
            expected_revision: before.revision,
            idempotency_key: Uuid::new_v4(),
        };
        let state_file = TestStateFile::new("managed-transfer-recovery");
        std::fs::create_dir_all(&state_file.root).unwrap();
        let blocker = state_file.root.join("not-a-directory");
        std::fs::write(&blocker, b"block parent creation").unwrap();
        relay.state_path = Some(blocker.join("relay-state.json"));
        assert!(matches!(
            relay
                .portal_transfer_asset(&linux.target_id, request.clone(), "runtime-test")
                .await,
            Err(PortalError::Storage)
        ));
        let pending = relay
            .portal_store
            .as_ref()
            .unwrap()
            .pending_admin_operations()
            .unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].state, "pending");
        let operation_id = pending[0].operation_id;
        assert_eq!(
            relay
                .portal_admin_operation(operation_id)
                .await
                .unwrap()
                .state,
            "pending"
        );
        assert_eq!(
            relay
                .portal_get_asset(&linux.target_id)
                .await
                .unwrap()
                .principal_id,
            destination.principal.principal_id
        );
        assert!(
            relay
                .portal_issue(&destination.token, "linux", issue_request())
                .await
                .is_err()
        );
        assert!(
            relay
                .pair_controller(controller, generation, first_pair(&linux.code))
                .await
                .error
                .is_some()
        );
        assert!(
            relay
                .pair_controller(
                    controller,
                    generation,
                    resume_pair(linux.session, &linux.connection_resume_token)
                )
                .await
                .error
                .is_some()
        );
        {
            let state = relay.state.lock().await;
            assert!(!state.session_bindings.contains_key(&linux.session));
            assert!(!state.in_flight.contains_key(&linux.request));
        }
        relay.state_path = Some(state_file.path.clone());
        let completed = relay
            .portal_transfer_asset(&linux.target_id, request.clone(), "runtime-test")
            .await
            .unwrap();
        assert_eq!(completed.operation_id, operation_id);
        assert_eq!(completed.state, "completed");
        assert!(state_file.path.exists());
        assert!(
            relay
                .portal_store
                .as_ref()
                .unwrap()
                .pending_admin_operations()
                .unwrap()
                .is_empty()
        );
        let issued = relay
            .portal_issue(&destination.token, "linux", issue_request())
            .await
            .unwrap();
        let paired = relay
            .pair_controller(controller, generation, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let new_session = issued.invitation.target.session_id;
        let token = paired.connection_resume_token.unwrap();
        let replayed = relay
            .portal_transfer_asset(&linux.target_id, request, "runtime-test")
            .await
            .unwrap();
        assert_eq!(replayed.operation_id, operation_id);
        assert!(
            relay
                .state
                .lock()
                .await
                .session_bindings
                .contains_key(&new_session)
        );
        assert!(
            relay
                .pair_controller(controller, generation, resume_pair(new_session, &token))
                .await
                .error
                .is_none()
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines, reason = "覆盖三通道共存、权限独立与生命周期隔离")]
    async fn hybrid_three_channels_coexist_with_independent_permissions_and_lifecycle() {
        let mut relay = relay(Duration::minutes(10));
        relay.portal_store = Some(Arc::new(PortalStore::in_memory(test_owner_id()).unwrap()));
        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-hybrid-test".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["hybrid-host-1".into()],
            })
            .await
            .unwrap();
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                asset_id: "hybrid-host-1".into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::HybridManaged;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "remoteops-hybrid".into(),
            name: "三通道混合测试主机".into(),
            run_mode: remoteops_domain::AgentRunMode::Interactive,
            ..Default::default()
        });
        agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let (agent_tx, _agent_rx) = test_channel();
        let reg = relay
            .register_agent(agent_hello.clone(), agent_tx)
            .await
            .unwrap();
        assert!(reg.welcome.pairing_code.is_some());
        assert!(reg.welcome.managed_target_id.is_some());
        assert!(
            relay
                .commit_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
                .await
        );
        assert!(
            relay
                .finalize_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
                .await
                .is_some()
        );
        let session = relay.state.lock().await.agents[&agent_hello.agent_instance_id].session_id;
        let native_code = reg.welcome.pairing_code.clone().unwrap();

        // 1. 通道 1（原生控制码 -> AI MCP）配对并升为 FullAccess。
        let (native_ai, native_gen, _native_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        let native_pair = relay
            .pair_controller(
                native_ai,
                native_gen,
                PairRequest {
                    expected_agent_id: None,
                    expected_session_id: None,
                    connection_resume_token: None,
                    request_id: RequestId::new(),
                    pairing_code: Some(native_code.clone()),
                    permission_mode: PermissionMode::ControllerApproved,
                },
            )
            .await;
        assert!(native_pair.error.is_none());
        assert_eq!(
            native_pair.connection.as_ref().unwrap().permission_mode,
            PermissionMode::ControllerApproved
        );
        let native_initial = control::refresh_control_state_for_slot(
            &mut *relay.state.lock().await,
            session,
            BindingSlot::NativeAi,
        )
        .unwrap();
        let (ctl_tx, mut ctl_rx) = test_channel();
        relay
            .handle_controller_control_state(
                native_ai,
                native_gen,
                ControlStateRequest {
                    request_id: RequestId::new(),
                    session_id: session,
                    expected: Some(native_initial),
                    mode: Some(ControllerControlMode::FullAccess),
                    source: Some(ControlSource::Mcp),
                },
                &ctl_tx,
            )
            .await;
        assert!(matches!(
            ctl_rx.try_recv().unwrap(),
            WireMessage::ControlStateResult(r) if r.error.is_none()
        ));

        // 2. 通道 2（OpsCenter 门户控制码 -> MCP/WebAPI）同时配对，不踢通道 1，且各自权限独立。
        let issued = relay
            .portal_issue(&principal.token, "hybrid-host-1", issue_request())
            .await
            .unwrap();
        assert_eq!(issued.invitation.target.session_id, session);
        // 已经占用通道 1 的同一控制端尝试兑换门户码必须被拒绝，且不得提前核销门户一次性邀请。
        assert!(
            relay
                .pair_controller(native_ai, native_gen, first_pair(&issued.code))
                .await
                .error
                .is_some()
        );
        let (portal_ai, portal_gen, _portal_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        let portal_pair = relay
            .pair_controller(
                portal_ai,
                portal_gen,
                PairRequest {
                    expected_agent_id: None,
                    expected_session_id: None,
                    connection_resume_token: None,
                    request_id: RequestId::new(),
                    pairing_code: Some(AccessCode::parse(&issued.code).unwrap()),
                    permission_mode: PermissionMode::ControllerApproved,
                },
            )
            .await;
        assert!(portal_pair.error.is_none());
        // 通道 2 内不允许第二个控制端同时接入同一门户码。
        let (portal_ai_2, portal_gen_2, _portal_rx_2) =
            register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(portal_ai_2, portal_gen_2, first_pair(&issued.code))
                .await
                .error
                .is_some()
        );

        // 3. 通道 3（人工运维远程桌面）以 ReadOnly 配对查看，绝不改变通道 1 / 通道 2 权限。
        let (human, human_gen, _human_rx) =
            register_controller(&relay, ControllerKind::Human).await;
        let human_pair = relay
            .pair_controller(
                human,
                human_gen,
                PairRequest {
                    expected_agent_id: None,
                    expected_session_id: None,
                    connection_resume_token: None,
                    request_id: RequestId::new(),
                    pairing_code: Some(native_code),
                    permission_mode: PermissionMode::ReadOnly,
                },
            )
            .await;
        assert!(human_pair.error.is_none());
        assert_eq!(
            human_pair.connection.as_ref().unwrap().permission_mode,
            PermissionMode::ReadOnly
        );
        {
            let mut state = relay.state.lock().await;
            let native_state =
                control::refresh_control_state_for_slot(&mut state, session, BindingSlot::NativeAi)
                    .unwrap();
            let portal_state =
                control::refresh_control_state_for_slot(&mut state, session, BindingSlot::PortalAi)
                    .unwrap();
            assert_eq!(native_state.mode, ControllerControlMode::FullAccess);
            assert_eq!(portal_state.mode, ControllerControlMode::StepByStep);
            let bindings = &state.session_bindings[&session];
            assert_eq!(
                bindings.permission_mode_for_slot(BindingSlot::Human),
                PermissionMode::ReadOnly
            );
            assert_eq!(
                bindings.permission_mode_for_slot(BindingSlot::NativeAi),
                PermissionMode::ControllerApproved
            );
            assert_eq!(
                bindings.permission_mode_for_slot(BindingSlot::PortalAi),
                PermissionMode::ControllerApproved
            );
        }

        // 4. 通道 3 显式人工接管时暂停两条 AI 通道；解除接管后两条通道各自恢复原状。
        let hs = controller_sender(&relay, human).await;
        relay
            .forward_controller_request(
                human,
                human_gen,
                test_remote_request(session, RemoteOperation::HumanTakeover),
                &hs,
            )
            .await;
        {
            let mut state = relay.state.lock().await;
            assert_eq!(
                control::refresh_control_state_for_slot(&mut state, session, BindingSlot::NativeAi)
                    .unwrap()
                    .mode,
                ControllerControlMode::ReadOnly
            );
            assert_eq!(
                control::refresh_control_state_for_slot(&mut state, session, BindingSlot::PortalAi)
                    .unwrap()
                    .mode,
                ControllerControlMode::ReadOnly
            );
        }
        relay
            .forward_controller_request(
                human,
                human_gen,
                test_remote_request(session, RemoteOperation::ReleaseHumanTakeover),
                &hs,
            )
            .await;
        {
            let mut state = relay.state.lock().await;
            assert_eq!(
                control::refresh_control_state_for_slot(&mut state, session, BindingSlot::NativeAi)
                    .unwrap()
                    .mode,
                ControllerControlMode::FullAccess
            );
            assert_eq!(
                control::refresh_control_state_for_slot(&mut state, session, BindingSlot::PortalAi)
                    .unwrap()
                    .mode,
                ControllerControlMode::StepByStep
            );
        }

        // 5. OpsCenter 单独关闭通道 2 连接，通道 1（原生 AI）与通道 3（人工桌面）仍保持在线且权限不变。
        let portal_conn = relay
            .portal_store
            .as_ref()
            .unwrap()
            .status(principal.principal.principal_id, "hybrid-host-1", Utc::now())
            .unwrap()
            .connection
            .unwrap();
        let closed = relay
            .portal_close(
                &principal.token,
                portal_conn.connection_id,
                Some(portal_conn.revision),
            )
            .await
            .unwrap();
        assert_eq!(closed.state, "closed");
        {
            let state = relay.state.lock().await;
            let bindings = &state.session_bindings[&session];
            assert!(bindings.portal_ai.is_none());
            assert!(bindings.ai.is_some());
            assert!(bindings.human.is_some());
            assert_eq!(
                bindings
                    .ai
                    .as_ref()
                    .unwrap()
                    .control_state
                    .as_ref()
                    .unwrap()
                    .mode,
                ControllerControlMode::FullAccess
            );
        }
    }

    #[tokio::test]
    async fn fake_resume_token_cannot_bypass_new_agent_registration_rate_limit() {
        let relay = relay(Duration::minutes(10));
        let peer: std::net::IpAddr = "203.0.113.55".parse().unwrap();
        for _ in 0..MAX_NEW_AGENT_REGISTRATIONS_PER_IP_PER_MINUTE {
            let mut req = hello(AgentInstanceId::new(), Some("forged-resume-token".into()));
            req.managed_enrollment = None;
            let (tx, _rx) = test_channel();
            assert!(relay.register_agent_from(req, tx, Some(peer)).await.is_ok());
        }
        let forged = hello(AgentInstanceId::new(), Some("forged-resume-token".into()));
        let (tx, _rx) = test_channel();
        assert!(
            relay
                .register_agent_from(forged, tx, Some(peer))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn half_handshake_after_welcome_ack_is_reclaimed_after_timeout() {
        let relay = relay(Duration::minutes(10));
        let id = AgentInstanceId::new();
        let (tx, _rx) = test_channel();
        let reg = relay
            .register_agent(hello(id, None), tx)
            .await
            .unwrap();
        // 仅确认 AgentWelcomeAck（写入 resume_token 但 previous 为 Absent），不发 AgentResumeCommitAck。
        assert!(relay.commit_agent_resume(id, reg.connection_generation).await);
        {
            let mut state = relay.state.lock().await;
            let agent = state.agents.get_mut(&id).unwrap();
            agent.last_seen = Utc::now() - AGENT_WELCOME_ACK_TIMEOUT - Duration::seconds(5);
        }
        relay.cleanup_expired().await;
        assert!(!relay.state.lock().await.agents.contains_key(&id));
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn disconnected_managed_controller_recovers_within_grace_and_reclaims_after_grace() {
        let mut fixture = ManagedFixture::new().await;
        fixture.relay = fixture
            .relay
            .with_portal_disconnect_grace(time::Duration::from_secs(90));
        let issued = fixture.issue().await;
        let first_session = issued.invitation.target.session_id;
        let (controller, gen1, _rx1) = register_controller(&fixture.relay, ControllerKind::Ai).await;
        let first_req = first_pair(&issued.code);
        let first_req_id = first_req.request_id;
        let paired = fixture
            .relay
            .pair_controller(controller, gen1, first_req)
            .await;
        assert!(paired.error.is_none());
        let resume_token = paired.connection_resume_token.clone().unwrap();

        // 1. 控制端失联但未满 90 秒宽限：状态仍 active，拒绝重发码，允许凭原 resume_token 恢复。
        fixture
            .relay
            .remove_controller_before(controller, gen1, None)
            .await;
        time::advance(time::Duration::from_secs(89)).await;
        fixture.relay.cleanup_expired().await;
        assert!(
            fixture
                .relay
                .portal_status(&fixture.token, &fixture.asset_id)
                .await
                .unwrap()["connection"]
                .is_object()
        );
        assert!(matches!(
            fixture
                .relay
                .portal_issue(&fixture.token, &fixture.asset_id, issue_request())
                .await,
            Err(PortalError::Conflict)
        ));

        let (tx2, _rx2) = test_channel();
        let gen2 = fixture
            .relay
            .register_controller(
                controller,
                test_owner_id(),
                ControllerKind::Ai,
                None,
                None,
                tx2,
            )
            .await
            .unwrap();
        let resumed = fixture
            .relay
            .pair_controller(controller, gen2, resume_pair(first_session, &resume_token))
            .await;
        assert!(resumed.error.is_none());
        assert!(fixture.relay.state.lock().await.portal_disconnects.is_empty());

        // 2. 再次失联并超过 90 秒：自动回收、轮换 ManagedOnDemand session_id、记录审计、拒绝旧凭据与幂等重放。
        fixture
            .relay
            .remove_controller_before(controller, gen2, None)
            .await;
        time::advance(time::Duration::from_secs(90)).await;
        fixture.relay.cleanup_expired().await;

        let status = fixture
            .relay
            .portal_status(&fixture.token, &fixture.asset_id)
            .await
            .unwrap();
        assert!(status["connection"].is_null());
        assert_eq!(status["invitation"]["state"], "revoked");
        assert_ne!(
            fixture.relay.state.lock().await.agents[&fixture.hello.agent_instance_id].session_id,
            first_session
        );
        assert!(
            fixture
                .relay
                .state
                .lock()
                .await
                .audit_log
                .iter()
                .any(|entry| entry.action == "portal_connection_reclaimed")
        );

        let (tx3, _rx3) = test_channel();
        let gen3 = fixture
            .relay
            .register_controller(
                controller,
                test_owner_id(),
                ControllerKind::Ai,
                None,
                None,
                tx3,
            )
            .await
            .unwrap();
        assert!(
            fixture
                .relay
                .pair_controller(controller, gen3, resume_pair(first_session, &resume_token))
                .await
                .error
                .is_some()
        );
        assert!(
            fixture
                .relay
                .pair_controller(
                    controller,
                    gen3,
                    PairRequest {
                        expected_agent_id: None,
                        expected_session_id: None,
                        connection_resume_token: None,
                        request_id: first_req_id,
                        pairing_code: Some(AccessCode::parse(&issued.code).unwrap()),
                        permission_mode: PermissionMode::ControllerApproved,
                    },
                )
                .await
                .error
                .is_some()
        );
        // OpsCenter 无需 replace_active 即可直接签发新码。
        let reissued = fixture.issue().await;
        assert_ne!(reissued.invitation.target.session_id, first_session);
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn batch_reclaim_closes_six_disconnected_targets_and_lazy_reclaim_is_target_scoped() {
        let mut relay = relay(Duration::minutes(10))
            .with_portal_disconnect_grace(time::Duration::from_secs(90));
        relay.portal_store = Some(Arc::new(PortalStore::in_memory(test_owner_id()).unwrap()));
        let asset_names: Vec<String> = (1..=6).map(|idx| format!("zombie-host-{idx}")).collect();
        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-six-hosts".into(),
                owner_id: test_owner_id(),
                allowed_assets: asset_names.clone(),
            })
            .await
            .unwrap();

        let mut paired_controllers = Vec::new();
        for name in &asset_names {
            let asset = relay
                .portal_create_asset(CreateAssetRequest {
                    asset_id: name.clone(),
                    principal_id: principal.principal.principal_id,
                })
                .await
                .unwrap();
            let mut agent_hello = hello(AgentInstanceId::new(), None);
            agent_hello.pairing_mode = PairingMode::ManagedOnDemand;
            agent_hello.target_context = Some(remoteops_domain::TargetContext {
                product_id: "portal-six-test".into(),
                name: name.clone(),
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

            let issued = relay
                .portal_issue(&principal.token, name, issue_request())
                .await
                .unwrap();
            let (ctl, ctl_gen, _ctl_rx) = register_controller(&relay, ControllerKind::Ai).await;
            let paired = relay
                .pair_controller(ctl, ctl_gen, first_pair(&issued.code))
                .await;
            assert!(paired.error.is_none());
            paired_controllers.push((ctl, ctl_gen));
        }

        // 六台控制端同时断线并超过 90 秒宽限（先不调用 cleanup_expired）。
        for (ctl, ctl_gen) in paired_controllers {
            relay.remove_controller_before(ctl, ctl_gen, None).await;
        }
        time::advance(time::Duration::from_secs(90)).await;

        // 1. status 单目标懒收敛仅回收 zombie-host-1，不越权触碰其余 5 台。
        assert!(
            relay
                .portal_status(&principal.token, "zombie-host-1")
                .await
                .unwrap()["connection"]
                .is_null()
        );
        assert_eq!(
            relay
                .portal_store
                .as_ref()
                .unwrap()
                .active_connections()
                .unwrap()
                .len(),
            5
        );

        // 2. issue 单目标懒收敛直接回收 zombie-host-2 并签发新码。
        assert!(
            relay
                .portal_issue(&principal.token, "zombie-host-2", issue_request())
                .await
                .is_ok()
        );
        assert_eq!(
            relay
                .portal_store
                .as_ref()
                .unwrap()
                .active_connections()
                .unwrap()
                .len(),
            4
        );

        // 3. 后台 cleanup_expired 单事务批量回收剩余 4 台。
        relay.cleanup_expired().await;
        assert!(
            relay
                .portal_store
                .as_ref()
                .unwrap()
                .active_connections()
                .unwrap()
                .is_empty()
        );
        for name in &asset_names {
            if name != "zombie-host-2" {
                assert!(
                    relay
                        .portal_issue(&principal.token, name, issue_request())
                        .await
                        .is_ok()
                );
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn agent_temporary_offline_pauses_grace_until_agent_returns_or_lease_expires() {
        let mut fixture = ManagedFixture::new().await;
        fixture.relay = fixture
            .relay
            .with_portal_disconnect_grace(time::Duration::from_secs(90));
        let issued = fixture.issue().await;
        let session = issued.invitation.target.session_id;
        let (controller, gen1, _rx1) = register_controller(&fixture.relay, ControllerKind::Ai).await;
        let paired = fixture
            .relay
            .pair_controller(controller, gen1, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let resume_token = paired.connection_resume_token.unwrap();

        // 控制端和 Agent 同时掉线，但 Agent 租约仍有效。
        fixture
            .relay
            .remove_controller_before(controller, gen1, None)
            .await;
        fixture
            .relay
            .mark_agent_disconnected(
                fixture.hello.agent_instance_id,
                fixture.registration.connection_generation,
            )
            .await;

        // 推进超过 90 秒并多次对账：因 Agent 暂时离线且租约有效，不得误回收。
        for _ in 0..3 {
            time::advance(time::Duration::from_secs(40)).await;
            fixture.relay.cleanup_expired().await;
        }
        assert!(
            fixture
                .relay
                .portal_status(&fixture.token, &fixture.asset_id)
                .await
                .unwrap()["connection"]
                .is_object()
        );

        // Agent 同 boot 恢复在线，存活 MCP 仍可凭原 resume_token 恢复。
        fixture.reconnect_agent(false).await;
        let (tx2, _rx2) = test_channel();
        let gen2 = fixture
            .relay
            .register_controller(
                controller,
                test_owner_id(),
                ControllerKind::Ai,
                None,
                None,
                tx2,
            )
            .await
            .unwrap();
        let resumed = fixture
            .relay
            .pair_controller(controller, gen2, resume_pair(session, &resume_token))
            .await;
        assert!(resumed.error.is_none());

        // 再次同时离线并令 Agent 租约彻底过期：宽限到期后必须完成回收并轮换 session_id。
        fixture
            .relay
            .remove_controller_before(controller, gen2, None)
            .await;
        fixture
            .relay
            .mark_agent_disconnected(
                fixture.hello.agent_instance_id,
                fixture.registration.connection_generation,
            )
            .await;
        {
            let mut state = fixture.relay.state.lock().await;
            let agent = state
                .agents
                .get_mut(&fixture.hello.agent_instance_id)
                .unwrap();
            agent.lease.expires_at = Utc::now() - Duration::minutes(1);
        }
        fixture.relay.cleanup_expired().await;
        time::advance(time::Duration::from_secs(90)).await;
        fixture.relay.cleanup_expired().await;
        assert!(
            fixture
                .relay
                .portal_status(&fixture.token, &fixture.asset_id)
                .await
                .unwrap()["connection"]
                .is_null()
        );
        assert_ne!(
            fixture.relay.state.lock().await.agents[&fixture.hello.agent_instance_id].session_id,
            session,
            "租约过期回收后 ManagedOnDemand session_id 必须已轮换"
        );
        assert!(
            fixture
                .relay
                .portal_store
                .as_ref()
                .unwrap()
                .connection_for_token(&resume_token)
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn relay_restart_gives_full_grace_from_first_tick_and_reclaims_dead_mcp() {
        let state_file = TestStateFile::new("portal-restart-grace");
        let relay1 = Relay::new_with_state_path(
            Duration::minutes(10),
            15,
            test_owner_id(),
            HUMAN_TOKEN.into(),
            AI_TOKEN.into(),
            &state_file.path,
        )
        .unwrap()
        .with_portal_disconnect_grace(time::Duration::from_secs(90));
        let principal = relay1
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-restart".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["restart-host".into()],
            })
            .await
            .unwrap();
        let asset = relay1
            .portal_create_asset(CreateAssetRequest {
                asset_id: "restart-host".into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::ManagedOnDemand;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "portal-restart".into(),
            name: "重启测试主机".into(),
            run_mode: remoteops_domain::AgentRunMode::WindowsService,
            ..Default::default()
        });
        agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let (tx, _rx) = test_channel();
        let reg1 = relay1.register_agent(agent_hello.clone(), tx).await.unwrap();
        assert!(relay1.commit_agent_resume(agent_hello.agent_instance_id, reg1.connection_generation).await);
        assert!(relay1.finalize_agent_resume(agent_hello.agent_instance_id, reg1.connection_generation).await.is_some());

        let issued = relay1
            .portal_issue(&principal.token, "restart-host", issue_request())
            .await
            .unwrap();
        let session = issued.invitation.target.session_id;
        let (ctl, gen1, _ctl_rx) = register_controller(&relay1, ControllerKind::Ai).await;
        let paired = relay1
            .pair_controller(ctl, gen1, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let resume_token = paired.connection_resume_token.unwrap();
        drop(relay1);

        // 模拟 Relay 停机 10 分钟后重启：停机时长绝不计入重启后的 90 秒宽限期。
        time::advance(time::Duration::from_mins(10)).await;
        let relay2 = Relay::new_with_state_path(
            Duration::minutes(10),
            15,
            test_owner_id(),
            HUMAN_TOKEN.into(),
            AI_TOKEN.into(),
            &state_file.path,
        )
        .unwrap()
        .with_portal_disconnect_grace(time::Duration::from_secs(90));

        // Agent 先同 boot 恢复在线。
        agent_hello.resume_token = Some(reg1.welcome.resume_token.clone());
        let (tx2, _rx2) = test_channel();
        let reg2 = relay2.register_agent(agent_hello.clone(), tx2).await.unwrap();
        assert!(relay2.commit_agent_resume(agent_hello.agent_instance_id, reg2.connection_generation).await);
        assert!(relay2.finalize_agent_resume(agent_hello.agent_instance_id, reg2.connection_generation).await.is_some());

        // 首次 cleanup_expired 仅打上重启后的单调起点，不得立即关闭。
        relay2.cleanup_expired().await;
        assert!(
            relay2
                .portal_status(&principal.token, "restart-host")
                .await
                .unwrap()["connection"]
                .is_object()
        );
        // 宽限期内（30 秒后）存活 MCP 仍可顺利恢复。
        time::advance(time::Duration::from_secs(30)).await;
        relay2.cleanup_expired().await;
        let (ctl_tx2, _ctl_rx2) = test_channel();
        let gen2 = relay2
            .register_controller(
                ctl,
                test_owner_id(),
                ControllerKind::Ai,
                None,
                None,
                ctl_tx2,
            )
            .await
            .unwrap();
        assert!(
            relay2
                .pair_controller(ctl, gen2, resume_pair(session, &resume_token))
                .await
                .error
                .is_none()
        );

        // 再次重启但 MCP 不再重连：首次对账打点后满 90 秒自动回收。
        drop(relay2);
        let relay3 = Relay::new_with_state_path(
            Duration::minutes(10),
            15,
            test_owner_id(),
            HUMAN_TOKEN.into(),
            AI_TOKEN.into(),
            &state_file.path,
        )
        .unwrap()
        .with_portal_disconnect_grace(time::Duration::from_secs(90));
        agent_hello.resume_token = Some(reg2.welcome.resume_token.clone());
        let (tx3, _rx3) = test_channel();
        let reg3 = relay3.register_agent(agent_hello.clone(), tx3).await.unwrap();
        assert!(relay3.commit_agent_resume(agent_hello.agent_instance_id, reg3.connection_generation).await);
        assert!(relay3.finalize_agent_resume(agent_hello.agent_instance_id, reg3.connection_generation).await.is_some());

        relay3.cleanup_expired().await;
        time::advance(time::Duration::from_secs(90)).await;
        relay3.cleanup_expired().await;
        assert!(
            relay3
                .portal_status(&principal.token, "restart-host")
                .await
                .unwrap()["connection"]
                .is_null()
        );
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn hybrid_reclaim_and_stale_close_preserve_native_ai_and_human_channels() {
        let mut relay = relay(Duration::minutes(10))
            .with_portal_disconnect_grace(time::Duration::from_secs(90));
        relay.portal_store = Some(Arc::new(PortalStore::in_memory(test_owner_id()).unwrap()));
        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-hybrid-reclaim".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["hybrid-reclaim-1".into()],
            })
            .await
            .unwrap();
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                asset_id: "hybrid-reclaim-1".into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::HybridManaged;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "remoteops-hybrid".into(),
            name: "三通道回收测试主机".into(),
            run_mode: remoteops_domain::AgentRunMode::Interactive,
            ..Default::default()
        });
        agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let (agent_tx, _agent_rx) = test_channel();
        let reg = relay.register_agent(agent_hello.clone(), agent_tx).await.unwrap();
        assert!(relay.commit_agent_resume(agent_hello.agent_instance_id, reg.connection_generation).await);
        assert!(relay.finalize_agent_resume(agent_hello.agent_instance_id, reg.connection_generation).await.is_some());
        let session = relay.state.lock().await.agents[&agent_hello.agent_instance_id].session_id;
        let native_code = reg.welcome.pairing_code.clone().unwrap();

        // 建立通道 1（原生 AI + FullAccess）与通道 3（人工桌面）。
        let (native_ai, native_gen, _native_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(
                    native_ai,
                    native_gen,
                    PairRequest {
                        expected_agent_id: None,
                        expected_session_id: None,
                        connection_resume_token: None,
                        request_id: RequestId::new(),
                        pairing_code: Some(native_code.clone()),
                        permission_mode: PermissionMode::ControllerApproved,
                    },
                )
                .await
                .error
                .is_none()
        );
        let native_initial = control::refresh_control_state_for_slot(
            &mut *relay.state.lock().await,
            session,
            BindingSlot::NativeAi,
        )
        .unwrap();
        let (ctl_tx, mut ctl_rx) = test_channel();
        relay
            .handle_controller_control_state(
                native_ai,
                native_gen,
                ControlStateRequest {
                    request_id: RequestId::new(),
                    session_id: session,
                    expected: Some(native_initial),
                    mode: Some(ControllerControlMode::FullAccess),
                    source: Some(ControlSource::Mcp),
                },
                &ctl_tx,
            )
            .await;
        assert!(matches!(
            ctl_rx.try_recv().unwrap(),
            WireMessage::ControlStateResult(r) if r.error.is_none()
        ));

        let (human, human_gen, _human_rx) =
            register_controller(&relay, ControllerKind::Human).await;
        assert!(
            relay
                .pair_controller(
                    human,
                    human_gen,
                    PairRequest {
                        expected_agent_id: None,
                        expected_session_id: None,
                        connection_resume_token: None,
                        request_id: RequestId::new(),
                        pairing_code: Some(native_code),
                        permission_mode: PermissionMode::ReadOnly,
                    },
                )
                .await
                .error
                .is_none()
        );

        // 建立通道 2（门户 AI）后失联并超过宽限期。
        let issued1 = relay
            .portal_issue(&principal.token, "hybrid-reclaim-1", issue_request())
            .await
            .unwrap();
        let (portal_ai, portal_gen, _portal_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(portal_ai, portal_gen, first_pair(&issued1.code))
                .await
                .error
                .is_none()
        );
        let old_conn_id: Uuid = relay
            .portal_status(&principal.token, "hybrid-reclaim-1")
            .await
            .unwrap()["connection"]["connection_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        relay.remove_controller_before(portal_ai, portal_gen, None).await;
        // 模拟 90 秒期间通道 1（原生 AI）、通道 3（人工桌面）与 Agent 持续心跳保活，仅通道 2 失联。
        for _ in 0..3 {
            time::advance(time::Duration::from_secs(30)).await;
            relay.touch_controller(native_ai, native_gen).await;
            relay.touch_controller(human, human_gen).await;
            relay
                .state
                .lock()
                .await
                .agents
                .get_mut(&agent_hello.agent_instance_id)
                .unwrap()
                .last_seen = Utc::now();
            relay.cleanup_expired().await;
        }

        // 通道 2 回收后，通道 1 与通道 3 均保持在线且 session_id 不轮换。
        assert!(
            relay
                .portal_status(&principal.token, "hybrid-reclaim-1")
                .await
                .unwrap()["connection"]
                .is_null()
        );
        {
            let state = relay.state.lock().await;
            assert_eq!(state.agents[&agent_hello.agent_instance_id].session_id, session);
            let bindings = &state.session_bindings[&session];
            assert!(bindings.portal_ai.is_none());
            assert!(bindings.ai.is_some());
            assert!(bindings.human.is_some());
            assert_eq!(
                bindings.ai.as_ref().unwrap().control_state.as_ref().unwrap().mode,
                ControllerControlMode::FullAccess
            );
        }

        // 在同一 session 上重新接入新的通道 2 连接 Z；用旧 old_conn_id 幂等关闭绝不得误杀 Z（F3 防护）。
        let issued2 = relay
            .portal_issue(&principal.token, "hybrid-reclaim-1", issue_request())
            .await
            .unwrap();
        let (portal_z, portal_z_gen, _portal_z_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(portal_z, portal_z_gen, first_pair(&issued2.code))
                .await
                .error
                .is_none()
        );
        let z_conn_id: Uuid = relay
            .portal_status(&principal.token, "hybrid-reclaim-1")
            .await
            .unwrap()["connection"]["connection_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert_ne!(z_conn_id, old_conn_id);

        let stale_closed = relay
            .portal_close(&principal.token, old_conn_id, None)
            .await
            .unwrap();
        assert_eq!(stale_closed.state, "closed");
        {
            let state = relay.state.lock().await;
            let bindings = &state.session_bindings[&session];
            assert_eq!(bindings.managed_connection_id, Some(z_conn_id));
            assert_eq!(
                bindings.portal_ai.as_ref().map(|b| b.controller_id),
                Some(portal_z)
            );
        }
    }

    #[tokio::test]
    async fn unrebound_ai_controller_release_closes_only_its_own_portal_connection() {
        let fixture = ManagedFixture::new().await;
        let issued = fixture.issue().await;
        let session = issued.invitation.target.session_id;
        let (owner_ctl, gen1, _rx1) = register_controller(&fixture.relay, ControllerKind::Ai).await;
        let paired = fixture
            .relay
            .pair_controller(owner_ctl, gen1, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());

        // 控制端 A 断线（门户连接仍 active 但未绑定 slot）。
        fixture
            .relay
            .remove_controller_before(owner_ctl, gen1, None)
            .await;

        // 冒充的另一控制端 B 发起 ReleaseSessionRequest 不得关闭 A 的门户连接，且返回 released=false。
        let (other_ctl, other_gen, _other_rx) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let forged = fixture
            .relay
            .release_controller_session(
                other_ctl,
                other_gen,
                ReleaseSessionRequest {
                    request_id: RequestId::new(),
                    session_id: session,
                },
            )
            .await;
        assert!(!forged.released);
        assert!(
            fixture
                .relay
                .portal_status(&fixture.token, &fixture.asset_id)
                .await
                .unwrap()["connection"]
                .is_object()
        );

        // 原控制端 A 换代重连后尚未恢复绑定就主动退出释放，应准确按归属关闭门户连接并返回 released=true。
        let (tx2, _rx2) = test_channel();
        let gen2 = fixture
            .relay
            .register_controller(
                owner_ctl,
                test_owner_id(),
                ControllerKind::Ai,
                None,
                None,
                tx2,
            )
            .await
            .unwrap();
        let released = fixture
            .relay
            .release_controller_session(
                owner_ctl,
                gen2,
                ReleaseSessionRequest {
                    request_id: RequestId::new(),
                    session_id: session,
                },
            )
            .await;
        assert!(released.released);
        assert!(released.error.is_none());
        assert!(
            fixture
                .relay
                .portal_status(&fixture.token, &fixture.asset_id)
                .await
                .unwrap()["connection"]
                .is_null()
        );
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_portal_sqlite_error_backs_off_and_recovers() {
        let files = TestStateFile::new("portal-reconcile-backoff");
        std::fs::create_dir_all(&files.root).unwrap();
        let portal_db = files.root.join("portal.sqlite");
        let portal_store = Arc::new(PortalStore::open(&portal_db, test_owner_id()).unwrap());
        let mut relay = relay(Duration::minutes(10))
            .with_portal_disconnect_grace(time::Duration::from_secs(90));
        relay.portal_store = Some(portal_store);

        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-backoff".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["backoff-host".into()],
            })
            .await
            .unwrap();
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                asset_id: "backoff-host".into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::ManagedOnDemand;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "portal-backoff".into(),
            name: "退避测试主机".into(),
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

        let issued = relay
            .portal_issue(&principal.token, "backoff-host", issue_request())
            .await
            .unwrap();
        let (ctl, ctl_gen, _ctl_rx) = register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(ctl, ctl_gen, first_pair(&issued.code))
                .await
                .error
                .is_none()
        );
        relay.remove_controller_before(ctl, ctl_gen, None).await;
        time::advance(time::Duration::from_secs(90)).await;

        let raw_conn = rusqlite::Connection::open(&portal_db).unwrap();
        raw_conn
            .execute_batch(
                "CREATE TRIGGER reject_reconcile BEFORE UPDATE ON portal_connections \
                 BEGIN SELECT RAISE(ABORT, 'injected_reconcile_fault'); END;",
            )
            .unwrap();

        relay.cleanup_expired().await;
        assert!(relay.state.lock().await.portal_reconcile_backoff.is_some());

        // 故障恢复后等待退避窗口到期，下一次对账完成关闭并清除退避状态。
        raw_conn
            .execute_batch("DROP TRIGGER reject_reconcile;")
            .unwrap();
        time::advance(time::Duration::from_secs(2)).await;
        relay.cleanup_expired().await;
        assert!(relay.state.lock().await.portal_reconcile_backoff.is_none());
        assert!(
            relay
                .portal_status(&principal.token, "backoff-host")
                .await
                .unwrap()["connection"]
                .is_null()
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn hybrid_native_ai_and_human_release_are_not_blocked_by_portal_channel() {
        let mut relay = relay(Duration::minutes(10));
        relay.portal_store = Some(Arc::new(PortalStore::in_memory(test_owner_id()).unwrap()));
        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-hybrid-release".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["hybrid-rel-1".into()],
            })
            .await
            .unwrap();
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                asset_id: "hybrid-rel-1".into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::HybridManaged;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "remoteops-hybrid".into(),
            name: "三通道释放测试主机".into(),
            run_mode: remoteops_domain::AgentRunMode::Interactive,
            ..Default::default()
        });
        agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let (agent_tx, _agent_rx) = test_channel();
        let reg = relay.register_agent(agent_hello.clone(), agent_tx).await.unwrap();
        assert!(relay.commit_agent_resume(agent_hello.agent_instance_id, reg.connection_generation).await);
        assert!(relay.finalize_agent_resume(agent_hello.agent_instance_id, reg.connection_generation).await.is_some());
        let session = relay.state.lock().await.agents[&agent_hello.agent_instance_id].session_id;
        let native_code = reg.welcome.pairing_code.clone().unwrap();

        // 通道 1（原生 AI）、通道 2（门户 AI）、通道 3（人工桌面）同时在线。
        let (native_ai, native_gen, _native_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(
                    native_ai,
                    native_gen,
                    PairRequest {
                        expected_agent_id: None,
                        expected_session_id: None,
                        connection_resume_token: None,
                        request_id: RequestId::new(),
                        pairing_code: Some(native_code.clone()),
                        permission_mode: PermissionMode::ControllerApproved,
                    },
                )
                .await
                .error
                .is_none()
        );
        let issued = relay
            .portal_issue(&principal.token, "hybrid-rel-1", issue_request())
            .await
            .unwrap();
        let (portal_ai, portal_gen, _portal_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(portal_ai, portal_gen, first_pair(&issued.code))
                .await
                .error
                .is_none()
        );
        let (human, human_gen, _human_rx) =
            register_controller(&relay, ControllerKind::Human).await;
        assert!(
            relay
                .pair_controller(
                    human,
                    human_gen,
                    PairRequest {
                        expected_agent_id: None,
                        expected_session_id: None,
                        connection_resume_token: None,
                        request_id: RequestId::new(),
                        pairing_code: Some(native_code),
                        permission_mode: PermissionMode::ReadOnly,
                    },
                )
                .await
                .error
                .is_none()
        );

        // 通道 1（原生 AI）主动释放：绝不得被通道 2 门户连接拦成 OwnedByOther！
        let native_rel = relay
            .release_controller_session(
                native_ai,
                native_gen,
                ReleaseSessionRequest {
                    request_id: RequestId::new(),
                    session_id: session,
                },
            )
            .await;
        assert!(native_rel.released && native_rel.error.is_none());
        {
            let state = relay.state.lock().await;
            let bindings = &state.session_bindings[&session];
            assert!(bindings.ai.is_none(), "原生 AI 槽位必须已解绑");
            assert!(bindings.portal_ai.is_some(), "通道 2 门户槽位不得受影响");
            assert!(bindings.human.is_some(), "通道 3 人工槽位不得受影响");
        }
        assert!(
            relay
                .portal_status(&principal.token, "hybrid-rel-1")
                .await
                .unwrap()["connection"]
                .is_object()
        );

        // 通道 3（人工桌面）主动释放，通道 2 依然不受影响。
        let human_rel = relay
            .release_controller_session(
                human,
                human_gen,
                ReleaseSessionRequest {
                    request_id: RequestId::new(),
                    session_id: session,
                },
            )
            .await;
        assert!(human_rel.released && human_rel.error.is_none());
        assert!(relay.state.lock().await.session_bindings[&session].human.is_none());
        assert!(relay.state.lock().await.session_bindings[&session].portal_ai.is_some());

        // 通道 2（门户 AI）主动释放：关闭门户授权并彻底清空绑定。
        let portal_rel = relay
            .release_controller_session(
                portal_ai,
                portal_gen,
                ReleaseSessionRequest {
                    request_id: RequestId::new(),
                    session_id: session,
                },
            )
            .await;
        assert!(portal_rel.released && portal_rel.error.is_none());
        assert!(!relay.state.lock().await.session_bindings.contains_key(&session));
        assert!(
            relay
                .portal_status(&principal.token, "hybrid-rel-1")
                .await
                .unwrap()["connection"]
                .is_null()
        );
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn repeated_short_agent_flaps_accumulate_online_disconnect_time_and_reclaim() {
        let mut fixture = ManagedFixture::new().await;
        fixture.relay = fixture
            .relay
            .with_portal_disconnect_grace(time::Duration::from_secs(90));
        let issued = fixture.issue().await;
        let (controller, gen1, _rx1) = register_controller(&fixture.relay, ControllerKind::Ai).await;
        assert!(
            fixture
                .relay
                .pair_controller(controller, gen1, first_pair(&issued.code))
                .await
                .error
                .is_none()
        );

        // 控制端永久失联，但 Agent 每在线 40 秒就同 boot 短断 30 秒，累计在线时长必须累加而非归零。
        fixture
            .relay
            .remove_controller_before(controller, gen1, None)
            .await;

        // 第 1 段在线：累计 40s（< 90s）。
        time::advance(time::Duration::from_secs(40)).await;
        fixture.relay.cleanup_expired().await;
        assert!(
            fixture
                .relay
                .portal_status(&fixture.token, &fixture.asset_id)
                .await
                .unwrap()["connection"]
                .is_object()
        );

        // 第 1 段离线：暂停 30s，不涨计时也不归零。
        fixture
            .relay
            .mark_agent_disconnected(
                fixture.hello.agent_instance_id,
                fixture.registration.connection_generation,
            )
            .await;
        fixture.relay.cleanup_expired().await;
        time::advance(time::Duration::from_secs(30)).await;
        fixture.relay.cleanup_expired().await;

        // 第 2 段在线：再累计 40s（总计 80s < 90s，仍未回收）。
        fixture.reconnect_agent(false).await;
        time::advance(time::Duration::from_secs(40)).await;
        fixture.relay.cleanup_expired().await;
        assert!(
            fixture
                .relay
                .portal_status(&fixture.token, &fixture.asset_id)
                .await
                .unwrap()["connection"]
                .is_object()
        );

        // 第 2 段离线：再暂停 30s。
        fixture
            .relay
            .mark_agent_disconnected(
                fixture.hello.agent_instance_id,
                fixture.registration.connection_generation,
            )
            .await;
        fixture.relay.cleanup_expired().await;
        time::advance(time::Duration::from_secs(30)).await;
        fixture.relay.cleanup_expired().await;

        // 第 3 段在线：再过 15s（累计 95s >= 90s），即便每次单段在线不足 90s 也必须被彻底回收。
        fixture.reconnect_agent(false).await;
        time::advance(time::Duration::from_secs(15)).await;
        fixture.relay.cleanup_expired().await;
        assert!(
            fixture
                .relay
                .portal_status(&fixture.token, &fixture.asset_id)
                .await
                .unwrap()["connection"]
                .is_null()
        );
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn transient_recovery_storage_error_is_retryable_and_terminal_failure_detaches_slot() {
        let files = TestStateFile::new("portal-transient-recovery");
        std::fs::create_dir_all(&files.root).unwrap();
        let portal_db = files.root.join("portal.sqlite");
        let portal_store = Arc::new(PortalStore::open(&portal_db, test_owner_id()).unwrap());
        let mut relay = relay(Duration::minutes(10));
        relay.portal_store = Some(portal_store);

        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-transient-recovery".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["transient-host".into()],
            })
            .await
            .unwrap();
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                asset_id: "transient-host".into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::ManagedOnDemand;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "portal-transient".into(),
            name: "瞬态故障恢复主机".into(),
            run_mode: remoteops_domain::AgentRunMode::WindowsService,
            ..Default::default()
        });
        agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let (agent_tx, _agent_rx) = test_channel();
        let reg = relay
            .register_agent(agent_hello.clone(), agent_tx)
            .await
            .unwrap();
        assert!(
            relay
                .commit_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
                .await
        );
        assert!(
            relay
                .finalize_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
                .await
                .is_some()
        );

        let issued = relay
            .portal_issue(&principal.token, "transient-host", issue_request())
            .await
            .unwrap();
        let session = issued.invitation.target.session_id;
        let (ctl, ctl_gen, _rx) = register_controller(&relay, ControllerKind::Ai).await;
        let paired = relay
            .pair_controller(ctl, ctl_gen, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let resume_token = paired.connection_resume_token.unwrap();

        // 1. 模拟自动恢复遇到真实 SQLite 读取故障（PortalError::Storage）：返回 AgentOffline（可重试），不误拆活槽；故障恢复后成功恢复。
        let raw_conn = rusqlite::Connection::open(&portal_db).unwrap();
        raw_conn
            .execute_batch("ALTER TABLE portal_connections RENAME TO portal_connections_bak;")
            .unwrap();
        let retryable = relay
            .pair_controller(ctl, ctl_gen, resume_pair(session, &resume_token))
            .await;
        assert_eq!(retryable.error_code, Some(PairingErrorCode::AgentOffline));
        assert!(relay.state.lock().await.session_bindings.contains_key(&session));
        raw_conn
            .execute_batch("ALTER TABLE portal_connections_bak RENAME TO portal_connections;")
            .unwrap();
        let recovered = relay
            .pair_controller(ctl, ctl_gen, resume_pair(session, &resume_token))
            .await;
        assert!(recovered.error.is_none(), "存储恢复后自动恢复应能顺利成功");

        // 2. 模拟伪造/过期恢复凭据命中仍存活的有效受管连接：Relay 绝不得误拆活跃连接槽位。
        let forged = relay
            .pair_controller(ctl, ctl_gen, resume_pair(session, "ropr1.invalid.token"))
            .await;
        assert_ne!(forged.error_code, Some(PairingErrorCode::AgentOffline));
        assert!(
            relay
                .state
                .lock()
                .await
                .session_bindings
                .get(&session)
                .and_then(|b| b.portal_ai.as_ref())
                .is_some(),
            "无效或旧版恢复凭据不得误拆仍存活的有效受管槽位"
        );

        // 3. 当门户库中的该连接确实被终态关闭/撤销时，自动恢复返回终态拒绝并精确摘除该 PortalAi 槽位。
        let active_conn_id: Uuid = relay
            .portal_status(&principal.token, "transient-host")
            .await
            .unwrap()["connection"]["connection_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        relay
            .portal_store
            .as_ref()
            .unwrap()
            .close_connection_by_id(active_conn_id)
            .unwrap();
        let terminal = relay
            .pair_controller(ctl, ctl_gen, resume_pair(session, &resume_token))
            .await;
        assert_ne!(terminal.error_code, Some(PairingErrorCode::AgentOffline));
        assert!(
            !relay
                .state
                .lock()
                .await
                .session_bindings
                .contains_key(&session),
            "已确认终态失效的受管连接恢复失败后，Relay 必须摘除该 PortalAi 槽位"
        );
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn reconcile_partial_batch_failure_finalizes_already_committed_revocations() {
        let files = TestStateFile::new("portal-partial-batch-finalize");
        std::fs::create_dir_all(&files.root).unwrap();
        let portal_db = files.root.join("portal.sqlite");
        let portal_store = Arc::new(PortalStore::open(&portal_db, test_owner_id()).unwrap());
        let mut relay = relay(Duration::minutes(10));
        relay.portal_store = Some(portal_store);

        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-partial-batch".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["host-legacy-p".into(), "host-install-p".into()],
            })
            .await
            .unwrap();

        let mut sessions = Vec::new();
        for name in ["host-legacy-p", "host-install-p"] {
            let asset = relay
                .portal_create_asset(CreateAssetRequest {
                    asset_id: name.into(),
                    principal_id: principal.principal.principal_id,
                })
                .await
                .unwrap();
            let mut agent_hello = hello(AgentInstanceId::new(), None);
            agent_hello.pairing_mode = PairingMode::ManagedOnDemand;
            agent_hello.target_context = Some(remoteops_domain::TargetContext {
                product_id: "portal-partial".into(),
                name: name.into(),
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
            sessions.push((name, agent_hello.agent_instance_id));
        }

        // 配对第一台（legacy, installation_id=None）与第二台（installed）。
        let inv1 = relay
            .portal_issue(&principal.token, "host-legacy-p", issue_request())
            .await
            .unwrap();
        let old_session_1 = inv1.invitation.target.session_id;
        let (ctl1, gen1, _rx1) = register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(ctl1, gen1, first_pair(&inv1.code))
                .await
                .error
                .is_none()
        );

        let inv2 = relay
            .portal_issue(&principal.token, "host-install-p", issue_request())
            .await
            .unwrap();
        let install_2 = Uuid::new_v4();
        let (ctl2, gen2, _rx2) = register_controller(&relay, ControllerKind::Ai).await;
        relay
            .state
            .lock()
            .await
            .controllers
            .get_mut(&ctl2)
            .unwrap()
            .installation_id = Some(install_2);
        assert!(
            relay
                .pair_controller(ctl2, gen2, first_pair(&inv2.code))
                .await
                .error
                .is_none()
        );
        let conn2_id: Uuid = relay
            .portal_status(&principal.token, "host-install-p")
            .await
            .unwrap()["connection"]["connection_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        // 仅让第二台连接的 UPDATE 报错，同时两项待补偿都在队列里。
        let raw_conn = rusqlite::Connection::open(&portal_db).unwrap();
        raw_conn
            .execute_batch(&format!(
                "CREATE TRIGGER fail_second_pending BEFORE UPDATE ON portal_connections \
                 WHEN NEW.id = '{conn2_id}' BEGIN SELECT RAISE(ABORT, 'second_stage_fail'); END;"
            ))
            .unwrap();
        {
            let mut state = relay.state.lock().await;
            state.portal_revoke_legacy_pending = true;
            state.portal_revoked_installations.insert(install_2);
        }

        // 执行一次对账：阶段 1（legacy）已提交关闭，阶段 2（install_2）报错；
        // 阶段 1 必须已经完成运行态清理、session 轮换与审计，不得因阶段 2 提前返回而丢失收尾！
        relay.cleanup_expired().await;
        {
            let state = relay.state.lock().await;
            assert!(!state.portal_revoke_legacy_pending);
            assert!(state.portal_revoked_installations.contains(&install_2));
            assert_ne!(
                state.agents[&sessions[0].1].session_id, old_session_1,
                "已提交的阶段 1 必须立即轮换 session_id"
            );
            assert!(!state.session_bindings.contains_key(&old_session_1));
            assert!(
                state
                    .audit_log
                    .iter()
                    .any(|e| e.action == "portal_connection_reclaimed")
            );
        }
        raw_conn
            .execute_batch("DROP TRIGGER fail_second_pending;")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn orphan_portal_release_detaches_slot_and_schedules_force_close_on_sqlite_write_fault() {
        let files = TestStateFile::new("portal-orphan-release-fault");
        std::fs::create_dir_all(&files.root).unwrap();
        let portal_db = files.root.join("portal.sqlite");
        let portal_store = Arc::new(PortalStore::open(&portal_db, test_owner_id()).unwrap());
        let mut relay = relay(Duration::minutes(10))
            .with_portal_disconnect_grace(time::Duration::from_secs(90));
        relay.portal_store = Some(portal_store);

        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-orphan-fault".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["orphan-fault-host".into()],
            })
            .await
            .unwrap();
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                asset_id: "orphan-fault-host".into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::ManagedOnDemand;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "portal-orphan-fault".into(),
            name: "孤儿释放故障主机".into(),
            run_mode: remoteops_domain::AgentRunMode::WindowsService,
            ..Default::default()
        });
        agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let (agent_tx, _agent_rx) = test_channel();
        let reg = relay
            .register_agent(agent_hello.clone(), agent_tx)
            .await
            .unwrap();
        assert!(
            relay
                .commit_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
                .await
        );
        assert!(
            relay
                .finalize_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
                .await
                .is_some()
        );

        let issued = relay
            .portal_issue(&principal.token, "orphan-fault-host", issue_request())
            .await
            .unwrap();
        let session = issued.invitation.target.session_id;
        let (ctl, ctl_gen, _rx) = register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(ctl, ctl_gen, first_pair(&issued.code))
                .await
                .error
                .is_none()
        );
        let conn_id: Uuid = relay
            .portal_status(&principal.token, "orphan-fault-host")
            .await
            .unwrap()["connection"]["connection_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();

        // 注入门户库 UPDATE 写故障：控制端发起孤儿释放时虽返回 released=false，
        // Relay 必须立即摘槽并加入 0 秒强制回收队列，防止控制端持续心跳把连接永久判活。
        let raw_conn = rusqlite::Connection::open(&portal_db).unwrap();
        raw_conn
            .execute_batch(
                "CREATE TRIGGER fail_orphan_release BEFORE UPDATE ON portal_connections \
                 BEGIN SELECT RAISE(ABORT, 'orphan_sqlite_write_fail'); END;",
            )
            .unwrap();
        let rel = relay
            .release_controller_session(
                ctl,
                ctl_gen,
                ReleaseSessionRequest {
                    request_id: RequestId::new(),
                    session_id: session,
                },
            )
            .await;
        assert!(!rel.released);
        {
            let state = relay.state.lock().await;
            assert!(
                !state.session_bindings.contains_key(&session),
                "门户写失败时仍必须立即摘除 PortalAi 槽位，避免心跳持续判活"
            );
            assert!(
                state.portal_force_close.contains(&conn_id),
                "必须登记 0 秒强制关闭补偿集合"
            );
        }

        // 控制端保持在线并继续发送心跳，同时恢复门户库；不推进 90 秒宽限也应被下轮对账立即关闭。
        relay.touch_controller(ctl, ctl_gen).await;
        raw_conn
            .execute_batch("DROP TRIGGER fail_orphan_release;")
            .unwrap();
        relay.cleanup_expired().await;
        assert!(
            relay
                .portal_status(&principal.token, "orphan-fault-host")
                .await
                .unwrap()["connection"]
                .is_null(),
            "门户库恢复后即便控制端一直在线发心跳也必须立即强制收敛关闭"
        );
        assert!(
            !relay.state.lock().await.portal_force_close.contains(&conn_id)
        );
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn terminal_portal_recovery_failure_preserves_human_takeover_and_native_ai_and_cleans_portal_resources() {
        let files = TestStateFile::new("portal-hybrid-recovery-cleanup");
        std::fs::create_dir_all(&files.root).unwrap();
        let portal_store = Arc::new(
            PortalStore::open(files.root.join("portal.sqlite"), test_owner_id()).unwrap(),
        );
        let mut relay = relay(Duration::minutes(10));
        relay.portal_store = Some(portal_store);
        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-hybrid-recovery-cleanup".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["hybrid-rec-1".into()],
            })
            .await
            .unwrap();
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                asset_id: "hybrid-rec-1".into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::HybridManaged;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "remoteops-hybrid".into(),
            name: "三通道终态恢复清理主机".into(),
            run_mode: remoteops_domain::AgentRunMode::Interactive,
            ..Default::default()
        });
        agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let (agent_tx, _agent_rx) = test_channel();
        let reg = relay
            .register_agent(agent_hello.clone(), agent_tx)
            .await
            .unwrap();
        assert!(
            relay
                .commit_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
                .await
        );
        assert!(
            relay
                .finalize_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
                .await
                .is_some()
        );
        let session = relay.state.lock().await.agents[&agent_hello.agent_instance_id].session_id;
        let native_code = reg.welcome.pairing_code.clone().unwrap();

        // 三通道共存：NativeAi + PortalAi + Human（开启人工接管）。
        let (native_ai, native_gen, _native_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(
                    native_ai,
                    native_gen,
                    PairRequest {
                        expected_agent_id: None,
                        expected_session_id: None,
                        connection_resume_token: None,
                        request_id: RequestId::new(),
                        pairing_code: Some(native_code.clone()),
                        permission_mode: PermissionMode::ControllerApproved,
                    },
                )
                .await
                .error
                .is_none()
        );
        let issued = relay
            .portal_issue(&principal.token, "hybrid-rec-1", issue_request())
            .await
            .unwrap();
        let (portal_ai, portal_gen, _portal_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        let paired_portal = relay
            .pair_controller(portal_ai, portal_gen, first_pair(&issued.code))
            .await;
        assert!(paired_portal.error.is_none());
        let portal_resume = paired_portal.connection_resume_token.unwrap();
        let (human, human_gen, _human_rx) =
            register_controller(&relay, ControllerKind::Human).await;
        assert!(
            relay
                .pair_controller(
                    human,
                    human_gen,
                    PairRequest {
                        expected_agent_id: None,
                        expected_session_id: None,
                        connection_resume_token: None,
                        request_id: RequestId::new(),
                        pairing_code: Some(native_code),
                        permission_mode: PermissionMode::ReadOnly,
                    },
                )
                .await
                .error
                .is_none()
        );

        let portal_binding_token = {
            let mut state = relay.state.lock().await;
            state
                .session_bindings
                .get_mut(&session)
                .unwrap()
                .human_takeover = true;
            state.session_bindings[&session]
                .portal_ai
                .as_ref()
                .unwrap()
                .binding_token
                .clone()
        };
        let portal_req_id = RequestId::new();
        let native_req_id = RequestId::new();
        {
            let mut state = relay.state.lock().await;
            let native_token = state.session_bindings[&session]
                .ai
                .as_ref()
                .unwrap()
                .binding_token
                .clone();
            state.in_flight.insert(
                portal_req_id,
                InFlightRequest {
                    context_query: None,
                    binding_token: portal_binding_token,
                    agent_id: agent_hello.agent_instance_id,
                    session_id: session,
                    controller_id: portal_ai,
                    owner_id: test_owner_id(),
                    controller_generation: portal_gen,
                    controller_kind: ControllerKind::Ai,
                    source: EventSource::Ai,
                    approval: ApprovalState::NotRequired,
                    previous_takeover: None,
                    control_state: None,
                },
            );
            state.in_flight.insert(
                native_req_id,
                InFlightRequest {
                    context_query: None,
                    binding_token: native_token,
                    agent_id: agent_hello.agent_instance_id,
                    session_id: session,
                    controller_id: native_ai,
                    owner_id: test_owner_id(),
                    controller_generation: native_gen,
                    controller_kind: ControllerKind::Ai,
                    source: EventSource::Ai,
                    approval: ApprovalState::NotRequired,
                    previous_takeover: None,
                    control_state: None,
                },
            );
        }

        // 1. Human 或 NativeAi 用无效受管凭据触发恢复失败，绝不得破坏任何槽位与 human_takeover。
        let human_bad = relay
            .pair_controller(human, human_gen, resume_pair(session, "ropr1.invalid.human"))
            .await;
        assert!(human_bad.error.is_some());
        let native_bad = relay
            .pair_controller(
                native_ai,
                native_gen,
                resume_pair(session, "ropr1.invalid.native"),
            )
            .await;
        assert!(native_bad.error.is_some());
        {
            let state = relay.state.lock().await;
            let bindings = &state.session_bindings[&session];
            assert!(bindings.human.is_some() && bindings.human_takeover);
            assert!(bindings.ai.is_some());
            assert!(bindings.portal_ai.is_some());
            assert!(state.in_flight.contains_key(&portal_req_id));
            assert!(state.in_flight.contains_key(&native_req_id));
        }

        // 2. 门户连接在库中终态关闭后，原 portal_ai 自动恢复失败：
        // 必须精确摘除 PortalAi 槽位并清理其绑定级在途请求，同时完整保留 NativeAi 与 Human(takeover=true)。
        let conn_id: Uuid = relay
            .portal_status(&principal.token, "hybrid-rec-1")
            .await
            .unwrap()["connection"]["connection_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        relay
            .portal_store
            .as_ref()
            .unwrap()
            .close_connection_by_id(conn_id)
            .unwrap();
        let portal_terminal = relay
            .pair_controller(portal_ai, portal_gen, resume_pair(session, &portal_resume))
            .await;
        assert!(portal_terminal.error.is_some());
        {
            let state = relay.state.lock().await;
            let bindings = &state.session_bindings[&session];
            assert!(bindings.portal_ai.is_none(), "PortalAi 槽位必须已精确摘除");
            assert!(bindings.ai.is_some(), "NativeAi 槽位不得受影响");
            assert!(
                bindings.human.is_some() && bindings.human_takeover,
                "Human 槽位与人工接管标志必须完整保留"
            );
            assert!(
                !state.in_flight.contains_key(&portal_req_id),
                "旧 PortalAi 绑定的在途请求必须被清理"
            );
            assert!(
                state.in_flight.contains_key(&native_req_id),
                "NativeAi 的在途请求不得被误删"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn agent_disconnect_immediately_pauses_grace_even_without_offline_reconcile_scans() {
        let mut fixture = ManagedFixture::new().await;
        fixture.relay = fixture
            .relay
            .with_portal_disconnect_grace(time::Duration::from_secs(90));
        let issued = fixture.issue().await;
        let session = issued.invitation.target.session_id;
        let (controller, gen1, _rx1) = register_controller(&fixture.relay, ControllerKind::Ai).await;
        let paired = fixture
            .relay
            .pair_controller(controller, gen1, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let resume_token = paired.connection_resume_token.unwrap();

        // 控制端先断线，推进 85s（在线已累计 85s < 90s）。
        fixture
            .relay
            .remove_controller_before(controller, gen1, None)
            .await;
        time::advance(time::Duration::from_secs(85)).await;

        // Agent 在有效租约内离线 10s；离线期间不执行任何 cleanup_expired()（模拟退避期未扫到）。
        fixture
            .relay
            .mark_agent_disconnected(
                fixture.hello.agent_instance_id,
                fixture.registration.connection_generation,
            )
            .await;
        time::advance(time::Duration::from_secs(10)).await;

        // Agent 恢复上线（总墙钟已过 95s > 90s，但在线累计仅 85s < 90s）：
        // 由于断线瞬间已零查库暂停，同一 MCP 控制端重新连回 Relay 并恢复必须成功！
        fixture.reconnect_agent(false).await;
        let (tx2, _rx2) = test_channel();
        let gen2 = fixture
            .relay
            .register_controller(
                controller,
                test_owner_id(),
                ControllerKind::Ai,
                None,
                None,
                tx2,
            )
            .await
            .unwrap();
        let resumed = fixture
            .relay
            .pair_controller(controller, gen2, resume_pair(session, &resume_token))
            .await;
        assert!(
            resumed.error.is_none(),
            "断线瞬间已暂停计时，离线期间无扫描也不得将 10s 离线时长误计入 90s 宽限：{:?}",
            resumed.error
        );
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn managed_recovery_under_pairing_rate_limit_returns_retryable_and_recovers_after_window()
    {
        let fixture = ManagedFixture::new().await;
        let issued = fixture.issue().await;
        let session = issued.invitation.target.session_id;
        let (controller, gen1, _rx1) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let paired = fixture
            .relay
            .pair_controller(controller, gen1, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let resume_token = paired.connection_resume_token.unwrap();

        // 连续提交错误控制码打满该控制端的共享限流窗口（60 次/分钟）。
        let bad_code = AccessCode::parse("999-888-777").unwrap();
        for _ in 0..65 {
            let err = fixture
                .relay
                .pair_controller(
                    controller,
                    gen1,
                    PairRequest {
                        expected_agent_id: None,
                        expected_session_id: None,
                        connection_resume_token: None,
                        request_id: RequestId::new(),
                        pairing_code: Some(bad_code.clone()),
                        permission_mode: PermissionMode::ControllerApproved,
                    },
                )
                .await;
            assert!(err.error.is_some());
        }

        // 限流期间普通新配对仍被 Rejected 门禁拒绝。
        let normal_limited = fixture
            .relay
            .pair_controller(
                controller,
                gen1,
                PairRequest {
                    expected_agent_id: None,
                    expected_session_id: None,
                    connection_resume_token: None,
                    request_id: RequestId::new(),
                    pairing_code: Some(bad_code),
                    permission_mode: PermissionMode::ControllerApproved,
                },
            )
            .await;
        assert_eq!(normal_limited.error_code, Some(PairingErrorCode::Rejected));

        // 受管自动恢复命中共享限流时返回可重试错误码（AgentOffline），保留限流拒绝且不摘槽、不迫使客户端删凭据。
        let limited_resume = fixture
            .relay
            .pair_controller(controller, gen1, resume_pair(session, &resume_token))
            .await;
        assert_eq!(
            limited_resume.error_code,
            Some(PairingErrorCode::AgentOffline),
            "受管自动恢复遇共享限流必须返回可重试码，防止客户端误删凭据而 Relay 活槽长期占坑"
        );
        assert!(
            fixture
                .relay
                .state
                .lock()
                .await
                .session_bindings
                .get(&session)
                .and_then(|bindings| bindings.portal_ai.as_ref())
                .is_some()
        );

        // 限流窗口（1 分钟）结束后，同槽受管恢复顺利成功。
        time::advance(time::Duration::from_secs(61)).await;
        let recovered = fixture
            .relay
            .pair_controller(controller, gen1, resume_pair(session, &resume_token))
            .await;
        assert!(
            recovered.error.is_none(),
            "限流窗口过后同槽受管自动恢复必须成功：{:?}",
            recovered.error
        );
    }

    #[tokio::test(start_paused = true)]
    async fn same_boot_preemptive_agent_reconnect_pauses_grace_before_stale_disconnect() {
        let mut fixture = ManagedFixture::new().await;
        fixture.relay = fixture
            .relay
            .with_portal_disconnect_grace(time::Duration::from_secs(90));
        let issued = fixture.issue().await;
        let session = issued.invitation.target.session_id;
        let (controller, gen1, _rx1) =
            register_controller(&fixture.relay, ControllerKind::Ai).await;
        let paired = fixture
            .relay
            .pair_controller(controller, gen1, first_pair(&issued.code))
            .await;
        assert!(paired.error.is_none());
        let resume_token = paired.connection_resume_token.unwrap();

        // 控制端失联并推进 85s（在线已累计 85s < 90s）。
        fixture
            .relay
            .remove_controller_before(controller, gen1, None)
            .await;
        time::advance(time::Duration::from_secs(85)).await;

        // 同 boot 的 Agent 在旧传输尚未报断前抢先发起新连接注册（ready=false，新代次 gen2）。
        let old_agent_gen = fixture.registration.connection_generation;
        let mut reconnect_hello = fixture.hello.clone();
        reconnect_hello.resume_token = Some(fixture.registration.welcome.resume_token.clone());
        let (new_agent_tx, _new_agent_rx) = test_channel();
        let new_reg = fixture
            .relay
            .register_agent(reconnect_hello, new_agent_tx)
            .await
            .unwrap();
        assert_ne!(new_reg.connection_generation, old_agent_gen);

        // 2 秒后旧传输才上报断线（因代次不符被跳过），再过 8 秒（总握手 10 秒，墙钟 95s > 90s）才完成恢复。
        time::advance(time::Duration::from_secs(2)).await;
        fixture
            .relay
            .mark_agent_disconnected(fixture.hello.agent_instance_id, old_agent_gen)
            .await;
        time::advance(time::Duration::from_secs(8)).await;
        assert!(
            fixture
                .relay
                .commit_agent_resume(fixture.hello.agent_instance_id, new_reg.connection_generation)
                .await
        );
        assert!(
            fixture
                .relay
                .finalize_agent_resume(
                    fixture.hello.agent_instance_id,
                    new_reg.connection_generation,
                )
                .await
                .is_some()
        );

        // 同一 MCP 重连并恢复：抢先注册已即时暂停计时，总在线仍为 85s < 90s，必须恢复成功！
        let (tx2, _rx2) = test_channel();
        let gen2 = fixture
            .relay
            .register_controller(
                controller,
                test_owner_id(),
                ControllerKind::Ai,
                None,
                None,
                tx2,
            )
            .await
            .unwrap();
        let resumed = fixture
            .relay
            .pair_controller(controller, gen2, resume_pair(session, &resume_token))
            .await;
        assert!(
            resumed.error.is_none(),
            "同 boot 抢先重连必须在 register_agent 即时暂停宽限，避免握手期误计超期：{:?}",
            resumed.error
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn hybrid_multi_channel_close_connection_isolates_portal_ai_from_human_desktop_and_native_ai()
    {
        use remoteops_protocol::desktop::{Action, DesktopEvent};

        let files = TestStateFile::new("portal-hybrid-close-isolation");
        std::fs::create_dir_all(&files.root).unwrap();
        let turn_config = files.root.join("turn.json");
        std::fs::write(
            &turn_config,
            serde_json::to_vec(&serde_json::json!({
                "address": "192.0.2.1",
                "port": 7443,
                "secret": "ab".repeat(32)
            }))
            .unwrap(),
        )
        .unwrap();
        let turn_issuer = crate::turn::Issuer::load(&turn_config).unwrap();
        let portal_store = Arc::new(
            PortalStore::open(files.root.join("portal.sqlite"), test_owner_id()).unwrap(),
        );
        let mut relay = relay(Duration::minutes(10)).with_turn(Some(turn_issuer));
        relay.portal_store = Some(portal_store);

        let principal = relay
            .portal_create_principal(CreatePrincipalRequest {
                name: "opscenter-hybrid-close".into(),
                owner_id: test_owner_id(),
                allowed_assets: vec!["hybrid-close-1".into()],
            })
            .await
            .unwrap();
        let asset = relay
            .portal_create_asset(CreateAssetRequest {
                asset_id: "hybrid-close-1".into(),
                principal_id: principal.principal.principal_id,
            })
            .await
            .unwrap();
        let mut agent_hello = hello(AgentInstanceId::new(), None);
        agent_hello.pairing_mode = PairingMode::HybridManaged;
        agent_hello.target_context = Some(remoteops_domain::TargetContext {
            product_id: "remoteops-hybrid".into(),
            name: "多通道关闭隔离主机".into(),
            run_mode: remoteops_domain::AgentRunMode::Interactive,
            ..Default::default()
        });
        agent_hello.managed_enrollment = Some(ManagedAgentEnrollment {
            target_id: asset.asset.target_id,
            token: asset.enrollment_token,
        });
        let (agent_tx, mut agent_rx) = test_channel();
        let reg = relay
            .register_agent(agent_hello.clone(), agent_tx)
            .await
            .unwrap();
        assert!(
            relay
                .commit_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
                .await
        );
        assert!(
            relay
                .finalize_agent_resume(agent_hello.agent_instance_id, reg.connection_generation)
                .await
                .is_some()
        );
        let session = relay.state.lock().await.agents[&agent_hello.agent_instance_id].session_id;
        let native_code = reg.welcome.pairing_code.clone().unwrap();

        // 通道 1（NativeAi）、通道 2（PortalAi）、通道 3（Human）三槽共存。
        let (native_ai, native_gen, _native_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(
                    native_ai,
                    native_gen,
                    PairRequest {
                        expected_agent_id: None,
                        expected_session_id: None,
                        connection_resume_token: None,
                        request_id: RequestId::new(),
                        pairing_code: Some(native_code.clone()),
                        permission_mode: PermissionMode::ControllerApproved,
                    },
                )
                .await
                .error
                .is_none()
        );
        let issued = relay
            .portal_issue(&principal.token, "hybrid-close-1", issue_request())
            .await
            .unwrap();
        let (portal_ai, portal_gen, mut portal_rx) =
            register_controller(&relay, ControllerKind::Ai).await;
        assert!(
            relay
                .pair_controller(portal_ai, portal_gen, first_pair(&issued.code))
                .await
                .error
                .is_none()
        );
        let (human, human_gen, _human_rx) =
            register_controller(&relay, ControllerKind::Human).await;
        assert!(
            relay
                .pair_controller(
                    human,
                    human_gen,
                    PairRequest {
                        expected_agent_id: None,
                        expected_session_id: None,
                        connection_resume_token: None,
                        request_id: RequestId::new(),
                        pairing_code: Some(native_code),
                        permission_mode: PermissionMode::ReadOnly,
                    },
                )
                .await
                .error
                .is_none()
        );
        // 清空配对期间发给 Agent 的同步消息，真实打开 Human 桌面流并记录 PortalAi 专属绑定令牌。
        {
            relay
                .state
                .lock()
                .await
                .agents
                .get_mut(&agent_hello.agent_instance_id)
                .unwrap()
                .hello
                .environment
                .tools
                .push(remoteops_domain::ToolProfile {
                    name: "remoteops-desktop-v1".into(),
                    available: true,
                    version: None,
                });
        }
        let human_sender = controller_sender(&relay, human).await;
        let portal_sender = controller_sender(&relay, portal_ai).await;
        let native_sender = controller_sender(&relay, native_ai).await;
        let desktop_stream_id = RequestId::new();
        relay
            .desktop_controller(
                human,
                human_gen,
                DesktopEvent {
                    close_reason: None,
                    session,
                    stream: desktop_stream_id,
                    action: Action::Open,
                },
                &human_sender,
            )
            .await;
        assert!(
            relay.state.lock().await.desktops.contains_key(&session),
            "测试前置条件：Human 桌面流应真实打开"
        );
        while agent_rx.try_recv().is_ok() {}
        while portal_rx.try_recv().is_ok() {}
        let portal_binding_token = relay.state.lock().await.session_bindings[&session]
            .portal_ai
            .as_ref()
            .unwrap()
            .binding_token
            .clone();

        // PortalAi 调用 close_connection 第一步（RemoteOperation::CloseConnection）：
        // 多通道共存时绝不得关闭 Human 桌面或向 Agent 转发整会话 CloseConnection。
        let close_req_id = RequestId::new();
        relay
            .forward_controller_request(
                portal_ai,
                portal_gen,
                RemoteRequest {
                    request_id: close_req_id,
                    session_id: session,
                    source: EventSource::Ai,
                    operation: RemoteOperation::CloseConnection,
                    approval_id: None,
                    control_proof: None,
                    payload_base64: None,
                },
                &portal_sender,
            )
            .await;
        let close_reply = portal_rx
            .try_recv()
            .expect("多通道下 Relay 应直接回传 CloseConnection 确认");
        assert!(matches!(
            close_reply,
            WireMessage::RemoteResponse(ref resp)
                if resp.request_id == close_req_id && resp.exit_code == Some(0) && resp.error_code.is_none()
        ));
        assert!(
            agent_rx.try_recv().is_err(),
            "多通道下绝不得向 Agent 转发整会话 CloseConnection 误伤其他通道终端/串口/工具"
        );
        assert!(
            relay.state.lock().await.desktops.contains_key(&session),
            "PortalAi 关闭连接绝不得关掉 Human 的活跃桌面流"
        );

        // PortalAi 紧接着发送 ReleaseSessionRequest：仅向 Agent 投递 PortalAi 绑定令牌撤销，
        // 完整保留 Human 桌面与 NativeAi 正常下发请求的能力。
        let rel = relay
            .release_controller_session(
                portal_ai,
                portal_gen,
                ReleaseSessionRequest {
                    request_id: RequestId::new(),
                    session_id: session,
                },
            )
            .await;
        assert!(rel.released && rel.error.is_none());
        let mut saw_portal_revoke = false;
        while let Ok(msg) = agent_rx.try_recv() {
            if let WireMessage::ControllerBindingRevoked {
                session_id,
                binding_token,
            } = msg
            {
                assert_eq!(session_id, session);
                assert_eq!(binding_token, portal_binding_token);
                saw_portal_revoke = true;
            }
        }
        assert!(
            saw_portal_revoke,
            "释放 PortalAi 后应向 Agent 投递按绑定令牌撤销"
        );
        assert!(
            relay.state.lock().await.desktops.contains_key(&session),
            "释放 PortalAi 后 Human 桌面仍必须存活"
        );
        // 验证通道 1（NativeAi）仍可正常向 Agent 下发只读诊断请求。
        let native_req_id = RequestId::new();
        relay
            .forward_controller_request(
                native_ai,
                native_gen,
                RemoteRequest {
                    request_id: native_req_id,
                    session_id: session,
                    source: EventSource::Ai,
                    operation: RemoteOperation::GetTargetContext,
                    approval_id: None,
                    control_proof: None,
                    payload_base64: None,
                },
                &native_sender,
            )
            .await;
        let mut forwarded_native = false;
        while let Ok(msg) = agent_rx.try_recv() {
            if matches!(
                msg,
                WireMessage::AuthorizedRemoteRequest(req) if req.request.request_id == native_req_id
            ) {
                forwarded_native = true;
            }
        }
        assert!(
            forwarded_native && relay.state.lock().await.in_flight.contains_key(&native_req_id),
            "PortalAi 关闭后 NativeAi 通道仍必须可正常下发请求"
        );
    }
}
