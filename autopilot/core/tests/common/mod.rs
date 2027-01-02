#![allow(dead_code)]

use async_trait::async_trait;
use chrono::{DateTime, Duration, TimeZone, Utc};
use remoteops_autopilot_core::{
    ActionExecutionContext, ActionRecord, ApprovalId, ApprovalRecord, Checkpoint, Clock,
    CommitStepRequest, CommitStepResult, ContextBootstrap, ContextError, ContextProvider,
    ContextScope, ContextSourceDescriptor, ContextSourceId, ControlConfirmation, CostEstimate,
    DeviceId, EventSeq, ExecutionGrant, IdempotencyKey, ModelCallOutcome, ModelCapabilities,
    ModelDataScope, ModelError, ModelProfileId, ModelProvider, ModelRequest, ModelResponse,
    ModelUsage, NotificationError, NotificationEvent, Notifier, PairResult, ReadChunk,
    ReasoningEffort, RemoteAccessCode, RemoteActionRequest, RemoteActionResult, RemoteCapabilities,
    RemoteChannelKind, RemoteError, RemoteExecutor, RemoteInteractionState, RemoteSessionRecord,
    SearchHit, SearchPage, SessionGeneration, SessionId, StoreError, TicketEvent, TicketId,
    TicketRecord, TicketStore, ToolCallRequest,
};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

pub type BeforeExecuteHook =
    Arc<dyn Fn(&ActionExecutionContext, &RemoteActionRequest) + Send + Sync>;

/// 可控手工时钟（消除真实 sleep 与时间抖动）。
pub struct ManualClock {
    now: Mutex<DateTime<Utc>>,
}

impl ManualClock {
    #[must_use]
    pub fn fixed() -> Self {
        let base = Utc
            .with_ymd_and_hms(2027, 1, 1, 10, 0, 0)
            .single()
            .expect("固定 UTC 测试时间合法");
        Self {
            now: Mutex::new(base),
        }
    }

    pub fn advance_secs(&self, secs: i64) {
        let mut guard = self.now.lock().expect("lock clock");
        *guard += Duration::seconds(secs);
    }

    pub fn advance_ms(&self, ms: i64) {
        let mut guard = self.now.lock().expect("lock clock");
        *guard += Duration::milliseconds(ms);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().expect("lock clock")
    }
}

// ============================================================================
// InMemoryTicketStore（严格乐观锁 + 幂等键 + lookup_commit + 故障注入）
// ============================================================================

#[derive(Default)]
struct StoreInner {
    tickets: HashMap<TicketId, TicketRecord>,
    checkpoints: HashMap<TicketId, Checkpoint>,
    events: HashMap<TicketId, Vec<TicketEvent>>,
    actions: HashMap<TicketId, Vec<ActionRecord>>,
    approvals: HashMap<ApprovalId, ApprovalRecord>,
    commits: HashMap<(TicketId, IdempotencyKey), CommitStepResult>,
    drop_next_commit_response: bool,
    bump_revision_before_next_commit: Option<TicketId>,
    lookup_commit_calls: usize,
}

#[derive(Default)]
pub struct InMemoryTicketStore {
    inner: Mutex<StoreInner>,
}

