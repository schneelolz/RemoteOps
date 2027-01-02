//! 远端按需配对、两阶段原子提交执行、崩溃恢复与人机并行防呆子模块。

use crate::action::{ActionKind, ActionRecord, ActionStatus};
use crate::approval::{ApprovalRecord, ApprovalValidationContext, ExecutionGrant};
use crate::checkpoint::VerifiedFact;
use crate::engine::events::{
    ActionStateChangedPayload, EVENT_ACTION_PLANNED, EVENT_ACTION_STATE_CHANGED,
    EVENT_APPROVAL_CONSUMED, EVENT_REMOTE_SESSION_CHANGED, EVENT_STATUS_CHANGED, EVENT_TOOL_RESULT,
    PlannedActionPayload, StatusChangedPayload, ToolResultPayload, next_event,
};
use crate::engine::types::{
    EngineError, StepOutcome, TOOL_REMOTE_ACTION, compute_action_fingerprint,
};
use crate::engine::{
    AutopilotEngine, LoadedTicketState, PairOutcome, RemoteActionToolArgs, elapsed_ms_between,
    lock_mutex, remote_error_signature, remove_pending_snapshot, upsert_pending_snapshot,
};
use crate::ids::{ActionId, DeviceId, IdempotencyKey, SessionGeneration, SessionId};
use crate::policy::{
    ActionPolicyInput, EffectivePolicy, PolicyDecision, PolicyDenyReason,
    evaluate_action_permission,
};
use crate::ports::{
    ActionExecutionContext, ControlConfirmation, NotificationEvent, NotificationSeverity,
    RemoteActionRequest, RemoteActionResult, RemoteError, ToolCallRequest, ToolCallResponse,
};
use crate::state::{ReleaseOutcome, RemoteSessionStatus, TicketStatus, WaitingReason};
use chrono::{DateTime, Utc};
use serde_json::json;

enum ApprovalGateResult {
    Proceed(Option<ApprovalRecord>),
    PausedOrProgressed(StepOutcome),
}

enum InteractionGuardResult {
    Proceed,
    Blocked(StepOutcome),
}

struct ActiveSessionHandle {
    session_id: SessionId,
    session_generation: SessionGeneration,
    target_device_id: DeviceId,
}

