#[path = "relay_tcp_admin.rs"]
mod tcp;
#[path = "relay_tools_admin.rs"]
mod tools;

use std::{
    collections::{HashMap, VecDeque},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration as StdDuration, Instant},
};

use anyhow::Context;
use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Json as ExtractJson, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use remoteops_domain::{
    AgentInstanceId, ControllerInstanceId, ControllerOwnerId, PermissionMode, SessionId,
};
use remoteops_protocol::ControllerControlMode;
use serde::{Deserialize, Serialize};
use tokio::{net::TcpListener, sync::Mutex};
use uuid::Uuid;

use crate::relay::{AdminAuditEvent, AdminReleaseCatalogSnapshot, Relay};

#[derive(Clone)]
pub(crate) struct AdminState {
    pub relay: Arc<Relay>,
    pub token: Arc<String>,
    pub username: Option<Arc<String>>,
    pub password: Option<Arc<String>>,
    pub sessions: Arc<Mutex<HashMap<String, Instant>>>,
    pub secure_cookie: bool,
    login_attempts: Arc<Mutex<HashMap<(String, String), LoginAttempt>>>,
    peer_login_failures: Arc<Mutex<HashMap<String, VecDeque<Instant>>>>,
    username_login_failures: Arc<Mutex<HashMap<String, VecDeque<Instant>>>>,
    pub(crate) enrollment_limits: Arc<Mutex<crate::enrollment::EnrollmentLimits>>,
    pub(crate) portal_limits: Arc<crate::portal::PortalRateLimits>,
}

#[derive(Clone, Debug)]
struct LoginAttempt {
    failures: u32,
    blocked_until: Instant,
    last_seen: Instant,
}

