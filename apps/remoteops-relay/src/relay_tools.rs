//! 工具库管理、目录同步、有界托管包传输、自动调用统计与问题反馈。
use std::collections::VecDeque;

use super::{
    AgentInstanceId, AgentRecord, Arc, BTreeMap, ControllerInstanceId, ControllerKind, Mutex,
    PortalStore, Relay, RelayState, RemoteOperation, RemoteRequest, RequestId, Sender, SessionId,
    StoreError, Uuid, WireMessage, anyhow, append_audit, bail, time,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use remoteops_tool_center::{
    ToolCatalog, ToolCenter, ToolCenterError, ToolCenterRequest, ToolCenterResponse,
    ToolFeedbackPage, ToolFeedbackQuery, ToolFeedbackReceipt, ToolFeedbackStatus,
    ToolFeedbackSubmission, ToolInvocationRecord, ToolOpKind, ToolOutcome, ToolStatsQuery,
    ToolTelemetryOverview, ToolTelemetryStore, parse_windows_build, sanitize_text,
    short_reporter_tag,
};
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tracing::warn;

const TELEMETRY_QUEUE_CAPACITY: usize = 1024;
const MAX_FEEDBACK_PAYLOAD_BYTES: usize = 8 * 1024;
const FEEDBACK_SHORT_WINDOW: std::time::Duration = std::time::Duration::from_mins(10);
const FEEDBACK_LONG_WINDOW: std::time::Duration = std::time::Duration::from_hours(1);
const MAX_FEEDBACK_PER_SHORT_WINDOW: usize = 10;
const MAX_FEEDBACK_PER_LONG_WINDOW: usize = 30;
const MAX_FEEDBACK_LIMIT_BUCKETS: usize = 2048;

pub(super) struct ToolTelemetryRuntime {
    store: ToolTelemetryStore,
    tx: tokio::sync::mpsc::Sender<ToolInvocationRecord>,
    feedback_limits: std::sync::Mutex<BTreeMap<String, VecDeque<std::time::Instant>>>,
    dropped: std::sync::atomic::AtomicU64,
}

impl ToolTelemetryRuntime {
    pub(super) fn open(root: &std::path::Path) -> Option<Self> {
        let store = match ToolTelemetryStore::open(root) {
            Ok(store) => store,
            Err(error) => {
                warn!(code = %error.code, "工具遥测数据库打开失败，已降级关闭统计与反馈");
                return None;
            }
        };
        let (tx, mut rx) =
            tokio::sync::mpsc::channel::<ToolInvocationRecord>(TELEMETRY_QUEUE_CAPACITY);
        let worker_store = store.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                while let Some(record) = rx.recv().await {
                    let store = worker_store.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(error) = store.record_invocation(record) {
                            warn!(code = %error.code, "写入工具调用统计失败，已跳过");
                        }
                    })
                    .await;
                }
            });
        }
        Some(Self {
            store,
            tx,
            feedback_limits: std::sync::Mutex::new(BTreeMap::new()),
            dropped: std::sync::atomic::AtomicU64::new(0),
        })
    }

    pub(super) fn enqueue(&self, record: ToolInvocationRecord) {
        if self.tx.try_send(record).is_err() {
            let count = self
                .dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            if count == 1 || count.is_multiple_of(100) {
                warn!(dropped = count, "工具遥测写入队列已满，已丢弃统计记录");
            }
        }
    }

    fn allow_feedback(&self, key: &str) -> bool {
        let now = std::time::Instant::now();
        let mut buckets = self
            .feedback_limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        buckets.retain(|_, entries| {
            while entries
                .front()
                .is_some_and(|at| now.saturating_duration_since(*at) >= FEEDBACK_LONG_WINDOW)
            {
                entries.pop_front();
            }
            !entries.is_empty()
        });
        if !buckets.contains_key(key) && buckets.len() >= MAX_FEEDBACK_LIMIT_BUCKETS {
            return false;
        }
        let entries = buckets.entry(key.to_owned()).or_default();
        let recent_short = entries
            .iter()
            .filter(|at| now.saturating_duration_since(**at) < FEEDBACK_SHORT_WINDOW)
            .count();
        if recent_short >= MAX_FEEDBACK_PER_SHORT_WINDOW
            || entries.len() >= MAX_FEEDBACK_PER_LONG_WINDOW
        {
            return false;
        }
        entries.push_back(now);
        true
    }
}

pub(super) struct InflightToolCall {
    session_id: SessionId,
    tool_id: String,
    version: String,
    tool_name: String,
    op_kind: ToolOpKind,
    started_at: std::time::Instant,
    os_family: String,
    arch: String,
    windows_build: Option<u32>,
    controller_kind: String,
}

pub(super) type ManagementLeases =
    Arc<std::sync::Mutex<BTreeMap<Uuid, Vec<std::sync::Weak<std::sync::RwLock<bool>>>>>>;
