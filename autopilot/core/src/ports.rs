//! Autopilot 五大核心异步扩展插槽 Trait 与边界数据契约。
//!
//! 1. [`ContextProvider`]：只读背景知识来源检索与分页读取；
//! 2. [`ModelProvider`]：模型能力声明、费用预估与结构化工具/多模态调用；
//! 3. [`RemoteExecutor`]：远端控制码配对、执行、取消、急停与释放；
//! 4. [`TicketStore`]：带乐观锁与原子提交边界的工单持久化存储；
//! 5. [`Notifier`]：完全可选、best-effort 的外部事件通知通道。

use crate::action::{ActionKind, ActionRecord};
use crate::approval::{ApprovalRecord, ExecutionGrant};
use crate::checkpoint::Checkpoint;
use crate::credentials::RemoteAccessCode;
use crate::ids::{
    ActionId, ApprovalId, ContextSourceId, DeviceId, EventSeq, IdempotencyKey, ModelProfileId,
    Revision, RunId, SessionGeneration, SessionId, TicketId,
};
use crate::policy::PolicyRuleSet;
use crate::state::{
    HumanResolutionConfirmation, RemoteChannelKind, RemoteSessionRecord, TicketStatus,
    WaitingReason,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

// ============================================================================
// 1. ContextProvider
// ============================================================================

/// 背景来源的作用域分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextScope {
    /// 全局强制背景（其策略规则不可被项目背景放宽）。
    Global,
    /// 具体项目或环境背景。
    Project,
}

/// 背景来源元信息描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSourceDescriptor {
    /// 背景来源唯一标识。
    pub source_id: ContextSourceId,
    /// 面向展示的背景名称。
    pub name: String,
    /// 背景内容版本标识。
    pub version: String,
    /// 简明说明文本。
    pub description: String,
    /// 背景作用域（全局或项目）。
    pub scope: ContextScope,
    /// 可选附带的安全策略规则集。
    pub policy_rules: Option<PolicyRuleSet>,
}

/// 背景来源初始化引导摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBootstrap {
    /// 背景来源唯一标识。
    pub source_id: ContextSourceId,
    /// 当前快照版本。
    pub version: String,
    /// 引导摘要文本。
    pub summary: String,
    /// 推荐优先阅读的入口文档引用列表。
    pub entry_doc_refs: Vec<String>,
    /// 该版本背景附带的安全策略规则集。
    pub policy_rules: Option<PolicyRuleSet>,
}

/// 背景检索命中项。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchHit {
    /// 文档引用标识（用于后续 `read` 调用）。
    pub doc_ref: String,
    /// 文档标题。
    pub title: String,
    /// 命中摘要片段。
    pub snippet: String,
    /// 可选相关性分数。
    pub score: Option<f32>,
}

/// 分页检索返回结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchPage {
    /// 当前页命中的条目列表。
    pub items: Vec<SearchHit>,
    /// 是否还有后续页面。
    pub has_more: bool,
    /// 下一页游标。
    pub next_cursor: Option<String>,
}

/// 分段读取文档返回结构。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadChunk {
    /// 文档引用标识。
    pub doc_ref: String,
    /// 当前分段读取到的文本内容。
    pub content: String,
    /// 是否因达到 `max_chars` 上限而被截断。
    pub truncated: bool,
    /// 读取后续分段时使用的游标。
    pub next_cursor: Option<String>,
}

/// 背景来源访问错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ContextError {
    /// 目标背景或文档不存在。
    #[error("未找到目标背景文档：{0}")]
    NotFound(String),
    /// 分页游标无效或已过期。
    #[error("无效的背景分页游标：{0}")]
    InvalidCursor(String),
    /// 背景来源暂时不可用。
    #[error("背景来源暂不可用：{0}")]
    Unavailable(String),
    /// 背景提供方内部错误。
    #[error("背景来源内部错误：{0}")]
    Internal(String),
}

