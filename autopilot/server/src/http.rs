//! 10 个核心无头 HTTP + SSE 路由实现与脱敏响应 DTO。

use std::{
    collections::HashSet,
    convert::Infallible,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
    middleware,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use futures_util::Stream;
use remoteops_ai::{AiProtocol, MAX_IMAGE_BYTES};
use remoteops_autopilot_core::{
    ActionId, ActionKind, ActionRecord, ActionStatus, AutopilotEngine, BudgetSpent, Checkpoint,
    CircuitBreakerLimits, Clock, ContextRef, ContextSourceId, ControlConfirmation,
    CreateTicketRequest, DEFAULT_TICKET_LIST_LIMIT, DeviceId, EngineError, EphemeralAccessCode,
    EventSeq, HumanResolutionConfirmation, ModelCapabilities, ModelDataScope, ModelError,
    ModelProfileId, PendingActionSnapshot, PermissionLevel, PolicyRuleSet, ReasoningEffort,
    RemoteAccessCode, RemoteSessionRecord, Revision, SessionGeneration, SessionId, StoreError,
    TicketCatalog, TicketId, TicketListQuery, TicketRecord, TicketStateGroup, TicketStatus,
    TicketStatusFilter, TicketStore, VerifiedFact,
};
use remoteops_autopilot_remoteops::ModelPricing;
use remoteops_autopilot_worker::WorkerHandle;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;
use zeroize::Zeroize as _;

use crate::{
    attachments::{AttachmentError, DiskAttachmentStore},
    auth::{BearerTokenAuth, require_bearer_auth},
    context::{ContextCatalogEntry, ContextRegistry},
};

const ATTACHMENT_BODY_LIMIT_BYTES: usize = MAX_IMAGE_BYTES + 1024;
const DEFAULT_ACCESS_CODE_TTL_MINS: i64 = 10;
const DEFAULT_ACCESS_CODE_MAX_ATTEMPTS: u32 = 3;
const SSE_BATCH_SIZE: usize = 64;
const SSE_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
const SSE_FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// 对外暴露的脱敏模型池目录条目（绝不含 `api_key`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalogEntry {
    /// 模型档案唯一标识。
    pub profile_id: ModelProfileId,
    /// 上游模型名称。
    pub model: String,
    /// 调用协议（`auto` / `responses` / `chat_completions` / `anthropic`）。
    pub protocol: AiProtocol,
    /// 模型能力声明（视觉、推理档位、上下文窗口、数据驻留范围）。
    pub capabilities: ModelCapabilities,
    /// 微单位计价配置。
    pub pricing: ModelPricing,
    /// 是否为服务端默认模型档案。
    pub is_default: bool,
    /// 服务端为默认模型配置的默认推理档位（非默认项通常为 `None`）。
    pub default_reasoning_effort: Option<ReasoningEffort>,
}

/// 无头 HTTP/SSE 服务共享应用状态（与 `AutopilotWorker` 同进程共享同一个 `Arc<AutopilotEngine>`）。
#[derive(Clone)]
pub struct AppState {
    /// 核心编排引擎（持有内存短暂控制码 `EphemeralAccessCode`）。
    pub engine: Arc<AutopilotEngine>,
    /// 异步不阻塞工单存储。
    pub store: Arc<dyn TicketStore>,
    /// 异步不阻塞只读工单分页目录。
    pub catalog: Arc<dyn TicketCatalog>,
    /// 后台调度器句柄（唤醒、SSE 广播、独立急停抢占）。
    pub worker: WorkerHandle,
    /// 受保护本地磁盘图片附件存储。
    pub attachments: Arc<DiskAttachmentStore>,
    /// 已登记背景来源注册表（区分 `Global` 与 `Project`）。
    pub contexts: Arc<ContextRegistry>,
    /// 注入式时钟。
    pub clock: Arc<dyn Clock>,
    /// Bearer Token 固定摘要鉴权器。
    pub auth: BearerTokenAuth,
    /// 默认模型档案 ID。
    pub default_model_profile_id: ModelProfileId,
    /// 可选默认推理投入档位。
    pub default_reasoning_effort: Option<ReasoningEffort>,
    /// 已注册的模型档案 ID 集合。
    pub registered_model_profiles: Arc<HashSet<ModelProfileId>>,
    /// 脱敏模型池目录（不含 `api_key`，供 `GET /api/v1/models` 与建单预检使用）。
    pub model_catalog: Arc<Vec<ModelCatalogEntry>>,
    /// 服务端级全局安全底线规则（强制包含只读封顶策略）。
    pub server_global_rules: PolicyRuleSet,
    /// 默认四道熔断阀配置。
    pub default_circuit_breaker_limits: CircuitBreakerLimits,
    /// 当前是否配置了真实 Relay（供 `/healthz` 返回）。
    pub relay_configured: bool,
}

impl AppState {
    /// 返回强制 M3-A 只读封顶的默认全局安全策略底线。
    #[must_use]
    pub fn default_readonly_global_rules() -> PolicyRuleSet {
        PolicyRuleSet {
            max_permission: PermissionLevel::ReadOnly,
            forbid_write_actions: true,
            forbid_gui_input: true,
            forbid_external_data_egress: false,
            denied_commands: std::collections::BTreeSet::new(),
        }
    }

    fn find_model_entry(&self, profile_id: &ModelProfileId) -> Option<&ModelCatalogEntry> {
        self.model_catalog
            .iter()
            .find(|entry| &entry.profile_id == profile_id)
    }
}

