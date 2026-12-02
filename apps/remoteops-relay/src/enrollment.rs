//! Bounded HTTP host for one-time MCP enrollment. The `SQLite` crate owns durable rules.
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Request, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post, put},
};
use chrono::Utc;
use remoteops_enrollment::{
    AdvertisedEndpoints, ClientSummary, CreateGrantRequest, CreateGrantResponse, GrantSummary,
    MAX_SETUP_BYTES, RedeemRequest, RedeemResponse,
};
use remoteops_enrollment_store::StoreError;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::admin::{AdminState, ErrorResponse, authorize};

type ApiResult<T> = Result<Json<T>, (StatusCode, Json<ErrorResponse>)>;
const BODY_LIMIT: usize = MAX_SETUP_BYTES;
const WINDOW: Duration = Duration::from_mins(1);
const MAX_PEERS: usize = 1024;
const PER_PEER_LIMIT: u32 = 30;
const GLOBAL_LIMIT: u32 = 240;

#[derive(Default)]
pub(crate) struct EnrollmentLimits {
    peers: HashMap<(IpAddr, bool), RateWindow>,
    public: Option<RateWindow>,
    admin: Option<RateWindow>,
}

struct RateWindow {
    started: Instant,
    count: u32,
}

impl EnrollmentLimits {
    fn allow(&mut self, peer: IpAddr, admin: bool, now: Instant) -> bool {
        self.peers
            .retain(|_, window| now.duration_since(window.started) < WINDOW);
        let global = if admin {
            &mut self.admin
        } else {
            &mut self.public
        };
        let global = global.get_or_insert(RateWindow {
            started: now,
            count: 0,
        });
        if now.duration_since(global.started) >= WINDOW {
            *global = RateWindow {
                started: now,
                count: 0,
            };
        }
        if global.count >= GLOBAL_LIMIT {
            return false;
        }
        let key = (peer, admin);
        if !self.peers.contains_key(&key) && self.peers.len() >= MAX_PEERS {
            return false;
        }
        let window = self.peers.entry(key).or_insert(RateWindow {
            started: now,
            count: 0,
        });
        if window.count >= PER_PEER_LIMIT {
            return false;
        }
        global.count += 1;
        window.count += 1;
        true
    }
}

pub(crate) fn router() -> Router<AdminState> {
    Router::new()
        .route(
            "/api/admin/mcp/settings",
            get(settings).put(update_settings),
        )
        .route(
            "/api/admin/mcp/access-policy",
            get(access_policy).put(update_access_policy),
        )
        .route("/api/admin/mcp/setups", get(setups).post(create_setup))
        .route(
            "/api/admin/mcp/setups/{grant_id}/revoke",
            post(revoke_setup),
        )
        .route("/api/admin/mcp/setups/{grant_id}/name", put(rename_setup))
        .route("/api/admin/mcp/clients", get(clients))
        .route(
            "/api/admin/mcp/clients/{installation_id}/device-grants",
            get(device_grants),
        )
        .route(
            "/api/admin/mcp/clients/{installation_id}/device-grants/{device}",
            put(device_grant).delete(device_grant),
        )
        .route(
            "/api/admin/mcp/clients/{installation_id}/tool-management",
            put(update_tool_management),
        )
        .route(
            "/api/admin/mcp/clients/{installation_id}/name",
            put(rename_client),
        )
        .route(
            "/api/admin/mcp/clients/{installation_id}/revoke",
            post(revoke_client),
        )
        .route(
            "/api/admin/human/setups",
            get(human_setups).post(create_human_setup),
        )
        .route(
            "/api/admin/human/setups/{id}/revoke",
            post(revoke_human_setup),
        )
        .route("/api/admin/human/clients", get(human_clients))
        .route("/api/admin/human/clients/{id}/expiry", put(human_expiry))
        .route(
            "/api/admin/human/clients/{id}/revoke",
            post(revoke_human_client),
        )
        .route("/api/mcp/enroll", post(enroll))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn(no_store))
}

