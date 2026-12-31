use super::*;
use remoteops_domain::{AgentBootId, ControllerInstanceId, SessionId};
use std::sync::{Arc, Barrier};

struct Fixture {
    store: PortalStore,
    principal: CreatedPrincipal,
    asset: CreatedAsset,
    target: TargetSnapshot,
    consumer: ConsumerIdentity,
}
fn fixture() -> Fixture {
    let owner = ControllerOwnerId::new();
    let store = PortalStore::in_memory(owner).unwrap();
    let principal = store
        .create_principal(CreatePrincipalRequest {
            name: "ops".into(),
            owner_id: owner,
            allowed_assets: vec!["asset-a".into()],
        })
        .unwrap();
    let asset = store
        .create_asset(CreateAssetRequest {
            asset_id: "asset-a".into(),
            principal_id: principal.principal.principal_id,
        })
        .unwrap();
    let target = TargetSnapshot {
        agent_id: AgentInstanceId::new(),
        boot_id: AgentBootId::new(),
        session_id: SessionId::new(),
        agent_generation: 1,
    };
    store
        .validate_agent_enrollment(
            &asset.asset.target_id,
            &asset.enrollment_token,
            target.agent_id,
        )
        .unwrap();
    let consumer = ConsumerIdentity {
        owner_id: owner,
        controller_id: ControllerInstanceId::new(),
        installation_id: Some(Uuid::new_v4()),
    };
    Fixture {
        store,
        principal,
        asset,
        target,
        consumer,
    }
}
fn request() -> IssueInvitationRequest {
    IssueInvitationRequest {
        idempotency_key: Uuid::new_v4(),
        replace_active: false,
        expected_revision: None,
    }
}
fn issue(f: &Fixture, now: DateTime<Utc>) -> IssuedInvitation {
    f.store
        .issue(
            f.principal.principal.principal_id,
            "asset-a",
            f.target,
            request(),
            &[],
            now,
        )
        .unwrap()
}

#[test]
#[allow(unknown_lints, clippy::manual_assert_eq)] // 比较失败时不得打印登记凭据。
fn delegated_enrollment_retries_only_its_own_unclaimed_asset() {
    let f = fixture();
    let principal = f.principal.principal.principal_id;
    let name = format!("opscenter-managed-{}", "a".repeat(64));
    assert!(matches!(
        f.store
            .prepare_managed_enrollment(&f.principal.token, Uuid::new_v4(), &name),
        Err(PortalError::Forbidden)
    ));
    assert!(matches!(
        f.store
            .prepare_managed_enrollment(&f.principal.token, principal, "asset-a"),
        Err(PortalError::InvalidInput)
    ));
    let first = f
        .store
        .prepare_managed_enrollment(&f.principal.token, principal, &name)
        .unwrap();
    let retry = f
        .store
        .prepare_managed_enrollment(&f.principal.token, principal, &name)
        .unwrap();
    assert_eq!(first.asset.target_id, retry.asset.target_id);
    assert_eq!(first.asset.revision, retry.asset.revision);
    assert!(first.enrollment_token == retry.enrollment_token);
    let owner = f.store.authenticate_principal(&f.principal.token).unwrap();
    assert_eq!(owner.revision, 2);
    assert_eq!(owner.allowed_assets.len(), 2);
    let agent = AgentInstanceId::new();
    f.store
        .validate_agent_enrollment(&first.asset.target_id, &first.enrollment_token, agent)
        .unwrap();
    assert!(matches!(
        f.store
            .prepare_managed_enrollment(&f.principal.token, principal, &name),
        Err(PortalError::Conflict)
    ));
    assert_eq!(
        f.store
            .asset_for_principal(principal, &name)
            .unwrap()
            .agent_id,
        Some(agent)
    );
}

