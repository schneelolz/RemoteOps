//! `remoteops-autopilot-core`：Autopilot 纯逻辑核心契约、状态机、扩展插槽、治理引擎与编排核心。
//!
//! 本 crate 独立采用 `MIT OR Apache-2.0` 双许可，严格保持零 AGPL 依赖边界，
//! 不绑定任何异步运行时、网络 I/O、数据库驱动或特定远端协议实现。

pub mod action;
pub mod approval;
pub mod checkpoint;
pub mod circuit_breaker;
pub mod clock;
pub mod credentials;
pub mod engine;
pub mod ids;
pub mod policy;
pub mod ports;
pub mod state;

#[cfg(test)]
mod tests;

pub use action::{
    ActionFingerprint, ActionKind, ActionRecord, ActionStatus, has_unreconciled_unknown_write,
    unreconciled_unknown_writes,
};
pub use approval::{
    ApprovalRecord, ApprovalSource, ApprovalValidationContext, ApprovalValidationError,
    ExecutionGrant, ExecutionGrantBasis, validate_approval,
};
pub use checkpoint::{
    BudgetSpent, CHECKPOINT_SCHEMA_VERSION, Checkpoint, ContextRef, PendingActionSnapshot,
    VerifiedFact,
};
pub use circuit_breaker::{
    CircuitBreakerDecision, CircuitBreakerLimits, DEFAULT_MAX_CONSECUTIVE_SAME_ERRORS,
    HardStopReason, TopUpReason, apply_round_top_up, evaluate_circuit_breakers,
    record_error_observation,
};
pub use clock::{Clock, SystemClock};
pub use credentials::{
    AccessCodeError, AccessCodeLifecycle, AccessCodeLifecycleError, EphemeralAccessCode,
    MAX_REMOTE_ACCESS_CODE_BYTES, RemoteAccessCode,
};
pub use engine::{
    AutopilotEngine, CreateTicketRequest, DEFAULT_SHORT_WAIT_THRESHOLD_MS, EmergencyStopOutcome,
    EngineError, RestartRecoveryOutcome, RunUntilPausedOutcome, StepOutcome,
    TOOL_CONTEXT_BOOTSTRAP, TOOL_CONTEXT_READ, TOOL_CONTEXT_SEARCH, TOOL_FINISH_TICKET,
    TOOL_RECONCILE_UNKNOWN_ACTION, TOOL_REMOTE_ACTION, TOOL_REQUEST_CONTEXT_SELECTION,
    TOOL_REQUEST_USER_INFO, WaitTimeoutOutcome, builtin_tool_definitions,
    compute_action_fingerprint,
};
pub use ids::{
    ActionId, ApprovalId, ContextSourceId, DeviceId, EventSeq, IdError, IdempotencyKey,
    ModelProfileId, Revision, RunId, SequenceOverflowError, SessionGeneration, SessionId, TicketId,
};
pub use policy::{
    ActionPolicyInput, EffectivePolicy, PermissionLevel, PolicyDecision, PolicyDenyReason,
    PolicyRuleSet, evaluate_action_permission, merge_effective_policy,
};
pub use ports::{
    ActionExecutionContext, AttachmentRef, CommitStepRequest, CommitStepResult, ContextBootstrap,
    ContextError, ContextProvider, ContextScope, ContextSourceDescriptor, ControlConfirmation,
    CostEstimate, DEFAULT_TICKET_LIST_LIMIT, MAX_TICKET_LIST_LIMIT, MessageRole, ModelCallOutcome,
    ModelCapabilities, ModelDataScope, ModelError, ModelMessage, ModelProvider, ModelRequest,
    ModelResponse, ModelUsage, NotificationError, NotificationEvent, NotificationSeverity,
    Notifier, PairResult, ReadChunk, ReasoningEffort, RemoteActionRequest, RemoteActionResult,
    RemoteCapabilities, RemoteError, RemoteExecutor, RemoteInteractionState, SearchHit, SearchPage,
    StoreError, TicketCatalog, TicketEvent, TicketListPage, TicketListQuery, TicketRecord,
    TicketStateGroup, TicketStatusFilter, TicketStore, ToolCallRequest, ToolCallResponse,
    ToolDefinition,
};
pub use state::{
    CloseOutcome, HumanResolutionConfirmation, ReleaseOutcome, RemoteChannelKind,
    RemoteSessionRecord, RemoteSessionStatus, StateTransitionError, TicketStatus, WaitingReason,
};