impl AutopilotEngine {
    pub(super) async fn recover_lingering_executing_actions(
        &self,
        loaded: &mut LoadedTicketState,
    ) -> Result<Option<StepOutcome>, EngineError> {
        let now = self.clock.now();
        let (recovered_writes, updated_actions) = collect_lingering_executing(loaded, now)?;
        if updated_actions.is_empty() && recovered_writes.is_empty() {
            return Ok(None);
        }

        let mut seq = loaded.ticket.last_event_seq;
        let mut events = Vec::new();
        for action in &updated_actions {
            events.push(next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_ACTION_STATE_CHANGED,
                &ActionStateChangedPayload {
                    action_id: action.action_id.clone(),
                    from: Some(ActionStatus::Executing),
                    to: action.status,
                    reason: "crash_recovery_from_executing".to_owned(),
                    reconciled_by_action_id: None,
                },
                now,
            )?);
            let call_id = loaded
                .projection
                .planned_actions
                .get(&action.action_id)
                .map_or_else(|| action.action_id.to_string(), |p| p.call_id.clone());
            events.push(next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_TOOL_RESULT,
                &ToolResultPayload {
                    response: ToolCallResponse {
                        call_id,
                        name: TOOL_REMOTE_ACTION.to_owned(),
                        output: json!({
                            "status": action.status,
                            "action_id": action.action_id,
                            "requires_readonly_reconciliation": action.requires_readonly_reconciliation(),
                            "reason": "执行中断崩溃恢复：结果未知，禁止自动重放，写操作前须先只读核对",
                        }),
                        is_error: true,
                    },
                    attachments: Vec::new(),
                },
                now,
            )?);
        }

        let commit = self
            .commit_step_simple(
                loaded,
                None,
                None,
                events,
                updated_actions,
                Vec::new(),
                seq,
                now,
            )
            .await?;

        Ok(Some(StepOutcome::RecoveredUnknownActions {
            action_ids: recovered_writes,
            revision: commit.new_revision,
        }))
    }

    pub(super) async fn recover_remote_session_after_restart(
        &self,
        loaded: &mut LoadedTicketState,
    ) -> Result<bool, EngineError> {
        let current_status = loaded.ticket.remote_session.status;
        if !matches!(
            current_status,
            RemoteSessionStatus::Active
                | RemoteSessionStatus::Releasing
                | RemoteSessionStatus::Pairing
        ) {
            return Ok(false);
        }

        let now = self.clock.now();
        let mut updated_session = loaded.ticket.remote_session.clone();
        let recovery_reason = match current_status {
            RemoteSessionStatus::Active | RemoteSessionStatus::Releasing => {
                self.recover_active_or_releasing_session(
                    &mut updated_session,
                    &mut loaded.checkpoint,
                    current_status,
                    now,
                )
                .await?
            }
            RemoteSessionStatus::Pairing => {
                recover_interrupted_pairing(&mut updated_session, &mut loaded.checkpoint, now)?
            }
            RemoteSessionStatus::None | RemoteSessionStatus::Uncertain => return Ok(false),
        };

        // 无论收敛为 None 还是 Uncertain，均保留 checkpoint.target_device_id，防止后续换码续跑连错机器。
        let mut seq = loaded.ticket.last_event_seq;
        let event = next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_REMOTE_SESSION_CHANGED,
            &json!({
                "from_status": current_status,
                "status": updated_session.status,
                "session_id": updated_session.session_id,
                "generation": updated_session.generation,
                "target_device_id": updated_session.target_device_id,
                "release_outcome": updated_session.release_outcome,
                "reason": recovery_reason,
            }),
            now,
        )?;

        let _ = self
            .commit_step_simple(
                loaded,
                None,
                Some(updated_session),
                vec![event],
                Vec::new(),
                Vec::new(),
                seq,
                now,
            )
            .await?;

        Ok(true)
    }

    async fn recover_active_or_releasing_session(
        &self,
        updated_session: &mut crate::state::RemoteSessionRecord,
        checkpoint: &mut crate::checkpoint::Checkpoint,
        current_status: RemoteSessionStatus,
        now: DateTime<Utc>,
    ) -> Result<String, EngineError> {
        let Some(session_id) = updated_session.session_id.clone() else {
            let detail = "worker_restart_lost_in_memory_binding: missing_session_id".to_owned();
            updated_session.transition_status(RemoteSessionStatus::Uncertain)?;
            updated_session.released_at = Some(now);
            updated_session.release_outcome = Some(ReleaseOutcome::Uncertain {
                reason: detail.clone(),
            });
            return Ok(detail);
        };

        let generation = updated_session.generation;
        if current_status == RemoteSessionStatus::Active {
            updated_session.begin_release()?;
        }

        match self.remote.release(&session_id, generation).await {
            Ok(ControlConfirmation::Confirmed { confirmed_at, .. }) => {
                updated_session.finish_release(ReleaseOutcome::Confirmed, confirmed_at)?;
                checkpoint.session_id = None;
                checkpoint.session_generation = None;
                Ok("worker_restart_released_confirmed".to_owned())
            }
            Ok(ControlConfirmation::Uncertain { reason }) => {
                let detail = format!("worker_restart_lost_in_memory_binding: {reason}");
                updated_session.finish_release(
                    ReleaseOutcome::Uncertain {
                        reason: detail.clone(),
                    },
                    now,
                )?;
                Ok(detail)
            }
            Err(err) => {
                let detail = format!("worker_restart_lost_in_memory_binding: {err}");
                updated_session.finish_release(
                    ReleaseOutcome::Uncertain {
                        reason: detail.clone(),
                    },
                    now,
                )?;
                Ok(detail)
            }
        }
    }

    pub(super) async fn handle_remote_action_tool(
        &self,
        loaded: &mut LoadedTicketState,
        policy: &EffectivePolicy,
        tool_call: ToolCallRequest,
    ) -> Result<StepOutcome, EngineError> {
        let args: RemoteActionToolArgs = serde_json::from_value(tool_call.arguments)
            .map_err(|e| EngineError::Serialization(e.to_string()))?;

        let decision = evaluate_action_permission(
            policy,
            &ActionPolicyInput {
                action_kind: args.kind,
                command_name: &args.tool_name,
                requires_external_data_egress: args.requires_external_data_egress,
                has_unreconciled_unknown_write: loaded.checkpoint.has_unreconciled_unknown_write(),
            },
            None,
        );

        let now = self.clock.now();
        match decision {
            PolicyDecision::Deny(deny_reason) => {
                return self
                    .commit_denied_tool_result(
                        loaded,
                        tool_call.call_id,
                        json!({
                            "status": "denied",
                            "reason": format!("{deny_reason:?}"),
                            "tool_name": args.tool_name,
                        }),
                        format!("策略拒绝远端动作 {}：{deny_reason:?}", args.tool_name),
                        now,
                    )
                    .await;
            }
            PolicyDecision::RequireReadonlyReconciliation => {
                return self
                    .commit_denied_tool_result(
                        loaded,
                        tool_call.call_id,
                        json!({
                            "status": "blocked_require_readonly_reconciliation",
                            "tool_name": args.tool_name,
                            "reason": "存在未核对的 Unknown 写操作，禁止继续写操作或 GUI 输入，请先执行 ReadOnly 核对动作并收敛",
                        }),
                        "存在未核对 Unknown 写动作，已拦截新写操作并要求先执行只读核对".to_owned(),
                        now,
                    )
                    .await;
            }
            PolicyDecision::Allow | PolicyDecision::RequireApproval => {}
        }

        let action_id = self
            .persist_planned_remote_action(loaded, tool_call.call_id, args, now)
            .await?;
        self.execute_pending_action(loaded, policy, &action_id)
            .await
    }

    async fn commit_denied_tool_result(
        &self,
        loaded: &mut LoadedTicketState,
        call_id: String,
        output: serde_json::Value,
        summary: String,
        now: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        let mut seq = loaded.ticket.last_event_seq;
        let event = next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_TOOL_RESULT,
            &ToolResultPayload {
                response: ToolCallResponse {
                    call_id,
                    name: TOOL_REMOTE_ACTION.to_owned(),
                    output,
                    is_error: true,
                },
                attachments: Vec::new(),
            },
            now,
        )?;
        let commit = self
            .commit_step_simple(
                loaded,
                None,
                None,
                vec![event],
                Vec::new(),
                Vec::new(),
                seq,
                now,
            )
            .await?;
        Ok(StepOutcome::Progressed {
            revision: commit.new_revision,
            summary,
            notification_error: None,
        })
    }

    async fn persist_planned_remote_action(
        &self,
        loaded: &mut LoadedTicketState,
        call_id: String,
        args: RemoteActionToolArgs,
        now: DateTime<Utc>,
    ) -> Result<ActionId, EngineError> {
        let action_id = ActionId::generate();
        let fingerprint = compute_action_fingerprint(args.kind, &args.tool_name, &args.arguments);
        let remote_request = RemoteActionRequest {
            kind: args.kind,
            tool_name: args.tool_name.clone(),
            arguments: args.arguments,
            timeout_ms: args.timeout_ms,
        };
        let planned_payload = PlannedActionPayload {
            action_id: action_id.clone(),
            call_id,
            summary: args.summary.clone(),
            requires_external_data_egress: args.requires_external_data_egress,
            remote_request,
        };
        let action = ActionRecord {
            action_id: action_id.clone(),
            idempotency_key: IdempotencyKey::generate(),
            kind: args.kind,
            status: ActionStatus::Planned,
            tool_name: args.tool_name,
            summary: args.summary,
            fingerprint,
            session_id: None,
            session_generation: None,
            approval_id: None,
            created_at: now,
            updated_at: now,
            reconciled_by_action_id: None,
        };

        let mut seq = loaded.ticket.last_event_seq;
        let plan_event = next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_ACTION_PLANNED,
            &planned_payload,
            now,
        )?;
        upsert_pending_snapshot(&mut loaded.checkpoint, &action);
        loaded
            .projection
            .planned_actions
            .insert(action_id.clone(), planned_payload);
        loaded.actions.push(action.clone());

        let _ = self
            .commit_step_simple(
                loaded,
                None,
                None,
                vec![plan_event],
                vec![action],
                Vec::new(),
                seq,
                now,
            )
            .await?;
        Ok(action_id)
    }

    pub(super) async fn execute_pending_action(
        &self,
        loaded: &mut LoadedTicketState,
        policy: &EffectivePolicy,
        action_id: &ActionId,
    ) -> Result<StepOutcome, EngineError> {
        let mut action = loaded
            .actions
            .iter()
            .find(|a| &a.action_id == action_id)
            .cloned()
            .ok_or_else(|| EngineError::ActionNotFound(action_id.clone()))?;
        let planned = loaded
            .projection
            .planned_actions
            .get(action_id)
            .cloned()
            .ok_or_else(|| {
                EngineError::InvalidOperation(format!("缺少动作 {action_id} 的规划载荷"))
            })?;

        match self.ensure_remote_session_active(loaded).await? {
            PairOutcome::Ready => {}
            PairOutcome::NeedAccessCode { reason } => {
                return self
                    .pause_ticket(
                        loaded,
                        WaitingReason::NeedAccessCode,
                        &reason,
                        &format!("需要有效的远端接入控制码才能执行远端动作（{reason}）"),
                    )
                    .await;
            }
        }

        let session = extract_active_session(loaded)?;
        let now = self.clock.now();

        let consumed_approval = match self
            .check_or_request_approval(loaded, policy, &mut action, &planned, &session, now)
            .await?
        {
            ApprovalGateResult::Proceed(consumed) => consumed,
            ApprovalGateResult::PausedOrProgressed(outcome) => return Ok(outcome),
        };

        if let InteractionGuardResult::Blocked(outcome) = self
            .check_interaction_guard(loaded, &mut action, &planned, &session, now)
            .await?
        {
            return Ok(outcome);
        }

        self.phase1_commit_executing(
            loaded,
            &mut action,
            &session,
            consumed_approval.as_ref(),
            now,
        )
        .await?;
        self.phase2_execute_and_converge(loaded, action, planned, session, consumed_approval)
            .await
    }

    async fn check_or_request_approval(
        &self,
        loaded: &mut LoadedTicketState,
        policy: &EffectivePolicy,
        action: &mut ActionRecord,
        planned: &PlannedActionPayload,
        session: &ActiveSessionHandle,
        now: DateTime<Utc>,
    ) -> Result<ApprovalGateResult, EngineError> {
        if action.status == ActionStatus::Approved {
            return self
                .validate_and_consume_approved(loaded, policy, action, planned, session, now)
                .await;
        }

        let decision = evaluate_action_permission(
            policy,
            &ActionPolicyInput {
                action_kind: action.kind,
                command_name: &action.tool_name,
                requires_external_data_egress: planned.requires_external_data_egress,
                has_unreconciled_unknown_write: loaded.checkpoint.has_unreconciled_unknown_write(),
            },
            None,
        );

        match decision {
            PolicyDecision::Allow => Ok(ApprovalGateResult::Proceed(None)),
            PolicyDecision::RequireApproval => {
                let outcome = self
                    .pause_for_action_approval(loaded, action, session, now)
                    .await?;
                Ok(ApprovalGateResult::PausedOrProgressed(outcome))
            }
            PolicyDecision::RequireReadonlyReconciliation | PolicyDecision::Deny(_) => {
                action.transition_status(ActionStatus::Cancelled, now)?;
                remove_pending_snapshot(&mut loaded.checkpoint, &action.action_id);
                let mut seq = loaded.ticket.last_event_seq;
                let event = next_event(
                    &loaded.ticket.ticket_id,
                    &loaded.ticket.active_run_id,
                    &mut seq,
                    EVENT_TOOL_RESULT,
                    &ToolResultPayload {
                        response: ToolCallResponse {
                            call_id: planned.call_id.clone(),
                            name: TOOL_REMOTE_ACTION.to_owned(),
                            output: json!({
                                "status": "denied",
                                "decision": format!("{decision:?}"),
                            }),
                            is_error: true,
                        },
                        attachments: Vec::new(),
                    },
                    now,
                )?;
                let commit = self
                    .commit_step_simple(
                        loaded,
                        None,
                        None,
                        vec![event],
                        vec![action.clone()],
                        Vec::new(),
                        seq,
                        now,
                    )
                    .await?;
                Ok(ApprovalGateResult::PausedOrProgressed(
                    StepOutcome::Progressed {
                        revision: commit.new_revision,
                        summary: format!("策略阻止待执行动作：{decision:?}"),
                        notification_error: None,
                    },
                ))
            }
        }
    }

    async fn load_approval_with_external_ref(
        &self,
        approval_id: &crate::ids::ApprovalId,
    ) -> Result<ApprovalRecord, EngineError> {
        let mut approval = self
            .store
            .load_approval(approval_id)
            .await?
            .ok_or_else(|| {
                EngineError::InvalidOperation(format!("未找到审批记录：{approval_id}"))
            })?;
        if approval.external_ref.is_none()
            && let Some(in_memory_ref) = lock_mutex(&self.approval_external_refs).get(approval_id)
        {
            approval.external_ref = Some(in_memory_ref.as_str().to_owned());
        }
        Ok(approval)
    }

    async fn validate_and_consume_approved(
        &self,
        loaded: &mut LoadedTicketState,
        policy: &EffectivePolicy,
        action: &mut ActionRecord,
        planned: &PlannedActionPayload,
        session: &ActiveSessionHandle,
        now: DateTime<Utc>,
    ) -> Result<ApprovalGateResult, EngineError> {
        let approval_id = action.approval_id.clone().ok_or_else(|| {
            EngineError::InvalidOperation("已批准动作缺少 approval_id".to_owned())
        })?;
        let approval = self.load_approval_with_external_ref(&approval_id).await?;

        let actual_fingerprint = compute_action_fingerprint(
            planned.remote_request.kind,
            &planned.remote_request.tool_name,
            &planned.remote_request.arguments,
        );
        let validation_ctx = ApprovalValidationContext {
            action_id: action.action_id.clone(),
            idempotency_key: action.idempotency_key.clone(),
            session_id: session.session_id.clone(),
            session_generation: session.session_generation,
            action_fingerprint: actual_fingerprint,
            now,
        };
        let policy_input = ActionPolicyInput {
            action_kind: action.kind,
            command_name: &action.tool_name,
            requires_external_data_egress: planned.requires_external_data_egress,
            has_unreconciled_unknown_write: loaded.checkpoint.has_unreconciled_unknown_write(),
        };

        // 执行前再次过策略门禁（含 Unknown 写操作核对门禁），仅 Allow 时才消费审批。
        let decision =
            evaluate_action_permission(policy, &policy_input, Some((&approval, &validation_ctx)));
        match decision {
            PolicyDecision::Allow => {
                let consumed = approval.consume(&validation_ctx)?;
                Ok(ApprovalGateResult::Proceed(Some(consumed)))
            }
            PolicyDecision::Deny(PolicyDenyReason::InvalidApproval(err)) => {
                lock_mutex(&self.approval_external_refs).remove(&approval_id);
                self.cancel_blocked_approved_action(
                    loaded,
                    action,
                    &planned.call_id,
                    json!({ "status": "approval_invalid", "reason": err.to_string() }),
                    now,
                )
                .await?;
                Err(EngineError::InvalidApproval(err))
            }
            PolicyDecision::RequireReadonlyReconciliation => {
                let commit = self
                    .cancel_blocked_approved_action(
                        loaded,
                        action,
                        &planned.call_id,
                        json!({
                            "status": "blocked_require_readonly_reconciliation",
                            "tool_name": action.tool_name,
                            "reason": "存在未核对的 Unknown 写操作，已拦截已批准写动作且未消费其审批，请先执行 ReadOnly 核对动作并收敛",
                        }),
                        now,
                    )
                    .await?;
                Ok(ApprovalGateResult::PausedOrProgressed(
                    StepOutcome::Progressed {
                        revision: commit.new_revision,
                        summary: "存在未核对 Unknown 写动作，已拦截已批准写操作且未消费审批"
                            .to_owned(),
                        notification_error: None,
                    },
                ))
            }
            PolicyDecision::Deny(reason) => {
                let commit = self
                    .cancel_blocked_approved_action(
                        loaded,
                        action,
                        &planned.call_id,
                        json!({
                            "status": "denied",
                            "reason": format!("{reason:?}"),
                            "tool_name": action.tool_name,
                        }),
                        now,
                    )
                    .await?;
                Ok(ApprovalGateResult::PausedOrProgressed(
                    StepOutcome::Progressed {
                        revision: commit.new_revision,
                        summary: format!("策略在执行前拒绝已批准动作（未消费审批）：{reason:?}"),
                        notification_error: None,
                    },
                ))
            }
            PolicyDecision::RequireApproval => Err(EngineError::InvalidOperation(
                "已批准动作在策略复核阶段意外返回 RequireApproval".to_owned(),
            )),
        }
    }

    async fn cancel_blocked_approved_action(
        &self,
        loaded: &mut LoadedTicketState,
        action: &mut ActionRecord,
        call_id: &str,
        output: serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<crate::ports::CommitStepResult, EngineError> {
        action.transition_status(ActionStatus::Cancelled, now)?;
        remove_pending_snapshot(&mut loaded.checkpoint, &action.action_id);
        let mut seq = loaded.ticket.last_event_seq;
        let event = next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_TOOL_RESULT,
            &ToolResultPayload {
                response: ToolCallResponse {
                    call_id: call_id.to_owned(),
                    name: TOOL_REMOTE_ACTION.to_owned(),
                    output,
                    is_error: true,
                },
                attachments: Vec::new(),
            },
            now,
        )?;
        self.commit_step_simple(
            loaded,
            None,
            None,
            vec![event],
            vec![action.clone()],
            Vec::new(),
            seq,
            now,
        )
        .await
    }

    async fn pause_for_action_approval(
        &self,
        loaded: &mut LoadedTicketState,
        action: &mut ActionRecord,
        session: &ActiveSessionHandle,
        now: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        action.transition_status(ActionStatus::PendingApproval, now)?;
        action.session_id = Some(session.session_id.clone());
        action.session_generation = Some(session.session_generation);
        upsert_pending_snapshot(&mut loaded.checkpoint, action);

        let next_status = loaded
            .ticket
            .status
            .transition_to(TicketStatus::Waiting(WaitingReason::NeedApproval))?;
        let mut seq = loaded.ticket.last_event_seq;
        let events = vec![
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_ACTION_STATE_CHANGED,
                &ActionStateChangedPayload {
                    action_id: action.action_id.clone(),
                    from: Some(ActionStatus::Planned),
                    to: ActionStatus::PendingApproval,
                    reason: "policy_requires_approval".to_owned(),
                    reconciled_by_action_id: None,
                },
                now,
            )?,
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_STATUS_CHANGED,
                &StatusChangedPayload {
                    from: loaded.ticket.status,
                    to: next_status,
                    reason: "approval_required".to_owned(),
                },
                now,
            )?,
        ];

        let commit = self
            .commit_step_simple(
                loaded,
                Some(next_status),
                None,
                events,
                vec![action.clone()],
                Vec::new(),
                seq,
                now,
            )
            .await?;
        let detail = format!(
            "动作 {}（{}）需要人工一次性审批后方可执行",
            action.action_id, action.tool_name
        );
        let notification_error = self
            .notify_best_effort(NotificationEvent {
                ticket_id: loaded.ticket.ticket_id.clone(),
                run_id: loaded.ticket.active_run_id.clone(),
                severity: NotificationSeverity::ActionRequired,
                title: "写操作等待审批".to_owned(),
                message: detail.clone(),
                waiting_reason: Some(WaitingReason::NeedApproval),
                occurred_at: now,
            })
            .await;

        Ok(StepOutcome::Waiting {
            reason: WaitingReason::NeedApproval,
            revision: commit.new_revision,
            detail,
            notification_error,
        })
    }

    async fn check_interaction_guard(
        &self,
        loaded: &mut LoadedTicketState,
        action: &mut ActionRecord,
        planned: &PlannedActionPayload,
        session: &ActiveSessionHandle,
        now: DateTime<Utc>,
    ) -> Result<InteractionGuardResult, EngineError> {
        let interaction = match self
            .remote
            .interaction_state(&session.session_id, session.session_generation)
            .await
        {
            Ok(state) => state,
            Err(RemoteError::SessionReplaced | RemoteError::GenerationMismatch { .. }) => {
                let outcome = self
                    .handle_session_invalidated(loaded, None, "session_invalidated_before_execute")
                    .await?;
                return Ok(InteractionGuardResult::Blocked(outcome));
            }
            Err(other) => return Err(EngineError::Remote(other)),
        };

        if action.kind == ActionKind::GuiInput && interaction.gui_human_active {
            let outcome = self
                .yield_gui_to_human(loaded, action, &planned.call_id, now)
                .await?;
            return Ok(InteractionGuardResult::Blocked(outcome));
        }

        if action.kind == ActionKind::WriteBackground
            && let Some(drift) = interaction.external_state_drift
        {
            let outcome = self
                .abort_write_on_drift(loaded, action, &planned.call_id, drift, now)
                .await?;
            return Ok(InteractionGuardResult::Blocked(outcome));
        }

        Ok(InteractionGuardResult::Proceed)
    }

    async fn yield_gui_to_human(
        &self,
        loaded: &mut LoadedTicketState,
        action: &mut ActionRecord,
        call_id: &str,
        now: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        action.transition_status(ActionStatus::Cancelled, now)?;
        remove_pending_snapshot(&mut loaded.checkpoint, &action.action_id);
        let next_status = loaded
            .ticket
            .status
            .transition_to(TicketStatus::Waiting(WaitingReason::HumanTakeover))?;
        let mut seq = loaded.ticket.last_event_seq;
        let events = vec![
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_TOOL_RESULT,
                &ToolResultPayload {
                    response: ToolCallResponse {
                        call_id: call_id.to_owned(),
                        name: TOOL_REMOTE_ACTION.to_owned(),
                        output: json!({
                            "status": "yielded_to_human_gui",
                            "reason": "检测到现场人工正在操作 GUI，已主动让权暂停，不抢占鼠标键盘",
                        }),
                        is_error: true,
                    },
                    attachments: Vec::new(),
                },
                now,
            )?,
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_STATUS_CHANGED,
                &StatusChangedPayload {
                    from: loaded.ticket.status,
                    to: next_status,
                    reason: "gui_human_active_yield".to_owned(),
                },
                now,
            )?,
        ];
        let commit = self
            .commit_step_simple(
                loaded,
                Some(next_status),
                None,
                events,
                vec![action.clone()],
                Vec::new(),
                seq,
                now,
            )
            .await?;
        let detail = "检测到现场人工活跃 GUI 操作，已主动让权并切入人工接管等待态".to_owned();
        let notification_error = self
            .notify_best_effort(NotificationEvent {
                ticket_id: loaded.ticket.ticket_id.clone(),
                run_id: loaded.ticket.active_run_id.clone(),
                severity: NotificationSeverity::ActionRequired,
                title: "检测到人工操作，GUI 输入已让权".to_owned(),
                message: detail.clone(),
                waiting_reason: Some(WaitingReason::HumanTakeover),
                occurred_at: now,
            })
            .await;

        Ok(StepOutcome::Waiting {
            reason: WaitingReason::HumanTakeover,
            revision: commit.new_revision,
            detail,
            notification_error,
        })
    }

    async fn abort_write_on_drift(
        &self,
        loaded: &mut LoadedTicketState,
        action: &mut ActionRecord,
        call_id: &str,
        drift: String,
        now: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        action.transition_status(ActionStatus::Cancelled, now)?;
        remove_pending_snapshot(&mut loaded.checkpoint, &action.action_id);
        let mut seq = loaded.ticket.last_event_seq;
        let event = next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_TOOL_RESULT,
            &ToolResultPayload {
                response: ToolCallResponse {
                    call_id: call_id.to_owned(),
                    name: TOOL_REMOTE_ACTION.to_owned(),
                    output: json!({
                        "status": "aborted_due_to_external_state_drift",
                        "drift": drift,
                        "reason": "检测到外部状态漂移，已中止过期后台写操作，请先重新核对现场状态",
                    }),
                    is_error: true,
                },
                attachments: Vec::new(),
            },
            now,
        )?;
        let commit = self
            .commit_step_simple(
                loaded,
                None,
                None,
                vec![event],
                vec![action.clone()],
                Vec::new(),
                seq,
                now,
            )
            .await?;
        Ok(StepOutcome::Progressed {
            revision: commit.new_revision,
            summary: format!("写前检测到外部状态漂移，已中止后台写操作：{drift}"),
            notification_error: None,
        })
    }

    async fn phase1_commit_executing(
        &self,
        loaded: &mut LoadedTicketState,
        action: &mut ActionRecord,
        session: &ActiveSessionHandle,
        consumed_approval: Option<&ApprovalRecord>,
        now: DateTime<Utc>,
    ) -> Result<(), EngineError> {
        let prev_status = action.status;
        action.transition_status(ActionStatus::Executing, now)?;
        action.session_id = Some(session.session_id.clone());
        action.session_generation = Some(session.session_generation);
        upsert_pending_snapshot(&mut loaded.checkpoint, action);

        let mut seq = loaded.ticket.last_event_seq;
        let mut phase1_events = vec![next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_ACTION_STATE_CHANGED,
            &ActionStateChangedPayload {
                action_id: action.action_id.clone(),
                from: Some(prev_status),
                to: ActionStatus::Executing,
                reason: "phase1_commit_before_execute".to_owned(),
                reconciled_by_action_id: None,
            },
            now,
        )?];

        let mut approvals_to_commit = Vec::new();
        if let Some(consumed) = consumed_approval {
            phase1_events.push(next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_APPROVAL_CONSUMED,
                &json!({
                    "approval_id": consumed.approval_id,
                    "action_id": consumed.action_id,
                    "consumed_at": consumed.consumed_at,
                }),
                now,
            )?);
            // 落盘消费后的审批记录严禁携带外部审批引用明文。
            let mut sanitized_consumed = consumed.clone();
            sanitized_consumed.external_ref = None;
            approvals_to_commit.push(sanitized_consumed);
        }

        let _ = self
            .commit_step_simple(
                loaded,
                None,
                None,
                phase1_events,
                vec![action.clone()],
                approvals_to_commit,
                seq,
                now,
            )
            .await?;
        if let Some(consumed) = consumed_approval {
            lock_mutex(&self.approval_external_refs).remove(&consumed.approval_id);
        }
        Ok(())
    }

    async fn phase2_execute_and_converge(
        &self,
        loaded: &mut LoadedTicketState,
        action: ActionRecord,
        planned: PlannedActionPayload,
        session: ActiveSessionHandle,
        consumed_approval: Option<ApprovalRecord>,
    ) -> Result<StepOutcome, EngineError> {
        let exec_ctx = ActionExecutionContext {
            action_id: action.action_id.clone(),
            idempotency_key: action.idempotency_key.clone(),
            target_device_id: session.target_device_id,
            session_id: session.session_id,
            session_generation: session.session_generation,
        };
        let exec_start = self.clock.now();
        let exec_res = if planned.remote_request.kind == ActionKind::ReadOnly {
            self.remote
                .execute_authorized(exec_ctx, planned.remote_request, None)
                .await
        } else if let Some(consumed) = consumed_approval {
            match build_verified_execution_grant(
                &consumed,
                &planned.remote_request,
                &exec_ctx,
                exec_start,
            ) {
                Ok(grant) => {
                    self.remote
                        .execute_authorized(exec_ctx, planned.remote_request, Some(grant))
                        .await
                }
                Err(err) => Err(err),
            }
        } else {
            self.remote
                .execute_authorized(exec_ctx, planned.remote_request, None)
                .await
        };
        let exec_end = self.clock.now();
        let elapsed = elapsed_ms_between(exec_start, exec_end);
        loaded.checkpoint.budget_spent.round_elapsed_ms = loaded
            .checkpoint
            .budget_spent
            .round_elapsed_ms
            .saturating_add(elapsed);
        loaded.checkpoint.budget_spent.total_elapsed_ms = loaded
            .checkpoint
            .budget_spent
            .total_elapsed_ms
            .saturating_add(elapsed);

        match exec_res {
            Ok(result) => {
                self.finish_remote_action_success(loaded, action, planned.call_id, result, exec_end)
                    .await
            }
            Err(RemoteError::TimeoutOutcomeUnknown { reason }) => {
                self.finish_remote_action_timeout(loaded, action, planned.call_id, reason, exec_end)
                    .await
            }
            Err(RemoteError::SessionReplaced) => {
                self.handle_session_invalidated(
                    loaded,
                    Some((action, planned.call_id)),
                    "remote_session_replaced",
                )
                .await
            }
            Err(RemoteError::GenerationMismatch { .. }) => {
                self.handle_session_invalidated(
                    loaded,
                    Some((action, planned.call_id)),
                    "remote_generation_mismatch",
                )
                .await
            }
            Err(other_err) => {
                self.finish_remote_action_failure(
                    loaded,
                    action,
                    planned.call_id,
                    &other_err,
                    exec_end,
                )
                .await
            }
        }
    }

    async fn finish_remote_action_success(
        &self,
        loaded: &mut LoadedTicketState,
        mut action: ActionRecord,
        call_id: String,
        result: RemoteActionResult,
        exec_end: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        action.transition_status(ActionStatus::Succeeded, exec_end)?;
        remove_pending_snapshot(&mut loaded.checkpoint, &action.action_id);
        loaded.checkpoint.budget_spent =
            crate::circuit_breaker::record_error_observation(&loaded.checkpoint.budget_spent, None);

        if !result.summary.is_empty() {
            loaded.checkpoint.verified_facts.push(VerifiedFact {
                fact_id: format!("action-{}", action.action_id),
                summary: result.summary.clone(),
                source_action_id: Some(action.action_id.clone()),
                observed_at: exec_end,
            });
        }

        let mut seq = loaded.ticket.last_event_seq;
        let events = vec![
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_ACTION_STATE_CHANGED,
                &ActionStateChangedPayload {
                    action_id: action.action_id.clone(),
                    from: Some(ActionStatus::Executing),
                    to: ActionStatus::Succeeded,
                    reason: result.summary.clone(),
                    reconciled_by_action_id: None,
                },
                exec_end,
            )?,
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_TOOL_RESULT,
                &ToolResultPayload {
                    response: ToolCallResponse {
                        call_id,
                        name: TOOL_REMOTE_ACTION.to_owned(),
                        output: json!({
                            "status": "succeeded",
                            "action_id": action.action_id,
                            "summary": result.summary,
                            "output": result.output,
                        }),
                        is_error: false,
                    },
                    attachments: result.attachments,
                },
                exec_end,
            )?,
        ];
        let commit = self
            .commit_step_simple(
                loaded,
                None,
                None,
                events,
                vec![action],
                Vec::new(),
                seq,
                exec_end,
            )
            .await?;

        Ok(StepOutcome::Progressed {
            revision: commit.new_revision,
            summary: format!("远端动作执行成功：{}", result.summary),
            notification_error: None,
        })
    }

    async fn finish_remote_action_timeout(
        &self,
        loaded: &mut LoadedTicketState,
        mut action: ActionRecord,
        call_id: String,
        reason: String,
        exec_end: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        action.transition_status(ActionStatus::Unknown, exec_end)?;
        if action.kind.is_mutating() {
            upsert_pending_snapshot(&mut loaded.checkpoint, &action);
        } else {
            remove_pending_snapshot(&mut loaded.checkpoint, &action.action_id);
        }
        loaded.checkpoint.budget_spent = crate::circuit_breaker::record_error_observation(
            &loaded.checkpoint.budget_spent,
            Some("remote_timeout_outcome_unknown"),
        );

        let mut seq = loaded.ticket.last_event_seq;
        let events = vec![
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_ACTION_STATE_CHANGED,
                &ActionStateChangedPayload {
                    action_id: action.action_id.clone(),
                    from: Some(ActionStatus::Executing),
                    to: ActionStatus::Unknown,
                    reason: reason.clone(),
                    reconciled_by_action_id: None,
                },
                exec_end,
            )?,
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_TOOL_RESULT,
                &ToolResultPayload {
                    response: ToolCallResponse {
                        call_id,
                        name: TOOL_REMOTE_ACTION.to_owned(),
                        output: json!({
                            "status": "unknown",
                            "action_id": action.action_id,
                            "requires_readonly_reconciliation": action.requires_readonly_reconciliation(),
                            "reason": reason,
                        }),
                        is_error: true,
                    },
                    attachments: Vec::new(),
                },
                exec_end,
            )?,
        ];
        let commit = self
            .commit_step_simple(
                loaded,
                None,
                None,
                events,
                vec![action],
                Vec::new(),
                seq,
                exec_end,
            )
            .await?;

        let current_budget = loaded.checkpoint.budget_spent.clone();
        if let Some(tripped) = self
            .apply_circuit_breaker_if_tripped(loaded, &current_budget)
            .await?
        {
            return Ok(tripped);
        }

        Ok(StepOutcome::Progressed {
            revision: commit.new_revision,
            summary: format!("远端动作超时结果未知，已标记 Unknown：{reason}"),
            notification_error: None,
        })
    }

    async fn finish_remote_action_failure(
        &self,
        loaded: &mut LoadedTicketState,
        mut action: ActionRecord,
        call_id: String,
        err: &RemoteError,
        exec_end: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        let sig = remote_error_signature(err);
        action.transition_status(ActionStatus::Failed, exec_end)?;
        remove_pending_snapshot(&mut loaded.checkpoint, &action.action_id);
        loaded.checkpoint.budget_spent = crate::circuit_breaker::record_error_observation(
            &loaded.checkpoint.budget_spent,
            Some(sig),
        );

        let mut seq = loaded.ticket.last_event_seq;
        let events = vec![
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_ACTION_STATE_CHANGED,
                &ActionStateChangedPayload {
                    action_id: action.action_id.clone(),
                    from: Some(ActionStatus::Executing),
                    to: ActionStatus::Failed,
                    reason: err.to_string(),
                    reconciled_by_action_id: None,
                },
                exec_end,
            )?,
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_TOOL_RESULT,
                &ToolResultPayload {
                    response: ToolCallResponse {
                        call_id,
                        name: TOOL_REMOTE_ACTION.to_owned(),
                        output: json!({
                            "status": "failed",
                            "action_id": action.action_id,
                            "error_signature": sig,
                            "reason": err.to_string(),
                        }),
                        is_error: true,
                    },
                    attachments: Vec::new(),
                },
                exec_end,
            )?,
        ];
        let commit = self
            .commit_step_simple(
                loaded,
                None,
                None,
                events,
                vec![action],
                Vec::new(),
                seq,
                exec_end,
            )
            .await?;

        let current_budget = loaded.checkpoint.budget_spent.clone();
        if let Some(tripped) = self
            .apply_circuit_breaker_if_tripped(loaded, &current_budget)
            .await?
        {
            return Ok(tripped);
        }

        Ok(StepOutcome::Progressed {
            revision: commit.new_revision,
            summary: format!("远端动作执行失败（{sig}）：{err}"),
            notification_error: None,
        })
    }

    pub(super) async fn handle_session_invalidated(
        &self,
        loaded: &mut LoadedTicketState,
        in_flight: Option<(ActionRecord, String)>,
        reason: &str,
    ) -> Result<StepOutcome, EngineError> {
        let now = self.clock.now();
        let mut updated_session = loaded.ticket.remote_session.clone();
        if updated_session.status != RemoteSessionStatus::None {
            updated_session.transition_status(RemoteSessionStatus::None)?;
            updated_session.session_id = None;
        }
        loaded.checkpoint.session_id = None;
        loaded.checkpoint.session_generation = None;

        let mut seq = loaded.ticket.last_event_seq;
        let mut events = vec![next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_REMOTE_SESSION_CHANGED,
            &json!({
                "status": updated_session.status,
                "target_device_id": updated_session.target_device_id,
                "reason": reason,
            }),
            now,
        )?];

        let mut actions_to_commit = Vec::new();
        if let Some((action, call_id)) = in_flight {
            let updated = converge_invalidated_action(
                loaded,
                action,
                call_id,
                reason,
                &mut seq,
                &mut events,
                now,
            )?;
            actions_to_commit.push(updated);
        }

        let next_status = loaded
            .ticket
            .status
            .transition_to(TicketStatus::Waiting(WaitingReason::NeedAccessCode))?;
        events.push(next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_STATUS_CHANGED,
            &StatusChangedPayload {
                from: loaded.ticket.status,
                to: next_status,
                reason: reason.to_owned(),
            },
            now,
        )?);

        let commit = self
            .commit_step_simple(
                loaded,
                Some(next_status),
                Some(updated_session),
                events,
                actions_to_commit,
                Vec::new(),
                seq,
                now,
            )
            .await?;

        let detail = format!("远端会话已失效（{reason}），请提供新的接入控制码以恢复连接");
        let notification_error = self
            .notify_best_effort(NotificationEvent {
                ticket_id: loaded.ticket.ticket_id.clone(),
                run_id: loaded.ticket.active_run_id.clone(),
                severity: NotificationSeverity::ActionRequired,
                title: "远端会话失效，需重新配对".to_owned(),
                message: detail.clone(),
                waiting_reason: Some(WaitingReason::NeedAccessCode),
                occurred_at: now,
            })
            .await;

        Ok(StepOutcome::Waiting {
            reason: WaitingReason::NeedAccessCode,
            revision: commit.new_revision,
            detail,
            notification_error,
        })
    }

    pub(super) async fn ensure_remote_session_active(
        &self,
        loaded: &mut LoadedTicketState,
    ) -> Result<PairOutcome, EngineError> {
        match loaded.ticket.remote_session.status {
            RemoteSessionStatus::Active => return Ok(PairOutcome::Ready),
            RemoteSessionStatus::Uncertain => {
                return Ok(PairOutcome::NeedAccessCode {
                    reason: "remote_session_uncertain".to_owned(),
                });
            }
            RemoteSessionStatus::None
            | RemoteSessionStatus::Pairing
            | RemoteSessionStatus::Releasing => {}
        }

        let expected_target = loaded
            .checkpoint
            .target_device_id
            .as_ref()
            .map(|id| id.as_str().to_owned());

        let Some(mut ephemeral) = lock_mutex(&self.access_codes).remove(&loaded.ticket.ticket_id)
        else {
            return Ok(PairOutcome::NeedAccessCode {
                reason: "missing_access_code".to_owned(),
            });
        };

        let outcome = self
            .run_pair_retry_loop(loaded, &mut ephemeral, expected_target.as_deref())
            .await?;
        lock_mutex(&self.access_codes).insert(loaded.ticket.ticket_id.clone(), ephemeral);
        Ok(outcome)
    }

    async fn run_pair_retry_loop(
        &self,
        loaded: &mut LoadedTicketState,
        ephemeral: &mut crate::credentials::EphemeralAccessCode,
        expected_target: Option<&str>,
    ) -> Result<PairOutcome, EngineError> {
        loop {
            let code_ref = match ephemeral.borrow_for_attempt(self.clock.now()) {
                Ok(code) => code,
                Err(err) => {
                    return Ok(PairOutcome::NeedAccessCode {
                        reason: format!("access_code_unavailable: {err}"),
                    });
                }
            };

            if let Err(err) = self.remote.validate_access_code(code_ref) {
                ephemeral.dispose();
                return Ok(PairOutcome::NeedAccessCode {
                    reason: format!("validate_access_code_failed: {err}"),
                });
            }

            match self.remote.pair(code_ref, expected_target).await {
                Ok(pair_res) => {
                    ephemeral.mark_paired_and_dispose();
                    self.commit_paired_session(loaded, pair_res).await?;
                    return Ok(PairOutcome::Ready);
                }
                Err(RemoteError::Transport(_)) => {
                    // 瞬时网络抖动：保留在 EphemeralAccessCode 重试预算与有效期内继续重试。
                }
                Err(err) => {
                    ephemeral.dispose();
                    return Ok(PairOutcome::NeedAccessCode {
                        reason: format!("{}: {err}", remote_error_signature(&err)),
                    });
                }
            }
        }
    }

    async fn commit_paired_session(
        &self,
        loaded: &mut LoadedTicketState,
        pair_res: crate::ports::PairResult,
    ) -> Result<(), EngineError> {
        let mut updated_session = loaded.ticket.remote_session.clone();
        if updated_session.status == RemoteSessionStatus::None {
            updated_session.begin_pairing()?;
        }
        updated_session.mark_active(
            pair_res.session_id.clone(),
            pair_res.session_generation,
            pair_res.target_device_id.clone(),
            pair_res.channel_kind.clone(),
            pair_res.connected_at,
        )?;

        loaded.checkpoint.target_device_id = Some(pair_res.target_device_id);
        loaded.checkpoint.session_id = Some(pair_res.session_id);
        loaded.checkpoint.session_generation = Some(pair_res.session_generation);

        let mut seq = loaded.ticket.last_event_seq;
        let event = next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_REMOTE_SESSION_CHANGED,
            &json!({
                "status": updated_session.status,
                "session_id": updated_session.session_id,
                "generation": updated_session.generation,
                "target_device_id": updated_session.target_device_id,
                "reason": "paired_on_demand",
            }),
            pair_res.connected_at,
        )?;

        let _ = self
            .commit_step_simple(
                loaded,
                None,
                Some(updated_session),
                vec![event],
                Vec::new(),
                Vec::new(),
                seq,
                pair_res.connected_at,
            )
            .await?;
        Ok(())
    }

    pub(super) async fn release_active_remote_session_on_close(
        &self,
        loaded: &mut LoadedTicketState,
        reason: &str,
        seq: &mut crate::ids::EventSeq,
        events: &mut Vec<crate::ports::TicketEvent>,
        now: DateTime<Utc>,
    ) -> Result<Option<crate::state::RemoteSessionRecord>, EngineError> {
        if loaded.ticket.remote_session.status != RemoteSessionStatus::Active {
            return Ok(None);
        }
        let Some(session_id) = loaded.ticket.remote_session.session_id.clone() else {
            return Ok(None);
        };
        let generation = loaded.ticket.remote_session.generation;

        let mut updated_session = loaded.ticket.remote_session.clone();
        updated_session.begin_release()?;
        let release_outcome = match self.remote.release(&session_id, generation).await {
            Ok(ControlConfirmation::Confirmed { confirmed_at, .. }) => {
                updated_session.finish_release(ReleaseOutcome::Confirmed, confirmed_at)?;
                loaded.checkpoint.session_id = None;
                loaded.checkpoint.session_generation = None;
                ReleaseOutcome::Confirmed
            }
            Ok(ControlConfirmation::Uncertain { reason: u_reason }) => {
                let outcome = ReleaseOutcome::Uncertain { reason: u_reason };
                updated_session.finish_release(outcome.clone(), now)?;
                outcome
            }
            Err(err) => {
                let outcome = ReleaseOutcome::Uncertain {
                    reason: err.to_string(),
                };
                updated_session.finish_release(outcome.clone(), now)?;
                outcome
            }
        };

        events.push(next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            seq,
            EVENT_REMOTE_SESSION_CHANGED,
            &json!({
                "status": updated_session.status,
                "session_id": updated_session.session_id,
                "generation": updated_session.generation,
                "target_device_id": updated_session.target_device_id,
                "release_outcome": release_outcome,
                "reason": reason,
            }),
            now,
        )?);

        Ok(Some(updated_session))
    }

    pub(super) async fn stop_and_release_remote_session(
        &self,
        updated_session: &mut crate::state::RemoteSessionRecord,
        checkpoint: &mut crate::checkpoint::Checkpoint,
        reason_text: &str,
        now: DateTime<Utc>,
    ) -> Result<
        (
            Option<ControlConfirmation>,
            Option<ControlConfirmation>,
            bool,
        ),
        EngineError,
    > {
        if !matches!(
            updated_session.status,
            RemoteSessionStatus::Active | RemoteSessionStatus::Uncertain
        ) {
            return Ok((None, None, false));
        }

        let Some(session_id) = updated_session.session_id.clone() else {
            return Ok((None, None, false));
        };
        let generation = updated_session.generation;

        let stop_res = match self
            .remote
            .emergency_stop(&session_id, generation, reason_text)
            .await
        {
            Ok(conf) => conf,
            Err(err) => ControlConfirmation::Uncertain {
                reason: err.to_string(),
            },
        };

        let rel_res = match self.remote.release(&session_id, generation).await {
            Ok(conf) => conf,
            Err(err) => ControlConfirmation::Uncertain {
                reason: err.to_string(),
            },
        };

        updated_session.begin_release()?;
        match (&stop_res, &rel_res) {
            (
                ControlConfirmation::Confirmed { .. },
                ControlConfirmation::Confirmed { confirmed_at, .. },
            ) => {
                updated_session.finish_release(ReleaseOutcome::Confirmed, *confirmed_at)?;
                checkpoint.session_id = None;
                checkpoint.session_generation = None;
            }
            (
                ControlConfirmation::Uncertain {
                    reason: stop_reason,
                },
                _,
            ) => {
                updated_session.finish_release(
                    ReleaseOutcome::Uncertain {
                        reason: format!("emergency_stop_uncertain: {stop_reason}"),
                    },
                    now,
                )?;
            }
            (_, ControlConfirmation::Uncertain { reason: rel_reason }) => {
                updated_session.finish_release(
                    ReleaseOutcome::Uncertain {
                        reason: format!("release_uncertain: {rel_reason}"),
                    },
                    now,
                )?;
            }
        }

        Ok((Some(stop_res), Some(rel_res), true))
    }
}