/// 背景知识来源扩展插槽。
#[async_trait]
pub trait ContextProvider: Send + Sync {
    /// 返回背景来源的静态元信息描述。
    async fn describe(&self) -> Result<ContextSourceDescriptor, ContextError>;

    /// 拉取背景初始化引导摘要与入口文档引用。
    async fn bootstrap(&self) -> Result<ContextBootstrap, ContextError>;

    /// 在背景来源内执行分页检索。
    async fn search(
        &self,
        query: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<SearchPage, ContextError>;

    /// 按游标与字符数上限分段读取指定文档。
    async fn read(
        &self,
        doc_ref: &str,
        cursor: Option<&str>,
        max_chars: usize,
    ) -> Result<ReadChunk, ContextError>;
}

// ============================================================================
// 2. ModelProvider
// ============================================================================

/// 模型推理投入档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    /// 不开启额外推理思考。
    None,
    /// 低档推理。
    Low,
    /// 中档推理。
    Medium,
    /// 高档推理。
    High,
    /// 最高档推理。
    Max,
}

/// 模型数据驻留与外发范围声明。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelDataScope {
    /// 纯本地部署模型（不出内网/本机）。
    Local,
    /// 企业私有云/专有租户模型。
    PrivateCloud,
    /// 公有云第三方托管模型。
    PublicCloud,
}

/// 精简 4 项模型能力声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCapabilities {
    /// 是否支持视觉/图像输入。
    pub supports_vision: bool,
    /// 支持的推理投入档位列表。
    pub reasoning_efforts: Vec<ReasoningEffort>,
    /// 上下文窗口最大 Token 数。
    pub context_window_tokens: u32,
    /// 模型数据驻留范围。
    pub data_scope: ModelDataScope,
}

/// 图文附件引用元数据（核心契约仅传递引用，不内嵌大体积二进制/Base64 原文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    /// 附件存储或缓存唯一标识。
    pub id: String,
    /// MIME 媒体类型（如 `image/png`、`image/webp`）。
    pub media_type: String,
    /// 附件原始字节长度。
    pub byte_len: u64,
}

/// 暴露给模型的结构化工具声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// 工具名称。
    pub name: String,
    /// 工具用途说明。
    pub description: String,
    /// JSON Schema 格式的参数定义。
    pub input_schema: serde_json::Value,
}

/// 模型发起的结构化工具调用请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRequest {
    /// 本次调用关联 ID。
    pub call_id: String,
    /// 目标工具名称。
    pub name: String,
    /// 结构化 JSON 参数。
    pub arguments: serde_json::Value,
}

/// 回传给模型的结构化工具调用结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallResponse {
    /// 对应的调用关联 ID。
    pub call_id: String,
    /// 目标工具名称。
    pub name: String,
    /// 结构化 JSON 输出。
    pub output: serde_json::Value,
    /// 该工具调用是否返回了错误结果。
    pub is_error: bool,
}

/// 模型对话消息角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    /// 系统提示消息。
    System,
    /// 用户输入消息。
    User,
    /// 模型助手消息。
    Assistant,
    /// 工具执行结果消息。
    Tool,
}

/// 模型对话消息，支持图文附件引用与结构化工具调用/结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelMessage {
    /// 消息角色。
    pub role: MessageRole,
    /// 文本内容。
    pub text: String,
    /// 附带的图文附件引用元数据列表。
    pub attachments: Vec<AttachmentRef>,
    /// 助手发起的工具调用请求列表。
    pub tool_calls: Vec<ToolCallRequest>,
    /// 回传的工具调用响应列表。
    pub tool_results: Vec<ToolCallResponse>,
}

/// 单次模型调用请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRequest {
    /// 目标模型档案 ID。
    pub profile_id: ModelProfileId,
    /// 对话消息序列。
    pub messages: Vec<ModelMessage>,
    /// 可用工具定义列表。
    pub tools: Vec<ToolDefinition>,
    /// 期望的推理档位。
    pub reasoning_effort: Option<ReasoningEffort>,
    /// 最大输出 Token 限制。
    pub max_output_tokens: Option<u32>,
    /// 本次模型请求的幂等键。
    pub idempotency_key: IdempotencyKey,
}

