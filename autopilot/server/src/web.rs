//! 单二进制静态前端托管与可选 `--web-dir` 防穿越覆盖模块。
//!
//! 安全保证：
//! - 默认内嵌 `autopilot/web` 白名单静态资源，单二进制零外置依赖开箱可用；
//! - 可选 `--web-dir` 开发覆盖模式在启动时校验目录存在，并在每次请求时对白名单目标路径执行
//!   `canonicalize()` 与 `starts_with(&canonical_root)` 双重校验，彻底阻断 `..` 路径穿越、URL 编码穿越与符号链接逃逸；
//! - 所有 Web 静态响应强制注入严格安全响应头（零 `'unsafe-inline'`、零 `'unsafe-eval'`、零外部 CDN）。

use std::{
    fs,
    path::{Path, PathBuf},
};

use axum::{
    body::Body,
    extract::{Path as AxumPath, State},
    http::{HeaderValue, Response, StatusCode, header},
};

use crate::config::ConfigError;

/// 严格内容安全策略：仅允许同源脚本/样式、同源与 `blob:` 预览图、禁止内嵌框架与插件。
pub const WEB_CSP_HEADER: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' blob:; connect-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";

/// 允许托管的白名单静态资源定义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StaticAssetSpec {
    relative_path: &'static str,
    content_type: &'static str,
    cache_control: &'static str,
    embedded_bytes: &'static [u8],
}

const INDEX_HTML_SPEC: StaticAssetSpec = StaticAssetSpec {
    relative_path: "index.html",
    content_type: "text/html; charset=utf-8",
    cache_control: "no-store",
    embedded_bytes: include_str!("../../web/index.html").as_bytes(),
};

const STYLES_CSS_SPEC: StaticAssetSpec = StaticAssetSpec {
    relative_path: "assets/styles.css",
    content_type: "text/css; charset=utf-8",
    cache_control: "no-cache",
    embedded_bytes: include_str!("../../web/assets/styles.css").as_bytes(),
};

const API_JS_SPEC: StaticAssetSpec = StaticAssetSpec {
    relative_path: "assets/api.js",
    content_type: "text/javascript; charset=utf-8",
    cache_control: "no-cache",
    embedded_bytes: include_str!("../../web/assets/api.js").as_bytes(),
};

const SSE_JS_SPEC: StaticAssetSpec = StaticAssetSpec {
    relative_path: "assets/sse.js",
    content_type: "text/javascript; charset=utf-8",
    cache_control: "no-cache",
    embedded_bytes: include_str!("../../web/assets/sse.js").as_bytes(),
};

const STATE_JS_SPEC: StaticAssetSpec = StaticAssetSpec {
    relative_path: "assets/state.js",
    content_type: "text/javascript; charset=utf-8",
    cache_control: "no-cache",
    embedded_bytes: include_str!("../../web/assets/state.js").as_bytes(),
};

const APP_JS_SPEC: StaticAssetSpec = StaticAssetSpec {
    relative_path: "assets/app.js",
    content_type: "text/javascript; charset=utf-8",
    cache_control: "no-cache",
    embedded_bytes: include_str!("../../web/assets/app.js").as_bytes(),
};

/// 静态前端资源来源（默认内嵌或经 `canonicalize` 校验的本地覆盖目录）。
#[derive(Debug, Clone)]
pub struct WebAssets {
    override_root: Option<PathBuf>,
}

impl Default for WebAssets {
    fn default() -> Self {
        Self::embedded()
    }
}

impl WebAssets {
    /// 创建默认单二进制内嵌静态前端托管配置。
    #[must_use]
    pub const fn embedded() -> Self {
        Self {
            override_root: None,
        }
    }

    /// 校验并创建基于本地目录的开发覆盖托管配置。
    ///
    /// # Errors
    ///
    /// 当目标路径不存在、无法规范化或不是有效目录时返回 [`ConfigError::Validation`]。
    pub fn from_dir(dir: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let dir_ref = dir.as_ref();
        let canonical = fs::canonicalize(dir_ref).map_err(|err| {
            ConfigError::Validation(format!(
                "无效的 web_dir 目录 `{}`：{err}",
                dir_ref.display()
            ))
        })?;
        if !canonical.is_dir() {
            return Err(ConfigError::Validation(format!(
                "web_dir 路径 `{}` 不是目录",
                dir_ref.display()
            )));
        }
        Ok(Self {
            override_root: Some(canonical),
        })
    }

    /// 若处于目录覆盖模式，返回规范化后的根目录路径。
    #[must_use]
    pub fn override_root(&self) -> Option<&Path> {
        self.override_root.as_deref()
    }

    async fn read_asset(&self, spec: StaticAssetSpec) -> Option<Vec<u8>> {
        let Some(root) = self.override_root.clone() else {
            return Some(spec.embedded_bytes.to_vec());
        };
        let rel = spec.relative_path;
        tokio::task::spawn_blocking(move || read_whitelisted_override_file(&root, rel))
            .await
            .ok()
            .flatten()
    }
}

fn lookup_asset_spec(file_name: &str) -> Option<StaticAssetSpec> {
    match file_name {
        "styles.css" => Some(STYLES_CSS_SPEC),
        "api.js" => Some(API_JS_SPEC),
        "sse.js" => Some(SSE_JS_SPEC),
        "state.js" => Some(STATE_JS_SPEC),
        "app.js" => Some(APP_JS_SPEC),
        _ => None,
    }
}

fn read_whitelisted_override_file(canonical_root: &Path, relative_path: &str) -> Option<Vec<u8>> {
    let candidate = canonical_root.join(relative_path);
    let canonical_file = fs::canonicalize(&candidate).ok()?;
    if !canonical_file.starts_with(canonical_root) || !canonical_file.is_file() {
        return None;
    }
    fs::read(&canonical_file).ok()
}

fn build_secure_response(
    status: StatusCode,
    content_type: &'static str,
    cache_control: &'static str,
    body: Vec<u8>,
) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(WEB_CSP_HEADER),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    response
}

fn not_found_response() -> Response<Body> {
    build_secure_response(
        StatusCode::NOT_FOUND,
        "text/plain; charset=utf-8",
        "no-store",
        b"Not Found".to_vec(),
    )
}

/// 路由处理函数：`GET /` 与 `GET /index.html`。
pub(crate) async fn serve_index(State(assets): State<WebAssets>) -> Response<Body> {
    match assets.read_asset(INDEX_HTML_SPEC).await {
        Some(bytes) => build_secure_response(
            StatusCode::OK,
            INDEX_HTML_SPEC.content_type,
            INDEX_HTML_SPEC.cache_control,
            bytes,
        ),
        None => not_found_response(),
    }
}

/// 路由处理函数：`GET /assets/{file}`（仅放行严格白名单文件名）。
pub(crate) async fn serve_asset(
    State(assets): State<WebAssets>,
    AxumPath(file_name): AxumPath<String>,
) -> Response<Body> {
    let Some(spec) = lookup_asset_spec(&file_name) else {
        return not_found_response();
    };
    match assets.read_asset(spec).await {
        Some(bytes) => {
            build_secure_response(StatusCode::OK, spec.content_type, spec.cache_control, bytes)
        }
        None => not_found_response(),
    }
}