async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn settings(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> ApiResult<Option<AdvertisedEndpoints>> {
    authorize(&state, &headers).await?;
    Ok(Json(
        state
            .relay
            .enrollment_store()
            .map_err(store_error)?
            .settings()
            .map_err(store_error)?,
    ))
}

async fn update_settings(
    State(state): State<AdminState>,
    headers: HeaderMap,
    request: Result<Json<AdvertisedEndpoints>, JsonRejection>,
) -> ApiResult<AdvertisedEndpoints> {
    authorize(&state, &headers).await?;
    let Json(request) = request.map_err(invalid_json)?;
    let store = state.relay.enrollment_store().map_err(store_error)?;
    store.set_settings(request.clone()).map_err(store_error)?;
    Ok(Json(request))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct McpAccessPolicy {
    allow_legacy_token: bool,
}

async fn access_policy(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> ApiResult<McpAccessPolicy> {
    authorize(&state, &headers).await?;
    Ok(Json(McpAccessPolicy {
        allow_legacy_token: state.relay.allow_legacy_token().map_err(store_error)?,
    }))
}

async fn update_access_policy(
    State(state): State<AdminState>,
    headers: HeaderMap,
    request: Result<Json<McpAccessPolicy>, JsonRejection>,
) -> ApiResult<McpAccessPolicy> {
    authorize(&state, &headers).await?;
    let Json(request) = request.map_err(invalid_json)?;
    state
        .relay
        .set_allow_legacy_token(request.allow_legacy_token)
        .await
        .map_err(store_error)?;
    Ok(Json(request))
}

async fn setups(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> ApiResult<Vec<GrantSummary>> {
    authorize(&state, &headers).await?;
    Ok(Json(
        state
            .relay
            .enrollment_store()
            .map_err(store_error)?
            .list_grants(Utc::now())
            .map_err(store_error)?,
    ))
}

async fn create_setup(
    State(state): State<AdminState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    request: Result<Json<CreateGrantRequest>, JsonRejection>,
) -> ApiResult<CreateGrantResponse> {
    authorize(&state, &headers).await?;
    rate_limit(&state, peer.ip(), true).await?;
    let Json(request) = request.map_err(invalid_json)?;
    Ok(Json(
        state
            .relay
            .enrollment_store()
            .map_err(store_error)?
            .create_grant(request, Utc::now())
            .map_err(store_error)?,
    ))
}

async fn revoke_setup(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<serde_json::Value> {
    authorize(&state, &headers).await?;
    let id = parse_id(&id)?;
    let store = state.relay.enrollment_store().map_err(store_error)?;
    if !store
        .list_grants(Utc::now())
        .map_err(store_error)?
        .iter()
        .any(|grant| grant.grant_id == id)
    {
        return Err(error(StatusCode::NOT_FOUND, "Setup grant not found"));
    }
    let changed = store.revoke_grant(id).map_err(store_error)?;
    Ok(Json(
        serde_json::json!({"success": true, "changed": changed}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameRequest {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    client_name: Option<String>,
}

async fn rename_setup(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Result<Json<RenameRequest>, JsonRejection>,
) -> ApiResult<serde_json::Value> {
    authorize(&state, &headers).await?;
    let id = parse_id(&id)?;
    let Json(request) = request.map_err(invalid_json)?;
    let store = state.relay.enrollment_store().map_err(store_error)?;
    if !store
        .rename_grant(id, request.client_name.as_deref())
        .map_err(store_error)?
    {
        return Err(error(StatusCode::NOT_FOUND, "Setup grant not found"));
    }
    Ok(Json(serde_json::json!({"success": true})))
}

async fn rename_client(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Result<Json<RenameRequest>, JsonRejection>,
) -> ApiResult<serde_json::Value> {
    authorize(&state, &headers).await?;
    let id = parse_id(&id)?;
    let Json(request) = request.map_err(invalid_json)?;
    let store = state.relay.enrollment_store().map_err(store_error)?;
    if !store
        .rename_client(id, request.client_name.as_deref())
        .map_err(store_error)?
    {
        return Err(error(StatusCode::NOT_FOUND, "MCP client not found"));
    }
    Ok(Json(serde_json::json!({"success": true})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolManagementPermission {
    enabled: bool,
}

async fn update_tool_management(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Result<Json<ToolManagementPermission>, JsonRejection>,
) -> ApiResult<serde_json::Value> {
    authorize(&state, &headers).await?;
    let id = parse_id(&id)?;
    let Json(request) = request.map_err(invalid_json)?;
    let changed = state
        .relay
        .set_mcp_tool_management(id, request.enabled)
        .await
        .map_err(store_error)?;
    Ok(Json(
        serde_json::json!({"success": true, "changed": changed, "tool_management": request.enabled}),
    ))
}

async fn device_grants(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(installation): Path<Uuid>,
) -> ApiResult<serde_json::Value> {
    authorize(&state, &headers).await?;
    let ids = state
        .relay
        .enrollment_store()
        .map_err(store_error)?
        .list_device_grants(installation)
        .map_err(store_error)?;
    Ok(Json(serde_json::json!({"agent_instance_ids": ids})))
}

async fn device_grant(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path((installation, device)): Path<(Uuid, Uuid)>,
    method: axum::http::Method,
) -> ApiResult<serde_json::Value> {
    authorize(&state, &headers).await?;
    let changed = state
        .relay
        .set_device_grant(installation, device, method == axum::http::Method::PUT)
        .await
        .map_err(store_error)?;
    Ok(Json(
        serde_json::json!({"success": true, "changed": changed}),
    ))
}

async fn clients(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> ApiResult<Vec<ClientSummary>> {
    authorize(&state, &headers).await?;
    Ok(Json(state.relay.mcp_clients().await.map_err(store_error)?))
}

async fn revoke_client(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<serde_json::Value> {
    authorize(&state, &headers).await?;
    let id = parse_id(&id)?;
    let store = state.relay.enrollment_store().map_err(store_error)?;
    if !store
        .list_clients()
        .map_err(store_error)?
        .iter()
        .any(|client| client.installation_id == id)
    {
        return Err(error(StatusCode::NOT_FOUND, "MCP client not found"));
    }
    let changed = state
        .relay
        .revoke_mcp_client(id)
        .await
        .map_err(store_error)?;
    Ok(Json(
        serde_json::json!({"success": true, "changed": changed}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HumanGrant {
    client_name: String,
    expires_in_hours: u32,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    device_until: Option<chrono::DateTime<Utc>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expiry {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    device_until: Option<chrono::DateTime<Utc>>,
}

async fn create_human_setup(
    State(state): State<AdminState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    request: Result<Json<HumanGrant>, JsonRejection>,
) -> ApiResult<CreateGrantResponse> {
    authorize(&state, &headers).await?;
    rate_limit(&state, peer.ip(), true).await?;
    let Json(input) = request.map_err(invalid_json)?;
    if input.client_name.trim().is_empty() {
        return Err(error(StatusCode::BAD_REQUEST, "请填写设备名称"));
    }
    let endpoints = state
        .relay
        .enrollment_store()
        .map_err(store_error)?
        .settings()
        .map_err(store_error)?
        .ok_or_else(|| {
            error(
                StatusCode::CONFLICT,
                "请先在 MCP 客户端接入页保存中继接入地址",
            )
        })?;
    Ok(Json(
        state
            .relay
            .human_store()
            .map_err(store_error)?
            .create_human_grant(
                CreateGrantRequest {
                    client_name: Some(input.client_name.trim().to_owned()),
                    expires_in_hours: Some(input.expires_in_hours),
                },
                Utc::now(),
                input.device_until,
                endpoints,
            )
            .map_err(store_error)?,
    ))
}

async fn human_setups(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> ApiResult<Vec<GrantSummary>> {
    authorize(&state, &headers).await?;
    Ok(Json(
        state
            .relay
            .human_store()
            .map_err(store_error)?
            .list_grants(Utc::now())
            .map_err(store_error)?,
    ))
}

async fn revoke_human_setup(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<bool> {
    authorize(&state, &headers).await?;
    Ok(Json(
        state
            .relay
            .human_store()
            .map_err(store_error)?
            .revoke_grant(id)
            .map_err(store_error)?,
    ))
}

#[derive(Serialize)]
struct HumanClient {
    #[serde(flatten)]
    client: ClientSummary,
    device_until: Option<chrono::DateTime<Utc>>,
}

async fn human_clients(
    State(state): State<AdminState>,
    headers: HeaderMap,
) -> ApiResult<Vec<HumanClient>> {
    authorize(&state, &headers).await?;
    let store = state.relay.human_store().map_err(store_error)?;
    let clients = store
        .list_clients()
        .map_err(store_error)?
        .into_iter()
        .map(|client| {
            let device_until = if client.revoked {
                None
            } else {
                store.device_until(client.installation_id)?
            };
            Ok(HumanClient {
                client,
                device_until,
            })
        })
        .collect::<Result<_, StoreError>>()
        .map_err(store_error)?;
    Ok(Json(clients))
}

async fn human_expiry(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    request: Result<Json<Expiry>, JsonRejection>,
) -> ApiResult<bool> {
    authorize(&state, &headers).await?;
    let Json(input) = request.map_err(invalid_json)?;
    state
        .relay
        .human_store()
        .map_err(store_error)?
        .set_device_until(id, input.device_until)
        .map_err(store_error)?;
    state.relay.human_authorization_changed();
    Ok(Json(true))
}

async fn revoke_human_client(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<bool> {
    authorize(&state, &headers).await?;
    let changed = state
        .relay
        .human_store()
        .map_err(store_error)?
        .revoke_client(id)
        .map_err(store_error)?;
    state.relay.human_authorization_changed();
    Ok(Json(changed))
}

async fn enroll(
    State(state): State<AdminState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    request: Result<Json<RedeemRequest>, JsonRejection>,
) -> ApiResult<RedeemResponse> {
    // Use the actual peer, never attacker-controlled forwarded headers. Deployments behind a
    // proxy share its budget; configure additional public-facing limits at that trusted proxy.
    rate_limit(&state, peer.ip(), false).await?;
    let Json(request) = request.map_err(invalid_json)?;
    let now = Utc::now();
    let response = match headers.get("x-remoteops-client-kind") {
        None => state
            .relay
            .enrollment_store()
            .and_then(|s| s.redeem(request, now)),
        Some(kind) if kind == "human" => state
            .relay
            .human_store()
            .and_then(|s| s.redeem_human(request, now)),
        Some(kind) if kind == "human-recover" => state
            .relay
            .human_store()
            .and_then(|s| s.recover_human(request, now)),
        _ => return Err(error(StatusCode::BAD_REQUEST, "Unknown client kind")),
    };
    Ok(Json(response.map_err(store_error)?))
}

async fn rate_limit(
    state: &AdminState,
    peer: IpAddr,
    admin: bool,
) -> Result<(), (StatusCode, Json<ErrorResponse>)> {
    if state
        .enrollment_limits
        .lock()
        .await
        .allow(peer, admin, Instant::now())
    {
        Ok(())
    } else {
        Err(error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many enrollment requests; retry in one minute",
        ))
    }
}

fn parse_id(value: &str) -> Result<Uuid, (StatusCode, Json<ErrorResponse>)> {
    value
        .parse()
        .map_err(|_| error(StatusCode::BAD_REQUEST, "Invalid identifier"))
}

// These owned callbacks are passed directly to Result::map_err.
#[allow(clippy::needless_pass_by_value)]
fn invalid_json(rejection: JsonRejection) -> (StatusCode, Json<ErrorResponse>) {
    let status = if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    };
    error(status, "Invalid or oversized enrollment request")
}

#[allow(clippy::needless_pass_by_value)]
fn store_error(value: StoreError) -> (StatusCode, Json<ErrorResponse>) {
    match value {
        StoreError::InvalidInput(_) => error(
            StatusCode::BAD_REQUEST,
            "Invalid enrollment settings or request",
        ),
        StoreError::InvalidCredential | StoreError::Revoked => error(
            StatusCode::UNAUTHORIZED,
            "Enrollment credential is invalid or revoked",
        ),
        StoreError::Expired => error(
            StatusCode::GONE,
            "Setup grant has expired; ask the administrator for a new setup",
        ),
        StoreError::AlreadyRedeemed => error(
            StatusCode::CONFLICT,
            "Setup grant has already been used by another installation",
        ),
        StoreError::NotConfigured => error(
            StatusCode::CONFLICT,
            "Configure advertised MCP endpoints first",
        ),
        StoreError::Storage(_) => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Enrollment storage is unavailable",
        ),
    }
}

fn error(status: StatusCode, message: &str) -> (StatusCode, Json<ErrorResponse>) {
    (
        status,
        Json(ErrorResponse {
            error: message.to_owned(),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_bounds_per_peer_and_resets_after_window() {
        let mut limits = EnrollmentLimits::default();
        let now = Instant::now();
        let ip = "127.0.0.1".parse().unwrap();
        for _ in 0..PER_PEER_LIMIT {
            assert!(limits.allow(ip, false, now));
        }
        assert!(!limits.allow(ip, false, now));
        assert!(
            limits.allow(ip, true, now),
            "admin and public budgets are independent"
        );
        assert!(limits.allow(ip, false, now + WINDOW));
    }

    #[test]
    fn limiter_caps_global_requests_across_peer_addresses() {
        let mut limits = EnrollmentLimits::default();
        let now = Instant::now();
        for index in 0..GLOBAL_LIMIT {
            let ip = IpAddr::V4(std::net::Ipv4Addr::from(index));
            assert!(limits.allow(ip, false, now));
        }
        assert!(!limits.allow("10.1.2.3".parse().unwrap(), false, now));
    }
}