/// 模型调用前的预估费用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostEstimate {
    /// 预估输入 Token 数。
    pub estimated_input_tokens: u32,
    /// 预估输出 Token 数。
    pub estimated_output_tokens: u32,
    /// 预估费用（微单位）。
    pub estimated_cost_micros: u64,
}

/// 模型调用完成后的实际用量与确认费用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    /// 实际输入 Token 数。
    pub input_tokens: u32,
    /// 实际输出 Token 数。
    pub output_tokens: u32,
    /// 命中缓存的输入 Token 数。
    pub cached_input_tokens: u32,
    /// 实际确认费用（微单位）。
    pub actual_cost_micros: u64,
}

/// 模型正常返回结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelResponse {
    /// 助手可见回复文本（不含隐藏思维链）。
    pub text: Option<String>,
    /// 助手提出的结构化工具调用请求列表。
    pub tool_calls: Vec<ToolCallRequest>,
    /// 本次调用的实际用量与费用。
    pub usage: ModelUsage,
    /// 供应商返回的结束原因标识。
    pub finish_reason: String,
}

/// 模型调用结果，显式区分正常完成、调用前取消与“可能已计费但结果未回”。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ModelCallOutcome {
    /// 正常收到完整响应与实际用量。
    Completed(ModelResponse),
    /// 在真正向供应商发出请求前已被取消（零计费敞口）。
    CancelledBeforeDispatch {
        /// 取消原因说明。
        reason: String,
    },
    /// 请求发出后因超时或连接中断未收到响应，供应商侧可能已产生计费。
    UncertainBilling {
        /// 用于计入 `estimated_cost_micros` 的保守费用预估。
        estimated_cost: CostEstimate,
        /// 中断或超时原因说明。
        reason: String,
    },
}

/// 模型提供方错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ModelError {
    /// 请求了当前模型不支持的能力（例如向无视觉模型传入图片）。
    #[error("模型不支持所请求的能力：{0}")]
    UnsupportedCapability(String),
    /// 请求内容超出上下文窗口限制。
    #[error("请求超出模型上下文窗口限制：{0}")]
    ContextWindowExceeded(String),
    /// 触发供应商限流。
    #[error("模型接口触发限流：{0}")]
    RateLimited(String),
    /// 模型认证凭据失效。
    #[error("模型认证失败：{0}")]
    AuthenticationFailed(String),
    /// 模型服务暂不可用。
    #[error("模型服务不可用：{0}")]
    Unavailable(String),
    /// 底层传输失败。
    #[error("模型传输错误：{0}")]
    Transport(String),
    /// 模型提供方内部错误。
    #[error("模型提供方内部错误：{0}")]
    Internal(String),
}

/// 大模型提供方扩展插槽。
#[async_trait]
pub trait ModelProvider: Send + Sync {
    /// 返回当前模型配置档案 ID。
    fn profile_id(&self) -> &ModelProfileId;

    /// 声明当前模型的 4 项核心能力。
    fn capabilities(&self) -> ModelCapabilities;

    /// 调用前估算本次请求的 Token 与费用，用于预检工单费用硬上限。
    ///
    /// # Errors
    ///
    /// 当请求能力不匹配或超上下文窗口时返回 [`ModelError`]。
    fn estimate_cost(&self, request: &ModelRequest) -> Result<CostEstimate, ModelError>;

    /// 执行一次模型生成调用。
    async fn generate(&self, request: &ModelRequest) -> Result<ModelCallOutcome, ModelError>;
}

// ============================================================================
// 3. RemoteExecutor
// ============================================================================

/// 远端动作执行上下文，强绑定动作、幂等键、目标设备与会话代际。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionExecutionContext {
    /// 当前动作唯一标识。
    pub action_id: ActionId,
    /// 当前动作幂等键。
    pub idempotency_key: IdempotencyKey,
    /// 绑定的远端目标设备 ID。
    pub target_device_id: DeviceId,
    /// 绑定的远端会话 ID。
    pub session_id: SessionId,
    /// 绑定的远端会话代际号。
    pub session_generation: SessionGeneration,
}

