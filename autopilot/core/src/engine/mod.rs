//! Autopilot 纯逻辑核心编排引擎（`AutopilotEngine`）。
//!
//! 职责边界：
//! - 单步驱动优先（[`AutopilotEngine::step`]），另提供薄辅助方法 [`AutopilotEngine::run_until_paused`]；
//! - 以 `TicketEvent` 为对话与附件引用的唯一事实源，绝不把控制码明文、图片原文/Base64 或隐藏思维链写入 `Checkpoint`；
//! - 所有状态变更先经 [`TicketStore::commit_step`] 原子落盘（含 `lookup_commit` 幂等恢复），再 best-effort 通知 [`Notifier`]；
//! - 不绑定异步运行时，不调用真实 `sleep`，所有时间计算均经注入式 [`Clock`] 完成。

pub mod events;
mod remote_exec;
pub mod types;

pub use types::{
    CreateTicketRequest, DEFAULT_SHORT_WAIT_THRESHOLD_MS, EmergencyStopOutcome, EngineError,
    RestartRecoveryOutcome, RunUntilPausedOutcome, StepOutcome, TOOL_CONTEXT_BOOTSTRAP,
    TOOL_CONTEXT_READ, TOOL_CONTEXT_SEARCH, TOOL_FINISH_TICKET, TOOL_RECONCILE_UNKNOWN_ACTION,
    TOOL_REMOTE_ACTION, TOOL_REQUEST_CONTEXT_SELECTION, TOOL_REQUEST_USER_INFO, WaitTimeoutOutcome,
    builtin_tool_definitions, compute_action_fingerprint,
};

use crate::action::{ActionKind, ActionRecord, ActionStatus};
use crate::approval::{
    ApprovalRecord, ApprovalValidationContext, ApprovalValidationError, validate_approval,
};
use crate::checkpoint::{BudgetSpent, Checkpoint, ContextRef, PendingActionSnapshot, VerifiedFact};
use crate::circuit_breaker::{
    CircuitBreakerDecision, apply_round_top_up, evaluate_circuit_breakers, record_error_observation,
};
use crate::clock::Clock;
use crate::credentials::{AccessCodeLifecycle, EphemeralAccessCode};
use crate::engine::events::{
    ActionStateChangedPayload, AssistantMessagePayload, ContextSelectionConfirmedPayload,
    EVENT_ACTION_STATE_CHANGED, EVENT_APPROVAL_RECORDED, EVENT_APPROVAL_REJECTED,
    EVENT_ASSISTANT_MESSAGE, EVENT_CIRCUIT_BREAKER, EVENT_CONTEXT_LOADED,
    EVENT_CONTEXT_SELECTION_CONFIRMED, EVENT_HUMAN_CONFIRMATION, EVENT_MODEL_SWITCHED,
    EVENT_REMOTE_SESSION_CHANGED, EVENT_ROUND_TOPPED_UP, EVENT_STATUS_CHANGED,
    EVENT_TICKET_CREATED, EVENT_TOOL_RESULT, EVENT_USER_MESSAGE, ModelSwitchedPayload,
    StatusChangedPayload, TicketCreatedPayload, TicketProjection, ToolResultPayload,
    UserMessagePayload, load_all_events, messages_contain_attachments, next_event,
    rebuild_projection,
};
use crate::ids::{
    ActionId, ApprovalId, ContextSourceId, EventSeq, IdempotencyKey, ModelProfileId, Revision,
    RunId, TicketId,
};
use crate::policy::{EffectivePolicy, PolicyRuleSet, merge_effective_policy};
use crate::ports::{
    AttachmentRef, CommitStepRequest, CommitStepResult, ContextProvider, ContextScope,
    ControlConfirmation, ModelCallOutcome, ModelDataScope, ModelError, ModelProvider, ModelRequest,
    ModelResponse, NotificationError, NotificationEvent, NotificationSeverity, Notifier,
    ReasoningEffort, RemoteError, RemoteExecutor, StoreError, TicketEvent, TicketRecord,
    TicketStore, ToolCallRequest, ToolCallResponse,
};
use crate::state::{
    CloseOutcome, HumanResolutionConfirmation, ReleaseOutcome, RemoteSessionRecord,
    RemoteSessionStatus, TicketStatus, WaitingReason,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use zeroize::Zeroizing;

/// Autopilot 纯逻辑核心编排引擎。
pub struct AutopilotEngine {
    // 持久化存储扩展插槽（乐观锁 + 原子提交 + 幂等查询）。
    pub(super) store: Arc<dyn TicketStore>,
    // 远端执行器扩展插槽。
    pub(super) remote: Arc<dyn RemoteExecutor>,
    // 注入式 UTC 时钟（测试侧可注入可控手工时钟）。
    pub(super) clock: Arc<dyn Clock>,
    // 可选 best-effort 通知通道。
    notifier: Option<Arc<dyn Notifier>>,
    // 已注册的模型提供方表（支持运行中途切换模型档案）。
    models: RwLock<HashMap<ModelProfileId, Arc<dyn ModelProvider>>>,
    // 已注册的只读背景知识来源表。
    contexts: RwLock<HashMap<ContextSourceId, Arc<dyn ContextProvider>>>,
    // 仅驻留内存的短暂远端接入凭据（绝不序列化、绝不写入 Checkpoint 或事件）。
    pub(super) access_codes: Mutex<HashMap<TicketId, EphemeralAccessCode>>,
    // 仅驻留内存的一次性外部审批引用（绝不落盘到 TicketStore / SQLite / 事件流 / Checkpoint）。
    pub(super) approval_external_refs: Mutex<HashMap<ApprovalId, Zeroizing<String>>>,
}

pub(super) struct LoadedTicketState {
    pub ticket: TicketRecord,
    pub checkpoint: Checkpoint,
    pub actions: Vec<ActionRecord>,
    pub projection: TicketProjection,
}

pub(super) enum PairOutcome {
    Ready,
    NeedAccessCode { reason: String },
}

struct PreparedReconciliation {
    action: ActionRecord,
    checkpoint: Checkpoint,
    events: Vec<TicketEvent>,
    seq: EventSeq,
}

struct ContextToolExecution {
    source_id: ContextSourceId,
    output: serde_json::Value,
    context_ref: Option<ContextRef>,
    is_error: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct RemoteActionToolArgs {
    pub kind: ActionKind,
    pub tool_name: String,
    #[serde(default)]
    pub arguments: serde_json::Value,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub requires_external_data_egress: bool,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct FinishTicketToolArgs {
    outcome: CloseOutcome,
    #[serde(default)]
    summary: String,
}

#[derive(Debug, Deserialize)]
struct ReconcileToolArgs {
    unknown_action_id: ActionId,
    reconciled_by_action_id: ActionId,
    final_status: ActionStatus,
    #[serde(default)]
    summary: String,
}

#[derive(Debug, Deserialize)]
struct ContextBootstrapToolArgs {
    source_id: ContextSourceId,
}

#[derive(Debug, Deserialize)]
struct ContextSearchToolArgs {
    source_id: ContextSourceId,
    query: String,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default = "default_search_limit")]
    limit: usize,
}

#[derive(Debug, Deserialize)]
struct ContextReadToolArgs {
    source_id: ContextSourceId,
    doc_ref: String,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default = "default_read_max_chars")]
    max_chars: usize,
}

const fn default_search_limit() -> usize {
    10
}

const fn default_read_max_chars() -> usize {
    4000
}

pub(super) fn lock_mutex<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn read_rwlock<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn write_rwlock<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn elapsed_ms_between(start: DateTime<Utc>, end: DateTime<Utc>) -> u64 {
    let diff = (end - start).num_milliseconds();
    u64::try_from(diff).unwrap_or(0)
}

pub(super) fn upsert_pending_snapshot(checkpoint: &mut Checkpoint, action: &ActionRecord) {
    let snapshot = PendingActionSnapshot::from_action_record(action);
    if let Some(existing) = checkpoint
        .pending_actions
        .iter_mut()
        .find(|item| item.action_id == action.action_id)
    {
        *existing = snapshot;
    } else {
        checkpoint.pending_actions.push(snapshot);
    }
}

pub(super) fn remove_pending_snapshot(checkpoint: &mut Checkpoint, action_id: &ActionId) {
    checkpoint
        .pending_actions
        .retain(|item| &item.action_id != action_id);
}

fn model_error_signature(err: &ModelError) -> &'static str {
    match err {
        ModelError::UnsupportedCapability(_) => "model_unsupported_capability",
        ModelError::ContextWindowExceeded(_) => "model_context_window_exceeded",
        ModelError::RateLimited(_) => "model_rate_limited",
        ModelError::AuthenticationFailed(_) => "model_authentication_failed",
        ModelError::Unavailable(_) => "model_unavailable",
        ModelError::Transport(_) => "model_transport",
        ModelError::Internal(_) => "model_internal",
    }
}

pub(super) fn remote_error_signature(err: &RemoteError) -> &'static str {
    match err {
        RemoteError::InvalidCode(_) => "remote_invalid_code",
        RemoteError::CodeExpired => "remote_code_expired",
        RemoteError::TargetMismatch { .. } => "remote_target_mismatch",
        RemoteError::OwnerConflict(_) => "remote_owner_conflict",
        RemoteError::SlotOccupied(_) => "remote_slot_occupied",
        RemoteError::SessionReplaced => "remote_session_replaced",
        RemoteError::GenerationMismatch { .. } => "remote_generation_mismatch",
        RemoteError::AgentOffline => "remote_agent_offline",
        RemoteError::TimeoutOutcomeUnknown { .. } => "remote_timeout_outcome_unknown",
        RemoteError::PermissionDenied(_) => "remote_permission_denied",
        RemoteError::Transport(_) => "remote_transport",
    }
}

impl AutopilotEngine {
    /// 构造新的核心编排引擎实例。
    #[must_use]
    pub fn new(
        store: Arc<dyn TicketStore>,
        remote: Arc<dyn RemoteExecutor>,
        clock: Arc<dyn Clock>,
        notifier: Option<Arc<dyn Notifier>>,
    ) -> Self {
        Self {
            store,
            remote,
            clock,
            notifier,
            models: RwLock::new(HashMap::new()),
            contexts: RwLock::new(HashMap::new()),
            access_codes: Mutex::new(HashMap::new()),
            approval_external_refs: Mutex::new(HashMap::new()),
        }
    }

    /// 注册一个模型提供方（按 `profile_id` 索引，可供初始建单或中途切换使用）。
    pub fn register_model(&self, provider: Arc<dyn ModelProvider>) {
        let profile_id = provider.profile_id().clone();
        write_rwlock(&self.models).insert(profile_id, provider);
    }

    /// 注册一个只读背景知识来源（按 `source_id` 索引）。
    pub fn register_context_provider(
        &self,
        source_id: ContextSourceId,
        provider: Arc<dyn ContextProvider>,
    ) {
        write_rwlock(&self.contexts).insert(source_id, provider);
    }

    /// 查询指定工单当前内存暂存凭据的生命周期状态（仅返回脱敏状态枚举，不暴露明文）。
    #[must_use]
    pub fn access_code_lifecycle(&self, ticket_id: &TicketId) -> Option<AccessCodeLifecycle> {
        lock_mutex(&self.access_codes)
            .get(ticket_id)
            .map(EphemeralAccessCode::state)
    }

