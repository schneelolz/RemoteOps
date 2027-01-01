//! `AutopilotEngine` 公开请求、输出、内置工具协议常量与错误类型定义。

use crate::action::{ActionFingerprint, ActionKind};
use crate::approval::ApprovalValidationError;
use crate::circuit_breaker::{CircuitBreakerLimits, HardStopReason};
use crate::credentials::EphemeralAccessCode;
use crate::ids::{ActionId, ContextSourceId, ModelProfileId, Revision, TicketId};
use crate::policy::{PermissionLevel, PolicyRuleSet};
use crate::ports::{
    AttachmentRef, ContextError, ControlConfirmation, ModelDataScope, ModelError,
    NotificationError, ReasoningEffort, RemoteError, StoreError, TicketRecord, ToolDefinition,
};
use crate::state::{
    CloseOutcome, ReleaseOutcome, RemoteSessionStatus, StateTransitionError, TicketStatus,
    WaitingReason,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;

/// 默认短等待保活阈值（90 秒）。
pub const DEFAULT_SHORT_WAIT_THRESHOLD_MS: u64 = 90_000;

/// 内置工具名：拉取指定背景来源的引导摘要（`ContextProvider::bootstrap`）。
pub const TOOL_CONTEXT_BOOTSTRAP: &str = "context_bootstrap";
/// 内置工具名：在指定背景来源内分页检索（`ContextProvider::search`）。
pub const TOOL_CONTEXT_SEARCH: &str = "context_search";
/// 内置工具名：按游标分段读取背景文档（`ContextProvider::read`）。
pub const TOOL_CONTEXT_READ: &str = "context_read";
/// 内置工具名：执行单个远端动作（只读、后台写或 GUI 输入）。
pub const TOOL_REMOTE_ACTION: &str = "remote_action";
/// 内置工具名：将已通过只读核对的 `Unknown` 写动作收敛为终态。
pub const TOOL_RECONCILE_UNKNOWN_ACTION: &str = "reconcile_unknown_action";
/// 内置工具名：请求用户从多个候选背景中确认项目归属。
pub const TOOL_REQUEST_CONTEXT_SELECTION: &str = "request_context_selection";
/// 内置工具名：向用户补充提问并暂停等待信息。
pub const TOOL_REQUEST_USER_INFO: &str = "request_user_info";
/// 内置工具名：由 AI 侧给出工单结案结论（`resolved` / `diagnosed` / `unresolved`）。
pub const TOOL_FINISH_TICKET: &str = "finish_ticket";

/// 基于动作类型、工具名称与结构化 JSON 参数计算确定性动作指纹。
///
/// `serde_json::Value::Object` 默认采用有序键映射，因此同一语义对象生成一致的紧凑 JSON。
#[must_use]
pub fn compute_action_fingerprint(
    kind: ActionKind,
    tool_name: &str,
    arguments: &serde_json::Value,
) -> ActionFingerprint {
    let canonical = serde_json::to_string(arguments).unwrap_or_else(|_| "null".to_owned());
    ActionFingerprint::compute(kind, tool_name, &canonical)
}

fn tool_def(name: &str, description: &str, input_schema: serde_json::Value) -> ToolDefinition {
    ToolDefinition {
        name: name.to_owned(),
        description: description.to_owned(),
        input_schema,
    }
}

fn context_tool_definitions() -> [ToolDefinition; 3] {
    [
        tool_def(
            TOOL_CONTEXT_BOOTSTRAP,
            "拉取指定背景知识来源的引导摘要与入口文档引用",
            json!({
                "type": "object",
                "properties": { "source_id": { "type": "string" } },
                "required": ["source_id"]
            }),
        ),
        tool_def(
            TOOL_CONTEXT_SEARCH,
            "在指定背景知识来源内执行分页检索",
            json!({
                "type": "object",
                "properties": {
                    "source_id": { "type": "string" },
                    "query": { "type": "string" },
                    "cursor": { "type": ["string", "null"] },
                    "limit": { "type": "integer", "minimum": 1 }
                },
                "required": ["source_id", "query"]
            }),
        ),
        tool_def(
            TOOL_CONTEXT_READ,
            "按游标与字符数上限分段读取背景文档",
            json!({
                "type": "object",
                "properties": {
                    "source_id": { "type": "string" },
                    "doc_ref": { "type": "string" },
                    "cursor": { "type": ["string", "null"] },
                    "max_chars": { "type": "integer", "minimum": 1 }
                },
                "required": ["source_id", "doc_ref"]
            }),
        ),
    ]
}

/// 构造提供给大模型的内置结构化工具定义清单。
#[must_use]
pub fn builtin_tool_definitions() -> Vec<ToolDefinition> {
    let mut defs = Vec::with_capacity(8);
    defs.extend(context_tool_definitions());
    defs.extend([
        tool_def(
            TOOL_REMOTE_ACTION,
            "在已建立的远端会话上执行只读、后台写或 GUI 输入动作",
            json!({
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "enum": ["read_only", "write_background", "gui_input"] },
                    "tool_name": { "type": "string" },
                    "arguments": { "type": "object" },
                    "summary": { "type": "string" },
                    "requires_external_data_egress": { "type": "boolean" },
                    "timeout_ms": { "type": ["integer", "null"] }
                },
                "required": ["kind", "tool_name", "arguments", "summary"]
            }),
        ),
        tool_def(
            TOOL_RECONCILE_UNKNOWN_ACTION,
            "在完成只读核对后，将处于 Unknown 状态的写动作收敛为终态",
            json!({
                "type": "object",
                "properties": {
                    "unknown_action_id": { "type": "string" },
                    "reconciled_by_action_id": { "type": "string" },
                    "final_status": { "type": "string", "enum": ["succeeded", "failed", "cancelled"] },
                    "summary": { "type": "string" }
                },
                "required": ["unknown_action_id", "reconciled_by_action_id", "final_status", "summary"]
            }),
        ),
        tool_def(
            TOOL_REQUEST_CONTEXT_SELECTION,
            "多背景候选模式下暂停并请用户确认目标项目归属",
            json!({
                "type": "object",
                "properties": {
                    "candidate_source_ids": { "type": "array", "items": { "type": "string" } },
                    "prompt": { "type": "string" }
                },
                "required": ["prompt"]
            }),
        ),
        tool_def(
            TOOL_REQUEST_USER_INFO,
            "暂停工单并请求用户补充信息或线索",
            json!({
                "type": "object",
                "properties": { "prompt": { "type": "string" } },
                "required": ["prompt"]
            }),
        ),
        tool_def(
            TOOL_FINISH_TICKET,
            "以指定结论结束本轮 AI 诊断或修复流程",
            json!({
                "type": "object",
                "properties": {
                    "outcome": { "type": "string", "enum": ["resolved", "diagnosed", "unresolved"] },
                    "summary": { "type": "string" }
                },
                "required": ["outcome", "summary"]
            }),
        ),
    ]);
    defs
}