/// 远端执行动作请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteActionRequest {
    /// 动作分类（只读、后台写或 GUI 输入）。
    pub kind: ActionKind,
    /// 要调用的远端工具名称。
    pub tool_name: String,
    /// 结构化工具参数。
    pub arguments: serde_json::Value,
    /// 可选单次执行超时（毫秒）。
    pub timeout_ms: Option<u64>,
}

/// 远端执行动作返回结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteActionResult {
    /// 结构化执行结果载荷。
    pub output: serde_json::Value,
    /// 脱敏后的人类可读摘要。
    pub summary: String,
    /// 附带的截图或文件引用元数据。
    pub attachments: Vec<AttachmentRef>,
}

/// 当前远端会话的轻量交互态与写前外部状态漂移摘要。
///
/// 核心层仅通过该只读快照判断是否需要对现场人工 GUI 输入让权或中止过期后台写操作，
/// 不在核心库中耦合任何桌面锁或具体平台 GUI 实现细节。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteInteractionState {
    /// 远端桌面当前是否存在人工活跃键鼠交互。
    pub gui_human_active: bool,
    /// 写操作前检测到的外部状态漂移说明（若为 `Some`，说明环境已被人工或其他进程改动）。
    pub external_state_drift: Option<String>,
}

/// 当前远端会话支持的能力集合。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCapabilities {
    /// 是否支持命令行/Shell 执行。
    pub supports_shell: bool,
    /// 是否支持受控文件传输。
    pub supports_file_transfer: bool,
    /// 是否支持桌面视觉观测（截图/UI 树）。
    pub supports_gui_vision: bool,
    /// 是否支持交互式桌面键鼠输入。
    pub supports_gui_input: bool,
    /// 是否支持双端急停信号。
    pub supports_emergency_stop: bool,
    /// 当前会话暴露的具名工具列表。
    pub supported_tools: Vec<String>,
}

/// 配对成功后的会话建立结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairResult {
    /// 远端分配的会话 ID。
    pub session_id: SessionId,
    /// 远端会话代际号。
    pub session_generation: SessionGeneration,
    /// 已配对的目标设备 ID。
    pub target_device_id: DeviceId,
    /// 本次连接使用的通道类型。
    pub channel_kind: RemoteChannelKind,
    /// 配对成功建立的 UTC 时间。
    pub connected_at: DateTime<Utc>,
}

/// 取消、急停或释放控制命令的确认结果，显式区分已确认与结果未知。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlConfirmation {
    /// 远端已明确确认完成取消、急停或释放。
    Confirmed {
        /// 确认完成的 UTC 时间。
        confirmed_at: DateTime<Utc>,
        /// 可选补充说明。
        detail: Option<String>,
    },
    /// 请求超时或链路中断，无法确认远端是否已生效。
    Uncertain {
        /// 结果未知的具体原因。
        reason: String,
    },
}