    /// 立即销毁并擦除指定工单暂存在内存中的远端接入凭据（仅对尚未消耗/擦除的 `Active` 凭据生效）。
    pub fn dispose_access_code(&self, ticket_id: &TicketId) {
        if let Some(code) = lock_mutex(&self.access_codes).get_mut(ticket_id)
            && code.state() == AccessCodeLifecycle::Active
        {
            code.dispose();
        }
    }

    /// 创建新工单、初始化 `Checkpoint` 并落盘初始用户描述与附件引用事件。
    ///
    /// 若请求附带了 [`EphemeralAccessCode`]，仅暂存在引擎内存中，绝不写入存储层。
    ///
    /// # Errors
    ///
    /// 当指定模型未注册或存储层落盘失败时返回 [`EngineError`]。
    pub async fn create_ticket(
        &self,
        request: CreateTicketRequest,
    ) -> Result<TicketRecord, EngineError> {
        if !read_rwlock(&self.models).contains_key(&request.model_profile_id) {
            return Err(EngineError::ModelNotFound(request.model_profile_id));
        }

        let now = self.clock.now();
        let ticket_id = request.ticket_id.unwrap_or_else(TicketId::generate);
        let run_id = RunId::generate();

        let ticket = TicketRecord {
            ticket_id: ticket_id.clone(),
            active_run_id: run_id.clone(),
            status: TicketStatus::Running,
            human_confirmation: HumanResolutionConfirmation::Pending,
            revision: Revision::INITIAL,
            last_event_seq: EventSeq::ZERO,
            remote_session: RemoteSessionRecord::disconnected(),
            created_at: now,
            updated_at: now,
        };

        let mut initial_checkpoint = Checkpoint::new(
            ticket_id.clone(),
            run_id.clone(),
            Revision::INITIAL,
            EventSeq::ZERO,
            now,
        );
        initial_checkpoint.active_model_profile = Some(request.model_profile_id.clone());

        self.store
            .create_ticket(ticket.clone(), initial_checkpoint.clone())
            .await?;

        let mut seq = EventSeq::ZERO;
        let created_payload = TicketCreatedPayload {
            initial_prompt: request.initial_prompt,
            attachments: request.attachments,
            model_profile_id: request.model_profile_id,
            reasoning_effort: request.reasoning_effort,
            global_rules: request.global_rules,
            project_rules: request.project_rules,
            selected_context_sources: request.selected_context_sources,
            candidate_context_sources: request.candidate_context_sources,
            candidate_identification_mode: request.candidate_identification_mode,
            requested_permission: request.requested_permission,
            circuit_breaker_limits: request.circuit_breaker_limits,
        };
        let created_event = next_event(
            &ticket_id,
            &run_id,
            &mut seq,
            EVENT_TICKET_CREATED,
            &created_payload,
            now,
        )?;

        let updated = self
            .commit_control_update(
                ticket,
                initial_checkpoint,
                None,
                None,
                None,
                vec![created_event],
                Vec::new(),
                Vec::new(),
                seq,
                now,
            )
            .await?;

        if let Some(code) = request.access_code {
            lock_mutex(&self.access_codes).insert(ticket_id, code);
        }

        Ok(updated)
    }

    /// 进程重启后的单工单启动恢复入口。
    ///
    /// 依次执行：
    /// 1. 沿用崩溃恢复逻辑将遗留 `Executing` 写操作原子收敛为 `Unknown`（只读动作收敛为 `Cancelled`），绝不自动重放；
    /// 2. 检查持久化的 `remote_session.status`：若为 `Active`、`Releasing` 或 `Pairing`，
    ///    绝不盲信进程重启后内存中的远端绑定仍存活，尝试最佳努力 `remote.release` 后仅在明确返回
    ///    `ControlConfirmation::Confirmed` 时收敛为 `None`，否则诚实收敛为 `Uncertain`，并保留
    ///    `checkpoint.target_device_id` 防后续换码续跑连错机器。
    ///
    /// 对已无遗留执行中动作且远端会话处于 `None`/`Uncertain` 的工单完全幂等（不产生多余写入）。
    ///
    /// # Errors
    ///
    /// 当工单不存在、状态迁移非法或存储层提交失败时返回 [`EngineError`]。
    pub async fn recover_after_restart(
        &self,
        ticket_id: &TicketId,
    ) -> Result<RestartRecoveryOutcome, EngineError> {
        let mut loaded = self.load_ticket_state(ticket_id).await?;

        let recovered_unknown_action_ids = match self
            .recover_lingering_executing_actions(&mut loaded)
            .await?
        {
            Some(StepOutcome::RecoveredUnknownActions { action_ids, .. }) => action_ids,
            _ => Vec::new(),
        };

        let remote_session_recovered = self
            .recover_remote_session_after_restart(&mut loaded)
            .await?;

        Ok(RestartRecoveryOutcome {
            recovered_unknown_action_ids,
            remote_session_recovered,
            remote_session_status: loaded.ticket.remote_session.status,
            revision: loaded.ticket.revision,
        })
    }

    /// 确定性单步推进指定工单。
    ///
    /// # Errors
    ///
    /// 当工单不存在、策略硬拒绝外发数据、审批非法或底层存储故障时返回 [`EngineError`]。
    pub async fn step(&self, ticket_id: &TicketId) -> Result<StepOutcome, EngineError> {
        let mut loaded = self.load_ticket_state(ticket_id).await?;

        match loaded.ticket.status {
            TicketStatus::Closed(outcome) => {
                return Ok(StepOutcome::Closed {
                    outcome,
                    revision: loaded.ticket.revision,
                    detail: "工单已处于结案状态".to_owned(),
                    notification_error: None,
                });
            }
            TicketStatus::Waiting(reason) => {
                return Ok(StepOutcome::Waiting {
                    reason,
                    revision: loaded.ticket.revision,
                    detail: "工单当前处于等待状态".to_owned(),
                    notification_error: None,
                });
            }
            TicketStatus::Running => {}
        }

        // 1. 崩溃恢复：凡遗留处于 Executing 的写操作，一律原子收敛为 Unknown，绝不自动重放。
        if let Some(recovered) = self
            .recover_lingering_executing_actions(&mut loaded)
            .await?
        {
            return Ok(recovered);
        }

        let policy = self.compute_effective_policy(&loaded.projection).await?;

        // 2. 优先执行已批准动作（两阶段原子提交执行）。
        if let Some(approved_id) = loaded
            .checkpoint
            .pending_actions
            .iter()
            .find(|item| item.status == ActionStatus::Approved)
            .map(|item| item.action_id.clone())
        {
            return self
                .execute_pending_action(&mut loaded, &policy, &approved_id)
                .await;
        }

        // 3. 若有因缺码/顶号暂停而滞留的 Planned 动作，优先续跑该动作。
        if let Some(planned_id) = loaded
            .checkpoint
            .pending_actions
            .iter()
            .find(|item| item.status == ActionStatus::Planned)
            .map(|item| item.action_id.clone())
        {
            return self
                .execute_pending_action(&mut loaded, &policy, &planned_id)
                .await;
        }

        // 4. 调用模型前检查四道熔断阀。
        let current_budget = loaded.checkpoint.budget_spent.clone();
        if let Some(paused) = self
            .apply_circuit_breaker_if_tripped(&mut loaded, &current_budget)
            .await?
        {
            return Ok(paused);
        }

        // 5. 模型能力/外发/预估费用预检并推进单轮模型调用。
        self.step_model_turn(&mut loaded, &policy).await
    }

    /// 薄辅助循环：持续调用 [`Self::step`] 直至进入 `Waiting`、`Closed` 或达到最大迭代次数。
    ///
    /// # Errors
    ///
    /// 当任一步推进返回 [`EngineError`] 时立即向上传播错误。
    pub async fn run_until_paused(
        &self,
        ticket_id: &TicketId,
        max_iterations: usize,
    ) -> Result<RunUntilPausedOutcome, EngineError> {
        let limit = max_iterations.max(1);
        let mut steps_executed = 0;

        loop {
            let outcome = self.step(ticket_id).await?;
            steps_executed += 1;
            if outcome.is_paused_or_closed() || steps_executed >= limit {
                return Ok(RunUntilPausedOutcome {
                    steps_executed,
                    final_outcome: outcome,
                });
            }
        }
    }