/// 组装核心无头 HTTP + SSE 路由（含模型池/背景目录与中途切模型、续杯、候选确认接口）。
pub fn build_router(state: AppState) -> Router {
    let attachment_upload_route = Router::new()
        .route("/attachments", post(upload_attachment))
        .layer(DefaultBodyLimit::max(ATTACHMENT_BODY_LIMIT_BYTES));

    let api_v1 = Router::new()
        .merge(attachment_upload_route)
        .route("/models", get(list_models))
        .route("/contexts", get(list_contexts))
        .route("/tickets", post(create_ticket).get(list_tickets))
        .route("/tickets/{id}", get(get_ticket_detail))
        .route("/tickets/{id}/events", get(stream_ticket_events))
        .route("/tickets/{id}/reply", post(submit_reply))
        .route("/tickets/{id}/access-code", post(submit_access_code))
        .route("/tickets/{id}/model", post(switch_ticket_model))
        .route("/tickets/{id}/top-up", post(top_up_ticket))
        .route("/tickets/{id}/context", post(confirm_ticket_context))
        .route("/tickets/{id}/emergency-stop", post(emergency_stop_ticket))
        .route("/tickets/{id}/confirm", post(confirm_ticket))
        .layer(middleware::from_fn_with_state(
            state.auth.clone(),
            require_bearer_auth,
        ));

    Router::new()
        .route("/healthz", get(healthz))
        .nest("/api/v1", api_v1)
        .with_state(state)
}

// ============================================================================
// HTTP 请求/响应 DTO（绝不含控制码回显或图片原文）
// ============================================================================

/// `POST /api/v1/tickets` 请求体（自定义 `Debug` 严格隐藏 `access_code`）。
#[derive(Deserialize)]
pub struct CreateTicketHttpRequest {
    /// 初始问题描述文本。
    pub prompt: String,
    /// 可选已上传图片附件 ID 列表（最多 5 张，不可重复）。
    #[serde(default)]
    pub attachment_ids: Vec<String>,
    /// 可选已启用的 `Project` 作用域背景来源 ID 列表（与 `candidate_context_sources` 互斥）。
    #[serde(default)]
    pub selected_context_sources: Vec<String>,
    /// 可选多背景候选来源 ID 列表（最多 10 个，与 `selected_context_sources` 互斥；传入后自动进入候选识别模式）。
    #[serde(default)]
    pub candidate_context_sources: Vec<String>,
    /// 可选指定已注册的模型档案 ID。
    #[serde(default)]
    pub model_profile_id: Option<String>,
    /// 可选推理投入档位（未传则取服务端默认档位）。
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// 可选权限请求（M3-A 仅允许 `read_only`，传入更高权限直接返回 `422` 拒绝）。
    #[serde(default)]
    pub requested_permission: Option<PermissionLevel>,
    /// 可选远端接入控制码（仅入内存 `EphemeralAccessCode`，绝不落盘、不打日志、不回显）。
    #[serde(default)]
    pub access_code: Option<String>,
}

impl Drop for CreateTicketHttpRequest {
    fn drop(&mut self) {
        if let Some(code) = self.access_code.as_mut() {
            code.zeroize();
        }
    }
}

impl std::fmt::Debug for CreateTicketHttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateTicketHttpRequest")
            .field("prompt_len", &self.prompt.len())
            .field("attachment_ids", &self.attachment_ids)
            .field("selected_context_sources", &self.selected_context_sources)
            .field("candidate_context_sources", &self.candidate_context_sources)
            .field("model_profile_id", &self.model_profile_id)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("requested_permission", &self.requested_permission)
            .field("has_access_code", &self.access_code.is_some())
            .finish()
    }
}

/// `POST /api/v1/tickets/{id}/model` 请求体。
#[derive(Debug, Deserialize)]
pub struct SwitchModelHttpRequest {
    /// 目标模型档案 ID。
    pub model_profile_id: String,
    /// 可选目标推理投入档位。
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// `POST /api/v1/tickets/{id}/context` 请求体。
#[derive(Debug, Deserialize)]
pub struct ConfirmContextHttpRequest {
    /// 确认归属的 `Project` 作用域背景来源 ID 列表。
    pub selected_context_sources: Vec<String>,
}

/// `GET /api/v1/models` 响应体。
#[derive(Debug, Serialize, Deserialize)]
pub struct ModelsCatalogResponse {
    /// 脱敏模型池目录（绝不含 `api_key`）。
    pub models: Vec<ModelCatalogEntry>,
}

/// `GET /api/v1/contexts` 响应体。
#[derive(Debug, Serialize, Deserialize)]
pub struct ContextsCatalogResponse {
    /// 脱敏背景来源目录（绝不含本地文件路径）。
    pub contexts: Vec<ContextCatalogEntry>,
}

/// `POST /api/v1/tickets/{id}/reply` 请求体。
#[derive(Debug, Deserialize)]
pub struct SubmitReplyHttpRequest {
    /// 补充文本内容。
    #[serde(default)]
    pub text: String,
    /// 可选补充图片附件 ID 列表。
    #[serde(default)]
    pub attachment_ids: Vec<String>,
}

/// `POST /api/v1/tickets/{id}/access-code` 请求体（自定义 `Debug` 隐藏明文）。
#[derive(Deserialize)]
pub struct SubmitAccessCodeHttpRequest {
    /// 新的远端接入控制码（仅入内存，绝不落盘或回显）。
    pub access_code: String,
}

impl Drop for SubmitAccessCodeHttpRequest {
    fn drop(&mut self) {
        self.access_code.zeroize();
    }
}

impl std::fmt::Debug for SubmitAccessCodeHttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubmitAccessCodeHttpRequest")
            .field("access_code", &"[REDACTED]")
            .finish()
    }
}