#[test]
fn enrollment_binds_exact_agent_and_principal_acl_is_enforced() {
    let f = fixture();
    assert!(f.store.authenticate_principal(&f.principal.token).is_ok());
    assert!(matches!(
        f.store.authenticate_principal("forged"),
        Err(PortalError::Unauthorized)
    ));
    assert!(matches!(
        f.store
            .asset_for_principal(f.principal.principal.principal_id, "other"),
        Err(PortalError::Forbidden)
    ));
    assert!(matches!(
        f.store.validate_agent_enrollment(
            &f.asset.asset.target_id,
            &f.asset.enrollment_token,
            AgentInstanceId::new()
        ),
        Err(PortalError::Conflict)
    ));
    assert!(
        f.store
            .validate_agent_enrollment(
                &f.asset.asset.target_id,
                &f.asset.enrollment_token,
                f.target.agent_id
            )
            .is_ok()
    );
}

#[test]
fn issue_is_idempotent_and_reissue_revokes_old_code() {
    let f = fixture();
    let now = Utc::now();
    let req = request();
    let first = f
        .store
        .issue(
            f.principal.principal.principal_id,
            "asset-a",
            f.target,
            req,
            &[],
            now,
        )
        .unwrap();
    let again = f
        .store
        .issue(
            f.principal.principal.principal_id,
            "asset-a",
            f.target,
            req,
            &[],
            now,
        )
        .unwrap();
    assert!(first.code == again.code, "同一请求应恢复相同短码");
    assert_eq!(
        first.invitation.invitation_id,
        again.invitation.invitation_id
    );
    let next = issue(&f, now);
    assert!(first.code != next.code, "重签必须更换短码");
    assert!(matches!(
        f.store.redeem(
            &first.code,
            f.consumer,
            first.invitation.target,
            Uuid::new_v4(),
            now
        ),
        Err(PortalError::Revoked)
    ));
    assert_eq!(
        f.store
            .status(f.principal.principal.principal_id, "asset-a", now)
            .unwrap()
            .invitation
            .unwrap()
            .invitation_id,
        next.invitation.invitation_id
    );
}

#[test]
fn expiry_applies_only_to_first_redemption_and_response_loss_is_recoverable() {
    let f = fixture();
    let now = Utc::now();
    let invitation = issue(&f, now);
    let request_id = Uuid::new_v4();
    let redeemed = f
        .store
        .redeem(
            &invitation.code,
            f.consumer,
            invitation.invitation.target,
            request_id,
            now,
        )
        .unwrap();
    let later = now + chrono::Duration::hours(1);
    let recovered = f
        .store
        .redeem(
            &invitation.code,
            f.consumer,
            invitation.invitation.target,
            request_id,
            later,
        )
        .unwrap();
    assert!(
        redeemed.resume_token == recovered.resume_token,
        "同请求恢复令牌应一致"
    );
    assert!(matches!(
        f.store.redeem(
            &invitation.code,
            f.consumer,
            invitation.invitation.target,
            Uuid::new_v4(),
            later
        ),
        Err(PortalError::Conflict)
    ));
    let mut transport = redeemed.target;
    transport.agent_generation += 1;
    assert!(
        f.store
            .resume(&redeemed.resume_token, f.consumer, transport, later)
            .is_ok()
    );
    let mut other = f.consumer;
    other.controller_id = ControllerInstanceId::new();
    assert!(matches!(
        f.store
            .resume(&redeemed.resume_token, other, transport, later),
        Err(PortalError::Unauthorized)
    ));
    let g = fixture();
    let inv = issue(&g, now);
    assert!(matches!(
        g.store.redeem(
            &inv.code,
            g.consumer,
            inv.invitation.target,
            Uuid::new_v4(),
            now + chrono::Duration::seconds(600)
        ),
        Err(PortalError::Expired)
    ));
}