const MAX_LOGIN_ATTEMPTS: usize = 2_048;
const MAX_PEER_LIMIT_BUCKETS: usize = 1_024;
const MAX_PEER_LOGIN_FAILURES_PER_WINDOW: usize = 30;
const MAX_USERNAME_LIMIT_BUCKETS: usize = 512;
const USERNAME_LOGIN_WINDOW: StdDuration = StdDuration::from_mins(1);
const MAX_USERNAME_LOGIN_FAILURES_PER_WINDOW: usize = 20;
const LOGIN_ATTEMPT_TTL: StdDuration = StdDuration::from_mins(15);
const MAX_USERNAME_BYTES: usize = 256;
const MAX_PASSWORD_BYTES: usize = 1_024;

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AdminSnapshot {
    pub overview: AdminOverview,
    pub identity: AdminIdentity,
    pub agents: Vec<AdminAgent>,
    pub controllers: Vec<AdminController>,
    pub sessions: Vec<AdminSession>,
    pub audit: Vec<AdminAuditEvent>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AdminOverview {
    pub owner_id: ControllerOwnerId,
    pub version: String,
    pub uptime_seconds: u64,
    pub online_agents: usize,
    pub active_sessions: usize,
    pub connected_controllers: usize,
    pub pending_approvals: usize,
    pub in_flight_requests: usize,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AdminIdentity {
    pub owner_id: ControllerOwnerId,
    pub human_token_configured: bool,
    pub ai_token_configured: bool,
    pub allow_legacy_token: bool,
    pub ai_token_fingerprint: Option<String>,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Serialize)]
pub(crate) struct AdminAgent {
    pub agent_instance_id: AgentInstanceId,
    pub session_id: SessionId,
    pub hostname: String,
    pub mac_address: Option<String>,
    pub operating_system: String,
    pub state: String,
    pub pairing_code_configured: bool,
    pub lease_expires_at: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub connection_generation: u64,
    pub ready: bool,
    pub ever_paired: bool,
    pub permission_mode: PermissionMode,
    pub mcp_control_mode: Option<ControllerControlMode>,
    pub supports_agent_shutdown: bool,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AdminController {
    pub controller_instance_id: ControllerInstanceId,
    pub kind: String,
    pub owner_id: ControllerOwnerId,
    pub connection_generation: u64,
    pub session_ids: Vec<SessionId>,
    pub hostname: Option<String>,
    pub mac_address: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AdminControllerBinding {
    pub controller_instance_id: ControllerInstanceId,
    pub kind: String,
    pub owner_id: ControllerOwnerId,
    pub permission_mode: PermissionMode,
    pub controller_hostname: Option<String>,
    pub controller_mac_address: Option<String>,
    pub mcp_control_mode: Option<ControllerControlMode>,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AdminSession {
    pub session_id: SessionId,
    pub agent_instance_id: AgentInstanceId,
    pub hostname: String,
    pub mac_address: Option<String>,
    pub operating_system: String,
    pub state: String,
    pub role: String,
    pub permission_mode: PermissionMode,
    pub mcp_control_mode: Option<ControllerControlMode>,
    pub owner_id: Option<ControllerOwnerId>,
    pub controller_bindings: Vec<AdminControllerBinding>,
    pub pending_approvals: usize,
    pub in_flight_requests: usize,
    pub lease_expires_at: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub connection_generation: u64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct AdminActionOutcome {
    pub success: bool,
    pub changed: bool,
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct LoginRequest {
    username: String,
    password: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChangePasswordRequest {
    #[serde(rename = "current_password")]
    current: String,
    #[serde(rename = "new_password")]
    new: String,
    #[serde(rename = "confirm_password")]
    confirm: String,
}

#[derive(Debug, Serialize)]
struct LoginResponse {
    authenticated: bool,
    username: String,
}

#[derive(Debug, Serialize)]
struct SessionResponse {
    authenticated: bool,
    username: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ErrorResponse {
    pub(crate) error: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AuditQuery {
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ShutdownAgentRequest {
    pub agent_instance_id: AgentInstanceId,
    pub connection_generation: u64,
}

pub(crate) async fn serve(
    listener: TcpListener,
    relay: Arc<Relay>,
    token: Option<String>,
    username: Option<String>,
    password: Option<String>,
    secure_cookie: bool,
) -> anyhow::Result<()> {
    let state = AdminState {
        relay,
        token: Arc::new(token.unwrap_or_default()),
        username: username.map(Arc::new),
        password: password.map(Arc::new),
        sessions: Arc::new(Mutex::new(HashMap::new())),
        secure_cookie,
        login_attempts: Arc::new(Mutex::new(HashMap::new())),
        peer_login_failures: Arc::new(Mutex::new(HashMap::new())),
        username_login_failures: Arc::new(Mutex::new(HashMap::new())),
        enrollment_limits: Arc::new(Mutex::new(crate::enrollment::EnrollmentLimits::default())),
        portal_limits: Arc::new(crate::portal::PortalRateLimits::default()),
    };
    let app = Router::new()
        .route("/api/admin/login", post(login))
        .route("/api/admin/logout", post(logout))
        .route("/api/admin/session", get(session_status))
        .route("/api/admin/password", post(change_password))
        .route("/api/admin/overview", get(overview))
        .route("/api/admin/identity", get(identity))
        .route("/api/admin/agents", get(agents))
        .route("/api/admin/sessions", get(sessions))
        .route(
            "/api/admin/sessions/closed/clear",
            post(clear_closed_sessions),
        )
        .route("/api/admin/sessions/{session_id}", get(session_detail))
        .route(
            "/api/admin/sessions/{session_id}/close",
            post(close_session),
        )
        .route(
            "/api/admin/sessions/{session_id}/emergency-stop",
            post(emergency_stop),
        )
        .route(
            "/api/admin/agents/{agent_id}/shutdown",
            post(shutdown_agent),
        )
        .route("/api/admin/audit", get(audit))
        .route(
            "/api/admin/global-guide",
            get(global_guide)
                .put(update_global_guide)
                .layer(DefaultBodyLimit::max(40 * 1024))
                .layer(axum::middleware::from_fn(tools::no_store)),
        )
        .route(
            "/api/admin/release-catalog",
            get(release_catalog)
                .put(update_release_catalog)
                .layer(DefaultBodyLimit::max(128 * 1024))
                .layer(axum::middleware::from_fn(tools::no_store)),
        )
        .layer(DefaultBodyLimit::max(40 * 1024))
        .merge(tools::router())
        .merge(tcp::router())
        .merge(crate::enrollment::router())
        .merge(crate::portal::router())
        .with_state(state);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .context("管理 HTTP 服务已停止")
}

#[derive(Debug, Deserialize)]
struct GlobalGuideUpdate {
    markdown: String,
    expected_revision: u64,
}

async fn global_guide(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Json<remoteops_protocol::GlobalGuide>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    Ok(Json(state.relay.global_guide().await))
}

async fn update_global_guide(
    State(state): State<AdminState>,
    headers: HeaderMap,
    ExtractJson(request): ExtractJson<GlobalGuideUpdate>,
) -> Result<Json<remoteops_protocol::GlobalGuide>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    if request.markdown.len() > 32 * 1024 || request.markdown.contains('\0') {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(ErrorResponse {
                error: "全局操作指引最多 32 KiB，且不能包含 NUL 字符".to_owned(),
            }),
        ));
    }
    state
        .relay
        .admin_set_global_guide(
            state
                .username
                .as_deref()
                .map_or("admin:token", |value| value),
            request.markdown,
            request.expected_revision,
        )
        .await
        .map(Json)
        .map_err(|error| {
            (
                if error.to_string().starts_with("global_guide_conflict") {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                },
                Json(ErrorResponse {
                    error: error.to_string(),
                }),
            )
        })
}

#[derive(Debug, Deserialize)]
struct ReleaseCatalogUpdate {
    releases: Vec<remoteops_protocol::release::ReleaseEntry>,
}

async fn release_catalog(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Json<AdminReleaseCatalogSnapshot>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    Ok(Json(state.relay.admin_release_catalog()))
}

async fn update_release_catalog(
    State(state): State<AdminState>,
    headers: HeaderMap,
    ExtractJson(request): ExtractJson<ReleaseCatalogUpdate>,
) -> Result<Json<AdminReleaseCatalogSnapshot>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    state
        .relay
        .admin_set_release_catalog(
            state
                .username
                .as_deref()
                .map_or("admin:token", |value| value),
            request.releases,
        )
        .await
        .map(Json)
        .map_err(|error| {
            let status = if error.to_string().starts_with("release_catalog_invalid") {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (
                status,
                Json(ErrorResponse {
                    error: error.to_string(),
                }),
            )
        })
}

async fn login(
    State(state): State<AdminState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ExtractJson(request): ExtractJson<LoginRequest>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    if request.username.len() > MAX_USERNAME_BYTES || request.password.len() > MAX_PASSWORD_BYTES {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "用户名或密码长度超出限制".to_owned(),
            }),
        ));
    }
    // 端口是每次 TCP 连接随机分配的，限流只按真实来源 IP 统计。
    let peer = peer.ip().to_string();
    if !login_allowed(&state, &peer, &request.username).await {
        state.relay.admin_auth_failure(&peer).await;
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(ErrorResponse {
                error: "登录尝试过于频繁，请稍后重试".to_owned(),
            }),
        ));
    }
    let username_valid = state
        .username
        .as_ref()
        .is_some_and(|username| constant_time_eq(request.username.as_bytes(), username.as_bytes()));
    let password_valid = if !username_valid
        || state
            .relay
            .validate_admin_password(&request.password, &state.token)
            .is_err()
    {
        false
    } else if state.relay.admin_password_configured().await {
        state.relay.admin_password_matches(&request.password).await
    } else {
        state.password.as_ref().is_some_and(|password| {
            constant_time_eq(request.password.as_bytes(), password.as_bytes())
        })
    };
    let valid = username_valid && password_valid;
    if !valid {
        record_login_failure(&state, &peer, &request.username).await;
        let source = request_source(&headers);
        state.relay.admin_auth_failure(&source).await;
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse {
                error: "用户名或密码错误".to_owned(),
            }),
        ));
    }
    clear_login_failures(&state, &peer, &request.username).await;
    let session_id = Uuid::new_v4().simple().to_string();
    state.sessions.lock().await.insert(
        session_id.clone(),
        Instant::now() + StdDuration::from_hours(8),
    );
    state.relay.admin_auth_success(&request.username).await;
    let cookie = session_cookie(&session_id, state.secure_cookie, false);
    let mut response = Json(LoginResponse {
        authenticated: true,
        username: request.username,
    })
    .into_response();
    response.headers_mut().insert(
        axum::http::header::SET_COOKIE,
        cookie.parse().expect("管理 Session Cookie 应为合法 Header"),
    );
    Ok(response)
}

