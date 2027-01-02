use crate::{
    AccessCodeError, AccessCodeLifecycle, AccessCodeLifecycleError, ActionExecutionContext,
    ActionFingerprint, ActionId, ActionKind, ActionPolicyInput, ActionRecord, ActionStatus,
    ApprovalId, ApprovalRecord, ApprovalSource, ApprovalValidationContext, ApprovalValidationError,
    AttachmentRef, BudgetSpent, CHECKPOINT_SCHEMA_VERSION, Checkpoint, CircuitBreakerDecision,
    CircuitBreakerLimits, CloseOutcome, CommitStepRequest, CommitStepResult, ContextProvider,
    ContextRef, ControlConfirmation, CostEstimate, DEFAULT_MAX_CONSECUTIVE_SAME_ERRORS, DeviceId,
    EphemeralAccessCode, EventSeq, ExecutionGrant, ExecutionGrantBasis, HardStopReason,
    HumanResolutionConfirmation, IdError, IdempotencyKey, MAX_REMOTE_ACCESS_CODE_BYTES,
    ModelCallOutcome, ModelCapabilities, ModelDataScope, ModelProfileId, ModelProvider,
    ModelResponse, ModelUsage, Notifier, PairResult, PendingActionSnapshot, PermissionLevel,
    PolicyDecision, PolicyDenyReason, PolicyRuleSet, ReasoningEffort, ReleaseOutcome,
    RemoteAccessCode, RemoteActionRequest, RemoteActionResult, RemoteCapabilities,
    RemoteChannelKind, RemoteError, RemoteExecutor, RemoteInteractionState, RemoteSessionRecord,
    RemoteSessionStatus, Revision, RunId, SessionGeneration, SessionId, StoreError, TicketId,
    TicketRecord, TicketStatus, TicketStore, TopUpReason, VerifiedFact, WaitingReason,
    apply_round_top_up, evaluate_action_permission, evaluate_circuit_breakers,
    has_unreconciled_unknown_write, merge_effective_policy, record_error_observation,
    unreconciled_unknown_writes, validate_approval,
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use serde_json::json;
use std::collections::BTreeSet;

fn fixed_time() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, 10, 0, 0)
        .single()
        .expect("固定 UTC 测试时间合法")
}

fn make_action_record(kind: ActionKind, status: ActionStatus) -> ActionRecord {
    let now = fixed_time();
    ActionRecord {
        action_id: ActionId::new("act-1").expect("valid action id"),
        idempotency_key: IdempotencyKey::new("idem-1").expect("valid idempotency key"),
        kind,
        status,
        tool_name: "run_command".to_owned(),
        summary: "重启测试服务".to_owned(),
        fingerprint: ActionFingerprint::compute(
            kind,
            "run_command",
            r#"{"cmd":"systemctl restart demo"}"#,
        ),
        session_id: Some(SessionId::new("sess-1").expect("valid session id")),
        session_generation: Some(SessionGeneration::new(2)),
        approval_id: None,
        created_at: now,
        updated_at: now,
        reconciled_by_action_id: None,
    }
}

fn make_approval_and_ctx(now: DateTime<Utc>) -> (ApprovalRecord, ApprovalValidationContext) {
    let action_id = ActionId::new("act-write-1").expect("valid action id");
    let idempotency_key = IdempotencyKey::new("idem-write-1").expect("valid idem key");
    let session_id = SessionId::new("sess-1").expect("valid session id");
    let session_generation = SessionGeneration::new(3);
    let fingerprint = ActionFingerprint::compute(
        ActionKind::WriteBackground,
        "run_command",
        r#"{"cmd":"net start svc"}"#,
    );

    let record = ApprovalRecord {
        approval_id: ApprovalId::new("appr-1").expect("valid approval id"),
        action_id: action_id.clone(),
        idempotency_key: idempotency_key.clone(),
        session_id: session_id.clone(),
        session_generation,
        action_fingerprint: fingerprint.clone(),
        source: ApprovalSource::DesktopHuman,
        approver_id: Some("operator-alice".to_owned()),
        external_ref: None,
        issued_at: now - Duration::seconds(10),
        expires_at: now + Duration::seconds(300),
        consumed_at: None,
    };

    let ctx = ApprovalValidationContext {
        action_id,
        idempotency_key,
        session_id,
        session_generation,
        action_fingerprint: fingerprint,
        now,
    };

    (record, ctx)
}

// ============================================================================
// 1. 强类型标识与序号测试
// ============================================================================

#[test]
fn ids_trim_and_reject_empty_or_control_chars() {
    let ticket = TicketId::new("  tkt-001  ").expect("trimmed id should succeed");
    assert_eq!(ticket.as_str(), "tkt-001");
    assert_eq!(TicketId::new("   "), Err(IdError::Empty));
    assert_eq!(TicketId::new("tkt\n001"), Err(IdError::InvalidCharacters));
    assert_eq!(TicketId::new("tkt\x001"), Err(IdError::InvalidCharacters));

    let generated = RunId::generate();
    assert_ne!(generated.as_str(), "");

    let rev = Revision::INITIAL.next().expect("revision next");
    assert_eq!(rev.value(), 1);
    assert!(Revision::new(u64::MAX).next().is_err());

    let seq = EventSeq::ZERO.next().expect("event seq next");
    assert_eq!(seq.value(), 1);
    assert!(EventSeq::new(u64::MAX).next().is_err());

    let generation = SessionGeneration::ZERO.next().expect("session gen next");
    assert_eq!(generation.value(), 1);
    assert!(SessionGeneration::new(u64::MAX).next().is_err());
}