fn recover_interrupted_pairing(
    updated_session: &mut crate::state::RemoteSessionRecord,
    checkpoint: &mut crate::checkpoint::Checkpoint,
    now: DateTime<Utc>,
) -> Result<String, EngineError> {
    if updated_session.session_id.is_none() {
        updated_session.transition_status(RemoteSessionStatus::None)?;
        updated_session.released_at = Some(now);
        updated_session.release_outcome = None;
        checkpoint.session_id = None;
        checkpoint.session_generation = None;
        Ok("worker_restart_reset_interrupted_pairing".to_owned())
    } else {
        let detail =
            "worker_restart_lost_in_memory_binding: interrupted_pairing_with_session".to_owned();
        updated_session.transition_status(RemoteSessionStatus::Uncertain)?;
        updated_session.released_at = Some(now);
        updated_session.release_outcome = Some(ReleaseOutcome::Uncertain {
            reason: detail.clone(),
        });
        Ok(detail)
    }
}

pub(super) fn collect_lingering_executing(
    loaded: &mut LoadedTicketState,
    now: DateTime<Utc>,
) -> Result<(Vec<ActionId>, Vec<ActionRecord>), EngineError> {
    let mut recovered_writes = Vec::new();
    let mut updated_actions = Vec::new();

    for action in &mut loaded.actions {
        if action.status != ActionStatus::Executing {
            continue;
        }
        if action.kind.is_mutating() {
            action.transition_status(ActionStatus::Unknown, now)?;
            upsert_pending_snapshot(&mut loaded.checkpoint, action);
            recovered_writes.push(action.action_id.clone());
            updated_actions.push(action.clone());
        } else {
            action.transition_status(ActionStatus::Cancelled, now)?;
            remove_pending_snapshot(&mut loaded.checkpoint, &action.action_id);
            updated_actions.push(action.clone());
        }
    }

    for snap in &mut loaded.checkpoint.pending_actions {
        if snap.status == ActionStatus::Executing && snap.kind.is_mutating() {
            snap.status = ActionStatus::Unknown;
            snap.updated_at = now;
            if !recovered_writes.contains(&snap.action_id) {
                recovered_writes.push(snap.action_id.clone());
            }
        }
    }

    Ok((recovered_writes, updated_actions))
}

