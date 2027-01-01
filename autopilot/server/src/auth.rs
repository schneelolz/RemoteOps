//! Bearer Token 固定长度 SHA-256 常量时间鉴权中间件。

use axum::{
    Json,
    extract::{Request, State},
    http::{StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;
use sha2::{Digest, Sha256};

/// API Bearer Token 最小字节长度要求（低于此值拒绝启动）。
pub const MIN_API_TOKEN_BYTES: usize = 16;

/// 仅保存固定长度 SHA-256 摘要的 Bearer Token 校验器（内存与日志均不回显明文）。
#[derive(Clone)]
pub struct BearerTokenAuth {
    expected_digest: [u8; 32],
}

impl std::fmt::Debug for BearerTokenAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BearerTokenAuth")
            .field("expected_digest", &"[REDACTED]")
            .finish()
    }
}

impl BearerTokenAuth {
    /// 校验 Token 长度并预计算固定长度 SHA-256 摘要。
    ///
    /// # Errors
    ///
    /// 当 Token 长度小于 [`MIN_API_TOKEN_BYTES`] 或包含控制字符时返回错误说明。
    pub fn from_token(token: &str) -> Result<Self, String> {
        if token.chars().any(char::is_control) {
            return Err("API Token 不能包含换行符或控制字符".to_owned());
        }
        if token.len() < MIN_API_TOKEN_BYTES {
            return Err(format!(
                "API Token 长度必须不少于 {MIN_API_TOKEN_BYTES} 字节，当前仅 {} 字节",
                token.len()
            ));
        }
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        Ok(Self {
            expected_digest: digest,
        })
    }

    /// 对客户端提供的 Token 执行固定长度 SHA-256 常量时间字节比对。
    #[must_use]
    pub fn verify(&self, candidate: &str) -> bool {
        let candidate_digest: [u8; 32] = Sha256::digest(candidate.as_bytes()).into();
        constant_time_eq_32(&self.expected_digest, &candidate_digest)
    }
}

fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Axum 中间件：强制校验 `/api/v1/*` 请求头 `Authorization: Bearer <token>`。
pub async fn require_bearer_auth(
    State(auth): State<BearerTokenAuth>,
    request: Request,
    next: Next,
) -> Response {
    let authorized = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .is_some_and(|token| !token.is_empty() && auth.verify(token));

    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": "unauthorized",
                "message": "缺少或无效的 Bearer Token"
            })),
        )
            .into_response();
    }

    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bearer_auth_enforces_min_length_and_constant_time_digest_match() {
        assert!(BearerTokenAuth::from_token("too-short").is_err());
        assert!(BearerTokenAuth::from_token("aaaaaaaaaaaaaaaa\n").is_err());

        let auth = BearerTokenAuth::from_token("aaaaaaaaaaaaaaaa").expect("valid");
        assert!(auth.verify("aaaaaaaaaaaaaaaa"));
        assert!(!auth.verify("aaaaaaaaaaaaaaab"));
        assert!(!auth.verify(""));
        assert!(!format!("{auth:?}").contains("aaaaaaaaaaaaaaaa"));
    }
}