#[test]
fn close_revoke_and_boot_change_deny_restore() {
    let f = fixture();
    let now = Utc::now();
    let invitation = issue(&f, now);
    let connection = f
        .store
        .redeem(
            &invitation.code,
            f.consumer,
            invitation.invitation.target,
            Uuid::new_v4(),
            now,
        )
        .unwrap();
    assert!(matches!(
        f.store.issue(
            f.principal.principal.principal_id,
            "asset-a",
            f.target,
            request(),
            &[],
            now
        ),
        Err(PortalError::Conflict)
    ));
    f.store
        .close_connection(
            f.principal.principal.principal_id,
            connection.connection_id,
            None,
            now,
        )
        .unwrap();
    assert!(matches!(
        f.store
            .resume(&connection.resume_token, f.consumer, connection.target, now),
        Err(PortalError::Revoked)
    ));
    let invitation = issue(&f, now);
    let connection = f
        .store
        .redeem(
            &invitation.code,
            f.consumer,
            invitation.invitation.target,
            Uuid::new_v4(),
            now,
        )
        .unwrap();
    let next = TargetSnapshot {
        boot_id: AgentBootId::new(),
        session_id: SessionId::new(),
        agent_generation: 3,
        ..f.target
    };
    assert!(matches!(
        f.store
            .resume(&connection.resume_token, f.consumer, next, now),
        Err(PortalError::TargetMismatch)
    ));
    let new = f
        .store
        .issue(
            f.principal.principal.principal_id,
            "asset-a",
            next,
            request(),
            &[],
            now,
        )
        .unwrap();
    assert!(new.replaced_connection.is_some());
    assert!(matches!(
        f.store
            .resume(&connection.resume_token, f.consumer, connection.target, now),
        Err(PortalError::Revoked)
    ));
    f.store
        .revoke_principal(f.principal.principal.principal_id)
        .unwrap();
    assert!(matches!(
        f.store
            .redeem(&new.code, f.consumer, next, Uuid::new_v4(), now),
        Err(PortalError::Unauthorized)
    ));
    assert!(
        f.store
            .asset_for_agent(f.target.agent_id)
            .unwrap()
            .is_some()
    );
}

#[test]
fn independent_handles_have_one_redemption_winner_and_restart_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("portal.sqlite");
    let owner = ControllerOwnerId::new();
    let store = PortalStore::open(&path, owner).unwrap();
    let principal = store
        .create_principal(CreatePrincipalRequest {
            name: "ops".into(),
            owner_id: owner,
            allowed_assets: vec!["a".into()],
        })
        .unwrap();
    let asset = store
        .create_asset(CreateAssetRequest {
            asset_id: "a".into(),
            principal_id: principal.principal.principal_id,
        })
        .unwrap();
    let target = TargetSnapshot {
        agent_id: AgentInstanceId::new(),
        boot_id: AgentBootId::new(),
        session_id: SessionId::new(),
        agent_generation: 1,
    };
    store
        .validate_agent_enrollment(
            &asset.asset.target_id,
            &asset.enrollment_token,
            target.agent_id,
        )
        .unwrap();
    let now = Utc::now();
    let invitation = store
        .issue(
            principal.principal.principal_id,
            "a",
            target,
            request(),
            &[],
            now,
        )
        .unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let handles = (0..2)
        .map(|_| {
            let store = PortalStore::open(&path, owner).unwrap();
            let code = invitation.code.clone();
            let target = invitation.invitation.target;
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let consumer = ConsumerIdentity {
                    owner_id: owner,
                    controller_id: ControllerInstanceId::new(),
                    installation_id: None,
                };
                barrier.wait();
                (
                    consumer,
                    store.redeem(&code, consumer, target, Uuid::new_v4(), now),
                )
            })
        })
        .collect::<Vec<_>>();
    let results = handles
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results.iter().filter(|(_, r)| r.is_ok()).count(), 1);
    let (consumer, winner) = results.into_iter().find(|(_, r)| r.is_ok()).unwrap();
    let winner = winner.unwrap();
    drop(store);
    let reopened = PortalStore::open(&path, owner).unwrap();
    assert!(
        reopened
            .resume(&winner.resume_token, consumer, winner.target, now)
            .is_ok()
    );
    assert!(PortalStore::open(&path, ControllerOwnerId::new()).is_err());
}