/// 远端执行器错误集合。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RemoteError {
    /// 接入控制码格式不合法或校验失败。
    #[error("远端接入控制码无效：{0}")]
    InvalidCode(String),
    /// 接入控制码已过期。
    #[error("远端接入控制码已过期")]
    CodeExpired,
    /// 配对到的设备 ID 与期望目标设备不一致。
    #[error("目标设备不匹配：期望 {expected}，实际 {actual}")]
    TargetMismatch {
        /// 期望目标设备 ID。
        expected: String,
        /// 实际配对到的设备 ID。
        actual: String,
    },
    /// 远端控制权归属冲突（已被其他操作者持有）。
    #[error("远端会话归属冲突：{0}")]
    OwnerConflict(String),
    /// 远端目标通道槽位已被占用。
    #[error("远端通道槽位已被占用：{0}")]
    SlotOccupied(String),
    /// 当前会话已被新会话顶替失效。
    #[error("当前远端会话已被替换")]
    SessionReplaced,
    /// 请求携带的会话代际号与当前会话不匹配。
    #[error("远端会话代际不匹配：期望 {expected}，实际 {actual}")]
    GenerationMismatch {
        /// 当前有效会话代际号。
        expected: SessionGeneration,
        /// 请求携带的会话代际号。
        actual: SessionGeneration,
    },
    /// 现场远端 Agent 当前离线。
    #[error("远端 Agent 当前离线")]
    AgentOffline,
    /// 执行超时或断链导致远端动作是否落地未知（须标记动作 `Unknown`）。
    #[error("远端动作超时且结果未知：{reason}")]
    TimeoutOutcomeUnknown {
        /// 具体超时或中断原因。
        reason: String,
    },
    /// 远端拒绝本次操作权限。
    #[error("远端权限拒绝：{0}")]
    PermissionDenied(String),
    /// 底层网络或传输协议错误。
    #[error("远端传输错误：{0}")]
    Transport(String),
}

/// 远端执行器扩展插槽。
#[async_trait]
pub trait RemoteExecutor: Send + Sync {
    /// 校验脱敏接入凭据是否符合当前适配器的协议格式要求。
    ///
    /// # Errors
    ///
    /// 当凭据格式不被当前远端后端接受时返回 [`RemoteError::InvalidCode`]。
    fn validate_access_code(&self, code: &RemoteAccessCode) -> Result<(), RemoteError>;

    /// 使用脱敏接入凭据发起配对，并可选核验期望目标设备 ID。
    async fn pair(
        &self,
        code: &RemoteAccessCode,
        expected_target_id: Option<&str>,
    ) -> Result<PairResult, RemoteError>;

    /// 查询当前远端会话支持的能力与工具清单。
    async fn capabilities(
        &self,
        session_id: &SessionId,
        session_generation: SessionGeneration,
    ) -> Result<RemoteCapabilities, RemoteError>;

    /// 查询当前远端会话的轻量交互态与写前外部状态漂移摘要（只读）。
    async fn interaction_state(
        &self,
        session_id: &SessionId,
        session_generation: SessionGeneration,
    ) -> Result<RemoteInteractionState, RemoteError>;

    /// 在强绑定上下文下执行单个远端动作。
    async fn execute(
        &self,
        ctx: ActionExecutionContext,
        request: RemoteActionRequest,
    ) -> Result<RemoteActionResult, RemoteError>;

    /// 在强绑定上下文与可选一次性执行授权凭证下执行单个远端动作。
    ///
    /// 默认实现向后兼容旧只读执行器且严格 fail-closed：
    /// 仅放行 [`ActionKind::ReadOnly`]，其余写操作/GUI 输入一律返回 [`RemoteError::PermissionDenied`]。
    async fn execute_authorized(
        &self,
        ctx: ActionExecutionContext,
        request: RemoteActionRequest,
        _grant: Option<ExecutionGrant>,
    ) -> Result<RemoteActionResult, RemoteError> {
        if request.kind == ActionKind::ReadOnly {
            self.execute(ctx, request).await
        } else {
            Err(RemoteError::PermissionDenied(
                "当前远端执行器不支持受控写或授权执行".to_owned(),
            ))
        }
    }

    /// 取消正在执行中的指定动作，显式返回 `Confirmed` 或 `Uncertain`。
    async fn cancel(
        &self,
        ctx: &ActionExecutionContext,
    ) -> Result<ControlConfirmation, RemoteError>;

    /// 触发远端会话急停，显式返回 `Confirmed` 或 `Uncertain`。
    async fn emergency_stop(
        &self,
        session_id: &SessionId,
        session_generation: SessionGeneration,
        reason: &str,
    ) -> Result<ControlConfirmation, RemoteError>;

    /// 主动释放当前远端会话，显式返回 `Confirmed` 或 `Uncertain`。
    async fn release(
        &self,
        session_id: &SessionId,
        session_generation: SessionGeneration,
    ) -> Result<ControlConfirmation, RemoteError>;
}