fn build_verified_execution_grant(
    consumed: &ApprovalRecord,
    request: &RemoteActionRequest,
    exec_ctx: &ActionExecutionContext,
    now: DateTime<Utc>,
) -> Result<ExecutionGrant, RemoteError> {
    let actual_fingerprint =
        compute_action_fingerprint(request.kind, &request.tool_name, &request.arguments);
    if consumed.action_fingerprint != actual_fingerprint {
        return Err(RemoteError::PermissionDenied(
            "执行前二次校验失败：审批动作指纹与待执行参数不匹配".to_owned(),
        ));
    }
    if consumed.session_id != exec_ctx.session_id {
        return Err(RemoteError::PermissionDenied(
            "执行前二次校验失败：审批绑定的会话 ID 与当前执行上下文不一致".to_owned(),
        ));
    }
    if consumed.session_generation != exec_ctx.session_generation {
        return Err(RemoteError::PermissionDenied(
            "执行前二次校验失败：审批绑定的会话代际与当前执行上下文不一致".to_owned(),
        ));
    }
    if now >= consumed.expires_at {
        return Err(RemoteError::PermissionDenied(
            "执行前二次校验失败：一次性执行授权凭证已过期".to_owned(),
        ));
    }
    consumed
        .to_execution_grant(None)
        .map_err(|err| RemoteError::PermissionDenied(format!("构造执行授权凭证失败：{err}")))
}