#[test]
fn database_never_stores_plain_credentials_and_failed_issue_is_atomic() {
    let f = fixture();
    let now = Utc::now();
    let first = issue(&f, now);
    {
        let db = f.store.db().unwrap();
        db.execute_batch("CREATE TRIGGER reject_issue BEFORE INSERT ON portal_invitations BEGIN SELECT RAISE(ABORT, 'injected'); END;").unwrap();
        let values: String = db
            .query_row(
                "SELECT group_concat(data) FROM portal_principals",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!values.contains(&f.principal.token));
    }
    assert!(matches!(
        f.store.issue(
            f.principal.principal.principal_id,
            "asset-a",
            f.target,
            request(),
            &[],
            now
        ),
        Err(PortalError::Storage)
    ));
    assert!(
        f.store
            .redeem(
                &first.code,
                f.consumer,
                first.invitation.target,
                Uuid::new_v4(),
                now
            )
            .is_ok()
    );
}

#[test]
fn replacement_requires_asset_revision_and_always_uses_new_session() {
    let f = fixture();
    let now = Utc::now();
    let first = issue(&f, now);
    assert_ne!(first.invitation.target.session_id, f.target.session_id);
    let connection = f
        .store
        .redeem(
            &first.code,
            f.consumer,
            first.invitation.target,
            Uuid::new_v4(),
            now,
        )
        .unwrap();
    let revision = f
        .store
        .status(f.principal.principal.principal_id, "asset-a", now)
        .unwrap()
        .asset
        .revision;
    for expected_revision in [None, Some(revision + 1)] {
        let result = f.store.issue(
            f.principal.principal.principal_id,
            "asset-a",
            first.invitation.target,
            IssueInvitationRequest {
                idempotency_key: Uuid::new_v4(),
                replace_active: true,
                expected_revision,
            },
            &[],
            now,
        );
        assert!(result.is_err());
        assert!(
            f.store
                .resume(&connection.resume_token, f.consumer, connection.target, now)
                .is_ok()
        );
    }
    let request = IssueInvitationRequest {
        idempotency_key: Uuid::new_v4(),
        replace_active: true,
        expected_revision: Some(revision),
    };
    let next = f
        .store
        .issue(
            f.principal.principal.principal_id,
            "asset-a",
            first.invitation.target,
            request,
            &[],
            now,
        )
        .unwrap();
    assert_ne!(
        first.invitation.target.session_id,
        next.invitation.target.session_id
    );
    assert!(
        f.store
            .resume(&connection.resume_token, f.consumer, connection.target, now)
            .is_err()
    );
    let retry = f
        .store
        .issue(
            f.principal.principal.principal_id,
            "asset-a",
            next.invitation.target,
            request,
            &[],
            now,
        )
        .unwrap();
    assert_eq!(
        retry.invitation.target.session_id,
        next.invitation.target.session_id
    );
    assert!(retry.code == next.code, "相同幂等请求不得创建第二个短码");
}

#[test]
fn historical_codes_stay_reserved_after_expiry_and_revocation() {
    let f = fixture();
    let now = Utc::now();
    let invitation = issue(&f, now);
    assert!(f.store.code_reserved(&invitation.code, now).unwrap());
    f.store
        .revoke_invitation(
            f.principal.principal.principal_id,
            invitation.invitation.invitation_id,
            now,
        )
        .unwrap();
    assert!(
        f.store
            .code_reserved(&invitation.code, now + chrono::Duration::days(30))
            .unwrap()
    );
    assert!(!f.store.code_reserved("invalid", now).unwrap());
}

#[test]
fn concurrent_identical_redemptions_return_one_connection() {
    let f = fixture();
    let now = Utc::now();
    let invitation = issue(&f, now);
    let request_id = Uuid::new_v4();
    let store = Arc::new(f.store);
    let barrier = Arc::new(Barrier::new(2));
    let workers = (0..2)
        .map(|_| {
            let store = store.clone();
            let barrier = barrier.clone();
            let code = invitation.code.clone();
            let target = invitation.invitation.target;
            let consumer = f.consumer;
            std::thread::spawn(move || {
                barrier.wait();
                store
                    .redeem(&code, consumer, target, request_id, now)
                    .unwrap()
            })
        })
        .collect::<Vec<_>>();
    let results = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(results[0].connection_id, results[1].connection_id);
    assert!(
        results[0].resume_token == results[1].resume_token,
        "完全相同的请求恢复同一连接凭据"
    );
}