// ============================================================================
// 4. TicketStore
// ============================================================================

/// 工单主记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketRecord {
    /// 工单唯一标识。
    pub ticket_id: TicketId,
    /// 当前活跃执行轮次 ID。
    pub active_run_id: RunId,
    /// 工单业务状态机当前状态。
    pub status: TicketStatus,
    /// 独立于 AI 结案结论的人工最终确认状态。
    pub human_confirmation: HumanResolutionConfirmation,
    /// 乐观锁版本号。
    pub revision: Revision,
    /// 当前最新已落盘事件序号。
    pub last_event_seq: EventSeq,
    /// 解耦保存的远端会话连接记录。
    pub remote_session: RemoteSessionRecord,
    /// 工单创建时间。
    pub created_at: DateTime<Utc>,
    /// 工单最近更新时间。
    pub updated_at: DateTime<Utc>,
}

/// 追加写入工单审计流的单条事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketEvent {
    /// 所属工单 ID。
    pub ticket_id: TicketId,
    /// 所属执行轮次 ID。
    pub run_id: RunId,
    /// 单调递增事件序号。
    pub seq: EventSeq,
    /// 事件类型标识。
    pub event_type: String,
    /// 脱敏后的结构化事件载荷。
    pub payload: serde_json::Value,
    /// 事件产生时间。
    pub created_at: DateTime<Utc>,
}

/// 单步原子提交请求。
///
/// 存储实现必须在单个原子事务内完成：
/// 1. 校验 `expected_version` 乐观锁与 `idempotency_key` 去重；
/// 2. 追加 `events`；
/// 3. 更新 `actions`、`approvals`、工单状态与远端会话记录；
/// 4. 推进 `checkpoint` 并递增工单 `revision`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitStepRequest {
    /// 目标工单 ID。
    pub ticket_id: TicketId,
    /// 期望的工单当前乐观锁版本号。
    pub expected_version: Revision,
    /// 本次原子提交的幂等键。
    pub idempotency_key: IdempotencyKey,
    /// 可选更新后的工单业务状态。
    pub updated_status: Option<TicketStatus>,
    /// 可选更新后的人工最终确认状态。
    pub updated_human_confirmation: Option<HumanResolutionConfirmation>,
    /// 可选更新后的远端会话记录。
    pub updated_remote_session: Option<RemoteSessionRecord>,
    /// 本步追加的事件列表。
    pub events: Vec<TicketEvent>,
    /// 本步新增或状态更新的动作记录列表。
    pub actions: Vec<ActionRecord>,
    /// 本步新增或消费更新的审批记录列表。
    pub approvals: Vec<ApprovalRecord>,
    /// 本步推进后的最新完整 `Checkpoint`。
    pub checkpoint: Checkpoint,
}

/// 单步原子提交成功返回结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitStepResult {
    /// 递增后的最新工单版本号。
    pub new_revision: Revision,
    /// 提交后的最新事件序号。
    pub last_event_seq: EventSeq,
}

/// 存储层错误定义。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StoreError {
    /// 目标记录不存在。
    #[error("未找到存储记录：{0}")]
    NotFound(String),
    /// 乐观锁版本号冲突。
    #[error("乐观锁版本冲突：期望 {expected}，实际 {actual}")]
    VersionConflict {
        /// 调用方期望版本号。
        expected: Revision,
        /// 存储中当前实际版本号。
        actual: Revision,
    },
    /// 幂等键已存在，拒绝重复提交。
    #[error("重复的幂等键：{key}")]
    DuplicateIdempotencyKey {
        /// 发生冲突的幂等键。
        key: IdempotencyKey,
    },
    /// 请求中的状态不满足一致性约束。
    #[error("无效的存储状态提交：{0}")]
    InvalidState(String),
    /// 底层存储引擎故障。
    #[error("存储后端错误：{0}")]
    Backend(String),
}

