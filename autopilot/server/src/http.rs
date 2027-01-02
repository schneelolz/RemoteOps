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
use remoteops_ai::{AiProtocol, MAX_IMAGE_BYTES, MAX_IMAGES_PER_REQUEST};
use remoteops_autopilot_core::{
    ActionFingerprint, ActionId, ActionKind, ActionRecord, ActionStatus, ApprovalId,
    ApprovalRecord, ApprovalSource, ApprovalValidationError, AutopilotEngine, BudgetSpent,
    Checkpoint, CircuitBreakerLimits, Clock, ContextRef, ContextSourceId, ControlConfirmation,
    CreateTicketRequest, DEFAULT_TICKET_LIST_LIMIT, DeviceId, EngineError, EphemeralAccessCode,
    EventSeq, ExecutionGrantBasis, HumanResolutionConfirmation, IdempotencyKey, ModelCapabilities,
    ModelDataScope, ModelError, ModelProfileId, NotificationSeverity, PendingActionSnapshot,
    PermissionLevel, PolicyRuleSet, ReasoningEffort, RemoteAccessCode, RemoteSessionRecord,
    RemoteSessionStatus, Revision, SessionGeneration, SessionId, StoreError, TicketCatalog,
    TicketId, TicketListQuery, TicketRecord, TicketStateGroup, TicketStatus, TicketStatusFilter,
    TicketStore, VerifiedFact,
};
use remoteops_autopilot_notify::{NotificationChannelSummary, NotificationRegistry};
use remoteops_autopilot_remoteops::ModelPricing;
use remoteops_autopilot_sqlite::{
    NotificationOutboxEntry, OutboxStatus, SqliteTicketStore, TicketNotificationPolicy,
};
use remoteops_autopilot_worker::WorkerHandle;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;
use uuid::Uuid;
use zeroize::Zeroize as _;

use crate::{
    attachments::{AttachmentError, DiskAttachmentStore},
    auth::{BearerTokenAuth, require_bearer_auth},
    context::{ContextCatalogEntry, ContextRegistry, MAX_CANDIDATE_CONTEXT_SOURCES},
    web::WebAssets,
};

const ATTACHMENT_BODY_LIMIT_BYTES: usize = MAX_IMAGE_BYTES + 1024;
const DEFAULT_ACCESS_CODE_TTL_MINS: i64 = 10;
const DEFAULT_ACCESS_CODE_MAX_ATTEMPTS: u32 = 3;
const DEFAULT_APPROVAL_TTL_SECS: u64 = 300;
const MIN_APPROVAL_TTL_SECS: u64 = 1;
const MAX_APPROVAL_TTL_SECS: u64 = 900;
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
    /// 当前服务端是否显式开启受控审批写能力（默认 `false`，fail-closed）。
    pub allow_controlled_writes: bool,
    /// 可选 `SQLite` 存储句柄（用于读写 `ticket_notification_policies` 与 `notification_outbox`）。
    pub notification_store: Option<Arc<SqliteTicketStore>>,
    /// 外部通知通道脱敏注册表（默认空且静默）。
    pub notification_registry: Arc<NotificationRegistry>,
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

/// 组装核心无头 HTTP + SSE 与默认单二进制内嵌静态前端路由。
pub fn build_router(state: AppState) -> Router {
    build_router_with_web_assets(state, WebAssets::embedded())
}