#[test]
fn portal_issues_and_accepts_mixed_nine_char_alphanumeric_codes() {
    let f = fixture();
    let now = Utc::now();
    for _ in 0..8 {
        let invitation = issue(&f, now);
        assert_eq!(invitation.code.len(), 9);
        assert!(
            invitation
                .code
                .bytes()
                .all(|b| b.is_ascii_digit() || (b.is_ascii_uppercase() && b != b'I' && b != b'O'))
        );
        assert!(invitation.code.bytes().any(|b| b.is_ascii_digit()));
        assert!(invitation.code.bytes().any(|b| b.is_ascii_uppercase()));
        assert!(f.store.code_reserved(&invitation.code, now).unwrap());
        let target = f.store.invitation_target(&invitation.code, now).unwrap();
        assert_eq!(target.session_id, invitation.invitation.target.session_id);
        let grouped_lower = format!(
            "{}-{}-{}",
            &invitation.code[..3],
            &invitation.code[3..6],
            &invitation.code[6..9]
        )
        .to_ascii_lowercase();
        assert!(f.store.code_reserved(&grouped_lower, now).unwrap());
    }
    assert!(!f.store.code_reserved("ABCDEFGHI", now).unwrap());
    assert!(matches!(
        f.store.invitation_target("ABCDEFGHI", now),
        Err(PortalError::Unauthorized)
    ));
}

#[test]
fn issue_replay_preserves_legacy_numeric_code_after_upgrade() {
    let f = fixture();
    let now = Utc::now();
    let req = request();
    let issued = f
        .store
        .issue(
            f.principal.principal.principal_id,
            "asset-a",
            f.target,
            req,
            &[],
            now,
        )
        .unwrap();
    // 模拟升级前已写入数据库的旧 9 位纯数字邀请行（nonce=0 且 code_hash 为旧算法摘要）。
    let legacy_code = f
        .store
        .legacy_numeric_code(issued.invitation.invitation_id, 0);
    let legacy_hash = f
        .store
        .mac(b"remoteops-portal-code-index-v1\0", legacy_code.as_bytes());
    f.store
        .db()
        .unwrap()
        .execute(
            "UPDATE portal_invitations SET nonce=0, code_hash=?1 WHERE id=?2",
            params![
                legacy_hash.as_slice(),
                issued.invitation.invitation_id.to_string()
            ],
        )
        .unwrap();
    let replayed = f
        .store
        .issue(
            f.principal.principal.principal_id,
            "asset-a",
            f.target,
            req,
            &[],
            now,
        )
        .unwrap();
    assert_eq!(replayed.code, legacy_code);
    assert!(f.store.code_reserved(&legacy_code, now).unwrap());
}

