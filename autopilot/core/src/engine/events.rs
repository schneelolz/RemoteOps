//! 基于 `TicketEvent` 唯一事实源的事件编解码、分页读取与轻量状态/对话重建。
//!
//! 本模块不引入独立消息表或复杂 CQRS 投影，仅通过分页读取 `TicketEvent`
//! 重建当前工单策略配置、待执行动作载荷、等待起始时间及模型对话消息序列。

use crate::action::ActionStatus;
use crate::circuit_breaker::CircuitBreakerLimits;
use crate::engine::types::EngineError;
use crate::ids::{ActionId, ContextSourceId, EventSeq, ModelProfileId, TicketId};
use crate::policy::{PermissionLevel, PolicyRuleSet};
use crate::ports::{
    AttachmentRef, MessageRole, ModelMessage, ReasoningEffort, RemoteActionRequest, TicketEvent,
    TicketStore, ToolCallRequest, ToolCallResponse,
};
use crate::state::TicketStatus;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 每次从存储层分页读取事件的最大条数。
pub(crate) const EVENT_PAGE_SIZE: usize = 128;

pub(crate) const EVENT_TICKET_CREATED: &str = "ticket_created";
pub(crate) const EVENT_USER_MESSAGE: &str = "user_message";
pub(crate) const EVENT_CONTEXT_LOADED: &str = "context_loaded";
pub(crate) const EVENT_CONTEXT_SELECTION_CONFIRMED: &str = "context_selection_confirmed";
pub(crate) const EVENT_MODEL_SWITCHED: &str = "model_switched";
pub(crate) const EVENT_ASSISTANT_MESSAGE: &str = "assistant_message";
pub(crate) const EVENT_TOOL_RESULT: &str = "tool_result";
pub(crate) const EVENT_ACTION_PLANNED: &str = "action_planned";
pub(crate) const EVENT_ACTION_STATE_CHANGED: &str = "action_state_changed";
pub(crate) const EVENT_APPROVAL_RECORDED: &str = "approval_recorded";
pub(crate) const EVENT_APPROVAL_CONSUMED: &str = "approval_consumed";
pub(crate) const EVENT_APPROVAL_REJECTED: &str = "approval_rejected";
pub(crate) const EVENT_REMOTE_SESSION_CHANGED: &str = "remote_session_changed";
pub(crate) const EVENT_STATUS_CHANGED: &str = "status_changed";
pub(crate) const EVENT_ROUND_TOPPED_UP: &str = "round_topped_up";
pub(crate) const EVENT_HUMAN_CONFIRMATION: &str = "human_confirmation_recorded";
pub(crate) const EVENT_CIRCUIT_BREAKER: &str = "circuit_breaker_triggered";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TicketCreatedPayload {
    pub initial_prompt: String,
    pub attachments: Vec<AttachmentRef>,
    pub model_profile_id: ModelProfileId,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub global_rules: PolicyRuleSet,
    pub project_rules: Vec<PolicyRuleSet>,
    pub selected_context_sources: Vec<ContextSourceId>,
    pub candidate_context_sources: Vec<ContextSourceId>,
    pub candidate_identification_mode: bool,
    pub requested_permission: PermissionLevel,
    pub circuit_breaker_limits: CircuitBreakerLimits,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UserMessagePayload {
    pub text: String,
    pub attachments: Vec<AttachmentRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ContextSelectionConfirmedPayload {
    pub selected_context_sources: Vec<ContextSourceId>,
    pub project_rules: Vec<PolicyRuleSet>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ModelSwitchedPayload {
    pub profile_id: ModelProfileId,
    pub reasoning_effort: Option<ReasoningEffort>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AssistantMessagePayload {
    pub text: Option<String>,
    pub tool_calls: Vec<ToolCallRequest>,
    pub finish_reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ToolResultPayload {
    pub response: ToolCallResponse,
    pub attachments: Vec<AttachmentRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PlannedActionPayload {
    pub action_id: ActionId,
    pub call_id: String,
    pub summary: String,
    pub requires_external_data_egress: bool,
    pub remote_request: RemoteActionRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StatusChangedPayload {
    pub from: TicketStatus,
    pub to: TicketStatus,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ActionStateChangedPayload {
    pub action_id: ActionId,
    pub from: Option<ActionStatus>,
    pub to: ActionStatus,
    pub reason: String,
    pub reconciled_by_action_id: Option<ActionId>,
}

/// 从事件流轻量重建的工单配置、对话历史与待执行动作元数据。
#[derive(Debug, Clone)]
pub(crate) struct TicketProjection {
    pub global_rules: PolicyRuleSet,
    pub project_rules: Vec<PolicyRuleSet>,
    pub selected_context_sources: Vec<ContextSourceId>,
    pub candidate_context_sources: Vec<ContextSourceId>,
    pub candidate_identification_mode: bool,
    pub requested_permission: PermissionLevel,
    pub limits: CircuitBreakerLimits,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub waiting_since: Option<DateTime<Utc>>,
    pub planned_actions: HashMap<ActionId, PlannedActionPayload>,
    pub messages: Vec<ModelMessage>,
}

/// 分页读取工单的全部持久化事件。
pub(crate) async fn load_all_events(
    store: &dyn TicketStore,
    ticket_id: &TicketId,
) -> Result<Vec<TicketEvent>, EngineError> {
    let mut all = Vec::new();
    let mut cursor: Option<EventSeq> = None;

    loop {
        let page = store
            .list_events(ticket_id, cursor, EVENT_PAGE_SIZE)
            .await?;
        let page_len = page.len();
        if let Some(last) = page.last() {
            cursor = Some(last.seq);
        }
        all.extend(page);
        if page_len < EVENT_PAGE_SIZE {
            break;
        }
    }

    Ok(all)
}

fn parse_payload<T: serde::de::DeserializeOwned>(
    value: &serde_json::Value,
) -> Result<T, EngineError> {
    serde_json::from_value(value.clone()).map_err(|e| EngineError::Serialization(e.to_string()))
}

fn apply_event(proj: &mut TicketProjection, event: &TicketEvent) -> Result<(), EngineError> {
    match event.event_type.as_str() {
        EVENT_TICKET_CREATED => {
            let p: TicketCreatedPayload = parse_payload(&event.payload)?;
            proj.global_rules = p.global_rules;
            proj.project_rules = p.project_rules;
            proj.selected_context_sources = p.selected_context_sources;
            proj.candidate_context_sources = p.candidate_context_sources;
            proj.candidate_identification_mode = p.candidate_identification_mode;
            proj.requested_permission = p.requested_permission;
            proj.limits = p.circuit_breaker_limits;
            proj.reasoning_effort = p.reasoning_effort;
            proj.messages.push(ModelMessage {
                role: MessageRole::User,
                text: p.initial_prompt,
                attachments: p.attachments,
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            });
        }
        EVENT_USER_MESSAGE => {
            let p: UserMessagePayload = parse_payload(&event.payload)?;
            proj.messages.push(ModelMessage {
                role: MessageRole::User,
                text: p.text,
                attachments: p.attachments,
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
            });
        }
        EVENT_CONTEXT_SELECTION_CONFIRMED => {
            let p: ContextSelectionConfirmedPayload = parse_payload(&event.payload)?;
            proj.selected_context_sources = p.selected_context_sources;
            proj.project_rules = p.project_rules;
            proj.candidate_identification_mode = false;
        }
        EVENT_MODEL_SWITCHED => {
            let p: ModelSwitchedPayload = parse_payload(&event.payload)?;
            proj.reasoning_effort = p.reasoning_effort;
        }
        EVENT_ASSISTANT_MESSAGE => {
            let p: AssistantMessagePayload = parse_payload(&event.payload)?;
            proj.messages.push(ModelMessage {
                role: MessageRole::Assistant,
                text: p.text.unwrap_or_default(),
                attachments: Vec::new(),
                tool_calls: p.tool_calls,
                tool_results: Vec::new(),
            });
        }
        EVENT_TOOL_RESULT => {
            let p: ToolResultPayload = parse_payload(&event.payload)?;
            proj.messages.push(ModelMessage {
                role: MessageRole::Tool,
                text: String::new(),
                attachments: p.attachments,
                tool_calls: Vec::new(),
                tool_results: vec![p.response],
            });
        }
        EVENT_ACTION_PLANNED => {
            let p: PlannedActionPayload = parse_payload(&event.payload)?;
            proj.planned_actions.insert(p.action_id.clone(), p);
        }
        EVENT_STATUS_CHANGED => {
            let p: StatusChangedPayload = parse_payload(&event.payload)?;
            proj.waiting_since = match p.to {
                TicketStatus::Waiting(_) => Some(event.created_at),
                TicketStatus::Running | TicketStatus::Closed(_) => None,
            };
        }
        _ => {}
    }
    Ok(())
}

/// 基于工单事件序列重建配置视图与模型对话消息列表。
pub(crate) fn rebuild_projection(events: &[TicketEvent]) -> Result<TicketProjection, EngineError> {
    let mut proj = TicketProjection {
        global_rules: PolicyRuleSet::default(),
        project_rules: Vec::new(),
        selected_context_sources: Vec::new(),
        candidate_context_sources: Vec::new(),
        candidate_identification_mode: false,
        requested_permission: PermissionLevel::ReadOnly,
        limits: CircuitBreakerLimits::new(20, 300_000, 1_000_000),
        reasoning_effort: None,
        waiting_since: None,
        planned_actions: HashMap::new(),
        messages: Vec::new(),
    };

    for event in events {
        apply_event(&mut proj, event)?;
    }

    Ok(proj)
}

/// 检查重建后的对话消息序列是否包含任何图文附件引用。
#[must_use]
pub(crate) fn messages_contain_attachments(messages: &[ModelMessage]) -> bool {
    messages.iter().any(|msg| !msg.attachments.is_empty())
}

/// 构造一条待落盘的事件记录并递增事件序号。
pub(crate) fn next_event<T: Serialize>(
    ticket_id: &TicketId,
    run_id: &crate::ids::RunId,
    seq: &mut EventSeq,
    event_type: &str,
    payload: &T,
    created_at: DateTime<Utc>,
) -> Result<TicketEvent, EngineError> {
    let next_seq = seq.next().map_err(|_| EngineError::SequenceOverflow)?;
    *seq = next_seq;
    let value =
        serde_json::to_value(payload).map_err(|e| EngineError::Serialization(e.to_string()))?;
    Ok(TicketEvent {
        ticket_id: ticket_id.clone(),
        run_id: run_id.clone(),
        seq: next_seq,
        event_type: event_type.to_owned(),
        payload: value,
        created_at,
    })
}