async fn change_password(
    State(state): State<AdminState>,
    headers: HeaderMap,
    ExtractJson(request): ExtractJson<ChangePasswordRequest>,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    if request.new != request.confirm {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "两次输入的新密码不一致".to_owned(),
            }),
        ));
    }
    let outcome = state
        .relay
        .admin_change_password(
            &request.current,
            &request.new,
            &request_source(&headers),
            state.password.as_deref().map(String::as_str),
            &state.token,
        )
        .await;
    if !outcome.success {
        let status = if outcome.message == "当前密码不正确" {
            StatusCode::UNAUTHORIZED
        } else {
            StatusCode::BAD_REQUEST
        };
        return Err((
            status,
            Json(ErrorResponse {
                error: outcome.message,
            }),
        ));
    }
    let mut response = Json(outcome).into_response();
    response.headers_mut().insert(
        axum::http::header::SET_COOKIE,
        session_cookie("", state.secure_cookie, true)
            .parse()
            .expect("管理 Session Cookie 应为合法 Header"),
    );
    state.sessions.lock().await.clear();
    Ok(response)
}

async fn session_status(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Json<SessionResponse>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    Ok(Json(SessionResponse {
        authenticated: true,
        username: state.username.as_ref().map(|value| value.as_ref().clone()),
    }))
}

async fn logout(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, Json<ErrorResponse>)> {
    if let Some(session_id) = cookie_value(&headers, "remoteops_admin_session") {
        state.sessions.lock().await.remove(&session_id);
    }
    let mut response = Json(serde_json::json!({"authenticated": false})).into_response();
    response.headers_mut().insert(
        axum::http::header::SET_COOKIE,
        session_cookie("", state.secure_cookie, true)
            .parse()
            .expect("管理 Session Cookie 应为合法 Header"),
    );
    Ok(response)
}

async fn overview(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Json<AdminOverview>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    Ok(Json(state.relay.admin_snapshot().await.overview))
}

async fn identity(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Json<AdminIdentity>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    Ok(Json(state.relay.admin_snapshot().await.identity))
}

async fn agents(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Json<Vec<AdminAgent>>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    Ok(Json(state.relay.admin_snapshot().await.agents))
}

async fn sessions(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Json<Vec<AdminSession>>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    Ok(Json(state.relay.admin_snapshot().await.sessions))
}

async fn session_detail(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Json<AdminSession>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    let session_id = parse_session(&session_id)?;
    state
        .relay
        .admin_snapshot()
        .await
        .sessions
        .into_iter()
        .find(|session| session.session_id == session_id)
        .map(Json)
        .ok_or_else(|| not_found("Session 不存在"))
}

async fn close_session(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Json<AdminActionOutcome>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    let session_id = parse_session(&session_id)?;
    Ok(Json(
        state
            .relay
            .admin_close_session(session_id, "admin_api")
            .await,
    ))
}

async fn clear_closed_sessions(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> Result<Json<AdminActionOutcome>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    Ok(Json(
        state.relay.admin_purge_closed_sessions("admin_api").await,
    ))
}

async fn emergency_stop(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Result<Json<AdminActionOutcome>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    let session_id = parse_session(&session_id)?;
    Ok(Json(
        state
            .relay
            .admin_emergency_stop(session_id, "admin_api")
            .await,
    ))
}