/// 建单请求参数。
pub struct CreateTicketRequest {
    /// 可选指定工单 ID；为 `None` 时自动生成 UUID v4。
    pub ticket_id: Option<TicketId>,
    /// 初始用户问题描述文本（已脱敏）。
    pub initial_prompt: String,
    /// 初始附带的图文附件引用列表（仅引用元数据，不含原文）。
    pub attachments: Vec<AttachmentRef>,
    /// 初始选用的模型档案 ID。
    pub model_profile_id: ModelProfileId,
    /// 可选推理投入档位。
    pub reasoning_effort: Option<ReasoningEffort>,
    /// 全局强制安全策略规则（不可被项目背景放宽）。
    pub global_rules: PolicyRuleSet,
    /// 初始显式附带的项目安全策略规则列表。
    pub project_rules: Vec<PolicyRuleSet>,
    /// 已确定的背景知识来源 ID 列表。
    pub selected_context_sources: Vec<ContextSourceId>,
    /// 候选识别模式下允许读取摘要的候选背景来源 ID 列表。
    pub candidate_context_sources: Vec<ContextSourceId>,
    /// 是否开启多背景候选识别模式（开启时强制锁死只读）。
    pub candidate_identification_mode: bool,
    /// 用户请求的远端操作权限等级。
    pub requested_permission: PermissionLevel,
    /// 四道熔断阀阈值配置。
    pub circuit_breaker_limits: CircuitBreakerLimits,
    /// 可选暂存在内存中的短暂远端接入凭据（绝不落盘）。
    pub access_code: Option<EphemeralAccessCode>,
}