#[derive(Default)]
pub(super) struct ToolRelayState {
    applied: BTreeMap<AgentInstanceId, (u64, u64, Option<String>)>,
    starts: BTreeMap<RequestId, (SessionId, String, String, String)>,
    instances: BTreeMap<(SessionId, String), (String, String, String)>,
    inflight_telemetry: BTreeMap<RequestId, InflightToolCall>,
}
fn distribution_allowed(
    state: &RelayState,
    agent: &super::AgentRecord,
    portal: Option<&PortalStore>,
) -> bool {
    agent.ready
        && agent.hello.protocol_version >= 19
        && agent.lease.is_valid_at(chrono::Utc::now())
        && state
            .session_bindings
            .get(&agent.session_id)
            .is_some_and(|bindings| {
                bindings.all_with_slots().any(|(slot, binding)| {
                    super::active_controller(
                        state,
                        binding.controller_id,
                        binding.controller_generation,
                    )
                    .is_some_and(|controller| {
                        controller.sessions.contains(&agent.session_id)
                            && super::portal_access::portal_binding_allowed(
                                portal,
                                bindings.managed_connection_id,
                                agent,
                                binding.controller_id,
                                controller,
                                slot,
                            )
                    })
                })
            })
}

fn hosted_package_enabled(center: &ToolCenter, sha: &str) -> bool {
    let catalog = center.cached_catalog();
    catalog.enabled
        && catalog.tools.iter().any(|tool| {
            tool.package.sha256 == sha && tool.package.url.starts_with("relay://packages/")
        })
}
fn failure(request_id: String, code: &str, message: &str) -> ToolCenterResponse {
    ToolCenterResponse {
        request_id,
        revision: 0,
        error: Some(ToolCenterError {
            code: code.into(),
            message: message.into(),
        }),
        data: serde_json::Value::Null,
    }
}
fn send_response(sender: &Sender, response: ToolCenterResponse) {
    let request_id = response.request_id.clone();
    if let Ok(response) = serde_json::to_value(response) {
        let _ = sender.send(WireMessage::ToolCenterResponse {
            request_id,
            response,
        });
    }
}
fn send_feedback_response(sender: &Sender, request_id: String, receipt: ToolFeedbackReceipt) {
    if let Ok(response) = serde_json::to_value(receipt) {
        let _ = sender.send(WireMessage::ToolFeedbackResponse {
            request_id,
            response,
        });
    }
}

fn feedback_error(code: &str, message: &str) -> ToolFeedbackReceipt {
    ToolFeedbackReceipt {
        accepted: false,
        deduplicated: false,
        feedback_id: None,
        error_code: Some(code.to_owned()),
        message: message.to_owned(),
    }
}

fn env_tuple(agent: Option<&AgentRecord>) -> (String, String, Option<u32>) {
    let Some(agent) = agent else {
        return (String::new(), String::new(), None);
    };
    let os_family = agent.hello.environment.os_family.clone();
    let arch = agent.hello.environment.architecture.clone();
    let windows_build =
        parse_windows_build(&os_family, agent.hello.environment.os_version.as_deref());
    (os_family, arch, windows_build)
}

fn controller_kind_str(kind: ControllerKind) -> String {
    match kind {
        ControllerKind::Ai => "ai".to_owned(),
        ControllerKind::Human => "human".to_owned(),
    }
}

fn extract_safe_failure_summary(response: &remoteops_protocol::RemoteResponse) -> String {
    let mut parts = Vec::new();
    if let Some(diag) = response
        .details
        .as_ref()
        .and_then(|value| value.get("diagnostics"))
    {
        if let Some(stage) = diag.get("stage").and_then(serde_json::Value::as_str) {
            parts.push(format!("stage={stage}"));
        }
        if let Some(reason) = diag.get("reason").and_then(serde_json::Value::as_str) {
            parts.push(format!("reason={reason}"));
        }
        if let Some(exit_code) = diag.get("exit_code").and_then(serde_json::Value::as_i64) {
            parts.push(format!("exit_code={exit_code}"));
        }
    }
    if !response.summary.trim().is_empty() {
        parts.push(response.summary.trim().to_owned());
    }
    sanitize_text(
        &parts.join(" | "),
        remoteops_tool_center::MAX_AUTO_ERROR_SUMMARY_CHARS,
    )
}

impl Relay {
    pub(crate) fn tool_center(&self) -> anyhow::Result<&Arc<ToolCenter>> {
        self.tool_center
            .as_ref()
            .ok_or_else(|| anyhow!("tool_center_unavailable: 工具中心未配置"))
    }

    pub(super) fn tool_telemetry(&self) -> Option<&ToolTelemetryRuntime> {
        let center = self.tool_center.as_ref()?;
        self.tool_telemetry
            .get_or_init(|| ToolTelemetryRuntime::open(center.root()))
            .as_ref()
    }