/// `POST /api/v1/tickets/{id}/emergency-stop` 可选请求体。
#[derive(Debug, Default, Deserialize)]
pub struct EmergencyStopHttpRequest {
    /// 急停原因说明（可选）。
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /api/v1/tickets/{id}/confirm` 请求体。
#[derive(Debug, Deserialize)]
pub struct HumanConfirmHttpRequest {
    /// 独立的人工最终确认状态。
    pub confirmation: HumanResolutionConfirmation,
    /// 可选人工备注说明。
    #[serde(default)]
    pub note: Option<String>,
}

/// 统一单工单返回包裹。
#[derive(Debug, Serialize, Deserialize)]
pub struct TicketEnvelope {
    /// 最新脱敏工单主记录。
    pub ticket: TicketRecord,
}

/// `GET /api/v1/tickets/{id}` 中的脱敏 `Checkpoint` 摘要。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointSummary {
    /// 快照 Schema 版本号。
    pub schema_version: u32,
    /// 对应的工单乐观锁版本号。
    pub revision: Revision,
    /// 对应的最新事件序号。
    pub last_event_seq: EventSeq,
    /// 已绑定的目标设备 ID。
    pub target_device_id: Option<DeviceId>,
    /// 当前会话 ID。
    pub session_id: Option<SessionId>,
    /// 当前会话代际号。
    pub session_generation: Option<SessionGeneration>,
    /// 当前活跃模型档案 ID。
    pub active_model_profile: Option<ModelProfileId>,
    /// 累计与本轮预算消耗统计。
    pub budget_spent: BudgetSpent,
    /// 已验证诊断事实摘要。
    pub verified_facts: Vec<VerifiedFact>,
    /// 未决动作快照（含 `Unknown` 状态）。
    pub pending_actions: Vec<PendingActionSnapshot>,
    /// 已引用背景版本与游标。
    pub context_refs: Vec<ContextRef>,
    /// 快照更新时间。
    pub updated_at: DateTime<Utc>,
}

impl From<Checkpoint> for CheckpointSummary {
    fn from(cp: Checkpoint) -> Self {
        Self {
            schema_version: cp.schema_version,
            revision: cp.revision,
            last_event_seq: cp.last_event_seq,
            target_device_id: cp.target_device_id,
            session_id: cp.session_id,
            session_generation: cp.session_generation,
            active_model_profile: cp.active_model_profile,
            budget_spent: cp.budget_spent,
            verified_facts: cp.verified_facts,
            pending_actions: cp.pending_actions,
            context_refs: cp.context_refs,
            updated_at: cp.updated_at,
        }
    }
}

/// `GET /api/v1/tickets/{id}` 中的脱敏动作摘要。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionSummary {
    /// 动作唯一标识。
    pub action_id: ActionId,
    /// 动作分类。
    pub kind: ActionKind,
    /// 动作当前状态。
    pub status: ActionStatus,
    /// 工具名称。
    pub tool_name: String,
    /// 脱敏摘要。
    pub summary: String,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 最近更新时间。
    pub updated_at: DateTime<Utc>,
    /// 收敛该 `Unknown` 动作的只读核对动作 ID。
    pub reconciled_by_action_id: Option<ActionId>,
}

impl From<ActionRecord> for ActionSummary {
    fn from(action: ActionRecord) -> Self {
        Self {
            action_id: action.action_id,
            kind: action.kind,
            status: action.status,
            tool_name: action.tool_name,
            summary: action.summary,
            created_at: action.created_at,
            updated_at: action.updated_at,
            reconciled_by_action_id: action.reconciled_by_action_id,
        }
    }
}

/// `GET /api/v1/tickets/{id}` 脱敏详情响应。
#[derive(Debug, Serialize, Deserialize)]
pub struct TicketDetailResponse {
    /// 工单主记录。
    pub ticket: TicketRecord,
    /// 脱敏 `Checkpoint` 摘要。
    pub checkpoint: Option<CheckpointSummary>,
    /// 脱敏动作列表摘要。
    pub actions: Vec<ActionSummary>,
    /// 解耦的远端会话状态记录。
    pub remote_session: RemoteSessionRecord,
}

/// `POST /api/v1/tickets/{id}/emergency-stop` 响应体。
#[derive(Debug, Serialize, Deserialize)]
pub struct EmergencyStopHttpResponse {
    /// 结案为 `Closed(Aborted)` 后的最新工单记录。
    pub ticket: TicketRecord,
    /// 远端急停确认态（诚实区分 `Confirmed` 与 `Uncertain`）。
    pub stop_confirmation: Option<ControlConfirmation>,
    /// 远端释放确认态（诚实区分 `Confirmed` 与 `Uncertain`）。
    pub release_confirmation: Option<ControlConfirmation>,
}

#[derive(Debug, Deserialize)]
struct ListTicketsQueryParams {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EventsQueryParams {
    #[serde(default)]
    after_seq: Option<String>,
}

// ============================================================================
// 统一安全 HTTP 错误响应（绝不回显凭据或堆栈）
// ============================================================================

struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }

    fn from_attachment(err: AttachmentError) -> Self {
        match err {
            AttachmentError::UnsupportedMediaType(msg) => Self::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_media_type",
                msg,
            ),
            AttachmentError::TooLarge { actual, max } => Self::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "payload_too_large",
                format!("图片大小 {actual} 字节超过上限 {max} 字节"),
            ),
            AttachmentError::BoundToAnotherTicket(id) => Self::new(
                StatusCode::FORBIDDEN,
                "attachment_forbidden",
                format!("附件 {id} 已绑定给其他工单，拒绝越权引用"),
            ),
            AttachmentError::EmptyPayload
            | AttachmentError::InvalidImage(_)
            | AttachmentError::TooManyAttachments { .. }
            | AttachmentError::DuplicateAttachmentId(_)
            | AttachmentError::NotFound(_) => Self::bad_request(err.to_string()),
            AttachmentError::Io(_) => Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "attachment_io_error",
                "附件存储读写失败",
            ),
        }
    }

    fn from_store(err: StoreError) -> Self {
        match err {
            StoreError::NotFound(msg) => Self::not_found(msg),
            StoreError::InvalidState(msg) => Self::bad_request(msg),
            StoreError::VersionConflict { .. } | StoreError::DuplicateIdempotencyKey { .. } => {
                Self::conflict(err.to_string())
            }
            StoreError::Backend(_) => Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                "持久化存储访问失败",
            ),
        }
    }

    fn from_engine(err: EngineError) -> Self {
        match err {
            EngineError::TicketNotFound(id) | EngineError::CheckpointNotFound(id) => {
                Self::not_found(format!("未找到工单：{id}"))
            }
            EngineError::ModelNotFound(id) => Self::bad_request(format!("未注册模型档案：{id}")),
            EngineError::Model(ModelError::UnsupportedCapability(msg)) => Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "unsupported_capability",
                msg,
            ),
            EngineError::ExternalDataEgressBlocked {
                profile_id,
                data_scope,
            } => Self::new(
                StatusCode::FORBIDDEN,
                "external_data_egress_blocked",
                format!(
                    "策略禁止向外部发送数据，已拦截公有云模型 {profile_id}（scope={data_scope:?}）"
                ),
            ),
            EngineError::HardCostCapExceeded(reason) => Self::new(
                StatusCode::CONFLICT,
                "hard_cost_cap_exceeded",
                format!("工单总费用已达管理员硬上限，拒绝续杯：{reason:?}"),
            ),
            EngineError::InvalidOperation(msg) => Self::conflict(msg),
            EngineError::StateTransition(err) => Self::conflict(err.to_string()),
            EngineError::Store(err) => Self::from_store(err),
            other => Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "engine_error",
                other.to_string(),
            ),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({
                "error": self.code,
                "message": self.message,
            })),
        )
            .into_response()
    }
}

// ============================================================================
// 路由 1：GET /healthz（免鉴权，零敏感信息）
// ============================================================================

async fn healthz(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "relay_configured": state.relay_configured,
    }))
}

// ============================================================================
// 路由 1B：GET /api/v1/models（脱敏模型池目录，绝不含 api_key）
// ============================================================================

async fn list_models(State(state): State<AppState>) -> Json<ModelsCatalogResponse> {
    Json(ModelsCatalogResponse {
        models: (*state.model_catalog).clone(),
    })
}

// ============================================================================
// 路由 1C：GET /api/v1/contexts（脱敏背景来源目录，绝不含本地文件路径）
// ============================================================================

async fn list_contexts(State(state): State<AppState>) -> Json<ContextsCatalogResponse> {
    Json(ContextsCatalogResponse {
        contexts: state.contexts.list_catalog_entries(),
    })
}

// ============================================================================
// 路由 2：POST /api/v1/attachments
// ============================================================================

async fn upload_attachment(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<remoteops_autopilot_core::AttachmentRef>), ApiError> {
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let store = Arc::clone(&state.attachments);
    let now = state.clock.now();

    let attachment_ref =
        tokio::task::spawn_blocking(move || store.store_upload_at(&content_type, &body, now))
            .await
            .map_err(|_| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "附件存储任务异常终止",
                )
            })?
            .map_err(ApiError::from_attachment)?;

    Ok((StatusCode::CREATED, Json(attachment_ref)))
}

// ============================================================================
// 路由 3：POST /api/v1/tickets
// ============================================================================

async fn create_ticket(
    State(state): State<AppState>,
    Json(mut req): Json<CreateTicketHttpRequest>,
) -> Result<(StatusCode, Json<TicketEnvelope>), ApiError> {
    if req.prompt.trim().is_empty() {
        return Err(ApiError::bad_request("问题描述 prompt 不能为空"));
    }

    // M3-A 只读权限封顶：显式传 external_approval / full_access 必须直接拒绝，绝不静默降级。
    let requested_permission = match req.requested_permission {
        None | Some(PermissionLevel::ReadOnly) => PermissionLevel::ReadOnly,
        Some(PermissionLevel::ExternalApproval | PermissionLevel::FullAccess) => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "permission_not_allowed",
                "当前阶段仅允许 read_only 权限，已显式拒绝写操作或提权请求",
            ));
        }
    };

    if !req.selected_context_sources.is_empty() && !req.candidate_context_sources.is_empty() {
        return Err(ApiError::bad_request(
            "selected_context_sources 与 candidate_context_sources 互斥，不可同时传入",
        ));
    }

    let (selected_context_sources, candidate_context_sources, candidate_identification_mode) =
        if req.candidate_context_sources.is_empty() {
            let selected = state
                .contexts
                .validate_selected_projects(&req.selected_context_sources)
                .map_err(ApiError::bad_request)?;
            (selected, Vec::new(), false)
        } else {
            let candidates = state
                .contexts
                .validate_candidate_projects(&req.candidate_context_sources)
                .map_err(ApiError::bad_request)?;
            (Vec::new(), candidates, true)
        };

    let model_profile_id = resolve_ticket_model_profile(&state, req.model_profile_id.take())?;
    let reasoning_effort = req.reasoning_effort.or(state.default_reasoning_effort);

    // 确保全局规则始终包含只读硬封顶；project_rules 留空，由引擎统一合并一次项目背景规则，绝不重复合并。
    let mut global_rules = state.server_global_rules.clone();
    global_rules.max_permission = PermissionLevel::ReadOnly;
    global_rules.forbid_write_actions = true;
    global_rules.forbid_gui_input = true;

    precheck_model_for_create_ticket(
        &state,
        &model_profile_id,
        reasoning_effort,
        !req.attachment_ids.is_empty(),
        &global_rules,
        &selected_context_sources,
    )?;

    let now = state.clock.now();
    let access_code = parse_optional_access_code(req.access_code.take(), now)?;

    let ticket_id = TicketId::generate();
    let att_store = Arc::clone(&state.attachments);
    let att_ids = std::mem::take(&mut req.attachment_ids);
    let initial_prompt = std::mem::take(&mut req.prompt);
    let bind_tid = ticket_id.clone();
    let bound =
        tokio::task::spawn_blocking(move || att_store.validate_and_bind(&att_ids, &bind_tid))
            .await
            .map_err(|_| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "附件绑定任务异常终止",
                )
            })?
            .map_err(ApiError::from_attachment)?;

    let create_req = CreateTicketRequest {
        ticket_id: Some(ticket_id.clone()),
        initial_prompt,
        attachments: bound.refs,
        model_profile_id,
        reasoning_effort,
        global_rules,
        project_rules: Vec::new(),
        selected_context_sources,
        candidate_context_sources,
        candidate_identification_mode,
        requested_permission,
        circuit_breaker_limits: state.default_circuit_breaker_limits.clone(),
        access_code,
    };

    let ticket = match state.engine.create_ticket(create_req).await {
        Ok(ticket) => ticket,
        Err(err) => {
            let att_store = Arc::clone(&state.attachments);
            let newly_bound = bound.newly_bound_ids;
            let _ = tokio::task::spawn_blocking(move || {
                att_store.rollback_binding(&newly_bound, &ticket_id);
            })
            .await;
            return Err(ApiError::from_engine(err));
        }
    };

    state
        .worker
        .notify_ticket_changed(&ticket.ticket_id, Some(ticket.revision));
    state.worker.wake_ticket(ticket.ticket_id.clone());

    Ok((StatusCode::CREATED, Json(TicketEnvelope { ticket })))
}

fn resolve_ticket_model_profile(
    state: &AppState,
    raw: Option<String>,
) -> Result<ModelProfileId, ApiError> {
    match raw {
        Some(value) => {
            let parsed = ModelProfileId::new(value)
                .map_err(|err| ApiError::bad_request(format!("无效 model_profile_id：{err}")))?;
            if !state.registered_model_profiles.contains(&parsed) {
                return Err(ApiError::bad_request(format!("未注册的模型档案：{parsed}")));
            }
            Ok(parsed)
        }
        None => Ok(state.default_model_profile_id.clone()),
    }
}

fn precheck_model_for_create_ticket(
    state: &AppState,
    model_profile_id: &ModelProfileId,
    reasoning_effort: Option<ReasoningEffort>,
    has_attachments: bool,
    global_rules: &PolicyRuleSet,
    selected_context_sources: &[ContextSourceId],
) -> Result<(), ApiError> {
    let Some(entry) = state.find_model_entry(model_profile_id) else {
        return Ok(());
    };
    if let Some(effort) = reasoning_effort
        && effort != ReasoningEffort::None
        && !entry.capabilities.reasoning_efforts.contains(&effort)
    {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported_capability",
            format!("模型档案 {model_profile_id} 不支持推理档位 {effort:?}"),
        ));
    }
    if has_attachments && !entry.capabilities.supports_vision {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unsupported_capability",
            format!("模型档案 {model_profile_id} 不支持视觉/图片附件输入"),
        ));
    }
    let forbids_egress = state
        .contexts
        .forbids_external_data_egress(global_rules, selected_context_sources);
    if forbids_egress && entry.capabilities.data_scope == ModelDataScope::PublicCloud {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "external_data_egress_blocked",
            format!("当前策略禁止向外部发送数据，已拒绝使用公有云模型 {model_profile_id}"),
        ));
    }
    Ok(())
}

fn parse_optional_access_code(
    raw: Option<String>,
    now: DateTime<Utc>,
) -> Result<Option<EphemeralAccessCode>, ApiError> {
    let Some(mut raw_secret) = raw else {
        return Ok(None);
    };
    let parsed_res = RemoteAccessCode::parse(raw_secret.as_str());
    raw_secret.zeroize();
    let parsed = parsed_res
        .map_err(|err| ApiError::bad_request(format!("远端接入控制码格式校验失败：{err}")))?;
    Ok(Some(EphemeralAccessCode::new(
        parsed,
        now + ChronoDuration::minutes(DEFAULT_ACCESS_CODE_TTL_MINS),
        DEFAULT_ACCESS_CODE_MAX_ATTEMPTS,
    )))
}

// ============================================================================
// 路由 4：GET /api/v1/tickets
// ============================================================================

async fn list_tickets(
    State(state): State<AppState>,
    Query(params): Query<ListTicketsQueryParams>,
) -> Result<Json<remoteops_autopilot_core::TicketListPage>, ApiError> {
    let status_filter = parse_status_filter(params.status.as_deref())?;
    let query = TicketListQuery {
        status_filter,
        limit: params.limit.unwrap_or(DEFAULT_TICKET_LIST_LIMIT),
        cursor: params.cursor.filter(|c| !c.is_empty()),
    };
    let page = state
        .catalog
        .list_tickets(query)
        .await
        .map_err(ApiError::from_store)?;
    Ok(Json(page))
}

fn parse_status_filter(raw: Option<&str>) -> Result<TicketStatusFilter, ApiError> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(TicketStatusFilter::All);
    };
    match text.to_ascii_lowercase().as_str() {
        "all" => Ok(TicketStatusFilter::All),
        "running" => Ok(TicketStatusFilter::Running),
        "waiting" => Ok(TicketStatusFilter::Waiting),
        "closed" => Ok(TicketStatusFilter::Closed),
        "active_remote_session" => Ok(TicketStatusFilter::ActiveRemoteSession),
        multi if multi.contains(',') => {
            let mut groups = Vec::new();
            for part in multi.split(',') {
                let group = match part.trim() {
                    "running" => TicketStateGroup::Running,
                    "waiting" => TicketStateGroup::Waiting,
                    "closed" => TicketStateGroup::Closed,
                    other => {
                        return Err(ApiError::bad_request(format!(
                            "无效的工单状态过滤项：{other}"
                        )));
                    }
                };
                if !groups.contains(&group) {
                    groups.push(group);
                }
            }
            Ok(TicketStatusFilter::Groups(groups))
        }
        other => Err(ApiError::bad_request(format!(
            "不支持的工单状态筛选值：{other}"
        ))),
    }
}

// ============================================================================
// 路由 5：GET /api/v1/tickets/{id}
// ============================================================================

async fn get_ticket_detail(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> Result<Json<TicketDetailResponse>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let ticket = state
        .store
        .load_ticket(&ticket_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or_else(|| ApiError::not_found(format!("未找到工单：{ticket_id}")))?;
    let checkpoint = state
        .store
        .load_checkpoint(&ticket_id)
        .await
        .map_err(ApiError::from_store)?
        .map(CheckpointSummary::from);
    let actions = state
        .store
        .list_actions(&ticket_id)
        .await
        .map_err(ApiError::from_store)?
        .into_iter()
        .map(ActionSummary::from)
        .collect();
    let remote_session = ticket.remote_session.clone();

    Ok(Json(TicketDetailResponse {
        ticket,
        checkpoint,
        actions,
        remote_session,
    }))
}

// ============================================================================
// 路由 6：GET /api/v1/tickets/{id}/events（SSE 实时流 + Last-Event-ID 续传）
// ============================================================================

struct MpscEventStream {
    rx: mpsc::Receiver<Result<Event, Infallible>>,
}

impl Stream for MpscEventStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

async fn stream_ticket_events(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<EventsQueryParams>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    if state
        .store
        .load_ticket(&ticket_id)
        .await
        .map_err(ApiError::from_store)?
        .is_none()
    {
        return Err(ApiError::not_found(format!("未找到工单：{ticket_id}")));
    }

    let initial_after_seq = parse_after_seq(&headers, query.after_seq.as_deref())?;
    let broadcast_rx = state.worker.subscribe_events();
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(64);
    let store = Arc::clone(&state.store);

    tokio::spawn(async move {
        pump_sse_events(store, ticket_id, initial_after_seq, broadcast_rx, tx).await;
    });

    Ok(Sse::new(MpscEventStream { rx }).keep_alive(
        KeepAlive::new()
            .interval(SSE_KEEP_ALIVE_INTERVAL)
            .text("keep-alive"),
    ))
}

async fn pump_sse_events(
    store: Arc<dyn TicketStore>,
    ticket_id: TicketId,
    mut last_sent_seq: Option<EventSeq>,
    mut broadcast_rx: tokio::sync::broadcast::Receiver<
        remoteops_autopilot_worker::TicketChangeNotice,
    >,
    tx: mpsc::Sender<Result<Event, Infallible>>,
) {
    let mut fallback = tokio::time::interval(SSE_FALLBACK_POLL_INTERVAL);
    fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    fallback.tick().await;

    loop {
        if !drain_persisted_events(&store, &ticket_id, &mut last_sent_seq, &tx).await {
            break;
        }

        // 追平所有已落盘事件后，若工单已结案则正常结束 SSE 流；后续 /confirm 可携带 Last-Event-ID 重连补齐。
        match store.load_ticket(&ticket_id).await {
            Ok(Some(ticket)) if ticket.status.is_closed() => {
                let sent_val = last_sent_seq.map_or(0, EventSeq::value);
                if ticket.last_event_seq.value() <= sent_val {
                    break;
                }
                continue;
            }
            Ok(None) | Err(_) => break,
            Ok(Some(_)) => {}
        }

        tokio::select! {
            biased;
            () = tx.closed() => break,
            recv = broadcast_rx.recv() => {
                match recv {
                    Ok(notice) if notice.ticket_id == ticket_id => {}
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = fallback.tick() => {}
        }
    }
}

async fn drain_persisted_events(
    store: &Arc<dyn TicketStore>,
    ticket_id: &TicketId,
    last_sent_seq: &mut Option<EventSeq>,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
) -> bool {
    loop {
        let Ok(batch) = store
            .list_events(ticket_id, *last_sent_seq, SSE_BATCH_SIZE)
            .await
        else {
            return false;
        };
        let batch_len = batch.len();
        for ev in batch {
            let Ok(data) = serde_json::to_string(&ev) else {
                return false;
            };
            let sse_event = Event::default()
                .id(ev.seq.to_string())
                .event(ev.event_type)
                .data(data);
            if tx.send(Ok(sse_event)).await.is_err() {
                return false;
            }
            *last_sent_seq = Some(ev.seq);
        }
        if batch_len < SSE_BATCH_SIZE {
            return true;
        }
    }
}

fn parse_after_seq(
    headers: &HeaderMap,
    query_after_seq: Option<&str>,
) -> Result<Option<EventSeq>, ApiError> {
    let raw = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| query_after_seq.map(str::trim).filter(|s| !s.is_empty()));

    match raw {
        None => Ok(None),
        Some(text) => text
            .parse::<u64>()
            .map(|val| Some(EventSeq::new(val)))
            .map_err(|_| ApiError::bad_request(format!("无效的事件序号游标：{text}"))),
    }
}

// ============================================================================
// 路由 7：POST /api/v1/tickets/{id}/reply
// ============================================================================

async fn submit_reply(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(req): Json<SubmitReplyHttpRequest>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    if req.text.trim().is_empty() && req.attachment_ids.is_empty() {
        return Err(ApiError::bad_request("回复文本与附件列表不能同时为空"));
    }

    let existing = state
        .store
        .load_ticket(&ticket_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or_else(|| ApiError::not_found(format!("未找到工单：{ticket_id}")))?;
    if existing.status.is_closed() {
        return Err(ApiError::conflict(
            "已结案工单不可直接补充消息，请先人工重开",
        ));
    }

    let att_store = Arc::clone(&state.attachments);
    let att_ids = req.attachment_ids;
    let bind_tid = ticket_id.clone();
    let bound =
        tokio::task::spawn_blocking(move || att_store.validate_and_bind(&att_ids, &bind_tid))
            .await
            .map_err(|_| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "附件绑定任务异常终止",
                )
            })?
            .map_err(ApiError::from_attachment)?;

    let ticket = match state
        .engine
        .submit_user_reply(&ticket_id, req.text, bound.refs)
        .await
    {
        Ok(ticket) => ticket,
        Err(err) => {
            let att_store = Arc::clone(&state.attachments);
            let newly_bound = bound.newly_bound_ids;
            let _ = tokio::task::spawn_blocking(move || {
                att_store.rollback_binding(&newly_bound, &ticket_id);
            })
            .await;
            return Err(ApiError::from_engine(err));
        }
    };

    state
        .worker
        .notify_ticket_changed(&ticket.ticket_id, Some(ticket.revision));
    state.worker.wake_ticket(ticket.ticket_id.clone());

    Ok(Json(TicketEnvelope { ticket }))
}

// ============================================================================
// 路由 8：POST /api/v1/tickets/{id}/access-code
// ============================================================================

async fn submit_access_code(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(req): Json<SubmitAccessCodeHttpRequest>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let parsed = RemoteAccessCode::parse(req.access_code.as_str())
        .map_err(|err| ApiError::bad_request(format!("远端接入控制码格式无效：{err}")))?;
    drop(req);

    let ephemeral = EphemeralAccessCode::new(
        parsed,
        state.clock.now() + ChronoDuration::minutes(DEFAULT_ACCESS_CODE_TTL_MINS),
        DEFAULT_ACCESS_CODE_MAX_ATTEMPTS,
    );

    let ticket = state
        .engine
        .submit_access_code(&ticket_id, ephemeral)
        .await
        .map_err(ApiError::from_engine)?;

    state
        .worker
        .notify_ticket_changed(&ticket.ticket_id, Some(ticket.revision));
    state.worker.wake_ticket(ticket.ticket_id.clone());

    Ok(Json(TicketEnvelope { ticket }))
}

// ============================================================================
// 路由 8B：POST /api/v1/tickets/{id}/model（中途切换模型与推理档位）
// ============================================================================

async fn switch_ticket_model(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(req): Json<SwitchModelHttpRequest>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let profile_id = ModelProfileId::new(&req.model_profile_id)
        .map_err(|err| ApiError::bad_request(format!("无效 model_profile_id：{err}")))?;

    let ticket = state
        .engine
        .switch_model(&ticket_id, profile_id, req.reasoning_effort)
        .await
        .map_err(ApiError::from_engine)?;

    state
        .worker
        .notify_ticket_changed(&ticket.ticket_id, Some(ticket.revision));
    if ticket.status == TicketStatus::Running {
        state.worker.wake_ticket(ticket.ticket_id.clone());
    }

    Ok(Json(TicketEnvelope { ticket }))
}

// ============================================================================
// 路由 8C：POST /api/v1/tickets/{id}/top-up（显式授权单轮预算续杯）
// ============================================================================

async fn top_up_ticket(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let ticket = state
        .engine
        .approve_round_top_up(&ticket_id)
        .await
        .map_err(ApiError::from_engine)?;

    state
        .worker
        .notify_ticket_changed(&ticket.ticket_id, Some(ticket.revision));
    if ticket.status == TicketStatus::Running {
        state.worker.wake_ticket(ticket.ticket_id.clone());
    }

    Ok(Json(TicketEnvelope { ticket }))
}

// ============================================================================
// 路由 8D：POST /api/v1/tickets/{id}/context（确认项目背景归属，防越权注入）
// ============================================================================

async fn confirm_ticket_context(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(req): Json<ConfirmContextHttpRequest>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let existing = state
        .store
        .load_ticket(&ticket_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or_else(|| ApiError::not_found(format!("未找到工单：{ticket_id}")))?;
    if existing.status.is_closed() {
        return Err(ApiError::conflict("已结案工单不可确认背景归属"));
    }

    if req.selected_context_sources.is_empty() {
        return Err(ApiError::bad_request(
            "selected_context_sources 不能为空，至少须指定一个已启用项目背景",
        ));
    }
    let validated_ids = state
        .contexts
        .validate_selected_projects(&req.selected_context_sources)
        .map_err(ApiError::bad_request)?;

    let (candidate_mode, candidates) = load_candidate_mode_state(&state.store, &ticket_id).await?;
    if candidate_mode {
        for id in &validated_ids {
            if !candidates.contains(id) {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "context_selection_forbidden",
                    format!("候选识别模式下不允许越权选择未在候选清单中声明的背景来源：{id}"),
                ));
            }
        }
    }

    // project_rules 传空，由核心引擎统一按已选项目背景合并策略规则，避免重复合并。
    let ticket = state
        .engine
        .confirm_context_selection(&ticket_id, validated_ids, Vec::new())
        .await
        .map_err(ApiError::from_engine)?;

    state
        .worker
        .notify_ticket_changed(&ticket.ticket_id, Some(ticket.revision));
    if ticket.status == TicketStatus::Running {
        state.worker.wake_ticket(ticket.ticket_id.clone());
    }

    Ok(Json(TicketEnvelope { ticket }))
}

async fn load_candidate_mode_state(
    store: &Arc<dyn TicketStore>,
    ticket_id: &TicketId,
) -> Result<(bool, Vec<ContextSourceId>), ApiError> {
    let mut candidate_mode = false;
    let mut candidates: Vec<ContextSourceId> = Vec::new();
    let mut cursor: Option<EventSeq> = None;

    loop {
        let batch = store
            .list_events(ticket_id, cursor, SSE_BATCH_SIZE)
            .await
            .map_err(ApiError::from_store)?;
        let batch_len = batch.len();
        for ev in batch {
            cursor = Some(ev.seq);
            match ev.event_type.as_str() {
                "ticket_created" => {
                    candidate_mode = ev
                        .payload
                        .get("candidate_identification_mode")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    candidates = ev
                        .payload
                        .get("candidate_context_sources")
                        .and_then(|v| {
                            serde_json::from_value::<Vec<ContextSourceId>>(v.clone()).ok()
                        })
                        .unwrap_or_default();
                }
                "context_selection_confirmed" => {
                    candidate_mode = false;
                }
                _ => {}
            }
        }
        if batch_len < SSE_BATCH_SIZE {
            break;
        }
    }

    Ok((candidate_mode, candidates))
}

// ============================================================================
// 路由 9：POST /api/v1/tickets/{id}/emergency-stop
// ============================================================================

async fn emergency_stop_ticket(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    body: Option<Json<EmergencyStopHttpRequest>>,
) -> Result<Json<EmergencyStopHttpResponse>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let reason = body
        .and_then(|Json(req)| req.reason)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "operator_emergency_stop".to_owned());

    let outcome = state
        .worker
        .emergency_stop(&ticket_id, reason)
        .await
        .map_err(ApiError::from_engine)?;

    Ok(Json(EmergencyStopHttpResponse {
        ticket: outcome.ticket,
        stop_confirmation: outcome.stop_confirmation,
        release_confirmation: outcome.release_confirmation,
    }))
}

// ============================================================================
// 路由 10：POST /api/v1/tickets/{id}/confirm
// ============================================================================

async fn confirm_ticket(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(req): Json<HumanConfirmHttpRequest>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let ticket = state
        .engine
        .record_human_confirmation(&ticket_id, req.confirmation, req.note)
        .await
        .map_err(ApiError::from_engine)?;

    state
        .worker
        .notify_ticket_changed(&ticket.ticket_id, Some(ticket.revision));
    if ticket.status == TicketStatus::Running {
        state.worker.wake_ticket(ticket.ticket_id.clone());
    }

    Ok(Json(TicketEnvelope { ticket }))
}

fn parse_ticket_id(raw: &str) -> Result<TicketId, ApiError> {
    TicketId::new(raw).map_err(|err| ApiError::bad_request(format!("无效工单 ID：{err}")))
}