/// 单步推进 [`crate::engine::AutopilotEngine::step`] 的确定性结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// 工单完成了一次有效推进且仍处于 [`TicketStatus::Running`]。
    Progressed {
        /// 推进后的工单版本号。
        revision: Revision,
        /// 本步摘要说明。
        summary: String,
        /// 非致命通知投递错误（若触发了通知且失败）。
        notification_error: Option<NotificationError>,
    },
    /// 崩溃恢复将遗留处于 `Executing` 态的写操作安全收敛为 `Unknown`。
    RecoveredUnknownActions {
        /// 被收敛为 `Unknown` 的写动作 ID 列表。
        action_ids: Vec<ActionId>,
        /// 收敛后的工单版本号。
        revision: Revision,
    },
    /// 工单已进入或保持在 [`TicketStatus::Waiting`]。
    Waiting {
        /// 等待原因。
        reason: WaitingReason,
        /// 当前工单版本号。
        revision: Revision,
        /// 面向调用方/用户的可读说明。
        detail: String,
        /// 非致命通知投递错误（通知失败绝不回滚核心状态）。
        notification_error: Option<NotificationError>,
    },
    /// 工单已进入或保持在 [`TicketStatus::Closed`]。
    Closed {
        /// AI 侧结案结论。
        outcome: CloseOutcome,
        /// 当前工单版本号。
        revision: Revision,
        /// 结案摘要说明。
        detail: String,
        /// 非致命通知投递错误（通知失败绝不回滚核心状态）。
        notification_error: Option<NotificationError>,
    },
}

impl StepOutcome {
    /// 本步执行后工单是否已暂停或结案。
    #[must_use]
    pub const fn is_paused_or_closed(&self) -> bool {
        matches!(self, Self::Waiting { .. } | Self::Closed { .. })
    }
}

/// 连续推进辅助方法 `run_until_paused` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunUntilPausedOutcome {
    /// 本次循环实际执行的步数。
    pub steps_executed: usize,
    /// 最后一步的结果（可能为 `Waiting`、`Closed`，或达到迭代上限时的 `Progressed`）。
    pub final_outcome: StepOutcome,
}

/// 长短等待超时检查结果（由外层调度器显式驱动，核心层绝不 `sleep`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum WaitTimeoutOutcome {
    /// 工单当前并非等待态，无需释放。
    NotWaiting {
        /// 当前工单状态。
        status: TicketStatus,
    },
    /// 等待时长未达阈值，保持远端会话 `Active` 保活。
    KeptAlive {
        /// 已等待毫秒数。
        waited_ms: u64,
        /// 短等待阈值毫秒数。
        threshold_ms: u64,
    },
    /// 等待时长已达阈值，但远端会话当前并非 `Active`（已释放或处于其他态）。
    AlreadyReleased {
        /// 当前远端会话状态。
        session_status: RemoteSessionStatus,
        /// 已等待毫秒数。
        waited_ms: u64,
    },
    /// 等待时长已达阈值，已主动发起释放并落盘更新后的会话记录与 `Checkpoint`。
    Released {
        /// 释放结果（区分 `Confirmed` 与 `Uncertain`）。
        release_outcome: ReleaseOutcome,
        /// 已等待毫秒数。
        waited_ms: u64,
    },
}