/// 组装核心无头 HTTP + SSE 与指定静态前端资源（内嵌或 `--web-dir` 覆盖）的完整路由。
pub fn build_router_with_web_assets(state: AppState, web_assets: WebAssets) -> Router {
    let attachment_upload_route = Router::new()
        .route("/attachments", post(upload_attachment))
        .layer(DefaultBodyLimit::max(ATTACHMENT_BODY_LIMIT_BYTES));

    let api_v1 = Router::new()
        .merge(attachment_upload_route)
        .route("/capabilities", get(get_capabilities))
        .route("/models", get(list_models))
        .route("/contexts", get(list_contexts))
        .route("/notification-channels", get(list_notification_channels))
        .route("/tickets", post(create_ticket).get(list_tickets))
        .route("/tickets/{id}", get(get_ticket_detail))
        .route(
            "/tickets/{id}/notifications",
            get(get_ticket_notifications).patch(update_ticket_notifications),
        )
        .route("/tickets/{id}/events", get(stream_ticket_events))
        .route("/tickets/{id}/reply", post(submit_reply))
        .route("/tickets/{id}/access-code", post(submit_access_code))
        .route("/tickets/{id}/model", post(switch_ticket_model))
        .route("/tickets/{id}/top-up", post(top_up_ticket))
        .route("/tickets/{id}/context", post(confirm_ticket_context))
        .route(
            "/tickets/{id}/approvals/{action_id}/approve",
            post(approve_ticket_action),
        )
        .route(
            "/tickets/{id}/approvals/{action_id}/reject",
            post(reject_ticket_action),
        )
        .route(
            "/tickets/{id}/actions/{action_id}/reconcile",
            post(reconcile_ticket_action),
        )
        .route("/tickets/{id}/takeover", post(takeover_ticket))
        .route("/tickets/{id}/resume", post(resume_ticket))
        .route("/tickets/{id}/emergency-stop", post(emergency_stop_ticket))
        .route("/tickets/{id}/confirm", post(confirm_ticket))
        .layer(middleware::from_fn_with_state(
            state.auth.clone(),
            require_bearer_auth,
        ));

    let web_routes = Router::new()
        .route("/", get(crate::web::serve_index))
        .route("/index.html", get(crate::web::serve_index))
        .route("/assets/{file}", get(crate::web::serve_asset))
        .with_state(web_assets);

    Router::new()
        .route("/healthz", get(healthz))
        .nest("/api/v1", api_v1)
        .with_state(state)
        .merge(web_routes)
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
    /// 可选工单级通知订阅通道 ID 列表（传入空数组 `[]` 表示该工单显式静音并落盘）。
    #[serde(default)]
    pub notify_channels: Option<Vec<String>>,
    /// 可选工单级显式静音标记（`true` 表示持久化为静音，重启后仍保持静音）。
    #[serde(default)]
    pub notify_muted: Option<bool>,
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
            .field("notify_channels", &self.notify_channels)
            .field("notify_muted", &self.notify_muted)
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

/// `GET /api/v1/capabilities` 脱敏能力摘要响应（绝不含任何 Relay 地址、密钥、数据库路径或通知凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitiesResponse {
    /// 当前是否已配置并连接 `RemoteOps` Relay。
    pub relay_configured: bool,
    /// 当前服务端是否显式开启受控审批写能力。
    pub allow_controlled_writes: bool,
    /// 当前允许建单请求的权限档位列表（绝不出现 `full_access`）。
    pub allowed_permission_levels: Vec<PermissionLevel>,
    /// 当前是否存在至少 1 个已启用的外部通知通道。
    pub notifications_configured: bool,
    /// 单条消息允许附带的图片附件数量上限。
    pub max_attachments: usize,
    /// 单张图片附件允许的最大字节数上限。
    pub max_attachment_bytes: usize,
    /// 多背景候选识别模式允许传入的候选来源数量上限。
    pub max_candidate_context_sources: usize,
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

/// `GET /api/v1/notification-channels` 响应体（严禁包含 `url`、`signing_secret`、`bot_token` 或 `chat_id`）。
#[derive(Debug, Serialize, Deserialize)]
pub struct NotificationChannelsCatalogResponse {
    /// 脱敏外部通知通道目录。
    pub channels: Vec<NotificationChannelSummary>,
}

/// 工单当前生效的通知订阅策略脱敏视图。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketNotificationPolicyView {
    /// 是否静音。
    pub muted: bool,
    /// 当前生效的订阅通道 ID 列表。
    pub channels: Vec<String>,
    /// 持久化策略最近更新时间（若为继承服务端默认通道而尚未显式落盘，则为 `None`）。
    pub updated_at: Option<DateTime<Utc>>,
}

/// 单条 `notification_outbox` 脱敏投递摘要（绝不含任何通道凭据、URL 或 Token）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxDeliverySummary {
    /// `SQLite` 发件箱记录 ID。
    pub outbox_id: i64,
    /// 跨重试稳定的投递幂等 ID。
    pub delivery_id: String,
    /// 目标通道 ID。
    pub channel: String,
    /// 通知严重级别。
    pub severity: NotificationSeverity,
    /// 当前投递状态。
    pub status: OutboxStatus,
    /// 已尝试投递次数。
    pub attempt_count: u32,
    /// 下次允许重试时间。
    pub next_attempt_at: DateTime<Utc>,
    /// 脱敏后的最近一次错误信息。
    pub last_error: Option<String>,
    /// 创建时间。
    pub created_at: DateTime<Utc>,
    /// 最近更新时间。
    pub updated_at: DateTime<Utc>,
}