/// 工单持久化存储扩展插槽。
#[async_trait]
pub trait TicketStore: Send + Sync {
    /// 创建新工单及其初始 `Checkpoint`。
    async fn create_ticket(
        &self,
        ticket: TicketRecord,
        initial_checkpoint: Checkpoint,
    ) -> Result<(), StoreError>;

    /// 读取工单主记录。
    async fn load_ticket(&self, ticket_id: &TicketId) -> Result<Option<TicketRecord>, StoreError>;

    /// 读取工单最新 `Checkpoint`。
    async fn load_checkpoint(&self, ticket_id: &TicketId)
    -> Result<Option<Checkpoint>, StoreError>;

    /// 按事件序号增量读取工单事件列表。
    async fn list_events(
        &self,
        ticket_id: &TicketId,
        after_seq: Option<EventSeq>,
        limit: usize,
    ) -> Result<Vec<TicketEvent>, StoreError>;

    /// 读取工单关联的全部动作记录。
    async fn list_actions(&self, ticket_id: &TicketId) -> Result<Vec<ActionRecord>, StoreError>;

    /// 按审批 ID 读取一次性审批记录。
    async fn load_approval(
        &self,
        approval_id: &ApprovalId,
    ) -> Result<Option<ApprovalRecord>, StoreError>;

    /// 读取工单当前解耦保存的远端会话记录。
    async fn load_remote_session(
        &self,
        ticket_id: &TicketId,
    ) -> Result<Option<RemoteSessionRecord>, StoreError>;

    /// 原子提交单步状态变更（事件追加 + 动作/审批更新 + `Checkpoint` 推进 + `revision` 递增）。
    async fn commit_step(&self, request: CommitStepRequest)
    -> Result<CommitStepResult, StoreError>;

    /// 按工单 ID 与幂等键查询已落盘的原始提交结果。
    ///
    /// 用于“存储已落盘但响应丢失”场景下安全恢复原始 [`CommitStepResult`]，避免重复写入。
    async fn lookup_commit(
        &self,
        ticket_id: &TicketId,
        idempotency_key: &IdempotencyKey,
    ) -> Result<Option<CommitStepResult>, StoreError>;
}

/// 工单分页列表默认每页条数。
pub const DEFAULT_TICKET_LIST_LIMIT: usize = 20;

/// 工单分页列表硬上限条数（防止无界全表扫描）。
pub const MAX_TICKET_LIST_LIMIT: usize = 100;

/// 工单主态大类（用于多状态组合筛查）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketStateGroup {
    /// 运行态（`TicketStatus::Running`）。
    Running,
    /// 等待态（`TicketStatus::Waiting(_)`）。
    Waiting,
    /// 结案态（`TicketStatus::Closed(_)`）。
    Closed,
}

impl TicketStateGroup {
    /// 判断指定工单状态是否属于当前主态大类。
    #[must_use]
    pub const fn matches_status(self, status: TicketStatus) -> bool {
        match self {
            Self::Running => matches!(status, TicketStatus::Running),
            Self::Waiting => matches!(status, TicketStatus::Waiting(_)),
            Self::Closed => matches!(status, TicketStatus::Closed(_)),
        }
    }
}

/// 只读工单列表筛选条件。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum TicketStatusFilter {
    /// 返回全部工单。
    #[default]
    All,
    /// 仅返回处于运行态（`Running`）的工单。
    Running,
    /// 仅返回处于等待态（`Waiting(_)`）的工单。
    Waiting,
    /// 仅返回处于结案态（`Closed(_)`）的工单。
    Closed,
    /// 仅返回当前持有活跃远端会话（`remote_session.status == Active`）的工单。
    ActiveRemoteSession,
    /// 按一个或多个主态大类组合筛选（例如 `[Running, Waiting]`）。
    Groups(Vec<TicketStateGroup>),
    /// 按精确工单状态集合筛选（空集合不匹配任何工单）。
    ExactStatuses(Vec<TicketStatus>),
}