/// 急停执行结果，完整保留远端急停/释放确认态与非致命通知错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmergencyStopOutcome {
    /// 落盘后的最新工单主记录（业务状态已结案为 `Closed(Aborted)`）。
    pub ticket: TicketRecord,
    /// 远端急停确认结果（若当时存在远端会话）。
    pub stop_confirmation: Option<ControlConfirmation>,
    /// 远端释放确认结果（若当时存在远端会话）。
    pub release_confirmation: Option<ControlConfirmation>,
    /// 非致命通知投递错误（通知失败不影响急停结案）。
    pub notification_error: Option<NotificationError>,
}

/// 进程重启后的单工单恢复结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartRecoveryOutcome {
    /// 本次恢复将遗留 `Executing` 写操作安全收敛为 `Unknown` 的动作 ID 列表。
    pub recovered_unknown_action_ids: Vec<ActionId>,
    /// 本次恢复是否更新了持久化远端会话状态（例如 `Active`/`Releasing`/`Pairing` 收敛）。
    pub remote_session_recovered: bool,
    /// 恢复完成后远端会话的当前状态。
    pub remote_session_status: RemoteSessionStatus,
    /// 恢复完成后工单的最新乐观锁版本号。
    pub revision: Revision,
}

/// 核心编排引擎错误。
#[derive(Debug, Error)]
pub enum EngineError {
    /// 未找到目标工单。
    #[error("未找到目标工单：{0}")]
    TicketNotFound(TicketId),
    /// 未找到工单最新 `Checkpoint`。
    #[error("未找到工单快照：{0}")]
    CheckpointNotFound(TicketId),
    /// 未找到指定模型配置档案。
    #[error("未注册目标模型档案：{0}")]
    ModelNotFound(ModelProfileId),
    /// 工单未配置活跃模型档案。
    #[error("工单 {0} 未配置活跃模型档案")]
    MissingActiveModel(TicketId),
    /// 策略禁止外发数据时拦截公有云模型调用。
    #[error("策略禁止向外部发送数据，已拦截公有云模型 {profile_id}（scope={data_scope:?}）")]
    ExternalDataEgressBlocked {
        /// 被拦截的模型档案 ID。
        profile_id: ModelProfileId,
        /// 模型数据驻留范围。
        data_scope: ModelDataScope,
    },
    /// 工单总费用已达管理员硬上限，拒绝续杯或继续执行。
    #[error("工单总费用已达管理员硬上限，拒绝继续或续杯：{0:?}")]
    HardCostCapExceeded(HardStopReason),
    /// 一次性审批校验未通过。
    #[error("审批校验失败：{0}")]
    InvalidApproval(#[from] ApprovalValidationError),
    /// 未找到目标动作记录。
    #[error("未找到目标动作：{0}")]
    ActionNotFound(ActionId),
    /// 动作或工单当前状态不允许执行该操作。
    #[error("无效的操作或状态：{0}")]
    InvalidOperation(String),
    /// 状态机迁移错误。
    #[error("状态迁移失败：{0}")]
    StateTransition(#[from] StateTransitionError),
    /// 存储层错误。
    #[error("存储错误：{0}")]
    Store(#[from] StoreError),
    /// 模型调用错误。
    #[error("模型错误：{0}")]
    Model(#[from] ModelError),
    /// 背景来源访问错误。
    #[error("背景来源错误：{0}")]
    Context(#[from] ContextError),
    /// 远端执行器错误。
    #[error("远端执行器错误：{0}")]
    Remote(#[from] RemoteError),
    /// 序号或版本号递增溢出。
    #[error("序号递增发生溢出")]
    SequenceOverflow,
    /// 事件载荷序列化或反序列化错误。
    #[error("事件数据编解码错误：{0}")]
    Serialization(String),
}