impl From<NotificationOutboxEntry> for OutboxDeliverySummary {
    fn from(entry: NotificationOutboxEntry) -> Self {
        Self {
            outbox_id: entry.outbox_id,
            delivery_id: entry.delivery_id,
            channel: entry.channel,
            severity: entry.severity,
            status: entry.status,
            attempt_count: entry.attempt_count,
            next_attempt_at: entry.next_attempt_at,
            last_error: entry.last_error,
            created_at: entry.created_at,
            updated_at: entry.updated_at,
        }
    }
}

/// `GET /api/v1/tickets/{id}/notifications` 响应体。
#[derive(Debug, Serialize, Deserialize)]
pub struct TicketNotificationsResponse {
    /// 目标工单 ID。
    pub ticket_id: TicketId,
    /// 当前生效的工单通知策略。
    pub policy: TicketNotificationPolicyView,
    /// 最近脱敏通知投递摘要列表（按 `outbox_id DESC` 排列）。
    pub deliveries: Vec<OutboxDeliverySummary>,
}

/// `PATCH /api/v1/tickets/{id}/notifications` 请求体。
#[derive(Debug, Default, Deserialize)]
pub struct UpdateTicketNotificationsHttpRequest {
    /// 可选修改静音开关。
    #[serde(default)]
    pub muted: Option<bool>,
    /// 可选修改订阅通道 ID 列表（须全部已配置且已启用；空数组 `[]` 表示静音）。
    #[serde(default)]
    pub channels: Option<Vec<String>>,
}

/// `PATCH /api/v1/tickets/{id}/notifications` 响应体。
#[derive(Debug, Serialize, Deserialize)]
pub struct TicketNotificationPolicyResponse {
    /// 目标工单 ID。
    pub ticket_id: TicketId,
    /// 更新并落盘后的工单通知策略。
    pub policy: TicketNotificationPolicyView,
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

/// `POST /api/v1/tickets/{id}/approvals/{action_id}/approve` 请求体。
///
/// 手写 `Drop` 执行 `zeroize()` 清理 `relay_approval_id`，并手写脱敏 `Debug` 隐藏该字段。
#[derive(Deserialize)]
pub struct ApproveActionHttpRequest {
    /// 执行授权依据（`single_approval` | `external_approval`，必填，绝不混用语义）。
    pub basis: ExecutionGrantBasis,
    /// 可选审批操作人标识（缺省 `"autopilot_api_operator"`）。
    #[serde(default)]
    pub approver_id: Option<String>,
    /// 外部独立人工通道审批 UUID（`single_approval` 严禁传值；`external_approval` 必填且须为合法 UUID）。
    #[serde(default)]
    pub relay_approval_id: Option<String>,
    /// 可选期望动作参数指纹（传入时若与目标动作不一致则返回 `409 Conflict` 防 TOCTOU 误批）。
    #[serde(default)]
    pub expected_fingerprint: Option<String>,
    /// 可选期望活跃远端会话 ID（传入时若与工单当前活跃会话不一致则返回 `409 Conflict`）。
    #[serde(default)]
    pub expected_session_id: Option<String>,
    /// 可选期望活跃远端会话代际号（传入时若与工单当前活跃会话代际不一致则返回 `409 Conflict`）。
    #[serde(default)]
    pub expected_session_generation: Option<u64>,
    /// 可选审批有效期秒数（默认 `300`，钳制在 `1..=900`）。
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
}

impl Drop for ApproveActionHttpRequest {
    fn drop(&mut self) {
        if let Some(raw_ref) = self.relay_approval_id.as_mut() {
            raw_ref.zeroize();
        }
    }
}

impl std::fmt::Debug for ApproveActionHttpRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_ref = self.relay_approval_id.as_ref().map(|_| "[REDACTED]");
        f.debug_struct("ApproveActionHttpRequest")
            .field("basis", &self.basis)
            .field("approver_id", &self.approver_id)
            .field("relay_approval_id", &redacted_ref)
            .field("expected_fingerprint", &self.expected_fingerprint)
            .field("expected_session_id", &self.expected_session_id)
            .field(
                "expected_session_generation",
                &self.expected_session_generation,
            )
            .field("ttl_seconds", &self.ttl_seconds)
            .finish()
    }
}

