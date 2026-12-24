//! 已认证管理后台与 MCP 复用同一工具管理服务，并提供工具遥测统计与问题反馈接口。
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use remoteops_tool_center::{
    ToolCenterCommand, ToolCenterRequest, ToolCenterResponse, ToolFeedbackPage, ToolFeedbackQuery,
    ToolFeedbackStatus, ToolStatsQuery, ToolTelemetryOverview,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{AdminState, ErrorResponse, authorize};

type ApiResult = Result<Json<ToolCenterResponse>, (StatusCode, Json<ErrorResponse>)>;

#[derive(Debug, Deserialize)]
struct StatsQueryParams {
    days: Option<u32>,
    tool_id: Option<String>,
    os_family: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FeedbackQueryParams {
    tool_id: Option<String>,
    status: Option<String>,
    problem_type: Option<String>,
    limit: Option<u32>,
    offset: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct UpdateFeedbackStatusRequest {
    status: String,
}

#[derive(Debug, Serialize)]
struct UpdateFeedbackStatusResponse {
    id: i64,
    status: String,
    updated: bool,
}

pub(super) fn router() -> Router<AdminState> {
    Router::new()
        .route("/api/admin/tools", get(snapshot).post(manage))
        .route("/api/admin/tools/stats", get(stats))
        .route("/api/admin/tools/feedback", get(feedback_list))
        .route(
            "/api/admin/tools/feedback/{id}/status",
            post(update_feedback_status),
        )
        // 256 KiB 二进制块的 Base64 编码及管理元数据均有界。
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(middleware::from_fn(no_store))
}

pub(super) async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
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

fn admin_actor(state: &AdminState) -> String {
    state.username.as_deref().map_or_else(
        || "admin:token".into(),
        |username| format!("admin:{username}"),
    )
}

async fn snapshot(State(state): State<AdminState>, headers: HeaderMap) -> ApiResult {
    authorize(&state, &headers).await?;
    Ok(Json(
        state
            .relay
            .admin_tools_request(
                &admin_actor(&state),
                ToolCenterRequest {
                    request_id: Uuid::new_v4().to_string(),
                    expected_revision: 0,
                    command: ToolCenterCommand::Snapshot,
                },
            )
            .await,
    ))
}

async fn manage(
    State(state): State<AdminState>,
    headers: HeaderMap,
    request: Result<Json<ToolCenterRequest>, JsonRejection>,
) -> ApiResult {
    authorize(&state, &headers).await?;
    let Json(request) = request.map_err(|rejection| {
        (
            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            },
            Json(ErrorResponse {
                error: "工具管理请求无效或超过大小限制".into(),
            }),
        )
    })?;
    Ok(Json(
        state
            .relay
            .admin_tools_request(&admin_actor(&state), request)
            .await,
    ))
}

async fn stats(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(params): Query<StatsQueryParams>,
) -> Result<Json<ToolTelemetryOverview>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    let query = ToolStatsQuery {
        days: params.days.unwrap_or(7),
        tool_id: params.tool_id,
        os_family: params.os_family,
    };
    state
        .relay
        .admin_tool_stats(query)
        .await
        .map(Json)
        .map_err(|error| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse {
                    error: error.to_string(),
                }),
            )
        })
}

async fn feedback_list(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Query(params): Query<FeedbackQueryParams>,
) -> Result<Json<ToolFeedbackPage>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    let query = ToolFeedbackQuery {
        tool_id: params.tool_id,
        status: params.status,
        problem_type: params.problem_type,
        limit: params.limit.unwrap_or(50),
        offset: params.offset.unwrap_or(0),
    };
    state
        .relay
        .admin_tool_feedback(query)
        .await
        .map(Json)
        .map_err(|error| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse {
                    error: error.to_string(),
                }),
            )
        })
}

async fn update_feedback_status(
    State(state): State<AdminState>,
    headers: HeaderMap,
    Path(id): Path<i64>,
    payload: Result<Json<UpdateFeedbackStatusRequest>, JsonRejection>,
) -> Result<Json<UpdateFeedbackStatusResponse>, (StatusCode, Json<ErrorResponse>)> {
    authorize(&state, &headers).await?;
    let Json(body) = payload.map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "反馈状态请求格式无效".into(),
            }),
        )
    })?;
    let Some(status) = ToolFeedbackStatus::parse(&body.status) else {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorResponse {
                error: "反馈状态仅支持 open、resolved 或 ignored".into(),
            }),
        ));
    };
    let updated = state
        .relay
        .admin_update_tool_feedback_status(&admin_actor(&state), id, status)
        .await
        .map_err(|error| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse {
                    error: error.to_string(),
                }),
            )
        })?;
    if !updated {
        return Err((
            StatusCode::NOT_FOUND,
            Json(ErrorResponse {
                error: "未找到对应的反馈记录".into(),
            }),
        ));
    }
    Ok(Json(UpdateFeedbackStatusResponse {
        id,
        status: status.as_str().to_owned(),
        updated,
    }))
}