fn extract_active_session(loaded: &LoadedTicketState) -> Result<ActiveSessionHandle, EngineError> {
    let session_id = loaded
        .ticket
        .remote_session
        .session_id
        .clone()
        .ok_or_else(|| EngineError::InvalidOperation("活跃会话缺少 session_id".to_owned()))?;
    let target_device_id = loaded
        .ticket
        .remote_session
        .target_device_id
        .clone()
        .ok_or_else(|| EngineError::InvalidOperation("活跃会话缺少 target_device_id".to_owned()))?;
    Ok(ActiveSessionHandle {
        session_id,
        session_generation: loaded.ticket.remote_session.generation,
        target_device_id,
    })
}

fn converge_invalidated_action(
    loaded: &mut LoadedTicketState,
    mut action: ActionRecord,
    call_id: String,
    reason: &str,
    seq: &mut crate::ids::EventSeq,
    events: &mut Vec<crate::ports::TicketEvent>,
    now: DateTime<Utc>,
) -> Result<ActionRecord, EngineError> {
    if action.kind.is_mutating() {
        action.transition_status(ActionStatus::Unknown, now)?;
        upsert_pending_snapshot(&mut loaded.checkpoint, &action);
    } else {
        action.transition_status(ActionStatus::Failed, now)?;
        remove_pending_snapshot(&mut loaded.checkpoint, &action.action_id);
    }
    events.push(next_event(
        &loaded.ticket.ticket_id,
        &loaded.ticket.active_run_id,
        seq,
        EVENT_ACTION_STATE_CHANGED,
        &ActionStateChangedPayload {
            action_id: action.action_id.clone(),
            from: Some(ActionStatus::Executing),
            to: action.status,
            reason: reason.to_owned(),
            reconciled_by_action_id: None,
        },
        now,
    )?);
    events.push(next_event(
        &loaded.ticket.ticket_id,
        &loaded.ticket.active_run_id,
        seq,
        EVENT_TOOL_RESULT,
        &ToolResultPayload {
            response: ToolCallResponse {
                call_id,
                name: TOOL_REMOTE_ACTION.to_owned(),
                output: json!({
                    "status": action.status,
                    "action_id": action.action_id,
                    "reason": reason,
                    "requires_readonly_reconciliation": action.requires_readonly_reconciliation(),
                }),
                is_error: true,
            },
            attachments: Vec::new(),
        },
        now,
    )?);
    Ok(action)
}