async fn shutdown_agent(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(agent_id): Path<String>,
    ExtractJson(request): ExtractJson<ShutdownAgentRequest>,
) -> Result<Json<AdminActionOutcome>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    let agent_id = agent_id.parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "Agent ID 格式无效".to_owned(),
            }),
        )
    })?;
    if request.agent_instance_id != agent_id {
        return Err((
            StatusCode::CONFLICT,
            Json(ErrorResponse {
                error: "Agent 实例已变化，请刷新页面后重试".to_owned(),
            }),
        ));
    }
    let outcome = state
        .relay
        .admin_shutdown_agent(agent_id, request.connection_generation, "admin_api")
        .await;
    if !outcome.success {
        return Err((
            if outcome.message.contains("超时") {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::CONFLICT
            },
            Json(ErrorResponse {
                error: outcome.message,
            }),
        ));
    }
    Ok(Json(outcome))
}

async fn audit(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Result<Json<Vec<AdminAuditEvent>>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    let mut events = state.relay.admin_snapshot().await.audit;
    events.reverse();
    events.truncate(query.limit.unwrap_or(100).min(1_000));
    Ok(Json(events))
}

pub(crate) async fn authorize(
    state: &AdminState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    if let Some(session_id) = cookie_value(headers, "remoteops_admin_session") {
        let mut sessions = state.sessions.lock().await;
        if sessions
            .get(&session_id)
            .is_some_and(|expires_at| *expires_at > Instant::now())
        {
            return Ok(());
        }
        sessions.remove(&session_id);
    }
    let expected = format!("Bearer {}", state.token);
    let supplied = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !state.token.is_empty() && constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
        Ok(())
    } else {
        state
            .relay
            .admin_auth_failure(&request_source(headers))
            .await;
        Err((
            StatusCode::UNAUTHORIZED,
            Json(ErrorResponse {
                error: "管理 Token 无效".to_owned(),
            }),
        ))
    }
}

fn request_source(headers: &HeaderMap) -> String {
    let Some(value) = headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
    else {
        return "admin_http".to_owned();
    };
    if value.len() > 128 || value.chars().any(char::is_control) {
        return "admin_http".to_owned();
    }
    let addresses = value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if addresses.is_empty() || addresses.iter().any(|part| part.parse::<IpAddr>().is_err()) {
        return "admin_http".to_owned();
    }
    // This is audit metadata only. Authentication and rate limiting use the TCP peer.
    addresses.join(",")
}

fn normalize_peer_ip(peer: &str) -> String {
    peer.parse::<SocketAddr>()
        .map_or_else(|_| peer.to_owned(), |socket| socket.ip().to_string())
}

async fn login_allowed(state: &AdminState, peer: &str, username: &str) -> bool {
    let now = Instant::now();
    let peer_ip = normalize_peer_ip(peer);
    {
        let mut peer_windows = state.peer_login_failures.lock().await;
        peer_windows.retain(|_, timestamps| {
            while timestamps
                .front()
                .is_some_and(|ts| now.duration_since(*ts) >= USERNAME_LOGIN_WINDOW)
            {
                let _ = timestamps.pop_front();
            }
            !timestamps.is_empty()
        });
        if peer_windows
            .get(&peer_ip)
            .is_some_and(|timestamps| timestamps.len() >= MAX_PEER_LOGIN_FAILURES_PER_WINDOW)
        {
            return false;
        }
    }
    {
        let mut attempts = state.login_attempts.lock().await;
        attempts.retain(|_, entry| now.duration_since(entry.last_seen) < LOGIN_ATTEMPT_TTL);
        if attempts
            .get(&(peer_ip, username.to_owned()))
            .is_some_and(|entry| entry.blocked_until > now)
        {
            return false;
        }
    }
    let mut windows = state.username_login_failures.lock().await;
    windows.retain(|_, timestamps| {
        while timestamps
            .front()
            .is_some_and(|ts| now.duration_since(*ts) >= USERNAME_LOGIN_WINDOW)
        {
            let _ = timestamps.pop_front();
        }
        !timestamps.is_empty()
    });
    windows
        .get(username)
        .is_none_or(|timestamps| timestamps.len() < MAX_USERNAME_LOGIN_FAILURES_PER_WINDOW)
}

async fn record_login_failure(state: &AdminState, peer: &str, username: &str) {
    let now = Instant::now();
    let peer_ip = normalize_peer_ip(peer);
    {
        let mut peer_windows = state.peer_login_failures.lock().await;
        peer_windows.retain(|_, timestamps| {
            while timestamps
                .front()
                .is_some_and(|ts| now.duration_since(*ts) >= USERNAME_LOGIN_WINDOW)
            {
                let _ = timestamps.pop_front();
            }
            !timestamps.is_empty()
        });
        if !peer_windows.contains_key(&peer_ip)
            && peer_windows.len() >= MAX_PEER_LIMIT_BUCKETS
            && let Some(victim) = peer_windows
                .iter()
                .min_by_key(|(_, timestamps)| (timestamps.len(), timestamps.back().copied()))
                .map(|(key, _)| key.clone())
        {
            peer_windows.remove(&victim);
        }
        peer_windows
            .entry(peer_ip.clone())
            .or_default()
            .push_back(now);
    }
    {
        let mut attempts = state.login_attempts.lock().await;
        attempts.retain(|_, entry| now.duration_since(entry.last_seen) < LOGIN_ATTEMPT_TTL);
        let key = (peer_ip, username.to_owned());
        if !attempts.contains_key(&key)
            && attempts.len() >= MAX_LOGIN_ATTEMPTS
            && let Some(victim) = attempts
                .iter()
                .min_by_key(|(_, entry)| {
                    (entry.blocked_until > now, entry.failures, entry.last_seen)
                })
                .map(|(k, _)| k.clone())
        {
            attempts.remove(&victim);
        }
        let entry = attempts.entry(key).or_insert(LoginAttempt {
            failures: 0,
            blocked_until: now,
            last_seen: now,
        });
        entry.failures = entry.failures.saturating_add(1);
        let delay = 2u64.saturating_pow(entry.failures.min(6));
        entry.blocked_until = now + StdDuration::from_secs(delay.min(60));
        entry.last_seen = now;
    }
    let mut windows = state.username_login_failures.lock().await;
    windows.retain(|_, timestamps| {
        while timestamps
            .front()
            .is_some_and(|ts| now.duration_since(*ts) >= USERNAME_LOGIN_WINDOW)
        {
            let _ = timestamps.pop_front();
        }
        !timestamps.is_empty()
    });
    if !windows.contains_key(username)
        && windows.len() >= MAX_USERNAME_LIMIT_BUCKETS
        && let Some(victim) = windows
            .iter()
            .min_by_key(|(_, timestamps)| (timestamps.len(), timestamps.back().copied()))
            .map(|(key, _)| key.clone())
    {
        windows.remove(&victim);
    }
    let timestamps = windows.entry(username.to_owned()).or_default();
    timestamps.push_back(now);
}