    pub(crate) async fn admin_tool_stats(
        &self,
        query: ToolStatsQuery,
    ) -> anyhow::Result<ToolTelemetryOverview> {
        let store = self
            .tool_telemetry()
            .ok_or_else(|| anyhow!("tool_telemetry_unavailable: 工具统计服务未就绪"))?
            .store
            .clone();
        tokio::task::spawn_blocking(move || store.query_stats(&query))
            .await
            .map_err(|_| anyhow!("工具统计查询任务异常"))?
            .map_err(|e| anyhow!("{e}"))
    }

    pub(crate) async fn admin_tool_feedback(
        &self,
        query: ToolFeedbackQuery,
    ) -> anyhow::Result<ToolFeedbackPage> {
        let store = self
            .tool_telemetry()
            .ok_or_else(|| anyhow!("tool_telemetry_unavailable: 工具反馈存储未就绪"))?
            .store
            .clone();
        tokio::task::spawn_blocking(move || store.query_feedback(&query))
            .await
            .map_err(|_| anyhow!("工具反馈查询任务异常"))?
            .map_err(|e| anyhow!("{e}"))
    }

    pub(crate) async fn admin_update_tool_feedback_status(
        &self,
        actor: &str,
        id: i64,
        status: ToolFeedbackStatus,
    ) -> anyhow::Result<bool> {
        let store = self
            .tool_telemetry()
            .ok_or_else(|| anyhow!("tool_telemetry_unavailable: 工具反馈存储未就绪"))?
            .store
            .clone();
        let updated = tokio::task::spawn_blocking(move || store.update_feedback_status(id, status))
            .await
            .map_err(|_| anyhow!("工具反馈状态更新任务异常"))?
            .map_err(|e| anyhow!("{e}"))?;
        if updated {
            let mut state = self.state.lock().await;
            append_audit(
                &mut state,
                "tool_feedback_status",
                Some(id.to_string()),
                true,
                actor,
                &format!("更新工具反馈状态为 {}", status.as_str()),
            );
            let _ = self.persist_state_locked(&state);
        }
        Ok(updated)
    }