    /// 显式评估等待态是否达到长等待释放阈值（绝不在核心层调用 `sleep`）。
    ///
    /// - 等待耗时 `< short_wait_threshold_ms`：保持远端会话 `Active` 保活；
    /// - 等待耗时 `>= short_wait_threshold_ms` 且会话 `Active`：主动调用 `RemoteExecutor::release`，
    ///   按 `Confirmed` / `Uncertain` 更新远端会话记录并保留 `checkpoint.target_device_id` 防后续换码连错机。
    ///
    /// # Errors
    ///
    /// 当工单不存在或存储层提交失败时返回 [`EngineError`]。
    pub async fn evaluate_wait_timeout(
        &self,
        ticket_id: &TicketId,
        short_wait_threshold_ms: u64,
    ) -> Result<WaitTimeoutOutcome, EngineError> {
        let loaded = self.load_ticket_state(ticket_id).await?;
        let TicketStatus::Waiting(_) = loaded.ticket.status else {
            return Ok(WaitTimeoutOutcome::NotWaiting {
                status: loaded.ticket.status,
            });
        };

        let now = self.clock.now();
        let waiting_since = loaded
            .projection
            .waiting_since
            .unwrap_or(loaded.ticket.updated_at);
        let waited_ms = elapsed_ms_between(waiting_since, now);

        if waited_ms < short_wait_threshold_ms {
            return Ok(WaitTimeoutOutcome::KeptAlive {
                waited_ms,
                threshold_ms: short_wait_threshold_ms,
            });
        }

        if loaded.ticket.remote_session.status != RemoteSessionStatus::Active {
            return Ok(WaitTimeoutOutcome::AlreadyReleased {
                session_status: loaded.ticket.remote_session.status,
                waited_ms,
            });
        }

        let Some(session_id) = loaded.ticket.remote_session.session_id.clone() else {
            return Ok(WaitTimeoutOutcome::AlreadyReleased {
                session_status: loaded.ticket.remote_session.status,
                waited_ms,
            });
        };
        let generation = loaded.ticket.remote_session.generation;

        let mut updated_session = loaded.ticket.remote_session.clone();
        updated_session.begin_release()?;
        let release_outcome = match self.remote.release(&session_id, generation).await {
            Ok(ControlConfirmation::Confirmed { confirmed_at, .. }) => {
                updated_session.finish_release(ReleaseOutcome::Confirmed, confirmed_at)?;
                ReleaseOutcome::Confirmed
            }
            Ok(ControlConfirmation::Uncertain { reason }) => {
                let outcome = ReleaseOutcome::Uncertain { reason };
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

        let mut checkpoint = loaded.checkpoint;
        if release_outcome == ReleaseOutcome::Confirmed {
            checkpoint.session_id = None;
            checkpoint.session_generation = None;
        }
        // 保留 target_device_id，后续用户补新码续跑时通过 expected_target_id 防连错机器。

        let mut seq = loaded.ticket.last_event_seq;
        let event = next_event(
            ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_REMOTE_SESSION_CHANGED,
            &json!({
                "status": updated_session.status,
                "session_id": updated_session.session_id,
                "generation": updated_session.generation,
                "target_device_id": updated_session.target_device_id,
                "release_outcome": release_outcome,
                "reason": "long_wait_release",
            }),
            now,
        )?;

        let _ = self
            .commit_control_update(
                loaded.ticket,
                checkpoint,
                None,
                None,
                Some(updated_session),
                vec![event],
                Vec::new(),
                Vec::new(),
                seq,
                now,
            )
            .await?;

        Ok(WaitTimeoutOutcome::Released {
            release_outcome,
            waited_ms,
        })
    }

    /// 用户补充文本或图文附件引用，并在处于 `Waiting(NeedInfo)` 时唤醒工单继续运行。
    ///
    /// # Errors
    ///
    /// 当工单不存在、已结案或存储提交失败时返回 [`EngineError`]。
    pub async fn submit_user_reply(
        &self,
        ticket_id: &TicketId,
        text: impl Into<String>,
        attachments: Vec<AttachmentRef>,
    ) -> Result<TicketRecord, EngineError> {
        let loaded = self.load_ticket_state(ticket_id).await?;
        if loaded.ticket.status.is_closed() {
            return Err(EngineError::InvalidOperation(
                "已结案工单不可直接补充消息，请先人工重开".to_owned(),
            ));
        }

        let now = self.clock.now();
        let mut seq = loaded.ticket.last_event_seq;
        let mut events = vec![next_event(
            ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_USER_MESSAGE,
            &UserMessagePayload {
                text: text.into(),
                attachments,
            },
            now,
        )?];

        let mut checkpoint = loaded.checkpoint;
        checkpoint.budget_spent = record_error_observation(&checkpoint.budget_spent, None);

        let updated_status = maybe_wake_status(
            &loaded.ticket,
            WaitingReason::NeedInfo,
            "user_reply_submitted",
            &mut seq,
            &mut events,
            now,
        )?;

        self.commit_control_update(
            loaded.ticket,
            checkpoint,
            updated_status,
            None,
            None,
            events,
            Vec::new(),
            Vec::new(),
            seq,
            now,
        )
        .await
    }

    /// 确认多背景归属，解除候选识别模式的只读锁并在 `NeedContextSelection` 时恢复运行。
    ///
    /// # Errors
    ///
    /// 当工单不存在、已结案或存储提交失败时返回 [`EngineError`]。
    pub async fn confirm_context_selection(
        &self,
        ticket_id: &TicketId,
        selected_context_sources: Vec<ContextSourceId>,
        project_rules: Vec<PolicyRuleSet>,
    ) -> Result<TicketRecord, EngineError> {
        let loaded = self.load_ticket_state(ticket_id).await?;
        if loaded.ticket.status.is_closed() {
            return Err(EngineError::InvalidOperation(
                "已结案工单不可确认背景归属".to_owned(),
            ));
        }

        if loaded.projection.candidate_identification_mode {
            for source_id in &selected_context_sources {
                if !loaded
                    .projection
                    .candidate_context_sources
                    .contains(source_id)
                {
                    return Err(EngineError::InvalidOperation(format!(
                        "候选识别模式下不允许越权选择未声明的背景来源：{source_id}"
                    )));
                }
            }
        }

        let now = self.clock.now();
        let mut seq = loaded.ticket.last_event_seq;
        let mut events = vec![next_event(
            ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_CONTEXT_SELECTION_CONFIRMED,
            &ContextSelectionConfirmedPayload {
                selected_context_sources,
                project_rules,
            },
            now,
        )?];

        let updated_status = maybe_wake_status(
            &loaded.ticket,
            WaitingReason::NeedContextSelection,
            "context_selection_confirmed",
            &mut seq,
            &mut events,
            now,
        )?;

        self.commit_control_update(
            loaded.ticket,
            loaded.checkpoint,
            updated_status,
            None,
            None,
            events,
            Vec::new(),
            Vec::new(),
            seq,
            now,
        )
        .await
    }

    /// 提交新的短暂远端接入凭据（仅驻留内存），若处于 `Waiting(NeedAccessCode)` 则唤醒工单。
    ///
    /// # Errors
    ///
    /// 当工单不存在、已结案或存储提交失败时返回 [`EngineError`]。
    pub async fn submit_access_code(
        &self,
        ticket_id: &TicketId,
        access_code: EphemeralAccessCode,
    ) -> Result<TicketRecord, EngineError> {
        let loaded = self.load_ticket_state(ticket_id).await?;
        if loaded.ticket.status.is_closed() {
            return Err(EngineError::InvalidOperation(
                "已结案工单不可提交远端接入凭据".to_owned(),
            ));
        }

        lock_mutex(&self.access_codes).insert(ticket_id.clone(), access_code);
        if loaded.ticket.status != TicketStatus::Waiting(WaitingReason::NeedAccessCode) {
            return Ok(loaded.ticket);
        }

        let now = self.clock.now();
        let mut seq = loaded.ticket.last_event_seq;
        let mut events = Vec::new();
        let updated_status = maybe_wake_status(
            &loaded.ticket,
            WaitingReason::NeedAccessCode,
            "access_code_submitted",
            &mut seq,
            &mut events,
            now,
        )?;

        self.commit_control_update(
            loaded.ticket,
            loaded.checkpoint,
            updated_status,
            None,
            None,
            events,
            Vec::new(),
            Vec::new(),
            seq,
            now,
        )
        .await
    }

    /// 中途切换活跃模型档案与可选推理档位，并落盘到 `Checkpoint`。
    ///
    /// 切换前严格校验目标模型视觉能力、推理档位与外发数据策略（校验失败零落盘、不改版本号）；
    /// 切换后仅重置连续同错计数（绝不重置单轮步数/耗时或突破总费用硬上限）：
    /// - 原处于 `Waiting(NeedInfo)` -> 自动唤醒为 `Running`；
    /// - 原处于 `Waiting(BudgetTopUp)` -> 仅在 `evaluate_circuit_breakers` 返回 `Continue` 时唤醒，
    ///   若步数/耗时仍撞软上限或费用触达硬上限则保持 `Waiting(BudgetTopUp)`，绝不暗中续杯。
    ///
    /// # Errors
    ///
    /// 当目标模型未注册、能力不满足、命中禁外发策略、工单已结案或存储提交失败时返回 [`EngineError`]。
    pub async fn switch_model(
        &self,
        ticket_id: &TicketId,
        new_profile_id: ModelProfileId,
        reasoning_effort: Option<ReasoningEffort>,
    ) -> Result<TicketRecord, EngineError> {
        let model = read_rwlock(&self.models)
            .get(&new_profile_id)
            .cloned()
            .ok_or_else(|| EngineError::ModelNotFound(new_profile_id.clone()))?;

        let loaded = self.load_ticket_state(ticket_id).await?;
        if loaded.ticket.status.is_closed() {
            return Err(EngineError::InvalidOperation(
                "已结案工单不可切换模型".to_owned(),
            ));
        }

        let caps = model.capabilities();
        if messages_contain_attachments(&loaded.projection.messages) && !caps.supports_vision {
            return Err(EngineError::Model(ModelError::UnsupportedCapability(
                format!(
                    "目标模型档案 {new_profile_id} 不支持图像视觉输入，无法切换至含图片附件的工单"
                ),
            )));
        }
        if let Some(effort) = reasoning_effort
            && effort != ReasoningEffort::None
            && !caps.reasoning_efforts.contains(&effort)
        {
            return Err(EngineError::Model(ModelError::UnsupportedCapability(
                format!("目标模型档案 {new_profile_id} 不支持推理档位 {effort:?}"),
            )));
        }
        let policy = self.compute_effective_policy(&loaded.projection).await?;
        if policy.forbid_external_data_egress && caps.data_scope == ModelDataScope::PublicCloud {
            return Err(EngineError::ExternalDataEgressBlocked {
                profile_id: new_profile_id,
                data_scope: caps.data_scope,
            });
        }

        let now = self.clock.now();
        let mut seq = loaded.ticket.last_event_seq;
        let mut checkpoint = loaded.checkpoint;
        checkpoint.active_model_profile = Some(new_profile_id.clone());
        checkpoint.budget_spent = record_error_observation(&checkpoint.budget_spent, None);

        let mut events = vec![next_event(
            ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_MODEL_SWITCHED,
            &ModelSwitchedPayload {
                profile_id: new_profile_id,
                reasoning_effort,
            },
            now,
        )?];

        let updated_status = match loaded.ticket.status {
            TicketStatus::Waiting(WaitingReason::NeedInfo) => maybe_wake_status(
                &loaded.ticket,
                WaitingReason::NeedInfo,
                "model_switched",
                &mut seq,
                &mut events,
                now,
            )?,
            TicketStatus::Waiting(WaitingReason::BudgetTopUp) => {
                if matches!(
                    evaluate_circuit_breakers(&checkpoint.budget_spent, &loaded.projection.limits),
                    CircuitBreakerDecision::Continue
                ) {
                    maybe_wake_status(
                        &loaded.ticket,
                        WaitingReason::BudgetTopUp,
                        "model_switched",
                        &mut seq,
                        &mut events,
                        now,
                    )?
                } else {
                    None
                }
            }
            _ => None,
        };

        self.commit_control_update(
            loaded.ticket,
            checkpoint,
            updated_status,
            None,
            None,
            events,
            Vec::new(),
            Vec::new(),
            seq,
            now,
        )
        .await
    }

    /// 提交一次性审批记录并校验其合法性（过期、重复消费、跨会话、跨代际、指纹篡改全部拦截）。
    ///
    /// 审批校验通过后，将目标动作推进至 `Approved` 并持久化未消费审批记录；
    /// 真正执行前会在阶段 1 再次校验并原子消费（`consume`）审批记录与写入 `Action = Executing`。
    ///
    /// # Errors
    ///
    /// 当审批非法、动作不在待审批态或存储提交失败时返回 [`EngineError`]。
    pub async fn submit_approval(
        &self,
        ticket_id: &TicketId,
        mut approval: ApprovalRecord,
    ) -> Result<TicketRecord, EngineError> {
        let loaded = self.load_ticket_state(ticket_id).await?;
        let now = self.clock.now();
        let mut action = self
            .validate_pending_approval(&loaded, &approval, now)
            .await?;

        action.transition_status(ActionStatus::Approved, now)?;
        action.approval_id = Some(approval.approval_id.clone());

        let mut checkpoint = loaded.checkpoint;
        upsert_pending_snapshot(&mut checkpoint, &action);

        let mut seq = loaded.ticket.last_event_seq;
        let mut events = vec![
            next_event(
                ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_APPROVAL_RECORDED,
                &json!({
                    "approval_id": approval.approval_id,
                    "action_id": approval.action_id,
                    "source": approval.source,
                }),
                now,
            )?,
            next_event(
                ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_ACTION_STATE_CHANGED,
                &ActionStateChangedPayload {
                    action_id: action.action_id.clone(),
                    from: Some(ActionStatus::PendingApproval),
                    to: ActionStatus::Approved,
                    reason: "approval_submitted".to_owned(),
                    reconciled_by_action_id: None,
                },
                now,
            )?,
        ];

        let updated_status = maybe_wake_status(
            &loaded.ticket,
            WaitingReason::NeedApproval,
            "approval_submitted",
            &mut seq,
            &mut events,
            now,
        )?;

        // 外部审批引用仅驻留内存并在消费/失败时擦除，绝不落盘到 TicketStore / SQLite。
        let approval_id_key = approval.approval_id.clone();
        let external_ref_secret = approval.external_ref.take();
        if let Some(raw_ref) = external_ref_secret {
            lock_mutex(&self.approval_external_refs)
                .insert(approval_id_key.clone(), Zeroizing::new(raw_ref));
        }

        let commit_res = self
            .commit_control_update(
                loaded.ticket,
                checkpoint,
                updated_status,
                None,
                None,
                events,
                vec![action],
                vec![approval],
                seq,
                now,
            )
            .await;

        if commit_res.is_err() {
            lock_mutex(&self.approval_external_refs).remove(&approval_id_key);
        }
        commit_res
    }

    async fn validate_pending_approval(
        &self,
        loaded: &LoadedTicketState,
        approval: &ApprovalRecord,
        now: DateTime<Utc>,
    ) -> Result<ActionRecord, EngineError> {
        if loaded.ticket.status.is_closed() {
            return Err(EngineError::InvalidOperation(
                "已结案工单不可提交审批".to_owned(),
            ));
        }

        let action = loaded
            .actions
            .iter()
            .find(|a| a.action_id == approval.action_id)
            .cloned()
            .ok_or_else(|| EngineError::ActionNotFound(approval.action_id.clone()))?;

        if action.status != ActionStatus::PendingApproval {
            return Err(EngineError::InvalidOperation(format!(
                "动作 {} 当前状态为 {:?}，不接受审批",
                action.action_id, action.status
            )));
        }

        if loaded.ticket.remote_session.status != RemoteSessionStatus::Active {
            return Err(EngineError::InvalidOperation(
                "当前无活跃远端会话，无法绑定审批".to_owned(),
            ));
        }
        let session_id = loaded
            .ticket
            .remote_session
            .session_id
            .clone()
            .ok_or_else(|| {
                EngineError::InvalidOperation("活跃远端会话缺少 session_id".to_owned())
            })?;

        if let Some(existing) = self.store.load_approval(&approval.approval_id).await?
            && let Some(consumed_at) = existing.consumed_at
        {
            return Err(EngineError::InvalidApproval(
                ApprovalValidationError::AlreadyConsumed { consumed_at },
            ));
        }

        let validation_ctx = ApprovalValidationContext {
            action_id: action.action_id.clone(),
            idempotency_key: action.idempotency_key.clone(),
            session_id,
            session_generation: loaded.ticket.remote_session.generation,
            action_fingerprint: action.fingerprint.clone(),
            now,
        };
        validate_approval(approval, &validation_ctx)?;
        Ok(action)
    }

    /// 拒绝待审批动作，将其标记为 `Rejected` 并把拒绝结果回传模型以调整方案。
    ///
    /// # Errors
    ///
    /// 当工单或动作不存在、状态非法或存储提交失败时返回 [`EngineError`]。
    pub async fn reject_approval(
        &self,
        ticket_id: &TicketId,
        action_id: &ActionId,
        reason: impl Into<String>,
    ) -> Result<TicketRecord, EngineError> {
        let loaded = self.load_ticket_state(ticket_id).await?;
        let mut action = loaded
            .actions
            .iter()
            .find(|a| &a.action_id == action_id)
            .cloned()
            .ok_or_else(|| EngineError::ActionNotFound(action_id.clone()))?;

        if action.status != ActionStatus::PendingApproval {
            return Err(EngineError::InvalidOperation(format!(
                "动作 {} 当前状态为 {:?}，无法执行审批拒绝",
                action.action_id, action.status
            )));
        }

        let now = self.clock.now();
        let reason_text = reason.into();
        action.transition_status(ActionStatus::Rejected, now)?;

        let mut checkpoint = loaded.checkpoint;
        remove_pending_snapshot(&mut checkpoint, action_id);

        let mut seq = loaded.ticket.last_event_seq;
        let call_id = loaded
            .projection
            .planned_actions
            .get(action_id)
            .map_or_else(|| action_id.to_string(), |p| p.call_id.clone());

        let mut events = vec![
            next_event(
                ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_APPROVAL_REJECTED,
                &json!({ "action_id": action_id, "reason": reason_text }),
                now,
            )?,
            next_event(
                ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_TOOL_RESULT,
                &ToolResultPayload {
                    response: ToolCallResponse {
                        call_id,
                        name: TOOL_REMOTE_ACTION.to_owned(),
                        output: json!({
                            "status": "rejected",
                            "action_id": action_id,
                            "reason": reason_text,
                        }),
                        is_error: true,
                    },
                    attachments: Vec::new(),
                },
                now,
            )?,
        ];

        let updated_status = maybe_wake_status(
            &loaded.ticket,
            WaitingReason::NeedApproval,
            "approval_rejected",
            &mut seq,
            &mut events,
            now,
        )?;

        self.commit_control_update(
            loaded.ticket,
            checkpoint,
            updated_status,
            None,
            None,
            events,
            vec![action],
            Vec::new(),
            seq,
            now,
        )
        .await
    }

    /// 在完成 `ReadOnly` 核对动作后，将处于 `Unknown` 状态的写动作收敛为终态并解除写门禁。
    ///
    /// # Errors
    ///
    /// 当目标动作不是 `Unknown`、核对动作不是已成功的 `ReadOnly` 动作或存储提交失败时返回 [`EngineError`]。
    pub async fn reconcile_unknown_action(
        &self,
        ticket_id: &TicketId,
        unknown_action_id: &ActionId,
        reconciled_by_action_id: &ActionId,
        final_status: ActionStatus,
        summary: impl Into<String>,
    ) -> Result<TicketRecord, EngineError> {
        let loaded = self.load_ticket_state(ticket_id).await?;
        let now = self.clock.now();
        let mut prepared = prepare_reconciliation(
            &loaded,
            unknown_action_id,
            reconciled_by_action_id,
            final_status,
            summary.into(),
            now,
        )?;
        remove_pending_snapshot(&mut prepared.checkpoint, unknown_action_id);

        self.commit_control_update(
            loaded.ticket,
            prepared.checkpoint,
            None,
            None,
            None,
            prepared.events,
            vec![prepared.action],
            Vec::new(),
            prepared.seq,
            now,
        )
        .await
    }

    /// 授权单轮软预算续杯（调用 [`apply_round_top_up`]，撞管理员总费用硬上限时明确拒绝）。
    ///
    /// # Errors
    ///
    /// 当工单总费用已达硬上限、工单已结案或存储提交失败时返回 [`EngineError`]。
    pub async fn approve_round_top_up(
        &self,
        ticket_id: &TicketId,
    ) -> Result<TicketRecord, EngineError> {
        let loaded = self.load_ticket_state(ticket_id).await?;
        let new_budget =
            apply_round_top_up(&loaded.checkpoint.budget_spent, &loaded.projection.limits)
                .map_err(EngineError::HardCostCapExceeded)?;

        if loaded.ticket.status.is_closed() {
            return Err(EngineError::InvalidOperation(
                "已结案工单不可续杯".to_owned(),
            ));
        }

        let now = self.clock.now();
        let mut checkpoint = loaded.checkpoint;
        checkpoint.budget_spent = new_budget;

        let mut seq = loaded.ticket.last_event_seq;
        let mut events = vec![next_event(
            ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_ROUND_TOPPED_UP,
            &json!({ "reason": "user_approved_round_top_up" }),
            now,
        )?];

        let updated_status = maybe_wake_status(
            &loaded.ticket,
            WaitingReason::BudgetTopUp,
            "round_topped_up",
            &mut seq,
            &mut events,
            now,
        )?;

        self.commit_control_update(
            loaded.ticket,
            checkpoint,
            updated_status,
            None,
            None,
            events,
            Vec::new(),
            Vec::new(),
            seq,
            now,
        )
        .await
    }

    /// 主动请求人工接管，暂停自动执行并进入 `Waiting(HumanTakeover)`。
    ///
    /// 安全语义：
    /// - 严禁释放远端会话（保留人工接管现场的远端连接）；
    /// - 若存在正在 `ActionStatus::Executing` 的动作（例如慢步骤刚被抢占中断），
    ///   在同一次原子提交中复用收敛逻辑将写动作转为 `Unknown`（留在 `checkpoint.pending_actions`
    ///   阻断后续新写重放）、将只读动作转为 `Cancelled`，并追加对应审计事件。
    ///
    /// # Errors
    ///
    /// 当工单已结案或存储提交失败时返回 [`EngineError`]。
    pub async fn request_human_takeover(
        &self,
        ticket_id: &TicketId,
        reason: impl Into<String>,
    ) -> Result<TicketRecord, EngineError> {
        let mut loaded = self.load_ticket_state(ticket_id).await?;
        let already_takeover =
            loaded.ticket.status == TicketStatus::Waiting(WaitingReason::HumanTakeover);
        let updated_status = if already_takeover {
            None
        } else {
            Some(
                loaded
                    .ticket
                    .status
                    .transition_to(TicketStatus::Waiting(WaitingReason::HumanTakeover))?,
            )
        };

        let now = self.clock.now();
        let (_recovered_writes, updated_actions) =
            remote_exec::collect_lingering_executing(&mut loaded, now)?;

        if already_takeover && updated_actions.is_empty() {
            return Ok(loaded.ticket);
        }

        let reason_text = reason.into();
        let mut seq = loaded.ticket.last_event_seq;
        let mut events = Vec::new();
        append_takeover_executing_events(&loaded, &updated_actions, &mut seq, &mut events, now)?;

        if let Some(next_status) = updated_status {
            events.push(next_event(
                ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_STATUS_CHANGED,
                &StatusChangedPayload {
                    from: loaded.ticket.status,
                    to: next_status,
                    reason: reason_text.clone(),
                },
                now,
            )?);
        }

        let updated = self
            .commit_control_update(
                loaded.ticket,
                loaded.checkpoint,
                updated_status,
                None,
                None,
                events,
                updated_actions,
                Vec::new(),
                seq,
                now,
            )
            .await?;

        let _ = self
            .notify_best_effort(NotificationEvent {
                ticket_id: updated.ticket_id.clone(),
                run_id: updated.active_run_id.clone(),
                severity: NotificationSeverity::ActionRequired,
                title: "工单已切换为人工接管".to_owned(),
                message: reason_text,
                waiting_reason: Some(WaitingReason::HumanTakeover),
                occurred_at: now,
            })
            .await;

        Ok(updated)
    }

    /// 人工接管完成后恢复 AI 自动运行（可附带人工操作摘要供模型重新核对现场）。
    ///
    /// # Errors
    ///
    /// 当工单当前并非 `Waiting(HumanTakeover)` 或存储提交失败时返回 [`EngineError`]。
    pub async fn resume_from_human_takeover(
        &self,
        ticket_id: &TicketId,
        summary: Option<String>,
    ) -> Result<TicketRecord, EngineError> {
        let loaded = self.load_ticket_state(ticket_id).await?;
        if loaded.ticket.status != TicketStatus::Waiting(WaitingReason::HumanTakeover) {
            return Err(EngineError::InvalidOperation(format!(
                "工单当前状态为 {:?}，无法从人工接管恢复",
                loaded.ticket.status
            )));
        }

        let now = self.clock.now();
        let mut seq = loaded.ticket.last_event_seq;
        let mut events = Vec::new();
        if let Some(text) = summary {
            events.push(next_event(
                ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_USER_MESSAGE,
                &UserMessagePayload {
                    text,
                    attachments: Vec::new(),
                },
                now,
            )?);
        }

        let updated_status = maybe_wake_status(
            &loaded.ticket,
            WaitingReason::HumanTakeover,
            "resumed_from_human_takeover",
            &mut seq,
            &mut events,
            now,
        )?;

        self.commit_control_update(
            loaded.ticket,
            loaded.checkpoint,
            updated_status,
            None,
            None,
            events,
            Vec::new(),
            Vec::new(),
            seq,
            now,
        )
        .await
    }

    /// 执行工单急停：擦除内存凭据、调用远端 `emergency_stop` + `release` 并将工单落盘为 `Closed(Aborted)`。
    ///
    /// 即使远端返回 `Uncertain` 或传输错误，工单仍安全结案为 `Closed(Aborted)`，
    /// 且远端会话保留 `RemoteSessionStatus::Uncertain` 供外层调度器后续重试释放。
    ///
    /// # Errors
    ///
    /// 当工单不存在或存储层落盘失败时返回 [`EngineError`]。
    pub async fn emergency_stop(
        &self,
        ticket_id: &TicketId,
        reason: impl Into<String>,
    ) -> Result<EmergencyStopOutcome, EngineError> {
        self.dispose_access_code(ticket_id);

        let loaded = self.load_ticket_state(ticket_id).await?;
        let now = self.clock.now();
        let reason_text = reason.into();

        let mut updated_session = loaded.ticket.remote_session.clone();
        let mut checkpoint = loaded.checkpoint;
        let (stop_confirmation, release_confirmation, session_changed) = self
            .stop_and_release_remote_session(
                &mut updated_session,
                &mut checkpoint,
                &reason_text,
                now,
            )
            .await?;

        let mut seq = loaded.ticket.last_event_seq;
        let mut events = Vec::new();
        if session_changed {
            events.push(next_event(
                ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_REMOTE_SESSION_CHANGED,
                &json!({
                    "status": updated_session.status,
                    "session_id": updated_session.session_id,
                    "generation": updated_session.generation,
                    "release_outcome": updated_session.release_outcome,
                    "reason": "emergency_stop",
                }),
                now,
            )?);
        }

        let updated_status = if loaded.ticket.status.is_closed() {
            None
        } else {
            let next_status = loaded
                .ticket
                .status
                .transition_to(TicketStatus::Closed(CloseOutcome::Aborted))?;
            events.push(next_event(
                ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_STATUS_CHANGED,
                &StatusChangedPayload {
                    from: loaded.ticket.status,
                    to: next_status,
                    reason: format!("emergency_stop: {reason_text}"),
                },
                now,
            )?);
            Some(next_status)
        };

        let ticket = self
            .commit_control_update(
                loaded.ticket,
                checkpoint,
                updated_status,
                None,
                if session_changed {
                    Some(updated_session)
                } else {
                    None
                },
                events,
                Vec::new(),
                Vec::new(),
                seq,
                now,
            )
            .await?;

        let notification_error = self
            .notify_best_effort(NotificationEvent {
                ticket_id: ticket.ticket_id.clone(),
                run_id: ticket.active_run_id.clone(),
                severity: NotificationSeverity::Critical,
                title: "工单已触发急停并中止".to_owned(),
                message: reason_text,
                waiting_reason: None,
                occurred_at: now,
            })
            .await;

        Ok(EmergencyStopOutcome {
            ticket,
            stop_confirmation,
            release_confirmation,
            notification_error,
        })
    }

    /// 独立记录人工最终确认状态（`ConfirmedResolved` / `MarkedUnresolved` / `Reopened`）。
    ///
    /// 当选择 `Reopened` 且工单已结案时，会同步调用 [`TicketStatus::reopen`] 恢复运行态；
    /// 其他确认操作不覆盖 AI 侧既有 [`CloseOutcome`]。
    ///
    /// # Errors
    ///
    /// 当人工确认状态迁移非法或存储层落盘失败时返回 [`EngineError`]。
    pub async fn record_human_confirmation(
        &self,
        ticket_id: &TicketId,
        confirmation: HumanResolutionConfirmation,
        note: Option<String>,
    ) -> Result<TicketRecord, EngineError> {
        let loaded = self.load_ticket_state(ticket_id).await?;
        let next_confirmation = loaded
            .ticket
            .human_confirmation
            .transition_to(confirmation)?;

        let now = self.clock.now();
        let mut seq = loaded.ticket.last_event_seq;
        let mut events = vec![next_event(
            ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_HUMAN_CONFIRMATION,
            &json!({ "confirmation": next_confirmation, "note": note }),
            now,
        )?];

        let updated_status = if next_confirmation == HumanResolutionConfirmation::Reopened
            && loaded.ticket.status.is_closed()
        {
            let reopened = loaded.ticket.status.reopen()?;
            events.push(next_event(
                ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_STATUS_CHANGED,
                &StatusChangedPayload {
                    from: loaded.ticket.status,
                    to: reopened,
                    reason: "human_reopened".to_owned(),
                },
                now,
            )?);
            Some(reopened)
        } else {
            None
        };

        self.commit_control_update(
            loaded.ticket,
            loaded.checkpoint,
            updated_status,
            Some(next_confirmation),
            None,
            events,
            Vec::new(),
            Vec::new(),
            seq,
            now,
        )
        .await
    }

    // ========================================================================
    // 内部编排辅助方法
    // ========================================================================

    async fn load_ticket_state(
        &self,
        ticket_id: &TicketId,
    ) -> Result<LoadedTicketState, EngineError> {
        let ticket = self
            .store
            .load_ticket(ticket_id)
            .await?
            .ok_or_else(|| EngineError::TicketNotFound(ticket_id.clone()))?;
        let checkpoint = self
            .store
            .load_checkpoint(ticket_id)
            .await?
            .ok_or_else(|| EngineError::CheckpointNotFound(ticket_id.clone()))?;
        let actions = self.store.list_actions(ticket_id).await?;
        let all_events = load_all_events(self.store.as_ref(), ticket_id).await?;
        let projection = rebuild_projection(&all_events)?;

        Ok(LoadedTicketState {
            ticket,
            checkpoint,
            actions,
            projection,
        })
    }

    async fn compute_effective_policy(
        &self,
        projection: &TicketProjection,
    ) -> Result<EffectivePolicy, EngineError> {
        let mut global_rules = projection.global_rules.clone();
        let mut project_rules_list = projection.project_rules.clone();

        let registered: Vec<(ContextSourceId, Arc<dyn ContextProvider>)> =
            read_rwlock(&self.contexts)
                .iter()
                .map(|(k, v)| (k.clone(), Arc::clone(v)))
                .collect();

        for (source_id, provider) in registered {
            let desc = provider.describe().await?;
            match desc.scope {
                ContextScope::Global => {
                    if let Some(rules) = desc.policy_rules {
                        global_rules.max_permission =
                            global_rules.max_permission.min(rules.max_permission);
                        global_rules.forbid_write_actions |= rules.forbid_write_actions;
                        global_rules.forbid_gui_input |= rules.forbid_gui_input;
                        global_rules.forbid_external_data_egress |=
                            rules.forbid_external_data_egress;
                        global_rules.denied_commands.extend(rules.denied_commands);
                    }
                }
                ContextScope::Project => {
                    if projection.selected_context_sources.contains(&source_id)
                        && let Some(rules) = desc.policy_rules
                    {
                        project_rules_list.push(rules);
                    }
                }
            }
        }

        Ok(merge_effective_policy(
            &global_rules,
            &project_rules_list,
            projection.requested_permission,
            projection.candidate_identification_mode,
        ))
    }

    pub(super) async fn apply_circuit_breaker_if_tripped(
        &self,
        loaded: &mut LoadedTicketState,
        budget: &BudgetSpent,
    ) -> Result<Option<StepOutcome>, EngineError> {
        let decision = evaluate_circuit_breakers(budget, &loaded.projection.limits);
        let now = self.clock.now();

        match decision {
            CircuitBreakerDecision::Continue => Ok(None),
            CircuitBreakerDecision::HardStop(reason) => {
                let outcome = self
                    .commit_hard_stop(
                        loaded,
                        json!({ "decision": "hard_stop", "reason": reason }),
                        "hard_cost_cap_exceeded",
                        "触发工单总费用硬上限，已强制中止",
                        now,
                    )
                    .await?;
                Ok(Some(outcome))
            }
            CircuitBreakerDecision::PauseForTopUp(reason) => {
                let outcome = self
                    .commit_breaker_pause(
                        loaded,
                        WaitingReason::BudgetTopUp,
                        json!({ "decision": "pause_for_top_up", "reason": reason }),
                        "budget_soft_limit_reached",
                        "单轮预算达到软上限",
                        "达到单轮步数或耗时软上限，等待用户授权续杯",
                        now,
                    )
                    .await?;
                Ok(Some(outcome))
            }
            CircuitBreakerDecision::PauseNeedNewStrategyOrInfo {
                error_signature,
                consecutive_count,
                threshold,
            } => {
                let detail = format!(
                    "连续 {consecutive_count} 次命中相同错误（{error_signature}），暂停等待新线索或切换策略"
                );
                let outcome = self
                    .commit_breaker_pause(
                        loaded,
                        WaitingReason::NeedInfo,
                        json!({
                            "decision": "pause_need_new_strategy_or_info",
                            "error_signature": error_signature,
                            "consecutive_count": consecutive_count,
                            "threshold": threshold,
                        }),
                        "consecutive_same_errors",
                        "连续相同错误触发熔断暂停",
                        &detail,
                        now,
                    )
                    .await?;
                Ok(Some(outcome))
            }
        }
    }

    async fn commit_hard_stop(
        &self,
        loaded: &mut LoadedTicketState,
        breaker_payload: serde_json::Value,
        reason_code: &str,
        detail: &str,
        now: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        self.dispose_access_code(&loaded.ticket.ticket_id);
        let next_status = loaded
            .ticket
            .status
            .transition_to(TicketStatus::Closed(CloseOutcome::Aborted))?;
        let mut seq = loaded.ticket.last_event_seq;
        let mut events = vec![next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_CIRCUIT_BREAKER,
            &breaker_payload,
            now,
        )?];
        let updated_remote_session = self
            .release_active_remote_session_on_close(loaded, reason_code, &mut seq, &mut events, now)
            .await?;
        events.push(next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_STATUS_CHANGED,
            &StatusChangedPayload {
                from: loaded.ticket.status,
                to: next_status,
                reason: reason_code.to_owned(),
            },
            now,
        )?);

        let commit = self
            .commit_step_simple(
                loaded,
                Some(next_status),
                updated_remote_session,
                events,
                Vec::new(),
                Vec::new(),
                seq,
                now,
            )
            .await?;

        let notification_error = self
            .notify_best_effort(NotificationEvent {
                ticket_id: loaded.ticket.ticket_id.clone(),
                run_id: loaded.ticket.active_run_id.clone(),
                severity: NotificationSeverity::Critical,
                title: "工单触达费用硬上限已硬停机".to_owned(),
                message: detail.to_owned(),
                waiting_reason: None,
                occurred_at: now,
            })
            .await;

        Ok(StepOutcome::Closed {
            outcome: CloseOutcome::Aborted,
            revision: commit.new_revision,
            detail: detail.to_owned(),
            notification_error,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_breaker_pause(
        &self,
        loaded: &mut LoadedTicketState,
        reason: WaitingReason,
        breaker_payload: serde_json::Value,
        reason_code: &str,
        title: &str,
        detail: &str,
        now: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        let next_status = loaded
            .ticket
            .status
            .transition_to(TicketStatus::Waiting(reason))?;
        let mut seq = loaded.ticket.last_event_seq;
        let events = vec![
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_CIRCUIT_BREAKER,
                &breaker_payload,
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
                    reason: reason_code.to_owned(),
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
                Vec::new(),
                Vec::new(),
                seq,
                now,
            )
            .await?;

        let notification_error = self
            .notify_best_effort(NotificationEvent {
                ticket_id: loaded.ticket.ticket_id.clone(),
                run_id: loaded.ticket.active_run_id.clone(),
                severity: NotificationSeverity::ActionRequired,
                title: title.to_owned(),
                message: detail.to_owned(),
                waiting_reason: Some(reason),
                occurred_at: now,
            })
            .await;

        Ok(StepOutcome::Waiting {
            reason,
            revision: commit.new_revision,
            detail: detail.to_owned(),
            notification_error,
        })
    }

    async fn step_model_turn(
        &self,
        loaded: &mut LoadedTicketState,
        policy: &EffectivePolicy,
    ) -> Result<StepOutcome, EngineError> {
        let profile_id = loaded
            .checkpoint
            .active_model_profile
            .clone()
            .ok_or_else(|| EngineError::MissingActiveModel(loaded.ticket.ticket_id.clone()))?;
        let model = read_rwlock(&self.models)
            .get(&profile_id)
            .cloned()
            .ok_or_else(|| EngineError::ModelNotFound(profile_id.clone()))?;

        let caps = model.capabilities();
        if policy.forbid_external_data_egress && caps.data_scope == ModelDataScope::PublicCloud {
            return Err(EngineError::ExternalDataEgressBlocked {
                profile_id,
                data_scope: caps.data_scope,
            });
        }

        if messages_contain_attachments(&loaded.projection.messages) && !caps.supports_vision {
            return self
                .pause_ticket(
                    loaded,
                    WaitingReason::NeedInfo,
                    "active_model_lacks_vision_capability",
                    "当前模型不支持图像视觉输入，请切换支持视觉的模型或移除图像附件",
                )
                .await;
        }

        let model_request = ModelRequest {
            profile_id,
            messages: loaded.projection.messages.clone(),
            tools: builtin_tool_definitions(),
            reasoning_effort: loaded.projection.reasoning_effort,
            max_output_tokens: None,
            idempotency_key: IdempotencyKey::generate(),
        };

        let estimate = model.estimate_cost(&model_request)?;
        let mut projected_budget = loaded.checkpoint.budget_spent.clone();
        projected_budget.estimated_cost_micros = projected_budget
            .estimated_cost_micros
            .saturating_add(estimate.estimated_cost_micros);
        if matches!(
            evaluate_circuit_breakers(&projected_budget, &loaded.projection.limits),
            CircuitBreakerDecision::HardStop(_)
        ) && let Some(closed) = self
            .apply_circuit_breaker_if_tripped(loaded, &projected_budget)
            .await?
        {
            return Ok(closed);
        }

        let started_at = self.clock.now();
        let outcome = model.generate(&model_request).await;
        let finished_at = self.clock.now();
        let elapsed_ms = elapsed_ms_between(started_at, finished_at);

        loaded.checkpoint.budget_spent.round_steps =
            loaded.checkpoint.budget_spent.round_steps.saturating_add(1);
        loaded.checkpoint.budget_spent.total_steps =
            loaded.checkpoint.budget_spent.total_steps.saturating_add(1);
        loaded.checkpoint.budget_spent.round_elapsed_ms = loaded
            .checkpoint
            .budget_spent
            .round_elapsed_ms
            .saturating_add(elapsed_ms);
        loaded.checkpoint.budget_spent.total_elapsed_ms = loaded
            .checkpoint
            .budget_spent
            .total_elapsed_ms
            .saturating_add(elapsed_ms);

        self.handle_model_outcome(loaded, policy, outcome, finished_at)
            .await
    }

    async fn handle_model_outcome(
        &self,
        loaded: &mut LoadedTicketState,
        policy: &EffectivePolicy,
        outcome: Result<ModelCallOutcome, ModelError>,
        finished_at: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        match outcome {
            Ok(ModelCallOutcome::Completed(response)) => {
                loaded.checkpoint.budget_spent.confirmed_cost_micros = loaded
                    .checkpoint
                    .budget_spent
                    .confirmed_cost_micros
                    .saturating_add(response.usage.actual_cost_micros);
                self.handle_model_response(loaded, policy, response, finished_at)
                    .await
            }
            Ok(ModelCallOutcome::CancelledBeforeDispatch { reason }) => {
                let mut seq = loaded.ticket.last_event_seq;
                let event = next_event(
                    &loaded.ticket.ticket_id,
                    &loaded.ticket.active_run_id,
                    &mut seq,
                    EVENT_ASSISTANT_MESSAGE,
                    &AssistantMessagePayload {
                        text: Some(format!("模型调用发车前已取消：{reason}")),
                        tool_calls: Vec::new(),
                        finish_reason: "cancelled_before_dispatch".to_owned(),
                    },
                    finished_at,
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
                        finished_at,
                    )
                    .await?;
                Ok(StepOutcome::Progressed {
                    revision: commit.new_revision,
                    summary: format!("模型调用在发出前已取消（零费用）：{reason}"),
                    notification_error: None,
                })
            }
            Ok(ModelCallOutcome::UncertainBilling {
                estimated_cost,
                reason,
            }) => {
                loaded.checkpoint.budget_spent.estimated_cost_micros = loaded
                    .checkpoint
                    .budget_spent
                    .estimated_cost_micros
                    .saturating_add(estimated_cost.estimated_cost_micros);
                self.record_model_failure_and_check_breakers(
                    loaded,
                    "model_uncertain_billing",
                    json!({
                        "event": "uncertain_billing_recorded",
                        "estimated_cost_micros": estimated_cost.estimated_cost_micros,
                        "reason": reason,
                    }),
                    format!("模型调用账单未知，已保守记入预估费用：{reason}"),
                    finished_at,
                )
                .await
            }
            Err(model_err) => {
                let sig = model_error_signature(&model_err);
                self.record_model_failure_and_check_breakers(
                    loaded,
                    sig,
                    json!({
                        "event": "model_error",
                        "error_signature": sig,
                        "detail": model_err.to_string(),
                    }),
                    format!("模型调用失败（{sig}）：{model_err}"),
                    finished_at,
                )
                .await
            }
        }
    }

    async fn record_model_failure_and_check_breakers(
        &self,
        loaded: &mut LoadedTicketState,
        error_signature: &str,
        payload: serde_json::Value,
        summary: String,
        finished_at: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        loaded.checkpoint.budget_spent =
            record_error_observation(&loaded.checkpoint.budget_spent, Some(error_signature));
        let mut seq = loaded.ticket.last_event_seq;
        let event = next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_CIRCUIT_BREAKER,
            &payload,
            finished_at,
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
                finished_at,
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
            summary,
            notification_error: None,
        })
    }

    async fn handle_model_response(
        &self,
        loaded: &mut LoadedTicketState,
        policy: &EffectivePolicy,
        response: ModelResponse,
        now: DateTime<Utc>,
    ) -> Result<StepOutcome, EngineError> {
        let mut seq = loaded.ticket.last_event_seq;
        let assistant_event = next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_ASSISTANT_MESSAGE,
            &AssistantMessagePayload {
                text: response.text.clone(),
                tool_calls: response.tool_calls.clone(),
                finish_reason: response.finish_reason,
            },
            now,
        )?;

        let _ = self
            .commit_step_simple(
                loaded,
                None,
                None,
                vec![assistant_event],
                Vec::new(),
                Vec::new(),
                seq,
                now,
            )
            .await?;

        if response.tool_calls.is_empty() {
            let reason = if loaded.projection.candidate_identification_mode {
                WaitingReason::NeedContextSelection
            } else {
                WaitingReason::NeedInfo
            };
            let detail = response
                .text
                .unwrap_or_else(|| "模型已输出回复，等待用户进一步确认".to_owned());
            return self
                .pause_ticket(loaded, reason, "model_awaiting_user_input", &detail)
                .await;
        }

        let mut last_summary = String::new();
        for tool_call in response.tool_calls {
            match self.dispatch_tool_call(loaded, policy, tool_call).await? {
                StepOutcome::Progressed { summary, .. } => {
                    last_summary = summary;
                }
                outcome @ (StepOutcome::Waiting { .. }
                | StepOutcome::Closed { .. }
                | StepOutcome::RecoveredUnknownActions { .. }) => return Ok(outcome),
            }
        }

        let current_budget = loaded.checkpoint.budget_spent.clone();
        if let Some(tripped) = self
            .apply_circuit_breaker_if_tripped(loaded, &current_budget)
            .await?
        {
            return Ok(tripped);
        }

        Ok(StepOutcome::Progressed {
            revision: loaded.ticket.revision,
            summary: last_summary,
            notification_error: None,
        })
    }