async fn clear_login_failures(state: &AdminState, peer: &str, username: &str) {
    let peer_ip = normalize_peer_ip(peer);
    state
        .login_attempts
        .lock()
        .await
        .remove(&(peer_ip, username.to_owned()));
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(axum::http::header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookies| {
            cookies.split(';').find_map(|cookie| {
                let (key, value) = cookie.trim().split_once('=')?;
                (key == name).then(|| value.to_owned())
            })
        })
}

fn session_cookie(session_id: &str, secure: bool, expired: bool) -> String {
    let mut cookie = format!(
        "remoteops_admin_session={session_id}; HttpOnly; SameSite=Strict; Path=/; {}",
        if expired {
            "Max-Age=0"
        } else {
            "Max-Age=28800"
        }
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

fn parse_session(value: &str) -> Result<SessionId, (StatusCode, Json<ErrorResponse>)> {
    value.parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "Session ID 格式无效".to_owned(),
            }),
        )
    })
}

fn not_found(message: &str) -> (StatusCode, Json<ErrorResponse>) {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse {
            error: message.to_owned(),
        }),
    )
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let maximum = left.len().max(right.len());
    let mut difference = left.len() ^ right.len();
    for index in 0..maximum {
        difference |= usize::from(left.get(index).copied().unwrap_or_default())
            ^ usize::from(right.get(index).copied().unwrap_or_default());
    }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use remoteops_domain::ControllerOwnerId;

    fn test_state() -> AdminState {
        AdminState {
            relay: Arc::new(Relay::new(
                Duration::minutes(10),
                5,
                ControllerOwnerId::new(),
                "human-token-for-tests-123456".to_owned(),
                "ai-token-for-tests-123456".to_owned(),
            )),
            token: Arc::new(String::new()),
            username: None,
            password: None,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            secure_cookie: false,
            login_attempts: Arc::new(Mutex::new(HashMap::new())),
            peer_login_failures: Arc::new(Mutex::new(HashMap::new())),
            username_login_failures: Arc::new(Mutex::new(HashMap::new())),
            enrollment_limits: Arc::new(Mutex::new(crate::enrollment::EnrollmentLimits::default())),
            portal_limits: Arc::new(crate::portal::PortalRateLimits::default()),
        }
    }

    #[tokio::test]
    async fn empty_admin_token_explicitly_disables_bearer_authentication() {
        let state = test_state();
        for supplied in [None, Some("Bearer "), Some("Bearer"), Some("Bearer wrong")] {
            let mut headers = HeaderMap::new();
            if let Some(value) = supplied {
                headers.insert(axum::http::header::AUTHORIZATION, value.parse().unwrap());
            }
            assert_eq!(
                authorize(&state, &headers).await.unwrap_err().0,
                StatusCode::UNAUTHORIZED
            );
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            "remoteops_admin_session=valid-session".parse().unwrap(),
        );
        state.sessions.lock().await.insert(
            "valid-session".to_owned(),
            Instant::now() + StdDuration::from_mins(1),
        );
        assert!(
            authorize(&state, &headers).await.is_ok(),
            "session authentication remains available"
        );
    }

    #[tokio::test]
    async fn configured_admin_token_requires_exact_bearer_value() {
        let mut state = test_state();
        state.token = Arc::new("dummy-admin-token".to_owned());
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer dummy-admin-token".parse().unwrap(),
        );
        assert!(authorize(&state, &headers).await.is_ok());
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer dummy-admin-token-other".parse().unwrap(),
        );
        assert!(authorize(&state, &headers).await.is_err());
    }

    struct EnrollmentFixture {
        state: AdminState,
        root: std::path::PathBuf,
    }

    impl EnrollmentFixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("remoteops-enrollment-http-{}", Uuid::new_v4()));
            let mut state = test_state();
            state.token = Arc::new("dummy-admin-token".to_owned());
            state.relay = Arc::new(
                Relay::new_with_state_path(
                    Duration::minutes(10),
                    5,
                    ControllerOwnerId::new(),
                    "human-token-for-tests-123456".to_owned(),
                    "ai-token-for-tests-123456".to_owned(),
                    root.join("relay-state.json"),
                )
                .unwrap(),
            );
            Self { state, root }
        }

        async fn request(&self, method: &str, path: &str, body: &str, admin: bool) -> Response {
            use tower::ServiceExt as _;
            let app = crate::enrollment::router()
                .merge(tools::router())
                .with_state(self.state.clone())
                .layer(axum::Extension(ConnectInfo(
                    "127.0.0.1:12345".parse::<SocketAddr>().unwrap(),
                )));
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header(axum::http::header::CONTENT_TYPE, "application/json");
            if admin {
                request = request.header(
                    axum::http::header::AUTHORIZATION,
                    "Bearer dummy-admin-token",
                );
            }
            app.oneshot(
                request
                    .body(axum::body::Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    }

    impl Drop for EnrollmentFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    async fn json_response(response: Response) -> serde_json::Value {
        assert_eq!(
            response.headers()[axum::http::header::CACHE_CONTROL],
            "no-store"
        );
        serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 256 * 1024)
                .await
                .unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn enrollment_http_routes_require_admin_and_do_not_cache_secrets() {
        let fixture = EnrollmentFixture::new();
        for (method, route) in [
            ("GET", "/api/admin/mcp/settings"),
            ("PUT", "/api/admin/mcp/settings"),
            ("GET", "/api/admin/mcp/setups"),
            ("POST", "/api/admin/mcp/setups"),
            ("GET", "/api/admin/mcp/clients"),
            ("GET", "/api/admin/tools"),
            ("POST", "/api/admin/tools"),
            (
                "PUT",
                "/api/admin/mcp/clients/00000000-0000-0000-0000-000000000001/tool-management",
            ),
            ("GET", "/api/admin/mcp/access-policy"),
            ("PUT", "/api/admin/mcp/access-policy"),
            (
                "PUT",
                "/api/admin/mcp/setups/00000000-0000-0000-0000-000000000001/name",
            ),
            (
                "PUT",
                "/api/admin/mcp/clients/00000000-0000-0000-0000-000000000001/name",
            ),
            (
                "POST",
                "/api/admin/mcp/setups/00000000-0000-0000-0000-000000000001/revoke",
            ),
            (
                "POST",
                "/api/admin/mcp/clients/00000000-0000-0000-0000-000000000001/revoke",
            ),
        ] {
            let response = fixture.request(method, route, "{}", false).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{route}");
            assert!(json_response(response).await["error"].is_string());
        }
        let response = fixture
            .request("GET", "/api/admin/mcp/settings", "", true)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(json_response(response).await.is_null());
        let response = fixture
            .request("POST", "/api/admin/mcp/setups", "{}", true)
            .await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn tool_management_http_grants_and_revokes_only_the_selected_installation() {
        use remoteops_enrollment::{AdvertisedEndpoints, CreateGrantRequest, RedeemRequest};
        let fixture = EnrollmentFixture::new();
        let store = fixture.state.relay.enrollment_store().unwrap();
        store
            .set_settings(AdvertisedEndpoints {
                enrollment_url: "https://relay.example.test/api/mcp/enroll".into(),
                relay: "relay.example.test:7443".into(),
                server_name: "relay.example.test".into(),
                relay_ca_pem: None,
                enrollment_ca_pem: None,
            })
            .unwrap();
        let now = Utc::now();
        let grant = store
            .create_grant(
                CreateGrantRequest {
                    client_name: None,
                    expires_in_hours: Some(1),
                },
                now,
            )
            .unwrap();
        let id = Uuid::new_v4();
        store
            .redeem(
                RedeemRequest {
                    grant_id: grant.setup.grant_id,
                    grant_secret: grant.setup.grant_secret.clone(),
                    installation_id: id,
                    installation_secret: "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI".into(),
                },
                now,
            )
            .unwrap();
        let path = format!("/api/admin/mcp/clients/{id}/tool-management");
        assert!(!store.has_tool_management(id).unwrap());
        let response = fixture
            .request("PUT", &path, r#"{"enabled":true}"#, true)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_response(response).await["tool_management"], true);
        assert!(store.has_tool_management(id).unwrap());
        assert!(!store.has_tool_management(Uuid::new_v4()).unwrap());
        let response = fixture
            .request("PUT", &path, r#"{"enabled":false}"#, true)
            .await;
        assert_eq!(json_response(response).await["tool_management"], false);
        assert!(!store.has_tool_management(id).unwrap());
        assert_eq!(
            fixture
                .request(
                    "PUT",
                    &path,
                    r#"{"enabled":true,"remote_full_access":true}"#,
                    true
                )
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(!store.has_tool_management(id).unwrap());
    }

    #[tokio::test]
    async fn tool_center_http_maintains_disabled_catalog_and_rejects_stale_writes() {
        let fixture = EnrollmentFixture::new();
        let snapshot =
            json_response(fixture.request("GET", "/api/admin/tools", "", true).await).await;
        assert!(snapshot["error"].is_null(), "{snapshot}");
        assert_eq!(snapshot["data"]["enabled"], false);
        let revision = snapshot["revision"].as_u64().unwrap();
        let request = serde_json::json!({"request_id": Uuid::new_v4().to_string(), "expected_revision": revision, "command": {"action":"set_policy","enabled":true}});
        let first = json_response(
            fixture
                .request("POST", "/api/admin/tools", &request.to_string(), true)
                .await,
        )
        .await;
        assert!(first["error"].is_null(), "{first}");
        let retry = json_response(
            fixture
                .request("POST", "/api/admin/tools", &request.to_string(), true)
                .await,
        )
        .await;
        assert_eq!(retry, first);
        let stale = serde_json::json!({"request_id": Uuid::new_v4().to_string(), "expected_revision": revision, "command": {"action":"set_policy","enabled":false}});
        let conflict = json_response(
            fixture
                .request("POST", "/api/admin/tools", &stale.to_string(), true)
                .await,
        )
        .await;
        assert!(
            conflict["error"]["code"]
                .as_str()
                .unwrap()
                .contains("revision")
        );
        let snapshot =
            json_response(fixture.request("GET", "/api/admin/tools", "", true).await).await;
        assert_eq!(snapshot["data"]["enabled"], true);
    }

    #[tokio::test]
    async fn enrollment_http_success_strict_fields_and_redacted_lists() {
        let fixture = EnrollmentFixture::new();
        let settings = serde_json::json!({
            "enrollment_url": "https://relay.example.test/api/mcp/enroll", "relay": "relay.example.test:7443",
            "server_name": "relay.example.test", "relay_ca_pem": null, "enrollment_ca_pem": null,
        });
        let response = fixture
            .request(
                "PUT",
                "/api/admin/mcp/settings",
                &settings.to_string(),
                true,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_response(response).await, settings);
        let response = fixture
            .request(
                "POST",
                "/api/admin/mcp/setups",
                r#"{"client_name":"test laptop","expires_in_hours":24}"#,
                true,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let grant = json_response(response).await;
        assert!(
            grant["setup_code"]
                .as_str()
                .unwrap()
                .starts_with("remoteops-setup-v1.")
        );
        let secret = grant["setup"]["grant_secret"].as_str().unwrap();
        let request = serde_json::json!({
            "grant_id": grant["setup"]["grant_id"], "grant_secret": secret,
            "installation_id": Uuid::new_v4(), "installation_secret": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE",
        });
        let mut escalated = request.clone();
        escalated["owner_id"] = serde_json::json!(Uuid::new_v4());
        let response = fixture
            .request("POST", "/api/mcp/enroll", &escalated.to_string(), false)
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = fixture
            .request("POST", "/api/mcp/enroll", &request.to_string(), false)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let redeemed = json_response(response).await;
        assert_eq!(redeemed["installation_id"], request["installation_id"]);
        assert_eq!(
            redeemed["owner_id"],
            serde_json::json!(fixture.state.relay.admin_snapshot().await.overview.owner_id)
        );
        assert!(redeemed.get("installation_secret").is_none());
        for route in ["/api/admin/mcp/setups", "/api/admin/mcp/clients"] {
            let response = fixture.request("GET", route, "", true).await;
            let body = json_response(response).await.to_string();
            assert!(!body.contains(secret));
            assert!(!body.contains("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE"));
            assert!(!body.contains("secret_hash"));
        }
    }

    #[tokio::test]
    async fn enrollment_http_access_policy_is_strict_and_persists_changes() {
        let fixture = EnrollmentFixture::new();
        let path = "/api/admin/mcp/access-policy";
        let response = fixture.request("GET", path, "", true).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            json_response(response).await,
            serde_json::json!({"allow_legacy_token": true})
        );
        for body in [
            "{}",
            r#"{"allow_legacy_token":null}"#,
            r#"{"allow_legacy_token":"false"}"#,
            r#"{"allow_legacy_token":false,"extra":true}"#,
            "false",
        ] {
            let response = fixture.request("PUT", path, body, true).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(json_response(response).await["error"].is_string());
            assert!(fixture.state.relay.allow_legacy_token().unwrap());
        }
        for allow in [false, true] {
            let expected = serde_json::json!({"allow_legacy_token": allow});
            let response = fixture
                .request("PUT", path, &expected.to_string(), true)
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(json_response(response).await, expected);
            let response = fixture.request("GET", path, "", true).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(json_response(response).await, expected);
            assert_eq!(
                fixture
                    .state
                    .relay
                    .admin_snapshot()
                    .await
                    .identity
                    .allow_legacy_token,
                allow
            );
        }
    }

    #[tokio::test]
    async fn enrollment_http_rename_validates_input_and_synchronizes_names() {
        let fixture = EnrollmentFixture::new();
        let now = chrono::Utc::now();
        let store = fixture.state.relay.enrollment_store().unwrap();
        store
            .set_settings(remoteops_enrollment::AdvertisedEndpoints {
                enrollment_url: "https://relay.example.test/api/mcp/enroll".into(),
                relay: "relay.example.test:7443".into(),
                server_name: "relay.example.test".into(),
                relay_ca_pem: None,
                enrollment_ca_pem: None,
            })
            .unwrap();
        let grant = store
            .create_grant(
                remoteops_enrollment::CreateGrantRequest {
                    client_name: Some("Initial".into()),
                    expires_in_hours: Some(24),
                },
                now,
            )
            .unwrap();
        let setup_path = format!("/api/admin/mcp/setups/{}/name", grant.setup.grant_id);
        let response = fixture
            .request(
                "PUT",
                &setup_path,
                r#"{"client_name":"  Before install  "}"#,
                true,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        json_response(response).await;
        let installation_id = Uuid::new_v4();
        store
            .redeem(
                remoteops_enrollment::RedeemRequest {
                    grant_id: grant.setup.grant_id,
                    grant_secret: grant.setup.grant_secret,
                    installation_id,
                    installation_secret: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE".into(),
                },
                now,
            )
            .unwrap();
        assert_eq!(
            store.list_clients().unwrap()[0].client_name.as_deref(),
            Some("Before install")
        );
        let client_path = format!("/api/admin/mcp/clients/{installation_id}/name");
        for path in [&setup_path, &client_path] {
            let response = fixture
                .request("PUT", path, r#"{"client_name":"  Renamed  "}"#, true)
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                json_response(response).await,
                serde_json::json!({"success": true})
            );
            assert_eq!(
                store.list_clients().unwrap()[0].client_name.as_deref(),
                Some("Renamed")
            );
            assert_eq!(
                store.list_grants(now).unwrap()[0].client_name.as_deref(),
                Some("Renamed")
            );
            for body in [
                "{}".to_owned(),
                r#"{"client_name":42}"#.to_owned(),
                r#"{"client_name":"name","unknown":true}"#.to_owned(),
                serde_json::json!({"client_name": "a".repeat(257)}).to_string(),
                serde_json::json!({"client_name": "\nname"}).to_string(),
            ] {
                let response = fixture.request("PUT", path, &body, true).await;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}: {body}");
                assert!(json_response(response).await["error"].is_string());
            }
            for body in [r#"{"client_name":null}"#, r#"{"client_name":"   "}"#] {
                let response = fixture.request("PUT", path, body, true).await;
                assert_eq!(response.status(), StatusCode::OK);
                json_response(response).await;
                assert!(store.list_clients().unwrap()[0].client_name.is_none());
                assert!(store.list_grants(now).unwrap()[0].client_name.is_none());
            }
        }
        for kind in ["setups", "clients"] {
            for (id, expected) in [
                (Uuid::new_v4().to_string(), StatusCode::NOT_FOUND),
                ("invalid".into(), StatusCode::BAD_REQUEST),
            ] {
                let path = format!("/api/admin/mcp/{kind}/{id}/name");
                let response = fixture
                    .request("PUT", &path, r#"{"client_name":"Unknown"}"#, true)
                    .await;
                assert_eq!(response.status(), expected);
                assert!(json_response(response).await["error"].is_string());
            }
        }
    }

    #[tokio::test]
    async fn enrollment_http_rejects_oversized_requests_and_rate_limits_by_ip() {
        let fixture = EnrollmentFixture::new();
        let response = fixture
            .request(
                "POST",
                "/api/mcp/enroll",
                &"x".repeat(remoteops_enrollment::MAX_SETUP_BYTES + 1),
                false,
            )
            .await;
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(json_response(response).await["error"].is_string());
        for _ in 0..29 {
            let response = fixture
                .request("POST", "/api/mcp/enroll", "{}", false)
                .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        let response = fixture
            .request("POST", "/api/mcp/enroll", "{}", false)
            .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn login_limiter_backoffs_and_clears_on_success() {
        let state = test_state();
        assert!(login_allowed(&state, "127.0.0.1:1", "admin").await);
        record_login_failure(&state, "127.0.0.1:1", "admin").await;
        // 同一 IP 换临时源端口不能绕过限流。
        assert!(!login_allowed(&state, "127.0.0.1:2", "admin").await);
        // 异地少量失败不会锁死其他合法 IP。
        assert!(login_allowed(&state, "198.51.100.10:4000", "admin").await);
        clear_login_failures(&state, "127.0.0.1:3", "admin").await;
        assert!(login_allowed(&state, "127.0.0.1:4", "admin").await);
    }

    #[tokio::test]
    async fn login_limiter_throttles_distributed_brute_force_per_username() {
        let state = test_state();
        for index in 0..MAX_USERNAME_LOGIN_FAILURES_PER_WINDOW {
            record_login_failure(&state, &format!("203.0.113.{index}"), "admin").await;
        }
        assert!(!login_allowed(&state, "198.51.100.99", "admin").await);
        assert!(login_allowed(&state, "198.51.100.99", "other-admin").await);
    }

    #[tokio::test]
    async fn login_limiter_evicts_oldest_entry_at_capacity() {
        let state = test_state();
        for index in 0..=MAX_LOGIN_ATTEMPTS {
            record_login_failure(&state, "127.0.0.1:1", &format!("user-{index}")).await;
        }
        let attempts = state.login_attempts.lock().await;
        assert_eq!(attempts.len(), MAX_LOGIN_ATTEMPTS);
    }

    #[tokio::test]
    async fn login_limiter_blocks_single_ip_random_username_flood_without_evicting_admin() {
        let state = test_state();
        for _ in 0..MAX_USERNAME_LOGIN_FAILURES_PER_WINDOW {
            record_login_failure(&state, "203.0.113.10:1000", "admin").await;
        }
        assert!(!login_allowed(&state, "198.51.100.77:2000", "admin").await);
        // 单 IP 用大量随机假用户名洪泛，既会触发纯 IP 限流，也不能把已被限流的 admin 挤出桶。
        for index in 0..(MAX_USERNAME_LIMIT_BUCKETS + 32) {
            record_login_failure(&state, "198.51.100.88:3000", &format!("fake-{index}")).await;
        }
        assert!(!login_allowed(&state, "198.51.100.88:3001", "brand-new-user").await);
        assert!(!login_allowed(&state, "198.51.100.77:2001", "admin").await);
    }

    #[test]
    fn forwarded_for_is_only_used_for_valid_bounded_ip_metadata() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            "203.0.113.7, 2001:db8::1".parse().unwrap(),
        );
        assert_eq!(request_source(&headers), "203.0.113.7,2001:db8::1");
        headers.insert("x-forwarded-for", "<script>".parse().unwrap());
        assert_eq!(request_source(&headers), "admin_http");
    }
}