    pub(super) async fn dispatch_tool_feedback(
        &self,
        id: ControllerInstanceId,
        generation: u64,
        request_id: String,
        feedback: serde_json::Value,
        sender: Sender,
    ) {
        let identity = {
            let state = self.state.lock().await;
            state
                .controllers
                .get(&id)
                .filter(|c| c.connection_generation == generation && c.kind == ControllerKind::Ai)
                .map(|c| {
                    if let Some(install_id) = c.installation_id {
                        format!("install:{install_id}")
                    } else if let Some(ip) = c.peer_ip {
                        format!("legacy:{id}:{ip}")
                    } else {
                        format!("legacy:{id}")
                    }
                })
        };
        let Some(identity_key) = identity else {
            send_feedback_response(
                &sender,
                request_id,
                feedback_error("feedback_denied", "仅已认证的 AI 控制端可提交工具反馈"),
            );
            return;
        };
        if serde_json::to_vec(&feedback)
            .map_or(true, |bytes| bytes.len() > MAX_FEEDBACK_PAYLOAD_BYTES)
        {
            send_feedback_response(
                &sender,
                request_id,
                feedback_error("feedback_too_large", "反馈负载超过 8 KiB 上限"),
            );
            return;
        }
        let Ok(submission) = serde_json::from_value::<ToolFeedbackSubmission>(feedback) else {
            send_feedback_response(
                &sender,
                request_id,
                feedback_error("invalid_feedback", "反馈字段或问题类型无效"),
            );
            return;
        };
        let Some(center) = self.tool_center.clone() else {
            send_feedback_response(
                &sender,
                request_id,
                feedback_error("tool_center_unavailable", "中继工具中心未配置"),
            );
            return;
        };
        let Some(telemetry) = self.tool_telemetry() else {
            send_feedback_response(
                &sender,
                request_id,
                feedback_error("tool_telemetry_unavailable", "工具反馈存储暂不可用"),
            );
            return;
        };
        let tool_id_check = submission.tool_id.trim().to_owned();
        let known_tool = tokio::task::spawn_blocking(move || center.has_tool(&tool_id_check))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
        if !known_tool {
            send_feedback_response(
                &sender,
                request_id,
                feedback_error("unknown_tool", "仅允许对工具中心已登记的 tool_id 提交反馈"),
            );
            return;
        }
        if !telemetry.allow_feedback(&identity_key) {
            send_feedback_response(
                &sender,
                request_id,
                feedback_error("feedback_rate_limited", "问题反馈过于频繁，请稍后再试"),
            );
            return;
        }
        let reporter_tag = short_reporter_tag("mcp", &identity_key);
        let store = telemetry.store.clone();
        let receipt = match tokio::task::spawn_blocking(move || {
            store.submit_feedback(&submission, &reporter_tag)
        })
        .await
        {
            Ok(Ok(receipt)) => receipt,
            Ok(Err(error)) => feedback_error(&error.code, &error.message),
            Err(_) => feedback_error("tool_storage_unavailable", "问题反馈写入失败"),
        };
        send_feedback_response(&sender, request_id, receipt);
    }
    pub(crate) async fn set_mcp_tool_management(
        &self,
        id: Uuid,
        enabled: bool,
    ) -> Result<bool, StoreError> {
        let _gate = self.enrollment_gate.lock().await;
        if !enabled {
            self.cancel_tool_management(id).await;
        }
        let store = self
            .enrollment_store
            .clone()
            .ok_or(StoreError::NotConfigured)?;
        let changed = tokio::task::spawn_blocking(move || store.set_tool_management(id, enabled))
            .await
            .map_err(|_| StoreError::NotConfigured)??;
        append_audit(
            &mut *self.state.lock().await,
            "tool_management_permission",
            Some(id.to_string()),
            true,
            "admin",
            if enabled {
                "已授予工具管理权限"
            } else {
                "已撤销工具管理权限"
            },
        );
        Ok(changed)
    }
    pub(super) async fn cancel_tool_management(&self, id: Uuid) {
        let leases = self
            .tool_management_leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id)
            .unwrap_or_default();
        let _ = tokio::task::spawn_blocking(move || {
            for lease in leases.into_iter().filter_map(|lease| lease.upgrade()) {
                *lease
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
            }
        })
        .await;
    }
    pub(crate) async fn admin_tools_request(
        &self,
        actor: &str,
        request: ToolCenterRequest,
    ) -> ToolCenterResponse {
        let Ok(center) = self.tool_center() else {
            return failure(request.request_id, "unavailable", "工具中心未配置");
        };
        self.ensure_catalog_push();
        let mut response = center.execute(actor, request).await;
        if response.error.is_none() && response.data.get("tools").is_some() {
            let sync = self.tool_sync_status().await;
            response.data["nodes"] = sync["nodes"].clone();
        }
        response
    }
    fn ensure_catalog_push(&self) {
        let Some(center) = &self.tool_center else {
            return;
        };
        if self
            .tool_catalog_started
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let mut changes = center.subscribe();
        let state = self.state.clone();
        let portal = self.portal_store.clone();
        tokio::spawn(async move {
            loop {
                match changes.recv().await {
                    Ok(catalog) => broadcast_catalog(&state, portal.as_deref(), catalog).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // 丢失过渡开关时断开旧连接，强制停止实例后重新取得权威目录。
                        let state = state.lock().await;
                        for agent in state
                            .agents
                            .values()
                            .filter(|agent| distribution_allowed(&state, agent, portal.as_deref()))
                        {
                            if let Some(sender) = &agent.sender {
                                sender.slow_consumer.notify_one();
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }
    pub(super) fn send_tool_catalog(&self, state: &RelayState, id: AgentInstanceId) {
        if let Some(center) = &self.tool_center
            && let Some(agent) = state
                .agents
                .get(&id)
                .filter(|agent| distribution_allowed(state, agent, self.portal_store.as_deref()))
            && let Some(sender) = &agent.sender
        {
            self.ensure_catalog_push();
            let _ = sender.send(WireMessage::ToolCenterCapabilities { schema_version: 1 });
            if let Ok(catalog) = serde_json::to_value(center.cached_catalog()) {
                let _ = sender.send(WireMessage::ToolCatalog { catalog });
            }
        }
    }
    pub(super) async fn record_catalog_applied(
        &self,
        id: AgentInstanceId,
        generation: u64,
        revision: u64,
        error: Option<String>,
    ) {
        let mut state = self.state.lock().await;
        if state.agents.get(&id).is_some_and(|agent| {
            agent.connection_generation == generation
                && distribution_allowed(&state, agent, self.portal_store.as_deref())
        }) {
            // 不记录对端自由文本，避免把包地址或输出带入后台。
            state.tool_state.applied.insert(
                id,
                (
                    generation,
                    revision,
                    error.map(|_| "catalog_apply_failed".into()),
                ),
            );
        }
    }
    pub(crate) async fn tool_sync_status(&self) -> serde_json::Value {
        let state = self.state.lock().await;
        let revision = self
            .tool_center
            .as_ref()
            .map_or(0, |center| center.cached_catalog().revision);
        let nodes = state.agents.iter().map(|(id, agent)| {
            let applied = state.tool_state.applied.get(id).filter(|(generation, _, _)| *generation == agent.connection_generation);
            let supported = agent.hello.protocol_version >= 19;
            // 按本次连接的应用回执判断，修订号相等不能掩盖应用失败。
            let sync_status = if !supported {
                "upgrade_required"
            } else if !agent.ready {
                "offline"
            } else if !distribution_allowed(&state, agent, self.portal_store.as_deref()) {
                "unpaired"
            } else if applied.is_some_and(|(_, _, error)| error.is_some()) {
                "apply_failed"
            } else if applied.is_some_and(|(_, rev, _)| *rev == revision) {
                "synced"
            } else if applied.is_some() {
                "update_pending"
            } else {
                "pending"
            };
            serde_json::json!({"agent_instance_id":id,"hostname":agent.hello.hostname,"supported":supported,"online":agent.ready,"applied_revision":applied.map(|(_,rev,_)|rev),"synced":sync_status == "synced", "sync_status":sync_status})
        }).collect::<Vec<_>>();
        serde_json::json!({"revision":revision,"nodes":nodes})
    }
    pub(super) async fn dispatch_tool_management(
        &self,
        id: ControllerInstanceId,
        generation: u64,
        request_id: String,
        request: serde_json::Value,
        sender: Sender,
        busy: Arc<tokio::sync::Semaphore>,
    ) {
        let registration_gate = self.enrollment_gate.lock().await;
        let identity = {
            let state = self.state.lock().await;
            state
                .controllers
                .get(&id)
                .filter(|c| c.connection_generation == generation && c.protocol_version >= 19)
                .and_then(|c| c.installation_id)
        };
        let authorized = if let (Some(id), Some(store)) = (identity, self.enrollment_store.clone())
        {
            tokio::task::spawn_blocking(move || store.has_tool_management(id).unwrap_or(false))
                .await
                .unwrap_or(false)
        } else {
            false
        };
        let Some(installation) = identity.filter(|_| authorized) else {
            send_response(
                &sender,
                failure(
                    request_id,
                    "tool_management_denied",
                    "此安装客户端未获工具管理权限",
                ),
            );
            return;
        };
        let Ok(request) = serde_json::from_value::<ToolCenterRequest>(request) else {
            send_response(
                &sender,
                failure(request_id, "invalid_request", "工具管理请求字段无效"),
            );
            return;
        };
        if request.request_id != request_id {
            send_response(
                &sender,
                failure(request_id, "invalid_request", "请求标识不一致"),
            );
            return;
        }
        let Ok(permit) = busy.try_acquire_owned() else {
            send_response(
                &sender,
                failure(request_id, "management_busy", "请等待上一条管理操作确认"),
            );
            return;
        };
        let Some(center) = self.tool_center.clone() else {
            send_response(
                &sender,
                failure(request_id, "unavailable", "工具中心未配置"),
            );
            return;
        };
        let lease = Arc::new(std::sync::RwLock::new(true));
        {
            let mut leases = self
                .tool_management_leases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entries = leases.entry(installation).or_default();
            entries.retain(|entry| entry.strong_count() > 0);
            entries.push(Arc::downgrade(&lease));
        }
        drop(registration_gate);
        self.ensure_catalog_push();
        let state = self.state.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let actor = format!("mcp:{installation}");
            let execution = center.execute_authorized(&actor, request, lease.clone());
            tokio::pin!(execution);
            let mut monitor = time::interval(time::Duration::from_millis(100));
            let response = loop {
                tokio::select! {
                    biased;
                    _ = monitor.tick() => {
                        let connected = state.lock().await.controllers.get(&id).is_some_and(|c|c.connection_generation==generation);
                        if !connected || !*lease.read().unwrap_or_else(std::sync::PoisonError::into_inner) {
                            break failure(request_id.clone(), "tool_management_revoked", "工具管理权限或连接已撤销，请查询当前修订号核实结果");
                        }
                    }
                    response = &mut execution => break response,
                }
            };
            send_response(&sender, response);
        });
    }
    pub(super) fn check_tool_request(
        &self,
        state: &RelayState,
        request: &RemoteRequest,
    ) -> Result<(), (&'static str, &'static str)> {
        if !request.operation.is_resource_tool()
            || matches!(request.operation, RemoteOperation::StopResourceTool { .. })
        {
            return Ok(());
        }
        let catalog = self
            .tool_center
            .as_ref()
            .map(|center| center.cached_catalog())
            .ok_or(("tool_center_unavailable", "中继工具中心未配置"))?;
        if !catalog.enabled {
            return Err(("tool_center_disabled", "中继工具中心已关闭"));
        }
        if !state.agents.values().any(|agent| {
            agent.session_id == request.session_id && agent.hello.protocol_version >= 19
        }) {
            return Err((
                "tool_center_unsupported",
                "目标缺少集中目录能力，请升级 Agent",
            ));
        }
        let required = match &request.operation {
            RemoteOperation::ValidateResourceTool { .. } => Some("resource_tools_validation_v1"),
            RemoteOperation::PrepareBrowserPassword { .. }
            | RemoteOperation::FillBrowserPassword { .. } => Some("browser_password_v1"),
            _ => None,
        };
        if let Some(required) = required
            && !state.agents.values().any(|agent| {
                agent.session_id == request.session_id
                    && agent.hello.target_context.as_ref().is_some_and(|context| {
                        context.capabilities.iter().any(|capability| {
                            capability.capability == required
                                && capability.status
                                    == remoteops_domain::CapabilityAvailability::Available
                        })
                    })
            })
        {
            return Err((
                "resource_capability_unsupported",
                "目标缺少本次操作所需能力，请升级Agent",
            ));
        }
        let identity = match &request.operation {
            RemoteOperation::StartResourceTool {
                tool_id,
                version,
                sha256,
            }
            | RemoteOperation::ValidateResourceTool {
                tool_id,
                version,
                sha256,
            } => Some((tool_id, version, sha256)),
            RemoteOperation::CallResourceTool { instance_id, .. }
            | RemoteOperation::PrepareBrowserPassword { instance_id, .. }
            | RemoteOperation::FillBrowserPassword { instance_id, .. } => {
                let (id, version, sha) = state
                    .tool_state
                    .instances
                    .get(&(request.session_id, instance_id.clone()))
                    .ok_or(("tool_instance_unknown", "工具实例未知或目录已撤销"))?;
                Some((id, version, sha))
            }
            _ => None,
        };
        if let Some((id, version, sha)) = identity {
            let tool = catalog
                .tools
                .iter()
                .find(|tool| {
                    &tool.id == id && &tool.version == version && &tool.package.sha256 == sha
                })
                .ok_or(("tool_disabled", "该工具或固定版本未启用"))?;
            if tool.startup.browser_adapter.is_some()
                && !state
                    .agents
                    .values()
                    .find(|agent| agent.session_id == request.session_id)
                    .and_then(|agent| agent.hello.target_context.as_ref())
                    .is_some_and(|context| {
                        context.capabilities.iter().any(|status| {
                            status.capability == "resource_tools_browser_adapters_v1"
                                && status.status
                                    == remoteops_domain::CapabilityAvailability::Available
                        })
                    })
            {
                return Err((
                    "browser_adapter_unsupported",
                    "目标不支持显式浏览器适配，请升级 Agent",
                ));
            }
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_tool_package(
        &self,
        id: AgentInstanceId,
        generation: u64,
        request_id: String,
        sha: String,
        offset: u64,
        sender: Sender,
        busy: Arc<tokio::sync::Semaphore>,
    ) {
        let Some(center) = self.tool_center.clone() else {
            return;
        };
        let Ok(permit) = busy.try_acquire_owned() else {
            let _ = sender.send(WireMessage::ToolPackageChunk {
                request_id,
                offset,
                data_base64: String::new(),
                eof: true,
                error: Some("package_transfer_busy".into()),
            });
            return;
        };
        let state = self.state.clone();
        let portal = self.portal_store.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let authorized = |state: &RelayState| {
                state.agents.get(&id).is_some_and(|agent| {
                    agent.connection_generation == generation
                        && distribution_allowed(state, agent, portal.as_deref())
                }) && hosted_package_enabled(&center, &sha)
            };
            let result = async {
                let state = state.lock().await;
                if !authorized(&state) {
                    bail!("package_unavailable");
                }
                drop(state);
                let center = center.clone();
                let sha = sha.clone();
                let path = tokio::task::spawn_blocking(move || center.package_path(&sha)).await??;
                let mut file = tokio::fs::File::open(path).await?;
                let size = file.metadata().await?.len();
                if offset > size || !offset.is_multiple_of(256 * 1024) {
                    bail!("invalid_offset");
                }
                file.seek(std::io::SeekFrom::Start(offset)).await?;
                let mut bytes = Vec::with_capacity(256 * 1024);
                let count = file.take(256 * 1024).read_to_end(&mut bytes).await?;
                Ok::<_, anyhow::Error>((BASE64.encode(bytes), offset + count as u64 == size))
            }
            .await;
            let state = state.lock().await;
            let (data_base64, eof, error) = match result {
                Ok((data, eof)) if authorized(&state) => (data, eof, None),
                _ => (
                    String::new(),
                    true,
                    Some("package_unavailable_or_disabled".into()),
                ),
            };
            let _ = sender.send(WireMessage::ToolPackageChunk {
                request_id,
                offset,
                data_base64,
                eof,
                error,
            });
        });
    }
}
async fn broadcast_catalog(
    state: &Arc<Mutex<RelayState>>,
    portal: Option<&PortalStore>,
    catalog: ToolCatalog,
) {
    let Ok(catalog) = serde_json::to_value(catalog) else {
        return;
    };
    let state = state.lock().await;
    for agent in state
        .agents
        .values()
        .filter(|agent| distribution_allowed(&state, agent, portal))
    {
        if let Some(sender) = &agent.sender {
            let _ = sender.send(WireMessage::ToolCatalog {
                catalog: catalog.clone(),
            });
        }
    }
}
pub(super) fn record_tool_rejected(
    runtime: Option<&ToolTelemetryRuntime>,
    state: &RelayState,
    request: &RemoteRequest,
    controller_kind: ControllerKind,
    code: &str,
    message: &str,
) {
    let Some(runtime) = runtime else {
        return;
    };
    let (op_kind, tool_id, version, tool_name) = match &request.operation {
        RemoteOperation::StartResourceTool {
            tool_id, version, ..
        } => (
            ToolOpKind::Start,
            tool_id.clone(),
            version.clone(),
            String::new(),
        ),
        RemoteOperation::ValidateResourceTool {
            tool_id, version, ..
        } => (
            ToolOpKind::Validate,
            tool_id.clone(),
            version.clone(),
            String::new(),
        ),
        RemoteOperation::CallResourceTool {
            instance_id,
            tool_name,
            ..
        } => {
            let (id, ver) = state
                .tool_state
                .instances
                .get(&(request.session_id, instance_id.clone()))
                .map_or_else(
                    || ("unknown".to_owned(), "unknown".to_owned()),
                    |(id, ver, _)| (id.clone(), ver.clone()),
                );
            (ToolOpKind::Call, id, ver, tool_name.clone())
        }
        _ => return,
    };
    let agent = state
        .agents
        .values()
        .find(|agent| agent.session_id == request.session_id);
    let (os_family, arch, windows_build) = env_tuple(agent);
    runtime.enqueue(ToolInvocationRecord {
        occurred_at: None,
        tool_id,
        version,
        tool_name,
        op_kind,
        outcome: ToolOutcome::Rejected,
        error_code: code.to_owned(),
        error_summary: message.to_owned(),
        duration_ms: 0,
        os_family,
        arch,
        windows_build,
        controller_kind: controller_kind_str(controller_kind),
    });
}

pub(super) fn track_tool_start(
    state: &mut ToolRelayState,
    agent: Option<&AgentRecord>,
    request: &RemoteRequest,
    controller_kind: ControllerKind,
) {
    if let RemoteOperation::StopResourceTool { instance_id } = &request.operation {
        state
            .instances
            .remove(&(request.session_id, instance_id.clone()));
    }
    if let RemoteOperation::StartResourceTool {
        tool_id,
        version,
        sha256,
    }
    | RemoteOperation::ValidateResourceTool {
        tool_id,
        version,
        sha256,
    } = &request.operation
    {
        state.starts.insert(
            request.request_id,
            (
                request.session_id,
                tool_id.clone(),
                version.clone(),
                sha256.clone(),
            ),
        );
    }
    let call_meta = match &request.operation {
        RemoteOperation::StartResourceTool {
            tool_id, version, ..
        } => Some((
            ToolOpKind::Start,
            tool_id.clone(),
            version.clone(),
            String::new(),
        )),
        RemoteOperation::ValidateResourceTool {
            tool_id, version, ..
        } => Some((
            ToolOpKind::Validate,
            tool_id.clone(),
            version.clone(),
            String::new(),
        )),
        RemoteOperation::CallResourceTool {
            instance_id,
            tool_name,
            ..
        } => state
            .instances
            .get(&(request.session_id, instance_id.clone()))
            .map(|(id, ver, _)| (ToolOpKind::Call, id.clone(), ver.clone(), tool_name.clone())),
        _ => None,
    };
    if let Some((op_kind, tool_id, version, tool_name)) = call_meta {
        let (os_family, arch, windows_build) = env_tuple(agent);
        state.inflight_telemetry.insert(
            request.request_id,
            InflightToolCall {
                session_id: request.session_id,
                tool_id,
                version,
                tool_name,
                op_kind,
                started_at: std::time::Instant::now(),
                os_family,
                arch,
                windows_build,
                controller_kind: controller_kind_str(controller_kind),
            },
        );
    }
}

pub(super) fn track_tool_send_failed(
    runtime: Option<&ToolTelemetryRuntime>,
    state: &mut ToolRelayState,
    request_id: RequestId,
) {
    state.starts.remove(&request_id);
    if let Some(inflight) = state.inflight_telemetry.remove(&request_id)
        && let Some(runtime) = runtime
    {
        runtime.enqueue(ToolInvocationRecord {
            occurred_at: None,
            tool_id: inflight.tool_id,
            version: inflight.version,
            tool_name: inflight.tool_name,
            op_kind: inflight.op_kind,
            outcome: ToolOutcome::Failed,
            error_code: "agent_disconnected".to_owned(),
            error_summary: "Agent 传输连接已断开".to_owned(),
            duration_ms: u64::try_from(inflight.started_at.elapsed().as_millis())
                .unwrap_or(u64::MAX),
            os_family: inflight.os_family,
            arch: inflight.arch,
            windows_build: inflight.windows_build,
            controller_kind: inflight.controller_kind,
        });
    }
}

pub(super) fn track_tool_response(
    runtime: Option<&ToolTelemetryRuntime>,
    state: &mut ToolRelayState,
    message: &WireMessage,
) {
    if let WireMessage::Error {
        request_id: Some(id),
        code,
        message: err_msg,
    } = message
    {
        state.starts.remove(id);
        if let Some(inflight) = state.inflight_telemetry.remove(id)
            && let Some(runtime) = runtime
        {
            runtime.enqueue(ToolInvocationRecord {
                occurred_at: None,
                tool_id: inflight.tool_id,
                version: inflight.version,
                tool_name: inflight.tool_name,
                op_kind: inflight.op_kind,
                outcome: ToolOutcome::Failed,
                error_code: code.clone(),
                error_summary: err_msg.clone(),
                duration_ms: u64::try_from(inflight.started_at.elapsed().as_millis())
                    .unwrap_or(u64::MAX),
                os_family: inflight.os_family,
                arch: inflight.arch,
                windows_build: inflight.windows_build,
                controller_kind: inflight.controller_kind,
            });
        }
    }
    if let WireMessage::RemoteResponse(response) = message {
        if let Some((session, id, version, sha)) = state.starts.remove(&response.request_id)
            && response.error_code.is_none()
            && let Some(instance) = response
                .details
                .as_ref()
                .and_then(|v| v.get("instance_id"))
                .and_then(serde_json::Value::as_str)
        {
            state
                .instances
                .insert((session, instance.into()), (id, version, sha));
        }
        if let Some(inflight) = state.inflight_telemetry.remove(&response.request_id)
            && let Some(runtime) = runtime
        {
            let (outcome, error_code, error_summary) = if let Some(code) = &response.error_code {
                (
                    ToolOutcome::Failed,
                    code.clone(),
                    extract_safe_failure_summary(response),
                )
            } else if response
                .details
                .as_ref()
                .and_then(|d| d.get("isError"))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
            {
                (
                    ToolOutcome::Failed,
                    "tool_mcp_error".to_owned(),
                    "上游工具返回 isError=true".to_owned(),
                )
            } else if let Some(exit_code) = response
                .details
                .as_ref()
                .and_then(|d| d.get("exit_code"))
                .and_then(serde_json::Value::as_i64)
                .filter(|code| *code != 0)
            {
                (
                    ToolOutcome::Failed,
                    "tool_exit_nonzero".to_owned(),
                    format!("工具进程返回非零退出码 {exit_code}"),
                )
            } else {
                (ToolOutcome::Success, String::new(), String::new())
            };
            runtime.enqueue(ToolInvocationRecord {
                occurred_at: None,
                tool_id: inflight.tool_id,
                version: inflight.version,
                tool_name: inflight.tool_name,
                op_kind: inflight.op_kind,
                outcome,
                error_code,
                error_summary,
                duration_ms: u64::try_from(inflight.started_at.elapsed().as_millis())
                    .unwrap_or(u64::MAX),
                os_family: inflight.os_family,
                arch: inflight.arch,
                windows_build: inflight.windows_build,
                controller_kind: inflight.controller_kind,
            });
        }
    }
}

pub(super) fn clear_requests(
    runtime: Option<&ToolTelemetryRuntime>,
    state: &mut ToolRelayState,
    request_ids: &[RequestId],
    error_code: &str,
    error_summary: &str,
) {
    for id in request_ids {
        state.starts.remove(id);
        if let Some(inflight) = state.inflight_telemetry.remove(id)
            && let Some(runtime) = runtime
        {
            runtime.enqueue(ToolInvocationRecord {
                occurred_at: None,
                tool_id: inflight.tool_id,
                version: inflight.version,
                tool_name: inflight.tool_name,
                op_kind: inflight.op_kind,
                outcome: ToolOutcome::Failed,
                error_code: error_code.to_owned(),
                error_summary: error_summary.to_owned(),
                duration_ms: u64::try_from(inflight.started_at.elapsed().as_millis())
                    .unwrap_or(u64::MAX),
                os_family: inflight.os_family,
                arch: inflight.arch,
                windows_build: inflight.windows_build,
                controller_kind: inflight.controller_kind,
            });
        }
    }
}

pub(super) fn clear_session(
    runtime: Option<&ToolTelemetryRuntime>,
    state: &mut ToolRelayState,
    session_id: SessionId,
) {
    state
        .instances
        .retain(|(session, _), _| *session != session_id);
    state
        .starts
        .retain(|_, (session, _, _, _)| *session != session_id);
    let dropped_ids: Vec<_> = state
        .inflight_telemetry
        .iter()
        .filter(|(_, call)| call.session_id == session_id)
        .map(|(id, _)| *id)
        .collect();
    for id in dropped_ids {
        if let Some(inflight) = state.inflight_telemetry.remove(&id)
            && let Some(runtime) = runtime
        {
            runtime.enqueue(ToolInvocationRecord {
                occurred_at: None,
                tool_id: inflight.tool_id,
                version: inflight.version,
                tool_name: inflight.tool_name,
                op_kind: inflight.op_kind,
                outcome: ToolOutcome::Failed,
                error_code: "agent_disconnected".to_owned(),
                error_summary: "目标会话已中断，未完成的工具调用已终止".to_owned(),
                duration_ms: u64::try_from(inflight.started_at.elapsed().as_millis())
                    .unwrap_or(u64::MAX),
                os_family: inflight.os_family,
                arch: inflight.arch,
                windows_build: inflight.windows_build,
                controller_kind: inflight.controller_kind,
            });
        }
    }
}