#[test]
fn ids_serde_deserialization_validates_empty_whitespace_and_control_chars() {
    let trimmed: TicketId =
        serde_json::from_str(r#""  tkt-json-01  ""#).expect("valid json id should trim");
    assert_eq!(trimmed.as_str(), "tkt-json-01");
    assert_eq!(
        serde_json::to_string(&trimmed).expect("serialize id"),
        r#""tkt-json-01""#
    );

    for invalid_json in [r#""""#, r#""   ""#, r#""tkt\n001""#, r#""tkt\u00001""#] {
        assert!(
            serde_json::from_str::<TicketId>(invalid_json).is_err(),
            "JSON 反序列化必须拒绝非法 ID：{invalid_json}"
        );
        assert!(
            serde_json::from_str::<ActionId>(invalid_json).is_err(),
            "JSON 反序列化必须拒绝非法 ActionId：{invalid_json}"
        );
    }
}

// ============================================================================
// 2. 脱敏控制码 RemoteAccessCode 与重试生命周期测试
// ============================================================================

#[test]
fn remote_access_code_accepts_diverse_formats_and_redacts_debug() {
    let cases = [
        ("482915307", "482915307"),
        ("  482-915-307  ", "482-915-307"),
        ("A9K7M2P4Q", "A9K7M2P4Q"),
        (
            "550e8400-e29b-41d4-a716-446655440000",
            "550e8400-e29b-41d4-a716-446655440000",
        ),
        (
            "custom-vendor-token:prod-node-7#opaque",
            "custom-vendor-token:prod-node-7#opaque",
        ),
    ];

    for (raw, expected) in cases {
        let code = RemoteAccessCode::parse(raw).expect("valid access code must be accepted");
        assert_eq!(code.expose_secret(), expected);
        assert_eq!(code.len(), expected.len());
        assert!(!code.is_empty());

        let debug_text = format!("{code:?}");
        assert_eq!(debug_text, "RemoteAccessCode([REDACTED])");
        assert!(
            !debug_text.contains(expected),
            "Debug 输出绝对不能泄露明文凭据"
        );
        code.dispose();
    }
}

#[test]
fn remote_access_code_rejects_empty_newlines_controls_and_oversized() {
    assert_eq!(RemoteAccessCode::parse(""), Err(AccessCodeError::Empty));
    assert_eq!(
        RemoteAccessCode::parse("     "),
        Err(AccessCodeError::Empty)
    );
    assert_eq!(
        RemoteAccessCode::parse("482915307\n"),
        Err(AccessCodeError::ContainsControlCharacter)
    );
    assert_eq!(
        RemoteAccessCode::parse("482\r\n915307"),
        Err(AccessCodeError::ContainsControlCharacter)
    );
    assert_eq!(
        RemoteAccessCode::parse("482\x00915307"),
        Err(AccessCodeError::ContainsControlCharacter)
    );
    assert_eq!(
        RemoteAccessCode::parse("482\t915307"),
        Err(AccessCodeError::ContainsControlCharacter)
    );

    let exact_max = "x".repeat(MAX_REMOTE_ACCESS_CODE_BYTES);
    assert!(RemoteAccessCode::parse(&exact_max).is_ok());

    let over_max = "x".repeat(MAX_REMOTE_ACCESS_CODE_BYTES + 1);
    assert_eq!(
        RemoteAccessCode::parse(&over_max),
        Err(AccessCodeError::TooLong {
            len: MAX_REMOTE_ACCESS_CODE_BYTES + 1,
            max: MAX_REMOTE_ACCESS_CODE_BYTES,
        })
    );
}

#[test]
fn ephemeral_access_code_supports_retry_before_explicit_disposal_or_expiry() {
    let now = fixed_time();
    let expires_at = now + Duration::seconds(60);
    let code = RemoteAccessCode::parse("A9K7M2P4Q").expect("valid code");
    let mut ephemeral = EphemeralAccessCode::new(code, expires_at, 3);

    // 首次配对遇瞬时网络抖动失败后，凭据仍可安全重试。
    assert_eq!(
        ephemeral
            .borrow_for_attempt(now)
            .expect("attempt 1")
            .expose_secret(),
        "A9K7M2P4Q"
    );
    assert_eq!(ephemeral.attempts(), 1);
    assert_eq!(
        ephemeral
            .borrow_for_attempt(now + Duration::seconds(5))
            .expect("attempt 2")
            .expose_secret(),
        "A9K7M2P4Q"
    );
    assert_eq!(ephemeral.attempts(), 2);

    // Debug 不泄露明文。
    let debug_text = format!("{ephemeral:?}");
    assert!(!debug_text.contains("A9K7M2P4Q"));
    assert!(debug_text.contains("[REDACTED]"));

    // 配对成功后显式销毁，后续禁止再借用。
    ephemeral.mark_paired_and_dispose();
    assert_eq!(ephemeral.state(), AccessCodeLifecycle::Consumed);
    assert_eq!(
        ephemeral.borrow_for_attempt(now + Duration::seconds(6)),
        Err(AccessCodeLifecycleError::Unavailable {
            state: AccessCodeLifecycle::Consumed,
        })
    );

    // 超过有效期后自动销毁并拒绝。
    let code2 = RemoteAccessCode::parse("550e8400-e29b-41d4-a716-446655440000").expect("uuid");
    let mut expiring = EphemeralAccessCode::new(code2, expires_at, 2);
    assert_eq!(
        expiring.borrow_for_attempt(expires_at),
        Err(AccessCodeLifecycleError::Expired {
            expires_at,
            now: expires_at,
        })
    );
    assert_eq!(expiring.state(), AccessCodeLifecycle::Expired);
    assert!(!expiring.has_secret_in_memory());

    // 重试次数耗尽时立即擦除底层明文并将状态置为 Exhausted，后续调用直接返回 Unavailable。
    let code3 = RemoteAccessCode::parse("987654321").expect("valid code");
    let mut exhausting = EphemeralAccessCode::new(code3, expires_at, 2);
    assert!(exhausting.borrow_for_attempt(now).is_ok());
    assert!(
        exhausting
            .borrow_for_attempt(now + Duration::seconds(1))
            .is_ok()
    );
    assert!(exhausting.has_secret_in_memory());
    assert_eq!(
        exhausting.borrow_for_attempt(now + Duration::seconds(2)),
        Err(AccessCodeLifecycleError::RetryBudgetExhausted { max_attempts: 2 })
    );
    assert_eq!(exhausting.state(), AccessCodeLifecycle::Exhausted);
    assert!(!exhausting.has_secret_in_memory());
    assert_eq!(
        exhausting.borrow_for_attempt(now + Duration::seconds(3)),
        Err(AccessCodeLifecycleError::Unavailable {
            state: AccessCodeLifecycle::Exhausted,
        })
    );
}

// ============================================================================
// 3. 三套解耦状态机与人工最终确认分离测试
// ============================================================================

#[test]
fn ticket_status_exhaustive_transition_matrix_and_human_confirmation_separation() {
    let all_states = [
        TicketStatus::Running,
        TicketStatus::Waiting(WaitingReason::NeedInfo),
        TicketStatus::Waiting(WaitingReason::NeedAccessCode),
        TicketStatus::Waiting(WaitingReason::NeedApproval),
        TicketStatus::Waiting(WaitingReason::NeedContextSelection),
        TicketStatus::Waiting(WaitingReason::BudgetTopUp),
        TicketStatus::Waiting(WaitingReason::HumanTakeover),
        TicketStatus::Closed(CloseOutcome::Resolved),
        TicketStatus::Closed(CloseOutcome::Diagnosed),
        TicketStatus::Closed(CloseOutcome::Unresolved),
        TicketStatus::Closed(CloseOutcome::Aborted),
    ];

    for &from in &all_states {
        for &to in &all_states {
            let expected_ok = match (from, to) {
                (TicketStatus::Running, TicketStatus::Waiting(_) | TicketStatus::Closed(_))
                | (TicketStatus::Waiting(_), TicketStatus::Running | TicketStatus::Closed(_)) => {
                    true
                }
                (TicketStatus::Waiting(a), TicketStatus::Waiting(b)) => a != b,
                (TicketStatus::Running, TicketStatus::Running) | (TicketStatus::Closed(_), _) => {
                    false
                }
            };
            assert_eq!(
                from.transition_to(to).is_ok(),
                expected_ok,
                "TicketStatus 迁移矩阵断言失败：{from:?} -> {to:?}"
            );
        }
    }

    // 显式重开仅允许在 Closed 状态触发。
    assert_eq!(
        TicketStatus::Closed(CloseOutcome::Resolved).reopen(),
        Ok(TicketStatus::Running)
    );
    assert!(TicketStatus::Running.reopen().is_err());
    assert!(
        TicketStatus::Waiting(WaitingReason::NeedInfo)
            .reopen()
            .is_err()
    );

    // 人工最终确认状态与 AI 结案结论严格分离：AI 结案 Resolved 后人工确认仍保持 Pending。
    let now = fixed_time();
    let mut ticket = TicketRecord {
        ticket_id: TicketId::new("tkt-100").expect("valid ticket id"),
        active_run_id: RunId::new("run-1").expect("valid run id"),
        status: TicketStatus::Running,
        human_confirmation: HumanResolutionConfirmation::Pending,
        revision: Revision::INITIAL,
        last_event_seq: EventSeq::ZERO,
        remote_session: RemoteSessionRecord::disconnected(),
        created_at: now,
        updated_at: now,
    };

    ticket.status = ticket
        .status
        .transition_to(TicketStatus::Closed(CloseOutcome::Resolved))
        .expect("AI 结案合法");
    assert!(ticket.status.is_closed());
    assert_eq!(
        ticket.human_confirmation,
        HumanResolutionConfirmation::Pending
    );

    // 人工独立确认或标记未解决/重开。
    ticket.human_confirmation = ticket
        .human_confirmation
        .transition_to(HumanResolutionConfirmation::MarkedUnresolved)
        .expect("人工可标记未解决");
    assert_eq!(
        ticket.human_confirmation,
        HumanResolutionConfirmation::MarkedUnresolved
    );
    assert!(
        ticket
            .human_confirmation
            .transition_to(HumanResolutionConfirmation::MarkedUnresolved)
            .is_err()
    );
    ticket.human_confirmation = ticket
        .human_confirmation
        .transition_to(HumanResolutionConfirmation::Reopened)
        .expect("人工可重开");
    ticket.status = ticket.status.reopen().expect("已结案工单可由人工显式重开");
    assert_eq!(ticket.status, TicketStatus::Running);
    assert_eq!(
        ticket.human_confirmation,
        HumanResolutionConfirmation::Reopened
    );
}

#[test]
fn remote_session_status_exhaustive_matrix_and_record_lifecycle() {
    let all = [
        RemoteSessionStatus::None,
        RemoteSessionStatus::Pairing,
        RemoteSessionStatus::Active,
        RemoteSessionStatus::Releasing,
        RemoteSessionStatus::Uncertain,
    ];

    for &from in &all {
        for &to in &all {
            let expected_ok = matches!(
                (from, to),
                (RemoteSessionStatus::None, RemoteSessionStatus::Pairing)
                    | (
                        RemoteSessionStatus::Pairing,
                        RemoteSessionStatus::Active
                            | RemoteSessionStatus::None
                            | RemoteSessionStatus::Uncertain
                    )
                    | (
                        RemoteSessionStatus::Active,
                        RemoteSessionStatus::Releasing
                            | RemoteSessionStatus::None
                            | RemoteSessionStatus::Uncertain
                    )
                    | (
                        RemoteSessionStatus::Releasing,
                        RemoteSessionStatus::None | RemoteSessionStatus::Uncertain
                    )
                    | (
                        RemoteSessionStatus::Uncertain,
                        RemoteSessionStatus::Releasing | RemoteSessionStatus::None
                    )
            );
            assert_eq!(
                from.transition_to(to).is_ok(),
                expected_ok,
                "RemoteSessionStatus 迁移矩阵断言失败：{from:?} -> {to:?}"
            );
        }
    }

    // 验证 RemoteSessionRecord 完整生命周期（含 Uncertain 后重试释放）。
    let now = fixed_time();
    let mut rec = RemoteSessionRecord::disconnected();
    rec.begin_pairing().expect("None -> Pairing");
    rec.mark_active(
        SessionId::new("sess-1").expect("sess id"),
        SessionGeneration::new(1),
        DeviceId::new("dev-win-01").expect("dev id"),
        RemoteChannelKind::NativeAi,
        now,
    )
    .expect("Pairing -> Active");
    assert_eq!(rec.status, RemoteSessionStatus::Active);

    rec.begin_release().expect("Active -> Releasing");
    rec.finish_release(
        ReleaseOutcome::Uncertain {
            reason: "release ack timeout".to_owned(),
        },
        now + Duration::seconds(10),
    )
    .expect("Releasing -> Uncertain");
    assert_eq!(rec.status, RemoteSessionStatus::Uncertain);
    assert!(rec.session_id.is_some());
    assert!(
        rec.begin_pairing().is_err(),
        "Uncertain 状态下禁止未核对直接重新配对"
    );

    rec.begin_release().expect("Uncertain -> Releasing");
    rec.finish_release(ReleaseOutcome::Confirmed, now + Duration::seconds(20))
        .expect("Releasing -> None");
    assert_eq!(rec.status, RemoteSessionStatus::None);
    assert!(rec.session_id.is_none());
    assert_eq!(rec.release_outcome, Some(ReleaseOutcome::Confirmed));
}

#[test]
fn action_status_exhaustive_matrix_blocks_direct_replay_from_unknown() {
    let all = [
        ActionStatus::Planned,
        ActionStatus::PendingApproval,
        ActionStatus::Approved,
        ActionStatus::Rejected,
        ActionStatus::Executing,
        ActionStatus::Succeeded,
        ActionStatus::Failed,
        ActionStatus::Cancelled,
        ActionStatus::Unknown,
    ];

    for &from in &all {
        for &to in &all {
            let expected_ok = matches!(
                (from, to),
                (
                    ActionStatus::Planned,
                    ActionStatus::PendingApproval
                        | ActionStatus::Approved
                        | ActionStatus::Executing
                        | ActionStatus::Cancelled
                ) | (
                    ActionStatus::PendingApproval,
                    ActionStatus::Approved | ActionStatus::Rejected | ActionStatus::Cancelled
                ) | (
                    ActionStatus::Approved,
                    ActionStatus::Executing | ActionStatus::Cancelled
                ) | (
                    ActionStatus::Executing,
                    ActionStatus::Succeeded
                        | ActionStatus::Failed
                        | ActionStatus::Cancelled
                        | ActionStatus::Unknown
                ) | (
                    ActionStatus::Unknown,
                    ActionStatus::Succeeded | ActionStatus::Failed | ActionStatus::Cancelled
                )
            );
            assert_eq!(
                from.transition_to(to).is_ok(),
                expected_ok,
                "ActionStatus 迁移矩阵断言失败：{from:?} -> {to:?}"
            );
        }
    }

    assert!(
        ActionStatus::Unknown
            .transition_to(ActionStatus::Executing)
            .is_err()
    );
    assert!(ActionStatus::Succeeded.is_terminal());
    assert!(ActionStatus::Rejected.is_terminal());
    assert!(!ActionStatus::Unknown.is_terminal());
}

// ============================================================================
// 4. 一次性审批防重放/防跨会话/防篡改测试
// ============================================================================

#[test]
fn approval_validation_enforces_expiry_replay_session_generation_and_fingerprint() {
    let now = fixed_time();
    let (record, ctx) = make_approval_and_ctx(now);

    // 正常审批通过。
    assert_eq!(validate_approval(&record, &ctx), Ok(()));

    // 消费后重复使用被拦截。
    let consumed = record.consume(&ctx).expect("首次消费成功");
    assert!(matches!(
        validate_approval(&consumed, &ctx),
        Err(ApprovalValidationError::AlreadyConsumed { .. })
    ));

    // 过期（含恰好等于 expires_at）被拦截。
    let mut expired_ctx = ctx.clone();
    expired_ctx.now = record.expires_at;
    assert!(matches!(
        validate_approval(&record, &expired_ctx),
        Err(ApprovalValidationError::Expired { .. })
    ));

    // 跨 session_id 被拦截。
    let mut cross_session_ctx = ctx.clone();
    cross_session_ctx.session_id = SessionId::new("sess-other").expect("other sess");
    assert!(matches!(
        validate_approval(&record, &cross_session_ctx),
        Err(ApprovalValidationError::SessionMismatch { .. })
    ));

    // 跨 session_generation 被拦截。
    let mut cross_gen_ctx = ctx.clone();
    cross_gen_ctx.session_generation = SessionGeneration::new(4);
    assert!(matches!(
        validate_approval(&record, &cross_gen_ctx),
        Err(ApprovalValidationError::SessionGenerationMismatch { .. })
    ));

    // action_fingerprint 不匹配被拦截。
    let mut tampered_fp_ctx = ctx.clone();
    tampered_fp_ctx.action_fingerprint = ActionFingerprint::compute(
        ActionKind::WriteBackground,
        "run_command",
        r#"{"cmd":"net stop svc"}"#,
    );
    assert!(matches!(
        validate_approval(&record, &tampered_fp_ctx),
        Err(ApprovalValidationError::FingerprintMismatch { .. })
    ));

    // action_id 不匹配被拦截。
    let mut wrong_action_ctx = ctx.clone();
    wrong_action_ctx.action_id = ActionId::new("act-other").expect("other action");
    assert!(matches!(
        validate_approval(&record, &wrong_action_ctx),
        Err(ApprovalValidationError::ActionMismatch { .. })
    ));

    // idempotency_key 不匹配被拦截。
    let mut wrong_idem_ctx = ctx;
    wrong_idem_ctx.idempotency_key = IdempotencyKey::new("idem-other").expect("other idem");
    assert!(matches!(
        validate_approval(&record, &wrong_idem_ctx),
        Err(ApprovalValidationError::IdempotencyKeyMismatch { .. })
    ));
}

// ============================================================================
// 5. Unknown 写动作阻断重放并强制只读核对测试
// ============================================================================

#[test]
fn unknown_write_action_blocks_auto_replay_and_forces_readonly_reconciliation() {
    let unknown_write = make_action_record(ActionKind::WriteBackground, ActionStatus::Unknown);
    let unknown_gui = make_action_record(ActionKind::GuiInput, ActionStatus::Unknown);
    let unknown_readonly = make_action_record(ActionKind::ReadOnly, ActionStatus::Unknown);

    assert!(unknown_write.requires_readonly_reconciliation());
    assert!(!unknown_write.can_auto_replay());
    assert!(unknown_gui.requires_readonly_reconciliation());
    assert!(!unknown_gui.can_auto_replay());
    assert!(!unknown_readonly.requires_readonly_reconciliation());
    assert!(unknown_readonly.can_auto_replay());

    let actions = vec![unknown_readonly, unknown_write];
    assert!(has_unreconciled_unknown_write(&actions));
    assert_eq!(unreconciled_unknown_writes(&actions).len(), 1);

    // 即使在 FullAccess 策略下，只要存在未核对的 Unknown 写动作，写/GUI 动作必须先只读核对，只读动作放行。
    let full_policy = merge_effective_policy(
        &PolicyRuleSet {
            max_permission: PermissionLevel::FullAccess,
            ..PolicyRuleSet::default()
        },
        &[],
        PermissionLevel::FullAccess,
        false,
    );

    let write_decision = evaluate_action_permission(
        &full_policy,
        &ActionPolicyInput {
            action_kind: ActionKind::WriteBackground,
            command_name: "restart_service",
            requires_external_data_egress: false,
            has_unreconciled_unknown_write: true,
        },
        None,
    );
    assert_eq!(
        write_decision,
        PolicyDecision::RequireReadonlyReconciliation
    );

    let gui_decision = evaluate_action_permission(
        &full_policy,
        &ActionPolicyInput {
            action_kind: ActionKind::GuiInput,
            command_name: "send_input",
            requires_external_data_egress: false,
            has_unreconciled_unknown_write: true,
        },
        None,
    );
    assert_eq!(gui_decision, PolicyDecision::RequireReadonlyReconciliation);

    let readonly_decision = evaluate_action_permission(
        &full_policy,
        &ActionPolicyInput {
            action_kind: ActionKind::ReadOnly,
            command_name: "check_service_status",
            requires_external_data_egress: false,
            has_unreconciled_unknown_write: true,
        },
        None,
    );
    assert_eq!(readonly_decision, PolicyDecision::Allow);
}

// ============================================================================
// 6. Checkpoint JSON 往返与无敏感明文红线测试
// ============================================================================

#[test]
fn checkpoint_json_roundtrip_preserves_unknown_actions_without_sensitive_fields() {
    let now = fixed_time();
    let unknown_write = make_action_record(ActionKind::WriteBackground, ActionStatus::Unknown);

    let mut checkpoint = Checkpoint::new(
        TicketId::new("tkt-42").expect("ticket"),
        RunId::new("run-7").expect("run"),
        Revision::new(12),
        EventSeq::new(88),
        now,
    );
    checkpoint.target_device_id = Some(DeviceId::new("dev-01").expect("dev"));
    checkpoint.session_id = Some(SessionId::new("sess-9").expect("sess"));
    checkpoint.session_generation = Some(SessionGeneration::new(2));
    checkpoint.verified_facts.push(VerifiedFact {
        fact_id: "fact-1".to_owned(),
        summary: "服务端口 8080 未监听".to_owned(),
        source_action_id: Some(ActionId::new("act-read-1").expect("act")),
        observed_at: now,
    });
    checkpoint.budget_spent = BudgetSpent {
        round_steps: 4,
        total_steps: 9,
        round_elapsed_ms: 15_000,
        total_elapsed_ms: 42_000,
        confirmed_cost_micros: 120_000,
        estimated_cost_micros: 30_000,
        consecutive_same_error_count: 1,
        last_error_signature: Some("rpc_timeout".to_owned()),
    };
    checkpoint
        .pending_actions
        .push(PendingActionSnapshot::from_action_record(&unknown_write));
    checkpoint.context_refs.push(ContextRef {
        source_id: crate::ContextSourceId::new("ctx-prod-ops").expect("ctx id"),
        version: "2027.01.01".to_owned(),
        cursor: Some("page-2".to_owned()),
        selected_doc_refs: vec!["runbooks/service-restart.md".to_owned()],
    });
    checkpoint.active_model_profile =
        Some(ModelProfileId::new("model-private-qwen").expect("model id"));

    let serialized = serde_json::to_string(&checkpoint).expect("Checkpoint 序列化成功");
    let decoded: Checkpoint = serde_json::from_str(&serialized).expect("Checkpoint 反序列化成功");

    assert_eq!(decoded, checkpoint);
    assert_eq!(decoded.schema_version, CHECKPOINT_SCHEMA_VERSION);
    assert!(decoded.has_unreconciled_unknown_write());
    assert_eq!(decoded.unreconciled_unknown_writes().len(), 1);
    assert_eq!(decoded.pending_actions[0].status, ActionStatus::Unknown);
    assert_eq!(
        decoded.pending_actions[0].idempotency_key.as_str(),
        "idem-1"
    );

    // 验证序列化结构不包含任何控制码、图像原文或隐藏思维链字段。
    let value: serde_json::Value = serde_json::from_str(&serialized).expect("valid json");
    let obj = value.as_object().expect("checkpoint must be json object");
    for forbidden_key in [
        "access_code",
        "remote_access_code",
        "image_base64",
        "image_bytes",
        "reasoning_content",
        "chain_of_thought",
    ] {
        assert!(
            !obj.contains_key(forbidden_key),
            "Checkpoint 严禁包含敏感字段 {forbidden_key}"
        );
    }
}

// ============================================================================
// 7. 多背景从严合并与动作评估测试
// ============================================================================

#[test]
fn policy_merge_global_rules_cannot_be_relaxed_by_project() {
    let global_rules = PolicyRuleSet {
        max_permission: PermissionLevel::ExternalApproval,
        forbid_write_actions: false,
        forbid_gui_input: true,
        forbid_external_data_egress: true,
        denied_commands: BTreeSet::from(["rm -rf".to_owned(), "Format-Volume".to_owned()]),
    };

    // 项目 A 试图放宽到 FullAccess 并开放 GUI/外发，但绝不可覆盖全局规则。
    let project_a = PolicyRuleSet {
        max_permission: PermissionLevel::FullAccess,
        forbid_write_actions: false,
        forbid_gui_input: false,
        forbid_external_data_egress: false,
        denied_commands: BTreeSet::from(["DROP TABLE".to_owned()]),
    };

    let merged = merge_effective_policy(
        &global_rules,
        &[project_a],
        PermissionLevel::FullAccess,
        false,
    );
    assert_eq!(
        merged.effective_permission,
        PermissionLevel::ExternalApproval
    );
    assert!(merged.forbid_gui_input);
    assert!(merged.forbid_external_data_egress);
    assert!(merged.denied_commands.contains("format-volume"));
    assert!(merged.denied_commands.contains("drop table"));

    // 校验在 ExternalApproval 下：无审批需审批，合法审批放行，GUI/外发/禁令命令均被拦截。
    let (approval, ctx) = make_approval_and_ctx(fixed_time());
    assert_eq!(
        evaluate_action_permission(
            &merged,
            &ActionPolicyInput {
                action_kind: ActionKind::WriteBackground,
                command_name: "restart_service",
                requires_external_data_egress: false,
                has_unreconciled_unknown_write: false,
            },
            None,
        ),
        PolicyDecision::RequireApproval
    );
    assert_eq!(
        evaluate_action_permission(
            &merged,
            &ActionPolicyInput {
                action_kind: ActionKind::WriteBackground,
                command_name: "restart_service",
                requires_external_data_egress: false,
                has_unreconciled_unknown_write: false,
            },
            Some((&approval, &ctx)),
        ),
        PolicyDecision::Allow
    );
    assert_eq!(
        evaluate_action_permission(
            &merged,
            &ActionPolicyInput {
                action_kind: ActionKind::GuiInput,
                command_name: "click_button",
                requires_external_data_egress: false,
                has_unreconciled_unknown_write: false,
            },
            Some((&approval, &ctx)),
        ),
        PolicyDecision::Deny(PolicyDenyReason::GuiInputForbidden)
    );
    assert_eq!(
        evaluate_action_permission(
            &merged,
            &ActionPolicyInput {
                action_kind: ActionKind::ReadOnly,
                command_name: "export_logs",
                requires_external_data_egress: true,
                has_unreconciled_unknown_write: false,
            },
            None,
        ),
        PolicyDecision::Deny(PolicyDenyReason::ExternalDataEgressForbidden)
    );
    assert_eq!(
        evaluate_action_permission(
            &merged,
            &ActionPolicyInput {
                action_kind: ActionKind::ReadOnly,
                command_name: "  DROP TABLE ",
                requires_external_data_egress: false,
                has_unreconciled_unknown_write: false,
            },
            None,
        ),
        PolicyDecision::Deny(PolicyDenyReason::CommandDenied {
            command: "drop table".to_owned(),
        })
    );
}

#[test]
fn policy_merge_multiple_projects_intersect_strictest_and_candidate_mode_locks_readonly() {
    let global_rules = PolicyRuleSet {
        max_permission: PermissionLevel::FullAccess,
        ..PolicyRuleSet::default()
    };
    let project_a = PolicyRuleSet {
        max_permission: PermissionLevel::FullAccess,
        forbid_write_actions: false,
        forbid_gui_input: false,
        forbid_external_data_egress: false,
        denied_commands: BTreeSet::from(["DROP TABLE".to_owned()]),
    };
    let project_b = PolicyRuleSet {
        max_permission: PermissionLevel::ReadOnly,
        forbid_write_actions: true,
        forbid_gui_input: false,
        forbid_external_data_egress: true,
        denied_commands: BTreeSet::from(["shutdown".to_owned()]),
    };

    // 多选项目（A + B）一律按最严格交集合并。
    let merged_multi = merge_effective_policy(
        &global_rules,
        &[project_a.clone(), project_b],
        PermissionLevel::FullAccess,
        false,
    );
    assert_eq!(merged_multi.effective_permission, PermissionLevel::ReadOnly);
    assert!(merged_multi.forbid_write_actions);
    assert!(merged_multi.forbid_external_data_egress);
    assert!(merged_multi.denied_commands.contains("drop table"));
    assert!(merged_multi.denied_commands.contains("shutdown"));

    // 多背景候选识别模式强制锁死只读，哪怕全局和项目都允许 FullAccess。
    let candidate_policy = merge_effective_policy(
        &global_rules,
        &[project_a],
        PermissionLevel::FullAccess,
        true,
    );
    assert_eq!(
        candidate_policy.effective_permission,
        PermissionLevel::ReadOnly
    );
    assert!(candidate_policy.forbid_write_actions);
    assert!(candidate_policy.forbid_gui_input);
    assert!(candidate_policy.locked_readonly_for_candidate_identification);

    assert_eq!(
        evaluate_action_permission(
            &candidate_policy,
            &ActionPolicyInput {
                action_kind: ActionKind::WriteBackground,
                command_name: "restart_service",
                requires_external_data_egress: false,
                has_unreconciled_unknown_write: false,
            },
            None,
        ),
        PolicyDecision::Deny(PolicyDenyReason::CandidateIdentificationReadOnly)
    );
    assert_eq!(
        evaluate_action_permission(
            &candidate_policy,
            &ActionPolicyInput {
                action_kind: ActionKind::GuiInput,
                command_name: "type_text",
                requires_external_data_egress: false,
                has_unreconciled_unknown_write: false,
            },
            None,
        ),
        PolicyDecision::Deny(PolicyDenyReason::CandidateIdentificationReadOnly)
    );
    assert_eq!(
        evaluate_action_permission(
            &candidate_policy,
            &ActionPolicyInput {
                action_kind: ActionKind::ReadOnly,
                command_name: "inspect_host",
                requires_external_data_egress: false,
                has_unreconciled_unknown_write: false,
            },
            None,
        ),
        PolicyDecision::Allow
    );
}

// ============================================================================
// 8. 四道熔断阀边界测试
// ============================================================================

#[test]
fn circuit_breakers_soft_limits_allow_top_up_and_hard_cost_cap_cannot_be_bypassed() {
    let limits = CircuitBreakerLimits::new(10, 60_000, 1_000_000);
    assert_eq!(
        limits.max_consecutive_same_errors,
        DEFAULT_MAX_CONSECUTIVE_SAME_ERRORS
    );

    let mut spent = BudgetSpent {
        round_steps: 9,
        total_steps: 9,
        round_elapsed_ms: 59_999,
        total_elapsed_ms: 59_999,
        confirmed_cost_micros: 400_000,
        estimated_cost_micros: 599_999,
        consecutive_same_error_count: 2,
        last_error_signature: Some("err_a".to_owned()),
    };
    assert_eq!(
        evaluate_circuit_breakers(&spent, &limits),
        CircuitBreakerDecision::Continue
    );

    // ① 单轮步数触达软上限 -> PauseForTopUp(StepsExceeded)，允许续杯。
    spent.round_steps = 10;
    spent.total_steps = 10;
    let step_decision = evaluate_circuit_breakers(&spent, &limits);
    assert_eq!(
        step_decision,
        CircuitBreakerDecision::PauseForTopUp(TopUpReason::StepsExceeded {
            spent_steps: 10,
            limit_steps: 10,
        })
    );
    assert!(step_decision.allows_top_up());
    assert!(!step_decision.is_hard_stop());

    let topped_up = apply_round_top_up(&spent, &limits).expect("未达费用硬上限时允许续杯");
    assert_eq!(topped_up.round_steps, 0);
    assert_eq!(topped_up.round_elapsed_ms, 0);
    assert_eq!(topped_up.total_steps, 10);
    assert_eq!(topped_up.confirmed_cost_micros, 400_000);
    assert_eq!(topped_up.estimated_cost_micros, 599_999);
    assert_eq!(
        evaluate_circuit_breakers(&topped_up, &limits),
        CircuitBreakerDecision::Continue
    );

    // ② 单轮耗时触达软上限 -> PauseForTopUp(DurationExceeded)。
    let mut duration_spent = topped_up;
    duration_spent.round_elapsed_ms = 60_000;
    let duration_decision = evaluate_circuit_breakers(&duration_spent, &limits);
    assert_eq!(
        duration_decision,
        CircuitBreakerDecision::PauseForTopUp(TopUpReason::DurationExceeded {
            elapsed_ms: 60_000,
            limit_ms: 60_000,
        })
    );
    assert!(duration_decision.allows_top_up());

    // ③ 工单总费用硬上限按 confirmed + estimated 检查，严禁续杯突破，且优先级最高。
    let mut hard_cap_spent = spent;
    hard_cap_spent.confirmed_cost_micros = 700_000;
    hard_cap_spent.estimated_cost_micros = 300_000;
    let hard_decision = evaluate_circuit_breakers(&hard_cap_spent, &limits);
    assert_eq!(
        hard_decision,
        CircuitBreakerDecision::HardStop(HardStopReason::CostCapExceeded {
            committed_cost_micros: 1_000_000,
            hard_cap_micros: 1_000_000,
        })
    );
    assert!(hard_decision.is_hard_stop());
    assert!(!hard_decision.allows_top_up());
    assert_eq!(
        apply_round_top_up(&hard_cap_spent, &limits),
        Err(HardStopReason::CostCapExceeded {
            committed_cost_micros: 1_000_000,
            hard_cap_micros: 1_000_000,
        })
    );
}

#[test]
fn circuit_breakers_pause_on_three_same_errors_and_reset_on_new_signature_or_progress() {
    let limits = CircuitBreakerLimits::new(10, 60_000, 1_000_000);
    let base = BudgetSpent::default();

    let e1 = record_error_observation(&base, Some("db_conn_refused"));
    assert_eq!(e1.consecutive_same_error_count, 1);
    assert_eq!(
        evaluate_circuit_breakers(&e1, &limits),
        CircuitBreakerDecision::Continue
    );

    let e2 = record_error_observation(&e1, Some("db_conn_refused"));
    assert_eq!(e2.consecutive_same_error_count, 2);
    assert_eq!(
        evaluate_circuit_breakers(&e2, &limits),
        CircuitBreakerDecision::Continue
    );

    let e3 = record_error_observation(&e2, Some("db_conn_refused"));
    assert_eq!(e3.consecutive_same_error_count, 3);
    assert_eq!(
        evaluate_circuit_breakers(&e3, &limits),
        CircuitBreakerDecision::PauseNeedNewStrategyOrInfo {
            error_signature: "db_conn_refused".to_owned(),
            consecutive_count: 3,
            threshold: 3,
        }
    );

    // 换用新错误签名后计数重置为 1，解除同错停机。
    let new_err = record_error_observation(&e3, Some("permission_denied"));
    assert_eq!(new_err.consecutive_same_error_count, 1);
    assert_eq!(
        new_err.last_error_signature.as_deref(),
        Some("permission_denied")
    );
    assert_eq!(
        evaluate_circuit_breakers(&new_err, &limits),
        CircuitBreakerDecision::Continue
    );

    // 取得进展后清零。
    let cleared = record_error_observation(&new_err, None);
    assert_eq!(cleared.consecutive_same_error_count, 0);
    assert!(cleared.last_error_signature.is_none());
}

// ============================================================================
// 9. 五大扩展插槽契约对象安全与核心数据结构覆盖测试
// ============================================================================

#[test]
fn five_extension_ports_are_object_safe_and_model_contracts_cover_uncertain_billing() {
    fn assert_object_safe<T: ?Sized>() {}

    assert_object_safe::<dyn ContextProvider>();
    assert_object_safe::<dyn ModelProvider>();
    assert_object_safe::<dyn RemoteExecutor>();
    assert_object_safe::<dyn TicketStore>();
    assert_object_safe::<dyn Notifier>();

    let caps = ModelCapabilities {
        supports_vision: true,
        reasoning_efforts: vec![ReasoningEffort::Low, ReasoningEffort::High],
        context_window_tokens: 128_000,
        data_scope: ModelDataScope::PrivateCloud,
    };
    assert!(caps.supports_vision);
    assert_eq!(caps.context_window_tokens, 128_000);

    let estimate = CostEstimate {
        estimated_input_tokens: 2000,
        estimated_output_tokens: 500,
        estimated_cost_micros: 12_500,
    };
    let uncertain = ModelCallOutcome::UncertainBilling {
        estimated_cost: estimate,
        reason: "stream read timeout".to_owned(),
    };
    let completed = ModelCallOutcome::Completed(ModelResponse {
        text: Some("诊断完成".to_owned()),
        tool_calls: Vec::new(),
        usage: ModelUsage {
            input_tokens: 1800,
            output_tokens: 300,
            cached_input_tokens: 400,
            actual_cost_micros: 9_800,
        },
        finish_reason: "stop".to_owned(),
    });
    assert_ne!(uncertain, completed);

    let attachment = AttachmentRef {
        id: "att-1".to_owned(),
        media_type: "image/png".to_owned(),
        byte_len: 102_400,
    };
    assert_eq!(attachment.byte_len, 102_400);
}

#[test]
fn remote_and_store_port_contracts_cover_errors_and_atomic_commit_boundary() {
    let exec_ctx = ActionExecutionContext {
        action_id: ActionId::new("act-9").expect("act"),
        idempotency_key: IdempotencyKey::new("idem-9").expect("idem"),
        target_device_id: DeviceId::new("dev-9").expect("dev"),
        session_id: SessionId::new("sess-9").expect("sess"),
        session_generation: SessionGeneration::new(5),
    };
    assert_eq!(exec_ctx.session_generation.value(), 5);

    let confirmed = ControlConfirmation::Confirmed {
        confirmed_at: fixed_time(),
        detail: Some("stopped".to_owned()),
    };
    let unknown_ctrl = ControlConfirmation::Uncertain {
        reason: "ack timeout".to_owned(),
    };
    assert_ne!(confirmed, unknown_ctrl);

    let remote_errors = [
        RemoteError::InvalidCode("bad".to_owned()),
        RemoteError::CodeExpired,
        RemoteError::TargetMismatch {
            expected: "a".to_owned(),
            actual: "b".to_owned(),
        },
        RemoteError::OwnerConflict("other".to_owned()),
        RemoteError::SlotOccupied("human-slot".to_owned()),
        RemoteError::SessionReplaced,
        RemoteError::GenerationMismatch {
            expected: SessionGeneration::new(2),
            actual: SessionGeneration::new(1),
        },
        RemoteError::AgentOffline,
        RemoteError::TimeoutOutcomeUnknown {
            reason: "eof".to_owned(),
        },
        RemoteError::PermissionDenied("readonly".to_owned()),
        RemoteError::Transport("reset".to_owned()),
    ];
    assert_eq!(remote_errors.len(), 11);

    let now = fixed_time();
    let req = CommitStepRequest {
        ticket_id: TicketId::new("tkt-1").expect("tkt"),
        expected_version: Revision::new(1),
        idempotency_key: IdempotencyKey::new("commit-1").expect("idem"),
        updated_status: Some(TicketStatus::Waiting(WaitingReason::NeedApproval)),
        updated_human_confirmation: None,
        updated_remote_session: None,
        events: vec![crate::TicketEvent {
            ticket_id: TicketId::new("tkt-1").expect("tkt"),
            run_id: RunId::new("run-1").expect("run"),
            seq: EventSeq::new(2),
            event_type: "approval_requested".to_owned(),
            payload: json!({"action_id": "act-1"}),
            created_at: now,
        }],
        actions: Vec::new(),
        approvals: Vec::new(),
        checkpoint: Checkpoint::new(
            TicketId::new("tkt-1").expect("tkt"),
            RunId::new("run-1").expect("run"),
            Revision::new(2),
            EventSeq::new(2),
            now,
        ),
    };
    let result = CommitStepResult {
        new_revision: Revision::new(2),
        last_event_seq: EventSeq::new(2),
    };
    assert_eq!(
        req.expected_version.next().expect("next"),
        result.new_revision
    );

    let conflict = StoreError::VersionConflict {
        expected: Revision::new(1),
        actual: Revision::new(2),
    };
    let dup = StoreError::DuplicateIdempotencyKey {
        key: IdempotencyKey::new("commit-1").expect("idem"),
    };
    assert!(conflict.to_string().contains("版本冲突"));
    assert!(dup.to_string().contains("幂等键"));

    let interaction = crate::RemoteInteractionState {
        gui_human_active: true,
        external_state_drift: Some("config changed by operator".to_owned()),
    };
    assert!(interaction.gui_human_active);
    assert!(interaction.external_state_drift.is_some());

    let clock = crate::SystemClock;
    let _now = crate::Clock::now(&clock);
}

// ============================================================================
// 8. ExecutionGrant 与 ApprovalRecord.external_ref 边界核验
// ============================================================================

#[test]
fn execution_grant_debug_redacts_external_ref_and_enforces_basis_invariants() {
    let now = fixed_time();
    let (mut record, ctx) = make_approval_and_ctx(now);

    // 1. 历史不含 external_ref 字段的旧 JSON 100% 向后兼容反序列化。
    let legacy_json = json!({
        "approval_id": "appr-legacy-01",
        "action_id": record.action_id,
        "idempotency_key": record.idempotency_key,
        "session_id": record.session_id,
        "session_generation": record.session_generation,
        "action_fingerprint": record.action_fingerprint,
        "source": { "type": "desktop_human" },
        "approver_id": "ops-user",
        "issued_at": record.issued_at,
        "expires_at": record.expires_at,
        "consumed_at": null
    });
    let deserialized: ApprovalRecord =
        serde_json::from_value(legacy_json).expect("历史 JSON 缺少 external_ref 必须可反序列化");
    assert_eq!(deserialized.external_ref, None);
    let legacy_grant = deserialized
        .to_execution_grant(None)
        .expect("历史记录无 external_ref 应映射为 SingleApproval");
    assert_eq!(legacy_grant.basis, ExecutionGrantBasis::SingleApproval);
    assert_eq!(legacy_grant.external_ref, None);
    assert!(format!("{legacy_grant:?}").contains("external_ref: None"));

    // 2. DesktopHuman + 非空 external_ref -> ExternalApproval，且 Debug 必须脱敏。
    let raw_ref = "relay-approval-ref-demo-0001";
    record.source = ApprovalSource::DesktopHuman;
    record.external_ref = Some(format!("  {raw_ref}  "));
    validate_approval(&record, &ctx).expect("非空 external_ref 应通过审批校验");

    let ext_grant = record
        .to_execution_grant(None)
        .expect("DesktopHuman + external_ref 应映射为 ExternalApproval");
    assert_eq!(ext_grant.basis, ExecutionGrantBasis::ExternalApproval);
    assert_eq!(ext_grant.external_ref.as_deref(), Some(raw_ref));

    let grant_debug = format!("{ext_grant:?}");
    assert!(grant_debug.contains("Some(\"[REDACTED]\")"));
    assert!(!grant_debug.contains(raw_ref));

    let record_debug = format!("{record:?}");
    assert!(record_debug.contains("Some(\"[REDACTED]\")"));
    assert!(!record_debug.contains(raw_ref));

    // 3. AuthenticatedHumanChannel / ExternalSystem 无 external_ref -> SingleApproval。
    record.external_ref = None;
    for source in [
        ApprovalSource::AuthenticatedHumanChannel {
            channel_id: "im-ops-room".to_owned(),
        },
        ApprovalSource::ExternalSystem {
            system_id: "ticket-center".to_owned(),
        },
    ] {
        record.source = source;
        let single_grant = record
            .to_execution_grant(None)
            .expect("无 external_ref 应映射为 SingleApproval");
        assert_eq!(single_grant.basis, ExecutionGrantBasis::SingleApproval);
        assert_eq!(single_grant.external_ref, None);
        // 显式要求 ExternalApproval 但缺少 external_ref -> 硬拒绝。
        assert!(matches!(
            record.to_execution_grant(Some(ExecutionGrantBasis::ExternalApproval)),
            Err(ApprovalValidationError::InvalidExternalRef { .. })
        ));
    }

    // 4. 严禁 SingleApproval 携带伪造 external_ref，也严禁 ExternalApproval 缺少或空白 external_ref。
    assert!(matches!(
        ExecutionGrant::new(
            record.approval_id.clone(),
            ExecutionGrantBasis::SingleApproval,
            Some(raw_ref.to_owned()),
            record.action_fingerprint.clone(),
            record.session_id.clone(),
            record.session_generation,
            record.expires_at,
        ),
        Err(ApprovalValidationError::InvalidExternalRef { .. })
    ));
    assert!(matches!(
        ExecutionGrant::new(
            record.approval_id.clone(),
            ExecutionGrantBasis::ExternalApproval,
            None,
            record.action_fingerprint.clone(),
            record.session_id.clone(),
            record.session_generation,
            record.expires_at,
        ),
        Err(ApprovalValidationError::InvalidExternalRef { .. })
    ));
    assert!(matches!(
        ExecutionGrant::new(
            record.approval_id.clone(),
            ExecutionGrantBasis::ExternalApproval,
            Some("   ".to_owned()),
            record.action_fingerprint.clone(),
            record.session_id.clone(),
            record.session_generation,
            record.expires_at,
        ),
        Err(ApprovalValidationError::InvalidExternalRef { .. })
    ));

    // 5. validate_approval 也拦截空白 external_ref。
    record.external_ref = Some("   ".to_owned());
    assert!(matches!(
        validate_approval(&record, &ctx),
        Err(ApprovalValidationError::InvalidExternalRef { .. })
    ));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn default_execute_authorized_allows_readonly_and_fail_closes_writes() {
    struct ReadonlyOnlyStub;

    #[async_trait::async_trait]
    impl RemoteExecutor for ReadonlyOnlyStub {
        fn validate_access_code(&self, _: &RemoteAccessCode) -> Result<(), RemoteError> {
            Ok(())
        }
        async fn pair(
            &self,
            _: &RemoteAccessCode,
            _: Option<&str>,
        ) -> Result<PairResult, RemoteError> {
            Err(RemoteError::Transport("unused".to_owned()))
        }
        async fn capabilities(
            &self,
            _: &SessionId,
            _: SessionGeneration,
        ) -> Result<RemoteCapabilities, RemoteError> {
            Err(RemoteError::Transport("unused".to_owned()))
        }
        async fn interaction_state(
            &self,
            _: &SessionId,
            _: SessionGeneration,
        ) -> Result<RemoteInteractionState, RemoteError> {
            Ok(RemoteInteractionState::default())
        }
        async fn execute(
            &self,
            _: ActionExecutionContext,
            request: RemoteActionRequest,
        ) -> Result<RemoteActionResult, RemoteError> {
            Ok(RemoteActionResult {
                output: json!({ "tool": request.tool_name }),
                summary: "ok".to_owned(),
                attachments: Vec::new(),
            })
        }
        async fn cancel(
            &self,
            _: &ActionExecutionContext,
        ) -> Result<ControlConfirmation, RemoteError> {
            Ok(ControlConfirmation::Uncertain {
                reason: "unused".to_owned(),
            })
        }
        async fn emergency_stop(
            &self,
            _: &SessionId,
            _: SessionGeneration,
            _: &str,
        ) -> Result<ControlConfirmation, RemoteError> {
            Ok(ControlConfirmation::Uncertain {
                reason: "unused".to_owned(),
            })
        }
        async fn release(
            &self,
            _: &SessionId,
            _: SessionGeneration,
        ) -> Result<ControlConfirmation, RemoteError> {
            Ok(ControlConfirmation::Uncertain {
                reason: "unused".to_owned(),
            })
        }
    }

    let stub = ReadonlyOnlyStub;
    let ctx = ActionExecutionContext {
        action_id: ActionId::new("act-1").expect("id"),
        idempotency_key: IdempotencyKey::new("idem-1").expect("id"),
        target_device_id: DeviceId::new("dev-1").expect("id"),
        session_id: SessionId::new("sess-1").expect("id"),
        session_generation: SessionGeneration::new(1),
    };

    let ro = stub
        .execute_authorized(
            ctx.clone(),
            RemoteActionRequest {
                kind: ActionKind::ReadOnly,
                tool_name: "list_services".to_owned(),
                arguments: json!({}),
                timeout_ms: None,
            },
            None,
        )
        .await
        .expect("默认 execute_authorized 必须兼容只读动作");
    assert_eq!(ro.output["tool"], "list_services");

    let write_err = stub
        .execute_authorized(
            ctx.clone(),
            RemoteActionRequest {
                kind: ActionKind::WriteBackground,
                tool_name: "control_service".to_owned(),
                arguments: json!({}),
                timeout_ms: None,
            },
            None,
        )
        .await
        .expect_err("默认 execute_authorized 对写操作必须 fail-closed");
    assert!(matches!(write_err, RemoteError::PermissionDenied(_)));

    let gui_err = stub
        .execute_authorized(
            ctx,
            RemoteActionRequest {
                kind: ActionKind::GuiInput,
                tool_name: "type_text".to_owned(),
                arguments: json!({}),
                timeout_ms: None,
            },
            None,
        )
        .await
        .expect_err("默认 execute_authorized 对 GUI 输入必须 fail-closed");
    assert!(matches!(gui_err, RemoteError::PermissionDenied(_)));
}