/// `POST /api/v1/tickets/{id}/approvals/{action_id}/reject` 可选请求体。
#[derive(Debug, Default, Deserialize)]
pub struct RejectActionHttpRequest {
    /// 拒绝原因说明（可选，缺省 `"operator_rejected"`）。
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /api/v1/tickets/{id}/actions/{action_id}/reconcile` 请求体。
#[derive(Debug, Deserialize)]
pub struct ReconcileActionHttpRequest {
    /// 完成只读核对且已成功的 `ReadOnly` 动作 ID。
    pub reconciled_by_action_id: String,
    /// 收敛后的终态（仅允许 `succeeded` | `failed` | `cancelled`）。
    pub final_status: ActionStatus,
    /// 核对结果摘要说明。
    pub summary: String,
}

/// `POST /api/v1/tickets/{id}/takeover` 可选请求体。
#[derive(Debug, Default, Deserialize)]
pub struct TakeoverHttpRequest {
    /// 人工接管原因说明（可选，缺省 `"operator_human_takeover"`）。
    #[serde(default)]
    pub reason: Option<String>,
}

/// `POST /api/v1/tickets/{id}/resume` 可选请求体。
#[derive(Debug, Default, Deserialize)]
pub struct ResumeTakeoverHttpRequest {
    /// 人工接管期间的操作摘要（可选，供模型重新核对现场）。
    #[serde(default)]
    pub summary: Option<String>,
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

/// `GET /api/v1/tickets/{id}` 中的脱敏动作摘要（绝不泄露 `external_ref`、控制码或命令敏感原文）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionSummary {
    /// 动作唯一标识。
    pub action_id: ActionId,
    /// 动作执行幂等键。
    pub idempotency_key: IdempotencyKey,
    /// 动作参数指纹（供审批前核对，防 TOCTOU 篡改）。
    pub action_fingerprint: ActionFingerprint,
    /// 关联的一次性审批 ID（如有；绝不含外部审批引用 `external_ref`）。
    pub approval_id: Option<ApprovalId>,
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
            idempotency_key: action.idempotency_key,
            action_fingerprint: action.fingerprint,
            approval_id: action.approval_id,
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
            EngineError::ActionNotFound(id) => Self::new(
                StatusCode::NOT_FOUND,
                "action_not_found",
                format!("未找到目标动作：{id}"),
            ),
            EngineError::InvalidApproval(err) => match err {
                ApprovalValidationError::InvalidExternalRef { .. } => Self::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_approval",
                    err.to_string(),
                ),
                other => Self::new(StatusCode::CONFLICT, "invalid_approval", other.to_string()),
            },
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
        "controlled_writes_enabled": state.allow_controlled_writes,
    }))
}

// ============================================================================
// 路由 1A：GET /api/v1/capabilities（脱敏能力摘要，严禁泄露任何内部地址或凭据）
// ============================================================================

async fn get_capabilities(State(state): State<AppState>) -> Json<CapabilitiesResponse> {
    let allowed_permission_levels = if state.allow_controlled_writes {
        vec![PermissionLevel::ReadOnly, PermissionLevel::ExternalApproval]
    } else {
        vec![PermissionLevel::ReadOnly]
    };
    let notifications_configured = state
        .notification_registry
        .catalog()
        .iter()
        .any(|channel| channel.enabled);

    Json(CapabilitiesResponse {
        relay_configured: state.relay_configured,
        allow_controlled_writes: state.allow_controlled_writes,
        allowed_permission_levels,
        notifications_configured,
        max_attachments: MAX_IMAGES_PER_REQUEST,
        max_attachment_bytes: MAX_IMAGE_BYTES,
        max_candidate_context_sources: MAX_CANDIDATE_CONTEXT_SOURCES,
    })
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
// 路由 1D：GET /api/v1/notification-channels（脱敏通知通道目录，绝不含 URL/密钥/Token）
// ============================================================================

async fn list_notification_channels(
    State(state): State<AppState>,
) -> Json<NotificationChannelsCatalogResponse> {
    Json(NotificationChannelsCatalogResponse {
        channels: state.notification_registry.catalog(),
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

    let (requested_permission, global_rules) =
        resolve_ticket_permission_and_global_rules(&state, req.requested_permission)?;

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

    precheck_model_for_create_ticket(
        &state,
        &model_profile_id,
        reasoning_effort,
        !req.attachment_ids.is_empty(),
        &global_rules,
        &selected_context_sources,
    )?;

    let now = state.clock.now();
    let explicit_notification_policy = resolve_create_ticket_notification_policy(
        &state,
        req.notify_channels.take(),
        req.notify_muted,
    )?;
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

    if let Some((muted, channels)) = explicit_notification_policy {
        persist_ticket_notification_policy(&state, &ticket.ticket_id, muted, channels, now).await?;
    }

    state
        .worker
        .notify_ticket_changed(&ticket.ticket_id, Some(ticket.revision));
    state.worker.wake_ticket(ticket.ticket_id.clone());

    Ok((StatusCode::CREATED, Json(TicketEnvelope { ticket })))
}

async fn persist_ticket_notification_policy(
    state: &AppState,
    ticket_id: &TicketId,
    muted: bool,
    channels: Vec<String>,
    now: DateTime<Utc>,
) -> Result<(), ApiError> {
    let Some(sqlite) = state.notification_store.clone() else {
        return Ok(());
    };
    let policy = TicketNotificationPolicy {
        ticket_id: ticket_id.clone(),
        muted,
        channels,
        updated_at: now,
    };
    tokio::task::spawn_blocking(move || sqlite.set_ticket_notification_policy(&policy))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "持久化通知策略任务异常终止",
            )
        })?
        .map_err(ApiError::from_store)
}

fn resolve_create_ticket_notification_policy(
    state: &AppState,
    notify_channels: Option<Vec<String>>,
    notify_muted: Option<bool>,
) -> Result<Option<(bool, Vec<String>)>, ApiError> {
    let validated_channels = match notify_channels {
        Some(raw) => Some(
            state
                .notification_registry
                .validate_enabled_channels(&raw)
                .map_err(|msg| {
                    ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid_notification_channel",
                        msg,
                    )
                })?,
        ),
        None => None,
    };

    match (notify_muted, validated_channels) {
        (Some(true), maybe_channels) => Ok(Some((true, maybe_channels.unwrap_or_default()))),
        (Some(false) | None, Some(channels)) => Ok(Some((channels.is_empty(), channels))),
        (Some(false), None) => {
            let defaults = state.notification_registry.default_enabled_channel_ids();
            Ok(Some((defaults.is_empty(), defaults)))
        }
        (None, None) => Ok(None),
    }
}

fn resolve_ticket_permission_and_global_rules(
    state: &AppState,
    raw_permission: Option<PermissionLevel>,
) -> Result<(PermissionLevel, PolicyRuleSet), ApiError> {
    let requested_permission = match raw_permission {
        None | Some(PermissionLevel::ReadOnly) => PermissionLevel::ReadOnly,
        Some(PermissionLevel::ExternalApproval) => {
            if !state.allow_controlled_writes {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "permission_not_allowed",
                    "当前服务端未开启受控写能力（allow_controlled_writes = false），仅允许 read_only 权限",
                ));
            }
            PermissionLevel::ExternalApproval
        }
        Some(PermissionLevel::FullAccess) => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "permission_not_allowed",
                "M3-B2 阶段严禁 full_access 权限，已硬拒绝",
            ));
        }
    };

    // 按服务端受控写开关与本次建单权限收紧全局规则底线；无论何种配置，M3-B2 始终硬禁止 GUI 键鼠输入。
    let mut global_rules = state.server_global_rules.clone();
    if requested_permission == PermissionLevel::ExternalApproval && state.allow_controlled_writes {
        global_rules.max_permission = PermissionLevel::ExternalApproval;
        global_rules.forbid_write_actions = false;
    } else {
        global_rules.max_permission = PermissionLevel::ReadOnly;
        global_rules.forbid_write_actions = true;
    }
    global_rules.forbid_gui_input = true;

    Ok((requested_permission, global_rules))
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
        for mut ev in batch {
            sanitize_sse_event_payload(&mut ev.payload);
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

fn sanitize_sse_event_payload(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Array(items) => {
            for item in items {
                sanitize_sse_event_payload(item);
            }
        }
        serde_json::Value::Object(map) => {
            for (key, val) in map.iter_mut() {
                if is_sensitive_sse_key(key) && !val.is_null() {
                    *val = serde_json::Value::String("[REDACTED]".to_owned());
                } else {
                    sanitize_sse_event_payload(val);
                }
            }
        }
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Number(_)
        | serde_json::Value::String(_) => {}
    }
}

fn is_sensitive_sse_key(key: &str) -> bool {
    matches!(
        key,
        "command"
            | "password"
            | "token"
            | "secret"
            | "access_code"
            | "relay_approval_id"
            | "external_ref"
            | "api_key"
            | "authentication_token"
    )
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

// ============================================================================
// 路由 11：POST /api/v1/tickets/{id}/approvals/{action_id}/approve
// ============================================================================

async fn approve_ticket_action(
    State(state): State<AppState>,
    Path((raw_id, raw_action_id)): Path<(String, String)>,
    Json(mut req): Json<ApproveActionHttpRequest>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let action_id = parse_action_id(&raw_action_id)?;

    let (source, external_ref) =
        validate_approval_basis_and_ref(req.basis, req.relay_approval_id.take())?;

    let ticket = state
        .store
        .load_ticket(&ticket_id)
        .await
        .map_err(ApiError::from_store)?
        .ok_or_else(|| ApiError::not_found(format!("未找到工单：{ticket_id}")))?;
    if ticket.status.is_closed() {
        return Err(ApiError::conflict("已结案工单不可提交审批"));
    }

    let action = state
        .store
        .list_actions(&ticket_id)
        .await
        .map_err(ApiError::from_store)?
        .into_iter()
        .find(|item| item.action_id == action_id)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "action_not_found",
                format!("未找到目标动作：{action_id}"),
            )
        })?;
    if action.status != ActionStatus::PendingApproval {
        return Err(ApiError::conflict(format!(
            "动作 {} 当前状态为 {:?}，不接受审批",
            action.action_id, action.status
        )));
    }

    if ticket.remote_session.status != RemoteSessionStatus::Active {
        return Err(ApiError::conflict("当前无活跃远端会话，无法绑定审批"));
    }
    let session_id = ticket
        .remote_session
        .session_id
        .clone()
        .ok_or_else(|| ApiError::conflict("活跃远端会话缺少 session_id"))?;
    let session_generation = ticket.remote_session.generation;
    validate_approval_toctou_guards(&req, &action.fingerprint, &session_id, session_generation)?;

    let now = state.clock.now();
    let ttl_secs = req
        .ttl_seconds
        .unwrap_or(DEFAULT_APPROVAL_TTL_SECS)
        .clamp(MIN_APPROVAL_TTL_SECS, MAX_APPROVAL_TTL_SECS);
    let ttl_i64 = i64::try_from(ttl_secs).unwrap_or(300);
    let approver_id = req
        .approver_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| Some("autopilot_api_operator".to_owned()));

    let approval = ApprovalRecord {
        approval_id: ApprovalId::generate(),
        action_id: action.action_id,
        idempotency_key: action.idempotency_key,
        session_id,
        session_generation,
        action_fingerprint: action.fingerprint,
        source,
        approver_id,
        external_ref,
        issued_at: now,
        expires_at: now + ChronoDuration::seconds(ttl_i64),
        consumed_at: None,
    };

    let updated = state
        .engine
        .submit_approval(&ticket_id, approval)
        .await
        .map_err(ApiError::from_engine)?;

    state
        .worker
        .notify_ticket_changed(&updated.ticket_id, Some(updated.revision));
    if updated.status == TicketStatus::Running {
        state.worker.wake_ticket(updated.ticket_id.clone());
    }

    Ok(Json(TicketEnvelope { ticket: updated }))
}

fn validate_approval_toctou_guards(
    req: &ApproveActionHttpRequest,
    actual_fingerprint: &ActionFingerprint,
    session_id: &SessionId,
    session_generation: SessionGeneration,
) -> Result<(), ApiError> {
    if let Some(expected_fp) = req.expected_fingerprint.as_deref()
        && expected_fp.trim() != actual_fingerprint.as_str()
    {
        return Err(ApiError::conflict(
            "expected_fingerprint 与当前待审批动作参数指纹不一致，已拒绝审批",
        ));
    }
    if let Some(expected_sid) = req.expected_session_id.as_deref()
        && expected_sid.trim() != session_id.as_str()
    {
        return Err(ApiError::conflict(
            "expected_session_id 与当前活跃远端会话 ID 不一致，已拒绝审批",
        ));
    }
    if let Some(expected_gen) = req.expected_session_generation
        && expected_gen != session_generation.value()
    {
        return Err(ApiError::conflict(
            "expected_session_generation 与当前活跃远端会话代际号不一致，已拒绝审批",
        ));
    }
    Ok(())
}

fn validate_approval_basis_and_ref(
    basis: ExecutionGrantBasis,
    mut relay_approval_id: Option<String>,
) -> Result<(ApprovalSource, Option<String>), ApiError> {
    match basis {
        ExecutionGrantBasis::SingleApproval => {
            if let Some(mut raw) = relay_approval_id.take() {
                raw.zeroize();
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_approval_request",
                    "single_approval 模式不允许携带 relay_approval_id",
                ));
            }
            Ok((
                ApprovalSource::AuthenticatedHumanChannel {
                    channel_id: "autopilot_http_api".to_owned(),
                },
                None,
            ))
        }
        ExecutionGrantBasis::ExternalApproval => {
            let Some(mut raw) = relay_approval_id.take() else {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_approval_request",
                    "external_approval 模式必须提供合法 UUID 格式的 relay_approval_id",
                ));
            };
            let parsed = {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Uuid::parse_str(trimmed).ok().map(|u| u.to_string())
                }
            };
            raw.zeroize();
            let Some(normalized) = parsed else {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "invalid_approval_request",
                    "external_approval 的 relay_approval_id 必须为合法 UUID",
                ));
            };
            Ok((ApprovalSource::DesktopHuman, Some(normalized)))
        }
    }
}

// ============================================================================
// 路由 12：POST /api/v1/tickets/{id}/approvals/{action_id}/reject
// ============================================================================

async fn reject_ticket_action(
    State(state): State<AppState>,
    Path((raw_id, raw_action_id)): Path<(String, String)>,
    body: Option<Json<RejectActionHttpRequest>>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let action_id = parse_action_id(&raw_action_id)?;
    let reason = body
        .and_then(|Json(req)| req.reason)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "operator_rejected".to_owned());

    let ticket = state
        .engine
        .reject_approval(&ticket_id, &action_id, reason)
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
// 路由 13：POST /api/v1/tickets/{id}/actions/{action_id}/reconcile
// ============================================================================

async fn reconcile_ticket_action(
    State(state): State<AppState>,
    Path((raw_id, raw_action_id)): Path<(String, String)>,
    Json(req): Json<ReconcileActionHttpRequest>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let action_id = parse_action_id(&raw_action_id)?;
    let verifier_id = parse_action_id(&req.reconciled_by_action_id)?;

    if !matches!(
        req.final_status,
        ActionStatus::Succeeded | ActionStatus::Failed | ActionStatus::Cancelled
    ) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_reconcile_status",
            "final_status 仅允许 succeeded、failed 或 cancelled",
        ));
    }
    let summary = req.summary.trim();
    if summary.is_empty() {
        return Err(ApiError::bad_request("核对摘要 summary 不能为空"));
    }

    let ticket = state
        .engine
        .reconcile_unknown_action(
            &ticket_id,
            &action_id,
            &verifier_id,
            req.final_status,
            summary,
        )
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
// 路由 14：POST /api/v1/tickets/{id}/takeover（独立抢占，不释放远端会话）
// ============================================================================

async fn takeover_ticket(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    body: Option<Json<TakeoverHttpRequest>>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let reason = body
        .and_then(|Json(req)| req.reason)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "operator_human_takeover".to_owned());

    let ticket = state
        .worker
        .takeover(&ticket_id, reason)
        .await
        .map_err(ApiError::from_engine)?;

    Ok(Json(TicketEnvelope { ticket }))
}

// ============================================================================
// 路由 15：POST /api/v1/tickets/{id}/resume（人工接管后恢复运行）
// ============================================================================

async fn resume_ticket(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    body: Option<Json<ResumeTakeoverHttpRequest>>,
) -> Result<Json<TicketEnvelope>, ApiError> {
    let ticket_id = parse_ticket_id(&raw_id)?;
    let summary = body
        .and_then(|Json(req)| req.summary)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let ticket = state
        .engine
        .resume_from_human_takeover(&ticket_id, summary)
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
// 路由 16：GET /api/v1/tickets/{id}/notifications（工单通知策略与脱敏 Outbox 历史）
// ============================================================================

async fn get_ticket_notifications(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> Result<Json<TicketNotificationsResponse>, ApiError> {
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

    let (persisted_policy, entries) = if let Some(sqlite) = state.notification_store.clone() {
        let tid = ticket_id.clone();
        tokio::task::spawn_blocking(move || {
            let policy = sqlite.get_ticket_notification_policy(&tid)?;
            let deliveries = sqlite.list_ticket_notifications(&tid, 50)?;
            Ok::<_, StoreError>((policy, deliveries))
        })
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "读取工单通知记录任务异常终止",
            )
        })?
        .map_err(ApiError::from_store)?
    } else {
        (None, Vec::new())
    };

    let policy = if let Some(p) = persisted_policy {
        TicketNotificationPolicyView {
            muted: p.muted,
            channels: p.channels,
            updated_at: Some(p.updated_at),
        }
    } else {
        let defaults = state.notification_registry.default_enabled_channel_ids();
        TicketNotificationPolicyView {
            muted: defaults.is_empty(),
            channels: defaults,
            updated_at: None,
        }
    };

    let deliveries = entries
        .into_iter()
        .map(OutboxDeliverySummary::from)
        .collect();

    Ok(Json(TicketNotificationsResponse {
        ticket_id,
        policy,
        deliveries,
    }))
}

// ============================================================================
// 路由 17：PATCH /api/v1/tickets/{id}/notifications（动态更新工单持久化通知策略）
// ============================================================================

async fn update_ticket_notifications(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(req): Json<UpdateTicketNotificationsHttpRequest>,
) -> Result<Json<TicketNotificationPolicyResponse>, ApiError> {
    if req.muted.is_none() && req.channels.is_none() {
        return Err(ApiError::bad_request(
            "更新通知策略至少需提供 muted 或 channels 字段之一",
        ));
    }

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

    let validated_channels = match req.channels.as_ref() {
        Some(raw) => Some(
            state
                .notification_registry
                .validate_enabled_channels(raw)
                .map_err(|msg| {
                    ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "invalid_notification_channel",
                        msg,
                    )
                })?,
        ),
        None => None,
    };

    let sqlite = state.notification_store.clone().ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "notification_store_unavailable",
            "当前服务实例未挂载通知策略存储",
        )
    })?;

    let default_channels = state.notification_registry.default_enabled_channel_ids();
    let now = state.clock.now();
    let tid = ticket_id.clone();

    let saved =
        tokio::task::spawn_blocking(move || -> Result<TicketNotificationPolicy, StoreError> {
            let existing = sqlite.get_ticket_notification_policy(&tid)?;
            let (prev_muted, prev_channels) = match existing {
                Some(p) => (p.muted, p.channels),
                None => (default_channels.is_empty(), default_channels),
            };
            let channels_provided = validated_channels.is_some();
            let channels = validated_channels.unwrap_or(prev_channels);
            let muted = req.muted.unwrap_or(if channels_provided {
                channels.is_empty()
            } else {
                prev_muted
            });

            let policy = TicketNotificationPolicy {
                ticket_id: tid,
                muted,
                channels,
                updated_at: now,
            };
            sqlite.set_ticket_notification_policy(&policy)?;
            Ok(policy)
        })
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "更新工单通知策略任务异常终止",
            )
        })?
        .map_err(ApiError::from_store)?;

    Ok(Json(TicketNotificationPolicyResponse {
        ticket_id,
        policy: TicketNotificationPolicyView {
            muted: saved.muted,
            channels: saved.channels,
            updated_at: Some(saved.updated_at),
        },
    }))
}

fn parse_ticket_id(raw: &str) -> Result<TicketId, ApiError> {
    TicketId::new(raw).map_err(|err| ApiError::bad_request(format!("无效工单 ID：{err}")))
}

fn parse_action_id(raw: &str) -> Result<ActionId, ApiError> {
    ActionId::new(raw).map_err(|err| ApiError::bad_request(format!("无效动作 ID：{err}")))
}