    async fn dispatch_tool_call(
        &self,
        loaded: &mut LoadedTicketState,
        policy: &EffectivePolicy,
        tool_call: ToolCallRequest,
    ) -> Result<StepOutcome, EngineError> {
        match tool_call.name.as_str() {
            TOOL_FINISH_TICKET => self.handle_finish_ticket_tool(loaded, tool_call).await,
            TOOL_REQUEST_USER_INFO => {
                let prompt = tool_call
                    .arguments
                    .get("prompt")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("请补充问题线索")
                    .to_owned();
                self.pause_ticket(
                    loaded,
                    WaitingReason::NeedInfo,
                    "model_requested_info",
                    &prompt,
                )
                .await
            }
            TOOL_REQUEST_CONTEXT_SELECTION => {
                let prompt = tool_call
                    .arguments
                    .get("prompt")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("请确认该工单归属的目标项目背景")
                    .to_owned();
                self.pause_ticket(
                    loaded,
                    WaitingReason::NeedContextSelection,
                    "model_requested_context_selection",
                    &prompt,
                )
                .await
            }
            TOOL_CONTEXT_BOOTSTRAP | TOOL_CONTEXT_SEARCH | TOOL_CONTEXT_READ => {
                self.handle_context_tool(loaded, tool_call).await
            }
            TOOL_RECONCILE_UNKNOWN_ACTION => self.handle_reconcile_tool(loaded, tool_call).await,
            TOOL_REMOTE_ACTION => {
                self.handle_remote_action_tool(loaded, policy, tool_call)
                    .await
            }
            unknown => {
                let now = self.clock.now();
                let mut seq = loaded.ticket.last_event_seq;
                let event = next_event(
                    &loaded.ticket.ticket_id,
                    &loaded.ticket.active_run_id,
                    &mut seq,
                    EVENT_TOOL_RESULT,
                    &ToolResultPayload {
                        response: ToolCallResponse {
                            call_id: tool_call.call_id,
                            name: unknown.to_owned(),
                            output: json!({ "error": "unknown_tool", "tool_name": unknown }),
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
                    summary: format!("拒绝未知工具调用：{unknown}"),
                    notification_error: None,
                })
            }
        }
    }

    async fn handle_finish_ticket_tool(
        &self,
        loaded: &mut LoadedTicketState,
        tool_call: ToolCallRequest,
    ) -> Result<StepOutcome, EngineError> {
        let args: FinishTicketToolArgs = serde_json::from_value(tool_call.arguments)
            .map_err(|e| EngineError::Serialization(e.to_string()))?;

        // 离线或正常结案时立即擦除暂存在内存中的远端接入凭据。
        self.dispose_access_code(&loaded.ticket.ticket_id);

        let now = self.clock.now();
        let next_status = loaded
            .ticket
            .status
            .transition_to(TicketStatus::Closed(args.outcome))?;
        let mut seq = loaded.ticket.last_event_seq;
        let mut events = vec![next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_TOOL_RESULT,
            &ToolResultPayload {
                response: ToolCallResponse {
                    call_id: tool_call.call_id,
                    name: TOOL_FINISH_TICKET.to_owned(),
                    output: json!({ "outcome": args.outcome, "summary": args.summary }),
                    is_error: false,
                },
                attachments: Vec::new(),
            },
            now,
        )?];
        let close_reason = format!("model_finished_{:?}", args.outcome);
        let updated_remote_session = self
            .release_active_remote_session_on_close(
                loaded,
                &close_reason,
                &mut seq,
                &mut events,
                now,
            )
            .await?;
        events.push(next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_STATUS_CHANGED,
            &StatusChangedPayload {
                from: loaded.ticket.status,
                to: next_status,
                reason: close_reason,
            },
            now,
        )?);