#[test]
#[allow(clippy::too_many_lines)]
fn schema_version_remains_v3_and_reconcile_and_revocation_helpers_are_atomic() {
    let f = fixture();
    let now = Utc::now();
    assert_eq!(SCHEMA_VERSION, 3);
    let user_version: i64 = f
        .store
        .db()
        .unwrap()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(user_version, 3);

    // 创建 3 个资产分别绑定：安装 A、安装 B、旧共享 Token（installation_id = None）。
    let install_a = Uuid::new_v4();
    let install_b = Uuid::new_v4();
    let multi_principal = f
        .store
        .create_principal(CreatePrincipalRequest {
            name: "ops-multi".into(),
            owner_id: f.consumer.owner_id,
            allowed_assets: vec!["asset-m1".into(), "asset-m2".into(), "asset-m3".into()],
        })
        .unwrap();
    let pid = multi_principal.principal.principal_id;
    let asset_a = f
        .store
        .create_asset(CreateAssetRequest {
            asset_id: "asset-m1".into(),
            principal_id: pid,
        })
        .unwrap();
    let asset_b = f
        .store
        .create_asset(CreateAssetRequest {
            asset_id: "asset-m2".into(),
            principal_id: pid,
        })
        .unwrap();
    let asset_c = f
        .store
        .create_asset(CreateAssetRequest {
            asset_id: "asset-m3".into(),
            principal_id: pid,
        })
        .unwrap();
    let target_a = TargetSnapshot {
        agent_id: AgentInstanceId::new(),
        boot_id: AgentBootId::new(),
        session_id: SessionId::new(),
        agent_generation: 1,
    };
    let target_b = TargetSnapshot {
        agent_id: AgentInstanceId::new(),
        boot_id: AgentBootId::new(),
        session_id: SessionId::new(),
        agent_generation: 1,
    };
    let target_c = TargetSnapshot {
        agent_id: AgentInstanceId::new(),
        boot_id: AgentBootId::new(),
        session_id: SessionId::new(),
        agent_generation: 1,
    };
    f.store
        .validate_agent_enrollment(
            &asset_a.asset.target_id,
            &asset_a.enrollment_token,
            target_a.agent_id,
        )
        .unwrap();
    f.store
        .validate_agent_enrollment(
            &asset_b.asset.target_id,
            &asset_b.enrollment_token,
            target_b.agent_id,
        )
        .unwrap();
    f.store
        .validate_agent_enrollment(
            &asset_c.asset.target_id,
            &asset_c.enrollment_token,
            target_c.agent_id,
        )
        .unwrap();

    let inv_a = f
        .store
        .issue(pid, "asset-m1", target_a, request(), &[], now)
        .unwrap();
    let inv_b = f
        .store
        .issue(pid, "asset-m2", target_b, request(), &[], now)
        .unwrap();
    let inv_c = f
        .store
        .issue(pid, "asset-m3", target_c, request(), &[], now)
        .unwrap();

    let consumer_a = ConsumerIdentity {
        owner_id: f.consumer.owner_id,
        controller_id: ControllerInstanceId::new(),
        installation_id: Some(install_a),
    };
    let consumer_b = ConsumerIdentity {
        owner_id: f.consumer.owner_id,
        controller_id: ControllerInstanceId::new(),
        installation_id: Some(install_b),
    };
    let consumer_legacy = ConsumerIdentity {
        owner_id: f.consumer.owner_id,
        controller_id: ControllerInstanceId::new(),
        installation_id: None,
    };

    let conn_a = f
        .store
        .redeem(
            &inv_a.code,
            consumer_a,
            inv_a.invitation.target,
            Uuid::new_v4(),
            now,
        )
        .unwrap();
    let conn_b = f
        .store
        .redeem(
            &inv_b.code,
            consumer_b,
            inv_b.invitation.target,
            Uuid::new_v4(),
            now,
        )
        .unwrap();
    let conn_c = f
        .store
        .redeem(
            &inv_c.code,
            consumer_legacy,
            inv_c.invitation.target,
            Uuid::new_v4(),
            now,
        )
        .unwrap();

    assert_eq!(f.store.active_connections().unwrap().len(), 3);
    assert_eq!(
        f.store
            .active_connection_for_target(&asset_a.asset.target_id)
            .unwrap()
            .unwrap()
            .connection_id,
        conn_a.connection_id
    );
    assert_eq!(
        f.store
            .connection_for_token(&conn_a.resume_token)
            .unwrap()
            .connection_id,
        conn_a.connection_id
    );

    // 按安装 A 撤销仅关闭 A，不误伤安装 B 与旧 Token。
    let closed_install_a = f.store.close_active_for_installation(install_a).unwrap();
    assert_eq!(closed_install_a.len(), 1);
    assert_eq!(closed_install_a[0].connection_id, conn_a.connection_id);
    assert_eq!(closed_install_a[0].state, "closed");
    assert_eq!(f.store.active_connections().unwrap().len(), 2);

    // 按旧 Token 撤销仅关闭 C，不误伤安装 B。
    let closed_legacy = f.store.close_active_legacy().unwrap();
    assert_eq!(closed_legacy.len(), 1);
    assert_eq!(closed_legacy[0].connection_id, conn_c.connection_id);
    assert_eq!(f.store.active_connections().unwrap().len(), 1);

    // 单连接关闭与批量关闭：已关闭/不存在的 ID 自动跳过。
    assert!(
        f.store
            .close_connection_by_id(conn_a.connection_id)
            .unwrap()
            .is_none()
    );
    assert!(
        f.store
            .close_connection_by_id(Uuid::new_v4())
            .unwrap()
            .is_none()
    );
    let batch = f
        .store
        .close_connections_batch(&[conn_a.connection_id, conn_b.connection_id, Uuid::new_v4()])
        .unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].connection_id, conn_b.connection_id);
    assert_eq!(batch[0].state, "closed");
    assert!(f.store.active_connections().unwrap().is_empty());
}