impl InMemoryTicketStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 故障注入：下一次 `commit_step` 实际原子落盘，但模拟响应丢失返回 `StoreError::Backend`。
    pub fn inject_lost_response_on_next_commit(&self) {
        self.inner
            .lock()
            .expect("lock store")
            .drop_next_commit_response = true;
    }

    /// 故障注入：在下一次 `commit_step` 校验前模拟并发写入者递增工单版本号，触发 `VersionConflict`。
    pub fn inject_concurrent_bump_on_next_commit(&self, ticket_id: TicketId) {
        self.inner
            .lock()
            .expect("lock store")
            .bump_revision_before_next_commit = Some(ticket_id);
    }

    #[must_use]
    pub fn lookup_commit_call_count(&self) -> usize {
        self.inner.lock().expect("lock store").lookup_commit_calls
    }

    /// 模拟崩溃：直接更新指定工单的持久化远端会话与快照（供重启恢复测试使用）。
    pub fn inject_remote_session(&self, ticket_id: &TicketId, remote_session: RemoteSessionRecord) {
        let mut inner = self.inner.lock().expect("lock store");
        if let Some(ticket) = inner.tickets.get_mut(ticket_id) {
            ticket.remote_session = remote_session.clone();
        }
        if let Some(cp) = inner.checkpoints.get_mut(ticket_id) {
            cp.target_device_id = remote_session.target_device_id;
            cp.session_id = remote_session.session_id;
            cp.session_generation = Some(remote_session.generation);
        }
    }

    /// 模拟崩溃：直接把指定动作改写为 `Executing` 并写入 `Checkpoint.pending_actions`（跳过常规完成阶段）。
    pub fn inject_crashed_executing_action(&self, ticket_id: &TicketId, action: &ActionRecord) {
        let mut inner = self.inner.lock().expect("lock store");
        let list = inner.actions.entry(ticket_id.clone()).or_default();
        if let Some(existing) = list.iter_mut().find(|a| a.action_id == action.action_id) {
            *existing = action.clone();
        } else {
            list.push(action.clone());
        }
        if let Some(cp) = inner.checkpoints.get_mut(ticket_id) {
            cp.pending_actions
                .retain(|p| p.action_id != action.action_id);
            cp.pending_actions
                .push(remoteops_autopilot_core::PendingActionSnapshot::from_action_record(action));
        }
    }

    #[must_use]
    pub fn snapshot_actions(&self, ticket_id: &TicketId) -> Vec<ActionRecord> {
        self.inner
            .lock()
            .expect("lock store")
            .actions
            .get(ticket_id)
            .cloned()
            .unwrap_or_default()
    }

    #[must_use]
    pub fn snapshot_approval(&self, approval_id: &ApprovalId) -> Option<ApprovalRecord> {
        self.inner
            .lock()
            .expect("lock store")
            .approvals
            .get(approval_id)
            .cloned()
    }

    #[must_use]
    pub fn snapshot_events(&self, ticket_id: &TicketId) -> Vec<TicketEvent> {
        self.inner
            .lock()
            .expect("lock store")
            .events
            .get(ticket_id)
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl TicketStore for InMemoryTicketStore {
    async fn create_ticket(
        &self,
        ticket: TicketRecord,
        initial_checkpoint: Checkpoint,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().expect("lock store");
        if inner.tickets.contains_key(&ticket.ticket_id) {
            return Err(StoreError::InvalidState(format!(
                "工单已存在：{}",
                ticket.ticket_id
            )));
        }
        let tid = ticket.ticket_id.clone();
        inner.tickets.insert(tid.clone(), ticket);
        inner.checkpoints.insert(tid.clone(), initial_checkpoint);
        inner.events.insert(tid.clone(), Vec::new());
        inner.actions.insert(tid, Vec::new());
        Ok(())
    }

    async fn load_ticket(&self, ticket_id: &TicketId) -> Result<Option<TicketRecord>, StoreError> {
        Ok(self
            .inner
            .lock()
            .expect("lock store")
            .tickets
            .get(ticket_id)
            .cloned())
    }

    async fn load_checkpoint(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<Checkpoint>, StoreError> {
        Ok(self
            .inner
            .lock()
            .expect("lock store")
            .checkpoints
            .get(ticket_id)
            .cloned())
    }

    async fn list_events(
        &self,
        ticket_id: &TicketId,
        after_seq: Option<EventSeq>,
        limit: usize,
    ) -> Result<Vec<TicketEvent>, StoreError> {
        let inner = self.inner.lock().expect("lock store");
        let events = inner.events.get(ticket_id).cloned().unwrap_or_default();
        let filtered = events
            .into_iter()
            .filter(|e| after_seq.is_none_or(|seq| e.seq > seq))
            .take(limit)
            .collect();
        Ok(filtered)
    }

    async fn list_actions(&self, ticket_id: &TicketId) -> Result<Vec<ActionRecord>, StoreError> {
        Ok(self
            .inner
            .lock()
            .expect("lock store")
            .actions
            .get(ticket_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn load_approval(
        &self,
        approval_id: &ApprovalId,
    ) -> Result<Option<ApprovalRecord>, StoreError> {
        Ok(self
            .inner
            .lock()
            .expect("lock store")
            .approvals
            .get(approval_id)
            .cloned())
    }

    async fn load_remote_session(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<RemoteSessionRecord>, StoreError> {
        Ok(self
            .inner
            .lock()
            .expect("lock store")
            .tickets
            .get(ticket_id)
            .map(|t| t.remote_session.clone()))
    }

    async fn commit_step(
        &self,
        request: CommitStepRequest,
    ) -> Result<CommitStepResult, StoreError> {
        let mut inner = self.inner.lock().expect("lock store");

        if inner.bump_revision_before_next_commit.as_ref() == Some(&request.ticket_id) {
            inner.bump_revision_before_next_commit = None;
            if let Some(t) = inner.tickets.get_mut(&request.ticket_id) {
                t.revision = t.revision.next().expect("bump revision");
            }
        }

        let commit_key = (request.ticket_id.clone(), request.idempotency_key.clone());
        if inner.commits.contains_key(&commit_key) {
            return Err(StoreError::DuplicateIdempotencyKey {
                key: request.idempotency_key,
            });
        }

        let current_revision = inner
            .tickets
            .get(&request.ticket_id)
            .ok_or_else(|| StoreError::NotFound(request.ticket_id.to_string()))?
            .revision;

        if current_revision != request.expected_version {
            return Err(StoreError::VersionConflict {
                expected: request.expected_version,
                actual: current_revision,
            });
        }

        let new_revision = current_revision
            .next()
            .map_err(|_| StoreError::InvalidState("revision overflow".to_owned()))?;

        let event_list = inner.events.entry(request.ticket_id.clone()).or_default();
        let mut last_seq = event_list.last().map_or(EventSeq::ZERO, |e| e.seq);
        for event in request.events {
            if event.seq <= last_seq {
                return Err(StoreError::InvalidState(format!(
                    "事件序号必须单调递增：last={last_seq}, got={}",
                    event.seq
                )));
            }
            last_seq = event.seq;
            event_list.push(event);
        }

        let action_list = inner.actions.entry(request.ticket_id.clone()).or_default();
        for action in request.actions {
            if let Some(existing) = action_list
                .iter_mut()
                .find(|a| a.action_id == action.action_id)
            {
                *existing = action;
            } else {
                action_list.push(action);
            }
        }

        for approval in request.approvals {
            inner
                .approvals
                .insert(approval.approval_id.clone(), approval);
        }

        let mut cp = request.checkpoint;
        cp.revision = new_revision;
        cp.last_event_seq = last_seq;
        let updated_at = cp.updated_at;
        inner.checkpoints.insert(request.ticket_id.clone(), cp);

        let ticket = inner
            .tickets
            .get_mut(&request.ticket_id)
            .expect("ticket exists");
        ticket.revision = new_revision;
        ticket.last_event_seq = last_seq;
        ticket.updated_at = updated_at;
        if let Some(status) = request.updated_status {
            ticket.status = status;
        }
        if let Some(human) = request.updated_human_confirmation {
            ticket.human_confirmation = human;
        }
        if let Some(remote_session) = request.updated_remote_session {
            ticket.remote_session = remote_session;
        }

        let result = CommitStepResult {
            new_revision,
            last_event_seq: last_seq,
        };
        inner.commits.insert(commit_key, result);

        if inner.drop_next_commit_response {
            inner.drop_next_commit_response = false;
            return Err(StoreError::Backend(
                "simulated response lost after durable commit".to_owned(),
            ));
        }

        Ok(result)
    }

    async fn lookup_commit(
        &self,
        ticket_id: &TicketId,
        idempotency_key: &IdempotencyKey,
    ) -> Result<Option<CommitStepResult>, StoreError> {
        let mut inner = self.inner.lock().expect("lock store");
        inner.lookup_commit_calls += 1;
        Ok(inner
            .commits
            .get(&(ticket_id.clone(), idempotency_key.clone()))
            .copied())
    }
}

// ============================================================================
// MockModelProvider
// ============================================================================

pub struct ScriptedModelTurn {
    pub outcome: Result<ModelCallOutcome, ModelError>,
    pub advance_ms: i64,
}

pub struct MockModelProvider {
    profile_id: ModelProfileId,
    capabilities: ModelCapabilities,
    estimated_cost: Mutex<CostEstimate>,
    turns: Mutex<VecDeque<ScriptedModelTurn>>,
    requests: Mutex<Vec<ModelRequest>>,
    clock: Option<Arc<ManualClock>>,
}

impl MockModelProvider {
    #[must_use]
    pub fn new(
        profile_id: &str,
        supports_vision: bool,
        data_scope: ModelDataScope,
        clock: Option<Arc<ManualClock>>,
    ) -> Self {
        Self {
            profile_id: ModelProfileId::new(profile_id).expect("valid profile id"),
            capabilities: ModelCapabilities {
                supports_vision,
                reasoning_efforts: vec![
                    ReasoningEffort::None,
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ],
                context_window_tokens: 128_000,
                data_scope,
            },
            estimated_cost: Mutex::new(CostEstimate {
                estimated_input_tokens: 500,
                estimated_output_tokens: 200,
                estimated_cost_micros: 10_000,
            }),
            turns: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            clock,
        }
    }

    pub fn set_estimated_cost(&self, micros: u64) {
        self.estimated_cost
            .lock()
            .expect("lock cost")
            .estimated_cost_micros = micros;
    }

    pub fn push_tool_call(&self, call: ToolCallRequest, actual_cost_micros: u64, advance_ms: i64) {
        self.turns
            .lock()
            .expect("lock turns")
            .push_back(ScriptedModelTurn {
                outcome: Ok(ModelCallOutcome::Completed(ModelResponse {
                    text: None,
                    tool_calls: vec![call],
                    usage: ModelUsage {
                        input_tokens: 400,
                        output_tokens: 100,
                        cached_input_tokens: 0,
                        actual_cost_micros,
                    },
                    finish_reason: "tool_calls".to_owned(),
                })),
                advance_ms,
            });
    }

    pub fn push_outcome(&self, outcome: Result<ModelCallOutcome, ModelError>, advance_ms: i64) {
        self.turns
            .lock()
            .expect("lock turns")
            .push_back(ScriptedModelTurn {
                outcome,
                advance_ms,
            });
    }

    #[must_use]
    pub fn generate_call_count(&self) -> usize {
        self.requests.lock().expect("lock reqs").len()
    }

    #[must_use]
    pub fn recorded_requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("lock reqs").clone()
    }
}

#[async_trait]
impl ModelProvider for MockModelProvider {
    fn profile_id(&self) -> &ModelProfileId {
        &self.profile_id
    }

    fn capabilities(&self) -> ModelCapabilities {
        self.capabilities.clone()
    }

    fn estimate_cost(&self, _request: &ModelRequest) -> Result<CostEstimate, ModelError> {
        Ok(*self.estimated_cost.lock().expect("lock cost"))
    }

    async fn generate(&self, request: &ModelRequest) -> Result<ModelCallOutcome, ModelError> {
        self.requests
            .lock()
            .expect("lock reqs")
            .push(request.clone());
        let turn = self
            .turns
            .lock()
            .expect("lock turns")
            .pop_front()
            .unwrap_or(ScriptedModelTurn {
                outcome: Err(ModelError::Internal(
                    "mock model queue exhausted".to_owned(),
                )),
                advance_ms: 0,
            });
        if let Some(clock) = &self.clock
            && turn.advance_ms > 0
        {
            clock.advance_ms(turn.advance_ms);
        }
        turn.outcome
    }
}

// ============================================================================
// MockRemoteExecutor
// ============================================================================

struct RemoteInner {
    pair_calls: usize,
    execute_calls: Vec<(ActionExecutionContext, RemoteActionRequest)>,
    execute_grants: Vec<Option<ExecutionGrant>>,
    release_calls: usize,
    emergency_stop_calls: usize,
    pair_results: VecDeque<Result<PairResult, RemoteError>>,
    code_to_device: HashMap<String, DeviceId>,
    next_generation: u64,
    execute_results: VecDeque<Result<RemoteActionResult, RemoteError>>,
    interaction_state: RemoteInteractionState,
    interaction_error: Option<RemoteError>,
    stop_confirmation: Option<ControlConfirmation>,
    release_confirmation: Option<ControlConfirmation>,
    release_error: Option<RemoteError>,
    before_execute_hook: Option<BeforeExecuteHook>,
}

pub struct MockRemoteExecutor {
    clock: Arc<ManualClock>,
    inner: Mutex<RemoteInner>,
}

impl MockRemoteExecutor {
    #[must_use]
    pub fn new(clock: Arc<ManualClock>) -> Self {
        Self {
            clock,
            inner: Mutex::new(RemoteInner {
                pair_calls: 0,
                execute_calls: Vec::new(),
                execute_grants: Vec::new(),
                release_calls: 0,
                emergency_stop_calls: 0,
                pair_results: VecDeque::new(),
                code_to_device: HashMap::new(),
                next_generation: 0,
                execute_results: VecDeque::new(),
                interaction_state: RemoteInteractionState::default(),
                interaction_error: None,
                stop_confirmation: None,
                release_confirmation: None,
                release_error: None,
                before_execute_hook: None,
            }),
        }
    }

    pub fn bind_code_to_device(&self, code: &str, device_id: &str) {
        self.inner
            .lock()
            .expect("lock remote")
            .code_to_device
            .insert(
                code.to_owned(),
                DeviceId::new(device_id).expect("valid device id"),
            );
    }

    pub fn push_pair_result(&self, res: Result<PairResult, RemoteError>) {
        self.inner
            .lock()
            .expect("lock remote")
            .pair_results
            .push_back(res);
    }

    pub fn push_execute_result(&self, res: Result<RemoteActionResult, RemoteError>) {
        self.inner
            .lock()
            .expect("lock remote")
            .execute_results
            .push_back(res);
    }

    pub fn set_interaction_state(&self, state: RemoteInteractionState) {
        self.inner.lock().expect("lock remote").interaction_state = state;
    }

    pub fn set_stop_and_release_confirmations(
        &self,
        stop: ControlConfirmation,
        release: ControlConfirmation,
    ) {
        let mut inner = self.inner.lock().expect("lock remote");
        inner.stop_confirmation = Some(stop);
        inner.release_confirmation = Some(release);
        inner.release_error = None;
    }

    pub fn set_release_error(&self, err: RemoteError) {
        let mut inner = self.inner.lock().expect("lock remote");
        inner.release_error = Some(err);
    }

    pub fn set_before_execute_hook(&self, hook: BeforeExecuteHook) {
        self.inner.lock().expect("lock remote").before_execute_hook = Some(hook);
    }

    #[must_use]
    pub fn pair_call_count(&self) -> usize {
        self.inner.lock().expect("lock remote").pair_calls
    }

    #[must_use]
    pub fn execute_call_count(&self) -> usize {
        self.inner.lock().expect("lock remote").execute_calls.len()
    }

    #[must_use]
    pub fn executed_grants(&self) -> Vec<Option<ExecutionGrant>> {
        self.inner
            .lock()
            .expect("lock remote")
            .execute_grants
            .clone()
    }

    #[must_use]
    pub fn release_call_count(&self) -> usize {
        self.inner.lock().expect("lock remote").release_calls
    }

    #[must_use]
    pub fn emergency_stop_call_count(&self) -> usize {
        self.inner.lock().expect("lock remote").emergency_stop_calls
    }
}

#[async_trait]
impl RemoteExecutor for MockRemoteExecutor {
    fn validate_access_code(&self, code: &RemoteAccessCode) -> Result<(), RemoteError> {
        if code.expose_secret().starts_with("BAD-") {
            return Err(RemoteError::InvalidCode(
                "mock rejected BAD- code".to_owned(),
            ));
        }
        Ok(())
    }

    async fn pair(
        &self,
        code: &RemoteAccessCode,
        expected_target_id: Option<&str>,
    ) -> Result<PairResult, RemoteError> {
        let mut inner = self.inner.lock().expect("lock remote");
        inner.pair_calls += 1;

        if let Some(scripted) = inner.pair_results.pop_front() {
            return scripted;
        }

        let target_device = inner
            .code_to_device
            .get(code.expose_secret())
            .cloned()
            .unwrap_or_else(|| DeviceId::new("dev-default").expect("dev"));

        if let Some(expected) = expected_target_id
            && target_device.as_str() != expected
        {
            return Err(RemoteError::TargetMismatch {
                expected: expected.to_owned(),
                actual: target_device.as_str().to_owned(),
            });
        }

        inner.next_generation += 1;
        let gen_num = inner.next_generation;
        Ok(PairResult {
            session_id: SessionId::new(format!("sess-{gen_num}")).expect("sess id"),
            session_generation: SessionGeneration::new(gen_num),
            target_device_id: target_device,
            channel_kind: RemoteChannelKind::NativeAi,
            connected_at: self.clock.now(),
        })
    }

    async fn capabilities(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<RemoteCapabilities, RemoteError> {
        Ok(RemoteCapabilities {
            supports_shell: true,
            supports_file_transfer: true,
            supports_gui_vision: true,
            supports_gui_input: true,
            supports_emergency_stop: true,
            supported_tools: vec![
                "check_service".to_owned(),
                "restart_service".to_owned(),
                "click_button".to_owned(),
            ],
        })
    }

    async fn interaction_state(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<RemoteInteractionState, RemoteError> {
        let inner = self.inner.lock().expect("lock remote");
        if let Some(err) = &inner.interaction_error {
            return Err(err.clone());
        }
        Ok(inner.interaction_state.clone())
    }

    async fn execute(
        &self,
        ctx: ActionExecutionContext,
        request: RemoteActionRequest,
    ) -> Result<RemoteActionResult, RemoteError> {
        let hook = self
            .inner
            .lock()
            .expect("lock remote")
            .before_execute_hook
            .clone();
        if let Some(hook) = hook {
            hook(&ctx, &request);
        }

        let mut inner = self.inner.lock().expect("lock remote");
        inner.execute_calls.push((ctx, request.clone()));
        if let Some(res) = inner.execute_results.pop_front() {
            return res;
        }
        Ok(RemoteActionResult {
            output: serde_json::json!({ "ok": true, "tool": request.tool_name }),
            summary: format!("已执行 {}", request.tool_name),
            attachments: Vec::new(),
        })
    }

    async fn execute_authorized(
        &self,
        ctx: ActionExecutionContext,
        request: RemoteActionRequest,
        grant: Option<ExecutionGrant>,
    ) -> Result<RemoteActionResult, RemoteError> {
        self.inner
            .lock()
            .expect("lock remote")
            .execute_grants
            .push(grant);
        self.execute(ctx, request).await
    }

    async fn cancel(
        &self,
        _ctx: &ActionExecutionContext,
    ) -> Result<ControlConfirmation, RemoteError> {
        Ok(ControlConfirmation::Confirmed {
            confirmed_at: self.clock.now(),
            detail: Some("cancelled".to_owned()),
        })
    }

    async fn emergency_stop(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
        _reason: &str,
    ) -> Result<ControlConfirmation, RemoteError> {
        let mut inner = self.inner.lock().expect("lock remote");
        inner.emergency_stop_calls += 1;
        Ok(inner
            .stop_confirmation
            .clone()
            .unwrap_or(ControlConfirmation::Confirmed {
                confirmed_at: self.clock.now(),
                detail: Some("stopped".to_owned()),
            }))
    }

    async fn release(
        &self,
        _session_id: &SessionId,
        _session_generation: SessionGeneration,
    ) -> Result<ControlConfirmation, RemoteError> {
        let mut inner = self.inner.lock().expect("lock remote");
        inner.release_calls += 1;
        if let Some(err) = inner.release_error.clone() {
            return Err(err);
        }
        Ok(inner
            .release_confirmation
            .clone()
            .unwrap_or(ControlConfirmation::Confirmed {
                confirmed_at: self.clock.now(),
                detail: Some("released".to_owned()),
            }))
    }
}

// ============================================================================
// MockContextProvider
// ============================================================================

pub struct MockContextProvider {
    descriptor: ContextSourceDescriptor,
    summary: String,
    docs: HashMap<String, String>,
}

impl MockContextProvider {
    #[must_use]
    pub fn new(
        source_id: &str,
        name: &str,
        scope: ContextScope,
        policy_rules: Option<remoteops_autopilot_core::PolicyRuleSet>,
        summary: &str,
        docs: Vec<(&str, &str)>,
    ) -> Self {
        Self {
            descriptor: ContextSourceDescriptor {
                source_id: ContextSourceId::new(source_id).expect("valid ctx id"),
                name: name.to_owned(),
                version: "2027.01.01".to_owned(),
                description: summary.to_owned(),
                scope,
                policy_rules,
            },
            summary: summary.to_owned(),
            docs: docs
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        }
    }
}

#[async_trait]
impl ContextProvider for MockContextProvider {
    async fn describe(&self) -> Result<ContextSourceDescriptor, ContextError> {
        Ok(self.descriptor.clone())
    }

    async fn bootstrap(&self) -> Result<ContextBootstrap, ContextError> {
        let mut refs: Vec<String> = self.docs.keys().cloned().collect();
        refs.sort();
        Ok(ContextBootstrap {
            source_id: self.descriptor.source_id.clone(),
            version: self.descriptor.version.clone(),
            summary: self.summary.clone(),
            entry_doc_refs: refs,
            policy_rules: self.descriptor.policy_rules.clone(),
        })
    }

    async fn search(
        &self,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<SearchPage, ContextError> {
        let mut matched: Vec<SearchHit> = self
            .docs
            .iter()
            .filter(|(k, v)| k.contains(query) || v.contains(query) || query.is_empty())
            .map(|(k, v)| SearchHit {
                doc_ref: k.clone(),
                title: k.clone(),
                snippet: v.chars().take(40).collect(),
                score: Some(1.0),
            })
            .collect();
        matched.sort_by(|a, b| a.doc_ref.cmp(&b.doc_ref));

        let offset: usize = cursor
            .map(|c| {
                c.parse::<usize>()
                    .map_err(|_| ContextError::InvalidCursor(c.to_owned()))
            })
            .transpose()?
            .unwrap_or(0);

        let page_limit = limit.max(1);
        let items: Vec<SearchHit> = matched
            .iter()
            .skip(offset)
            .take(page_limit)
            .cloned()
            .collect();
        let next_offset = offset + items.len();
        let has_more = next_offset < matched.len();
        let next_cursor = has_more.then(|| next_offset.to_string());

        Ok(SearchPage {
            items,
            has_more,
            next_cursor,
        })
    }

    async fn read(
        &self,
        doc_ref: &str,
        cursor: Option<&str>,
        max_chars: usize,
    ) -> Result<ReadChunk, ContextError> {
        let content = self
            .docs
            .get(doc_ref)
            .ok_or_else(|| ContextError::NotFound(doc_ref.to_owned()))?;
        let chars: Vec<char> = content.chars().collect();
        let offset: usize = cursor
            .map(|c| {
                c.parse::<usize>()
                    .map_err(|_| ContextError::InvalidCursor(c.to_owned()))
            })
            .transpose()?
            .unwrap_or(0);

        let chunk_len = max_chars.max(1);
        let slice: String = chars.iter().skip(offset).take(chunk_len).collect();
        let next_offset = offset + slice.chars().count();
        let truncated = next_offset < chars.len();
        let next_cursor = truncated.then(|| next_offset.to_string());

        Ok(ReadChunk {
            doc_ref: doc_ref.to_owned(),
            content: slice,
            truncated,
            next_cursor,
        })
    }
}

// ============================================================================
// MockNotifier
// ============================================================================

#[derive(Default)]
pub struct MockNotifier {
    events: Mutex<Vec<NotificationEvent>>,
    fail_delivery: Mutex<bool>,
}

impl MockNotifier {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_fail_delivery(&self, fail: bool) {
        *self.fail_delivery.lock().expect("lock notifier") = fail;
    }

    #[must_use]
    pub fn events(&self) -> Vec<NotificationEvent> {
        self.events.lock().expect("lock notifier").clone()
    }
}

#[async_trait]
impl Notifier for MockNotifier {
    async fn notify(&self, event: &NotificationEvent) -> Result<(), NotificationError> {
        self.events
            .lock()
            .expect("lock notifier")
            .push(event.clone());
        if *self.fail_delivery.lock().expect("lock notifier") {
            return Err(NotificationError::DeliveryFailed(
                "mock webhook 503 unavailable".to_owned(),
            ));
        }
        Ok(())
    }
}