        let commit = self
            .commit_step_simple(
                loaded,
                Some(next_status),
                updated_remote_session,
                events,
                Vec::new(),
                Vec::new(),
                seq,
                now,
            )
            .await?;

        let notification_error = self
            .notify_best_effort(NotificationEvent {
                ticket_id: loaded.ticket.ticket_id.clone(),
                run_id: loaded.ticket.active_run_id.clone(),
                severity: NotificationSeverity::Info,
                title: "工单已完成诊断/处理并结案".to_owned(),
                message: args.summary.clone(),
                waiting_reason: None,
                occurred_at: now,
            })
            .await;

        Ok(StepOutcome::Closed {
            outcome: args.outcome,
            revision: commit.new_revision,
            detail: args.summary,
            notification_error,
        })
    }

    async fn handle_context_tool(
        &self,
        loaded: &mut LoadedTicketState,
        tool_call: ToolCallRequest,
    ) -> Result<StepOutcome, EngineError> {
        let exec = match tool_call.name.as_str() {
            TOOL_CONTEXT_BOOTSTRAP => {
                self.run_context_bootstrap(loaded, tool_call.arguments)
                    .await?
            }
            TOOL_CONTEXT_SEARCH => self.run_context_search(loaded, tool_call.arguments).await?,
            TOOL_CONTEXT_READ => self.run_context_read(loaded, tool_call.arguments).await?,
            _ => unreachable!("handle_context_tool 仅处理 context_* 工具"),
        };

        if let Some(ctx_ref) = exec.context_ref {
            merge_context_ref(&mut loaded.checkpoint.context_refs, ctx_ref);
        }
        if !exec.is_error {
            loaded.checkpoint.budget_spent =
                record_error_observation(&loaded.checkpoint.budget_spent, None);
        }

        let now = self.clock.now();
        let mut seq = loaded.ticket.last_event_seq;
        let events = vec![
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_CONTEXT_LOADED,
                &json!({
                    "tool": tool_call.name,
                    "source_id": exec.source_id,
                    "is_error": exec.is_error,
                }),
                now,
            )?,
            next_event(
                &loaded.ticket.ticket_id,
                &loaded.ticket.active_run_id,
                &mut seq,
                EVENT_TOOL_RESULT,
                &ToolResultPayload {
                    response: ToolCallResponse {
                        call_id: tool_call.call_id,
                        name: tool_call.name.clone(),
                        output: exec.output,
                        is_error: exec.is_error,
                    },
                    attachments: Vec::new(),
                },
                now,
            )?,
        ];

        let commit = self
            .commit_step_simple(loaded, None, None, events, Vec::new(), Vec::new(), seq, now)
            .await?;

        Ok(StepOutcome::Progressed {
            revision: commit.new_revision,
            summary: format!("已执行背景只读检索工具：{}", tool_call.name),
            notification_error: None,
        })
    }

    async fn run_context_bootstrap(
        &self,
        loaded: &LoadedTicketState,
        arguments: serde_json::Value,
    ) -> Result<ContextToolExecution, EngineError> {
        let args: ContextBootstrapToolArgs = serde_json::from_value(arguments)
            .map_err(|e| EngineError::Serialization(e.to_string()))?;
        let Some(provider) = self
            .get_allowed_context_provider(loaded, &args.source_id)
            .await
        else {
            return Ok(ContextToolExecution {
                output: json!({ "error": format!("未授权或未注册的背景来源：{}", args.source_id) }),
                source_id: args.source_id,
                context_ref: None,
                is_error: true,
            });
        };

        Ok(match provider.bootstrap().await {
            Ok(boot) => ContextToolExecution {
                source_id: args.source_id,
                output: json!({
                    "source_id": boot.source_id,
                    "version": boot.version,
                    "summary": boot.summary,
                    "entry_doc_refs": boot.entry_doc_refs,
                }),
                context_ref: Some(ContextRef {
                    source_id: boot.source_id,
                    version: boot.version,
                    cursor: None,
                    selected_doc_refs: boot.entry_doc_refs,
                }),
                is_error: false,
            },
            Err(err) => ContextToolExecution {
                source_id: args.source_id,
                output: json!({ "error": err.to_string() }),
                context_ref: None,
                is_error: true,
            },
        })
    }

    async fn run_context_search(
        &self,
        loaded: &LoadedTicketState,
        arguments: serde_json::Value,
    ) -> Result<ContextToolExecution, EngineError> {
        let args: ContextSearchToolArgs = serde_json::from_value(arguments)
            .map_err(|e| EngineError::Serialization(e.to_string()))?;
        let Some(provider) = self
            .get_allowed_context_provider(loaded, &args.source_id)
            .await
        else {
            return Ok(ContextToolExecution {
                output: json!({ "error": format!("未授权或未注册的背景来源：{}", args.source_id) }),
                source_id: args.source_id,
                context_ref: None,
                is_error: true,
            });
        };

        let version = provider
            .describe()
            .await
            .map_or_else(|_| "unknown".to_owned(), |d| d.version);
        Ok(
            match provider
                .search(&args.query, args.cursor.as_deref(), args.limit)
                .await
            {
                Ok(page) => {
                    let refs: Vec<String> = page.items.iter().map(|i| i.doc_ref.clone()).collect();
                    ContextToolExecution {
                        source_id: args.source_id.clone(),
                        output: json!({
                            "items": page.items,
                            "has_more": page.has_more,
                            "next_cursor": page.next_cursor,
                        }),
                        context_ref: Some(ContextRef {
                            source_id: args.source_id,
                            version,
                            cursor: page.next_cursor,
                            selected_doc_refs: refs,
                        }),
                        is_error: false,
                    }
                }
                Err(err) => ContextToolExecution {
                    source_id: args.source_id,
                    output: json!({ "error": err.to_string() }),
                    context_ref: None,
                    is_error: true,
                },
            },
        )
    }

    async fn run_context_read(
        &self,
        loaded: &LoadedTicketState,
        arguments: serde_json::Value,
    ) -> Result<ContextToolExecution, EngineError> {
        let args: ContextReadToolArgs = serde_json::from_value(arguments)
            .map_err(|e| EngineError::Serialization(e.to_string()))?;
        let Some(provider) = self
            .get_allowed_context_provider(loaded, &args.source_id)
            .await
        else {
            return Ok(ContextToolExecution {
                output: json!({ "error": format!("未授权或未注册的背景来源：{}", args.source_id) }),
                source_id: args.source_id,
                context_ref: None,
                is_error: true,
            });
        };

        let version = provider
            .describe()
            .await
            .map_or_else(|_| "unknown".to_owned(), |d| d.version);
        Ok(
            match provider
                .read(&args.doc_ref, args.cursor.as_deref(), args.max_chars)
                .await
            {
                Ok(chunk) => ContextToolExecution {
                    source_id: args.source_id.clone(),
                    output: json!({
                        "doc_ref": chunk.doc_ref,
                        "content": chunk.content,
                        "truncated": chunk.truncated,
                        "next_cursor": chunk.next_cursor,
                    }),
                    context_ref: Some(ContextRef {
                        source_id: args.source_id,
                        version,
                        cursor: chunk.next_cursor,
                        selected_doc_refs: vec![chunk.doc_ref],
                    }),
                    is_error: false,
                },
                Err(err) => ContextToolExecution {
                    source_id: args.source_id,
                    output: json!({ "error": err.to_string() }),
                    context_ref: None,
                    is_error: true,
                },
            },
        )
    }

    async fn get_allowed_context_provider(
        &self,
        loaded: &LoadedTicketState,
        source_id: &ContextSourceId,
    ) -> Option<Arc<dyn ContextProvider>> {
        let provider = read_rwlock(&self.contexts).get(source_id).cloned()?;
        let explicitly_allowed = loaded
            .projection
            .selected_context_sources
            .contains(source_id)
            || (loaded.projection.candidate_identification_mode
                && loaded
                    .projection
                    .candidate_context_sources
                    .contains(source_id));
        if explicitly_allowed {
            return Some(provider);
        }

        // 未显式选中或不在候选白名单内时，仅允许访问全局强制背景（ContextScope::Global）。
        match provider.describe().await {
            Ok(desc) if desc.scope == ContextScope::Global => Some(provider),
            Ok(_) | Err(_) => None,
        }
    }

    async fn handle_reconcile_tool(
        &self,
        loaded: &mut LoadedTicketState,
        tool_call: ToolCallRequest,
    ) -> Result<StepOutcome, EngineError> {
        let args: ReconcileToolArgs = serde_json::from_value(tool_call.arguments)
            .map_err(|e| EngineError::Serialization(e.to_string()))?;
        let now = self.clock.now();

        match prepare_reconciliation(
            loaded,
            &args.unknown_action_id,
            &args.reconciled_by_action_id,
            args.final_status,
            args.summary,
            now,
        ) {
            Ok(mut prepared) => {
                remove_pending_snapshot(&mut prepared.checkpoint, &args.unknown_action_id);
                loaded.checkpoint = prepared.checkpoint;
                prepared.events.push(next_event(
                    &loaded.ticket.ticket_id,
                    &loaded.ticket.active_run_id,
                    &mut prepared.seq,
                    EVENT_TOOL_RESULT,
                    &ToolResultPayload {
                        response: ToolCallResponse {
                            call_id: tool_call.call_id,
                            name: TOOL_RECONCILE_UNKNOWN_ACTION.to_owned(),
                            output: json!({
                                "reconciled": true,
                                "unknown_action_id": args.unknown_action_id,
                                "final_status": args.final_status,
                            }),
                            is_error: false,
                        },
                        attachments: Vec::new(),
                    },
                    now,
                )?);
                let commit = self
                    .commit_step_simple(
                        loaded,
                        None,
                        None,
                        prepared.events,
                        vec![prepared.action],
                        Vec::new(),
                        prepared.seq,
                        now,
                    )
                    .await?;
                Ok(StepOutcome::Progressed {
                    revision: commit.new_revision,
                    summary: format!("已核对并收敛 Unknown 动作：{}", args.unknown_action_id),
                    notification_error: None,
                })
            }
            Err(err) => {
                let mut seq = loaded.ticket.last_event_seq;
                let event = next_event(
                    &loaded.ticket.ticket_id,
                    &loaded.ticket.active_run_id,
                    &mut seq,
                    EVENT_TOOL_RESULT,
                    &ToolResultPayload {
                        response: ToolCallResponse {
                            call_id: tool_call.call_id,
                            name: TOOL_RECONCILE_UNKNOWN_ACTION.to_owned(),
                            output: json!({ "error": err.to_string() }),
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
                    summary: format!("核对收敛失败：{err}"),
                    notification_error: None,
                })
            }
        }
    }

    pub(super) async fn pause_ticket(
        &self,
        loaded: &mut LoadedTicketState,
        reason: WaitingReason,
        reason_code: &str,
        detail: &str,
    ) -> Result<StepOutcome, EngineError> {
        let now = self.clock.now();
        let next_status = loaded
            .ticket
            .status
            .transition_to(TicketStatus::Waiting(reason))?;
        let mut seq = loaded.ticket.last_event_seq;
        let event = next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            &mut seq,
            EVENT_STATUS_CHANGED,
            &StatusChangedPayload {
                from: loaded.ticket.status,
                to: next_status,
                reason: reason_code.to_owned(),
            },
            now,
        )?;

        let commit = self
            .commit_step_simple(
                loaded,
                Some(next_status),
                None,
                vec![event],
                Vec::new(),
                Vec::new(),
                seq,
                now,
            )
            .await?;

        let notification_error = self
            .notify_best_effort(NotificationEvent {
                ticket_id: loaded.ticket.ticket_id.clone(),
                run_id: loaded.ticket.active_run_id.clone(),
                severity: NotificationSeverity::ActionRequired,
                title: format!("工单暂停等待（{reason:?}）"),
                message: detail.to_owned(),
                waiting_reason: Some(reason),
                occurred_at: now,
            })
            .await;

        Ok(StepOutcome::Waiting {
            reason,
            revision: commit.new_revision,
            detail: detail.to_owned(),
            notification_error,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn commit_step_simple(
        &self,
        loaded: &mut LoadedTicketState,
        updated_status: Option<TicketStatus>,
        updated_remote_session: Option<RemoteSessionRecord>,
        events: Vec<TicketEvent>,
        actions: Vec<ActionRecord>,
        approvals: Vec<ApprovalRecord>,
        seq: EventSeq,
        now: DateTime<Utc>,
    ) -> Result<CommitStepResult, EngineError> {
        let next_rev = loaded
            .ticket
            .revision
            .next()
            .map_err(|_| EngineError::SequenceOverflow)?;
        loaded.checkpoint.revision = next_rev;
        loaded.checkpoint.last_event_seq = seq;
        loaded.checkpoint.updated_at = now;

        let commit = self
            .commit_with_recovery(CommitStepRequest {
                ticket_id: loaded.ticket.ticket_id.clone(),
                expected_version: loaded.ticket.revision,
                idempotency_key: IdempotencyKey::generate(),
                updated_status,
                updated_human_confirmation: None,
                updated_remote_session: updated_remote_session.clone(),
                events,
                actions: actions.clone(),
                approvals,
                checkpoint: loaded.checkpoint.clone(),
            })
            .await?;

        loaded.ticket.revision = commit.new_revision;
        loaded.ticket.last_event_seq = commit.last_event_seq;
        loaded.ticket.updated_at = now;
        if let Some(status) = updated_status {
            loaded.ticket.status = status;
        }
        if let Some(remote_session) = updated_remote_session {
            loaded.ticket.remote_session = remote_session;
        }
        for updated_action in actions {
            if let Some(existing) = loaded
                .actions
                .iter_mut()
                .find(|a| a.action_id == updated_action.action_id)
            {
                *existing = updated_action;
            } else {
                loaded.actions.push(updated_action);
            }
        }

        Ok(commit)
    }

    #[allow(clippy::too_many_arguments)]
    async fn commit_control_update(
        &self,
        mut ticket: TicketRecord,
        mut checkpoint: Checkpoint,
        updated_status: Option<TicketStatus>,
        updated_human_confirmation: Option<HumanResolutionConfirmation>,
        updated_remote_session: Option<RemoteSessionRecord>,
        events: Vec<TicketEvent>,
        actions: Vec<ActionRecord>,
        approvals: Vec<ApprovalRecord>,
        seq: EventSeq,
        now: DateTime<Utc>,
    ) -> Result<TicketRecord, EngineError> {
        let next_rev = ticket
            .revision
            .next()
            .map_err(|_| EngineError::SequenceOverflow)?;
        checkpoint.revision = next_rev;
        checkpoint.last_event_seq = seq;
        checkpoint.updated_at = now;

        let commit = self
            .commit_with_recovery(CommitStepRequest {
                ticket_id: ticket.ticket_id.clone(),
                expected_version: ticket.revision,
                idempotency_key: IdempotencyKey::generate(),
                updated_status,
                updated_human_confirmation,
                updated_remote_session: updated_remote_session.clone(),
                events,
                actions,
                approvals,
                checkpoint,
            })
            .await?;

        ticket.revision = commit.new_revision;
        ticket.last_event_seq = commit.last_event_seq;
        ticket.updated_at = now;
        if let Some(status) = updated_status {
            ticket.status = status;
        }
        if let Some(conf) = updated_human_confirmation {
            ticket.human_confirmation = conf;
        }
        if let Some(remote_session) = updated_remote_session {
            ticket.remote_session = remote_session;
        }
        Ok(ticket)
    }

    async fn commit_with_recovery(
        &self,
        request: CommitStepRequest,
    ) -> Result<CommitStepResult, EngineError> {
        let ticket_id = request.ticket_id.clone();
        let idempotency_key = request.idempotency_key.clone();

        match self.store.commit_step(request).await {
            Ok(result) => Ok(result),
            Err(
                err @ (StoreError::DuplicateIdempotencyKey { .. }
                | StoreError::Backend(_)
                | StoreError::VersionConflict { .. }),
            ) => {
                if let Some(recovered) = self
                    .store
                    .lookup_commit(&ticket_id, &idempotency_key)
                    .await?
                {
                    Ok(recovered)
                } else {
                    Err(EngineError::Store(err))
                }
            }
            Err(other) => Err(EngineError::Store(other)),
        }
    }

    pub(super) async fn notify_best_effort(
        &self,
        event: NotificationEvent,
    ) -> Option<NotificationError> {
        let notifier = self.notifier.as_ref()?;
        notifier.notify(&event).await.err()
    }
}

fn append_takeover_executing_events(
    loaded: &LoadedTicketState,
    updated_actions: &[ActionRecord],
    seq: &mut EventSeq,
    events: &mut Vec<TicketEvent>,
    now: DateTime<Utc>,
) -> Result<(), EngineError> {
    for action in updated_actions {
        events.push(next_event(
            &loaded.ticket.ticket_id,
            &loaded.ticket.active_run_id,
            seq,
            EVENT_ACTION_STATE_CHANGED,
            &ActionStateChangedPayload {
                action_id: action.action_id.clone(),
                from: Some(ActionStatus::Executing),
                to: action.status,
                reason: "human_takeover_from_executing".to_owned(),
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
            seq,
            EVENT_TOOL_RESULT,
            &ToolResultPayload {
                response: ToolCallResponse {
                    call_id,
                    name: TOOL_REMOTE_ACTION.to_owned(),
                    output: json!({
                        "status": action.status,
                        "action_id": action.action_id,
                        "requires_readonly_reconciliation": action.requires_readonly_reconciliation(),
                        "reason": "人工接管中断执行中动作：结果未知，禁止自动重放，写操作前须先只读核对",
                    }),
                    is_error: true,
                },
                attachments: Vec::new(),
            },
            now,
        )?);
    }
    Ok(())
}

fn maybe_wake_status(
    ticket: &TicketRecord,
    expected_wait: WaitingReason,
    reason: &str,
    seq: &mut EventSeq,
    events: &mut Vec<TicketEvent>,
    now: DateTime<Utc>,
) -> Result<Option<TicketStatus>, EngineError> {
    if ticket.status != TicketStatus::Waiting(expected_wait) {
        return Ok(None);
    }
    let next_status = ticket.status.transition_to(TicketStatus::Running)?;
    events.push(next_event(
        &ticket.ticket_id,
        &ticket.active_run_id,
        seq,
        EVENT_STATUS_CHANGED,
        &StatusChangedPayload {
            from: ticket.status,
            to: next_status,
            reason: reason.to_owned(),
        },
        now,
    )?);
    Ok(Some(next_status))
}

fn merge_context_ref(context_refs: &mut Vec<ContextRef>, incoming: ContextRef) {
    if let Some(existing) = context_refs
        .iter_mut()
        .find(|c| c.source_id == incoming.source_id)
    {
        existing.version = incoming.version;
        existing.cursor = incoming.cursor;
        for doc in incoming.selected_doc_refs {
            if !existing.selected_doc_refs.contains(&doc) {
                existing.selected_doc_refs.push(doc);
            }
        }
    } else {
        context_refs.push(incoming);
    }
}

fn prepare_reconciliation(
    loaded: &LoadedTicketState,
    unknown_action_id: &ActionId,
    reconciled_by_action_id: &ActionId,
    final_status: ActionStatus,
    summary: String,
    now: DateTime<Utc>,
) -> Result<PreparedReconciliation, EngineError> {
    let mut unknown_action = loaded
        .actions
        .iter()
        .find(|a| &a.action_id == unknown_action_id)
        .cloned()
        .ok_or_else(|| EngineError::ActionNotFound(unknown_action_id.clone()))?;

    if unknown_action.status != ActionStatus::Unknown {
        return Err(EngineError::InvalidOperation(format!(
            "动作 {} 当前状态为 {:?}，并非 Unknown",
            unknown_action.action_id, unknown_action.status
        )));
    }

    let verifier = loaded
        .actions
        .iter()
        .find(|a| &a.action_id == reconciled_by_action_id)
        .ok_or_else(|| EngineError::ActionNotFound(reconciled_by_action_id.clone()))?;

    if verifier.kind != ActionKind::ReadOnly || verifier.status != ActionStatus::Succeeded {
        return Err(EngineError::InvalidOperation(
            "仅允许使用已成功执行的 ReadOnly 核对动作来收敛 Unknown 写操作".to_owned(),
        ));
    }

    unknown_action.transition_status(final_status, now)?;
    unknown_action.reconciled_by_action_id = Some(reconciled_by_action_id.clone());

    let mut checkpoint = loaded.checkpoint.clone();
    checkpoint.verified_facts.push(VerifiedFact {
        fact_id: format!("reconcile-{}", unknown_action.action_id),
        summary: summary.clone(),
        source_action_id: Some(reconciled_by_action_id.clone()),
        observed_at: now,
    });

    let mut seq = loaded.ticket.last_event_seq;
    let event = next_event(
        &loaded.ticket.ticket_id,
        &loaded.ticket.active_run_id,
        &mut seq,
        EVENT_ACTION_STATE_CHANGED,
        &ActionStateChangedPayload {
            action_id: unknown_action.action_id.clone(),
            from: Some(ActionStatus::Unknown),
            to: final_status,
            reason: summary,
            reconciled_by_action_id: Some(reconciled_by_action_id.clone()),
        },
        now,
    )?;

    Ok(PreparedReconciliation {
        action: unknown_action,
        checkpoint,
        events: vec![event],
        seq,
    })
}