#[test]
fn close_connections_batch_rolls_back_all_rows_and_invitations_on_second_row_failure() {
    let f = fixture();
    let now = Utc::now();
    // 核对 v3 表集合未被改动，确保可无缝回滚至旧版 Relay。
    let tables: Vec<String> = {
        let db = f.store.db().unwrap();
        let mut stmt = db
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(
        tables,
        vec![
            "portal_admin_audit",
            "portal_admin_operations",
            "portal_admin_targets",
            "portal_assets",
            "portal_connections",
            "portal_invitations",
            "portal_meta",
            "portal_principals",
        ]
    );

    let principal = f
        .store
        .create_principal(CreatePrincipalRequest {
            name: "ops-atomic".into(),
            owner_id: f.consumer.owner_id,
            allowed_assets: vec!["atomic-1".into(), "atomic-2".into()],
        })
        .unwrap();
    let pid = principal.principal.principal_id;
    let mut conn_ids = Vec::new();
    for asset_name in ["atomic-1", "atomic-2"] {
        let asset = f
            .store
            .create_asset(CreateAssetRequest {
                asset_id: asset_name.into(),
                principal_id: pid,
            })
            .unwrap();
        let target = TargetSnapshot {
            agent_id: AgentInstanceId::new(),
            boot_id: AgentBootId::new(),
            session_id: SessionId::new(),
            agent_generation: 1,
        };
        f.store
            .validate_agent_enrollment(
                &asset.asset.target_id,
                &asset.enrollment_token,
                target.agent_id,
            )
            .unwrap();
        let inv = f
            .store
            .issue(pid, asset_name, target, request(), &[], now)
            .unwrap();
        let conn = f
            .store
            .redeem(
                &inv.code,
                ConsumerIdentity {
                    owner_id: f.consumer.owner_id,
                    controller_id: ControllerInstanceId::new(),
                    installation_id: None,
                },
                inv.invitation.target,
                Uuid::new_v4(),
                now,
            )
            .unwrap();
        conn_ids.push((asset_name, conn.connection_id));
    }

    // 仅在第二条活动连接的 UPDATE 注入故障，断言整笔批量事务完全回滚（第一条连接与邀请均保持原状）。
    let fail_id = conn_ids[1].1;
    f.store
        .db()
        .unwrap()
        .execute_batch(&format!(
            "CREATE TRIGGER fail_second_batch_close BEFORE UPDATE ON portal_connections \
             WHEN NEW.id = '{fail_id}' BEGIN SELECT RAISE(ABORT, 'injected_second_row'); END;"
        ))
        .unwrap();
    assert!(matches!(
        f.store
            .close_connections_batch(&[conn_ids[0].1, conn_ids[1].1]),
        Err(PortalError::Storage)
    ));
    let actives = f.store.active_connections().unwrap();
    assert_eq!(actives.len(), 2, "第二行失败后第一行关闭必须随事务一起回滚");
    for (asset_name, _) in &conn_ids {
        let st = f.store.status(pid, asset_name, now).unwrap();
        assert_eq!(st.connection.unwrap().state, "active");
        assert_eq!(st.invitation.unwrap().state, "redeemed");
    }
}