impl TicketStatusFilter {
    /// 判断单条工单记录是否命中当前筛选条件。
    #[must_use]
    pub fn matches(&self, ticket: &TicketRecord) -> bool {
        match self {
            Self::All => true,
            Self::Running => matches!(ticket.status, TicketStatus::Running),
            Self::Waiting => matches!(ticket.status, TicketStatus::Waiting(_)),
            Self::Closed => matches!(ticket.status, TicketStatus::Closed(_)),
            Self::ActiveRemoteSession => {
                ticket.remote_session.status == crate::state::RemoteSessionStatus::Active
            }
            Self::Groups(groups) => groups
                .iter()
                .any(|group| group.matches_status(ticket.status)),
            Self::ExactStatuses(statuses) => statuses.contains(&ticket.status),
        }
    }
}

/// 有界只读工单分页列表查询参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketListQuery {
    /// 工单状态筛选条件。
    pub status_filter: TicketStatusFilter,
    /// 请求每页返回条数（底层实现必须钳制在 `1..=MAX_TICKET_LIST_LIMIT`）。
    pub limit: usize,
    /// 上一页返回的不透明游标（首页传 `None`）。
    pub cursor: Option<String>,
}

impl Default for TicketListQuery {
    fn default() -> Self {
        Self {
            status_filter: TicketStatusFilter::All,
            limit: DEFAULT_TICKET_LIST_LIMIT,
            cursor: None,
        }
    }
}

impl TicketListQuery {
    /// 返回钳制到 `1..=MAX_TICKET_LIST_LIMIT` 区间内的有效分页大小。
    #[must_use]
    pub fn normalized_limit(&self) -> usize {
        self.limit.clamp(1, MAX_TICKET_LIST_LIMIT)
    }
}

/// 只读工单分页查询结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketListPage {
    /// 当前页工单主记录列表（仅含主记录与当前远端会话摘要，不加载事件流或附件）。
    pub items: Vec<TicketRecord>,
    /// 是否仍有后续页面可继续拉取。
    pub has_more: bool,
    /// 拉取下一页时携带的不透明游标。
    pub next_cursor: Option<String>,
}

/// 独立于 [`TicketStore`] 的只读工单目录分页查询插槽。
///
/// 保持与 [`TicketStore`] 正交，确保已有存储实现与测试 Mock 零破坏。
#[async_trait]
pub trait TicketCatalog: Send + Sync {
    /// 按确定性排序与有界游标分页查询工单主记录列表。
    async fn list_tickets(&self, query: TicketListQuery) -> Result<TicketListPage, StoreError>;
}

// ============================================================================
// 5. Notifier
// ============================================================================

/// 通知严重级别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationSeverity {
    /// 普通进度通知。
    Info,
    /// 需要留意的告警信息。
    Warning,
    /// 需要人工介入或审批的阻塞提醒。
    ActionRequired,
    /// 触发急停、硬上限或严重异常的紧急通知。
    Critical,
}

/// 推送给外部渠道的脱敏通知事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationEvent {
    /// 关联工单 ID。
    pub ticket_id: TicketId,
    /// 关联执行轮次 ID。
    pub run_id: RunId,
    /// 严重级别。
    pub severity: NotificationSeverity,
    /// 通知标题。
    pub title: String,
    /// 脱敏后的通知正文。
    pub message: String,
    /// 若工单处于等待态，附带具体等待原因。
    pub waiting_reason: Option<WaitingReason>,
    /// 事件发生时间。
    pub occurred_at: DateTime<Utc>,
}

/// 通知投递错误（best-effort，不反向污染核心状态机）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NotificationError {
    /// 外部通知投递失败。
    #[error("通知投递失败：{0}")]
    DeliveryFailed(String),
}

/// 完全可选的外部通知推送插槽（best-effort 语义，失败不得回滚或污染核心业务状态）。
#[async_trait]
pub trait Notifier: Send + Sync {
    /// 发送一条单向通知事件。
    async fn notify(&self, event: &NotificationEvent) -> Result<(), NotificationError>;
}
